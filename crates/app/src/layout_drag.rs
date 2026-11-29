use super::{AxisDrag, ChartDrag, PicDrag, SheetApp, sheet_edit_target::SheetEditTarget};
use eframe::egui::Pos2;
use sheetcore::layout::Axis;
use sheetcore::protection::ProtOp;
use sheetcore::sync::SheetMetaKind;
use sheetcore::undo::{ChartUndoEdit, MetaEdit};
use std::sync::Arc;

impl SheetApp {
    pub(super) fn bind_layout_drag(&mut self) {
        self.layout_drag_target = Some(SheetEditTarget::current(self, self.sel));
    }

    pub(super) fn cancel_layout_drags(&mut self) {
        self.layout_drag_target = None;
        self.chart_drag = None;
        self.pic_drag = None;
        self.col_drag = None;
        self.row_drag = None;
    }

    fn finish_on_drag_sheet(&mut self) -> bool {
        self.layout_drag_target
            .take()
            .is_some_and(|target| target.sheet == self.sheet_idx && target.valid(self))
    }

    pub(super) fn finish_chart_drag(&mut self, d: ChartDrag) {
        if !self.finish_on_drag_sheet() {
            return;
        }
        let Some(anchor) = d.preview else { return };
        let label = if d.mode == 0 {
            "移动图表"
        } else {
            "调整图表大小"
        };
        if !self.object_edit_allowed(label) || anchor == d.anchor {
            return;
        }
        self.flush_chart_pending_undo();
        let si = self.sheet_idx;
        let sh = self.wb.sheet_mut(si);
        let Some(ch) = sh.charts.get(d.idx) else {
            return;
        };
        if ch.uid.raw() != d.uid || ch.anchor != d.anchor {
            return;
        }
        let charts_before = sh.charts.clone();
        sh.charts[d.idx].anchor = anchor;
        sh.charts_dirty = true;
        let edit = ChartUndoEdit {
            sheet: si,
            charts_before,
            charts_after: sh.charts.clone(),
            deleted_before: sh.deleted_charts.clone(),
            deleted_after: sh.deleted_charts.clone(),
        };
        self.commit_chart_tx(label, (si, self.sel.0, self.sel.1), edit);
        self.status = "图表位置已更新（Ctrl+Z 可撤销）".into();
    }

    pub(super) fn finish_picture_drag(&mut self, d: PicDrag) {
        if !self.finish_on_drag_sheet() {
            return;
        }
        let Some((rect, off)) = d.preview else { return };
        let label = if d.mode == 0 {
            "移动图片"
        } else {
            "缩放图片"
        };
        if !self.object_edit_allowed(label) {
            return;
        }
        let sh = self.wb.sheet_mut(self.sheet_idx);
        if sh.pictures.get(d.idx) != Some(&d.before) || (d.before.rect, d.before.off) == (rect, off)
        {
            return;
        }
        let before = sh.pictures.clone();
        let pic = &mut sh.pictures[d.idx];
        pic.rect = rect;
        pic.off = off;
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
            &mut self.col_drag
        } else {
            &mut self.row_drag
        };
        let Some(d) = drag else { return };
        let size = if columns {
            (d.start_size + (pos.x - d.start_pos) / self.zoom).clamp(8., 1500.)
        } else {
            (d.start_size + (pos.y - d.start_pos) / self.zoom).clamp(4., 600.)
        };
        if d.preview.as_ref().is_some_and(|(old, _)| *old == size) {
            return;
        }
        let mut preview = base.as_ref().clone();
        preview.set_many(
            d.targets
                .iter()
                .filter(|(i, _)| base.size(*i) > 0.)
                .map(|&(i, _)| (i, size * self.zoom)),
        );
        d.preview = Some((size, Arc::new(preview)));
        self.status = if columns {
            format!("列宽 {:.0} 像素（共 {} 列）", size, d.targets.len())
        } else {
            format!("行高 {:.0} 像素（共 {} 行）", size, d.targets.len())
        };
    }

    pub(super) fn finish_axis_drag(&mut self, columns: bool) {
        let drag = if columns {
            self.col_drag.take()
        } else {
            self.row_drag.take()
        };
        if !self.finish_on_drag_sheet() {
            return;
        }
        let Some(AxisDrag {
            targets,
            anchor,
            preview: Some((size, _)),
            ..
        }) = drag
        else {
            return;
        };
        let (label, op) = if columns {
            ("调整列宽", ProtOp::FormatColumns)
        } else {
            ("调整行高", ProtOp::FormatRows)
        };
        if self.room_lost {
            self.status = format!("协作连接中断，重连后再{label}");
            return;
        }
        if self.waiting_for_shared_snapshot() || self.prot_denied(op, label) {
            return;
        }
        let was_shared_only = self.only_shared_cell_edits();
        let si = self.sheet_idx;
        let sh = self.wb.sheet_mut(si);
        let axis = if columns { &mut sh.cols } else { &mut sh.rows };
        if targets.iter().any(|&(index, old)| axis.size(index) != old) {
            self.status = "行高或列宽已发生变化，请重新拖动".into();
            return;
        }
        let diffs: Vec<_> = targets
            .iter()
            .filter(|(_, old)| (*old - size).abs() > 0.3)
            .map(|&(i, old)| (i, Some(old), Some(size)))
            .collect();
        if diffs.is_empty() {
            return;
        }
        axis.set_many(diffs.iter().map(|&(i, _, _)| (i, size)));
        sh.layout_dirty = true;
        if let Some(net) = &self.net {
            let sizes = diffs.iter().map(|&(i, _, _)| (i, size)).collect();
            let kind = if columns {
                SheetMetaKind::ColWidths(sizes)
            } else {
                SheetMetaKind::RowHeights(sizes)
            };
            let synced = net.broadcast_sheet_meta(si, kind);
            self.mark_sheet_layout_synced(si, synced);
        }
        let mut edit = MetaEdit {
            sheet: si,
            ..Default::default()
        };
        let focus = if columns {
            edit.col_widths = diffs;
            (si, self.sel.0, anchor)
        } else {
            edit.row_heights = diffs;
            (si, anchor, self.sel.1)
        };
        self.commit_meta_tx(
            label,
            focus,
            edit,
            sheetcore::tx::RecalcScope::None,
            false,
            vec![],
        );
        if was_shared_only && self.is_delegated_collab_client() {
            self.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
        }
    }
}
