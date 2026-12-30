use super::{AxisDrag, ChartDrag, PicDrag, SheetApp, sheet_edit_target::SheetEditTarget};
use eframe::egui::Pos2;
use sheetcore::layout::{Axis, HiddenIndices};
use sheetcore::protection::ProtOp;
use sheetcore::sync::SheetMetaKind;
use sheetcore::undo::{ChartUndoEdit, MetaEdit};
use std::sync::Arc;

/// 将模型像素列宽换算为 Excel 字符数（与 `sheetcore::layout::col_width_to_px` 互逆：`px = chars * 8 + 5`）。
pub(crate) fn px_to_col_chars(px: f32) -> f32 {
    if !px.is_finite() || px <= 0.0 {
        0.0
    } else if px <= 12.0 {
        px / 12.0
    } else {
        (px - 5.0) / 8.0
    }
}

/// 将模型像素行高换算为磅值 pt（96 DPI 基准：`pt = px * 72 / 96 = px * 0.75`）。
pub(crate) fn px_to_row_pt(px: f32) -> f32 {
    if !px.is_finite() || px <= 0.0 {
        0.0
    } else {
        px * 0.75
    }
}

/// 按显式语言标志格式化列宽/行高拖拽 HUD 胶囊文案（便于确定性双语测试）。
pub(crate) fn format_axis_resize_hud_lang(
    columns: bool,
    size_px: f32,
    anchor: u32,
    target_count: usize,
    unhiding: bool,
    en: bool,
) -> String {
    let clamped_px = if size_px.is_finite() {
        size_px.max(0.0)
    } else {
        0.0
    };
    let px_rounded = clamped_px.round() as u32;
    let base = if columns {
        let chars = px_to_col_chars(clamped_px);
        if en {
            format!("Width: {chars:.1} chars ({px_rounded} px)")
        } else {
            format!("宽: {chars:.1} 字符 ({px_rounded} px)")
        }
    } else {
        let pt = px_to_row_pt(clamped_px);
        if en {
            format!("Height: {pt:.1} pt ({px_rounded} px)")
        } else {
            format!("高: {pt:.1} pt ({px_rounded} px)")
        }
    };

    if clamped_px <= 0.0 {
        let suffix = if unhiding {
            if columns {
                let col = super::col_label(anchor);
                if en {
                    format!("Keep Col {col} hidden")
                } else {
                    format!("保持 {col} 列隐藏")
                }
            } else if en {
                format!("Keep Row {} hidden", anchor + 1)
            } else {
                format!("保持第 {} 行隐藏", anchor + 1)
            }
        } else if target_count <= 1 {
            if columns {
                let col = super::col_label(anchor);
                if en {
                    format!("Release to hide Col {col}")
                } else {
                    format!("松开隐藏 {col} 列")
                }
            } else if en {
                format!("Release to hide Row {}", anchor + 1)
            } else {
                format!("松开隐藏第 {} 行", anchor + 1)
            }
        } else if columns {
            if en {
                format!("Release to hide {target_count} cols")
            } else {
                format!("松开隐藏 {target_count} 列")
            }
        } else if en {
            format!("Release to hide {target_count} rows")
        } else {
            format!("松开隐藏 {target_count} 行")
        };
        return format!("{base} · {suffix}");
    }

    if unhiding {
        let suffix = if columns {
            let col = super::col_label(anchor);
            if en {
                format!("Unhide Col {col}")
            } else {
                format!("展开 {col} 列")
            }
        } else if en {
            format!("Unhide Row {}", anchor + 1)
        } else {
            format!("展开第 {} 行", anchor + 1)
        };
        format!("{base} · {suffix}")
    } else if target_count > 1 {
        if columns {
            if en {
                format!("{base} · {target_count} cols")
            } else {
                format!("{base} · {target_count} 列")
            }
        } else if en {
            format!("{base} · {target_count} rows")
        } else {
            format!("{base} · {target_count} 行")
        }
    } else {
        base
    }
}

/// 格式化列宽/行高拖拽时的实时 HUD 胶囊文案（遵循当前界面语言）。
pub(crate) fn format_axis_resize_hud(
    columns: bool,
    size_px: f32,
    anchor: u32,
    target_count: usize,
    unhiding: bool,
) -> String {
    format_axis_resize_hud_lang(
        columns,
        size_px,
        anchor,
        target_count,
        unhiding,
        crate::i18n::is_en(),
    )
}

/// A large selection keeps its original CoW axis for the release-time
/// conflict check. The same anchor allocation identifies the owning gesture.
pub(crate) struct ResizeRanges {
    anchor: Arc<[(u32, f32)]>,
    ranges: HiddenIndices,
    original: Axis,
}

impl SheetApp {
    pub(super) fn prepare_axis_resize(
        &mut self,
        anchor: u32,
        columns: bool,
        ranges: HiddenIndices,
    ) -> Arc<[(u32, f32)]> {
        let sheet = self.wb.sheet(self.sheet_idx);
        let axis = if columns { &sheet.cols } else { &sheet.rows };
        self.interaction.resize_ranges = None;
        if ranges.len() <= 2 {
            #[cfg(test)]
            m5p2b_history::visit(ranges.len());
            return ranges.iter().map(|&i| (i, axis.size(i))).collect();
        }
        let point: Arc<[(u32, f32)]> = Arc::from([(anchor, axis.size(anchor))]);
        #[cfg(test)]
        m5p2b_history::visit(ranges.intervals().len() + point.len());
        self.interaction.resize_ranges = Some(ResizeRanges {
            anchor: point.clone(),
            ranges,
            original: axis.clone(),
        });
        point
    }

    pub(super) fn bind_layout_drag(&mut self) {
        self.interaction.layout_drag_target = Some(SheetEditTarget::current(self, self.sel));
    }

    pub(super) fn cancel_layout_drags(&mut self) {
        if self.workspace.polling_parked_collab {
            return;
        }
        self.pivot_ui.slicer_drag_before = None;
        let owner = self.interaction.layout_drag_target.take();
        self.interaction.chart_drag = None;
        self.interaction.pic_drag = None;
        if let Some(d) = self.interaction.tb_drag.take() {
            // Only the legacy in-model preview and Ctrl+drag's temporary copy
            // need rolling back. A screen overlay never owns later model edits.
            if owner.as_ref().is_none_or(|target| {
                target.is_current(self) && (!d.screen_space || d.ctrl_copy_idx.is_some())
            }) {
                self.wb.preview_sheet_textboxes_transient(self.sheet_idx, d.before);
            }
            self.interaction.tb_align_guides.clear();
        }
        self.interaction.col_drag = None;
        self.interaction.row_drag = None;
        self.interaction.resize_ranges = None;
        self.interaction.cell_move = None;
        self.interaction.cell_move_armed = None;
        self.interaction.fill_drag = None;
        self.interaction.header_move = None;
        self.clear_grid_press();
    }

    pub(super) fn finish_on_drag_sheet(&mut self) -> bool {
        self.interaction.layout_drag_target
            .take()
            .is_some_and(|target| target.sheet == self.sheet_idx && target.valid(self))
    }

    pub(super) fn finish_chart_drag(&mut self, d: ChartDrag) {
        if !self.finish_on_drag_sheet() {
            return;
        }
        let Some((anchor, placement)) = d.preview else { return };
        let placement = placement.normalized();
        let label = if d.mode == 0 {
            "移动图表"
        } else {
            "调整图表大小"
        };
        if !self.chart_edit_allowed(d.idx, label)
            || (anchor == d.anchor && placement == d.placement)
        {
            return;
        }
        self.flush_chart_pending_undo();
        let si = self.sheet_idx;
        if self.net.is_some() && !self.doc.collab.room_lost {
            let sh = self.wb.sheet(si);
            let Some(ch) = sh.charts.get(d.idx) else {
                return;
            };
            if ch.uid.raw() != d.uid || ch.anchor != d.anchor || ch.placement != d.placement {
                return;
            }
            let mut after = sh.charts.to_vec();
            after[d.idx].anchor = anchor;
            after[d.idx].placement = placement;
            after[d.idx].sync_free_anchor_span_on_sheet(sh);
            if after[d.idx].anchor == d.anchor && after[d.idx].placement == d.placement {
                return;
            }
            let deleted = sh.deleted_charts.clone();
            match self.submit_charts_patch_in_room(si, label, after, deleted) {
                Ok(_) => self.set_status_info("图表位置已更新（Ctrl+Z 可撤销）"),
                Err(err) => self.set_status_warn(err),
            }
            return;
        }
        let sh = self.wb.sheet_mut(si);
        let Some(ch) = sh.charts.get(d.idx) else {
            return;
        };
        if ch.uid.raw() != d.uid || ch.anchor != d.anchor || ch.placement != d.placement {
            return;
        }
        let mut next_chart = ch.clone();
        next_chart.anchor = anchor;
        next_chart.placement = placement;
        next_chart.sync_free_anchor_span_on_sheet(sh);
        if next_chart.anchor == d.anchor && next_chart.placement == d.placement {
            return;
        }
        let charts_before = sh.charts.clone();
        sh.charts[d.idx] = next_chart;
        sh.charts_dirty = true;
        let edit = ChartUndoEdit {
            sheet: si,
            charts_before,
            charts_after: sh.charts.clone(),
            deleted_before: sh.deleted_charts.clone(),
            deleted_after: sh.deleted_charts.clone(),
        };
        self.commit_chart_tx(label, (si, self.sel.0, self.sel.1), edit);
        self.set_status_info("图表位置已更新（Ctrl+Z 可撤销）");
    }

    pub(super) fn finish_picture_drag(&mut self, d: PicDrag) {
        if !self.finish_on_drag_sheet() {
            return;
        }
        let Some((rect, off, placement)) = d.preview else { return };
        let label = if d.mode == 0 {
            "移动图片"
        } else {
            "缩放图片"
        };
        if !self.object_edit_allowed(label) {
            return;
        }
        if self.net.is_some() {
            let sh = self.wb.sheet(self.sheet_idx);
            if sh.pictures.get(d.idx) != Some(&d.before) {
                return;
            }
            let mut after = sh.pictures.clone();
            after[d.idx].rect = rect;
            after[d.idx].off = off;
            after[d.idx].placement = placement;
            after[d.idx].reconcile_rect_for_sheet(sh);
            if after[d.idx] == d.before {
                return;
            }
            self.submit_pictures_patch_in_room(
                label,
                after,
                Vec::new(),
            );
            return;
        }
        let next = {
            let sh = self.wb.sheet(self.sheet_idx);
            if sh.pictures.get(d.idx) != Some(&d.before) {
                return;
            }
            let mut next = d.before.clone();
            next.rect = rect;
            next.off = off;
            next.placement = placement;
            next.reconcile_rect_for_sheet(sh);
            if next == d.before {
                return;
            }
            next
        };
        let sh = self.wb.sheet_mut(self.sheet_idx);
        let before = sh.pictures.clone();
        sh.pictures[d.idx] = next;
        self.pic_commit(label, before);
        self.status = "图片位置已更新（Ctrl+Z 可撤销）".into();
    }

    pub(super) fn preview_axis_drag(
        &mut self,
        columns: bool,
        base: &Arc<Axis>,
        pointer: Option<Pos2>,
    ) {
        let Some(pos) = pointer else { return };
        let drag = if columns {
            &mut self.interaction.col_drag
        } else {
            &mut self.interaction.row_drag
        };
        let axis_scale = if columns {
            self.doc.view.zoom
        } else {
            self.doc.view.zoom * crate::grid::density_row_scale(self.app.prefs.grid_density)
        };
        let Some(d) = drag else { return };
        let raw = if columns {
            d.start_size + (pos.x - d.start_pos) / axis_scale
        } else {
            d.start_size + (pos.y - d.start_pos) / axis_scale
        };
        // Dragging past 1 model px collapses the column/row to 0 (hidden), matching Excel/WPS.
        let size = if raw <= 1.0 {
            0.0
        } else if columns {
            raw.clamp(2.0, 1500.0)
        } else {
            raw.clamp(2.0, 600.0)
        };
        if d.preview.as_ref().is_some_and(|(old, _)| *old == size) {
            return;
        }
        let mut preview = base.as_ref().clone();
        let unhiding = d.unhiding;
        let count = if let Some(group) = self.interaction.resize_ranges.as_ref()
            && Arc::ptr_eq(&group.anchor, &d.targets)
        {
            let _runs = preview.resize_visible_ranges(&group.ranges, size * axis_scale);
            #[cfg(test)]
            m5p2b_history::visit(_runs + group.ranges.intervals().len() + base.spans().len());
            group.ranges.len()
        } else {
            #[cfg(test)]
            m5p2b_history::visit(d.targets.len());
            preview.set_many(
                d.targets.iter()
                    .filter(|(i, _)| unhiding || base.size(*i) > 0.)
                    .map(|&(i, _)| (i, size * axis_scale)),
            );
            d.targets.len()
        };
        d.preview = Some((size, Arc::new(preview)));
        self.status = format_axis_resize_hud(columns, size, d.anchor, count, unhiding);
    }

    pub(super) fn finish_axis_drag(&mut self, columns: bool) {
        let drag = if columns {
            self.interaction.col_drag.take()
        } else {
            self.interaction.row_drag.take()
        };
        let group = self.interaction.resize_ranges.take();
        if !self.finish_on_drag_sheet() {
            return;
        }
        let Some(AxisDrag {
            targets,
            anchor,
            preview: Some((size, _)),
            unhiding,
            ..
        }) = drag
        else {
            return;
        };
        let group = group.as_ref().filter(|g| Arc::ptr_eq(&g.anchor, &targets));
        // Release needs exact differences for the existing metadata and
        // collaboration transaction. Expand lazily only at that boundary.
        let points = || {
            group.into_iter()
                .flat_map(|g| g.ranges.intervals().iter().flat_map(move |&(lo, hi)| {
                    (lo..=hi).map(move |i| (i, g.original.size(i)))
                }))
                .chain(targets.iter().copied().take(if group.is_some() { 0 } else { targets.len() }))
        };
        let (label, op) = if columns {
            ("调整列宽", ProtOp::FormatColumns)
        } else {
            ("调整行高", ProtOp::FormatRows)
        };
        if self.doc.collab.room_lost {
            self.set_status_warn(format!("协作连接中断，重连后再{label}"));
            return;
        }
        if self.waiting_for_shared_snapshot() || self.prot_denied(op, label) {
            return;
        }
        let was_shared_only = self.only_shared_cell_edits();
        let si = self.sheet_idx;
        if size <= 0.0 {
            if unhiding {
                return;
            }
            let total_limit = if columns {
                sheetcore::sync::MAX_COLS as usize
            } else {
                sheetcore::sync::MAX_ROWS as usize
            };
            let layout_ok_before = {
                let sh = self.wb.sheet(si);
                !sh.layout_dirty || self.sheet_layout_is_synced(sh)
            };
            let to_hide: Vec<u32> = {
                let sh = self.wb.sheet(si);
                let axis = if columns { &sh.cols } else { &sh.rows };
                if points().any(|(index, old)| axis.size(index) != old) {
                    self.status = "行高或列宽已发生变化，请重新拖动".into();
                    return;
                }
                let hidden = if columns {
                    &sh.hidden_cols
                } else {
                    &sh.hidden_rows_user
                };
                points()
                    .map(|(i, _)| i)
                    .filter(|i| {
                        !hidden.contains(i)
                            && (columns || !sh.hidden_rows.contains(i))
                            && axis.size(*i) > 0.0
                    })
                    .collect()
            };
            if to_hide.is_empty() {
                return;
            }
            if self.net.is_some() && to_hide.len() > 100_000 {
                self.status = if columns {
                    "协作模式下单次最多隐藏 100,000 列，请缩小选区后分批操作".into()
                } else {
                    "协作模式下单次最多隐藏 100,000 行，请缩小选区后分批操作".into()
                };
                return;
            }
            let existing_hidden_len = {
                let sh = self.wb.sheet(si);
                if columns {
                    sh.hidden_cols.len()
                } else {
                    sh.hidden_rows_user.len()
                }
            };
            if existing_hidden_len + to_hide.len() >= total_limit {
                self.status = if columns {
                    "不能隐藏工作表中的所有列".into()
                } else {
                    "不能隐藏工作表中的所有行".into()
                };
                return;
            }
            {
                let sh = self.wb.sheet_mut(si);
                let hidden = if columns {
                    &mut sh.hidden_cols
                } else {
                    &mut sh.hidden_rows_user
                };
                for &i in &to_hide {
                    hidden.insert(i);
                }
                sh.layout_dirty = true;
            }
            if self.net.is_some() {
                let changes = to_hide.iter().map(|&i| (i, true)).collect();
                let kind = if columns {
                    SheetMetaKind::HiddenCols(changes)
                } else {
                    SheetMetaKind::HiddenRows(changes)
                };
                let synced = self.send_ordered_sheet_meta(si, kind);
                self.mark_sheet_layout_synced(si, synced && layout_ok_before);
            }
            let mut edit = MetaEdit {
                sheet: si,
                ..Default::default()
            };
            let hide_diffs: Vec<(u32, bool, bool)> = to_hide.iter().map(|&i| (i, false, true)).collect();
            let (tx_label, focus) = if columns {
                edit.hidden_cols = hide_diffs;
                ("隐藏列", (si, self.sel.0, anchor))
            } else {
                edit.hidden_rows_user = hide_diffs;
                ("隐藏行", (si, anchor, self.sel.1))
            };
            let recalc = if columns {
                sheetcore::tx::RecalcScope::None
            } else {
                self.visibility_scope_for_sheet(si)
            };
            self.commit_meta_tx(
                tx_label,
                focus,
                edit,
                recalc,
                false,
                vec![],
            );
            if was_shared_only && self.is_delegated_collab_client() {
                self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
            }
            self.status = if to_hide.len() == 1 {
                if columns {
                    format!(
                        "已隐藏 {} 列（可通过列标双线标记拖动或双击展开）",
                        super::col_label(to_hide[0])
                    )
                } else {
                    format!(
                        "已隐藏第 {} 行（可通过行号双线标记拖动或双击展开）",
                        to_hide[0] + 1
                    )
                }
            } else if columns {
                format!("已隐藏 {} 列（可通过列标双线标记拖动或双击展开）", to_hide.len())
            } else {
                format!("已隐藏 {} 行（可通过行号双线标记拖动或双击展开）", to_hide.len())
            };
            return;
        }

        let layout_ok_before = {
            let sh = self.wb.sheet(si);
            !sh.layout_dirty || self.sheet_layout_is_synced(sh)
        };
        let (diffs, unhide_diffs) = {
            let sh = self.wb.sheet_mut(si);
            let axis = if columns { &mut sh.cols } else { &mut sh.rows };
            if points().any(|(index, old)| axis.size(index) != old) {
                self.status = "行高或列宽已发生变化，请重新拖动".into();
                return;
            }
            let diffs: Vec<_> = points()
                .filter(|(_, old)| (*old - size).abs() > 0.3)
                .map(|(i, old)| (i, Some(old), Some(size)))
                .collect();
            let mut unhide_diffs = Vec::new();
            if unhiding {
                let hidden = if columns {
                    &mut sh.hidden_cols
                } else {
                    &mut sh.hidden_rows_user
                };
                for (i, _) in points() {
                    if hidden.remove(&i) {
                        unhide_diffs.push((i, true, false));
                    }
                }
            }
            if diffs.is_empty() && unhide_diffs.is_empty() {
                return;
            }
            if !diffs.is_empty() {
                axis.set_many(diffs.iter().map(|&(i, _, _)| (i, size)));
            }
            sh.layout_dirty = true;
            (diffs, unhide_diffs)
        };
        let changed_cols: Vec<u32> = if columns {
            diffs.iter().map(|&(c, _, _)| c).collect()
        } else {
            Vec::new()
        };
        let auto_diffs = if !columns && !diffs.is_empty() {
            self.wb
                .set_rows_auto_height(si, diffs.iter().map(|&(r, _, _)| r), false)
        } else {
            Vec::new()
        };
        if self.net.is_some() {
            let mut synced = layout_ok_before;
            if !unhide_diffs.is_empty() {
                let changes = unhide_diffs.iter().map(|&(i, _, _)| (i, false)).collect();
                let kind = if columns {
                    SheetMetaKind::HiddenCols(changes)
                } else {
                    SheetMetaKind::HiddenRows(changes)
                };
                synced &= self.send_ordered_sheet_meta(si, kind);
            }
            if columns {
                if !diffs.is_empty() {
                    let sizes = diffs.iter().map(|&(i, _, _)| (i, size)).collect();
                    synced &= self.send_ordered_sheet_meta(si, SheetMetaKind::ColWidths(sizes));
                }
            } else if !diffs.is_empty() || !auto_diffs.is_empty() {
                let mut rows: Vec<u32> = diffs
                    .iter()
                    .map(|&(i, _, _)| i)
                    .chain(auto_diffs.iter().map(|&(i, _, _)| i))
                    .collect();
                rows.sort_unstable();
                rows.dedup();
                let sizes: Vec<(u32, f32, bool)> =
                    rows.into_iter().map(|r| (r, size, false)).collect();
                synced &= self.send_ordered_sheet_meta(si, SheetMetaKind::RowHeightsAuto(sizes));
            }
            self.mark_sheet_layout_synced(si, synced);
        }
        let mut edit = MetaEdit {
            sheet: si,
            ..Default::default()
        };
        let (tx_label, focus) = if columns {
            edit.col_widths = diffs;
            edit.hidden_cols = unhide_diffs;
            (
                if unhiding { "取消隐藏列" } else { label },
                (si, self.sel.0, anchor),
            )
        } else {
            edit.row_heights = diffs;
            edit.row_height_auto = auto_diffs;
            edit.hidden_rows_user = unhide_diffs;
            (
                if unhiding { "取消隐藏行" } else { label },
                (si, anchor, self.sel.1),
            )
        };
        let recalc = if !columns && !edit.hidden_rows_user.is_empty() {
            self.visibility_scope_for_sheet(si)
        } else {
            sheetcore::tx::RecalcScope::None
        };
        let entry_id = self.commit_meta_tx(
            tx_label,
            focus,
            edit,
            recalc,
            false,
            vec![],
        );
        if was_shared_only && self.is_delegated_collab_client() {
            self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
        }
        if columns && !changed_cols.is_empty() {
            self.sync_wrap_rows_for_cols(&changed_cols, None, (entry_id > 0).then_some(entry_id));
        }
        if unhiding {
            self.status = if columns {
                format!("已展开 {} 列（列宽 {:.0} 像素）", super::col_label(anchor), size)
            } else {
                format!("已展开第 {} 行（行高 {:.0} 像素）", anchor + 1, size)
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn axis_unit_conversions_match_excel_col_chars_and_row_points() {
        assert_eq!(px_to_col_chars(0.0), 0.0);
        assert_eq!(px_to_col_chars(-10.0), 0.0);
        assert!((px_to_col_chars(6.0) - 0.5).abs() < 1e-4);
        assert!((px_to_col_chars(12.0) - 1.0).abs() < 1e-4);
        // CELLAN default col width 72px -> Excel 8.375 chars (rounds to 8.4)
        assert!((px_to_col_chars(72.0) - 8.375).abs() < 1e-4);
        // Exact inverse of col_width_to_px(14.5) = 121px and col_width_to_px(21.25) = 175px
        assert!((px_to_col_chars(121.0) - 14.5).abs() < 1e-4);
        assert!((px_to_col_chars(175.0) - 21.25).abs() < 1e-4);

        assert_eq!(px_to_row_pt(0.0), 0.0);
        assert_eq!(px_to_row_pt(-4.0), 0.0);
        assert!((px_to_row_pt(32.0) - 24.0).abs() < 1e-4);
        assert!((px_to_row_pt(19.0) - 14.25).abs() < 1e-4);
    }

    #[test]
    fn axis_resize_hud_formatter_covers_zh_en_multi_collapse_and_unhide() {
        assert_eq!(
            format_axis_resize_hud_lang(true, 121.0, 0, 1, false, false),
            "宽: 14.5 字符 (121 px)"
        );
        assert_eq!(
            format_axis_resize_hud_lang(true, 121.0, 0, 3, false, false),
            "宽: 14.5 字符 (121 px) · 3 列"
        );
        assert_eq!(
            format_axis_resize_hud_lang(false, 32.0, 4, 1, false, false),
            "高: 24.0 pt (32 px)"
        );
        assert_eq!(
            format_axis_resize_hud_lang(false, 32.0, 4, 5, false, true),
            "Height: 24.0 pt (32 px) · 5 rows"
        );
        assert_eq!(
            format_axis_resize_hud_lang(true, 0.0, 1, 1, false, false),
            "宽: 0.0 字符 (0 px) · 松开隐藏 B 列"
        );
        assert_eq!(
            format_axis_resize_hud_lang(false, 0.0, 2, 1, true, false),
            "高: 0.0 pt (0 px) · 保持第 3 行隐藏"
        );
        assert_eq!(
            format_axis_resize_hud_lang(true, 72.0, 2, 1, true, true),
            "Width: 8.4 chars (72 px) · Unhide Col C"
        );
    }
}

#[cfg(test)]
mod m5p2b_history;
