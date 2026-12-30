//! 单元格格式对话框、小数位、样式/边框、合并单元格与格式刷业务模块（M2-2c 窄接口拆离）。
//!
//! 约束：
//! - 本模块生产代码严禁出现 `SheetApp` 标识符，仅依赖窄状态视图 `CellStyleCtx<'_>` 与窄门面 trait `CellStyleHost`；
//! - 所有写操作仅接收 `host: &mut impl CellStyleHost`，内部通过短生命周期 `host.ctx_mut()` 访问状态并在调用事务/广播/重算钩子前释放借用，彻底避免双 `&mut self` split-borrow 冲突；
//! - `CellStyleCtx` 保留原始 `wb` 与 `undo` 字段名，确保既有 `wb.sheet_mut(` / `wb.dirty = true` 裸写计数与 `arch_guard_tests` 棘轮 1:1 对齐，不借封装逃逸检测。

use std::collections::{BTreeSet, HashMap, HashSet};
use sheetcore::style_ext::FillEdit;

use crate::app_state::FormatDialogState;
use crate::{
    FmtMixed, FmtState, FmtTouched, FormatPainter, MergeKind, MergePending, RepeatAction, protected_axis,
};

/// 单元格样式 / 合并 / 格式刷操作所需的最小可变状态视图。
pub(crate) struct CellStyleCtx<'a> {
    pub(crate) wb: &'a mut sheetcore::Workbook,
    pub(crate) undo: &'a mut sheetcore::undo::UndoStack,
    pub(crate) sheet_idx: usize,
    pub(crate) sel: &'a mut (u32, u32),
    pub(crate) sel_end: &'a mut (u32, u32),
    pub(crate) extra_sel: &'a [(u32, u32, u32, u32)],
    pub(crate) doc_gen: &'a mut u64,
    pub(crate) wb_epoch: u64,
    pub(crate) status: &'a mut String,
    pub(crate) selected_sheets: &'a BTreeSet<usize>,
    pub(crate) merge_pending: &'a mut Option<MergePending>,
    pub(crate) format_painter: &'a mut Option<FormatPainter>,
    pub(crate) painter_double: &'a mut bool,
    pub(crate) format_dlg: &'a mut FormatDialogState,
    pub(crate) deps_pending: bool,
}

/// 单元格样式 / 合并 / 格式刷窄宿主门面（薄适配器由主程序实现）。
pub(crate) trait CellStyleHost {
    fn ctx_mut(&mut self) -> CellStyleCtx<'_>;

    // 选区与可见范围查询
    fn sel_rect(&self) -> (u32, u32, u32, u32);
    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)>;
    fn visible_rects_for_filter(&self, rects: &[(u32, u32, u32, u32)]) -> Vec<(u32, u32, u32, u32)>;

    // 格式对话框与清除选区钩子
    fn read_border_draft(&mut self);
    #[allow(dead_code)]
    fn clear_selection_contents(&mut self);

    // 编辑门禁、保护与透视表重叠检查
    fn edit_blocked(&mut self) -> bool;
    fn rects_have_locked(&self, rects: &[(u32, u32, u32, u32)]) -> bool;
    fn rect_overlaps_any_pivot(&self, sheet_idx: usize, rect: (u32, u32, u32, u32)) -> bool;
    fn rect_overlaps_pivot_merges(&self, sheet_idx: usize, rect: (u32, u32, u32, u32)) -> bool;
    fn write_preflight_on_op(
        &mut self,
        sheet: usize,
        keys: &[(u32, u32)],
        what: &str,
        op: Option<sheetcore::protection::ProtOp>,
    ) -> bool;
    fn preflight_access(&mut self, req: &crate::tx_exec::AccessRequirements, label: &str) -> bool;
    fn check_sparse_rect_preflight(
        &mut self,
        sheet_idx: usize,
        rect: (u32, u32, u32, u32),
        sparse_keys: &[(u32, u32)],
        op: &str,
    ) -> bool;

    // 协作租约与网络同步钩子
    fn has_net(&self) -> bool;
    fn has_peer_and_net(&self) -> bool;
    fn should_collect_style_wire(&self) -> bool;
    fn should_queue_rejoin_outbox(&self) -> bool;
    fn lock_conflict_rect(
        &self,
        sheet_idx: usize,
        rect: (u32, u32, u32, u32),
    ) -> Option<(String, u32, u32)>;
    fn locked_cells_in_rects(
        &self,
        sheet_idx: usize,
        rects: &[(u32, u32, u32, u32)],
    ) -> Vec<(u32, u32)>;
    fn broadcast_local_axis_styles(
        &self,
        sheet_idx: usize,
        patch: sheetcore::sync::AxisStylePatch,
        wire_styles: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    ) -> bool;
    fn broadcast_net_style(
        &mut self,
        sheet_idx: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    );
    fn broadcast_net_merge(&mut self, sheet_idx: usize, rect: (u32, u32, u32, u32), on: bool);
    fn sync_style_edits_with_before(
        &mut self,
        sheet_idx: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle, sheetcore::style::CellStyle)>,
    );
    fn queue_or_broadcast_merge(&mut self, sheet_idx: usize, rect: (u32, u32, u32, u32), on: bool);
    fn sync_merge_edit(&mut self, sheet_idx: usize, rect: (u32, u32, u32, u32), on: bool);
    fn commit_cf_edits(
        &mut self,
        label: &str,
        f: Box<dyn FnOnce(&mut sheetcore::cf::CfSheet) -> bool>,
    );
    fn sync_local_cell_ops_live(&mut self, sheet_idx: usize, cells: &[(u32, u32)]);
    fn broadcast_peer_cell_ops(&mut self, sheet_idx: usize, cells: &[(u32, u32)]);

    // 事务提交、审计、重算与重复动作钩子
    fn record_deltas(&mut self, label: &str, deltas: Vec<sheetcore::undo::CellDelta>);
    fn commit_grouped_styles_tx(
        &mut self,
        label: &str,
        before: &[(usize, sheetcore::Sheet)],
        focus: (usize, u32, u32),
    ) -> Option<(u64, Vec<usize>)>;
    fn commit_cow_batch_tx(
        &mut self,
        label: &str,
        sheet_idx: usize,
        before_sheet: &sheetcore::Sheet,
        focus: (usize, u32, u32),
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
    ) -> Option<u64>;
    fn commit_cell_action_tx(
        &mut self,
        action: sheetcore::undo::Action,
        record_revision: bool,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
    ) -> Option<u64>;
    fn commit_cell_action_with_notes_tx(
        &mut self,
        action: sheetcore::undo::Action,
        notes: Option<sheetcore::undo::NoteUndoEdit>,
        record_revision: bool,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
        broadcast_notes: bool,
    ) -> Option<u64>;
    fn commit_cell_action_with_refs_tx(
        &mut self,
        action: sheetcore::undo::Action,
        refs: sheetcore::undo::MoveReferences,
        record_revision: bool,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
    ) -> Option<u64>;
    fn room_paste_original(&self, _carry: bool) -> Option<sheetcore::Workbook> {
        None
    }
    fn submit_room_paste(
        &mut self,
        _original: sheetcore::Workbook,
        _cut: bool,
        _rich_edit: bool,
    ) -> bool {
        false
    }
    fn commit_meta_tx(
        &mut self,
        label: &str,
        focus: (usize, u32, u32),
        edit: sheetcore::undo::MetaEdit,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
        sync_kinds: Vec<(usize, sheetcore::sync::SheetMetaKind)>,
    ) -> u64;
    fn audit_note_style_rects(
        &mut self,
        label: &str,
        sheet_idx: usize,
        rects: &[(u32, u32, u32, u32)],
        undo_id: Option<u64>,
    );
    fn recalc_all_and_deps_adaptive(&mut self);
    fn fast_recalc_cells(&mut self, keys: &[(usize, u32, u32)]);
    fn set_repeat_action(&mut self, act: RepeatAction);
    fn mark_last_edit(&mut self);
    fn sync_wrap_rows_after_style_edit(
        &mut self,
        _undo_id: Option<u64>,
        _allow_grow: bool,
        _allow_shrink: bool,
    ) {}
}

// ============================================================================
// 1. 单元格格式对话框（打开、混合采样、预览、取消、提交）
// ============================================================================

/// 打开单元格格式对话框，先读选区左上角的样式（默认「数字」页签）。
pub(crate) fn open_format_dialog(host: &mut impl CellStyleHost) {
    open_format_dialog_on_tab(host, 0);
}

/// 从样式表解析单元格的有效背景色与非纯色图案填充（统一兼容 `CellStyle.fill_pattern` 与外部无损 `StyleTable::pattern_of`）。
fn resolve_fill_and_pattern(
    styles: &sheetcore::style::StyleTable,
    id: u16,
) -> (Option<[u8; 3]>, u8, [u8; 3]) {
    let st = styles.get(id);
    if let Some(p) = styles.display_pattern_of(id) {
        if !p.kind.is_empty() && p.kind != "solid" && p.kind != "none" {
            let kind = sheetcore::style_ext::SimpleFillPattern::from_ooxml_name(&p.kind);
            if kind != 0 {
                return (p.bg, kind, p.fg.unwrap_or([0, 0, 0]));
            }
        }
    }
    (st.fill, 0, [0, 0, 0])
}

/// 打开单元格格式对话框并定位到指定页签（0=数字，1=对齐，2=字体，3=边框，4=填充，5=保护）。
pub(crate) fn open_format_dialog_on_tab(host: &mut impl CellStyleHost, tab: u8) {
    {
        let ctx = host.ctx_mut();
        let (r, c) = *ctx.sel;
        let id = ctx.wb.sheet(ctx.sheet_idx).style_of(r, c);
        let st = ctx.wb.styles.for_display(id).clone();
        let (eff_fill, pattern_style, pattern_color) = resolve_fill_and_pattern(&ctx.wb.styles, id);
        ctx.format_dlg.fmt_tab = tab.min(5);
        ctx.format_dlg.fmt_state = FmtState {
            font: st.font.clone(),
            bold: st.bold,
            italic: st.italic,
            underline: st.underline,
            double_underline: st.double_underline,
            accounting_underline: st.accounting_underline,
            vertical_text: st.vertical_text,
            strikethrough: st.strikethrough,
            vert_align: st.vert_align,
            rotation: st.rotation,
            size: st.size,
            color: st.color,
            fill: eff_fill,
            pattern_style,
            pattern_color,
            halign: st.halign,
            valign: st.valign,
            wrap: st.wrap,
            shrink_to_fit: st.shrink_to_fit,
            indent: st.indent,
            format: st.format.clone(),
            border: [
                st.border[0].style != 0,
                st.border[1].style != 0,
                st.border[2].style != 0,
                st.border[3].style != 0,
            ],
            border_inside_h: false,
            border_inside_v: false,
            locked: st.locked,
            hidden: st.hidden,
        };
        let insp = sheetcore::currency::inspect_number_format(&st.format);
        ctx.format_dlg.fmt_num_cat = insp.category;
        ctx.format_dlg.fmt_num_dec = insp.decimals;
        ctx.format_dlg.fmt_num_sep = insp.thousands_sep;
        ctx.format_dlg.fmt_num_neg = insp.neg_style;
        ctx.format_dlg.fmt_num_zero = insp.zero_mode;
        ctx.format_dlg.fmt_num_pct_style = insp.pct_style;
        ctx.format_dlg.fmt_num_sci_eng = insp.engineering;
        ctx.format_dlg.fmt_num_date_group = 0;
        ctx.format_dlg.fmt_num_special_group =
            sheetcore::number_format_catalog::match_special_format(&st.format)
                .map_or(sheetcore::number_format_catalog::SPECIAL_UNIT_GROUP_IDX, |(g, _)| g);
        ctx.format_dlg.fmt_num_sym = insp.currency_idx;
        ctx.format_dlg.fmt_num_cur_mode = insp.currency_mode;
        ctx.format_dlg.fmt_num_sym_search.clear();
        ctx.format_dlg.fmt_num_custom_search.clear();
        ctx.format_dlg.fmt_font_search.clear();
        ctx.format_dlg.fmt_border_style = 1;
        ctx.format_dlg.fmt_border_color = [0, 0, 0];
    }
    host.read_border_draft();
    let (has_any_styles, has_hidden_rows) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(ctx.sheet_idx);
        (
            !(sh.styles.is_empty() && sh.row_styles.is_empty() && sh.col_styles.is_empty()),
            !sh.hidden_rows.is_empty(),
        )
    };
    let filtered_rects = if has_any_styles && has_hidden_rows {
        Some(host.visible_rects_for_filter(&host.sel_rects()))
    } else {
        None
    };
    let primary_rect = (has_any_styles && !has_hidden_rows).then(|| host.sel_rect());
    {
        let ctx = host.ctx_mut();
        ctx.format_dlg.fmt_orig = ctx.format_dlg.fmt_state.clone();
        ctx.format_dlg.fmt_touched = FmtTouched::default();
        ctx.format_dlg.fmt_mixed = if !has_any_styles {
            FmtMixed::default()
        } else if let Some(rects) = filtered_rects.as_deref() {
            fmt_mixed_for_rects(ctx.wb, ctx.sheet_idx, rects)
        } else {
            let mut primary = primary_rect.unwrap();
            let sh = ctx.wb.sheet(ctx.sheet_idx);
            if primary.0 == primary.2
                && primary.1 == primary.3
                && !sh.merges.is_empty()
                && let Some(m) = sh.merge_at(primary.0, primary.1)
            {
                primary = m;
            }
            fmt_mixed_for_rect_iter(
                ctx.wb,
                ctx.sheet_idx,
                ctx.extra_sel.iter().copied().chain(std::iter::once(primary)),
            )
        };
        ctx.format_dlg.fmt_merge_pending = None;
        ctx.format_dlg.rich_edit_mode = false;
        ctx.format_dlg.fmt_dlg = true;
    }
}

/// 打开单元格格式对话框并直接切到指定的数字分类（如 `2`=货币、`3`=会计专用）。
pub(crate) fn open_format_dialog_on_cat(host: &mut impl CellStyleHost, cat: u8) {
    open_format_dialog(host);
    let ctx = host.ctx_mut();
    if ctx.format_dlg.fmt_num_cat != cat {
        ctx.format_dlg.fmt_num_cat = cat;
        if cat == 2 || cat == 3 {
            if ctx.format_dlg.fmt_num_sym == sheetcore::currency::CURRENCY_NONE_IDX {
                ctx.format_dlg.fmt_num_sym = sheetcore::currency::CURRENCY_CNY_IDX;
            }
            ctx.format_dlg.fmt_state.format = if cat == 2 {
                sheetcore::currency::build_currency_format(
                    ctx.format_dlg.fmt_num_sym,
                    ctx.format_dlg.fmt_num_cur_mode,
                    ctx.format_dlg.fmt_num_dec,
                    ctx.format_dlg.fmt_num_neg,
                )
            } else {
                sheetcore::currency::build_accounting_format(
                    ctx.format_dlg.fmt_num_sym,
                    ctx.format_dlg.fmt_num_cur_mode,
                    ctx.format_dlg.fmt_num_dec,
                )
            };
            ctx.format_dlg.fmt_touched.format = true;
        }
    }
}

#[cfg(test)]
pub(crate) fn fmt_mixed_for_rect(
    wb: &sheetcore::Workbook,
    sheet_idx: usize,
    r1: u32,
    c1: u32,
    r2: u32,
    c2: u32,
) -> FmtMixed {
    fmt_mixed_for_rects(wb, sheet_idx, &[(r1, c1, r2, c2)])
}

/// 轻量已见样式 ID 集合：`last_id` 单寄存器热命中 + 栈上 256-bit 位图零堆分配 + 超出 255 时惰性扩展。
struct SeenStyleIds {
    last_id: u16,
    inline: [u64; 4],
    overflow: Vec<u64>,
}

impl SeenStyleIds {
    #[inline]
    fn new(first_id: u16) -> Self {
        let mut s = Self {
            last_id: first_id,
            inline: [0; 4],
            overflow: Vec::new(),
        };
        s.mark_bit(first_id);
        s
    }

    #[inline]
    fn mark_bit(&mut self, id: u16) -> bool {
        let idx = id as usize;
        let word = idx >> 6;
        let mask = 1u64 << (idx & 63);
        if word < 4 {
            let slot = &mut self.inline[word];
            if (*slot & mask) != 0 {
                return false;
            }
            *slot |= mask;
            true
        } else {
            let ov_word = word - 4;
            if ov_word >= self.overflow.len() {
                self.overflow.resize(ov_word + 1, 0);
            }
            let slot = &mut self.overflow[ov_word];
            if (*slot & mask) != 0 {
                return false;
            }
            *slot |= mask;
            true
        }
    }

    #[inline]
    fn insert(&mut self, id: u16) -> bool {
        if id == self.last_id {
            return false;
        }
        self.last_id = id;
        self.mark_bit(id)
    }
}

/// 所有选区共用一组已比较的样式 ID。混合与否只取决于有效样式集合，重叠不改变结果。
fn fmt_mixed_for_rects(
    wb: &sheetcore::Workbook,
    sheet_idx: usize,
    rects: &[crate::selection_index::CellRect],
) -> FmtMixed {
    fmt_mixed_for_rect_iter(wb, sheet_idx, rects.iter().copied())
}

/// 零 `Vec` 分配选区迭代器版混合样式采样（供无筛选隐藏行场景直接借用 `extra_sel` 切片）。
fn fmt_mixed_for_rect_iter(
    wb: &sheetcore::Workbook,
    sheet_idx: usize,
    rects: impl IntoIterator<Item = crate::selection_index::CellRect>,
) -> FmtMixed {
    use crate::selection_index::{merge_intervals, normalize_rect};
    let mut m = FmtMixed::default();
    let sh = wb.sheet(sheet_idx);
    let has_cell_styles = !sh.styles.is_empty();
    let has_row_styles = !sh.row_styles.is_empty();
    let has_col_styles = !sh.col_styles.is_empty();
    if !has_cell_styles && !has_row_styles && !has_col_styles {
        return m;
    }
    let mut iter = rects.into_iter();
    let Some(first_rect) = iter.next() else {
        return m;
    };
    let (fr1, fc1, _, _) = normalize_rect(first_rect);
    let first_id = sh.style_of(fr1, fc1);
    let first = wb.styles.for_display(first_id);
    let (first_fill, first_pat_style, first_pat_color) =
        resolve_fill_and_pattern(&wb.styles, first_id);
    let mut seen_ids = SeenStyleIds::new(first_id);
    let mut record_id = |id: u16, m: &mut FmtMixed| -> bool {
        if !seen_ids.insert(id) {
            return false;
        }
        let s = wb.styles.for_display(id);
        let (cur_fill, cur_pat_style, cur_pat_color) =
            resolve_fill_and_pattern(&wb.styles, id);
        m.font |= s.font != first.font;
        m.size |= (s.size - first.size).abs() > f32::EPSILON;
        m.bold |= s.bold != first.bold;
        m.italic |= s.italic != first.italic;
        m.underline |= s.underline != first.underline;
        m.accounting_underline |= s.accounting_underline != first.accounting_underline;
        m.double_underline |= s.double_underline != first.double_underline;
        m.vertical_text |= s.vertical_text != first.vertical_text;
        m.strikethrough |= s.strikethrough != first.strikethrough;
        m.vert_align |= s.vert_align != first.vert_align;
        m.rotation |= s.rotation != first.rotation;
        m.color |= s.color != first.color;
        m.fill |= cur_fill != first_fill;
        m.pattern_style |= cur_pat_style != first_pat_style;
        m.pattern_color |= cur_pat_color != first_pat_color;
        m.halign |= s.halign != first.halign;
        m.valign |= s.valign != first.valign;
        m.wrap |= s.wrap != first.wrap;
        m.shrink_to_fit |= s.shrink_to_fit != first.shrink_to_fit;
        m.indent |= s.indent != first.indent;
        m.format |= s.format != first.format;
        for i in 0..4 {
            m.border[i] |= s.border[i] != first.border[i];
        }
        m.locked |= s.locked != first.locked;
        m.hidden |= s.hidden != first.hidden;
        m.font
            && m.size
            && m.bold
            && m.italic
            && m.underline
            && m.accounting_underline
            && m.double_underline
            && m.vertical_text
            && m.strikethrough
            && m.vert_align
            && m.rotation
            && m.color
            && m.fill
            && m.pattern_style
            && m.pattern_color
            && m.halign
            && m.valign
            && m.wrap
            && m.shrink_to_fit
            && m.indent
            && m.format
            && m.border.iter().all(|&b| b)
            && m.locked
            && m.hidden
    };

    // 对整行/列仅考察显式样式间的空档。每个空档都继承行样式，只有存在无行样式的
    // 行时才可能继承列样式。统一归并范围后再检查轴样式，避免每个选区都重扫整张表。
    let axes = has_row_styles || has_col_styles;
    let mut row_ranges = Vec::new();
    let mut col_ranges = Vec::new();
    let mut next_row: Option<std::collections::BTreeMap<u32, u32>> = None;
    let mut cached_col_style: Option<(u32, u16)> = None;
    let mut effective_style_fast = |r: u32, c: u32| -> u16 {
        if has_cell_styles
            && let Some(&id) = sh.styles.get(&sheetcore::model::CellRef::new(r, c))
        {
            return id;
        }
        if has_row_styles
            && let Some(&id) = sh.row_styles.get(&r)
        {
            return id;
        }
        if has_col_styles {
            if let Some((cc, cid)) = cached_col_style
                && cc == c
            {
                return cid;
            }
            let cid = sh.col_styles.get(&c).copied().unwrap_or(0);
            cached_col_style = Some((c, cid));
            return cid;
        }
        0
    };
    for rect in std::iter::once(first_rect).chain(iter) {
        let (r1, c1, r2, c2) = normalize_rect(rect);
        let area = (u64::from(r2 - r1) + 1) * (u64::from(c2 - c1) + 1);
        if area <= 256 {
            if !has_cell_styles && !has_row_styles {
                for c in c1..=c2 {
                    if record_id(sh.col_styles.get(&c).copied().unwrap_or(0), &mut m) {
                        return m;
                    }
                }
            } else if !has_cell_styles && !has_col_styles {
                for r in r1..=r2 {
                    if record_id(sh.row_styles.get(&r).copied().unwrap_or(0), &mut m) {
                        return m;
                    }
                }
            } else {
                for r in r1..=r2 {
                    for c in c1..=c2 {
                        if record_id(effective_style_fast(r, c), &mut m) {
                            return m;
                        }
                    }
                }
            }
            continue;
        }

        let mut gap = |top: u32, left: u32, bottom: u32, right: u32| {
            let count = sh.row_styles.count_in_range(top, bottom);
            if count > 0 {
                row_ranges.push((top, bottom));
            }
            if count < (bottom - top + 1) as usize {
                col_ranges.push((left, right));
            }
        };
        let mut explicit = 0u64;
        let mut all_mixed = false;
        let nr = next_row.get_or_insert_with(std::collections::BTreeMap::new);
        nr.clear();
        // visit_rect_style_runs 按行页递增，每列只保存下一段空档的起点。
        sh.styles.visit_rect_style_runs((r1, c1, r2, c2), |col, lo, hi, id| {
            if record_id(id, &mut m) {
                all_mixed = true;
                return std::ops::ControlFlow::Break(());
            }
            explicit += u64::from(hi - lo) + 1;
            if axes {
                let next = nr.entry(col).or_insert(r1);
                if *next < lo {
                    gap(*next, col, lo - 1, col);
                }
                *next = hi + 1;
            }
            std::ops::ControlFlow::Continue(())
        });
        if all_mixed {
            return m;
        }
        if explicit == area {
            continue;
        }
        if !axes {
            record_id(0, &mut m);
            continue;
        }
        let mut left = c1;
        for (&col, &next) in nr.iter() {
            if left < col {
                gap(r1, left, r2, col - 1);
            }
            if next <= r2 {
                gap(next, col, r2, col);
            }
            left = col + 1;
        }
        if left <= c2 {
            gap(r1, left, r2, c2);
        }
    }
    if !row_ranges.is_empty() {
        for (lo, hi) in merge_intervals(row_ranges) {
            for span in sh.row_styles.spans_in_range(lo, hi) {
                if record_id(span.style_id, &mut m) {
                    return m;
                }
            }
        }
    }
    // 工作表最多 16,384 列。归并后的每一列只读取一次，不展开整列的行数。
    for (left, right) in merge_intervals(col_ranges) {
        for col in left..=right {
            if record_id(sh.col_styles.get(&col).copied().unwrap_or(0), &mut m) {
                return m;
            }
        }
    }
    m
}

/// 格式对话框的“当前值”预览：用活动格真实值和草稿格式渲染。
#[allow(dead_code)]
pub(crate) fn format_dialog_preview(
    wb: &sheetcore::Workbook,
    sheet_idx: usize,
    sel: (u32, u32),
    format: &str,
) -> String {
    let sh = wb.sheet(sheet_idx);
    match sh.get_view(sel.0, sel.1) {
        Some(cv) => {
            let v = cv.value();
            sheetcore::style::format_value_in(wb.date_system, v.as_ref(), format)
        }
        None => sheetcore::style::format_value_in(
            wb.date_system,
            &sheetcore::model::Value::Empty,
            format,
        ),
    }
}

/// 格式对话框带着色与智能示例值的增强预览：返回 `(预览文本, 格式颜色, 是否使用了示例值)`。
/// 活动格非空时严格使用真实单元格值；活动格为空时按分类提供直观的金融/日期示例值，避免示例框空白。
pub(crate) fn format_dialog_sample_with_color(
    wb: &sheetcore::Workbook,
    sheet_idx: usize,
    sel: (u32, u32),
    cat: u8,
    special_group: usize,
    format: &str,
) -> (String, Option<[u8; 3]>, bool) {
    if let Some(cv) = wb.sheet(sheet_idx).get_view(sel.0, sel.1) {
        let real = cv.value();
        if !matches!(real.as_ref(), sheetcore::model::Value::Empty) {
            let text = sheetcore::style::format_value_in(wb.date_system, real.as_ref(), format);
            let color = sheetcore::style::format_color(real.as_ref(), format);
            return (text, color, false);
        }
    }
    let sample = match cat {
        4 => sheetcore::model::Value::Number(46095.56313657407), // 2026-03-14 13:30:55
        5 => sheetcore::model::Value::Number(1.563136574074074), // 37:30:55 / 13:30:55
        6 => sheetcore::model::Value::Number(0.1234),
        7 => sheetcore::model::Value::Number(0.25),
        8 => sheetcore::model::Value::Number(123456.78),
        9 => sheetcore::model::Value::Text("文本示例 00123".into()),
        10 => match special_group {
            0 => sheetcore::model::Value::Number(100080.0),
            5 => sheetcore::model::Value::Number(123_456_789.0),
            7 => sheetcore::model::Value::Number(138_0013_8000.0),
            _ => sheetcore::model::Value::Number(12345.67),
        },
        _ => sheetcore::model::Value::Number(12345.67),
    };
    let text = sheetcore::style::format_value_in(wb.date_system, &sample, format);
    let color = sheetcore::style::format_color(&sample, format);
    (text, color, true)
}

/// 取消格式对话框：草稿只存在于 `fmt_state`，不碰文档/撤销/脏标记。
pub(crate) fn cancel_format_dialog(format_dlg: &mut FormatDialogState) {
    format_dlg.fmt_merge_pending = None;
    format_dlg.rich_edit_mode = false;
    format_dlg.fmt_dlg = false;
}

/// 格式对话框（Ctrl+1）一次确认所提交的差异补丁，供 F4 重复使用。
#[derive(Clone)]
pub(crate) struct FormatDialogRepeat {
    pub(crate) st: FmtState,
    pub(crate) orig: FmtState,
    pub(crate) touched: FmtTouched,
    pub(crate) edited: [bool; 8],
    pub(crate) lines: [sheetcore::style::Border; 8],
    pub(crate) pen: sheetcore::style::Border,
}

impl std::fmt::Debug for FormatDialogRepeat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FormatDialogRepeat")
            .field("format", &self.st.format)
            .field("font", &self.st.font)
            .field("size", &self.st.size)
            .field("bold", &self.st.bold)
            .field("italic", &self.st.italic)
            .finish_non_exhaustive()
    }
}

/// 提交格式对话框：只覆盖用户改过的字段；未改直接确定不产生事务。
pub(crate) fn apply_format_dialog(host: &mut impl CellStyleHost) {
    let patch = {
        let ctx = host.ctx_mut();
        FormatDialogRepeat {
            st: ctx.format_dlg.fmt_state.clone(),
            orig: ctx.format_dlg.fmt_orig.clone(),
            touched: ctx.format_dlg.fmt_touched.clone(),
            edited: ctx.format_dlg.fmt_line_edits,
            lines: ctx.format_dlg.fmt_lines,
            pen: sheetcore::style::Border {
                style: ctx.format_dlg.fmt_border_style,
                color: ctx.format_dlg.fmt_border_color,
            },
        }
    };
    if !apply_format_dialog_patch(host, &patch) {
        return;
    }
    host.ctx_mut().format_dlg.rich_edit_mode = false;
    host.ctx_mut().format_dlg.fmt_dlg = false;
    commit_fmt_merge(host);
}

/// 将格式对话框的增量补丁应用到当前选区（供 `apply_format_dialog` 与 F4 重复共用）。
/// 返回 `false` 表示权限/锁门禁拒绝应用，对话框应保持打开。
pub(crate) fn apply_format_dialog_patch(
    host: &mut impl CellStyleHost,
    patch: &FormatDialogRepeat,
) -> bool {
    let st = &patch.st;
    let orig = &patch.orig;
    let touched = &patch.touched;
    let edited = patch.edited;
    let mut lines = patch.lines;
    let pen = patch.pen;
    let border_changed = st.border != orig.border || touched.border.iter().any(|x| *x);
    let want_font = st.font != orig.font || touched.font;
    let want_bold = st.bold != orig.bold || touched.bold;
    let want_italic = st.italic != orig.italic || touched.italic;
    let want_underline = st.underline != orig.underline || touched.underline;
    let want_accounting_u =
        st.accounting_underline != orig.accounting_underline || touched.accounting_underline;
    let want_double_u = st.double_underline != orig.double_underline || touched.double_underline;
    let want_vertical = st.vertical_text != orig.vertical_text || touched.vertical_text;
    let want_strike = st.strikethrough != orig.strikethrough || touched.strikethrough;
    let want_vert_align = st.vert_align != orig.vert_align || touched.vert_align;
    let want_rotation = st.rotation != orig.rotation || touched.rotation;
    let want_size = (st.size - orig.size).abs() > f32::EPSILON || touched.size;
    let want_color = st.color != orig.color || touched.color;
    let want_fill = st.fill != orig.fill || touched.fill;
    let want_kind = st.pattern_style != orig.pattern_style || touched.pattern_style;
    let want_ink = st.pattern_color != orig.pattern_color || touched.pattern_color;
    let fill_edit = FillEdit {
        background: want_fill.then_some(st.fill),
        kind: want_kind.then_some(st.pattern_style),
        foreground: want_ink.then_some(st.pattern_color),
    };
    let want_halign = st.halign != orig.halign || touched.halign;
    let want_valign = st.valign != orig.valign || touched.valign;
    let want_wrap = st.wrap != orig.wrap || touched.wrap;
    let want_shrink = st.shrink_to_fit != orig.shrink_to_fit || touched.shrink_to_fit;
    let want_indent = st.indent != orig.indent || touched.indent;
    let want_format = st.format != orig.format || touched.format;
    let want_locked = st.locked != orig.locked || touched.locked;
    let want_hidden = st.hidden != orig.hidden || touched.hidden;
    let inside_h_changed = touched.border_inside_h;
    let inside_v_changed = touched.border_inside_v;
    let non_prot_style_changed = edited[6]
        || edited[7]
        || border_changed
        || inside_h_changed
        || inside_v_changed
        || want_font
        || want_bold
        || want_italic
        || want_underline
        || want_accounting_u
        || want_double_u
        || want_vertical
        || want_strike
        || want_vert_align
        || want_rotation
        || want_size
        || want_color
        || want_fill
        || want_kind
        || want_ink
        || want_halign
        || want_valign
        || want_wrap
        || want_shrink
        || want_indent
        || want_format;
    let any_protected = {
        let ctx = host.ctx_mut();
        let si = ctx.sheet_idx;
        ctx.wb.sheet(si).protection.as_ref().is_some_and(|p| p.sheet)
            || (ctx.selected_sheets.len() > 1
                && ctx.selected_sheets.contains(&si)
                && ctx.selected_sheets.iter().any(|&osi| {
                    osi != si
                        && osi < ctx.wb.sheets.len()
                        && !ctx.wb.sheet(osi).is_hidden()
                        && ctx.wb.sheet(osi).protection.as_ref().is_some_and(|p| p.sheet)
                }))
    };
    if any_protected && (want_locked || want_hidden) && !non_prot_style_changed {
        *host.ctx_mut().status = "工作表已受保护，不能更改单元格锁定或隐藏公式属性".into();
        return false;
    }
    let want_locked = want_locked && !any_protected;
    let want_hidden = want_hidden && !any_protected;
    let style_changed = non_prot_style_changed || want_locked || want_hidden;

    if style_changed {
        let borders = st.border;
        let side_changed = [
            st.border[0] != orig.border[0] || touched.border[0],
            st.border[1] != orig.border[1] || touched.border[1],
            st.border[2] != orig.border[2] || touched.border[2],
            st.border[3] != orig.border[3] || touched.border[3],
        ];
        for (i, on) in borders
            .into_iter()
            .chain([st.border_inside_h, st.border_inside_v])
            .enumerate()
        {
            if !edited[i] {
                lines[i] = if on { pen } else { Default::default() };
            }
        }
        let font = st.font.clone();
        let format = st.format.clone();
        let bold = st.bold;
        let italic = st.italic;
        let underline = st.underline;
        let accounting_underline = st.accounting_underline;
        let double_underline = st.double_underline;
        let vertical_text = st.vertical_text;
        let strikethrough = st.strikethrough;
        let vert_align = st.vert_align;
        let rotation = st.rotation;
        let size = st.size;
        let color = st.color;
        let halign = st.halign;
        let valign = st.valign;
        let wrap = st.wrap;
        let shrink_to_fit = st.shrink_to_fit;
        let indent = st.indent;
        let locked = st.locked;
        let hidden = st.hidden;
        let any_border_edge =
            side_changed.iter().any(|&x| x) || inside_v_changed || inside_h_changed;
        let apply_non_edge = move |s: &mut sheetcore::style::CellStyle| {
            if edited[6] || edited[7] {
                let old = s.diagonal.as_ref();
                let up = if edited[6] {
                    lines[6].style != 0
                } else {
                    old.is_some_and(|d| d.up)
                };
                let down = if edited[7] {
                    lines[7].style != 0
                } else {
                    old.is_some_and(|d| d.down)
                };
                if !up && !down {
                    s.diagonal = None;
                } else if let Some(i) = [6, 7]
                    .into_iter()
                    .find(|&i| edited[i] && lines[i].style != 0)
                {
                    s.diagonal = Some(sheetcore::style_ext::DiagBorder {
                        style: sheetcore::style::Border::ooxml_name(lines[i].style).into(),
                        color: lines[i].color,
                        color_theme: None,
                        up,
                        down,
                    });
                } else if let Some(d) = &mut s.diagonal {
                    d.up = up;
                    d.down = down;
                }
            }
            if want_font { s.font = font.clone(); }
            if want_bold { s.bold = bold; }
            if want_italic { s.italic = italic; }
            if want_underline { s.underline = underline; }
            if want_accounting_u { s.accounting_underline = accounting_underline; }
            if want_double_u { s.double_underline = double_underline; }
            if want_vertical { s.vertical_text = vertical_text; }
            if want_strike { s.strikethrough = strikethrough; }
            if want_vert_align { s.vert_align = vert_align; }
            if want_rotation { s.rotation = rotation; }
            if want_size { s.size = size; }
            if want_color { s.color = color; }
            if want_halign { s.halign = halign; }
            if want_valign { s.valign = valign; }
            if want_wrap {
                s.wrap = wrap;
                if wrap && !want_shrink {
                    s.shrink_to_fit = false;
                }
            }
            if want_shrink {
                s.shrink_to_fit = shrink_to_fit;
                if shrink_to_fit && !want_wrap {
                    s.wrap = false;
                }
            }
            if want_indent { s.indent = indent; }
            if want_format { s.format = format.clone(); }
            if want_locked { s.locked = locked; }
            if want_hidden { s.hidden = hidden; }
            fill_edit.apply_to(s);
        };
        let before_id = host.ctx_mut().undo.top_undo_id();
        let applied = if !any_border_edge {
            apply_style_cached(host, apply_non_edge)
        } else {
            apply_style_rect_edges(host, move |s, edges| {
                for (i, at_edge) in edges.into_iter().enumerate() {
                    if at_edge && side_changed[i] {
                        s.border[i] = lines[i];
                    }
                    if !at_edge && i < 2 && inside_v_changed {
                        s.border[i] = lines[5];
                    }
                    if !at_edge && i >= 2 && inside_h_changed {
                        s.border[i] = lines[4];
                    }
                }
                apply_non_edge(s);
            })
        };
        if !applied {
            return false;
        }
        let after_id = host.ctx_mut().undo.top_undo_id();
        if after_id != before_id && (want_wrap || want_size || want_bold || want_indent || want_font) {
            let allow_grow = (want_wrap && wrap) || want_size || want_bold || want_indent || want_font;
            let allow_shrink = (want_wrap && !wrap) || want_size || want_bold || want_indent || want_font;
            host.sync_wrap_rows_after_style_edit(after_id, allow_grow, allow_shrink);
        }
        host.set_repeat_action(RepeatAction::FormatDialog(Box::new(patch.clone())));
        *host.ctx_mut().status = "已应用格式".into();
    } else {
        *host.ctx_mut().status = "格式未修改".into();
    }
    true
}

// ============================================================================
// 2. 数字格式小数位增减
// ============================================================================

/// 按 UTF-8 字节安全增减自定义数字格式的小数位：
/// - 支持多段格式（最多修改前 3 个数值段，不碰第 4 段文本格式）
/// - 跳过 `"..."` 字面量、`[...]` 颜色/条件段与 `\x`/`_x`/`*x` 转义
/// - 无小数点增加时插在最后一位整数占位符之后（如 `"0%"` -> `"0.0%"`、`"￥#,##0"` -> `"￥#,##0.0"`）
/// - 减至 0 位时连带去掉小数点（`"#,##0.0"` -> `"#,##0"`）
pub(crate) fn adjust_format_decimals(fmt: &str, delta: i32) -> Option<String> {
    if delta == 0 {
        return None;
    }
    // 按非引号内的 ';' 分段
    let mut sections: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut in_quote = false;
    let mut in_bracket = false;
    let mut chars = fmt.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        match ch {
            '\\' | '!' | '_' | '*' if !in_quote && !in_bracket => {
                let _ = chars.next();
            }
            '"' if !in_bracket => in_quote = !in_quote,
            '[' if !in_quote => in_bracket = true,
            ']' if !in_quote => in_bracket = false,
            ';' if !in_quote && !in_bracket => {
                sections.push(&fmt[start..i]);
                start = i + ch.len_utf8();
            }
            _ => {}
        }
    }
    sections.push(&fmt[start..]);

    let mut changed = false;
    let mut out_secs: Vec<String> = Vec::with_capacity(sections.len());
    for (idx, sec) in sections.iter().enumerate() {
        if idx >= 3 {
            out_secs.push((*sec).to_string());
            continue;
        }
        if let Some(updated) = adjust_section_decimals(sec, delta) {
            changed = true;
            out_secs.push(updated);
        } else {
            out_secs.push((*sec).to_string());
        }
    }
    if changed {
        Some(out_secs.join(";"))
    } else {
        None
    }
}

fn adjust_section_decimals(sec: &str, delta: i32) -> Option<String> {
    if sheetcore::style::is_fraction_section(sec) || sheetcore::style::is_date_format(sec) {
        return None;
    }
    let mut in_quote = false;
    let mut in_bracket = false;
    let mut dot_byte: Option<usize> = None;
    let mut last_int_digit_end: Option<usize> = None;
    let mut last_frac_digit_range: Option<(usize, usize)> = None;
    let mut frac_digits = 0usize;
    let mut chars = sec.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        match ch {
            '\\' | '!' | '_' | '*' if !in_quote && !in_bracket => {
                let _ = chars.next();
            }
            '"' if !in_bracket => in_quote = !in_quote,
            '[' if !in_quote => in_bracket = true,
            ']' if !in_quote => in_bracket = false,
            'e' | 'E' if !in_quote && !in_bracket && last_int_digit_end.is_some() => {
                let exponent = &sec.as_bytes()[i + 1..];
                if matches!(exponent, [b'+' | b'-', b'0' | b'#' | b'?', ..]) {
                    break;
                }
            }
            '.' if !in_quote && !in_bracket && dot_byte.is_none() => {
                dot_byte = Some(i);
            }
            '0' | '#' | '?' if !in_quote && !in_bracket => {
                let end = i + ch.len_utf8();
                if dot_byte.is_some() {
                    frac_digits += 1;
                    last_frac_digit_range = Some((i, end));
                } else {
                    last_int_digit_end = Some(end);
                }
            }
            _ => {}
        }
    }

    let mut s = sec.to_string();
    if let Some(dot) = dot_byte {
        if delta > 0 {
            let ins = last_frac_digit_range.map(|(_, e)| e).unwrap_or(dot + 1);
            s.insert(ins, '0');
            return Some(s);
        } else if frac_digits > 0 {
            if let Some((b0, b1)) = last_frac_digit_range {
                s.replace_range(b0..b1, "");
                if frac_digits == 1 {
                    s.remove(dot);
                }
                return Some(s);
            }
        }
        None
    } else if delta > 0 {
        let ins = last_int_digit_end?;
        s.insert_str(ins, ".0");
        Some(s)
    } else {
        None
    }
}

// ============================================================================
// 3. 清除选区、当前样式读取与批量样式/边框应用
// ============================================================================

/// 清除内容（保留格式，和 Excel「清除内容」一致）。
#[allow(dead_code)]
pub(crate) fn clear_selection(host: &mut impl CellStyleHost) {
    host.clear_selection_contents();
}

pub(crate) fn current_style_ref(
    wb: &sheetcore::Workbook,
    sheet_idx: usize,
    sel: (u32, u32),
) -> &sheetcore::style::CellStyle {
    let id = wb.sheet(sheet_idx).style_of(sel.0, sel.1);
    wb.styles.for_display(id)
}

pub(crate) fn current_style(
    wb: &sheetcore::Workbook,
    sheet_idx: usize,
    sel: (u32, u32),
) -> sheetcore::style::CellStyle {
    current_style_ref(wb, sheet_idx, sel).clone()
}

#[inline]
pub(crate) fn is_axis_rect((r1, c1, r2, c2): (u32, u32, u32, u32)) -> bool {
    sheetcore::transfer::covers_all_rows(r1, r2) || sheetcore::transfer::covers_all_columns(c1, c2)
}

/// Highest row with actual content, styling, filter, table, merge, or filter-hidden marker.
fn sheet_effective_max_row(sh: &sheetcore::Sheet) -> Option<u32> {
    [
        sh.used_bounds().map(|b| b.2),
        sh.styles.max_coords().map(|(r, _)| r),
        sh.row_styles.max_index(),
        sh.filters().map(|f| f.range.2).max(),
        sh.tables.iter().map(|t| t.range.2).max(),
        sh.max_merge_row(),
        sh.hidden_rows.intervals().last().map(|&(_, hi)| hi),
    ]
    .into_iter()
    .flatten()
    .max()
}

/// The original selection supplies axis intent. A finite tail that only
/// resembles a split full column must not be clipped to the used range.
fn visible_style_rects(sh: &sheetcore::Sheet, origins: &[StyleRect]) -> Vec<StyleRect> {
    let mut result = Vec::with_capacity(origins.len());
    let mut effective = None;
    for &(top, left, bottom, right) in origins {
        let full_column = sheetcore::transfer::covers_all_rows(top, bottom);
        let long_row_tail = sheetcore::transfer::covers_all_columns(left, right)
            && bottom == sheetcore::sync::MAX_ROWS - 1
            && bottom - top >= 1_000_000;
        let mut append = |mut part: StyleRect| {
            // Keep the existing sparse tail policy only for true axes.
            if part.0 > 0 && part.2 >= 1_000_000 && (full_column || long_row_tail) {
                let Some(bound) = *effective.get_or_insert_with(|| sheet_effective_max_row(sh))
                else {
                    return;
                };
                if part.0 > bound {
                    return;
                }
                part.2 = part.2.min(bound);
            }
            result.push(part);
        };
        if sh.hidden_rows.intersects_range(top, bottom) {
            let rows = sheetcore::transfer::MappedRows::visible_in_range(
                sh,
                top,
                bottom,
                sheetcore::transfer::RowFilterMode::FilterHiddenOnly,
            );
            for rect in rows.rects(left, right) {
                append(rect);
            }
        } else {
            append((top, left, bottom, right));
        }
    }
    result
}

fn merge_inclusive_intervals(intervals: &mut Vec<(u32, u32)>) {
    if intervals.len() <= 1 {
        return;
    }
    intervals.sort_unstable();
    let mut write = 0usize;
    for read in 1..intervals.len() {
        let (lo, hi) = intervals[read];
        if lo <= intervals[write].1.saturating_add(1) {
            intervals[write].1 = intervals[write].1.max(hi);
        } else {
            write += 1;
            intervals[write] = (lo, hi);
        }
    }
    intervals.truncate(write + 1);
}

fn classify_axis_rects(
    rects: &[(u32, u32, u32, u32)],
) -> (bool, Vec<(u32, u32)>, Vec<(u32, u32)>, Vec<(u32, u32, u32, u32)>) {
    let mut full_sheet = false;
    let mut full_cols = Vec::new();
    let mut full_rows = Vec::new();
    let mut other_rects = Vec::new();
    for &(r1, c1, r2, c2) in rects {
        let whole_col = sheetcore::transfer::covers_all_rows(r1, r2);
        let whole_row = sheetcore::transfer::covers_all_columns(c1, c2);
        if whole_col && whole_row {
            full_sheet = true;
        } else if whole_col {
            full_cols.push((c1, c2));
        } else if whole_row {
            full_rows.push((r1, r2));
        } else {
            other_rects.push((r1, c1, r2, c2));
        }
    }
    if full_sheet {
        full_cols.clear();
        full_rows.clear();
        other_rects.clear();
    } else {
        merge_inclusive_intervals(&mut full_cols);
        merge_inclusive_intervals(&mut full_rows);
    }
    (full_sheet, full_cols, full_rows, other_rects)
}

fn axis_lock_and_preflight(
    host: &mut impl CellStyleHost,
    si: usize,
    rects: &[(u32, u32, u32, u32)],
    full_sheet: bool,
    full_cols: &[(u32, u32)],
    full_rows: &[(u32, u32)],
    other_rects: &[(u32, u32, u32, u32)],
) -> bool {
    let mut check_rects: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(rects.len());
    if full_sheet {
        check_rects.push((
            0,
            0,
            sheetcore::sync::MAX_ROWS - 1,
            sheetcore::sync::MAX_COLS - 1,
        ));
    } else {
        for &(c1, c2) in full_cols {
            check_rects.push((0, c1, sheetcore::sync::MAX_ROWS - 1, c2));
        }
        for &(r1, r2) in full_rows {
            check_rects.push((r1, 0, r2, sheetcore::sync::MAX_COLS - 1));
        }
        check_rects.extend_from_slice(other_rects);
    }
    for rect in check_rects {
        if let Some((holder, lr, lc)) = host.lock_conflict_rect(si, rect) {
            *host.ctx_mut().status = format!(
                "{holder} 正在编辑 {}，不能设置格式",
                sheetcore::cell_name(lr, lc)
            );
            return false;
        }
    }
    host.write_preflight_on_op(
        si,
        &[],
        "设置格式",
        Some(sheetcore::protection::ProtOp::FormatCells),
    )
}

fn rect_area_sum(rects: &[StyleRect]) -> u64 {
    rects
        .iter()
        .map(|&(a, b, c, d)| u64::from(c - a + 1) * u64::from(d - b + 1))
        .fold(0, u64::saturating_add)
}

struct StylePlan {
    sheet: usize,
    rects: Vec<StyleRect>,
    full_sheet: bool,
    full_cols: Vec<(u32, u32)>,
    full_rows: Vec<(u32, u32)>,
    finite: Vec<StyleRect>,
    protected: bool,
    protect_rows: bool,
}

fn crossings_fit(
    ctx: &CellStyleCtx<'_>,
    si: usize,
    whole: bool,
    rows: &[(u32, u32)],
    cols: &[(u32, u32)],
    limit: u64,
) -> bool {
    if whole {
        return true;
    }
    let sheet = ctx.wb.sheet(si);
    let count = |ranges: &[(u32, u32)]| ranges.iter()
        .map(|&(first, last)| u64::from(last - first) + 1).sum::<u64>();
    count(rows) * sheet.col_styles.len() as u64 + count(cols) * sheet.row_styles.len() as u64 <= limit
}

fn crossing_limit_message(protected: bool) -> String {
    if protected {
        return protected_axis::LIMIT_MESSAGE.into();
    }
    crate::i18n::pick(
        "整行和整列格式交点过多，请分批设置",
        "Too many row and column style intersections. Apply in smaller groups.",
    )
    .into()
}

impl StylePlan {
    fn finite_cells(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.finite.iter().flat_map(|&(a, b, c, d)| {
            (a..=c).flat_map(move |r| (b..=d).map(move |col| (r, col)))
        })
    }

    fn new(sheet: usize, rects: Vec<StyleRect>) -> Self {
        let (full_sheet, full_cols, full_rows, mut finite) = classify_axis_rects(&rects);
        if !finite.is_empty() && (!full_rows.is_empty() || !full_cols.is_empty()) {
            let mut axes: Vec<_> = full_rows
                .iter()
                .map(|&(a, b)| (a, 0, b, sheetcore::sync::MAX_COLS - 1))
                .collect();
            axes.extend(
                full_cols
                    .iter()
                    .map(|&(a, b)| (0, a, sheetcore::sync::MAX_ROWS - 1, b)),
            );
            finite = finite
                .into_iter()
                .flat_map(|rc| subtract_rects_disjoint(rc, &axes))
                .collect();
        }
        finite = normalize_disjoint_rects(&finite);
        Self {
            sheet,
            rects,
            full_sheet,
            full_cols,
            full_rows,
            finite,
            protected: false,
            protect_rows: false,
        }
    }

    fn preflight(
        &mut self,
        host: &mut impl CellStyleHost,
        f: StyleEdit<'_>,
        uniform: bool,
    ) -> bool {
        let si = self.sheet;
        if !axis_lock_and_preflight(
            host,
            si,
            &self.rects,
            self.full_sheet,
            &self.full_cols,
            &self.full_rows,
            &self.finite,
        ) {
            return false;
        }
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        if !crossings_fit(
            &ctx,
            si,
            self.full_sheet,
            &self.full_rows,
            &self.full_cols,
            sheetcore::undo::MAX_DENSE_RECT_KEYS as u64,
        ) {
            *ctx.status = crossing_limit_message(sh.protection.as_ref().is_some_and(|p| p.sheet));
            return false;
        }
        let Some(p) = sh.protection.as_ref().filter(|p| p.sheet) else {
            return true;
        };
        self.protected = true;
        use sheetcore::protection::ProtOp;
        if !p.can(ProtOp::FormatCells)
            || ((self.full_sheet || !self.full_rows.is_empty()) && !p.can(ProtOp::FormatRows))
            || ((self.full_sheet || !self.full_cols.is_empty()) && !p.can(ProtOp::FormatColumns))
        {
            *ctx.status = "工作表保护未允许设置所选行或列的格式".into();
            return false;
        }
        self.protect_rows =
            !sh.col_styles.is_empty() && (self.full_sheet || !self.full_rows.is_empty());
        if self.protect_rows {
            let mut cache = HashMap::new();
            let rows = self
                .full_sheet
                .then(|| sh.row_styles.keys().copied())
                .into_iter()
                .flatten()
                .chain(self.full_rows.iter().flat_map(|&(a, b)| a..=b))
                .map(|row| {
                    let old_id = sh.row_styles.get(&row).copied().unwrap_or(0);
                    let estimate = || {
                        let old = ctx.wb.styles.get(old_id);
                        let mut requested = old.clone();
                        f(&mut requested, row, 0);
                        (
                            protected_axis::has_sanitized_default(
                                old,
                                Some(&requested),
                                ctx.wb.styles.get(0),
                            ),
                            requested.font.len() + requested.format.len(),
                        )
                    };
                    let (default, len) = if uniform {
                        *cache.entry(old_id).or_insert_with(estimate)
                    } else {
                        estimate()
                    };
                    (row, default, len)
                });
            if protected_axis::exceeds_budget(ctx.wb, si, rows) {
                *ctx.status = protected_axis::LIMIT_MESSAGE.into();
                return false;
            }
        }
        true
    }

    // Keep axis defaults sparse. Process all finite strips separately, including
    // large ones in mixed selections. Neither helper's key limit is a write limit.
    fn apply(
        &self,
        host: &mut impl CellStyleHost,
        f: StyleEdit<'_>,
        uniform: Option<UniformEdit<'_>>,
    ) -> bool {
        let si = self.sheet;
        let wb = host.ctx_mut().wb;
        let mut corrected = false;
        if self.full_sheet || !self.full_cols.is_empty() || !self.full_rows.is_empty() {
            let before = (!self.full_sheet
                && (!self.full_rows.is_empty() && !wb.sheet(si).col_styles.is_empty()
                    || !self.full_cols.is_empty() && !wb.sheet(si).row_styles.is_empty()))
            .then(|| wb.sheet(si).clone());
            let applied = if let Some(g) = uniform {
                wb.apply_axis_style_uniform_to_sheet(
                    si,
                    self.full_sheet,
                    &self.full_cols,
                    &self.full_rows,
                    &[],
                    self.protected,
                    self.protect_rows,
                    false,
                    g,
                )
            } else {
                wb.apply_axis_style_xy_to_sheet(
                    si,
                    self.full_sheet,
                    &self.full_cols,
                    &self.full_rows,
                    &[],
                    self.protected,
                    self.protect_rows,
                    false,
                    f,
                )
            };
            let mut intersections = protected_axis::ProtectedRowIntersections::default();
            if self.protect_rows && !applied.pending_intersections.is_empty() {
                let mut cols = applied.col_styles_before;
                if let Some(prev) = &mut cols {
                    wb.swap_sheet_col_styles(si, prev);
                }
                for (r, old, id) in applied.pending_intersections {
                    intersections.preserve(wb, si, r, old, id);
                }
                if let Some(prev) = &mut cols {
                    wb.swap_sheet_col_styles(si, prev);
                }
            }
            corrected = !intersections.is_empty();
            if let Some(prior) = before {
                wb.remap_axis_crossings(
                    si,
                    &prior,
                    &self.full_rows,
                    &self.full_cols,
                    self.protected,
                    false,
                    f,
                );
            }
        }
        if self.finite.is_empty() {
            return corrected;
        }
        if let Some(mut g) = uniform {
            let mut cache = sheetcore::model::StyleRemapCache::new(&wb.styles);
            for &rect in &self.finite {
                wb.remap_sheet_style_rect_cached(si, rect, &mut cache, &mut g);
            }
        } else {
            wb.apply_disjoint_style_rects_xy(si, &self.finite, f);
        }
        corrected
    }
}

/// Save the affected pages only when the operation might exhaust the table.
/// For a failed remap, restore all pages and the table before history or wire.
struct StyleBudget {
    saved: Option<(sheetcore::style::StyleTable, Vec<(usize, sheetcore::Sheet)>)>,
}

impl StyleBudget {
    fn capture(
        wb: &sheetcore::Workbook,
        sheets: impl IntoIterator<Item = usize>,
        bound: u64,
    ) -> Self {
        let remaining = (u16::MAX as usize).saturating_sub(wb.styles.len());
        Self {
            saved: (bound > remaining as u64).then(|| (
                wb.styles.clone(),
                sheets.into_iter().map(|si| (si, wb.sheet(si).clone())).collect(),
            )),
        }
    }

    fn verify(self, mut ctx: CellStyleCtx<'_>) -> bool {
        self.accept(&mut ctx)
    }

    fn accept(self, ctx: &mut CellStyleCtx<'_>) -> bool {
        if let Some((styles, sheets)) = self.saved
            && ctx.wb.styles.allocation_failures() != styles.allocation_failures()
        {
            for (si, sheet) in sheets {
                ctx.wb.sheets[si] = sheet;
            }
            ctx.wb.styles = styles;
            *ctx.status = crate::i18n::pick(
                "工作簿格式数量已达上限，未更改选区。请先减少不同的格式",
                "Workbook style limit reached. Reduce the number of distinct styles and try again.",
            )
            .into();
            return false;
        }
        true
    }
}

fn apply_axis_style_offline(
    host: &mut impl CellStyleHost,
    rects: &[StyleRect],
    f: StyleEdit<'_>,
    uniform: Option<UniformEdit<'_>>,
) -> bool {
    if host.should_queue_rejoin_outbox() {
        *host.ctx_mut().status = "与宿主的连接已中断，整行或整列格式需要在重连后设置".into();
        return false;
    }
    let si = host.ctx_mut().sheet_idx;
    let mut plan = StylePlan::new(si, rects.to_vec());
    if !plan.preflight(host, f, uniform.is_some()) {
        return false;
    }
    let (before, corrected, focus, recalc) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si).clone();
        let budget = StyleBudget::capture(ctx.wb, [si], u64::MAX);
        let corrected = plan.apply(host, f, uniform);
        if !budget.verify(host.ctx_mut()) {
            return false;
        }
        let ctx = host.ctx_mut();
        let recalc = if ctx.wb.precision_as_displayed {
            sheetcore::tx::RecalcScope::Full
        } else {
            sheetcore::tx::RecalcScope::None
        };
        (sh, corrected, (si, ctx.sel.0, ctx.sel.1), recalc)
    };
    let label = if corrected {
        protected_axis::UNDO_LABEL
    } else {
        "设置格式"
    };
    if let Some(id) = host.commit_cow_batch_tx(label, si, &before, focus, recalc, false) {
        host.audit_note_style_rects("设置整行/整列格式", si, rects, Some(id));
    }
    true
}

/// 对选区每个格子套用坐标无关的样式改动：建立 `old_id -> new_id` 缓存，
/// 走页/块级 `CellStyles` 样式重映射 + `commit_cow_batch_tx`，
/// 彻底解除单人模式 20 万格刷格式上限并加速全表/整列/整行格式化。
pub(crate) fn apply_style<F: Fn(&mut sheetcore::style::CellStyle)>(
    host: &mut impl CellStyleHost,
    f: F,
) {
    let _ = apply_style_cached(host, f);
}

/// 坐标无关批量样式入口并返回是否通过预检（供 AI `style_range` 复用统一轴/块级路径）。
pub(crate) fn apply_style_uniform<F: Fn(&mut sheetcore::style::CellStyle)>(
    host: &mut impl CellStyleHost,
    f: F,
) -> bool {
    apply_style_cached(host, f)
}

/// 对非整行/整列可见选区执行与 `apply_style_cached` / `apply_style_rect_edges` 一致的
/// 权限、依赖图、保护锁定与协作租约预检（零坐标展开）。
pub(crate) fn preflight_style_non_axis_rects(
    host: &mut impl CellStyleHost,
    rects: &[(u32, u32, u32, u32)],
) -> bool {
    if rects.is_empty() {
        *host.ctx_mut().status = "选区内没有可见单元格，未设置样式".into();
        return false;
    }
    let (si, deps_pending, prot_denied) = {
        let ctx = host.ctx_mut();
        let si = ctx.sheet_idx;
        let prot_denied = ctx
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet && !p.can(sheetcore::protection::ProtOp::FormatCells));
        (si, ctx.deps_pending, prot_denied)
    };
    if deps_pending {
        *host.ctx_mut().status = "大型工作簿正在后台构建依赖图，请稍候再编辑".into();
        return false;
    }
    if prot_denied {
        *host.ctx_mut().status =
            "工作表受保护：未授予「设置单元格格式」权限，不能设置单元格格式".into();
        return false;
    }
    if !host.write_preflight_on_op(
        si,
        &[],
        "设置格式",
        Some(sheetcore::protection::ProtOp::FormatCells),
    ) {
        return false;
    }
    for &rect in rects {
        if let Some((holder, row, col)) = host.lock_conflict_rect(si, rect) {
            *host.ctx_mut().status = format!(
                "{holder} 正在编辑 {}，不能设置格式",
                sheetcore::cell_name(row, col)
            );
            return false;
        }
    }
    true
}

/// 提交后台已重映射完成的单人/离线样式工作表与样式表：复核预检，走统一 `commit_cow_batch_tx`
/// 事务入口（自动处理撤销、脏标记、版本、按显示精度重算与审计），并将旧页交由后台释放队列。
pub(crate) fn commit_prepared_offline_style_sheet(
    host: &mut impl CellStyleHost,
    si: usize,
    prepared_sheet: sheetcore::Sheet,
    prepared_styles: sheetcore::style::StyleTable,
    rects: &[(u32, u32, u32, u32)],
    focus: (usize, u32, u32),
    label: &str,
) -> bool {
    if host.has_net() || !preflight_style_non_axis_rects(host, rects) {
        crate::recalc_sched::dispose_large_value((prepared_sheet, prepared_styles));
        return false;
    }
    let (before_sheet, old_styles, recalc) = {
        let ctx = host.ctx_mut();
        if si >= ctx.wb.sheets.len() {
            crate::recalc_sched::dispose_large_value((prepared_sheet, prepared_styles));
            return false;
        }
        let before_sheet = ctx.wb.sheet(si).clone();
        ctx.wb.sheets[si] = prepared_sheet;
        let old_styles = std::mem::replace(&mut ctx.wb.styles, prepared_styles);
        let recalc = if ctx.wb.precision_as_displayed {
            sheetcore::tx::RecalcScope::Full
        } else {
            sheetcore::tx::RecalcScope::None
        };
        (before_sheet, old_styles, recalc)
    };
    let committed = host.commit_cow_batch_tx(label, si, &before_sheet, focus, recalc, false);
    if let Some(undo_id) = committed {
        host.audit_note_style_rects(label, si, rects, Some(undo_id));
    }
    crate::recalc_sched::dispose_large_value((before_sheet, old_styles));
    true
}

/// Compact read-only two-tier row-interval index over selection rects for O(log K) overlap queries.
/// Splits short (`<= 64` rows) and tall (`> 64` rows) rects so combining a whole-column selection
/// with thousands of single-row selections never saturates the short tier's `prefix_max_r2`.
struct SelRectLookup {
    bbox: (u32, u32, u32, u32),
    short: Vec<(u32, u32, u32, u32)>,
    short_prefix_max_r2: Vec<u32>,
    tall: Vec<(u32, u32, u32, u32)>,
    tall_prefix_max_r2: Vec<u32>,
}

impl SelRectLookup {
    const SHORT_MAX_SPAN: u32 = 64;

    fn build_tier(rects: &mut [(u32, u32, u32, u32)]) -> Vec<u32> {
        rects.sort_unstable_by_key(|&(r1, c1, r2, c2)| (r1, c1, r2, c2));
        let mut prefix_max_r2 = Vec::with_capacity(rects.len());
        let mut cur_max_r2 = 0u32;
        for &(_, _, r2, _) in rects.iter() {
            cur_max_r2 = cur_max_r2.max(r2);
            prefix_max_r2.push(cur_max_r2);
        }
        prefix_max_r2
    }

    #[inline]
    fn tier_overlaps(
        sorted: &[(u32, u32, u32, u32)],
        prefix_max_r2: &[u32],
        mr1: u32,
        mc1: u32,
        mr2: u32,
        mc2: u32,
    ) -> bool {
        if sorted.is_empty() {
            return false;
        }
        let start = prefix_max_r2.partition_point(|&end| end < mr1);
        let end = sorted.partition_point(|r| r.0 <= mr2);
        if start >= end {
            return false;
        }
        sorted[start..end]
            .iter()
            .any(|&(sr1, sc1, sr2, sc2)| mr1 <= sr2 && mr2 >= sr1 && mc1 <= sc2 && mc2 >= sc1)
    }

    fn new(rects: &[(u32, u32, u32, u32)]) -> Option<Self> {
        if rects.is_empty() {
            return None;
        }
        let mut min_r = u32::MAX;
        let mut min_c = u32::MAX;
        let mut max_r = 0u32;
        let mut max_c = 0u32;
        let mut short = Vec::new();
        let mut tall = Vec::new();
        for &(a, b, c, d) in rects {
            let (r1, r2) = (a.min(c), a.max(c));
            let (c1, c2) = (b.min(d), b.max(d));
            min_r = min_r.min(r1);
            min_c = min_c.min(c1);
            max_r = max_r.max(r2);
            max_c = max_c.max(c2);
            if r2 - r1 <= Self::SHORT_MAX_SPAN {
                short.push((r1, c1, r2, c2));
            } else {
                tall.push((r1, c1, r2, c2));
            }
        }
        let short_prefix_max_r2 = Self::build_tier(&mut short);
        let tall_prefix_max_r2 = Self::build_tier(&mut tall);
        Some(Self {
            bbox: (min_r, min_c, max_r, max_c),
            short,
            short_prefix_max_r2,
            tall,
            tall_prefix_max_r2,
        })
    }

    fn overlaps(&self, mr1: u32, mc1: u32, mr2: u32, mc2: u32) -> bool {
        let (mr1, mr2) = (mr1.min(mr2), mr1.max(mr2));
        let (mc1, mc2) = (mc1.min(mc2), mc1.max(mc2));
        if mr1 > self.bbox.2 || mr2 < self.bbox.0 || mc1 > self.bbox.3 || mc2 < self.bbox.1 {
            return false;
        }
        Self::tier_overlaps(&self.short, &self.short_prefix_max_r2, mr1, mc1, mr2, mc2)
            || Self::tier_overlaps(&self.tall, &self.tall_prefix_max_r2, mr1, mc1, mr2, mc2)
    }
}

/// Subtract `cut` from `base`, appending up to 4 pairwise-disjoint sub-rectangles to `out`.
fn rect_diff_disjoint(
    base: (u32, u32, u32, u32),
    cut: (u32, u32, u32, u32),
    out: &mut Vec<(u32, u32, u32, u32)>,
) {
    let (r1, c1, r2, c2) = base;
    let (cr1, cc1, cr2, cc2) = cut;
    if r2 < cr1 || r1 > cr2 || c2 < cc1 || c1 > cc2 {
        out.push(base);
        return;
    }
    let ir1 = r1.max(cr1);
    let ir2 = r2.min(cr2);
    let ic1 = c1.max(cc1);
    let ic2 = c2.min(cc2);
    if r1 < ir1 {
        out.push((r1, c1, ir1 - 1, c2));
    }
    if ir2 < r2 {
        out.push((ir2 + 1, c1, r2, c2));
    }
    if c1 < ic1 {
        out.push((ir1, c1, ir2, ic1 - 1));
    }
    if ic2 < c2 {
        out.push((ir1, ic2 + 1, ir2, c2));
    }
}

/// Subtract all rectangles in `cuts` from `base`, returning pairwise-disjoint sub-rectangles.
fn subtract_rects_disjoint(
    base: (u32, u32, u32, u32),
    cuts: &[(u32, u32, u32, u32)],
) -> Vec<(u32, u32, u32, u32)> {
    let mut cur = vec![base];
    let mut next = Vec::new();
    for &cut in cuts {
        next.clear();
        for r in cur.drain(..) {
            rect_diff_disjoint(r, cut, &mut next);
        }
        std::mem::swap(&mut cur, &mut next);
        if cur.is_empty() {
            break;
        }
    }
    cur
}

/// Normalize an arbitrary list of (possibly overlapping) rectangles into pairwise-disjoint
/// rectangles covering the exact same set of cells.
fn normalize_disjoint_rects(rects: &[(u32, u32, u32, u32)]) -> Vec<(u32, u32, u32, u32)> {
    if rects.len() <= 1 || crate::selection_index::rects_are_pairwise_disjoint(rects) {
        return rects.to_vec();
    }
    let mut disjoint: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(rects.len());
    for &raw in rects {
        let rect = (
            raw.0.min(raw.2),
            raw.1.min(raw.3),
            raw.0.max(raw.2),
            raw.1.max(raw.3),
        );
        let pieces = subtract_rects_disjoint(rect, &disjoint);
        disjoint.extend(pieces);
    }
    disjoint
}

fn apply_style_cached<F: Fn(&mut sheetcore::style::CellStyle)>(
    host: &mut impl CellStyleHost,
    f: F,
) -> bool {
    // An unstyled XLSX cell is stored as style 0, but its font comes from
    // cellXfs[0]. Derive edits from that font without materializing an explicit
    // style on a no-op. This also covers the cached rectangle and axis paths.
    let implicit = {
        let ctx = host.ctx_mut();
        let raw = ctx.wb.styles.get(0);
        let displayed = ctx.wb.styles.for_display(0);
        (!std::ptr::eq(raw, displayed)).then(|| (raw.clone(), displayed.clone()))
    };
    let Some((raw, displayed)) = implicit else {
        return apply_style_cached_dyn(host, &f);
    };
    apply_style_cached_dyn(host, &|style| {
        if *style == raw {
            let mut next = displayed.clone();
            f(&mut next);
            if next != displayed {
                *style = next;
            }
        } else {
            f(style);
        }
    })
}

pub(crate) fn stepped_font_size(current: f32, delta: f32) -> f32 {
    if delta > 0.0 {
        (current + delta).min(409.0).max(current)
    } else {
        (current + delta).max(6.0).min(current)
    }
}

/// `apply_style_cached` 的内核。闭包类型在这里截断，否则每个格式按钮都会让整条样式重映射链
/// （含 `sheetcore` 的页级循环）各编译一份。大选区只在样式缓存未命中时调用闭包，动态调用不进逐格循环。
fn apply_style_cached_dyn(
    host: &mut impl CellStyleHost,
    mut f: &dyn Fn(&mut sheetcore::style::CellStyle),
) -> bool {
    {
        let ctx = host.ctx_mut();
        if ctx.deps_pending {
            *ctx.status = "大型工作簿正在后台构建依赖图，请稍候再编辑".into();
            return false;
        }
    }
    if has_visible_grouped_extra_sheets(&host.ctx_mut()) {
        return apply_grouped_styles(host, &|st, _, _| f(st), Some(f), None);
    }
    let sel_rects = host.sel_rects();
    let rects = {
        let ctx = host.ctx_mut();
        visible_style_rects(ctx.wb.sheet(ctx.sheet_idx), &sel_rects)
    };
    if rects.is_empty() {
        return false;
    }
    let prot_denied = {
        let ctx = host.ctx_mut();
        ctx.wb
            .sheet(ctx.sheet_idx)
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet && !p.can(sheetcore::protection::ProtOp::FormatCells))
    };
    if prot_denied {
        *host.ctx_mut().status =
            "工作表受保护：未授予「设置单元格格式」权限，不能设置单元格格式".into();
        return false;
    }
    if !host.has_net() && rects.iter().any(|&rc| is_axis_rect(rc)) {
        return apply_axis_style_offline(host, &rects, &|st, _, _| f(st), Some(f));
    }
    let disjoint_rects = if !host.has_net() {
        normalize_disjoint_rects(&rects)
    } else {
        rects.clone()
    };
    let total: u64 = disjoint_rects
        .iter()
        .map(|&(r1, c1, r2, c2)| u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1))
        .fold(0u64, |a, b| a.saturating_add(b));
    if !host.has_net() && total > 1_024 {
        let si = host.ctx_mut().sheet_idx;
        for &rect in &disjoint_rects {
            if let Some((holder, row, col)) = host.lock_conflict_rect(si, rect) {
                *host.ctx_mut().status = format!(
                    "{holder} 正在编辑 {}，不能设置格式",
                    sheetcore::cell_name(row, col)
                );
                return false;
            }
        }
        let (before_sheet, focus, recalc) = {
            let ctx = host.ctx_mut();
            let before_sheet = ctx.wb.sheet(si).clone();
            let budget = StyleBudget::capture(ctx.wb, [si], total.min(ctx.wb.styles.len() as u64));
            let mut cache = sheetcore::model::StyleRemapCache::new(&ctx.wb.styles);
            for &rect in &disjoint_rects {
                ctx.wb.remap_sheet_style_rect_cached(si, rect, &mut cache, &mut f);
            }
            if !budget.verify(ctx) { return false; }
            let ctx = host.ctx_mut();
            let focus = (si, ctx.sel.0, ctx.sel.1);
            let recalc = if ctx.wb.precision_as_displayed {
                sheetcore::tx::RecalcScope::Full
            } else {
                sheetcore::tx::RecalcScope::None
            };
            (before_sheet, focus, recalc)
        };
        if let Some(id) = host.commit_cow_batch_tx("设置格式", si, &before_sheet, focus, recalc, false) {
            host.audit_note_style_rects("设置格式", si, &disjoint_rects, Some(id));
        }
        return true;
    }
    let per_cell: &dyn Fn(&mut sheetcore::style::CellStyle, u32, u32) = &|st, _r, _c| f(st);
    apply_style_xy(host, per_cell)
}

/// Decompose a visible rect `(vr1, vc1, vr2, vc2)` against its owning selection rect
/// `(t, l, b, right)` into at most 9 disjoint sub-rectangles, each carrying a constant
/// `[at_left, at_right, at_top, at_bottom]` edge mask for O(pages) slab-level style remapping.
pub(crate) fn decompose_rect_edge_bands(
    outer: (u32, u32, u32, u32),
    vis: (u32, u32, u32, u32),
) -> Vec<((u32, u32, u32, u32), [bool; 4])> {
    let (t, l, b, right) = outer;
    let (vr1, vc1, vr2, vc2) = vis;
    let mut row_bands: [(u32, u32, bool, bool); 3] = [(0, 0, false, false); 3];
    let mut rn = 0usize;
    if vr1 <= t && t <= vr2 {
        row_bands[rn] = (t, t, true, t == b);
        rn += 1;
    }
    if t.saturating_add(1) < b {
        let ir1 = vr1.max(t + 1);
        let ir2 = vr2.min(b - 1);
        if ir1 <= ir2 {
            row_bands[rn] = (ir1, ir2, false, false);
            rn += 1;
        }
    }
    if b > t && vr1 <= b && b <= vr2 {
        row_bands[rn] = (b, b, false, true);
        rn += 1;
    }

    let mut col_bands: [(u32, u32, bool, bool); 3] = [(0, 0, false, false); 3];
    let mut cn = 0usize;
    if vc1 <= l && l <= vc2 {
        col_bands[cn] = (l, l, true, l == right);
        cn += 1;
    }
    if l.saturating_add(1) < right {
        let ic1 = vc1.max(l + 1);
        let ic2 = vc2.min(right - 1);
        if ic1 <= ic2 {
            col_bands[cn] = (ic1, ic2, false, false);
            cn += 1;
        }
    }
    if right > l && vc1 <= right && right <= vc2 {
        col_bands[cn] = (right, right, false, true);
        cn += 1;
    }

    let mut out = Vec::with_capacity(rn * cn);
    for &(sr1, sr2, at_top, at_bot) in &row_bands[..rn] {
        for &(sc1, sc2, at_left, at_right) in &col_bands[..cn] {
            out.push(((sr1, sc1, sr2, sc2), [at_left, at_right, at_top, at_bot]));
        }
    }
    out
}

fn visible_rects_for_sheet(
    sh: &sheetcore::Sheet,
    rects: &[(u32, u32, u32, u32)],
) -> Vec<(u32, u32, u32, u32)> {
    if sh.hidden_rows.is_empty() {
        return rects.to_vec();
    }
    let mut out = Vec::with_capacity(rects.len());
    for &(r1, c1, r2, c2) in rects {
        let mapped = sheetcore::transfer::MappedRows::visible_in_range(
            sh,
            r1,
            r2,
            sheetcore::transfer::RowFilterMode::FilterHiddenOnly,
        );
        out.extend(mapped.rects(c1, c2));
    }
    out
}

fn visible_edge_outers_for_sheet(
    sh: &sheetcore::Sheet,
    sel_rects: &[(u32, u32, u32, u32)],
) -> Vec<(u32, u32, u32, u32)> {
    let mut out = Vec::with_capacity(sel_rects.len());
    for &(t, l, b, right) in sel_rects {
        let vis = visible_style_rects(sh, &[(t, l, b, right)]);
        if let (Some(first), Some(last)) = (vis.first(), vis.last()) {
            out.push((first.0, l, last.2, right));
        }
    }
    out
}

/// Selected, visible secondary sheets in transaction order. Each caller still
/// projects its own addresses and access requirements on the indicated sheet.
pub(crate) fn grouped_extra_sheets<'a>(
    wb: &'a sheetcore::Workbook,
    selected: &'a BTreeSet<usize>,
    primary: usize,
) -> impl Iterator<Item = usize> + 'a {
    let active = selected.len() > 1 && selected.contains(&primary);
    selected.iter().copied().filter(move |&si| {
        active && si != primary && wb.sheets.get(si).is_some_and(|s| !s.is_hidden())
    })
}

fn has_visible_grouped_extra_sheets(ctx: &CellStyleCtx<'_>) -> bool {
    grouped_extra_sheets(ctx.wb, ctx.selected_sheets, ctx.sheet_idx)
        .next()
        .is_some()
}

/// Apply edge-dependent styles (borders / format-dialog borders) using O(pages) slab-level
/// `StyleRemapCache` on large offline rectangular or multi-rect selections instead of per-cell `CellStyle::clone()`.
pub(crate) fn apply_style_rect_edges<F: Fn(&mut sheetcore::style::CellStyle, [bool; 4])>(
    host: &mut impl CellStyleHost,
    f: F,
) -> bool {
    apply_style_rect_edges_dyn(host, &f)
}

fn apply_style_rect_edges_dyn(
    host: &mut impl CellStyleHost,
    f: &dyn Fn(&mut sheetcore::style::CellStyle, [bool; 4]),
) -> bool {
    let sel_rects = host.sel_rects();
    if !sel_rects.is_empty() && !host.has_net() {
        let has_grouped_extra = {
            let ctx = host.ctx_mut();
            if ctx.deps_pending {
                *ctx.status = "大型工作簿正在后台构建依赖图，请稍候再编辑".into();
                return false;
            }
            has_visible_grouped_extra_sheets(&ctx)
        };
        if !has_grouped_extra {
            let rects = {
                let ctx = host.ctx_mut();
                visible_style_rects(ctx.wb.sheet(ctx.sheet_idx), &sel_rects)
            };
            if rects.is_empty() {
                return false;
            }
            let prot_denied = {
                let ctx = host.ctx_mut();
                ctx.wb
                    .sheet(ctx.sheet_idx)
                    .protection
                    .as_ref()
                    .is_some_and(|p| p.sheet && !p.can(sheetcore::protection::ProtOp::FormatCells))
            };
            if prot_denied {
                *host.ctx_mut().status =
                    "工作表受保护：未授予「设置单元格格式」权限，不能设置单元格格式".into();
                return false;
            }
            let total: u64 = rects
                .iter()
                .map(|(r1, c1, r2, c2)| (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64)
                .fold(0u64, |a, b| a.saturating_add(b));
            if !rects.iter().any(|&rc| is_axis_rect(rc))
                && total > sheetcore::undo::COW_BATCH_THRESHOLD as u64
            {
                let si = host.ctx_mut().sheet_idx;
                for &rect in &rects {
                    if let Some((holder, row, col)) = host.lock_conflict_rect(si, rect) {
                        *host.ctx_mut().status = format!(
                            "{holder} 正在编辑 {}，不能设置格式",
                            sheetcore::cell_name(row, col)
                        );
                        return false;
                    }
                }
                // Assign each visible sub-rect to its first owning rect in `sel_rects` using
                // first/last visible row edges so filtered top/bottom outer borders stay intact.
                let mut owned_bands: Vec<((u32, u32, u32, u32), [bool; 4])> = Vec::new();
                let mut claimed: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(sel_rects.len());
                for &outer in &sel_rects {
                    let vis_list = {
                        let ctx = host.ctx_mut();
                        visible_style_rects(ctx.wb.sheet(ctx.sheet_idx), &[outer])
                    };
                    let (Some(first_vis), Some(last_vis)) = (vis_list.first(), vis_list.last())
                    else {
                        continue;
                    };
                    let eff_outer = (first_vis.0, outer.1, last_vis.2, outer.3);
                    for vis in vis_list {
                        let owned_vis = if claimed.is_empty() {
                            vec![vis]
                        } else {
                            subtract_rects_disjoint(vis, &claimed)
                        };
                        for sub in owned_vis {
                            owned_bands.extend(decompose_rect_edge_bands(eff_outer, sub));
                        }
                    }
                    claimed.push(outer);
                }
                let (before_sheet, focus, recalc) = {
                    let ctx = host.ctx_mut();
                    let before_sheet = ctx.wb.sheet(si).clone();
                    let budget = StyleBudget::capture(ctx.wb, [si], total);
                    let mut caches: [Option<sheetcore::model::StyleRemapCache>; 16] =
                        std::array::from_fn(|_| None);
                    for (sub_rect, edges) in owned_bands {
                        let mask_idx = (edges[0] as usize)
                            | ((edges[1] as usize) << 1)
                            | ((edges[2] as usize) << 2)
                            | ((edges[3] as usize) << 3);
                        let cache = caches[mask_idx].get_or_insert_with(|| {
                            sheetcore::model::StyleRemapCache::new(&ctx.wb.styles)
                        });
                        let mut apply_band = |st: &mut sheetcore::style::CellStyle| f(st, edges);
                        ctx.wb
                            .remap_sheet_style_rect_cached(si, sub_rect, cache, &mut apply_band);
                    }
                    if !budget.verify(ctx) {
                        return false;
                    }
                    let ctx = host.ctx_mut();
                    let focus = (si, ctx.sel.0, ctx.sel.1);
                    let recalc = if ctx.wb.precision_as_displayed {
                        sheetcore::tx::RecalcScope::Full
                    } else {
                        sheetcore::tx::RecalcScope::None
                    };
                    (before_sheet, focus, recalc)
                };
                if let Some(id) = host.commit_cow_batch_tx("设置格式", si, &before_sheet, focus, recalc, false) {
                    host.audit_note_style_rects("设置格式", si, &rects, Some(id));
                }
                crate::recalc_sched::dispose_large_value(before_sheet);
                return true;
            }
        }
    }
    let has_grouped_extra = {
        let ctx = host.ctx_mut();
        has_visible_grouped_extra_sheets(&ctx)
    };
    if has_grouped_extra {
        return apply_style_rect_edges_grouped(host, &sel_rects, f);
    }
    let eff_outers = {
        let ctx = host.ctx_mut();
        visible_edge_outers_for_sheet(ctx.wb.sheet(ctx.sheet_idx), &sel_rects)
    };
    let per_cell: &dyn Fn(&mut sheetcore::style::CellStyle, u32, u32) = &|st, r, c| {
        if let Some(&(t, l, b, right)) = eff_outers
            .iter()
            .find(|&&(t, l, b, right)| r >= t && r <= b && c >= l && c <= right)
        {
            f(st, [c == l, c == right, r == t, r == b]);
        }
    };
    apply_style_xy(host, per_cell)
}

fn apply_style_rect_edges_grouped(
    host: &mut impl CellStyleHost,
    sel_rects: &[(u32, u32, u32, u32)],
    f: &dyn Fn(&mut sheetcore::style::CellStyle, [bool; 4]),
) -> bool {
    {
        let ctx = host.ctx_mut();
        if ctx.deps_pending {
            *ctx.status = "大型工作簿正在后台构建依赖图，请稍候再编辑".into();
            return false;
        }
    }
    let sheet_plans: Vec<(usize, Vec<(u32, u32)>, Vec<(u32, u32, u32, u32)>, bool)> = {
        let ctx = host.ctx_mut();
        let si = ctx.sheet_idx;
        let mut sheet_indices = vec![si];
        if ctx.selected_sheets.len() > 1 && ctx.selected_sheets.contains(&si) {
            for &osi in ctx.selected_sheets {
                if osi != si && osi < ctx.wb.sheets.len() && !ctx.wb.sheet(osi).is_hidden() {
                    sheet_indices.push(osi);
                }
            }
        }
        let mut plans = Vec::with_capacity(sheet_indices.len());
        for s in sheet_indices {
            let sh = ctx.wb.sheet(s);
            let vis = visible_style_rects(sh, sel_rects);
            if vis.is_empty() {
                continue;
            }
            let total: u64 = vis
                .iter()
                .map(|&(r1, c1, r2, c2)| u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1))
                .fold(0u64, u64::saturating_add);
            if total > 200_000 {
                *ctx.status = "选区太大（超过 20 万格），不给整块刷格式".into();
                return false;
            }
            let mut keys = Vec::with_capacity(total as usize);
            for &(r1, c1, r2, c2) in &vis {
                keys.extend(sheetcore::undo::rect_keys(r1, c1, r2, c2));
            }
            keys.sort_unstable();
            keys.dedup();
            let outers = visible_edge_outers_for_sheet(sh, sel_rects);
            let perm = sh
                .protection
                .as_ref()
                .is_some_and(|p| p.can(sheetcore::protection::ProtOp::FormatCells));
            plans.push((s, keys, outers, perm));
        }
        plans
    };
    if sheet_plans.is_empty() {
        return false;
    }
    for (s, keys, _, _) in &sheet_plans {
        if !host.write_preflight_on_op(
            *s,
            keys,
            "设置格式",
            Some(sheetcore::protection::ProtOp::FormatCells),
        ) {
            return false;
        }
    }
    let collect_wire = host.should_collect_style_wire();
    let (all_deltas, wires, focus, recalc) = {
        let ctx = host.ctx_mut();
        let mut all_deltas = Vec::new();
        let mut wires = Vec::new();
        let budget = StyleBudget::capture(
            ctx.wb,
            sheet_plans.iter().map(|p| p.0),
            sheet_plans.iter().map(|p| p.1.len() as u64).sum(),
        );
        for (s, keys, outers, _) in &sheet_plans {
            let before = sheetcore::undo::capture(ctx.wb.sheet(*s), *s, keys);
            let wire = ctx.wb.apply_style_coords_xy(*s, keys, collect_wire, |st, r, c| {
                if let Some(&(t, l, b, right)) = outers
                    .iter()
                    .find(|&&(t, l, b, right)| r >= t && r <= b && c >= l && c <= right)
                {
                    f(st, [c == l, c == right, r == t, r == b]);
                }
            });
            all_deltas.extend(sheetcore::undo::finish(before, ctx.wb.sheet(*s)));
            if !wire.is_empty() {
                wires.push((*s, wire));
            }
        }
        let focus = (ctx.sheet_idx, ctx.sel.0, ctx.sel.1);
        let recalc = if ctx.wb.precision_as_displayed {
            sheetcore::tx::RecalcScope::Full
        } else {
            sheetcore::tx::RecalcScope::None
        };
        if !budget.verify(ctx) {
            return false;
        }
        (all_deltas, wires, focus, recalc)
    };
    for (s, wire) in wires {
        host.sync_style_edits_with_before(s, wire);
    }
    if all_deltas.is_empty() {
        return true;
    }
    let _delegated_scope = host
        .has_net()
        .then(crate::collab_session::scoped_delegated_pre_broadcast_cell_action);
    let undo_site = host.ctx_mut().undo.site;
    host.commit_cell_action_tx(
        sheetcore::undo::Action {
            label: "设置格式".into(),
            deltas: all_deltas,
            focus,
            snap_before: None,
            snap_after: None,
            by_site: undo_site,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        },
        false,
        recalc,
        false,
    );
    true
}

type StyleRect = (u32, u32, u32, u32);
type UniformEdit<'a> = &'a dyn Fn(&mut sheetcore::style::CellStyle);
type StyleEdit<'a> = &'a dyn Fn(&mut sheetcore::style::CellStyle, u32, u32);
type SheetRects<'a> = &'a dyn Fn(&sheetcore::Workbook, usize) -> Vec<StyleRect>;

/// Build and validate all sheet-local projections before changing any cell.
/// Whole axes are sparse defaults. A filtered column may instead become a list
/// of finite rectangles on a sibling. Charge only the actual finite union.
pub(crate) fn apply_grouped_styles(
    host: &mut impl CellStyleHost,
    f: StyleEdit<'_>,
    uniform: Option<UniformEdit<'_>>,
    project: Option<SheetRects<'_>>,
) -> bool {
    let (focus, sheets) = {
        let ctx = host.ctx_mut();
        if ctx.deps_pending {
            *ctx.status = "大型工作簿正在后台构建依赖图，请稍候再编辑".into();
            return false;
        }
        let si = ctx.sheet_idx;
        let mut sheets = vec![si];
        sheets.extend(grouped_extra_sheets(ctx.wb, ctx.selected_sheets, si));
        ((si, ctx.sel.0, ctx.sel.1), sheets)
    };
    let shared = host.has_net();
    let disconnected = host.should_queue_rejoin_outbox();
    let mut plans = Vec::with_capacity(sheets.len());
    let mut budget = 0u64;
    let mut cells = 0u64;
    let mut has_axis = false;
    let selection = project.is_none().then(|| host.sel_rects());
    for si in sheets {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        let projected = project.map(|rects| rects(ctx.wb, si));
        let target = projected.as_deref().or(selection.as_deref()).expect("style selection");
        let rects = visible_style_rects(sh, target);
        if rects.is_empty() {
            continue;
        }
        let axis = rects.iter().copied().any(is_axis_rect);
        if axis && (shared || disconnected) {
            *host.ctx_mut().status = crate::i18n::pick(
                "协作时无法一次同步多张表的整行或整列格式，未作修改。请取消工作表组合，逐张设置",
                "No changes made. In a shared workbook, ungroup the sheets and format whole rows or columns one sheet at a time.",
            ).into();
            return false;
        }
        if disconnected {
            *host.ctx_mut().status = crate::i18n::pick(
                "协作连接已断开，请重连后再设置多张工作表的格式",
                "Connection lost. Reconnect before formatting multiple sheets.",
            ).into();
            return false;
        }
        let mut plan = StylePlan::new(si, rects);
        has_axis |= axis;
        let count = rect_area_sum(&plan.finite);
        cells = cells.saturating_add(count);
        if shared || si != focus.0 {
            budget = budget.saturating_add(count);
            if budget > 200_000 {
                *host.ctx_mut().status = "选区太大（超过 20 万格），不给整块刷格式".into();
                return false;
            }
        }
        if !plan.preflight(host, f, uniform.is_some()) {
            return false;
        }
        plans.push(plan);
    }
    if plans.is_empty() {
        return false;
    }
    let style_budget = StyleBudget::capture(
        host.ctx_mut().wb,
        plans.iter().map(|p| p.sheet),
        if has_axis { u64::MAX } else { cells as u64 },
    );
    // One ordered request for all pages. The host verifies the before-state
    // of every changed cell and rejects the whole request upon a conflict.
    if shared {
        let original = host.ctx_mut().wb.clone();
        for plan in &plans {
            plan.apply(host, f, uniform);
            // An ordered room transaction checks the saved after-state again on undo.
            // Settle just this finite projection before recording that state.
            host.ctx_mut().wb.normalize_displayed_format_targets(
                plan.sheet,
                original.sheet(plan.sheet),
                plan.finite_cells(),
            );
        }
        if !style_budget.verify(host.ctx_mut()) {
            return false;
        }
        return host.submit_room_paste(original, false, false);
    }
    if !has_axis && cells <= sheetcore::undo::COW_BATCH_THRESHOLD as u64 {
        let mut deltas = Vec::new();
        for plan in &plans {
            let si = plan.sheet;
            let keys: Vec<_> = plan.finite_cells().collect();
            let before = sheetcore::undo::capture(host.ctx_mut().wb.sheet(si), si, &keys);
            plan.apply(host, f, uniform);
            deltas.extend(sheetcore::undo::finish(before, host.ctx_mut().wb.sheet(si)));
        }
        if !style_budget.verify(host.ctx_mut()) {
            return false;
        }
        if !deltas.is_empty() {
            let ctx = host.ctx_mut();
            let recalc = if ctx.wb.precision_as_displayed {
                sheetcore::tx::RecalcScope::Full
            } else {
                sheetcore::tx::RecalcScope::None
            };
            let action = sheetcore::undo::Action {
                label: "设置格式".into(),
                deltas,
                focus,
                snap_before: None,
                snap_after: None,
                by_site: ctx.undo.site,
                shapes: None,
                pictures: None,
                merges: None,
                refresh_sizes: None,
            };
            host.commit_cell_action_tx(action, true, recalc, false);
        }
        return true;
    }
    let mut before = Vec::with_capacity(plans.len());
    let mut corrected = false;
    for plan in &plans {
        before.push((plan.sheet, host.ctx_mut().wb.sheet(plan.sheet).clone()));
        corrected |= plan.apply(host, f, uniform);
    }
    if !style_budget.verify(host.ctx_mut()) {
        return false;
    }
    let label = if corrected {
        protected_axis::UNDO_LABEL
    } else {
        "设置格式"
    };
    if let Some((id, changed)) = host.commit_grouped_styles_tx(label, &before, focus) {
        let mut changed = changed.into_iter().peekable();
        for plan in &plans {
            if changed.next_if_eq(&plan.sheet).is_some() {
                host.audit_note_style_rects(label, plan.sheet, &plan.rects, Some(id));
            }
        }
    }
    true
}

/// 同上，但闭包能拿到格子坐标（画边框要用）。
pub(crate) fn apply_style_xy<F: Fn(&mut sheetcore::style::CellStyle, u32, u32)>(
    host: &mut impl CellStyleHost,
    f: F,
) -> bool {
    if has_visible_grouped_extra_sheets(&host.ctx_mut()) {
        return apply_grouped_styles(host, &f, None, None);
    }
    let sel_rects = host.sel_rects();
    let (si, rects) = {
        let ctx = host.ctx_mut();
        if ctx.deps_pending {
            *ctx.status = "大型工作簿正在后台构建依赖图，请稍候再编辑".into();
            return false;
        }
        let si = ctx.sheet_idx;
        let sh = ctx.wb.sheet(si);
        let rects = visible_style_rects(sh, &sel_rects);
        if rects.is_empty() {
            return false;
        }
        if sh.protection.as_ref().is_some_and(|p| {
            p.sheet && !p.can(sheetcore::protection::ProtOp::FormatCells)
        }) {
            *ctx.status =
                "工作表受保护：未授予「设置单元格格式」权限，不能设置单元格格式".into();
            return false;
        }
        (si, rects)
    };
    if rects.iter().any(|&rc| is_axis_rect(rc)) {
        if !host.has_net() {
            return apply_axis_style_offline(host, &rects, &f, None);
        }
        if host.should_queue_rejoin_outbox() {
            *host.ctx_mut().status = "与主持人的连接已中断，整行或整列格式需要在重连后设置".into();
            return false;
        }
        let StylePlan {
            full_sheet,
            full_cols,
            full_rows,
            finite: other_rects,
            ..
        } = StylePlan::new(si, rects.clone());
        // The existing room protocol carries axis defaults and finite cell styles separately.
        // Check the exact finite union before changing either part.
        if rect_area_sum(&other_rects) > 200_000 {
            *host.ctx_mut().status = crate::i18n::pick(
                "选区中整行或整列以外的单元格超过 20 万格，未作修改。请缩小选区",
                "No changes made. Select up to 200,000 cells outside whole rows or columns.",
            )
            .into();
            return false;
        }
        if !axis_lock_and_preflight(
            host,
            si,
            &rects,
            full_sheet,
            &full_cols,
            &full_rows,
            &other_rects,
        ) {
            return false;
        }
        let has_net = host.has_net();
        let axis_res = {
            let ctx = host.ctx_mut();
            let sh = ctx.wb.sheet(si);
            let protected = sh.protection.as_ref().filter(|p| p.sheet);
            if !crossings_fit(&ctx, si, full_sheet, &full_rows, &full_cols, 200_000) {
                *ctx.status = crossing_limit_message(protected.is_some());
                return false;
            }
            if protected.is_some_and(|p| {
                ((full_sheet || !full_rows.is_empty())
                    && !p.can(sheetcore::protection::ProtOp::FormatRows))
                    || ((full_sheet || !full_cols.is_empty())
                        && !p.can(sheetcore::protection::ProtOp::FormatColumns))
            }) {
                *ctx.status = "工作表保护未允许设置所选行或列的格式".into();
                None
            } else {
                let protect_rows = protected.is_some()
                    && !sh.col_styles.is_empty()
                    && (full_sheet || !full_rows.is_empty());
                if protect_rows {
                    let whole = full_sheet
                        .then(|| sh.row_styles.keys().copied())
                        .into_iter()
                        .flatten();
                    let selected = full_rows
                        .iter()
                        .filter(|_| !full_sheet)
                        .flat_map(|&(a, b)| a..=b);
                    let rows = whole.chain(selected).map(|row| {
                        let old = ctx
                            .wb
                            .styles
                            .get(sh.row_styles.get(&row).copied().unwrap_or(0));
                        let mut requested = old.clone();
                        f(&mut requested, row, 0);
                        (
                            row,
                            protected_axis::has_sanitized_default(
                                old,
                                Some(&requested),
                                ctx.wb.styles.get(0),
                            ),
                            requested.font.len() + requested.format.len(),
                        )
                    });
                    if protected_axis::exceeds_budget(ctx.wb, si, rows) {
                        *ctx.status = protected_axis::LIMIT_MESSAGE.into();
                        return false;
                    }
                }
                let before_sheet = ctx.wb.sheet(si).clone();
                let preserve_bits = protected.is_some();
                let budget = StyleBudget::capture(ctx.wb, [si], u64::MAX);
                let mut applied = ctx.wb.apply_axis_style_xy_to_sheet(
                    si,
                    full_sheet,
                    &full_cols,
                    &full_rows,
                    &other_rects,
                    preserve_bits,
                    protect_rows,
                    has_net,
                    &f,
                );
                let mut intersections = protected_axis::ProtectedRowIntersections::default();
                if protect_rows && !applied.pending_intersections.is_empty() {
                    if let Some(mut prev_cols) = applied.col_styles_before {
                        ctx.wb.swap_sheet_col_styles(si, &mut prev_cols);
                        for (r, old, id) in applied.pending_intersections {
                            intersections.preserve(ctx.wb, si, r, old, id);
                        }
                        ctx.wb.swap_sheet_col_styles(si, &mut prev_cols);
                    } else {
                        for (r, old, id) in applied.pending_intersections {
                            intersections.preserve(ctx.wb, si, r, old, id);
                        }
                    }
                }
                let corrected = !intersections.is_empty();
                let mut wire_intersections: Vec<_> =
                    intersections.into_wire_styles(&ctx.wb.styles).collect();
                if !full_sheet {
                    let composed = ctx.wb.remap_axis_crossings(
                        si,
                        &before_sheet,
                        &full_rows,
                        &full_cols,
                        preserve_bits,
                        true,
                        &f,
                    );
                    if !composed.is_empty() {
                        if applied.axis_patch.is_empty() {
                            applied.sparse_wire.extend(composed);
                        } else {
                            if !wire_intersections.is_empty() {
                                let keys: HashSet<_> =
                                    composed.iter().map(|p| (p.0, p.1)).collect();
                                wire_intersections.retain(|p| !keys.contains(&(p.0, p.1)));
                            }
                            wire_intersections.extend(composed);
                        }
                    }
                }
                let focus = (si, ctx.sel.0, ctx.sel.1);
                let recalc = if ctx.wb.precision_as_displayed {
                    sheetcore::tx::RecalcScope::Full
                } else {
                    sheetcore::tx::RecalcScope::None
                };
                if !budget.verify(ctx) {
                    return false;
                }
                Some((
                    before_sheet,
                    applied.axis_patch,
                    applied.sparse_wire,
                    corrected,
                    wire_intersections,
                    focus,
                    recalc,
                ))
            }
        };
        let Some((
            before_sheet,
            axis_patch,
            sparse_wire,
            corrected,
            wire_intersections,
            focus,
            recalc,
        )) = axis_res
        else {
            return false;
        };
        if has_net {
            if !host.broadcast_local_axis_styles(si, axis_patch, wire_intersections) {
                let ctx = host.ctx_mut();
                ctx.wb.sheets[si] = before_sheet;
                *ctx.status = "所选行或列中有其他人正在编辑，格式修改已撤回".into();
                return false;
            }
            if !sparse_wire.is_empty() {
                host.broadcast_net_style(si, sparse_wire);
            }
        }
        let label = if corrected {
            protected_axis::UNDO_LABEL
        } else {
            "设置格式"
        };
        let committed = {
            let _delegated_scope = has_net
                .then(|| crate::collab_session::scoped_delegated_axis_style_commit(si));
            host.commit_cow_batch_tx(label, si, &before_sheet, focus, recalc, false)
        };
        if let Some(undo_id) = committed {
            host.audit_note_style_rects("设置整行/整列格式", si, &rects, Some(undo_id));
        }
        return true;
    }

    let total = rect_area_sum(&rects);
    if host.has_net() && total > 200_000 {
        *host.ctx_mut().status = "选区太大（超过 20 万格），不给整块刷格式".into();
        return false;
    }
    if !host.has_net() && total > sheetcore::undo::COW_BATCH_THRESHOLD as u64 {
        for &rect in &rects {
            if let Some((holder, row, col)) = host.lock_conflict_rect(si, rect) {
                *host.ctx_mut().status = format!(
                    "{holder} 正在编辑 {}，不能设置格式",
                    sheetcore::cell_name(row, col)
                );
                return false;
            }
        }
        let disjoint = normalize_disjoint_rects(&rects);
        let (before_sheet, focus, recalc) = {
            let ctx = host.ctx_mut();
            let before_sheet = ctx.wb.sheet(si).clone();
            let budget = StyleBudget::capture(ctx.wb, [si], total);
            ctx.wb.apply_disjoint_style_rects_xy(si, &disjoint, &f);
            if !budget.verify(ctx) {
                return false;
            }
            let ctx = host.ctx_mut();
            let focus = (si, ctx.sel.0, ctx.sel.1);
            let recalc = if ctx.wb.precision_as_displayed {
                sheetcore::tx::RecalcScope::Full
            } else {
                sheetcore::tx::RecalcScope::None
            };
            (before_sheet, focus, recalc)
        };
        if let Some(id) = host.commit_cow_batch_tx("设置格式", si, &before_sheet, focus, recalc, false) {
            host.audit_note_style_rects("设置格式", si, &rects, Some(id));
        }
        crate::recalc_sched::dispose_large_value(before_sheet);
        return true;
    }

    let mut keys: Vec<(u32, u32)> = Vec::new();
    for (r1, c1, r2, c2) in rects.iter() {
        keys.extend(sheetcore::undo::rect_keys(*r1, *c1, *r2, *c2));
    }
    keys.sort_unstable();
    keys.dedup();
    if !host.write_preflight_on_op(
        si, &keys, "设置格式", Some(sheetcore::protection::ProtOp::FormatCells),
    ) {
        return false;
    }
    let (before_main, wire) = {
        let ctx = host.ctx_mut();
        let before_main = sheetcore::undo::capture(ctx.wb.sheet(si), si, &keys);
        let budget = StyleBudget::capture(ctx.wb, [si], keys.len() as u64);
        let wire = ctx.wb.apply_style_coords_xy(si, &keys, true, &f);
        if !budget.verify(ctx) {
            return false;
        }
        (before_main, wire)
    };
    if !wire.is_empty() {
        host.sync_style_edits_with_before(si, wire);
    }
    let all_deltas = sheetcore::undo::finish(before_main, host.ctx_mut().wb.sheet(si));
    if all_deltas.is_empty() { return true; }
    {
        let _delegated_scope = host
            .has_net()
            .then(crate::collab_session::scoped_delegated_pre_broadcast_cell_action);
        host.record_deltas("设置格式", all_deltas);
    }
    if host.ctx_mut().wb.precision_as_displayed {
        host.recalc_all_and_deps_adaptive();
    }
    {
        let ctx = host.ctx_mut();
        ctx.wb.dirty = true;
    }
    true
}

/// 只给选区外沿加边框（内部各格不重复画）。
#[allow(dead_code)]
pub(crate) fn outer_border(host: &mut impl CellStyleHost, style: u8, color: [u8; 3]) {
    apply_style_rect_edges(host, move |st, edges| {
        let mut b = st.border;
        // 左 右 上 下
        for (i, at_edge) in edges.into_iter().enumerate() {
            if at_edge {
                b[i] = sheetcore::style::Border { style, color };
            }
        }
        st.border = b;
    });
}

// ============================================================================
// 4. 合并 / 取消合并 / 跨越合并 / 合并内容 / 拆分并填充
// ============================================================================

fn merge_overlaps_pivot(
    host: &mut impl CellStyleHost,
    sheet: usize,
    rect: (u32, u32, u32, u32),
) -> bool {
    if !host.rect_overlaps_any_pivot(sheet, rect) {
        return false;
    }
    let ctx = host.ctx_mut();
    *ctx.merge_pending = None;
    *ctx.status = "不能在数据透视表区域合并单元格".into();
    true
}

fn rect_overlaps_any_cse_array(
    sh: &sheetcore::Sheet,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
) -> bool {
    sh.arrays.iter().any(|&(_, (a, b, c, d))| {
        let (ar1, ar2) = (a.min(c), a.max(c));
        let (ac1, ac2) = (b.min(d), b.max(d));
        ar1 <= r2 && r1 <= ar2 && ac1 <= c2 && c1 <= ac2
    })
}

/// Shared preflight for merge creation commands (`toggle_merge(true)`, `merge_across`, `merge_contents`):
/// queries all existing merges overlapping any target rect BEFORE preflight, rejects if any overlapping
/// merge spans filter-hidden rows or overlaps a pivot or CSE array, and validates the union of target
/// rects + full overlapping merge bounds through `AccessRequirements` + `preflight_access`
/// (with `ProtOp::FormatCells`).
fn prepare_merge_preflight(
    host: &mut impl CellStyleHost,
    si: usize,
    target_rects: &[(u32, u32, u32, u32)],
    label: &str,
) -> bool {
    let (overlapping, crosses_hidden_merge, hits_cse_array) = {
        let sh = host.ctx_mut().wb.sheet(si);
        let mut overlapping: Vec<(u32, u32, u32, u32)> = Vec::new();
        if !sh.merges.is_empty() {
            for &(tr1, tc1, tr2, tc2) in target_rects {
                overlapping.extend(sh.merges.overlapping_rect(tr1, tc1, tr2, tc2));
            }
            overlapping.sort_unstable();
            overlapping.dedup();
        }
        let crosses_hidden = !sh.hidden_rows.is_empty()
            && overlapping
                .iter()
                .any(|&(mr1, _, mr2, _)| sh.hidden_rows.intersects_range(mr1, mr2));
        let hits_cse = !sh.arrays.is_empty()
            && target_rects
                .iter()
                .chain(overlapping.iter())
                .any(|&r| rect_overlaps_any_cse_array(sh, r));
        (overlapping, crosses_hidden, hits_cse)
    };
    if crosses_hidden_merge {
        let ctx = host.ctx_mut();
        *ctx.merge_pending = None;
        *ctx.status = format!("所选区域包含跨越筛选隐藏行的合并单元格，请先清除筛选后再{label}");
        return false;
    }
    if hits_cse_array {
        let ctx = host.ctx_mut();
        *ctx.merge_pending = None;
        *ctx.status = format!("不能对包含数组公式的区域执行{label}");
        return false;
    }
    if target_rects
        .iter()
        .chain(overlapping.iter())
        .any(|&r| merge_overlaps_pivot(host, si, r))
    {
        return false;
    }
    let mut req = crate::tx_exec::AccessRequirements::for_sheet(si).with_format_cells();
    for &r in target_rects {
        req = req.with_content_rect(r);
    }
    for &m in &overlapping {
        req = req.with_content_rect(m);
    }
    if !host.preflight_access(&req, label) {
        *host.ctx_mut().merge_pending = None;
        return false;
    }
    true
}

pub(crate) enum MergeRequest {
    Merge,
    Center,
    Unmerge,
}

impl From<bool> for MergeRequest {
    fn from(on: bool) -> Self {
        if on { Self::Merge } else { Self::Unmerge }
    }
}

pub(crate) fn toggle_merge(host: &mut impl CellStyleHost, request: impl Into<MergeRequest>) {
    let request = request.into();
    let on = !matches!(request, MergeRequest::Unmerge);
    let center = matches!(request, MergeRequest::Center);
    let generation = *host.ctx_mut().doc_gen;
    if host.edit_blocked() {
        return;
    }
    if !on {
        // 取消合并：仅作用于筛选可见行，绝不破坏筛选隐藏行上的合并单元格
        let rects = host.visible_rects_for_filter(&host.sel_rects());
        if rects.is_empty() {
            let ctx = host.ctx_mut();
            *ctx.merge_pending = None;
            *ctx.status = "选区内没有可见单元格（筛选隐藏行已保留）".into();
            return;
        }
        let (si, matching_merges, had_cross_hidden) = {
            let ctx = host.ctx_mut();
            let si = ctx.sheet_idx;
            let sh = ctx.wb.sheet(si);
            let mut matching_merges: Vec<(u32, u32, u32, u32)> = Vec::new();
            let mut had_cross_hidden = false;
            if !sh.merges.is_empty()
                && let Some(lookup) = SelRectLookup::new(&rects)
            {
                for &(mr1, mc1, mr2, mc2) in &sh.merges {
                    if lookup.overlaps(mr1, mc1, mr2, mc2) {
                        if sh.hidden_rows.intersects_range(mr1, mr2) {
                            had_cross_hidden = true;
                        } else {
                            matching_merges.push((mr1, mc1, mr2, mc2));
                        }
                    }
                }
            }
            (si, matching_merges, had_cross_hidden)
        };
        if matching_merges.is_empty() {
            let ctx = host.ctx_mut();
            *ctx.merge_pending = None;
            *ctx.status = if had_cross_hidden {
                "所选合并区域跨越筛选隐藏行，请先清除筛选后再取消合并".into()
            } else {
                "所选区域没有合并单元格".into()
            };
            return;
        }
        if matching_merges
            .iter()
            .any(|&r| host.rect_overlaps_pivot_merges(si, r))
        {
            let ctx = host.ctx_mut();
            *ctx.merge_pending = None;
            *ctx.status = "不能取消数据透视表内置的合并单元格".into();
            return;
        }
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si).with_format_cells();
        for &m in &matching_merges {
            req = req.with_content_rect(m);
        }
        if !host.preflight_access(&req, "取消合并") {
            return;
        }
        let (before_merges, after_merges, single_anchor_merge, focus) = {
            let ctx = host.ctx_mut();
            *ctx.merge_pending = None;
            let before_merges = ctx.wb.sheet(si).merges.clone();
            let single_anchor_merge = if *ctx.sel == *ctx.sel_end && ctx.extra_sel.is_empty() {
                ctx.wb
                    .sheet(si)
                    .merge_at(ctx.sel.0, ctx.sel.1)
                    .filter(|m| matching_merges.contains(m))
            } else {
                None
            };
            ctx.wb.unmerge_sheet_rects(si, &matching_merges);
            let after_merges = ctx.wb.sheet(si).merges.clone();
            let focus = (si, ctx.sel.0, ctx.sel.1);
            (before_merges, after_merges, single_anchor_merge, focus)
        };
        if before_merges != after_merges {
            let _delegated_scope = host
                .has_net()
                .then(crate::collab_session::scoped_delegated_post_commit_sync);
            host.commit_cell_action_tx(
                sheetcore::undo::Action {
                    label: "取消合并".into(),
                    merges: sheetcore::undo::MergeEdit::between(si, &before_merges, &after_merges),
                    deltas: Vec::new(),
                    focus,
                    snap_before: None,
                    snap_after: None,
                    by_site: 0,
                    pictures: None,
                    shapes: None,
                    refresh_sizes: None,
                },
                false,
                sheetcore::tx::RecalcScope::None,
                false,
            );
            if let Some((mr1, mc1, mr2, mc2)) = single_anchor_merge {
                let ctx = host.ctx_mut();
                *ctx.sel = (mr1, mc1);
                *ctx.sel_end = (mr2, mc2);
            }
            for &m in &matching_merges {
                host.sync_merge_edit(si, m, false);
            }
            // 普通区域不重算。提交入口按溢出范围判断取消合并是否解除了阻挡。
            *host.ctx_mut().status = "已取消合并".into();
            if generation != *host.ctx_mut().doc_gen {
                host.set_repeat_action(RepeatAction::MergeCells {
                    on: false,
                    center: false,
                });
            }
        } else {
            *host.ctx_mut().status = "所选区域没有合并单元格".into();
        }
        return;
    }

    let (r1, c1, r2, c2) = host.sel_rect();
    if r1 == r2 && c1 == c2 {
        *host.ctx_mut().status = "请选择两个以上单元格再合并".into();
        return;
    }
    let si = host.ctx_mut().sheet_idx;
    if host.ctx_mut().wb.sheet(si).hidden_rows.intersects_range(r1, r2) {
        let ctx = host.ctx_mut();
        *ctx.merge_pending = None;
        *ctx.status = "不能跨越筛选隐藏行合并单元格，请先清除筛选或仅选择可见行".into();
        return;
    }
    let area = (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64;
    if area > 200_000 {
        *host.ctx_mut().status = "合并范围过大（单次最多支持 20 万个单元格）".into();
        return;
    }
    if !prepare_merge_preflight(host, si, &[(r1, c1, r2, c2)], "合并单元格") {
        return;
    }
    let collect_wire = host.should_collect_style_wire();
    let mut center_wire = Vec::new();
    let merge_res = {
        let mut ctx = host.ctx_mut();
        if ctx
            .wb
            .sheet(si)
            .merges
            .iter()
            .any(|&m| m == (r1, c1, r2, c2))
        {
            *ctx.merge_pending = None;
            *ctx.status = "所选区域已是合并单元格".into();
            None
        } else {
            // 合并只保留左上角内容；其余非空单元格会被删掉，弹出模态确认框让用户选择。
            let mut loss = 0u64;
            let anchor: sheetcore::model::Cell;
            let mut removed_cells: Vec<(u32, u32, sheetcore::model::Cell)> = Vec::new();
            {
                let sheet = ctx.wb.sheet(si);
                anchor = sheet
                    .authored_input(r1, c1)
                    .map(|c| c.into_owned())
                    .unwrap_or_default();
                for r in r1..=r2 {
                    for c in c1..=c2 {
                        if r == r1 && c == c1 {
                            continue;
                        }
                        if let Some(cell) = sheet.authored_input(r, c) {
                            if !cell.is_blank() {
                                loss += 1;
                                removed_cells.push((r, c, cell.into_owned()));
                            }
                        }
                    }
                }
            }
            let confirmed = loss > 0
                && ctx.merge_pending.as_ref().is_some_and(|p| {
                    p.confirmed
                        && p.kind == MergeKind::Standard
                        && p.wb_epoch == ctx.wb_epoch
                        && p.doc_gen == *ctx.doc_gen
                        && p.sheet == si
                        && p.rect == (r1, c1, r2, c2)
                        && p.anchor == anchor
                        && p.removed == removed_cells
                });
            if loss > 0 && !confirmed {
                let anchor_disp = ctx.wb.display_cell(si, r1, c1);
                let shown = if anchor_disp.is_empty() {
                    "（空）".to_string()
                } else {
                    anchor_disp
                };
                *ctx.merge_pending = Some(MergePending {
                    wb_epoch: ctx.wb_epoch,
                    doc_gen: *ctx.doc_gen,
                    sheet: si,
                    rect: (r1, c1, r2, c2),
                    anchor,
                    anchor_display: shown.clone(),
                    removed: removed_cells,
                    kind: MergeKind::Standard,
                    center_after_merge: center,
                    confirmed: false,
                });
                *ctx.status = format!(
                    "合并仅保留左上角「{shown}」的内容，其余 {loss} 个非空单元格的内容将被清除，请在弹窗中确认"
                );
                None
            } else {
                *ctx.merge_pending = None;
                let before_merges = ctx.wb.sheet(si).merges.clone();
                let delta_keys: Vec<(u32, u32)> =
                    removed_cells.iter().map(|(r, c, _)| (*r, *c)).collect();
                let centered_keys = center.then(|| sheetcore::undo::rect_keys(r1, c1, r2, c2));
                let deltas = sheetcore::undo::capture(
                    ctx.wb.sheet(si),
                    si,
                    centered_keys.as_deref().unwrap_or(&delta_keys),
                );
                if let Some(keys) = centered_keys {
                    let budget = StyleBudget::capture(ctx.wb, [si], keys.len() as u64);
                    center_wire = ctx.wb.apply_style_coords_xy(si, &keys, collect_wire, |st, _, _| st.halign = 2);
                    if !budget.accept(&mut ctx) { return; }
                }
                let before_rich =
                    crate::fill_ops::capture_rich_before_coords(ctx.wb.sheet(si), &delta_keys);
                ctx.wb.apply_confirmed_merge(si, (r1, c1, r2, c2), &delta_keys);
                let after_merges = ctx.wb.sheet(si).merges.clone();
                let deltas = sheetcore::undo::finish(deltas, ctx.wb.sheet(si));
                let rich_notes =
                    crate::fill_ops::finish_rich_note_edit(si, ctx.wb.sheet(si), before_rich);
                let focus = (si, ctx.sel.0, ctx.sel.1);
                Some((before_merges, after_merges, deltas, rich_notes, delta_keys, focus))
            }
        }
    };
    let Some((before_merges, after_merges, deltas, rich_notes, removed_coords, focus)) = merge_res
    else {
        return;
    };
    let changed = before_merges != after_merges || !deltas.is_empty() || rich_notes.is_some();
    let _delegated_scope = (changed && host.has_net())
        .then(crate::collab_session::scoped_delegated_post_commit_sync);
    if changed {
        host.commit_cell_action_with_notes_tx(
            sheetcore::undo::Action {
                label: "合并单元格".into(),
                merges: sheetcore::undo::MergeEdit::between(si, &before_merges, &after_merges),
                deltas,
                focus,
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            rich_notes,
            false,
            if removed_coords.is_empty() {
                sheetcore::tx::RecalcScope::None
            } else {
                sheetcore::tx::RecalcScope::Cells(
                    removed_coords.iter().map(|&(r, c)| (si, r, c)).collect(),
                )
            },
            false,
            true,
        );
    }
    host.sync_local_cell_ops_live(si, &removed_coords);
    host.sync_merge_edit(si, (r1, c1, r2, c2), true);
    if !center_wire.is_empty() {
        host.sync_style_edits_with_before(si, center_wire);
    }
    if changed && generation != *host.ctx_mut().doc_gen {
        host.set_repeat_action(RepeatAction::MergeCells { on: true, center });
    }
    *host.ctx_mut().status = "已合并选区".into();
    host.mark_last_edit();
}

/// 切换合并状态（选区内已有合并则取消合并，否则合并居中），并记录供 F4 重复。
pub(crate) fn merge_toggle(host: &mut impl CellStyleHost) {
    let rects = host.visible_rects_for_filter(&host.sel_rects());
    let has_merge = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(ctx.sheet_idx);
        sh.merges.iter().any(|&(mr1, mc1, mr2, mc2)| {
            !sh.hidden_rows.intersects_range(mr1, mr2)
                && rects.iter().any(|&(sr1, sc1, sr2, sc2)| {
                    mr1 <= sr2 && mr2 >= sr1 && mc1 <= sc2 && mc2 >= sc1
                })
        })
    };
    toggle_merge(host, !has_merge);
}

/// 跨越合并（Excel Merge Across）：将选区内的每一可见行分别横向合并为单独的合并单元格（筛选隐藏行原样保留）。
pub(crate) fn merge_across(host: &mut impl CellStyleHost) {
    if host.edit_blocked() {
        return;
    }
    let (r1, c1, r2, c2) = host.sel_rect();
    if c1 == c2 {
        *host.ctx_mut().status = "跨越合并至少需要选中两列".into();
        return;
    }
    let vis_rects = host.visible_rects_for_filter(&[(r1, c1, r2, c2)]);
    if vis_rects.is_empty() {
        let ctx = host.ctx_mut();
        *ctx.merge_pending = None;
        *ctx.status = "选区内没有可见单元格（筛选隐藏行已保留）".into();
        return;
    }
    let vis_rows: u64 = vis_rects
        .iter()
        .map(|&(vr1, _, vr2, _)| u64::from(vr2 - vr1 + 1))
        .fold(0u64, u64::saturating_add);
    let area = vis_rows.saturating_mul(u64::from(c2 - c1 + 1));
    if area > 200_000 {
        *host.ctx_mut().status = "跨越合并范围过大（单次最多支持 20 万个单元格）".into();
        return;
    }
    let si = host.ctx_mut().sheet_idx;
    if !prepare_merge_preflight(host, si, &vis_rects, "跨越合并") {
        return;
    }
    let mut keys: Vec<(u32, u32)> = Vec::with_capacity(area as usize);
    for &(vr1, vc1, vr2, vc2) in &vis_rects {
        keys.extend(sheetcore::undo::rect_keys(vr1, vc1, vr2, vc2));
    }
    let anchor_row = vis_rects[0].0;
    let res = {
        let ctx = host.ctx_mut();
        // 跨越合并会丢弃每行非首列单元格的内容：与普通合并一致，先提示确认，再次点击确认执行
        let mut removed_cells: Vec<(u32, u32, sheetcore::model::Cell)> = Vec::new();
        let anchor = ctx
            .wb
            .sheet(si)
            .authored_input(anchor_row, c1)
            .map(|x| x.into_owned())
            .unwrap_or_default();
        {
            let sh = ctx.wb.sheet(si);
            for &(vr1, _, vr2, _) in &vis_rects {
                for r in vr1..=vr2 {
                    for c in (c1 + 1)..=c2 {
                        if let Some(cell) = sh.authored_input(r, c) {
                            if !cell.is_blank() {
                                removed_cells.push((r, c, cell.into_owned()));
                            }
                        }
                    }
                }
            }
        }
        let loss = removed_cells.len();
        let confirmed = loss > 0
            && ctx.merge_pending.as_ref().is_some_and(|p| {
                p.confirmed
                    && p.kind == MergeKind::Across
                    && p.wb_epoch == ctx.wb_epoch
                    && p.doc_gen == *ctx.doc_gen
                    && p.sheet == si
                    && p.rect == (r1, c1, r2, c2)
                    && p.anchor == anchor
                    && p.removed == removed_cells
            });
        if loss > 0 && !confirmed {
            let anchor_disp = ctx.wb.display_cell(si, anchor_row, c1);
            let shown = if anchor_disp.is_empty() {
                "（空）".to_string()
            } else {
                anchor_disp
            };
            *ctx.merge_pending = Some(MergePending {
                wb_epoch: ctx.wb_epoch,
                doc_gen: *ctx.doc_gen,
                sheet: si,
                rect: (r1, c1, r2, c2),
                anchor,
                anchor_display: shown,
                removed: removed_cells,
                kind: MergeKind::Across,
                center_after_merge: false,
                confirmed: false,
            });
            *ctx.status = format!(
                "跨越合并每行仅保留最左侧单元格的内容，其余 {loss} 个非空单元格的内容将被清除，请在弹窗中确认"
            );
            None
        } else {
            *ctx.merge_pending = None;
            let before_merges = ctx.wb.sheet(si).merges.clone();
            let deltas = sheetcore::undo::capture(ctx.wb.sheet(si), si, &keys);
            let before_rich =
                crate::fill_ops::capture_rich_before_coords(ctx.wb.sheet(si), &keys);
            let cleared_keys = ctx.wb.apply_merge_across_visible_rects(si, &vis_rects);
            let after_merges = ctx.wb.sheet(si).merges.clone();
            let deltas = sheetcore::undo::finish(deltas, ctx.wb.sheet(si));
            let rich_notes =
                crate::fill_ops::finish_rich_note_edit(si, ctx.wb.sheet(si), before_rich);
            let focus = (si, ctx.sel.0, ctx.sel.1);
            Some((before_merges, after_merges, deltas, rich_notes, cleared_keys, focus))
        }
    };
    let Some((before_merges, after_merges, deltas, rich_notes, cleared_keys, focus)) = res else {
        return;
    };
    let changed = before_merges != after_merges || !deltas.is_empty() || rich_notes.is_some();
    if changed {
        let _delegated_scope = host
            .has_peer_and_net()
            .then(crate::collab_session::scoped_delegated_post_commit_sync);
        host.commit_cell_action_with_notes_tx(
            sheetcore::undo::Action {
                label: "跨越合并".into(),
                merges: sheetcore::undo::MergeEdit::between(si, &before_merges, &after_merges),
                deltas,
                focus,
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            rich_notes,
            false,
            if cleared_keys.is_empty() {
                sheetcore::tx::RecalcScope::None
            } else {
                sheetcore::tx::RecalcScope::Cells(
                    cleared_keys.iter().map(|&(r, c)| (si, r, c)).collect(),
                )
            },
            false,
            true,
        );
        if host.has_peer_and_net() {
            host.sync_local_cell_ops_live(si, &cleared_keys);
            for &(vr1, vc1, vr2, vc2) in &vis_rects {
                host.sync_merge_edit(si, (vr1, vc1, vr2, vc2), false);
                for r in vr1..=vr2 {
                    host.sync_merge_edit(si, (r, vc1, r, vc2), true);
                }
            }
        }
        host.set_repeat_action(RepeatAction::MergeAcross);
        *host.ctx_mut().status = format!("已跨越合并 {vis_rows} 行");
    }
}

/// 校验当前待确认的合并快照是否仍与实时选区、工作表和单元格内容完全一致。
pub(crate) fn merge_pending_is_live(host: &mut impl CellStyleHost) -> bool {
    let sel_rect = host.sel_rect();
    let ctx = host.ctx_mut();
    let Some(p) = ctx.merge_pending.as_ref() else {
        return false;
    };
    if p.wb_epoch != ctx.wb_epoch
        || p.doc_gen != *ctx.doc_gen
        || p.sheet != ctx.sheet_idx
        || p.rect != sel_rect
        || p.sheet >= ctx.wb.sheets.len()
    {
        return false;
    }
    let (r1, c1, r2, c2) = p.rect;
    let sh = ctx.wb.sheet(p.sheet);
    if p.kind != MergeKind::Across && sh.hidden_rows.intersects_range(r1, r2) {
        return false;
    }
    let anchor_row = if p.kind == MergeKind::Across {
        let vis = visible_rects_for_sheet(sh, &[(r1, c1, r2, c2)]);
        let Some(first) = vis.first() else {
            return false;
        };
        first.0
    } else {
        r1
    };
    let anchor = sh
        .authored_input(anchor_row, c1)
        .map(|c| c.into_owned())
        .unwrap_or_default();
    if anchor != p.anchor {
        return false;
    }
    let mut live_removed = Vec::new();
    for r in r1..=r2 {
        if p.kind == MergeKind::Across && sh.hidden_rows.contains(&r) {
            continue;
        }
        let start_c = if p.kind == MergeKind::Across { c1 + 1 } else { c1 };
        for c in start_c..=c2 {
            if r == anchor_row && c == c1 {
                continue;
            }
            if let Some(cell) = sh.authored_input(r, c)
                && !cell.is_blank()
            {
                live_removed.push((r, c, cell.into_owned()));
            }
        }
    }
    live_removed == p.removed
}

/// 响应「确认合并单元格 / 确认跨越合并」模态弹窗的按钮动作。
pub(crate) fn resolve_merge_pending(
    host: &mut impl CellStyleHost,
    choice: crate::small_dialogs::workspace_info::MergeConfirmChoice,
) -> bool {
    use crate::small_dialogs::workspace_info::MergeConfirmChoice;
    match choice {
        MergeConfirmChoice::Cancel => {
            let ctx = host.ctx_mut();
            let had = ctx.merge_pending.take().is_some();
            if had {
                *ctx.status = "已取消合并".into();
            }
            false
        }
        MergeConfirmChoice::ConfirmDiscard => {
            if host.ctx_mut().merge_pending.as_ref().is_some_and(|p| p.kind == MergeKind::JoinText)
                || !merge_pending_is_live(host)
            {
                let ctx = host.ctx_mut();
                *ctx.merge_pending = None;
                *ctx.status = "选区或单元格内容已变化，已取消本次合并确认".into();
                return false;
            }
            let across = {
                let ctx = host.ctx_mut();
                if let Some(p) = ctx.merge_pending.as_mut() {
                    p.confirmed = true;
                    p.kind == MergeKind::Across
                } else {
                    return false;
                }
            };
            if across {
                merge_across(host);
            } else {
                let center = host
                    .ctx_mut()
                    .merge_pending
                    .as_ref()
                    .is_some_and(|p| p.center_after_merge);
                toggle_merge(
                    host,
                    if center {
                        MergeRequest::Center
                    } else {
                        MergeRequest::Merge
                    },
                );
            }
            host.ctx_mut().merge_pending.is_none()
        }
        MergeConfirmChoice::JoinText => {
            let across = host
                .ctx_mut()
                .merge_pending
                .as_ref()
                .is_some_and(|p| p.kind == MergeKind::Across);
            if across || !merge_pending_is_live(host) {
                let ctx = host.ctx_mut();
                *ctx.merge_pending = None;
                *ctx.status = "选区或单元格内容已变化，已取消本次合并确认".into();
                return false;
            }
            let ctx = host.ctx_mut();
            let before = *ctx.doc_gen;
            let Some(pending) = ctx.merge_pending.as_mut() else { return false };
            pending.kind = MergeKind::JoinText;
            pending.confirmed = true;
            merge_contents(host);
            *host.ctx_mut().doc_gen != before
        }
    }
}

/// 合并内容（WPS 特性）：按行优先拼接选区内所有非空单元格文本到左上角，再合并为单个单元格。
pub(crate) fn merge_contents(host: &mut impl CellStyleHost) {
    // Consume the verified dialog choice once, including on preflight failure.
    // A direct ribbon command or F4 cannot reuse a previous confirmation.
    let choice = host
        .ctx_mut()
        .merge_pending
        .take()
        .filter(|p| p.kind == MergeKind::JoinText && p.confirmed);
    let confirmed = choice.is_some();
    let center = choice.is_some_and(|p| p.center_after_merge);
    if host.edit_blocked() {
        return;
    }
    let (r1, c1, r2, c2) = host.sel_rect();
    if r1 == r2 && c1 == c2 {
        *host.ctx_mut().status = "请选择两个以上单元格再合并内容".into();
        return;
    }
    let area = (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64;
    if area > 200_000 {
        *host.ctx_mut().status = "合并内容范围过大（单次最多支持 20 万个单元格）".into();
        return;
    }
    let si = host.ctx_mut().sheet_idx;
    if host.ctx_mut().wb.sheet(si).hidden_rows.intersects_range(r1, r2) {
        let ctx = host.ctx_mut();
        *ctx.merge_pending = None;
        *ctx.status = "不能跨越筛选隐藏行合并内容，请先清除筛选或仅选择可见行".into();
        return;
    }
    if !prepare_merge_preflight(host, si, &[(r1, c1, r2, c2)], "合并内容") {
        return;
    }
    let collect_wire = host.should_collect_style_wire();
    let mut center_wire = Vec::new();
    let keys = sheetcore::undo::rect_keys(r1, c1, r2, c2);
    let (before_merges, after_merges, deltas, rich_notes, changed_cells, focus) = {
        let mut ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        let mut joined = String::new();
        let mut units = 0usize;
        let mut converts_inputs = false;
        for &(r, c) in &keys {
            let Some(cell) = sh.authored_input(r, c) else { continue };
            if cell.is_blank() {
                continue;
            }
            let display = ctx.wb.display_cell(si, r, c);
            if display.is_empty() {
                *ctx.status = "存在未显示内容的非空单元格，已取消拼接并保留原始内容".into();
                return;
            }
            converts_inputs |= cell.formula.is_some()
                || !matches!(&cell.value, sheetcore::Value::Text(raw) if raw.as_ref() == display);
            units += display.encode_utf16().count() + usize::from(!joined.is_empty());
            if units > 32_767 {
                *ctx.status = "拼接结果超过单元格长度上限，已取消合并".into();
                return;
            }
            if !joined.is_empty() {
                joined.push(' ');
            }
            joined.push_str(&display);
        }
        // Direct ribbon and F4 actions have not passed through the discard dialog.
        if converts_inputs && !confirmed {
            let removed = keys.iter().copied()
                .filter(|&pos| pos != (r1, c1))
                .filter_map(|(r, c)| {
                    let cell = sh.authored_input(r, c)?;
                    (!cell.is_blank()).then(|| (r, c, cell.into_owned()))
                })
                .collect();
            *ctx.merge_pending = Some(MergePending {
                wb_epoch: ctx.wb_epoch,
                doc_gen: *ctx.doc_gen,
                sheet: si,
                rect: (r1, c1, r2, c2),
                anchor: sh
                    .authored_input(r1, c1)
                    .map(|cell| cell.into_owned())
                    .unwrap_or_default(),
                anchor_display: ctx.wb.display_cell(si, r1, c1),
                removed,
                kind: MergeKind::JoinText,
                center_after_merge: false,
                confirmed: false,
            });
            *ctx.status = "拼接会把原始内容转为静态显示文本，请确认后继续".into();
            return;
        }
        let before_merges = ctx.wb.sheet(si).merges.clone();
        let deltas = sheetcore::undo::capture(ctx.wb.sheet(si), si, &keys);
        let before_rich = crate::fill_ops::capture_rich_before_coords(ctx.wb.sheet(si), &keys);
        let mut changed_cells: Vec<(u32, u32)> = Vec::new();
        if center {
            let budget = StyleBudget::capture(ctx.wb, [si], keys.len() as u64);
            center_wire = ctx
                .wb
                .apply_style_coords_xy(si, &keys, collect_wire, |st, _, _| st.halign = 2);
            if !budget.accept(&mut ctx) {
                return;
            }
        }
        {
            let sheet = ctx.wb.sheet_mut(si);
            sheet.unmerge_range(r1, c1, r2, c2);
            if !joined.is_empty() {
                sheet.set(
                    r1,
                    c1,
                    sheetcore::model::Cell {
                        value: sheetcore::model::Value::Text(joined.into()),
                        formula: None,
                    },
                );
                changed_cells.push((r1, c1));
            }
            for r in r1..=r2 {
                for c in c1..=c2 {
                    if r == r1 && c == c1 {
                        continue;
                    }
                    if sheet.authored_input(r, c).is_some_and(|cell| !cell.is_blank()) {
                        sheet.set(
                            r,
                            c,
                            sheetcore::model::Cell {
                                value: sheetcore::model::Value::Empty,
                                formula: None,
                            },
                        );
                        changed_cells.push((r, c));
                    }
                }
            }
            sheet.merge_range(r1, c1, r2, c2);
        }
        let after_merges = ctx.wb.sheet(si).merges.clone();
        let deltas = sheetcore::undo::finish(deltas, ctx.wb.sheet(si));
        let rich_notes = crate::fill_ops::finish_rich_note_edit(si, ctx.wb.sheet(si), before_rich);
        let focus = (si, ctx.sel.0, ctx.sel.1);
        (before_merges, after_merges, deltas, rich_notes, changed_cells, focus)
    };
    if before_merges != after_merges || !deltas.is_empty() || rich_notes.is_some() {
        let _delegated_scope = host
            .has_peer_and_net()
            .then(crate::collab_session::scoped_delegated_post_commit_sync);
        host.commit_cell_action_with_notes_tx(
            sheetcore::undo::Action {
                label: "合并内容".into(),
                merges: sheetcore::undo::MergeEdit::between(si, &before_merges, &after_merges),
                deltas,
                focus,
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            rich_notes,
            false,
            sheetcore::tx::RecalcScope::None,
            false,
            true,
        );
        if host.has_peer_and_net() {
            host.broadcast_peer_cell_ops(si, &changed_cells);
            host.broadcast_net_merge(si, (r1, c1, r2, c2), true);
        }
        if !changed_cells.is_empty() {
            let touched: Vec<(usize, u32, u32)> =
                changed_cells.iter().map(|&(r, c)| (si, r, c)).collect();
            host.fast_recalc_cells(&touched);
        }
        if !center_wire.is_empty() {
            host.sync_style_edits_with_before(si, center_wire);
        }
        host.set_repeat_action(RepeatAction::MergeContents);
        *host.ctx_mut().status = "已将显示文本拼接到左上角并合并单元格".into();
    }
}

/// 拆分并填充内容（WPS 特性）：仅取消筛选可见行上的合并单元格，并将每个合并区左上角的值/公式与样式填充到拆出的每个单元格。
pub(crate) fn unmerge_and_fill(host: &mut impl CellStyleHost) {
    if host.edit_blocked() {
        return;
    }
    let rects = host.visible_rects_for_filter(&host.sel_rects());
    if rects.is_empty() {
        *host.ctx_mut().status = "选区内没有可见单元格（筛选隐藏行已保留）".into();
        return;
    }
    let (si, matching_merges, had_cross_hidden) = {
        let ctx = host.ctx_mut();
        let si = ctx.sheet_idx;
        let sh = ctx.wb.sheet(si);
        let mut matching_merges = Vec::new();
        let mut had_cross_hidden = false;
        for &(mr1, mc1, mr2, mc2) in &sh.merges {
            if rects.iter().any(|&(sr1, sc1, sr2, sc2)| {
                mr1 <= sr2 && mr2 >= sr1 && mc1 <= sc2 && mc2 >= sc1
            }) {
                if sh.hidden_rows.intersects_range(mr1, mr2) {
                    had_cross_hidden = true;
                } else {
                    matching_merges.push((mr1, mc1, mr2, mc2));
                }
            }
        }
        (si, matching_merges, had_cross_hidden)
    };
    if matching_merges.is_empty() {
        *host.ctx_mut().status = if had_cross_hidden {
            "所选合并区域跨越筛选隐藏行，请先清除筛选后再拆分并填充".into()
        } else {
            "所选区域没有合并单元格".into()
        };
        return;
    }
    if matching_merges
        .iter()
        .any(|&r| host.rect_overlaps_pivot_merges(si, r))
    {
        *host.ctx_mut().status = "不能拆分数据透视表内置的合并单元格".into();
        return;
    }
    let total_cells: u64 = matching_merges
        .iter()
        .map(|&(mr1, mc1, mr2, mc2)| (mr2 - mr1 + 1) as u64 * (mc2 - mc1 + 1) as u64)
        .sum();
    if total_cells > 200_000 {
        *host.ctx_mut().status = "拆分并填充范围过大（单次最多支持 20 万个单元格）".into();
        return;
    }
    let hits_cse_array = {
        let sh = host.ctx_mut().wb.sheet(si);
        !sh.arrays.is_empty()
            && matching_merges
                .iter()
                .any(|&m| rect_overlaps_any_cse_array(sh, m))
    };
    if hits_cse_array {
        *host.ctx_mut().status = "不能对包含数组公式的区域执行拆分并填充内容".into();
        return;
    }
    let mut req = crate::tx_exec::AccessRequirements::for_sheet(si).with_format_cells();
    for &m in &matching_merges {
        req = req.with_content_rect(m);
    }
    if !host.preflight_access(&req, "拆分并填充内容") {
        return;
    }
    let mut keys: Vec<(u32, u32)> = Vec::with_capacity(total_cells as usize);
    for &(mr1, mc1, mr2, mc2) in &matching_merges {
        keys.extend(sheetcore::undo::rect_keys(mr1, mc1, mr2, mc2));
    }
    keys.sort_unstable();
    keys.dedup();
    let need_style_wire = host.has_peer_and_net();
    let (before_merges, after_merges, deltas, rich_notes, filled_cells, style_wire, focus) = {
        let ctx = host.ctx_mut();
        *ctx.merge_pending = None;
        let before_merges = ctx.wb.sheet(si).merges.clone();
        let deltas = sheetcore::undo::capture(ctx.wb.sheet(si), si, &keys);
        let before_rich = crate::fill_ops::capture_rich_before_coords(ctx.wb.sheet(si), &keys);
        let mut filled_cells: Vec<(u32, u32)> = Vec::new();
        let mut style_wire: Vec<(u32, u32, sheetcore::style::CellStyle)> = Vec::new();
        let mut unmerged_bulk = false;
        let preserve_prot = ctx
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet);
        let mut prot_cache: HashMap<(bool, bool, u16), u16> = HashMap::new();
        for &(mr1, mc1, mr2, mc2) in &matching_merges {
            let (anchor_cell, anchor_sid) = {
                let sh = ctx.wb.sheet(si);
                (
                    sh.authored_input(mr1, mc1)
                        .map(|c| c.into_owned())
                        .unwrap_or_default(),
                    sh.style_of(mr1, mc1),
                )
            };
            let anchor_style = (!preserve_prot && need_style_wire)
                .then(|| ctx.wb.styles.get(anchor_sid).clone());
            let mut styles =
                std::mem::replace(&mut ctx.wb.styles, sheetcore::style::StyleTable::new());
            let sh = ctx.wb.sheet_mut(si);
            if !unmerged_bulk {
                // Bulk unmerge once before filling to eliminate O(M^2) per-merge Vec::retain.
                sh.unmerge_rects(&matching_merges);
                unmerged_bulk = true;
            }
            for r in mr1..=mr2 {
                for c in mc1..=mc2 {
                    if r == mr1 && c == mc1 {
                        continue;
                    }
                    let next_cell = if let Some(f) = anchor_cell.formula.as_deref() {
                        sheetcore::model::Cell {
                            value: anchor_cell.value.clone(),
                            formula: Some(
                                sheetcore::cf::shift_formula(f, r - mr1, c - mc1).into(),
                            ),
                        }
                    } else {
                        anchor_cell.clone()
                    };
                    let anchor_sid = if preserve_prot {
                        styles.protected_format_id(sh.style_of(r, c), anchor_sid, &mut prot_cache)
                    } else {
                        anchor_sid
                    };
                    sh.set(r, c, next_cell);
                    sh.set_style(r, c, anchor_sid);
                    filled_cells.push((r, c));
                    if preserve_prot && need_style_wire {
                        style_wire.push((r, c, styles.get(anchor_sid).clone()));
                    } else if let Some(st) = anchor_style.as_ref() {
                        style_wire.push((r, c, st.clone()));
                    }
                }
            }
            ctx.wb.styles = styles;
        }
        let after_merges = ctx.wb.sheet(si).merges.clone();
        let deltas = sheetcore::undo::finish(deltas, ctx.wb.sheet(si));
        let rich_notes = crate::fill_ops::finish_rich_note_edit(si, ctx.wb.sheet(si), before_rich);
        let focus = (si, ctx.sel.0, ctx.sel.1);
        (before_merges, after_merges, deltas, rich_notes, filled_cells, style_wire, focus)
    };
    if before_merges != after_merges || !deltas.is_empty() || rich_notes.is_some() {
        let _delegated_scope = host
            .has_peer_and_net()
            .then(crate::collab_session::scoped_delegated_post_commit_sync);
        host.commit_cell_action_with_notes_tx(
            sheetcore::undo::Action {
                label: "拆分并填充内容".into(),
                merges: sheetcore::undo::MergeEdit::between(si, &before_merges, &after_merges),
                deltas,
                focus,
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            rich_notes,
            false,
            sheetcore::tx::RecalcScope::None,
            false,
            true,
        );
        if host.has_peer_and_net() {
            for &m in &matching_merges {
                host.broadcast_net_merge(si, m, false);
            }
            host.broadcast_peer_cell_ops(si, &filled_cells);
            if !style_wire.is_empty() {
                host.broadcast_net_style(si, style_wire);
            }
        }
        if !filled_cells.is_empty() {
            let touched: Vec<(usize, u32, u32)> =
                filled_cells.iter().map(|&(r, c)| (si, r, c)).collect();
            host.fast_recalc_cells(&touched);
        }
        {
            let ctx = host.ctx_mut();
            ctx.wb.dirty = true;
            *ctx.status = format!("已拆分 {} 处合并区域并填充内容", matching_merges.len());
        }
        host.set_repeat_action(RepeatAction::UnmergeFill);
        host.mark_last_edit();
    }
}

/// 格式对话框点「确定」：先落格式，再执行挂起的合并动作。
pub(crate) fn commit_fmt_merge(host: &mut impl CellStyleHost) {
    let pending = host.ctx_mut().format_dlg.fmt_merge_pending.take();
    if let Some(on) = pending {
        toggle_merge(host, on);
    }
}

// ============================================================================
// 5. 条件格式规则平移与格式刷
// ============================================================================

/// 按 `(dr, dc)` 平移条件格式规则中的相对单元格引用（尊重 `$` 绝对锁定，支持正负位移）。
pub(crate) fn translate_cf_rules(
    rules: &mut [sheetcore::cf::CfRule],
    dr: i64,
    dc: i64,
    sheet_name: &str,
) {
    if dr == 0 && dc == 0 {
        return;
    }
    let shift_expr = |s: &mut String| {
        if !s.trim().is_empty() {
            *s = sheetcore::refs::translate(s, dr, dc, sheet_name);
        }
    };
    for rule in rules.iter_mut() {
        match &mut rule.kind {
            sheetcore::cf::CfKind::Expr { formula, .. } => shift_expr(formula),
            sheetcore::cf::CfKind::CellIs { a, b, .. } => {
                shift_expr(a);
                shift_expr(b);
            }
            sheetcore::cf::CfKind::Scale { points } => {
                for (cfvo, _) in points.iter_mut() {
                    if cfvo.kind == sheetcore::cf::CfvoKind::Formula {
                        shift_expr(&mut cfvo.formula);
                    }
                }
            }
            sheetcore::cf::CfKind::Bar { min, max, .. } => {
                if min.kind == sheetcore::cf::CfvoKind::Formula {
                    shift_expr(&mut min.formula);
                }
                if max.kind == sheetcore::cf::CfvoKind::Formula {
                    shift_expr(&mut max.formula);
                }
            }
            sheetcore::cf::CfKind::IconSet { thresholds, .. } => {
                for cfvo in thresholds.iter_mut() {
                    if cfvo.kind == sheetcore::cf::CfvoKind::Formula {
                        shift_expr(&mut cfvo.formula);
                    }
                }
            }
            _ => {}
        }
    }
}

const MAX_PAINTER_TILED_CF_RANGES: usize = 65_536;

/// Same block-local compression as apply_painter_cf_to_sheet. A full source
/// dimension costs one span. Partial tiles count only if their start is visible.
fn painter_cf_fits(
    p: &FormatPainter,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
    sh: u32,
    sw: u32,
) -> bool {
    fn copies(first: u32, last: u32, period: u32, len: u32) -> usize {
        if first == 0 && last + 1 >= period {
            return 1;
        }
        if first >= len {
            return 0;
        }
        ((len - 1 - first) / period + 1) as usize
    }
    p.cf_blocks.iter().all(|blk| {
        let mut used = 0usize;
        for &(dr1, dc1, dr2, dc2) in &blk.ranges {
            let nr = copies(dr1, dr2, sh, r2 - r1 + 1);
            let nc = copies(dc1, dc2, sw, c2 - c1 + 1);
            used = used.saturating_add(nr.saturating_mul(nc));
            if used > MAX_PAINTER_TILED_CF_RANGES {
                return false;
            }
        }
        true
    })
}

/// 仅向 `CfSheet` 平铺格式刷携带的条件格式块，便于经由统一条件格式事务路径提交并协作同步。
fn apply_painter_cf_to_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    sheet_name: &str,
    p: &FormatPainter,
    target: (u32, u32, u32, u32),
    sh: u32,
    sw: u32,
) -> bool {
    if p.cf_blocks.is_empty() {
        return false;
    }
    let (tr1, tc1, tr2, tc2) = target;
    let previous_sizes = (cf.dxfs.len(), cf.blocks.len());
    let mut dxf_map = Vec::with_capacity(p.cf_dxfs.len());
    for dxf in &p.cf_dxfs {
        if let Some(pos) = cf.dxfs.iter().position(|x| x == dxf) {
            dxf_map.push(pos);
        } else {
            dxf_map.push(cf.dxfs.len());
            cf.dxfs.push(dxf.clone());
        }
    }
    for blk in &p.cf_blocks {
        let mut tiled_ranges: Vec<(u32, u32, u32, u32)> = Vec::new();
        if blk.ranges.len() == 1 && blk.ranges[0] == (0, 0, sh - 1, sw - 1) {
            tiled_ranges.push((tr1, tc1, tr2, tc2));
        } else {
            for &(dr1, dc1, dr2, dc2) in &blk.ranges {
                let full_h = dr1 == 0 && dr2 + 1 >= sh;
                let full_w = dc1 == 0 && dc2 + 1 >= sw;
                if full_h && full_w {
                    tiled_ranges.push((tr1, tc1, tr2, tc2));
                } else if full_h {
                    let mut tc_off = 0u32;
                    while tc1.saturating_add(tc_off) <= tc2
                        && tiled_ranges.len() < MAX_PAINTER_TILED_CF_RANGES
                    {
                        let nc1 = tc1 + tc_off + dc1;
                        let nc2 = (tc1 + tc_off + dc2).min(tc2);
                        if nc1 <= nc2 {
                            tiled_ranges.push((tr1, nc1, tr2, nc2));
                        }
                        let Some(next_c) = tc_off.checked_add(sw) else {
                            break;
                        };
                        tc_off = next_c;
                    }
                } else if full_w {
                    let mut tr_off = 0u32;
                    while tr1.saturating_add(tr_off) <= tr2
                        && tiled_ranges.len() < MAX_PAINTER_TILED_CF_RANGES
                    {
                        let nr1 = tr1 + tr_off + dr1;
                        let nr2 = (tr1 + tr_off + dr2).min(tr2);
                        if nr1 <= nr2 {
                            tiled_ranges.push((nr1, tc1, nr2, tc2));
                        }
                        let Some(next_r) = tr_off.checked_add(sh) else {
                            break;
                        };
                        tr_off = next_r;
                    }
                } else {
                    let mut tr_off = 0u32;
                    'cf_tile_outer: while tr1.saturating_add(tr_off) <= tr2 {
                        let mut tc_off = 0u32;
                        while tc1.saturating_add(tc_off) <= tc2 {
                            let nr1 = tr1 + tr_off + dr1;
                            let nc1 = tc1 + tc_off + dc1;
                            let nr2 = (tr1 + tr_off + dr2).min(tr2);
                            let nc2 = (tc1 + tc_off + dc2).min(tc2);
                            if nr1 <= nr2 && nc1 <= nc2 {
                                tiled_ranges.push((nr1, nc1, nr2, nc2));
                                if tiled_ranges.len() >= MAX_PAINTER_TILED_CF_RANGES {
                                    break 'cf_tile_outer;
                                }
                            }
                            let Some(next_c) = tc_off.checked_add(sw) else {
                                break;
                            };
                            tc_off = next_c;
                        }
                        let Some(next_r) = tr_off.checked_add(sh) else {
                            break;
                        };
                        tr_off = next_r;
                    }
                }
            }
        }
        if !tiled_ranges.is_empty() {
            let mut rules = blk.rules.clone();
            for r_item in &mut rules {
                r_item.kind.remap_dxf(&dxf_map);
            }
            if let (Some(&(rel_r1, rel_c1, _, _)), Some(&(dst_r1, dst_c1, _, _))) =
                (blk.ranges.first(), tiled_ranges.first())
            {
                let src_ar = p.rect.0.saturating_add(rel_r1);
                let src_ac = p.rect.1.saturating_add(rel_c1);
                let dr = i64::from(dst_r1) - i64::from(src_ar);
                let dc = i64::from(dst_c1) - i64::from(src_ac);
                translate_cf_rules(&mut rules, dr, dc, sheet_name);
            }
            cf.blocks.push(sheetcore::cf::CfBlock {
                ranges: tiled_ranges,
                rules,
                ..Default::default()
            });
        }
    }
    previous_sizes != (cf.dxfs.len(), cf.blocks.len())
}

/// 格式刷：把源区域样式（含同簿跨表、合并格与条件格式）按行列重复铺到当前选区（含多选区并跳过筛选隐藏行），单步原子撤销并同步自动换行行高。
pub(crate) fn apply_format_painter(host: &mut impl CellStyleHost) {
    let p = {
        let ctx = host.ctx_mut();
        let Some(p) = ctx.format_painter.clone() else {
            return;
        };
        if p.wb_epoch != ctx.wb_epoch {
            *ctx.format_painter = None;
            *ctx.painter_double = false;
            *ctx.status = "文档已切换，格式刷已取消".into();
            return;
        }
        p
    };
    let (sr1, sc1, sr2, sc2) = p.rect;
    let sh = sr2 - sr1 + 1;
    let sw = sc2 - sc1 + 1;
    if sh == 0 || sw == 0 {
        *host.ctx_mut().format_painter = None;
        return;
    }
    let si = host.ctx_mut().sheet_idx;
    let sheet_protected = host
        .ctx_mut()
        .wb
        .sheet(si)
        .protection
        .as_ref()
        .is_some_and(|pr| pr.sheet);
    let row_uniform = (1..p.styles.len()).all(|r| p.styles[r] == p.styles[0]);
    let raw_sel_rects = host.sel_rects();
    let mut targets: Vec<((u32, u32, u32, u32), (u32, u32), bool)> = Vec::new();
    let mut visible_rects: Vec<(u32, u32, u32, u32)> = Vec::new();
    for raw_rect in raw_sel_rects {
        let is_full_sheet = sheetcore::transfer::covers_all_rows(raw_rect.0, raw_rect.2)
            && sheetcore::transfer::covers_all_columns(raw_rect.1, raw_rect.3);
        let preserve_full_sheet_axis = !host.has_net()
            && row_uniform
            && is_full_sheet
            && {
                let sh = host.ctx_mut().wb.sheet(si);
                (!sheet_protected || sh.hidden_rows.is_empty())
                    && sh.hidden_rows.len() < sheetcore::sync::MAX_ROWS as usize
                    && (sh.hidden_rows.is_empty()
                        || sh.full_uniform_col_style().is_some()
                        || (sh.col_styles.is_empty() && p.styles[0].iter().all(|&sid| sid == 0)))
            };
        if preserve_full_sheet_axis {
            let allow_merges = !host.rect_overlaps_any_pivot(si, raw_rect);
            targets.push((raw_rect, (raw_rect.0, raw_rect.1), allow_merges));
            visible_rects.push(raw_rect);
            continue;
        }
        let vis = visible_style_rects(host.ctx_mut().wb.sheet(si), &[raw_rect]);
        for slice in vis {
            let allow_merges = !host.rect_overlaps_any_pivot(si, slice);
            targets.push((slice, (raw_rect.0, raw_rect.1), allow_merges));
            visible_rects.push(slice);
        }
    }
    if targets.is_empty() {
        *host.ctx_mut().status = "选区内没有可见单元格（筛选隐藏行已保留）".into();
        return;
    }
    let area: u64 = visible_rects
        .iter()
        .map(|&(r1, c1, r2, c2)| u64::from(r2 - r1 + 1).saturating_mul(u64::from(c2 - c1 + 1)))
        .fold(0u64, u64::saturating_add);
    if host.has_net() && area > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
        *host.ctx_mut().status = "目标区域太大（超过 50 万格），格式刷不执行".into();
        return;
    }
    let mut paint_req = crate::tx_exec::AccessRequirements::for_sheet(si);
    for &rect in &visible_rects {
        paint_req = paint_req.with_format_rect(rect);
    }
    if !p.merges.is_empty() {
        for &(rect, _, allow_merges) in &targets {
            if allow_merges {
                paint_req = paint_req.with_content_rect(rect);
            }
        }
    }
    if !host.preflight_access(&paint_req, "格式刷") {
        return;
    }
    let can_format_cf = !p.cf_blocks.is_empty()
        && host
            .ctx_mut()
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_none_or(|pr| !pr.sheet || pr.can(sheetcore::protection::ProtOp::FormatCells));
    for &(rect, _, allow) in &targets {
        if allow
            && !p.merges.is_empty()
            && !host
                .ctx_mut()
                .wb
                .sheet(si)
                .painter_merges_fit(&p.merges, rect, sh, sw)
        {
            *host.ctx_mut().status = "格式刷的合并范围过大，未应用，请缩小选区".into();
            return;
        }
        if can_format_cf && !painter_cf_fits(&p, rect, sh, sw) {
            *host.ctx_mut().status = "格式刷的条件格式区域过多，未应用，请缩小选区".into();
            return;
        }
    }
    if !host.has_net() && area > sheetcore::undo::COW_BATCH_THRESHOLD as u64 {
        let (before_sheet, focus, clamped_note) = {
            let ctx = host.ctx_mut();
            let before_sheet = ctx.wb.sheet(si).clone();
            let clamped_note = ctx.wb.apply_format_painter_cow_projected(
                si,
                &p.styles,
                &p.merges,
                &targets,
                |cf, name, rect| {
                    can_format_cf && apply_painter_cf_to_sheet(cf, name, &p, rect, sh, sw)
                },
            );
            let focus = (si, ctx.sel.0, ctx.sel.1);
            (before_sheet, focus, clamped_note)
        };
        let undo_id = host.commit_cow_batch_tx(
            "格式刷",
            si,
            &before_sheet,
            focus,
            sheetcore::tx::RecalcScope::None,
            true,
        );
        if undo_id.is_some() {
            host.audit_note_style_rects("格式刷", si, &visible_rects, undo_id);
            host.sync_wrap_rows_after_style_edit(undo_id, true, true);
        }
        crate::recalc_sched::dispose_large_value(before_sheet);
        let ctx = host.ctx_mut();
        if p.continuous {
            *ctx.status = "格式刷（连续）：继续选择目标区域，Esc 结束".into();
        } else if clamped_note {
            *ctx.format_painter = None;
            *ctx.status = "已套用格式（超大重复图案已按数据边界截断）".into();
        } else {
            *ctx.format_painter = None;
            *ctx.status = "已套用格式".into();
        }
        return;
    }
    let has_net = host.has_net();
    let in_collab = has_net || host.should_queue_rejoin_outbox();
    let room_original = can_format_cf
        .then(|| host.room_paste_original(true))
        .flatten();
    let (changes, wire, before_merges, after_merges, before_cf, cf_changed, focus, undo_site) = {
        let ctx = host.ctx_mut();
        let before_cf =
            (can_format_cf && room_original.is_none()).then(|| ctx.wb.sheet(si).cf.clone());
        let (changes, wire, before_merges, after_merges, cf_changed) = ctx
            .wb
            .apply_format_painter_deltas(
                si,
                &p.styles,
                &p.merges,
                &targets,
                in_collab && room_original.is_none(),
                |cf, name, rect| {
                    can_format_cf && apply_painter_cf_to_sheet(cf, name, &p, rect, sh, sw)
                },
            );
        let focus = (si, ctx.sel.0, ctx.sel.1);
        let undo_site = ctx.undo.site;
        (
            changes,
            wire,
            before_merges,
            after_merges,
            before_cf,
            cf_changed,
            focus,
            undo_site,
        )
    };
    let merge_edit = sheetcore::undo::MergeEdit::between(si, &before_merges, &after_merges);
    if let Some(original) = room_original {
        if changes.is_empty() && merge_edit.is_none() && !cf_changed {
            *host.ctx_mut().wb = original;
            let ctx = host.ctx_mut();
            if p.continuous {
                *ctx.status = "格式刷（连续）：继续选择目标区域，Esc 结束".into();
            } else {
                *ctx.format_painter = None;
                *ctx.status = "已套用格式".into();
            }
            return;
        }
        host.ctx_mut().wb.normalize_displayed_format_targets(
            si,
            original.sheet(si),
            changes.iter().map(|d| (d.row, d.col)),
        );
        if !host.submit_room_paste(original, false, false) {
            return;
        }
        if !p.continuous {
            *host.ctx_mut().format_painter = None;
        }
        return;
    }
    let changed_old_cf = before_cf.filter(|old| {
        cf_changed && *old != host.ctx_mut().wb.sheet(si).cf
    });
    if in_collab {
        host.sync_style_edits_with_before(si, wire);
        if merge_edit.is_some() {
            let before_set: HashSet<_> = before_merges.iter().copied().collect();
            for &m in &after_merges {
                if !before_set.contains(&m) {
                    host.sync_merge_edit(si, m, true);
                }
            }
        }
    }
    let mut committed_undo_id = None;
    if !changes.is_empty() || merge_edit.is_some() || changed_old_cf.is_some() {
        let _delegated_scope = (has_net && changed_old_cf.is_none())
            .then(crate::collab_session::scoped_delegated_pre_broadcast_cell_action);
        let invalidate = merge_edit.is_some() || changed_old_cf.is_some();
        let action = sheetcore::undo::Action {
            label: "格式刷".into(),
            deltas: changes,
            focus,
            snap_before: None,
            snap_after: None,
            by_site: undo_site,
            shapes: None,
            pictures: None,
            merges: merge_edit,
            refresh_sizes: None,
        };
        committed_undo_id = if let Some(old_cf) = changed_old_cf {
            let mut refs = sheetcore::undo::MoveReferences::default();
            refs.record_pasted_cf(host.ctx_mut().wb.sheet(si), old_cf);
            host.commit_cell_action_with_refs_tx(
                action,
                refs,
                false,
                sheetcore::tx::RecalcScope::None,
                true,
            )
        } else {
            host.commit_cell_action_tx(
                action,
                false,
                sheetcore::tx::RecalcScope::None,
                invalidate,
            )
        };
    }
    if committed_undo_id.is_some() {
        host.sync_wrap_rows_after_style_edit(committed_undo_id, true, true);
    }
    let ctx = host.ctx_mut();
    if p.continuous {
        *ctx.status = "格式刷（连续）：继续选择目标区域，Esc 结束".into();
    } else {
        *ctx.format_painter = None;
        *ctx.status = "已套用格式".into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::{Cell, Value, Workbook};

    struct MockCellStyleHost {
        wb: Workbook,
        undo: sheetcore::undo::UndoStack,
        sheet_idx: usize,
        sel: (u32, u32),
        sel_end: (u32, u32),
        extra_sel: Vec<(u32, u32, u32, u32)>,
        doc_gen: u64,
        wb_epoch: u64,
        status: String,
        selected_sheets: BTreeSet<usize>,
        merge_pending: Option<MergePending>,
        format_painter: Option<FormatPainter>,
        painter_double: bool,
        format_dlg: FormatDialogState,
        deps_pending: bool,
        repeat_actions: Vec<RepeatAction>,
        recalc_calls: usize,
        clear_calls: usize,
    }

    impl MockCellStyleHost {
        fn new() -> Self {
            Self {
                wb: Workbook::new_blank(),
                undo: sheetcore::undo::UndoStack::default(),
                sheet_idx: 0,
                sel: (0, 0),
                sel_end: (0, 0),
                extra_sel: Vec::new(),
                doc_gen: 1,
                wb_epoch: 1,
                status: String::new(),
                selected_sheets: BTreeSet::new(),
                merge_pending: None,
                format_painter: None,
                painter_double: false,
                format_dlg: FormatDialogState {
                    fmt_dlg: false,
                    rich_edit_mode: false,
                    fmt_merge_pending: None,
                    fmt_state: FmtState::default(),
                    fmt_orig: FmtState::default(),
                    fmt_mixed: FmtMixed::default(),
                    fmt_touched: FmtTouched::default(),
                    fmt_tab: 0,
                    fmt_num_cat: 0,
                    fmt_num_dec: 2,
                    fmt_num_sep: false,
                    fmt_num_neg: 0,
                    fmt_num_sym: sheetcore::currency::CURRENCY_CNY_IDX,
                    fmt_num_cur_mode: sheetcore::currency::CurrencyDisplayMode::Symbol,
                    fmt_num_sym_search: String::new(),
                    fmt_num_zero: 0,
                    fmt_num_pct_style: 0,
                    fmt_num_sci_eng: false,
                    fmt_num_date_group: 0,
                    fmt_num_special_group: sheetcore::number_format_catalog::SPECIAL_UNIT_GROUP_IDX,
                    fmt_num_custom_search: String::new(),
                    fmt_font_search: String::new(),
                    fmt_lines: [Default::default(); 8],
                    fmt_line_edits: [false; 8],
                    fmt_border_style: 1,
                    fmt_border_color: [0, 0, 0],
                },
                deps_pending: false,
                repeat_actions: Vec::new(),
                recalc_calls: 0,
                clear_calls: 0,
            }
        }
    }

    impl CellStyleHost for MockCellStyleHost {
        fn ctx_mut(&mut self) -> CellStyleCtx<'_> {
            CellStyleCtx {
                wb: &mut self.wb,
                undo: &mut self.undo,
                sheet_idx: self.sheet_idx,
                sel: &mut self.sel,
                sel_end: &mut self.sel_end,
                extra_sel: &self.extra_sel,
                doc_gen: &mut self.doc_gen,
                wb_epoch: self.wb_epoch,
                status: &mut self.status,
                selected_sheets: &self.selected_sheets,
                merge_pending: &mut self.merge_pending,
                format_painter: &mut self.format_painter,
                painter_double: &mut self.painter_double,
                format_dlg: &mut self.format_dlg,
                deps_pending: self.deps_pending,
            }
        }

        fn sel_rect(&self) -> (u32, u32, u32, u32) {
            (
                self.sel.0.min(self.sel_end.0),
                self.sel.1.min(self.sel_end.1),
                self.sel.0.max(self.sel_end.0),
                self.sel.1.max(self.sel_end.1),
            )
        }

        fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> {
            let mut rects = vec![self.sel_rect()];
            rects.extend_from_slice(&self.extra_sel);
            rects
        }

        fn visible_rects_for_filter(
            &self,
            rects: &[(u32, u32, u32, u32)],
        ) -> Vec<(u32, u32, u32, u32)> {
            let hidden = &self.wb.sheet(self.sheet_idx).hidden_rows;
            if hidden.is_empty() {
                return rects.to_vec();
            }
            rects
                .iter()
                .copied()
                .filter(|&(r1, _, r2, _)| r1 != r2 || !hidden.contains(&r1))
                .collect()
        }

        fn read_border_draft(&mut self) {
            self.format_dlg.fmt_lines = Default::default();
            self.format_dlg.fmt_line_edits = [false; 8];
        }

        fn clear_selection_contents(&mut self) {
            self.clear_calls += 1;
        }

        fn edit_blocked(&mut self) -> bool {
            false
        }

        fn rects_have_locked(&self, _rects: &[(u32, u32, u32, u32)]) -> bool {
            false
        }

        fn rect_overlaps_any_pivot(&self, _sheet_idx: usize, _rect: (u32, u32, u32, u32)) -> bool {
            false
        }

        fn rect_overlaps_pivot_merges(
            &self,
            _sheet_idx: usize,
            _rect: (u32, u32, u32, u32),
        ) -> bool {
            false
        }

        fn write_preflight_on_op(
            &mut self,
            _sheet: usize,
            _keys: &[(u32, u32)],
            _what: &str,
            _op: Option<sheetcore::protection::ProtOp>,
        ) -> bool {
            true
        }

        fn preflight_access(
            &mut self,
            _req: &crate::tx_exec::AccessRequirements,
            _label: &str,
        ) -> bool {
            true
        }

        fn check_sparse_rect_preflight(
            &mut self,
            _sheet_idx: usize,
            _rect: (u32, u32, u32, u32),
            _sparse_keys: &[(u32, u32)],
            _op: &str,
        ) -> bool {
            true
        }

        fn has_net(&self) -> bool {
            false
        }

        fn has_peer_and_net(&self) -> bool {
            false
        }

        fn should_collect_style_wire(&self) -> bool {
            false
        }

        fn should_queue_rejoin_outbox(&self) -> bool {
            false
        }

        fn lock_conflict_rect(
            &self,
            _sheet_idx: usize,
            _rect: (u32, u32, u32, u32),
        ) -> Option<(String, u32, u32)> {
            None
        }

        fn locked_cells_in_rects(
            &self,
            _sheet_idx: usize,
            _rects: &[(u32, u32, u32, u32)],
        ) -> Vec<(u32, u32)> {
            Vec::new()
        }

        fn broadcast_local_axis_styles(
            &self,
            _sheet_idx: usize,
            _patch: sheetcore::sync::AxisStylePatch,
            _wire_styles: Vec<(u32, u32, sheetcore::style::CellStyle)>,
        ) -> bool {
            true
        }

        fn broadcast_net_style(
            &mut self,
            _sheet_idx: usize,
            _items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
        ) {
        }

        fn broadcast_net_merge(&mut self, _sheet_idx: usize, _rect: (u32, u32, u32, u32), _on: bool) {}

        fn sync_style_edits_with_before(
            &mut self,
            _sheet_idx: usize,
            _items: Vec<(u32, u32, sheetcore::style::CellStyle, sheetcore::style::CellStyle)>,
        ) {
        }

        fn queue_or_broadcast_merge(
            &mut self,
            _sheet_idx: usize,
            _rect: (u32, u32, u32, u32),
            _on: bool,
        ) {
        }

        fn sync_merge_edit(&mut self, _sheet_idx: usize, _rect: (u32, u32, u32, u32), _on: bool) {}

        fn commit_cf_edits(
            &mut self,
            label: &str,
            f: Box<dyn FnOnce(&mut sheetcore::cf::CfSheet) -> bool>,
        ) {
            let si = self.sheet_idx;
            let before = self.wb.sheet(si).cf.clone();
            let changed = {
                let sh = self.wb.sheet_mut(si);
                let ok = f(&mut sh.cf);
                if ok {
                    sh.cf_dirty = true;
                }
                ok
            };
            if changed {
                let after = self.wb.sheet(si).cf.clone();
                self.commit_meta_tx(
                    label,
                    (si, self.sel.0, self.sel.1),
                    sheetcore::undo::MetaEdit {
                        sheet: si,
                        cf: Some((before, after)),
                        ..Default::default()
                    },
                    sheetcore::tx::RecalcScope::None,
                    true,
                    Vec::new(),
                );
            }
        }

        fn sync_local_cell_ops_live(&mut self, _sheet_idx: usize, _cells: &[(u32, u32)]) {}

        fn broadcast_peer_cell_ops(&mut self, _sheet_idx: usize, _cells: &[(u32, u32)]) {}

        fn record_deltas(&mut self, label: &str, deltas: Vec<sheetcore::undo::CellDelta>) {
            if deltas.is_empty() {
                return;
            }
            self.undo.push(sheetcore::undo::Action {
                label: label.to_owned(),
                deltas,
                focus: (self.sheet_idx, self.sel.0, self.sel.1),
                merges: None,
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            });
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
        }

        fn commit_grouped_styles_tx(
            &mut self,
            label: &str,
            before: &[(usize, sheetcore::Sheet)],
            focus: (usize, u32, u32),
        ) -> Option<(u64, Vec<usize>)> {
            let (id, effects) = self
                .undo
                .commit_grouped_styles(label, before, &self.wb, focus)?;
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            Some((id, effects.touched_sheets))
        }

        fn commit_cow_batch_tx(
            &mut self,
            label: &str,
            sheet_idx: usize,
            before_sheet: &sheetcore::Sheet,
            focus: (usize, u32, u32),
            _recalc: sheetcore::tx::RecalcScope,
            _invalidate_render_caches: bool,
        ) -> Option<u64> {
            let before_id = self.undo.top_undo_id();
            self.undo.push_cow_batch(
                label.to_owned(),
                sheet_idx,
                before_sheet,
                self.wb.sheet(sheet_idx),
                focus,
            );
            let after_id = self.undo.top_undo_id();
            if after_id == before_id {
                return None;
            }
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            after_id
        }

        fn commit_cell_action_tx(
            &mut self,
            action: sheetcore::undo::Action,
            _record_revision: bool,
            _recalc: sheetcore::tx::RecalcScope,
            _invalidate_render_caches: bool,
        ) -> Option<u64> {
            if action.is_empty() {
                return None;
            }
            self.undo.push(action);
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            self.undo.top_undo_id()
        }

        fn commit_cell_action_with_notes_tx(
            &mut self,
            action: sheetcore::undo::Action,
            notes: Option<sheetcore::undo::NoteUndoEdit>,
            _record_revision: bool,
            _recalc: sheetcore::tx::RecalcScope,
            _invalidate_render_caches: bool,
            _broadcast_notes: bool,
        ) -> Option<u64> {
            let notes = notes.filter(|n| !n.is_empty());
            if action.is_empty() && notes.is_none() {
                return None;
            }
            if notes.is_some() {
                self.undo.push_with_notes(action, notes);
            } else {
                self.undo.push(action);
            }
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            self.undo.top_undo_id()
        }

        fn commit_cell_action_with_refs_tx(
            &mut self,
            action: sheetcore::undo::Action,
            refs: sheetcore::undo::MoveReferences,
            _record_revision: bool,
            _recalc: sheetcore::tx::RecalcScope,
            _invalidate_render_caches: bool,
        ) -> Option<u64> {
            if action.is_empty() && refs.is_empty() {
                return None;
            }
            self.undo.push_with_move_references(action, None, refs);
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            self.undo.top_undo_id()
        }

        fn commit_meta_tx(
            &mut self,
            label: &str,
            focus: (usize, u32, u32),
            edit: sheetcore::undo::MetaEdit,
            _recalc: sheetcore::tx::RecalcScope,
            _invalidate_render_caches: bool,
            _sync_kinds: Vec<(usize, sheetcore::sync::SheetMetaKind)>,
        ) -> u64 {
            let commit = sheetcore::tx::TxCommit::from_meta(label.to_owned(), focus, edit);
            self.undo.push_tx(commit)
        }

        fn audit_note_style_rects(
            &mut self,
            _label: &str,
            _sheet_idx: usize,
            _rects: &[(u32, u32, u32, u32)],
            _undo_id: Option<u64>,
        ) {
        }

        fn recalc_all_and_deps_adaptive(&mut self) {
            self.recalc_calls += 1;
        }

        fn fast_recalc_cells(&mut self, _keys: &[(usize, u32, u32)]) {
            self.recalc_calls += 1;
        }

        fn set_repeat_action(&mut self, act: RepeatAction) {
            self.repeat_actions.push(act);
        }

        fn mark_last_edit(&mut self) {}
    }

    #[test]
    fn adjust_format_decimals_handles_currency_percent_and_multisection() {
        assert_eq!(adjust_format_decimals("0", 1).as_deref(), Some("0.0"));
        assert_eq!(adjust_format_decimals("0.0", -1).as_deref(), Some("0"));
        assert_eq!(adjust_format_decimals("0", -1), None);
        assert_eq!(adjust_format_decimals("0%", 1).as_deref(), Some("0.0%"));
        assert_eq!(
            adjust_format_decimals("￥#,##0", 1).as_deref(),
            Some("￥#,##0.0")
        );
        assert_eq!(
            adjust_format_decimals("#,##0.0;(#,##0.0);\"-\";@", -1).as_deref(),
            Some("#,##0;(#,##0);\"-\";@")
        );
        // 第 4 段文本格式不改，引号内字符跳过
        assert_eq!(
            adjust_format_decimals("0.0;0.0;0.0;\"0.0\"@", 1).as_deref(),
            Some("0.00;0.00;0.00;\"0.0\"@")
        );
    }

    #[test]
    fn format_dialog_open_preview_apply_and_cancel_work_standalone() {
        let mut host = MockCellStyleHost::new();
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(1234.5),
                formula: None,
            },
        );
        host.sel = (0, 0);
        host.sel_end = (0, 1);

        // 先给 B1 加粗，打开对话框时应识别出 bold 混合态
        let bold_id = {
            let mut st = host.wb.styles.get(0).clone();
            st.bold = true;
            host.wb.styles.intern(st)
        };
        host.wb.sheet_mut(0).set_style(0, 1, bold_id);

        open_format_dialog(&mut host);
        assert!(host.format_dlg.fmt_dlg);
        assert!(host.format_dlg.fmt_mixed.bold);

        host.format_dlg.fmt_state.format = "#,##0.00".into();
        host.format_dlg.fmt_touched.format = true;
        assert_eq!(
            format_dialog_preview(&host.wb, 0, host.sel, &host.format_dlg.fmt_state.format),
            "1,234.50"
        );

        apply_format_dialog(&mut host);
        assert!(!host.format_dlg.fmt_dlg);
        assert_eq!(current_style_ref(&host.wb, 0, (0, 0)).format, "#,##0.00");
        assert_eq!(current_style_ref(&host.wb, 0, (0, 1)).format, "#,##0.00");
        // 未动过的 bold 字段在 B1 上必须保留
        assert!(current_style_ref(&host.wb, 0, (0, 1)).bold);

        open_format_dialog(&mut host);
        host.format_dlg.fmt_merge_pending = Some(true);
        cancel_format_dialog(&mut host.format_dlg);
        assert!(!host.format_dlg.fmt_dlg);
        assert!(host.format_dlg.fmt_merge_pending.is_none());
    }

    #[test]
    fn merge_confirm_across_contents_and_unmerge_fill_work_standalone() {
        let mut host = MockCellStyleHost::new();
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("A".into()),
                formula: None,
            },
        );
        host.wb.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Text("B".into()),
                formula: None,
            },
        );
        host.sel = (0, 0);
        host.sel_end = (0, 1);

        // 首次合并不直接删 B1，弹出确认弹窗；通过确认动作才执行
        toggle_merge(&mut host, true);
        assert!(host.merge_pending.is_some());
        assert_eq!(host.merge_pending.as_ref().unwrap().anchor_display, "A");
        assert!(host.wb.sheet(0).merges.is_empty());

        // 仅重复调用 toggle_merge 不得静默确认删数据
        toggle_merge(&mut host, true);
        assert!(host.merge_pending.is_some());
        assert!(host.wb.sheet(0).merges.is_empty());

        assert!(resolve_merge_pending(
            &mut host,
            crate::small_dialogs::workspace_info::MergeConfirmChoice::ConfirmDiscard
        ));
        assert!(host.merge_pending.is_none());
        assert_eq!(host.wb.sheet(0).merges, vec![(0, 0, 0, 1)]);
        assert!(host.wb.sheet(0).value(0, 1).is_empty());

        // 拆分并填充：恢复 A1 值到 B1
        unmerge_and_fill(&mut host);
        assert!(host.wb.sheet(0).merges.is_empty());
        assert_eq!(host.wb.sheet(0).value(0, 1), Value::Text("A".into()));
        assert!(matches!(
            host.repeat_actions.last(),
            Some(RepeatAction::UnmergeFill)
        ));

        // 合并内容：把 A1("A") 和 B1("A") 拼成 "A A"
        merge_contents(&mut host);
        assert_eq!(host.wb.sheet(0).merges, vec![(0, 0, 0, 1)]);
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Text("A A".into()));

        // 跨越合并（空第 2 行，2 行 x 2 列）
        toggle_merge(&mut host, false);
        assert!(host.wb.sheet(0).merges.is_empty());
        host.sel = (1, 0);
        host.sel_end = (2, 1);
        merge_across(&mut host);
        assert_eq!(host.wb.sheet(0).merges, vec![(1, 0, 1, 1), (2, 0, 2, 1)]);
    }

    #[test]
    fn format_painter_matching_inherited_border_preserves_inheritance_and_clean_history() {
        let mut host = MockCellStyleHost::new();
        let mut style = host.wb.styles.get(0).clone();
        style.border[3].style = 2;
        let sid = host.wb.styles.intern(style);
        host.wb.sheet_mut(0).set_row_style_range(1, 1, sid);
        host.sel = (1, 1);
        host.sel_end = (1, 3);
        host.wb.dirty = false;
        host.format_painter = Some(FormatPainter {
            rect: (0, 0, 0, 0),
            styles: vec![vec![sid]],
            merges: Vec::new(),
            cf_blocks: Vec::new(),
            cf_dxfs: Vec::new(),
            continuous: false,
            wb_epoch: host.wb_epoch,
            sheet: 0,
        });

        apply_format_painter(&mut host);
        assert!(host.format_painter.is_none());
        assert!(host.undo.top_undo_id().is_none());
        assert!(!host.wb.dirty);
        for col in 1..=3 {
            assert_eq!(host.wb.sheet(0).style_of(1, col), sid);
            assert_eq!(host.wb.sheet(0).explicit_style_of(1, col), None);
        }
    }

    #[test]
    fn format_painter_tiles_styles_merges_and_translates_cf_rules() {
        let mut host = MockCellStyleHost::new();
        let red_id = {
            let mut st = host.wb.styles.get(0).clone();
            st.fill = Some([255, 0, 0]);
            host.wb.styles.intern(st)
        };
        let dxf = sheetcore::cf::Dxf {
            bold: true,
            ..Default::default()
        };
        host.format_painter = Some(FormatPainter {
            rect: (0, 0, 0, 1),
            styles: vec![vec![red_id, 0]],
            merges: vec![(0, 0, 0, 1)],
            cf_blocks: vec![sheetcore::cf::CfBlock {
                ranges: vec![(0, 0, 0, 1)],
                rules: vec![sheetcore::cf::CfRule {
                    priority: 1,
                    stop: false,
                    kind: sheetcore::cf::CfKind::Expr {
                        formula: "=A1>0".into(),
                        dxf: 0,
                    },
                }],
                pivot: false,
            }],
            cf_dxfs: vec![dxf],
            continuous: false,
            wb_epoch: host.wb_epoch,
            sheet: 0,
        });
        host.sel = (2, 2);
        host.sel_end = (3, 3);

        apply_format_painter(&mut host);
        assert!(host.format_painter.is_none());
        assert_eq!(host.wb.sheet(0).style_of(2, 2), red_id);
        assert_eq!(host.wb.sheet(0).style_of(3, 2), red_id);
        assert_eq!(host.wb.sheet(0).style_of(2, 3), 0);
        assert_eq!(host.wb.sheet(0).merges, vec![(2, 2, 2, 3), (3, 2, 3, 3)]);
        assert_eq!(host.wb.sheet(0).cf.blocks.len(), 1);
        match &host.wb.sheet(0).cf.blocks[0].rules[0].kind {
            sheetcore::cf::CfKind::Expr { formula, .. } => assert_eq!(formula, "=C3>0"),
            other => panic!("unexpected cf kind: {other:?}"),
        }
    }

    #[test]
    fn apply_style_outer_border_and_clear_selection_work_standalone() {
        let mut host = MockCellStyleHost::new();
        host.sel = (1, 1);
        host.sel_end = (2, 2);

        apply_style(&mut host, |st| st.italic = true);
        assert!(current_style(&host.wb, 0, (1, 1)).italic);
        assert!(current_style_ref(&host.wb, 0, (2, 2)).italic);

        outer_border(&mut host, 2, [10, 20, 30]);
        let top_left = current_style_ref(&host.wb, 0, (1, 1));
        assert_eq!(top_left.border[0].style, 2); // left
        assert_eq!(top_left.border[1].style, 0); // inside right untouched
        assert_eq!(top_left.border[2].style, 2); // top
        assert_eq!(top_left.border[3].style, 0); // inside bottom untouched
        let bot_right = current_style_ref(&host.wb, 0, (2, 2));
        assert_eq!(bot_right.border[1].style, 2); // right
        assert_eq!(bot_right.border[3].style, 2); // bottom

        clear_selection(&mut host);
        assert_eq!(host.clear_calls, 1);
    }

    fn test_app() -> Box<crate::SheetApp> {
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app
    }

    #[test]
    fn font_steps_preserve_workbook_defaults_and_mixed_selection_faces() {
        let env = crate::test_env::TestEnv::new("implicit-font-step");
        let ctx = eframe::egui::Context::default();
        for size in [12, 96, 409] {
            let path = env.root().join(format!("implicit-{size}.xlsx"));
            sheetcore::xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
            let styles = format!(r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
              <fonts count="2">
                <font><sz val="{size}"/><name val="Calibri"/></font>
                <font><sz val="18"/><name val="Arial"/><b/></font>
              </fonts>
              <cellXfs count="2">
                <xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>
                <xf numFmtId="4" fontId="1" fillId="0" borderId="0"/>
              </cellXfs></styleSheet>"#);
            let sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
              <sheetData><row r="1"><c r="A1"><v>1234</v></c>
                <c r="B1" s="1"><v>1234</v></c><c r="C1"><v>1234</v></c>
              </row></sheetData></worksheet>"#;
            sheetcore::fixups::write_parts(&path, &[
                ("xl/styles.xml".into(), styles.into_bytes()),
                ("xl/worksheets/sheet1.xml".into(), sheet.as_bytes().to_vec()),
            ]).unwrap();
            let mut app = test_app();
            app.wb = sheetcore::xlsx::load(&path).unwrap();
            let original = app.current_style();
            assert_eq!((original.font.as_str(), original.size), ("Calibri", size as f32));
            assert_eq!(app.editing_cell_style(), original);
            if size == 409 {
                app.ribbon_action("GrowFont", &ctx);
                assert_eq!(app.wb.sheet(0).explicit_style_of(0, 0), None);
                assert_eq!(app.undo.depth(), (0, 0));
                assert!(!app.wb.dirty);
                continue;
            }
            let mut expected_a = original;
            expected_a.size += 1.0;
            let mut expected_b = current_style(&app.wb, 0, (0, 1));
            expected_b.size += 1.0;
            app.sel_end = (0, 1);
            app.ribbon_action("FontGrow", &ctx);
            assert_eq!(app.current_style(), expected_a);
            assert_eq!(current_style_ref(&app.wb, 0, (0, 1)), &expected_b);
            assert_eq!(app.wb.sheet(0).explicit_style_of(0, 2), None);
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1234.0));
            assert_eq!(app.undo.depth(), (1, 0));
            assert!(app.apply_undo(false));
            assert_eq!(app.wb.sheet(0).explicit_style_of(0, 0), None);
            assert!(app.apply_undo(true));
            assert_eq!(app.current_style(), expected_a);
            app.ribbon_action("ShrinkFont", &ctx);
            assert_eq!(app.current_style().font, "Calibri");
            assert_eq!(app.current_style().size, size as f32);
        }
    }

    #[test]
    fn axis_style_undo_redo_reverts_whole_col_row_and_select_all_empty_and_populated() {
        let _env = crate::test_env::TestEnv::new("axis-style-undo-redo");
        let mut app = test_app();

        // Seed a prior unrelated value edit so we prove axis undo never pops a prior edit.
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.begin_edit(Some("123".into()));
        app.commit_edit(None);
        assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::Value::Number(123.0));
        assert_eq!(app.undo.depth(), (1, 0));

        // 1) 0 explicit styled cells: whole-col C bold -> undo -> redo
        app.sel = (0, 2);
        app.sel_end = (1_048_575, 2);
        app.apply_style(|s| s.bold = true);
        assert_eq!(app.undo.depth(), (2, 0));
        assert!(app.wb.sheet(0).col_styles.contains_key(&2));
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(500_000, 2)).bold);
        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(0).col_styles.is_empty());
        assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(500_000, 2)).bold);
        assert_eq!(
            app.wb.sheet(0).value(0, 0),
            sheetcore::Value::Number(123.0),
            "undoing whole-col style must not undo prior A1 edit"
        );
        assert!(app.apply_undo(true));
        assert!(app.wb.sheet(0).col_styles.contains_key(&2));
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(500_000, 2)).bold);

        // 2) Whole-row 5 italic -> undo -> redo
        app.sel = (5, 0);
        app.sel_end = (5, 16_383);
        app.apply_style(|s| s.italic = true);
        assert!(app.wb.sheet(0).row_styles.contains_key(&5));
        assert!(app.apply_undo(false));
        assert!(!app.wb.sheet(0).row_styles.contains_key(&5));
        assert!(app.apply_undo(true));
        assert!(app.wb.sheet(0).row_styles.contains_key(&5));

        // 3) Select-all fill -> undo -> redo (with existing col_styles, row_styles, and explicit styles)
        let red_id = app.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some([255, 0, 0]),
            ..Default::default()
        });
        app.wb.sheet_mut(0).set_style_rect(0, 0, 511, 0, red_id); // Uniform pages
        app.wb.sheet_mut(0).set_style(10, 3, red_id); // Sparse page
        let snap_before_all = app.wb.sheet(0).clone();

        app.sel = (0, 0);
        app.sel_end = (1_048_575, 16_383);
        app.apply_style(|s| s.underline = true);
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(10, 3)).underline);
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(300, 0)).underline);
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(500_000, 900)).underline);
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(5, 900)).underline);

        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).row_styles, snap_before_all.row_styles);
        assert_eq!(app.wb.sheet(0).col_styles, snap_before_all.col_styles);
        assert_eq!(app.wb.sheet(0).styles, snap_before_all.styles);
        assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(500_000, 900)).underline);

        assert!(app.apply_undo(true));
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(10, 3)).underline);
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(500_000, 900)).underline);

        // 4) Direct apply_style_xy on whole-col also undoes col_styles cleanly
        app.sel = (0, 4);
        app.sel_end = (1_048_575, 4);
        assert!(app.apply_style_xy(|s, _, _| s.strikethrough = true));
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(100, 4)).strikethrough);
        assert!(app.apply_undo(false));
        assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(100, 4)).strikethrough);
    }

    #[test]
    fn filtered_sheet_select_all_and_whole_col_do_not_explode_row_styles_or_break_insert_rows() {
        let _env = crate::test_env::TestEnv::new("filtered-select-all-no-overflow");
        let mut app = test_app();
        {
            let sh = app.wb.sheet_mut(0);
            for r in 0..=40u32 {
                sh.set(
                    r,
                    0,
                    sheetcore::Cell {
                        value: sheetcore::Value::Number(f64::from(r)),
                        formula: None,
                    },
                );
            }
            // Hide rows 1..=30 via AutoFilter (leaving header row 0 and rows 31..=40 visible).
            sh.hidden_rows.insert_range(1, 30);
        }

        // Ctrl+A bold on filtered sheet
        app.sel = (0, 0);
        app.sel_end = (1_048_575, 16_383);
        app.apply_style(|s| s.bold = true);

        {
            let sh = app.wb.sheet(0);
            assert!(
                sh.row_styles.len() <= 20,
                "filtered Ctrl+A must not materialize 1M row_styles, got {}",
                sh.row_styles.len()
            );
            assert!(
                !sh.row_styles.contains_key(&1_048_575),
                "filtered Ctrl+A must never pollute row 1_048_575"
            );
            assert!(app.wb.styles.get(sh.style_of(0, 0)).bold, "header row 0 must be bold");
            assert!(app.wb.styles.get(sh.style_of(35, 0)).bold, "visible row 35 must be bold");
            assert!(
                !app.wb.styles.get(sh.style_of(10, 0)).bold,
                "filter-hidden row 10 must remain untouched"
            );
            assert!(
                !app.wb.styles.get(sh.style_of(30, 0)).bold,
                "filter-hidden row 30 must remain untouched"
            );
        }

        // Subsequent InsertRows must succeed without CellShiftConflict::Overflow!
        app.status.clear();
        app.structural(sheetcore::structural::Structural::InsertRows { at: 1, n: 1 });
        assert!(
            !app.status.contains("溢出") && !app.status.contains("越界") && !app.status.contains("最后一行"),
            "InsertRows after filtered Ctrl+A must not overflow, status={}",
            app.status
        );
        assert_eq!(app.wb.sheet(0).value(2, 0), sheetcore::Value::Number(1.0));

        // Undo InsertRows, then undo filtered Ctrl+A bold -> row_styles reverts cleanly.
        assert!(app.apply_undo(false));
        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(0).row_styles.is_empty());
        assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);

        // Also test whole-column C on filtered sheet -> must not pollute row 1_048_575 in `styles`.
        app.sel = (0, 2);
        app.sel_end = (1_048_575, 2);
        app.apply_style(|s| s.italic = true);
        {
            let sh = app.wb.sheet(0);
            assert!(app.wb.styles.get(sh.style_of(0, 2)).italic);
            assert!(app.wb.styles.get(sh.style_of(35, 2)).italic);
            assert!(!app.wb.styles.get(sh.style_of(10, 2)).italic);
            assert!(sh.explicit_style_of(1_048_575, 2).is_none());
        }
        app.status.clear();
        app.structural(sheetcore::structural::Structural::InsertRows { at: 1, n: 1 });
        assert_eq!(app.wb.sheet(0).value(2, 0), sheetcore::Value::Number(1.0));
    }

    #[test]
    fn pure_style_undo_skips_recalc_and_preserves_deps_unless_precision_as_displayed() {
        let _env = crate::test_env::TestEnv::new("pure-style-undo-no-recalc");
        let mut app = test_app();
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(
                0,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Empty,
                    formula: Some("=1+0.234".into()),
                },
            );
            sh.set(
                0,
                1,
                sheetcore::Cell {
                    value: sheetcore::Value::Empty,
                    formula: Some("=A1*2".into()),
                },
            );
        }
        app.recalc_all_and_deps_adaptive();
        assert!(app.doc.calc.deps_built);
        match app.wb.sheet(0).value(0, 1) {
            sheetcore::Value::Number(n) => assert!((n - 2.468).abs() < 1e-9, "got {n}"),
            other => panic!("expected Number(2.468), got {other:?}"),
        }

        // Plant a sentinel cache on B1; any recalc of A1/B1 would overwrite 999.0 back to 2.468.
        app.wb.sheet_mut(0).set(
            0,
            1,
            sheetcore::Cell {
                value: sheetcore::Value::Number(999.0),
                formula: Some("=A1*2".into()),
            },
        );
        assert!(!app.wb.precision_as_displayed);

        // 1) Small single-cell Action style edit -> undo & redo must NOT recalc or wipe deps.
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.apply_style(|s| s.bold = true);
        assert!(app.apply_undo(false));
        assert!(app.doc.calc.deps_built);
        assert!(app.doc.calc.bg_recalc_rx.is_none());
        assert!(!app.tasks.recalc_pending());
        assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::Value::Number(999.0));
        assert!(app.apply_undo(true));
        assert!(app.doc.calc.deps_built);
        assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::Value::Number(999.0));

        // 2) Large rect CoW style edit (>1024 cells covering A1:B600) -> undo & redo skip recalc.
        app.sel = (0, 0);
        app.sel_end = (599, 1);
        app.apply_style(|s| s.italic = true);
        assert!(app.apply_undo(false));
        assert!(app.doc.calc.deps_built);
        assert!(app.doc.calc.bg_recalc_rx.is_none());
        assert!(!app.tasks.recalc_pending());
        assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::Value::Number(999.0));
        assert!(app.apply_undo(true));
        assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::Value::Number(999.0));

        // 3) Select-all axis CoW style edit -> undo & redo skip recalc.
        app.sel = (0, 0);
        app.sel_end = (1_048_575, 16_383);
        app.apply_style(|s| s.underline = true);
        assert!(app.apply_undo(false));
        assert!(app.doc.calc.deps_built);
        assert!(app.doc.calc.bg_recalc_rx.is_none());
        assert!(!app.tasks.recalc_pending());
        assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::Value::Number(999.0));

        // 4) With `precision_as_displayed = true`, undoing number-format edit MUST recalculate
        //    across both Action and CowBatchAction (large rect + select-all axis)!
        app.wb.precision_as_displayed = true;

        // 4a) Single-cell Action
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.apply_style(|s| s.format = "0".into());
        assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::Value::Number(2.0));
        assert!(app.apply_undo(false), "Action undo failed: {}", app.status);
        match app.wb.sheet(0).value(0, 1) {
            sheetcore::Value::Number(n) => assert!(
                (n - 2.468).abs() < 1e-9,
                "precision_as_displayed Action style undo must recalculate, got {n}"
            ),
            other => panic!("expected Number(2.468), got {other:?}"),
        }

        // 4b) Large rect CowBatchAction
        app.sel = (0, 0);
        app.sel_end = (599, 1);
        app.apply_style(|s| s.format = "0".into());
        assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::Value::Number(2.0));
        assert!(app.apply_undo(false), "CowBatch rect undo failed: {}", app.status);
        match app.wb.sheet(0).value(0, 1) {
            sheetcore::Value::Number(n) => assert!(
                (n - 2.468).abs() < 1e-9,
                "precision_as_displayed CowBatch rect style undo must recalculate, got {n}"
            ),
            other => panic!("expected Number(2.468), got {other:?}"),
        }

        // 4c) Select-all axis CowBatchAction
        app.sel = (0, 0);
        app.sel_end = (1_048_575, 16_383);
        app.apply_style(|s| s.format = "0".into());
        assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::Value::Number(2.0));
        assert!(app.apply_undo(false), "CowBatch axis undo failed: {}", app.status);
        match app.wb.sheet(0).value(0, 1) {
            sheetcore::Value::Number(n) => assert!(
                (n - 2.468).abs() < 1e-9,
                "precision_as_displayed CowBatch axis style undo must recalculate, got {n}"
            ),
            other => panic!("expected Number(2.468), got {other:?}"),
        }
    }

    #[test]
    fn fast_axis_apply_style_preserves_protected_axis_intersections_and_undo() {
        let _env = crate::test_env::TestEnv::new("fast-axis-protected-intersections");
        let mut app = test_app();
        let unlocked = app.wb.styles.intern(sheetcore::style::CellStyle {
            locked: false,
            hidden: true,
            ..Default::default()
        });
        app.wb.sheet_mut(0).set_col_style(1, unlocked);
        let mut prot = sheetcore::protection::SheetProtection::new_with_password("pw");
        prot.perms.format_cells = true;
        prot.perms.format_rows = true;
        app.wb.sheet_mut(0).protection = Some(prot);

        app.sel = (12, 0);
        app.sel_end = (12, sheetcore::sync::MAX_COLS - 1);
        app.apply_style(|s| s.bold = true);

        assert_eq!(app.undo.undo_label(), Some(protected_axis::UNDO_LABEL));
        let st_12_1 = app.wb.styles.get(app.wb.sheet(0).style_of(12, 1));
        assert!(st_12_1.bold && !st_12_1.locked && st_12_1.hidden);
        let st_12_0 = app.wb.styles.get(app.wb.sheet(0).style_of(12, 0));
        assert!(st_12_0.bold && st_12_0.locked && !st_12_0.hidden);

        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(0).row_styles.get(&12).is_none());
        assert!(app.wb.sheet(0).explicit_style_of(12, 1).is_none());
        let st_12_1_after = app.wb.styles.get(app.wb.sheet(0).style_of(12, 1));
        assert!(!st_12_1_after.bold && !st_12_1_after.locked && st_12_1_after.hidden);
    }

    #[test]
    fn merge_confirm_dialog_actions_join_text_cancel_and_across() {
        use crate::small_dialogs::workspace_info::MergeConfirmChoice;

        let mut host = MockCellStyleHost::new();
        host.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("收入".into()), formula: None });
        host.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Text("成本".into()), formula: None });
        host.sel = (0, 0);
        host.sel_end = (0, 1);

        // 1. Trigger confirmation dialog and cancel -> data intact, MergePending cleared
        toggle_merge(&mut host, true);
        assert!(host.merge_pending.is_some());
        assert!(!host.status.contains("再点一次"));
        assert!(!resolve_merge_pending(&mut host, MergeConfirmChoice::Cancel));
        assert!(host.merge_pending.is_none());
        assert!(host.wb.sheet(0).merges.is_empty());
        assert_eq!(host.wb.sheet(0).value(0, 1), Value::Text("成本".into()));

        // 2. Trigger confirmation dialog and pick "拼接显示文本并合并" -> calls merge_contents
        toggle_merge(&mut host, true);
        assert!(host.merge_pending.is_some());
        assert!(resolve_merge_pending(&mut host, MergeConfirmChoice::JoinText));
        assert!(host.merge_pending.is_none());
        assert_eq!(host.wb.sheet(0).merges, vec![(0, 0, 0, 1)]);
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Text("收入 成本".into()));
        assert!(host.wb.sheet(0).value(0, 1).is_empty());

        // 3. Merge across with loss > 0 opens dialog, rejects JoinText, executes on ConfirmDiscard
        host.wb.sheet_mut(0).set(2, 0, Cell { value: Value::Text("行1左".into()), formula: None });
        host.wb.sheet_mut(0).set(2, 1, Cell { value: Value::Text("行1右".into()), formula: None });
        host.sel = (2, 0);
        host.sel_end = (2, 1);
        merge_across(&mut host);
        assert!(host.merge_pending.as_ref().is_some_and(|p| p.kind == MergeKind::Across));
        assert!(resolve_merge_pending(&mut host, MergeConfirmChoice::ConfirmDiscard));
        assert!(host.merge_pending.is_none());
        assert!(host.wb.sheet(0).merges.contains(&(2, 0, 2, 1)));
        assert_eq!(host.wb.sheet(0).value(2, 0), Value::Text("行1左".into()));
        assert!(host.wb.sheet(0).value(2, 1).is_empty());
    }

    #[test]
    fn format_dialog_mixed_styles_cover_fragmented_and_whole_axis_selections() {
        use sheetcore::sync::{MAX_COLS, MAX_ROWS};
        let _env = crate::test_env::TestEnv::new("format-mixed-axis-fragments");
        let mut host = MockCellStyleHost::new();
        let mut style = host.wb.styles.get(0).clone();
        style.wrap = true;
        let wrap = host.wb.styles.intern(style.clone());
        style.bold = true;
        let bold = host.wb.styles.intern(style);
        host.sel = (1, 0);
        host.sel_end = host.sel;
        host.extra_sel = (3..11_738).step_by(2).map(|r| (r, 0, r, 0)).collect();
        host.wb.sheet_mut(0).set_style(11_737, 0, wrap);
        host.wb.sheet_mut(0).set_style(10_000, 0, bold);
        open_format_dialog(&mut host);
        assert!(host.format_dlg.fmt_mixed.wrap);
        assert!(!host.format_dlg.fmt_mixed.bold, "选区间隙的格式不参与比较");

        // 末行的行样式在 C 列被显式样式完全遮住，在 E 列仍然生效。
        let last = MAX_ROWS - 1;
        let sh = host.wb.sheet_mut(0);
        sh.set_col_style(2, wrap);
        sh.set_col_style(4, wrap);
        sh.set_row_style(last, bold);
        sh.set_style(last, 2, wrap);
        sh.set_style(0, 4, wrap);
        host.sel = (0, 2);
        host.sel_end = (last, 2);
        host.extra_sel = vec![(last, 2, last, 2)];
        open_format_dialog(&mut host);
        assert!(!host.format_dlg.fmt_mixed.wrap && !host.format_dlg.fmt_mixed.bold);
        host.extra_sel.push((0, 4, last, 4));
        open_format_dialog(&mut host);
        assert!(host.format_dlg.fmt_mixed.bold, "必须覆盖整列最后一行");
        assert!(!host.format_dlg.fmt_mixed.wrap, "不得把被轴样式覆盖的空格当成默认样式");

        // 整行样式优先于列样式，且显式默认样式仍能覆盖行样式。
        host.sel = (last, 0);
        host.sel_end = (last, MAX_COLS - 1);
        host.extra_sel.clear();
        host.wb.sheet_mut(0).set_style(last, 2, bold);
        open_format_dialog(&mut host);
        assert!(!host.format_dlg.fmt_mixed.wrap && !host.format_dlg.fmt_mixed.bold);
        host.wb.sheet_mut(0).set_style(last, MAX_COLS - 1, 0);
        open_format_dialog(&mut host);
        assert!(host.format_dlg.fmt_mixed.wrap && host.format_dlg.fmt_mixed.bold);
    }

    #[test]
    fn sel_rect_lookup_and_fmt_mixed_handle_inverted_and_mixed_tall_short_rects() {
        // Inverted input rects + whole-column tall rect combined with short rects
        let mut rects = vec![(10_000, 3, 0, 3), (12, 0, 10, 0), (22, 0, 20, 0)];
        for r in (100..500).step_by(2) {
            rects.push((r, 1, r, 1));
        }
        let idx = SelRectLookup::new(&rects).expect("non-empty lookup");
        // Inverted query strictly inside gap (would panic if start > end wasn't guarded/normalized)
        assert!(!idx.overlaps(18, 0, 14, 0));
        // Inverted query overlapping short rect (10..=12, col 0)
        assert!(idx.overlaps(15, 0, 11, 0));
        // Query hitting whole-column tall rect (col 3)
        assert!(idx.overlaps(5_000, 3, 5_002, 3));
        assert!(!idx.overlaps(5_000, 2, 5_002, 2));
        // Short tier unaffected by tall rect saturation
        assert!(idx.overlaps(200, 1, 200, 1));
        assert!(!idx.overlaps(201, 1, 201, 1));

        // fmt_mixed_for_rect with inverted coordinates over large sparse rect (>256 cells)
        let mut wb = sheetcore::Workbook::new_blank();
        let mut bold = sheetcore::style::CellStyle::default();
        bold.bold = true;
        let bold_id = wb.styles.intern(bold);
        wb.sheets[0].row_styles.insert(5, bold_id);
        let mixed = fmt_mixed_for_rect(&wb, 0, 500, 2, 0, 0);
        assert!(mixed.bold, "inverted large rect should detect mixed row_styles");
        assert!(!mixed.italic);
    }

    #[test]
    fn sparse_5869_open_format_dialog_unstyled_uniform_and_mixed_parity() {
        let mut host = MockCellStyleHost::new();
        // Build 5,869 sparse 1x1 rects (matching Chain C sparse selection scale)
        host.sel = (2, 1);
        host.sel_end = (2, 1);
        host.extra_sel = (1..5_869u32).map(|i| (2 + i * 2, 1, 2 + i * 2, 1)).collect();

        // 1) Completely unstyled sheet -> zero mixed flags via O(1) fast path
        open_format_dialog(&mut host);
        assert!(host.format_dlg.fmt_dlg);
        let m = &host.format_dlg.fmt_mixed;
        assert!(!m.bold && !m.italic && !m.size && !m.wrap && !m.format);

        // 2) Uniformly styled sparse rects across >256 interned styles (exercises overflow bitset)
        for idx in 0..270u16 {
            let mut st = sheetcore::style::CellStyle::default();
            st.indent = (idx % 16) as u8;
            st.size = 10.0 + f32::from(idx) * 0.01;
            let _ = host.wb.styles.intern(st);
        }
        let mut high_style = sheetcore::style::CellStyle::default();
        high_style.bold = true;
        high_style.size = 15.0;
        let high_id = host.wb.styles.intern(high_style.clone());
        assert!(high_id >= 256, "must exercise SeenStyleIds overflow bitset");

        {
            let sh = host.wb.sheet_mut(0);
            sh.set_style(2, 1, high_id);
            for &(r, c, _, _) in &host.extra_sel {
                sh.set_style(r, c, high_id);
            }
        }
        open_format_dialog(&mut host);
        assert!(host.format_dlg.fmt_state.bold);
        let m = &host.format_dlg.fmt_mixed;
        assert!(!m.bold && !m.italic && !m.size && !m.wrap && !m.format);

        // 3) Single outlier on the last sparse rect (index 5,868) must be detected accurately
        let mut italic_style = high_style.clone();
        italic_style.italic = true;
        let italic_id = host.wb.styles.intern(italic_style);
        let &(last_r, last_c, _, _) = host.extra_sel.last().unwrap();
        host.wb.sheet_mut(0).set_style(last_r, last_c, italic_id);

        open_format_dialog(&mut host);
        assert!(host.format_dlg.fmt_mixed.italic, "must detect single outlier at 5869th rect");
        assert!(!host.format_dlg.fmt_mixed.bold, "uniform bold across all 5869 rects must remain unmixed");

        // 4) With filtered hidden row hiding the sole outlier, visible mixed check must ignore it
        host.wb.sheet_mut(0).hidden_rows.insert(last_r);
        open_format_dialog(&mut host);
        assert!(!host.format_dlg.fmt_mixed.italic, "hidden outlier row must be excluded from fmt_mixed");

        // 5) Explicit style-0 pin on a cell or row must override inherited col_styles (M6 style_of invariant)
        let mut col_host = MockCellStyleHost::new();
        let mut col_bold = sheetcore::style::CellStyle::default();
        col_bold.bold = true;
        let col_bold_id = col_host.wb.styles.intern(col_bold);
        col_host.wb.sheet_mut(0).set_col_style(1, col_bold_id);
        col_host.sel = (0, 1);
        col_host.sel_end = (0, 1);
        col_host.extra_sel = vec![(2, 1, 2, 1), (4, 1, 4, 1)];
        // Explicit cell style-0 pin overrides col_styles -> mixed bold
        col_host.wb.sheet_mut(0).set_style(2, 1, 0);
        open_format_dialog(&mut col_host);
        assert!(
            col_host.format_dlg.fmt_mixed.bold,
            "explicit cell style-0 pin over styled column must report mixed bold"
        );
        // Remove cell pin, add explicit row style-0 pin over styled column -> still mixed bold
        col_host.wb.sheet_mut(0).styles.remove(&sheetcore::model::CellRef::new(2, 1));
        col_host.wb.sheet_mut(0).row_styles.insert(4, 0);
        open_format_dialog(&mut col_host);
        assert!(
            col_host.format_dlg.fmt_mixed.bold,
            "explicit row style-0 pin over styled column must report mixed bold"
        );
    }

    /// 大选区刷格式的耗时。用 release 配置运行，改动样式入口时前后各跑几次对比：
    /// `cargo test --release -p app ... -- --ignored --nocapture perf_style_large_selection`
    #[test]
    #[ignore = "performance measurement"]
    fn perf_style_large_selection() {
        type Rect = (u32, u32, u32, u32);
        fn measure(name: &str, rect: Rect, run: impl Fn(&mut MockCellStyleHost, bool) -> bool) {
            let mut host = MockCellStyleHost::new();
            // 混入多种既有样式，避免只测到整页统一的最快路径。
            let ids: Vec<u16> = (0..16u8)
                .map(|i| {
                    let mut st = host.wb.styles.get(0).clone();
                    st.color = [i, 1, 2];
                    host.wb.styles.intern(st)
                })
                .collect();
            for r in 0..20_000 {
                for c in 0..4 {
                    host.wb.sheet_mut(0).set_style(r, c, ids[((r * 7 + c) % 16) as usize]);
                }
            }
            (host.sel, host.sel_end) = ((rect.0, rect.1), (rect.2, rect.3));
            let mut ms: Vec<f64> = (0..9)
                .map(|i| {
                    let started = std::time::Instant::now();
                    assert!(run(&mut host, i % 2 == 0));
                    started.elapsed().as_secs_f64() * 1e3
                })
                .collect();
            ms.sort_by(f64::total_cmp);
            println!("STYLE_PERF {name} median_ms={:.3} min_ms={:.3}", ms[4], ms[0]);
        }
        let last_row = sheetcore::sync::MAX_ROWS - 1;
        let uniform = |h: &mut MockCellStyleHost, on| apply_style_uniform(h, move |st| st.bold = on);
        let xy = |h: &mut MockCellStyleHost, on| {
            apply_style_xy(h, move |st, r, _| st.italic = on == (r % 2 == 0))
        };
        measure("uniform_1m_cells", (0, 0, 99_999, 9), uniform);
        measure("uniform_1k_cells", (0, 0, 249, 3), uniform);
        measure("uniform_full_cols", (0, 0, last_row, 3), uniform);
        measure("xy_400k_cells", (0, 0, 99_999, 3), xy);
        measure("xy_1k_cells", (0, 0, 249, 3), xy);
        measure("xy_full_cols", (0, 0, last_row, 3), xy);
        measure("edges_1m_cells", (0, 0, 99_999, 9), |h, on| {
            apply_style_rect_edges(h, move |st, edges| {
                if edges[2] {
                    st.bold = on;
                }
                st.italic = on;
            })
        });
    }

    #[test]
    fn rect_edge_history_below_at_and_above_cow_threshold() {
        let _env = crate::test_env::TestEnv::new("edge-cow-threshold");
        let pen = sheetcore::style::Border { style: 2, color: [10, 20, 30] };
        let no = sheetcore::style::Border::default();
        let threshold = sheetcore::undo::COW_BATCH_THRESHOLD;
        for (width, size) in [(3u32, threshold - 1), (128, threshold), (5, threshold + 1)] {
            let height = size as u32 / width;
            assert_eq!((height * width) as usize, size);
            let mut host = MockCellStyleHost::new();
            let (top, left) = (2, 1);
            let (bottom, right) = (top + height - 1, left + width - 1);
            host.sel = (top, left);
            host.sel_end = (bottom, right);
            assert!(apply_style_rect_edges(&mut host, move |st, edges| {
                for (idx, edge) in edges.into_iter().enumerate() {
                    if edge { st.border[idx] = pen; }
                }
            }));
            assert_eq!(host.undo.depth(), (1, 0));
            assert_eq!(host.undo.top_cow_batch_recalc_keys(usize::MAX).is_some(),
                       size > threshold, "area={size}");
            let check = |h: &MockCellStyleHost, active: bool| {
                for r in [top, top + height / 2, bottom] {
                    for c in [left, left + 1, right] {
                        let expected = [c == left, c == right, r == top, r == bottom]
                            .map(|edge| if active && edge { pen } else { no });
                        let sid = h.wb.sheet(0).style_of(r, c);
                        assert_eq!(h.wb.styles.get(sid).border, expected, "area={size} ({r},{c})");
                    }
                }
            };
            check(&host, true);
            assert!(host.undo.undo(&mut host.wb.sheets, |_, _, _, _| true).is_some());
            assert_eq!(host.undo.depth(), (0, 1));
            check(&host, false);
            assert!(host.undo.redo(&mut host.wb.sheets, |_, _, _, _| true).is_some());
            assert_eq!(host.undo.depth(), (1, 0));
            check(&host, true);
        }
    }

    #[test]
    fn apply_style_rect_edges_large_selection_matches_per_cell_borders_and_undo() {
        let mut host = MockCellStyleHost::new();
        // 3,000 x 3 = 9,000 cells, below the current COW limit.
        host.sel = (2, 1);
        host.sel_end = (3001, 3);
        let pen = sheetcore::style::Border { style: 2, color: [10, 20, 30] };
        let ok = apply_style_rect_edges(&mut host, move |st, edges| {
            for (i, at_edge) in edges.into_iter().enumerate() {
                if at_edge {
                    st.border[i] = pen;
                }
            }
        });
        assert!(ok);
        let sh = host.wb.sheet(0);
        let b_of = |r, c| host.wb.styles.get(sh.style_of(r, c)).border;
        // 4 corners: [left, right, top, bottom]
        assert_eq!(b_of(2, 1), [pen, Default::default(), pen, Default::default()]);
        assert_eq!(b_of(2, 3), [Default::default(), pen, pen, Default::default()]);
        assert_eq!(b_of(3001, 1), [pen, Default::default(), Default::default(), pen]);
        assert_eq!(b_of(3001, 3), [Default::default(), pen, Default::default(), pen]);
        // 4 edges (non-corner)
        assert_eq!(b_of(2, 2), [Default::default(), Default::default(), pen, Default::default()]);
        assert_eq!(b_of(3001, 2), [Default::default(), Default::default(), Default::default(), pen]);
        assert_eq!(b_of(1500, 1), [pen, Default::default(), Default::default(), Default::default()]);
        assert_eq!(b_of(1500, 3), [Default::default(), pen, Default::default(), Default::default()]);
        // Interior untouched (style 0!)
        assert_eq!(sh.style_of(1500, 2), 0);
        assert_eq!(b_of(1500, 2), [Default::default(); 4]);
        assert_eq!(host.undo.depth(), (1, 0));
        assert!(host.undo.undo(&mut host.wb.sheets, |_, _, _, _| true).is_some());
        for (r, c) in [(2, 1), (2, 2), (1500, 3), (3001, 3), (1500, 2)] {
            assert_eq!(host.wb.sheet(0).style_of(r, c), 0);
        }
        assert!(host.undo.redo(&mut host.wb.sheets, |_, _, _, _| true).is_some());
        assert_eq!(host.wb.styles.get(host.wb.sheet(0).style_of(2, 1)).border[0], pen);
    }

    #[test]
    fn format_painter_whole_sheet_and_overlapping_multirect_borders_stay_compact() {
        let mut host = MockCellStyleHost::new();
        let red_id = {
            let mut st = host.wb.styles.get(0).clone();
            st.fill = Some([255, 0, 0]);
            host.wb.styles.intern(st)
        };
        let blue_id = {
            let mut st = host.wb.styles.get(0).clone();
            st.fill = Some([0, 0, 255]);
            host.wb.styles.intern(st)
        };
        host.format_painter = Some(FormatPainter {
            rect: (0, 0, 0, 0),
            styles: vec![vec![red_id]],
            merges: Vec::new(),
            cf_blocks: Vec::new(),
            cf_dxfs: Vec::new(),
            continuous: false,
            wb_epoch: host.wb_epoch,
            sheet: 0,
        });
        host.sel = (0, 0);
        host.sel_end = (1_048_575, 16_383);

        // Apply 1x1 painter onto whole-sheet Ctrl+A: must route via col_styles (0 explicit cells).
        let t0 = std::time::Instant::now();
        apply_format_painter(&mut host);
        assert!(t0.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(host.wb.sheet(0).styles.len(), 0);
        assert_eq!(host.wb.sheet(0).style_of(500_000, 8_000), red_id);

        // Apply 1x1 painter onto whole-sheet Ctrl+A with filter-hidden rows and uniform col_styles:
        // visible rows (including unbounded tail) route via col_styles while filter-hidden rows
        // retain their exact pre-edit col_styles & explicit styles.
        host.wb.sheet_mut(0).hidden_rows.insert(1);
        host.wb.sheet_mut(0).hidden_rows.insert(5);
        host.wb.sheet_mut(0).set_style(1, 2, blue_id);
        let green_id = {
            let mut st = host.wb.styles.get(0).clone();
            st.fill = Some([0, 255, 0]);
            host.wb.styles.intern(st)
        };
        host.format_painter = Some(FormatPainter {
            rect: (0, 0, 0, 0),
            styles: vec![vec![green_id]],
            merges: Vec::new(),
            cf_blocks: Vec::new(),
            cf_dxfs: Vec::new(),
            continuous: false,
            wb_epoch: host.wb_epoch,
            sheet: 0,
        });
        host.sel = (0, 0);
        host.sel_end = (1_048_575, 16_383);
        apply_format_painter(&mut host);
        assert_eq!(host.wb.sheet(0).col_styles.get(&16_383), Some(&green_id));
        assert_eq!(host.wb.sheet(0).style_of(0, 0), green_id);
        assert_eq!(host.wb.sheet(0).style_of(500_000, 8_000), green_id);
        assert_eq!(host.wb.sheet(0).style_of(1, 0), red_id, "hidden row inherits prior col_style");
        assert_eq!(host.wb.sheet(0).style_of(1, 2), blue_id, "hidden row explicit style preserved");
        assert_eq!(host.wb.sheet(0).style_of(5, 16_383), red_id, "hidden row tail preserved");
        assert_eq!(host.wb.sheet(0).styles.len(), 1, "only preserved hidden-row explicit style remains");
        host.wb.sheet_mut(0).hidden_rows.clear();
        host.wb.sheet_mut(0).row_styles.clear();
        host.wb.sheet_mut(0).clear_explicit_styles_in_rect(0, 0, 10, 10);
        host.wb.sheet_mut(0).set_col_style_range(0, 16_383, red_id);

        // Apply 2x1 vertical pattern onto whole column B:B: bounded and fast.
        host.format_painter = Some(FormatPainter {
            rect: (0, 0, 1, 0),
            styles: vec![vec![red_id], vec![blue_id]],
            merges: Vec::new(),
            cf_blocks: Vec::new(),
            cf_dxfs: Vec::new(),
            continuous: false,
            wb_epoch: host.wb_epoch,
            sheet: 0,
        });
        host.sel = (0, 1);
        host.sel_end = (1_048_575, 1);
        let t1 = std::time::Instant::now();
        apply_format_painter(&mut host);
        assert!(t1.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(host.wb.sheet(0).style_of(0, 1), red_id);
        assert_eq!(host.wb.sheet(0).style_of(1, 1), blue_id);

        // Overlapping multi-rect apply_style_cached must NOT toggle bold twice on intersection (1,1).
        let mut host2 = MockCellStyleHost::new();
        host2.sel = (0, 0);
        host2.sel_end = (2, 2);
        host2.extra_sel = vec![(1, 1, 3, 3)];
        assert!(apply_style_cached(&mut host2, |st| st.bold = !st.bold));
        assert!(host2.wb.styles.get(host2.wb.sheet(0).style_of(0, 0)).bold);
        assert!(host2.wb.styles.get(host2.wb.sheet(0).style_of(1, 1)).bold);
        assert!(host2.wb.styles.get(host2.wb.sheet(0).style_of(3, 3)).bold);

        // Multi-rect borders preserve first-rect priority and stay interior-clean.
        let mut host3 = MockCellStyleHost::new();
        host3.sel = (0, 0);
        host3.sel_end = (50, 3);
        host3.extra_sel = vec![(100, 0, 150, 3)];
        let pen = sheetcore::style::Border { style: 1, color: [1, 2, 3] };
        assert!(apply_style_rect_edges(&mut host3, move |st, edges| {
            for (i, at) in edges.into_iter().enumerate() {
                if at {
                    st.border[i] = pen;
                }
            }
        }));
        assert_eq!(host3.wb.styles.get(host3.wb.sheet(0).style_of(0, 0)).border[0], pen);
        assert_eq!(host3.wb.styles.get(host3.wb.sheet(0).style_of(100, 0)).border[2], pen);
        assert_eq!(host3.wb.sheet(0).style_of(25, 1), 0);
        assert_eq!(host3.wb.sheet(0).style_of(125, 1), 0);
    }

    #[test]
    fn h19_h20_merge_commands_guard_overlapping_merges_protection_cse_large_unmerge_and_rich_undo() {
        use sheetcore::model::{Cell, CellRef, Value};
        use sheetcore::pivot_parse::external::ExternalPivot;
        use sheetcore::protection::SheetProtection;
        use sheetcore::richtext::RichRun;
        use sheetcore::style::CellStyle;

        let _env = crate::test_env::TestEnv::new("h19-h20-merge-guards-and-rich-undo");
        let mut app = test_app();

        // 1) Overlapping merge spanning hidden_rows must block toggle_merge(true), merge_contents, merge_across.
        {
            let sh = app.wb.sheet_mut(0);
            sh.merges.push((1, 0, 3, 0)); // A2:A4
            sh.hidden_rows.insert(3); // row 3 hidden inside A2:A4
        }
        app.sel = (1, 0);
        app.sel_end = (2, 1); // overlaps A2:A4 on visible rows 1..=2
        toggle_merge(&mut *app, true);
        assert!(app.status.contains("隐藏行"), "toggle_merge hidden overlap: {}", app.status);
        assert_eq!(app.wb.sheet(0).merges.to_vec(), vec![(1, 0, 3, 0)]);

        merge_contents(&mut *app);
        assert!(app.status.contains("隐藏行"), "merge_contents hidden overlap: {}", app.status);
        assert_eq!(app.wb.sheet(0).merges.to_vec(), vec![(1, 0, 3, 0)]);

        merge_across(&mut *app);
        assert!(app.status.contains("隐藏行"), "merge_across hidden overlap: {}", app.status);
        assert_eq!(app.wb.sheet(0).merges.to_vec(), vec![(1, 0, 3, 0)]);

        // 2) Overlapping merge reaching into a PivotTable must block merge creation.
        {
            let sh = app.wb.sheet_mut(0);
            sh.hidden_rows.clear();
            sh.merges.clear();
            sh.merges.push((0, 0, 0, 3)); // A1:D1
        }
        let sid = app.wb.sheet(0).identity;
        app.wb.external_pivots.push(ExternalPivot::stub_for_test(
            sid,
            "P1".into(),
            "xl/pivotTables/pt1.xml".into(),
            (0, 3, 4, 5), // touches D1 of A1:D1
        ));
        app.sel = (0, 0);
        app.sel_end = (0, 1); // A1:B1 does not directly hit pivot, but overlaps A1:D1 which hits pivot!
        toggle_merge(&mut *app, true);
        assert!(app.status.contains("透视表"), "toggle_merge pivot via overlap: {}", app.status);
        assert_eq!(app.wb.sheet(0).merges.to_vec(), vec![(0, 0, 0, 3)]);
        merge_contents(&mut *app);
        assert!(app.status.contains("透视表"), "merge_contents pivot via overlap: {}", app.status);
        merge_across(&mut *app);
        assert!(app.status.contains("透视表"), "merge_across pivot via overlap: {}", app.status);
        app.wb.external_pivots.clear();

        // 3) Protected sheet with allow_format_cells=false rejects ALL 5 merge/unmerge entry points
        //    even when cells themselves are unlocked.
        let unlocked = app.wb.styles.intern(CellStyle { locked: false, ..Default::default() });
        {
            let sh = app.wb.sheet_mut(0);
            sh.merges.clear();
            sh.set_style_rect(0, 0, 5, 5, unlocked);
            sh.merges.push((3, 0, 3, 1)); // A4:B4
            let mut prot = SheetProtection::new_with_password("pw");
            prot.perms.format_cells = false;
            sh.protection = Some(prot);
        }
        app.sel = (0, 0);
        app.sel_end = (0, 1);
        toggle_merge(&mut *app, true);
        assert!(app.wb.sheet(0).merges.len() == 1, "toggle_merge(true) must obey FormatCells");
        merge_across(&mut *app);
        assert!(app.wb.sheet(0).merges.len() == 1, "merge_across must obey FormatCells");
        merge_contents(&mut *app);
        assert!(app.wb.sheet(0).merges.len() == 1, "merge_contents must obey FormatCells");
        app.sel = (3, 0);
        app.sel_end = (3, 1);
        toggle_merge(&mut *app, false);
        assert_eq!(app.wb.sheet(0).merges.len(), 1, "toggle_merge(false) must obey FormatCells");
        unmerge_and_fill(&mut *app);
        assert_eq!(app.wb.sheet(0).merges.len(), 1, "unmerge_and_fill must obey FormatCells");

        // 4) >200,000-cell unmerge on protected sheet (allow_format_cells=true) with unlocked anchor
        //    but locked interior cell must reject in O(1) via AccessRequirements::with_content_rect.
        {
            let sh = app.wb.sheet_mut(0);
            sh.merges.clear();
            sh.merges.push((0, 0, 200_005, 0));
            sh.set_style(0, 0, unlocked);
            sh.set_style(150_000, 0, 0); // default style is locked=true
            let mut prot = SheetProtection::new_with_password("pw");
            prot.perms.format_cells = true;
            sh.protection = Some(prot);
        }
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        toggle_merge(&mut *app, false);
        assert_eq!(
            app.wb.sheet(0).merges.to_vec(),
            vec![(0, 0, 200_005, 0)],
            "large >200k unmerge must not bypass protection on interior locked cell"
        );

        // 5) CSE array overlap rejects merge creation.
        {
            let sh = app.wb.sheet_mut(0);
            sh.protection = None;
            sh.merges.clear();
            sh.arrays.push((CellRef::new(0, 0), (0, 0, 1, 1)));
        }
        app.sel = (0, 0);
        app.sel_end = (1, 1);
        toggle_merge(&mut *app, true);
        assert!(app.wb.sheet(0).merges.is_empty(), "merge over CSE array must reject");
        merge_across(&mut *app);
        assert!(app.wb.sheet(0).merges.is_empty(), "merge_across over CSE array must reject");
        merge_contents(&mut *app);
        assert!(app.wb.sheet(0).merges.is_empty(), "merge_contents over CSE array must reject");

        // 6) H-20: Rich text preserved across Do -> Undo -> Redo for toggle_merge(true), merge_across, merge_contents.
        let runs_b = vec![RichRun { bold: true, ..RichRun::plain("RichB") }];
        let runs_a = vec![RichRun { italic: true, ..RichRun::plain("RichA") }];
        {
            let sh = app.wb.sheet_mut(0);
            sh.arrays.clear();
            sh.merges.clear();
            sh.set(0, 0, Cell { value: Value::Text("RichA".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("RichB".into()), formula: None });
            sh.rich.insert((0, 0), runs_a.clone());
            sh.rich.insert((0, 1), runs_b.clone());
        }
        app.sel = (0, 0);
        app.sel_end = (0, 1);
        toggle_merge(&mut *app, true);
        assert!(app.editor.merge_pending.is_some());
        assert!(resolve_merge_pending(
            &mut *app,
            crate::small_dialogs::workspace_info::MergeConfirmChoice::ConfirmDiscard
        ));
        assert!(app.wb.sheet(0).rich.get(&(0, 1)).is_none(), "discarded cell rich cleared");
        assert!(app.apply_undo(false), "undo toggle_merge");
        assert_eq!(app.wb.sheet(0).rich.get(&(0, 1)), Some(&runs_b), "undo restores rich runs");
        assert!(app.apply_undo(true), "redo toggle_merge");
        assert!(app.wb.sheet(0).rich.get(&(0, 1)).is_none(), "redo clears rich runs again");
        assert!(app.apply_undo(false), "reset for merge_contents");

        // merge_contents clears anchor & non-anchor rich; Undo restores both!
        app.sel = (0, 0);
        app.sel_end = (0, 1);
        merge_contents(&mut *app);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("RichA RichB".into()));
        assert!(app.wb.sheet(0).rich.get(&(0, 0)).is_none());
        assert!(app.wb.sheet(0).rich.get(&(0, 1)).is_none());
        assert!(app.apply_undo(false), "undo merge_contents");
        assert_eq!(app.wb.sheet(0).rich.get(&(0, 0)), Some(&runs_a));
        assert_eq!(app.wb.sheet(0).rich.get(&(0, 1)), Some(&runs_b));
        assert!(app.apply_undo(true), "redo merge_contents");
        assert!(app.wb.sheet(0).rich.get(&(0, 0)).is_none());
        assert!(app.apply_undo(false), "reset for merge_across");

        // merge_across clears non-first-col rich; Undo restores it!
        app.sel = (0, 0);
        app.sel_end = (0, 1);
        merge_across(&mut *app);
        assert!(app.editor.merge_pending.is_some());
        assert!(resolve_merge_pending(
            &mut *app,
            crate::small_dialogs::workspace_info::MergeConfirmChoice::ConfirmDiscard
        ));
        assert!(app.wb.sheet(0).rich.get(&(0, 1)).is_none());
        assert!(app.apply_undo(false), "undo merge_across");
        assert_eq!(app.wb.sheet(0).rich.get(&(0, 1)), Some(&runs_b));

        // 7) Spill tails are NOT mistaken for user-authored cells in toggle_merge(true) / merge_contents.
        {
            let sh = app.wb.sheet_mut(0);
            sh.merges.clear();
            sh.set(5, 0, Cell { value: Value::Number(1.0), formula: Some("=SEQUENCE(2)".into()) });
            sh.set(6, 0, Cell { value: Value::Number(2.0), formula: None });
            sh.spilled.insert(CellRef::new(6, 0));
        }
        app.sel = (6, 0);
        app.sel_end = (6, 1); // spill tail A7 + blank B7
        merge_contents(&mut *app);
        assert!(
            app.wb.sheet(0).authored_input(6, 0).is_none(),
            "merge_contents must not materialize spill tail as authored text"
        );
    }
}
