use super::*;

impl SheetApp {
    pub(crate) fn publish_grid_a11y(&mut self, ctx: &egui::Context, resp: &egui::Response) {
        if !ui_kit::is_accesskit_active(ctx) {
            return;
        }
        let (r, c) = self.sel;
        let (r1, c1, r2, c2) = self.sel_rect();
        let (r0, r1n) = (r1.min(r2), r1.max(r2));
        let (c0, c1n) = (c1.min(c2), c1.max(c2));
        let selected = r >= r0 && r <= r1n && c >= c0 && c <= c1n;
        let bounds = egui::accesskit::Rect {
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
        let cell_key = grid_render_cache::CellA11yKey {
            sheet_id: sh.identity,
            wb_epoch,
            doc_gen,
            cells: sh.cell_version().clone(),
            merges_rev: sh.merges_revision(),
            row: r,
            col: c,
            selected,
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
            self.caches.cf_inputs.merges.ensure(sh, doc_gen, wb_epoch);
            let addr = format!("{}{}", sheetcore::model::col_label(c), r + 1);
            let mut label = addr;
            if let Some(cell) = sh.get(r, c) {
                let text = match &cell.value {
                    sheetcore::Value::Number(n) => {
                        if n.fract() == 0.0 && n.abs() < 1e15 {
                            format!("{}", *n as i64)
                        } else {
                            format!("{n}")
                        }
                    }
                    sheetcore::Value::Text(t) => t.to_string(),
                    sheetcore::Value::Bool(b) => {
                        if *b { "TRUE".into() } else { "FALSE".into() }
                    }
                    sheetcore::Value::Error(e) => format!("{e:?}"),
                    _ => String::new(),
                };
                if !text.is_empty() {
                    label.push_str("，");
                    label.push_str(&text);
                }
                if let Some(f) = &cell.formula {
                    label.push_str("，公式 ");
                    label.push_str(f);
                }
            }
            if selected {
                label.push_str("，已选中");
            }
            let mut desc = Vec::new();
            let (mut rspan, mut cspan) = (1usize, 1usize);
            if let Some((mr1, mc1, mr2, mc2)) = self.caches.cf_inputs.merges.at(r, c) {
                rspan = (mr2 - mr1 + 1) as usize;
                cspan = (mc2 - mc1 + 1) as usize;
                if rspan > 1 || cspan > 1 {
                    desc.push(format!(
                        "合并 {}{}:{}{}",
                        sheetcore::model::col_label(mc1),
                        mr1 + 1,
                        sheetcore::model::col_label(mc2),
                        mr2 + 1
                    ));
                }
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
                node.set_placeholder(cached.desc.as_str());
                node.set_bounds(bounds);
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
            let _ = ctx.accesskit_node_builder(resp.id, |node| {
                node.set_role(egui::accesskit::Role::Grid);
                node.set_label(cached.summary.as_str());
                node.set_bounds(bounds);
                node.set_multiselectable();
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
