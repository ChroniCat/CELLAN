use crate::{cell_name, ui_kit, SheetApp};
use eframe::egui;

struct SparkOriginal {
    gate: crate::bg_gate::CoordGate,
    displayed_source: String,
    displayed_location: String,
    terms: Vec<sheetcore::sparkline::Sparkline>,
}

/// 迷你图对话框：新建（edit 为空）或编辑已有几条
#[derive(Clone)]
pub(super) struct SparkDlg {
    pub(super) kind: sheetcore::sparkline::SparkKind,
    /// 数据范围文本（可带 `表名!`）
    pub(super) source: String,
    /// 位置范围文本
    pub(super) location: String,
    color: [u8; 3],
    markers: bool,
    pub(super) high: bool,
    low: bool,
    first: bool,
    last: bool,
    negative: bool,
    axis: bool,
    empty: sheetcore::sparkline::EmptyAs,
    /// 正在编辑的锚点（空 = 新建）
    edit: Vec<(u32, u32)>,
    original: Option<std::sync::Arc<SparkOriginal>>,
    msg: String,
}

impl Default for SparkDlg {
    fn default() -> Self {
        Self {
            kind: sheetcore::sparkline::SparkKind::Line,
            source: String::new(),
            location: String::new(),
            color: [0x37, 0x60, 0x92],
            markers: false,
            high: false,
            low: false,
            first: false,
            last: false,
            negative: false,
            axis: false,
            empty: sheetcore::sparkline::EmptyAs::Gap,
            edit: Vec::new(),
            original: None,
            msg: String::new(),
        }
    }
}

impl SheetApp {
    /// 选区里第一条迷你图（上下文页签与状态都用它；`sh.sparklines` 按 `(c, r)` 有序，二分定位 O(log S)）
    pub(super) fn spark_at_sel(&self) -> Option<&sheetcore::sparkline::Sparkline> {
        let sp = &self.wb.sheet(self.sheet_idx).sparklines;
        if sp.is_empty() {
            return None;
        }
        let (r1, c1, r2, c2) = self.sel_rect();
        if r1 == r2 && c1 == c2 {
            let idx = sp.binary_search_by_key(&(c1, r1), |s| (s.c, s.r)).ok()?;
            return sp.get(idx);
        }
        let start = sp.partition_point(|s| (s.c, s.r) < (c1, r1));
        for s in &sp[start..] {
            if s.c > c2 {
                break;
            }
            if s.r >= r1 && s.r <= r2 && s.c >= c1 {
                return Some(s);
            }
        }
        None
    }

    /// 选区里所有迷你图的锚点（排好序，编辑多条时用）
    fn spark_anchors_in_sel(&self) -> Vec<(u32, u32)> {
        let (r1, c1, r2, c2) = self.sel_rect();
        let mut v: Vec<(u32, u32)> = self
            .wb
            .sheet(self.sheet_idx)
            .sparklines
            .iter()
            .filter(|s| s.r >= r1 && s.r <= r2 && s.c >= c1 && s.c <= c2)
            .map(|s| (s.r, s.c))
            .collect();
        v.sort_unstable();
        v
    }

    /// 打开「创建迷你图」：数据默认取当前选区，位置默认选区右侧一格。
    pub(super) fn spark_open_create(&mut self, kind: sheetcore::sparkline::SparkKind) {
        let (r1, c1, r2, c2) = self.sel_rect();
        let single = r1 == r2 && c1 == c2;
        let source = if single {
            String::new()
        } else {
            format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2))
        };
        let location = if single {
            cell_name(r2, c2 + 1)
        } else {
            cell_name(r2, c2 + 1)
        };
        self.dialogs.cell_sheet.spark_dlg = Some(SparkDlg {
            kind,
            source,
            location,
            ..Default::default()
        });
    }

    /// 打开「编辑迷你图」：用选区内第一条的属性填表，多格编辑时自动合并源数据包围盒。
    pub(super) fn spark_open_edit(&mut self) {
        let Some(sp) = self.spark_at_sel().cloned() else {
            self.status = "先选中一个带迷你图的单元格".into();
            return;
        };
        let own = self.wb.sheet(self.sheet_idx).name.clone();
        let anchors = self.spark_anchors_in_sel();
        let Some(gate) = crate::bg_gate::CoordGate::sheet(self.doc_uid, &self.wb, self.sheet_idx)
        else {
            return;
        };
        let terms = self
            .wb
            .sheet(self.sheet_idx)
            .sparklines
            .iter()
            .filter(|s| anchors.binary_search(&(s.r, s.c)).is_ok())
            .cloned()
            .collect::<Vec<_>>();
        let (location, source) = if anchors.len() == 1 {
            (cell_name(sp.r, sp.c), sp.data_ref(&own))
        } else {
            let rs: Vec<u32> = anchors.iter().map(|a| a.0).collect();
            let cs: Vec<u32> = anchors.iter().map(|a| a.1).collect();
            let loc = format!(
                "{}:{}",
                cell_name(*rs.iter().min().unwrap(), *cs.iter().min().unwrap()),
                cell_name(*rs.iter().max().unwrap(), *cs.iter().max().unwrap())
            );
            let matched = &terms;
            let same_sheet = matched.iter().all(|s| s.source_sheet == sp.source_sheet);
            let src = if same_sheet && !matched.is_empty() {
                let r1 = matched.iter().map(|s| s.rect.0).min().unwrap();
                let c1 = matched.iter().map(|s| s.rect.1).min().unwrap();
                let r2 = matched.iter().map(|s| s.rect.2).max().unwrap();
                let c2 = matched.iter().map(|s| s.rect.3).max().unwrap();
                let range_str = format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2));
                match sp.source_sheet.as_deref() {
                    Some(sn) if sn != own => format!("'{sn}'!{range_str}"),
                    _ => range_str,
                }
            } else {
                sp.data_ref(&own)
            };
            (loc, src)
        };
        self.dialogs.cell_sheet.spark_dlg = Some(SparkDlg {
            kind: sp.kind,
            original: Some(std::sync::Arc::new(SparkOriginal {
                gate,
                terms,
                displayed_source: source.clone(),
                displayed_location: location.clone(),
            })),
            source,
            location,
            color: sp.color,
            markers: sp.markers,
            high: sp.high,
            low: sp.low,
            first: sp.first,
            last: sp.last,
            negative: sp.negative,
            axis: sp.axis,
            empty: sp.empty,
            edit: anchors,
            msg: String::new(),
        });
    }

    /// 对选区内所有迷你图改一处属性
    pub(super) fn spark_apply_sel<F: Fn(&mut sheetcore::sparkline::Sparkline)>(&mut self, f: F) {
        let anchors = self.spark_anchors_in_sel();
        if anchors.is_empty() {
            self.status = "先选中带迷你图的单元格".into();
            return;
        }
        let si = self.sheet_idx;
        let Some(before) = self.wb.capture_sparklines_canonical(si) else {
            return;
        };
        let mut after = before.clone();
        for sp in after.iter_mut() {
            if anchors.contains(&(sp.r, sp.c)) {
                f(sp);
            }
        }
        if self
            .commit_peer_eq_meta(
                si,
                "修改迷你图",
                sheetcore::sync::SheetMetaKind::Sparklines { before, after },
            )
            .is_ok()
        {
            self.status = format!("已修改 {} 条迷你图", anchors.len());
        }
    }

    /// 清除选区内的迷你图
    pub(super) fn spark_delete_in_sel(&mut self) {
        let anchors = self.spark_anchors_in_sel();
        if anchors.is_empty() {
            self.status = "选区内没有迷你图".into();
            return;
        }
        let si = self.sheet_idx;
        let n = anchors.len();
        let Some(before) = self.wb.capture_sparklines_canonical(si) else {
            return;
        };
        let mut after = before.clone();
        after.retain(|s| !anchors.contains(&(s.r, s.c)));
        if self
            .commit_peer_eq_meta(
                si,
                "清除迷你图",
                sheetcore::sync::SheetMetaKind::Sparklines { before, after },
            )
            .is_ok()
        {
            self.status = format!("已清除 {n} 条迷你图");
        }
    }

    /// 把对话框里的设置写进模型。返回错误文本（对话框里显示）。
    pub(super) fn spark_commit(&mut self, d: &SparkDlg) -> Result<usize, String> {
        if let Some(original) = &d.original {
            let si = self.sheet_idx;
            let selected =
                |s: &sheetcore::sparkline::Sparkline| d.edit.binary_search(&(s.r, s.c)).is_ok();
            if original.gate.matches_sheet(self.doc_uid, &self.wb) != Some(si)
                || !self
                    .wb
                    .sheet(si)
                    .sparklines
                    .iter()
                    .filter(|s| selected(s))
                    .eq(original.terms.iter())
            {
                return Err(crate::i18n::pick(
                    "选中的迷你图已更改，请重新打开设置",
                    "The selected sparklines changed. Reopen the settings.",
                )
                .into());
            }
            // The two boxes show bounding rectangles. They need not identify a mapping.
            if d.source.trim() == original.displayed_source.trim()
                && d.location.trim() == original.displayed_location.trim()
                && let Some(first) = original.terms.first()
            {
                let before = self.wb.capture_sparklines_canonical(si).unwrap_or_default();
                let mut after = before.clone();
                let mut count = 0;
                for item in after.iter_mut().filter(|s| selected(s)) {
                    if d.kind != first.kind {
                        item.kind = d.kind;
                    }
                    if d.color != first.color {
                        item.color = d.color;
                    }
                    if d.markers != first.markers {
                        item.markers = d.markers;
                    }
                    if d.high != first.high {
                        item.high = d.high;
                    }
                    if d.low != first.low {
                        item.low = d.low;
                    }
                    if d.first != first.first {
                        item.first = d.first;
                    }
                    if d.last != first.last {
                        item.last = d.last;
                    }
                    if d.negative != first.negative {
                        item.negative = d.negative;
                    }
                    if d.axis != first.axis {
                        item.axis = d.axis;
                    }
                    if d.empty != first.empty {
                        item.empty = d.empty;
                    }
                    count += 1;
                }
                if after != before {
                    self.commit_peer_eq_meta(
                        si,
                        "编辑迷你图",
                        sheetcore::sync::SheetMetaKind::Sparklines { before, after },
                    )?;
                }
                return Ok(count);
            }
        }
        let own = self.wb.sheet(self.sheet_idx).name.clone();
        let src_txt = d.source.trim();
        if src_txt.is_empty() {
            return Err("请填写数据范围，例如 A1:E1".into());
        }
        let Some((sheet_name, srect)) = sheetcore::sparkline::parse_ref(src_txt) else {
            return Err(format!("数据范围「{src_txt}」看不懂，写成 A1:E1 或 Sheet1!A1:E1"));
        };
        let src_sheet = match sheet_name {
            Some(n) if n != own => {
                if !self.wb.sheets.iter().any(|s| s.name == n) {
                    return Err(format!("没有名为「{n}」的工作表"));
                }
                Some(n)
            }
            _ => None,
        };
        let loc_txt = d.location.trim();
        if loc_txt.is_empty() {
            return Err("请填写位置范围（迷你图放在哪个单元格）".into());
        }
        let Some((loc_sheet, loc)) = sheetcore::sparkline::parse_ref(loc_txt) else {
            return Err(format!("位置范围「{loc_txt}」看不懂"));
        };
        if let Some(n) = loc_sheet {
            if n != own {
                return Err("迷你图只能放在当前工作表上".into());
            }
        }
        let loc_rows = loc.2 - loc.0 + 1;
        let loc_cols = loc.3 - loc.1 + 1;
        let n_loc = loc_rows * loc_cols;
        let src_rows = srect.2 - srect.0 + 1;
        let src_cols = srect.3 - srect.1 + 1;
        if n_loc > 4096 {
            return Err("位置范围太大（上限 4096 格）".into());
        }
        // 数据区与位置怎么一一对应：单格 → 整段；多行单列 → 逐行；单行多列 → 逐列
        let mut plan: Vec<((u32, u32), (u32, u32, u32, u32))> = Vec::new();
        if n_loc == 1 {
            plan.push(((loc.0, loc.1), srect));
        } else if loc_cols == 1 && src_rows == loc_rows {
            for i in 0..loc_rows {
                plan.push(((loc.0 + i, loc.1), (srect.0 + i, srect.1, srect.0 + i, srect.3)));
            }
        } else if loc_rows == 1 && src_cols == loc_cols {
            for j in 0..loc_cols {
                plan.push(((loc.0, loc.1 + j), (srect.0, srect.1 + j, srect.2, srect.1 + j)));
            }
        } else if d.edit.len() > 1 {
            // 多格批量编辑且各迷你图源区域无法按单一矩形 1:1 重映射时：保留各条原数据范围，批量同步类型与样式属性
            let si = self.sheet_idx;
            let before_sparks = self
                .wb
                .capture_sparklines_canonical(si)
                .unwrap_or_default();
            let mut after_sparks = before_sparks.clone();
            let mut updated = 0usize;
            for sp in after_sparks.iter_mut() {
                if d.edit.contains(&(sp.r, sp.c)) {
                    sp.kind = d.kind;
                    sp.color = d.color;
                    sp.markers = d.markers;
                    sp.high = d.high;
                    sp.low = d.low;
                    sp.first = d.first;
                    sp.last = d.last;
                    sp.negative = d.negative;
                    sp.axis = d.axis;
                    sp.empty = d.empty;
                    updated += 1;
                }
            }
            if updated > 0 {
                self.commit_peer_eq_meta(
                    si,
                    "批量修改迷你图",
                    sheetcore::sync::SheetMetaKind::Sparklines {
                        before: before_sparks,
                        after: after_sparks,
                    },
                )?;
                self.status = format!("已批量更新 {updated} 条迷你图的样式属性");
                return Ok(updated);
            }
            return Err(format!(
                "位置范围 {loc_rows} 行 × {loc_cols} 列，数据范围 {src_rows} 行 × {src_cols} 列：\
                 多格位置要和数据的行数或列数一一对应"
            ));
        } else {
            return Err(format!(
                "位置范围 {loc_rows} 行 × {loc_cols} 列，数据范围 {src_rows} 行 × {src_cols} 列：\
                 多格位置要和数据的行数或列数一一对应"
            ));
        }
        let base = sheetcore::sparkline::Sparkline {
            kind: d.kind,
            color: d.color,
            markers: d.markers,
            high: d.high,
            low: d.low,
            first: d.first,
            last: d.last,
            negative: d.negative,
            axis: d.axis,
            empty: d.empty,
            source_sheet: src_sheet,
            ..Default::default()
        };
        let si = self.sheet_idx;
        let before_sparks = self
            .wb
            .capture_sparklines_canonical(si)
            .unwrap_or_default();
        let mut after_sparks = before_sparks.clone();
        // 编辑模式先摘掉被编辑的那几条，再按新设置写回去
        if !d.edit.is_empty() {
            after_sparks.retain(|s| !d.edit.contains(&(s.r, s.c)));
        }
        let mut made = 0usize;
        for ((r, c), rect) in plan {
            after_sparks.retain(|s| !(s.r == r && s.c == c));
            after_sparks.push(sheetcore::sparkline::Sparkline {
                r,
                c,
                rect,
                ..base.clone()
            });
            made += 1;
        }
        // 同一锚点保持按行列有序，写回时同格式的自动成组
        after_sparks.sort_by_key(|s| (s.c, s.r));
        let first = after_sparks
            .iter()
            .find(|s| s.c == loc.1 && s.r >= loc.0)
            .map(|s| (s.r, s.c));
        self.commit_peer_eq_meta(
            si,
            "创建迷你图",
            sheetcore::sync::SheetMetaKind::Sparklines {
                before: before_sparks,
                after: after_sparks,
            },
        )?;
        if let Some((r, c)) = first
            && !self.sel_blocked_at(r, c)
        {
            self.sel = (r, c);
            self.sel_end = (r, c);
        }
        self.status = format!("已创建 {made} 条迷你图");
        Ok(made)
    }

    /// 「创建/编辑迷你图」对话框
    pub(super) fn spark_dialog(&mut self, ctx: &egui::Context) {
        let Some(d0) = self.dialogs.cell_sheet.spark_dlg.clone() else { return };
        let en = crate::i18n::is_en();
        let mut d = d0;
        let mut open = true;
        let mut ok = false;
        let editing = !d.edit.is_empty();
        let title = if editing {
            if en { "Edit Sparklines" } else { "编辑迷你图" }
        } else if en {
            "Create Sparklines"
        } else {
            "创建迷你图"
        };
        let pal = crate::theme::palette();
        ui_kit::window(ctx, title, if en { 490.0_f32 } else { 460.0_f32 })
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::dialog_section_title(
                        ui,
                        if en { "Data & Location" } else { "数据与位置" },
                    );
                    ui.add_space(4.0);
                    ui_kit::field(ui, if en { "Data Range" } else { "数据范围" }, |ui| {
                        let resp = ui_kit::singleline_input(
                            ui,
                            &mut d.source,
                            300.0,
                            if en {
                                "A1:E1 (or with sheet name: Sheet2!A1:E1)"
                            } else {
                                "A1:E1（可带表名：Sheet2!A1:E1）"
                            },
                        );
                        ui_kit::autofocus(ui, &resp);
                    });
                    ui_kit::field(ui, if en { "Location Range" } else { "位置范围" }, |ui| {
                        let _ = ui_kit::singleline_input(ui, &mut d.location, 300.0, "F1");
                    });
                });

                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::dialog_section_title(
                        ui,
                        if en { "Type & Color" } else { "类型与颜色" },
                    );
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let kind_items = [
                            (
                                sheetcore::sparkline::SparkKind::Line,
                                if en {
                                    "Line"
                                } else {
                                    sheetcore::sparkline::SparkKind::Line.label()
                                },
                            ),
                            (
                                sheetcore::sparkline::SparkKind::Column,
                                if en {
                                    "Column"
                                } else {
                                    sheetcore::sparkline::SparkKind::Column.label()
                                },
                            ),
                            (
                                sheetcore::sparkline::SparkKind::WinLoss,
                                if en {
                                    "Win/Loss"
                                } else {
                                    sheetcore::sparkline::SparkKind::WinLoss.label()
                                },
                            ),
                        ];
                        if let Some(k) = ui_kit::dialog_segmented_pills(ui, Some(d.kind), &kind_items) {
                            d.kind = k;
                        }
                        // 右侧缩略预览：改什么都立刻能看到
                        let (rect, _) = ui.allocate_exact_size(
                            egui::Vec2::new(150.0, 24.0),
                            egui::Sense::hover(),
                        );
                        ui.painter().rect(
                            rect,
                            4.0,
                            pal.grid_bg,
                            egui::Stroke::new(1.0_f32, pal.card_border),
                            egui::StrokeKind::Inside,
                        );
                        let mut prev = sheetcore::sparkline::Sparkline {
                            kind: d.kind,
                            color: d.color,
                            markers: d.markers,
                            high: d.high,
                            low: d.low,
                            first: d.first,
                            last: d.last,
                            negative: d.negative,
                            axis: d.axis,
                            ..Default::default()
                        };
                        prev.empty = d.empty;
                        crate::spark_view::preview(&ui.painter().clone(), rect.shrink(3.0), &prev);
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(if en { "Color" } else { "颜色" })
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                        );
                        let palette: [[u8; 3]; 8] = [
                            [0x37, 0x60, 0x92],
                            [0x00, 0x70, 0xC0],
                            [0x00, 0xB0, 0x50],
                            [0xFF, 0xC0, 0x00],
                            [0xFF, 0x00, 0x00],
                            [0x70, 0x30, 0xA0],
                            [0x59, 0x59, 0x59],
                            [0x00, 0x00, 0x00],
                        ];
                        for c in palette {
                            let (rect, resp) =
                                ui.allocate_exact_size(egui::Vec2::splat(20.0), egui::Sense::click());
                            if resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            let on = d.color == c;
                            ui.painter().rect_filled(
                                rect.shrink(2.0),
                                3.0,
                                egui::Color32::from_rgb(c[0], c[1], c[2]),
                            );
                            let stroke = if on {
                                egui::Stroke::new(2.0_f32, pal.accent)
                            } else {
                                egui::Stroke::new(1.0_f32, pal.card_border)
                            };
                            ui.painter().rect_stroke(
                                rect,
                                3.0,
                                stroke,
                                egui::StrokeKind::Inside,
                            );
                            if resp.clicked() {
                                d.color = c;
                            }
                        }
                    });
                });

                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::dialog_section_title(
                        ui,
                        if en { "Display Options" } else { "显示选项" },
                    );
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.checkbox(&mut d.markers, if en { "Markers" } else { "标记" });
                        ui.checkbox(&mut d.high, if en { "High Point" } else { "高点" });
                        ui.checkbox(&mut d.low, if en { "Low Point" } else { "低点" });
                        ui.checkbox(&mut d.first, if en { "First Point" } else { "首点" });
                        ui.checkbox(&mut d.last, if en { "Last Point" } else { "末点" });
                        ui.checkbox(&mut d.negative, if en { "Negative Points" } else { "负点" });
                        ui.checkbox(&mut d.axis, if en { "Axis" } else { "坐标轴" });
                    });
                    ui.add_space(2.0);
                    ui_kit::field(ui, if en { "Empty Cells" } else { "空单元格" }, |ui| {
                        let empty_opts = [
                            (
                                sheetcore::sparkline::EmptyAs::Gap,
                                if en { "Gaps" } else { sheetcore::sparkline::EmptyAs::Gap.label() },
                            ),
                            (
                                sheetcore::sparkline::EmptyAs::Zero,
                                if en { "Zero" } else { sheetcore::sparkline::EmptyAs::Zero.label() },
                            ),
                            (
                                sheetcore::sparkline::EmptyAs::Connect,
                                if en {
                                    "Connect data points with line"
                                } else {
                                    sheetcore::sparkline::EmptyAs::Connect.label()
                                },
                            ),
                        ];
                        let _ = ui_kit::combo_box(
                            ui,
                            "spark_empty",
                            &mut d.empty,
                            &empty_opts,
                            240.0,
                        );
                    });
                });

                if !d.msg.is_empty() {
                    egui::Frame::NONE
                        .fill(pal.err_bg)
                        .stroke(egui::Stroke::new(1.0_f32, pal.err_border()))
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                egui::RichText::new(&d.msg)
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.err_fg),
                            );
                        });
                }
                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    if en { "OK" } else { "确定" },
                    true,
                    if en { "Cancel" } else { "取消" },
                );
                if ok_clicked {
                    ok = true;
                }
                if cancel_clicked {
                    open = false;
                }
            });
        if ok {
            match self.spark_commit(&d) {
                Ok(_) => {
                    eprintln!(
                        "[spark] 已写 {} 条，dirty={}",
                        self.wb.sheet(self.sheet_idx).sparklines.len(),
                        self.wb.sheet(self.sheet_idx).sparklines_dirty
                    );
                    self.dialogs.cell_sheet.spark_dlg = None;
                }
                Err(e) => {
                    d.msg = e;
                    self.dialogs.cell_sheet.spark_dlg = Some(d);
                }
            }
        } else {
            self.dialogs.cell_sheet.spark_dlg = if open { Some(d) } else { None };
        }
    }
}
