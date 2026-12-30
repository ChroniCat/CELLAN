use super::*;

impl SheetApp {
    pub(super) fn publish_grid_a11y(
        &mut self,
        ctx: &egui::Context,
        resp: &egui::Response,
        view: &GridViewport<'_>,
    ) {
        if !ui_kit::is_accesskit_active(ctx) {
            return;
        }
        let (r, c) = self.sel;
        let (r1, c1, r2, c2) = self.sel_rect();
        let (r0, r1n) = (r1.min(r2), r1.max(r2));
        let (c0, c1n) = (c1.min(c2), c1.max(c2));
        let selected = r >= r0 && r <= r1n && c >= c0 && c <= c1n;
        let grid_bounds = egui::accesskit::Rect {
            x0: resp.rect.min.x as f64,
            y0: resp.rect.min.y as f64,
            x1: resp.rect.max.x as f64,
            y1: resp.rect.max.y as f64,
        };
        let si = self.sheet_idx;
        let wb = &self.wb;
        let sh = wb.sheet(si);
        let doc_gen = self.doc_gen;
        let wb_epoch = self.workspace.wb_epoch;
        let protected = sh.protection.is_some();
        self.caches.cf_inputs.merges.ensure(sh, doc_gen, wb_epoch);
        let (mr1, mc1, mr2, mc2) = self
            .caches.cf_inputs
            .merges
            .at(r, c)
            .unwrap_or((r, c, r, c));
        let raw_cell = Rect::from_min_max(
            egui::pos2(view.x.position(mc1), view.y.position(mr1)),
            egui::pos2(view.x.end_position(mc2), view.y.end_position(mr2)),
        );
        let content_clip = Rect::from_min_max(
            egui::pos2(
                if view.x.frozen_index > 0 && !view.split && mc1 >= view.x.frozen_index {
                    view.x.body_start
                } else {
                    view.rect.min.x + view.header.x
                },
                if view.y.frozen_index > 0 && !view.split && mr1 >= view.y.frozen_index {
                    view.y.body_start
                } else {
                    view.rect.min.y + view.header.y
                },
            ),
            resp.rect.max,
        )
        .intersect(resp.rect);
        let clamped_cell = if raw_cell.intersects(content_clip) {
            raw_cell.intersect(content_clip)
        } else {
            let cx = raw_cell
                .left()
                .clamp(content_clip.left(), (content_clip.right() - 1.0).max(content_clip.left()));
            let cy = raw_cell
                .top()
                .clamp(content_clip.top(), (content_clip.bottom() - 1.0).max(content_clip.top()));
            Rect::from_min_size(egui::pos2(cx, cy), Vec2::splat(1.0)).intersect(resp.rect)
        };
        let cell_bounds = egui::accesskit::Rect {
            x0: clamped_cell.min.x as f64,
            y0: clamped_cell.min.y as f64,
            x1: clamped_cell.max.x as f64,
            y1: clamped_cell.max.y as f64,
        };
        let cell_key = grid_render_cache::CellA11yKey {
            sheet_id: sh.identity,
            wb_epoch,
            doc_gen,
            cells: sh.cell_version().clone(),
            style_rev: sh.display_style_revision(),
            merges_rev: sh.merges_revision(),
            row: r,
            col: c,
            selected,
            protected,
            date_system: wb.date_system,
            freeze: sh.freeze,
            hidden_rows_rev: sh.hidden_rows.revision(),
            hidden_rows_user_rev: sh.hidden_rows_user.revision(),
            hidden_cols_rev: sh.hidden_cols.revision(),
        };
        let cell_cache_hit = self
            .caches.cf_inputs
            .cell_a11y_cache
            .as_ref()
            .is_some_and(|cached| cached.key == cell_key);
        if !cell_cache_hit {
            let addr = format!("{}{}", sheetcore::model::col_label(c), r + 1);
            let mut label = addr;
            let st = wb.styles.get(sh.style_of(r, c));
            let formula_hidden = protected && st.hidden;
            if let Some(cell) = sh.get(r, c) {
                let text = if matches!(cell.value, sheetcore::Value::Empty) {
                    String::new()
                } else if !st.format.is_empty() && !st.format.eq_ignore_ascii_case("General") {
                    sheetcore::style::format_value_in(wb.date_system, &cell.value, &st.format)
                } else {
                    match &cell.value {
                        sheetcore::Value::Number(n) => sheetcore::model::format_number(*n),
                        sheetcore::Value::Text(t) => t.to_string(),
                        sheetcore::Value::Bool(b) => {
                            if *b { "TRUE".into() } else { "FALSE".into() }
                        }
                        sheetcore::Value::Error(e) => e.text().to_string(),
                        sheetcore::Value::Empty => String::new(),
                    }
                };
                if !text.is_empty() {
                    label.push_str("，");
                    label.push_str(&text);
                }
                if !formula_hidden && let Some(f) = &cell.formula {
                    label.push_str("，公式 ");
                    label.push_str(f);
                }
            }
            if selected {
                label.push_str("，已选中");
            }
            let mut desc = Vec::new();
            let rspan = (mr2 - mr1 + 1) as usize;
            let cspan = (mc2 - mc1 + 1) as usize;
            if rspan > 1 || cspan > 1 {
                desc.push(format!(
                    "合并 {}{}:{}{}",
                    sheetcore::model::col_label(mc1),
                    mr1 + 1,
                    sheetcore::model::col_label(mc2),
                    mr2 + 1
                ));
            }
            if let Some((fr, fc)) = sh.freeze {
                if r < fr || c < fc {
                    desc.push("冻结窗格内".to_string());
                }
            }
            if sh.hidden_rows.contains(&r) || sh.hidden_rows_user.contains(&r) {
                desc.push("隐藏行".to_string());
            }
            if sh.hidden_cols.contains(&c) {
                desc.push("隐藏列".to_string());
            }
            let desc_str = format!("第 {} 行，第 {} 列", r + 1, c + 1)
                + if desc.is_empty() { "" } else { "，" }
                + &desc.join("，");
            self.caches.cf_inputs.cell_a11y_cache = Some(grid_render_cache::CellA11yCache {
                key: cell_key,
                label,
                desc: desc_str,
                rspan,
                cspan,
            });
        }
        let cell_id = egui::Id::new(("sheets_cell_a11y", si, r, c));
        if let Some(cached) = self.caches.cf_inputs.cell_a11y_cache.as_ref() {
            let _ = ctx.accesskit_node_builder(cell_id, |node| {
                node.set_role(egui::accesskit::Role::Cell);
                node.set_label(cached.label.as_str());
                node.set_selected(selected);
                node.set_row_index(r as usize);
                node.set_column_index(c as usize);
                if cached.rspan > 1 {
                    node.set_row_span(cached.rspan);
                }
                if cached.cspan > 1 {
                    node.set_column_span(cached.cspan);
                }
                node.set_description(cached.desc.as_str());
                node.set_bounds(cell_bounds);
            });
        }

        let grid_key = grid_render_cache::GridA11yKey {
            sheet_id: sh.identity,
            wb_epoch,
            doc_gen,
            row: r,
            col: c,
            r0,
            c0,
            r1n,
            c1n,
        };
        let grid_cache_hit = self
            .caches.cf_inputs
            .grid_a11y_cache
            .as_ref()
            .is_some_and(|cached| cached.key == grid_key && cached.sheet_name == sh.name);
        if !grid_cache_hit {
            let addr = format!("{}{}", sheetcore::model::col_label(c), r + 1);
            let range = format!(
                "{}{}:{}{}",
                sheetcore::model::col_label(c0),
                r0 + 1,
                sheetcore::model::col_label(c1n),
                r1n + 1
            );
            let summary = format!(
                "工作表 {}，选区 {range}，{} 行 {} 列，活动单元格 {addr}",
                sh.name,
                r1n - r0 + 1,
                c1n - c0 + 1
            );
            self.caches.cf_inputs.grid_a11y_cache = Some(grid_render_cache::GridA11yCache {
                key: grid_key,
                sheet_name: sh.name.clone(),
                summary,
            });
        }
        if let Some(cached) = self.caches.cf_inputs.grid_a11y_cache.as_ref() {
            let active_descendant = egui::accesskit::NodeId::from(cell_id.value());
            let _ = ctx.accesskit_node_builder(resp.id, |node| {
                node.set_role(egui::accesskit::Role::Grid);
                node.set_label(cached.summary.as_str());
                node.set_bounds(grid_bounds);
                node.set_multiselectable();
                node.set_active_descendant(active_descendant);
            });
        }
    }

    /// UI-24.3：行号/列标发布成 RowHeader / ColumnHeader（闭包惰性构造标签，无读屏器时零堆分配）
    #[allow(dead_code)]
    pub(crate) fn publish_header_a11y(
        ctx: &egui::Context,
        id: egui::Id,
        rect: egui::Rect,
        make_label: impl FnOnce() -> String,
        column: bool,
        selected: bool,
    ) {
        let bounds = egui::accesskit::Rect {
            x0: rect.min.x as f64,
            y0: rect.min.y as f64,
            x1: rect.max.x as f64,
            y1: rect.max.y as f64,
        };
        let _ = ctx.accesskit_node_builder(id, |node| {
            node.set_role(if column {
                egui::accesskit::Role::ColumnHeader
            } else {
                egui::accesskit::Role::RowHeader
            });
            node.set_label(make_label());
            node.set_bounds(bounds);
            if selected {
                node.set_selected(true);
            }
        });
    }

    /// Cached-label variant of `publish_header_a11y` avoiding per-frame `format!`/`String` churn.
    #[inline]
    pub(crate) fn publish_header_a11y_str(
        ctx: &egui::Context,
        id: egui::Id,
        rect: egui::Rect,
        label: &str,
        column: bool,
        selected: bool,
    ) {
        let bounds = egui::accesskit::Rect {
            x0: rect.min.x as f64,
            y0: rect.min.y as f64,
            x1: rect.max.x as f64,
            y1: rect.max.y as f64,
        };
        let _ = ctx.accesskit_node_builder(id, |node| {
            node.set_role(if column {
                egui::accesskit::Role::ColumnHeader
            } else {
                egui::accesskit::Role::RowHeader
            });
            node.set_label(label);
            node.set_bounds(bounds);
            if selected {
                node.set_selected(true);
            }
        });
    }
}

#[cfg(test)]
mod m5p2c_n1001;
