use super::*;

impl SheetApp {
    pub(super) fn set_pivot_auto_refresh(&mut self, index: usize, enabled: bool) {
        if self.edit_blocked() {
            return;
        }
        if !self.require_committed_pivot(self.wb.pivots[index].id) {
            return;
        }
        let p = &self.wb.pivots[index];
        if p.options.auto_refresh == enabled {
            return;
        }
        if let Err(reason) = self.check_pivot_write(p.target_sheet, p.rect) {
            self.status = reason;
            return;
        }
        let (id, target) = (p.id, p.target_sheet);
        let stale = self
            .source_sheet_index_of(p)
            .is_some_and(|si| self.pivot_source_changed(p, self.wb.sheet(si)));
        let before = self.wb.pivots.clone();
        self.wb.pivots[index].options.auto_refresh = enabled;
        self.wb.pivots[index].modified = true;
        let label = if enabled {
            "开启透视表自动刷新"
        } else {
            "关闭透视表自动刷新"
        };
        if enabled && stale {
            self.pivot_ui.pending_undo_pivots_before = Some(before);
            self.recompute_pivot_by_id(id, label, true);
        } else {
            self.commit_pivot_tx(
                label,
                (self.sheet_idx, self.sel.0, self.sel.1),
                PivotUndoEdit {
                    relocation: None,
                    target_sheet: target,
                    inserted_sheets: Vec::new(),
                    linked_charts: Vec::new(),
                    deltas: Vec::new(),
                    col_widths: Vec::new(),
                    pivots_before: before,
                    pivots_after: self.wb.pivots.clone(),
                    removed_before: self.wb.pivots_removed_parts.clone(),
                    removed_after: self.wb.pivots_removed_parts.clone(),
                },
            );
            if !self.pivot_edit_refused() {
                self.status = label.into();
            }
        }
    }
    pub(super) fn clear_pivot_items(&mut self, index: usize, fields: bool) {
        let model = &self.wb.pivots[index];
        if let Err(reason) = self.check_pivot_write(model.target_sheet, model.rect) {
            self.status = reason;
            return;
        }
        if self.edit_blocked() {
            return;
        }
        let id = self.wb.pivots[index].id;
        self.capture_pivot_undo_before();
        let p = &mut self.wb.pivots[index];
        if fields {
            p.spec.rows.clear();
            p.spec.cols.clear();
            p.spec.values.clear();
            p.spec.filters.clear();
            p.options.collapsed_rows.clear();
            p.options.collapsed_cols.clear();
            p.options.calc_fields.clear();
            p.options.calc_items.clear();
            p.options.solve_order.clear();
            p.options.slicer_filters.clear();
            for s in &mut p.options.slicers {
                s.timeline_range = None;
            }
            p.ensure_ext_synced();
        } else {
            for field in &mut p.spec.filters {
                field.keep.clear();
            }
            p.options.slicer_filters.clear();
            for s in &mut p.options.slicers {
                s.timeline_range = None;
            }
            for ext in p.options.row_ext.iter_mut().chain(&mut p.options.col_ext) {
                ext.hidden_items.clear();
                ext.top_n = None;
                ext.label_filter = None;
                ext.date_filter = None;
                ext.value_filter = None;
            }
        }
        self.recompute_pivot_by_id(
            id,
            if fields {
                "清除全部透视表字段"
            } else {
                "清除透视表筛选"
            },
            true,
        );
    }

    pub(super) fn move_pivot_report(
        &mut self,
        id: u64,
        wizard: &PivotCreateWizard,
    ) -> Result<(), String> {
        let index = self
            .wb
            .pivots
            .iter()
            .position(|p| p.id == id)
            .ok_or("找不到要移动的透视表")?;
        let old = &self.wb.pivots[index];
        let src = old.target_sheet;
        let from = old.rect;
        self.check_pivot_write(src, from)?;
        if self.pivot_ui.bg_rx.is_some() {
            return Err("透视表正在刷新，请在刷新完成后移动".into());
        }
        let (dst, anchor, new_sheet) = if wizard.dest_new_sheet {
            if let Some(reason) = self.pivot_new_sheet_unavailable_reason() {
                return Err(reason.into());
            }
            (
                self.wb.sheets.len(),
                (2, 0),
                Some(self.next_unique_pivot_name("透视报表")),
            )
        } else {
            let (si, anchor) =
                parse_pivot_dest_cell(&self.wb, wizard.dest_sheet_idx, &wizard.dest_cell_text)?;
            (si, anchor, None)
        };
        if src == dst && anchor == old.anchor {
            return Ok(());
        }
        let (r, c) = anchor;
        let to = (
            r,
            c,
            r.saturating_add(from.2 - from.0),
            c.saturating_add(from.3 - from.1),
        );
        if to.2 >= sheetcore::sync::MAX_ROWS || to.3 >= sheetcore::sync::MAX_COLS {
            return Err("透视表结果将超出工作表边界".into());
        }
        if new_sheet.is_none() {
            self.check_pivot_write(dst, to)?;
            let source = (self.source_sheet_index_of(old) == Some(dst)).then_some(old.spec.source);
            validate_output(&self.wb, dst, to, source, (src == dst).then_some(old))?;
        }
        let name = old.name.clone();
        let dst_name = new_sheet
            .clone()
            .unwrap_or_else(|| self.wb.sheets[dst].name.clone());
        let focus = (src, old.anchor.0, old.anchor.1);
        let before = self.wb.pivots.clone();
        let removed = self.wb.pivots_removed_parts.clone();
        let layout_was_shared = new_sheet.is_some() || self.sheet_layout_is_shared(dst);
        let source_cells = capture_rect_cells(self.wb.sheet(src), from);
        let widths = capture_col_widths(self.wb.sheet(src), from.1, from.3);
        let destination_before = new_sheet.is_none().then(|| {
            (
                capture_rect_cells(self.wb.sheet(dst), to),
                capture_col_widths(self.wb.sheet(dst), to.1, to.3),
            )
        });
        let (dr, dc) = (
            i64::from(r) - i64::from(from.0),
            i64::from(c) - i64::from(from.1),
        );
        let movement =
            crate::clipboard::cut::CutRange::pivot_report(&self.wb, src, from, &dst_name, anchor);
        let mut rewrites = Vec::new();
        for (si, row, col, formula) in movement.external_formulas(&self.wb, dst, (to.2, to.3)) {
            if !self.write_preflight_on(si, &[(row, col)], "更新移动透视表的公式引用") {
                return Err(self.status.clone());
            }
            let sh = self.wb.sheet(si);
            let cell = sh.get(row, col).expect("formula cell").into_owned();
            let mut after = cell.clone();
            after.formula = Some(formula.into());
            let style = sh.style_of(row, col);
            rewrites.push(CellDelta {
                sheet: si,
                row,
                col,
                before: cell,
                after,
                before_style: style,
                after_style: style,
                dynamic: sh
                    .is_declared_dynamic_formula(row, col)
                    .then_some((true, true)),
            });
        }
        let dynamic: std::collections::HashSet<_> = self
            .wb
            .sheet(src)
            .dynamic_formula_declarations()
            .iter()
            .filter(|k| rect_contains(from, k.row, k.col))
            .map(|k| (k.row, k.col))
            .collect();
        if (!dynamic.is_empty() || rewrites.iter().any(|d| d.dynamic.is_some()))
            && crate::collab_session::drops_pivot_dynamic(
                self.net.as_ref(),
                self.doc.collab.room_lost,
            )
        {
            return Err(crate::net::PIVOT_DYNAMIC_NEEDS_UPGRADE.into());
        }
        // The host lets rules on protected sheets follow the report and nothing else.
        let mut workbook_refs = movement.workbook_references(&self.wb, true);
        if workbook_refs.changes_rules() && self.room_drops_moved_rules() {
            return Err(crate::net::MOVED_RULES_NEED_UPGRADE.into());
        }
        let fresh_sources: Vec<_> = self
            .wb
            .pivots
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let si = self.source_sheet_index_of(p)?;
                let watch = pivot_source_watch_rect(p);
                (!self.pivot_source_changed(p, self.wb.sheet(si))
                    && !(src == si && rect_overlaps(watch, from)
                        || dst == si && rect_overlaps(watch, to))
                    && !rewrites
                        .iter()
                        .any(|d| si == d.sheet && rect_contains(watch, d.row, d.col)))
                .then_some((i, si))
            })
            .collect();
        if let Some(sheet_name) = &new_sheet {
            sheetcore::sheet_ops::insert_sheet(&mut self.wb, dst, Sheet::new(sheet_name));
        }
        let rich = movement.rich_changes(&self.wb, dst, false);
        let mut annotations = self.move_range_comments(src, from, dst, anchor);
        annotations.links =
            sheetcore::hyperlinks::cut_links(&self.wb, src, from, dst, anchor, None, None, false);
        source_cells.for_each_occupied(|row, col, _, _| {
            self.wb.sheets[src].remove(row, col);
            self.wb.sheets[src].set_style(row, col, 0);
        });
        source_cells.for_each_occupied(|row, col, mut moved, style| {
            let style = &style;
            let (nr, nc) = (r + (row - from.0), c + (col - from.1));
            if let Some(f) = moved.formula.as_deref() {
                moved.formula = Some(movement.moved_formula(f).into());
            }
            self.wb.sheets[dst].set_with_dynamic_declaration(
                nr,
                nc,
                moved,
                dynamic.contains(&(row, col)),
            );
            self.wb.sheets[dst].set_style(nr, nc, *style);
        });
        let widths_before = self.wb.sheets[dst].cols.revision();
        for (col, width) in widths {
            if let Some(width) = width {
                self.wb.sheets[dst].cols.set(c + (col - from.1), width);
            }
        }
        self.wb.sheets[dst].layout_dirty |= self.wb.sheets[dst].cols.revision() != widths_before;
        for d in &rewrites {
            self.wb.sheets[d.sheet].set_with_dynamic_declaration(
                d.row,
                d.col,
                d.after.clone(),
                d.dynamic.is_some(),
            );
        }
        self.wb.pivots[index].last_meta.remove_label_merges(&mut self.wb.sheets[src]);
        let old_sheet_id = self.wb.sheets[src].identity;
        let model = &mut self.wb.pivots[index];
        model.target_sheet = dst;
        model.anchor = anchor;
        model.rect = to;
        model.modified = true;
        let meta = &mut model.last_meta;
        meta.anchor = anchor;
        meta.rect = to;
        self.wb.sheets[dst].merge_ranges(meta.label_merge_ranges());
        for button in &mut meta.filter_buttons {
            button.row = button.row.saturating_add_signed(dr as i32);
            button.col = button.col.saturating_add_signed(dc as i32);
        }
        for button in &mut meta.collapse_buttons {
            button.row = button.row.saturating_add_signed(dr as i32);
            button.col = button.col.saturating_add_signed(dc as i32);
        }
        for stat in &mut meta.value_col_stats {
            stat.col = stat.col.saturating_add_signed(dc as i32);
        }
        if src != dst {
            for slicer in &mut model.options.slicers {
                slicer.display_sheet.get_or_insert(old_sheet_id);
            }
        }
        let (linked_charts, _) = self.update_pivot_charts(index, None, &name, src, true);
        workbook_refs.replay(&mut self.wb, true);
        workbook_refs.install_cut_rich(&mut self.wb, rich);
        sheetcore::undo::NoteUndoEdit::install_links(&mut self.wb, &annotations.links);
        for (i, si) in fresh_sources {
            let sheet = &self.wb.sheets[si];
            let p = &mut self.wb.pivots[i];
            p.last_source_rev = sheet.cell_revision();
            p.last_meta.source_formats = Some(SourceFormats::capture(sheet, &self.wb.styles, self.wb.date_system));
        }
        let mut deltas = build_rect_deltas(src, &source_cells, self.wb.sheet(src), from);
        let mut col_widths = Vec::new();
        if let Some((cells, old_widths)) = destination_before {
            let added = if src == dst {
                sheetcore::cf::subtract_rect(&[to], from)
            } else {
                vec![to]
            };
            for rect in added {
                deltas.extend(build_rect_deltas(dst, &cells, self.wb.sheet(dst), rect));
            }
            col_widths = build_col_width_deltas(&old_widths, self.wb.sheet(dst), to.1, to.3);
        }
        if !dynamic.is_empty() {
            for d in &mut deltas {
                let was = d.sheet == src && dynamic.contains(&(d.row, d.col));
                let now = self
                    .wb
                    .sheet(d.sheet)
                    .is_declared_dynamic_formula(d.row, d.col);
                d.dynamic = (was || now).then_some((was, now));
            }
        }
        deltas.extend(rewrites);
        let relocation = (!workbook_refs.is_empty() || !annotations.is_empty()).then(|| {
            Box::new(sheetcore::undo::PivotMoveEdit {
                references: workbook_refs,
                annotations,
            })
        });
        self.commit_pivot_tx(
            "移动数据透视表",
            focus,
            PivotUndoEdit {
                relocation,
                target_sheet: dst,
                inserted_sheets: new_sheet.map(|_| (dst, self.wb.sheets[dst].clone())).into_iter().collect(),
                deltas,
                col_widths,
                linked_charts,
                pivots_before: before,
                pivots_after: self.wb.pivots.clone(),
                removed_before: removed.clone(),
                removed_after: removed,
            },
        );
        if self.pivot_edit_refused() {
            return Err(self.status.clone());
        }
        self.mark_sent_pivot_widths(layout_was_shared);
        self.load_sheet_view(dst);
        self.sel = anchor;
        self.sel_end = anchor;
        self.doc.view.extra_sel.clear();
        self.ensure_visible();
        self.sync_pivot_sidebar_selection();
        self.status = format!("已将「{name}」移动到 {dst_name}!{}", cell_name(r, c));
        Ok(())
    }
}
