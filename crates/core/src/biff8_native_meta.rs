//! Fixed-length BIFF8 metadata patchers (worksheet visibility, `WINDOW1` active-tab
//! fallback, `WINDOW2` gridlines/headings flags), `FILESHARING` (`0x005B`) policy
//! matching, and itemized human-readable save-ceiling diagnostics.

use super::*;
use crate::file_sharing::FileSharing;
use crate::model::{Sheet, SheetVisibility, Workbook};
use crate::xlinks::ExternalBook;

#[inline]
pub(super) fn visibility_to_biff8_bits(v: SheetVisibility) -> u8 {
    match v {
        SheetVisibility::Visible => 0,
        SheetVisibility::Hidden => 1,
        SheetVisibility::VeryHidden => 2,
    }
}

#[inline]
pub(super) fn has_fixed_view_visibility_changes(before: &Sheet, after: &Sheet) -> bool {
    before.visibility() != after.visibility()
        || before.show_gridlines != after.show_gridlines
        || before.show_headings != after.show_headings
        || before.outline_symbols != after.outline_symbols
}

/// Compare persistent BIFF8 external-link state (`SUPBOOK`/`XCT`/`CRN`/`EXTERNNAME`),
/// ignoring transient runtime-resolved `abs` paths while still rejecting cache/sheet
/// refreshes that BIFF8 in-place save cannot rewrite into `CRN` records.
pub(super) fn same_biff8_external_links(a: &[ExternalBook], b: &[ExternalBook]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(la, lb)| {
            la.index == lb.index
                && la.part == lb.part
                && la.target == lb.target
                && la.sheets == lb.sheets
                && la.defined_names == lb.defined_names
                && la.cache == lb.cache
                && la.refreshed == lb.refreshed
        })
}

/// Compare persistent `FILESHARING (0x005B)` write-reservation policy while ignoring
/// per-session password authorization (`FileSharing::authorize`).
pub(super) fn same_biff8_file_sharing(
    a: &Option<FileSharing>,
    b: &Option<FileSharing>,
) -> bool {
    FileSharing::same_option_policy(a, b)
}

/// Itemized workbook-level invariant check for `biff8_native` (`check_original` and
/// `stage_structural_row_ops`), attributing any failure to the exact modified feature.
pub(super) fn ensure_biff8_wb_invariants(
    wb: &Workbook,
    base: &Workbook,
    diag: &LoadDiag,
    allow_pivot_shifts: bool,
) -> Result<()> {
    ensure!(known_diagnostics(diag), "工作表数据读取不完整");
    ensure!(
        same_biff8_external_links(&wb.links, &base.links) && !wb.links_removed,
        "工作簿的外部链接或缓存已改变，旧版 .xls 原包写回不支持修改外部链接，请另存为 .xlsx"
    );
    ensure!(
        same_biff8_file_sharing(&wb.file_sharing, &base.file_sharing),
        "工作簿的保护或修改权限设置已改变，旧版 .xls 原包写回不支持更改修改权限设置，请另存为 .xlsx"
    );
    ensure!(
        wb.protection.is_none() && base.protection.is_none() && !wb.protection_dirty,
        "工作簿的保护设置已改变或处于结构保护状态，无法原包写回旧版 .xls，请另存为 .xlsx"
    );
    ensure!(
        wb.encryption.is_none() && wb.source_encryption.is_none(),
        "加密的旧版 .xls 原包写回不支持直接改写加密流（工作簿的保护、设置或对象已改变），请另存为 .xlsx"
    );
    ensure!(
        wb.sheets.len() == base.sheets.len(),
        "工作簿的工作表数量已改变，当前 .xls 原包写回不支持该目录变更，请另存为 .xlsx"
    );
    ensure!(
        same_biff8_defined_names(&wb.names, &base.names),
        "工作簿的定义名称已更改，当前 .xls 原包写回不支持直接改写定义名称，请另存为 .xlsx"
    );
    ensure!(
        wb.cell_images.is_empty(),
        "工作簿包含单元格内嵌图片，旧版 .xls 原包写回不支持保存单元格图片，请另存为 .xlsx"
    );
    ensure!(
        wb.chart_edits.is_empty(),
        "工作簿包含图表属性修改，旧版 .xls 原包写回不支持改写原包图表，请另存为 .xlsx"
    );
    ensure!(
        wb.audit.log.is_none() && !wb.audit.strip_on_save && !wb.audit.has_anomaly(),
        "工作簿启用了审计日志改动（工作簿的保护、设置或对象已改变），旧版 .xls 原包写回不支持内嵌审计流，请另存为 .xlsx"
    );
    ensure!(
        wb.date_system == base.date_system
            && wb.precision_as_displayed == base.precision_as_displayed
            && wb.calc_manual == base.calc_manual
            && wb.calc_iterate == base.calc_iterate
            && wb.calc_max_iterations == base.calc_max_iterations
            && wb.calc_max_change == base.calc_max_change,
        "工作簿的计算模式、迭代计算或日期系统设置已改变（工作簿的保护、设置或对象已改变），请另存为 .xlsx"
    );
    let pivots_ok = if allow_pivot_shifts {
        wb.pivot_shifts == base.pivot_shifts
    } else {
        wb.pivot_shifts.is_empty()
    };
    ensure!(
        wb.has_vba == base.has_vba
            && wb.sources == base.sources
            && pivots_ok
            && wb.pivot_calc_fields.is_empty()
            && wb.pivots == base.pivots
            && wb.external_pivots == base.external_pivots
            && wb.pivots_removed_parts.is_empty(),
        "工作簿的保护、设置或对象已改变"
    );
    Ok(())
}

/// Pinpoint the first unsupported worksheet metadata mutation between `before` (disk
/// BIFF8 baseline) and `after` (live sheet) so save errors explain the exact cause.
pub(super) fn describe_biff8_sheet_metadata_drift(
    before: &Sheet,
    after: &Sheet,
) -> Option<&'static str> {
    if before.name != after.name {
        return Some("工作表名称");
    }
    if !same_biff8_dv(&before.dv, &after.dv) {
        return Some("数据验证规则");
    }
    if !same_biff8_cf_sheet(&before.cf, &after.cf) {
        return Some("条件格式规则");
    }
    if !super::only_drops_rich_text(&before.rich, &after.rich) {
        return Some("单元格局部富文本格式");
    }
    if before.tab_color != after.tab_color || (after.tab_color_dirty && !before.tab_color_dirty) {
        return Some("工作表标签颜色");
    }
    if before.protection != after.protection
        || (after.protect_dirty && !before.protect_dirty)
        || before.protected_ranges != after.protected_ranges
    {
        return Some("工作表保护或允许编辑区域");
    }
    if before.tables != after.tables {
        return Some("超级表（结构化表格）");
    }
    if !crate::xls_array::same_multi_cell_arrays(before, after) {
        return Some("多单元格数组公式（CSE）");
    }
    if crate::xls_array::has_dynamic_spill(after) {
        return Some("动态数组溢出公式");
    }
    if before.sparklines != after.sparklines {
        return Some("迷你图");
    }
    if before.charts.as_slice() != after.charts.as_slice()
        || before.deleted_charts != after.deleted_charts
    {
        return Some("图表对象");
    }
    if before.pictures != after.pictures
        || before.textboxes != after.textboxes
        || before.display_shapes != after.display_shapes
        || before.foreign_anchors != after.foreign_anchors
    {
        return Some("浮动图片、文本框或形状对象");
    }
    if before.threads != after.threads {
        return Some("讨论批注");
    }
    if before.rows.default_size() != after.rows.default_size()
        || before.cols.default_size() != after.cols.default_size()
    {
        return Some("默认行高列宽");
    }
    if !crate::xls_layout::valid_outline(after) {
        return Some("超出旧版 .xls 行列范围或 7 级限制的分组大纲");
    }
    if before.scenarios != after.scenarios
        || before.scenario_settings != after.scenario_settings
        || (after.scenarios_dirty && !before.scenarios_dirty)
    {
        return Some("方案管理器数据");
    }
    if *before.ignored_errors != *after.ignored_errors {
        return Some("忽略错误标记");
    }
    if before.audit_sheet_idx != after.audit_sheet_idx {
        return Some("审计工作表索引");
    }
    None
}

/// Collect fixed-length byte patches for:
/// 1. `BOUNDSHEET (0x0085)` `grbit` low 2 bits (`Visible` / `Hidden` / `VeryHidden`),
/// 2. `WINDOW1 (0x003D)` `itabCur` / `itabFirst` fallback when hiding the active worksheet,
/// 3. Primary worksheet `WINDOW2 (0x023E)` `show_gridlines` (`0x0002`), `show_headings` (`0x0004`),
///    and active/selected (`0x0600`) flags.
///
/// Every returned patch overwrites existing fixed-size fields with identical byte length,
/// requiring zero stream relocation.
pub(super) fn collect_fixed_view_visibility_edits(
    data: &[u8],
    layout: &WorkbookLayout,
    base_wb: Option<&Workbook>,
    wb: &Workbook,
) -> Result<Vec<(Range<usize>, Vec<u8>)>> {
    ensure!(
        wb.sheets.iter().any(|s| !s.is_hidden()),
        "请至少保留一张可见工作表"
    );

    let ws_by_name: HashMap<&str, usize> = wb
        .sheets
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name.as_str(), i))
        .collect();

    let mut edits: Vec<(Range<usize>, Vec<u8>)> = Vec::new();
    let mut bof_to_ws: Vec<Option<usize>> = Vec::new();
    let mut ws_to_bof: HashMap<usize, u16> = HashMap::new();
    let mut fallback_bof_idx: Option<u16> = None;
    let mut window1_body_range: Option<Range<usize>> = None;

    let mut p = 0usize;
    while p < layout.globals_eof_pos {
        let (tag, r) = record(data, &mut p)?;
        let b = &data[r.clone()];
        match tag {
            0x0085 => {
                ensure!(b.len() >= 8, "BOUNDSHEET 记录截断");
                let bof_idx = bof_to_ws.len();
                if b[5] == 0 {
                    let chars = usize::from(b[6]);
                    let wide = (b[7] & 1) != 0;
                    let raw = b
                        .get(8..8 + chars * if wide { 2 } else { 1 })
                        .context("表名不完整")?;
                    let name = decode(raw, wide)?;
                    if let Some(&ws_idx) = ws_by_name.get(name.as_str()) {
                        let sh = &wb.sheets[ws_idx];
                        if let Ok(bof_u16) = u16::try_from(bof_idx) {
                            ws_to_bof.insert(ws_idx, bof_u16);
                            if !sh.is_hidden() && fallback_bof_idx.is_none() {
                                fallback_bof_idx = Some(bof_u16);
                            }
                        }
                        let want_vis = visibility_to_biff8_bits(sh.visibility());
                        let new_byte = (b[4] & !0x03) | want_vis;
                        if new_byte != b[4] {
                            edits.push((r.start + 4..r.start + 5, vec![new_byte]));
                        }
                        bof_to_ws.push(Some(ws_idx));
                    } else {
                        bof_to_ws.push(None);
                    }
                } else {
                    bof_to_ws.push(None);
                }
            }
            0x003D if b.len() >= 16 && window1_body_range.is_none() => {
                window1_body_range = Some(r);
            }
            _ => {}
        }
    }

    let mut activate_ws: Option<usize> = None;
    let mut deactivate_ws: Option<usize> = None;
    if let Some(w1_r) = window1_body_range
        && let Some(fb_bof) = fallback_bof_idx
    {
        let b = &data[w1_r.clone()];
        let cur_bof = usize::from(word(b, 10)?);
        let cur_ws = bof_to_ws.get(cur_bof).copied().flatten();
        let cur_hidden = cur_ws.is_some_and(|ws| wb.sheets[ws].is_hidden());
        let grouped = word(b, 14)? > 1;
        if cur_hidden {
            ensure!(
                !grouped,
                "组合选择的工作表不能安全隐藏当前活动表，请先取消工作表组合"
            );
            let target_bof = wb
                .visible_active_sheet()
                .and_then(|ws| ws_to_bof.get(&ws).copied())
                .unwrap_or(fb_bof);
            edits.push((
                w1_r.start + 10..w1_r.start + 12,
                target_bof.to_le_bytes().to_vec(),
            ));
            deactivate_ws = cur_ws;
            activate_ws = bof_to_ws.get(usize::from(target_bof)).copied().flatten();
        } else if wb.active_sheet_dirty
            && !grouped
            && let Some(target_ws) = wb.visible_active_sheet()
            && let Some(&target_bof) = ws_to_bof.get(&target_ws)
            && usize::from(target_bof) != cur_bof
        {
            edits.push((
                w1_r.start + 10..w1_r.start + 12,
                target_bof.to_le_bytes().to_vec(),
            ));
            deactivate_ws = cur_ws;
            activate_ws = Some(target_ws);
        }
        let first_bof = usize::from(word(b, 12)?);
        if let Some(Some(first_ws)) = bof_to_ws.get(first_bof).copied()
            && wb.sheets[first_ws].is_hidden()
        {
            edits.push((
                w1_r.start + 12..w1_r.start + 14,
                fb_bof.to_le_bytes().to_vec(),
            ));
        }
    }

    for (ws_idx, s1) in wb.sheets.iter().enumerate() {
        let view_changed = base_wb
            .and_then(|b| b.sheets.get(ws_idx))
            .is_none_or(|s0| {
                s0.show_gridlines != s1.show_gridlines || s0.show_headings != s1.show_headings
                    || s0.outline_symbols != s1.outline_symbols
            });
        let do_activate = activate_ws == Some(ws_idx);
        let do_deactivate = deactivate_ws == Some(ws_idx);
        if !view_changed && !do_activate && !do_deactivate {
            continue;
        }
        let Some(&sub_idx) = layout.sheet_by_name.get(&s1.name) else {
            continue;
        };
        let sub = &layout.substreams[sub_idx];
        let mut pos = sub.range.start;
        let mut depth = 0i32;
        let mut patched_w2 = false;
        while pos < sub.range.end {
            let (tag, r) = record(data, &mut pos)?;
            match tag {
                0x0809 => depth += 1,
                0x000A => {
                    depth -= 1;
                    if depth <= 0 {
                        break;
                    }
                }
                0x023E if depth == 1 => {
                    ensure!(r.len() >= 2, "WINDOW2 记录长度无效");
                    let old_flags = word(data, r.start)?;
                    let mut new_flags = old_flags;
                    if s1.show_gridlines {
                        new_flags |= 0x0002;
                    } else {
                        new_flags &= !0x0002;
                    }
                    if s1.show_headings {
                        new_flags |= 0x0004;
                    } else {
                        new_flags &= !0x0004;
                    }
                    if s1.outline_symbols {
                        new_flags |= crate::xls_layout::SHOW_OUTLINE;
                    } else {
                        new_flags &= !crate::xls_layout::SHOW_OUTLINE;
                    }
                    if do_activate {
                        new_flags |= 0x0600;
                    } else if do_deactivate {
                        new_flags &= !0x0600;
                    }
                    if new_flags != old_flags {
                        edits.push((r.start..r.start + 2, new_flags.to_le_bytes().to_vec()));
                    }
                    patched_w2 = true;
                    break;
                }
                _ => {}
            }
        }
        if !patched_w2
            && let Some(s0) = base_wb.and_then(|b| b.sheets.get(ws_idx))
            && (s0.show_gridlines != s1.show_gridlines || s0.show_headings != s1.show_headings
                || s0.outline_symbols != s1.outline_symbols)
        {
            bail!(
                "工作表「{}」缺少 WINDOW2 记录，无法原位修改网格线、行列标题或大纲显隐",
                s1.name
            );
        }
    }

    Ok(edits)
}

pub(super) fn apply_fixed_view_visibility_to_stream(
    stream: &mut [u8],
    layout: &WorkbookLayout,
    base_wb: Option<&Workbook>,
    wb: &Workbook,
) -> Result<()> {
    let edits = collect_fixed_view_visibility_edits(stream, layout, base_wb, wb)?;
    for (range, bytes) in edits {
        stream[range].copy_from_slice(&bytes);
    }
    Ok(())
}
