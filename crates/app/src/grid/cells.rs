use super::*;

/// Resolve each edge before rendering so a conditional border replaces just
/// that base edge and both go through the same shared-edge deduplication.
pub(super) fn effective_borders(
    mut base: [sheetcore::style::Border; 4], overlay: Option<&sheetcore::cf::Overlay>,
) -> [sheetcore::style::Border; 4] {
    if let Some(border) = overlay.and_then(|o| o.border.as_ref()) {
        for (edge, rule) in base.iter_mut().zip(&border.sides) {
            if let Some((style,color)) = rule {
                *edge = sheetcore::style::Border {style: sheetcore::style::Border::from_ooxml_name(style),color:*color};
            }
        }
    }
    base
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::{cf::{DxfBorder, Overlay},style::Border};

    #[test]
    fn conditional_edges_replace_only_the_side_named_by_the_rule() {
        let base = [Border { style: 1, color:[20,30,40] };4];
        let overlay = Overlay {
            border:Some(DxfBorder { sides:[None,Some(("double".into(),[200,1,2])),None,Some(("none".into(),[0;3]))] }),
            ..Default::default()
        };
        let edges = effective_borders(base,Some(&overlay));
        assert_eq!((edges[0],edges[2]),(base[0],base[2]));
        assert_eq!(edges[1],Border { style:Border::from_ooxml_name("double"),color:[200,1,2] });
        assert_eq!(edges[3].style,0);
        assert_eq!(effective_borders(base,None),base);
    }
}

impl SheetApp {
    pub(crate) fn paint_cell(
        &self,
        painter: &egui::Painter,
        rect: Rect,
        r: u32,
        c: u32,
        note: Option<&sheetcore::notes::Note>,
        ov: Option<&sheetcore::cf::Overlay>,
        dumping: bool,
        dump: &mut Vec<String>,
    ) {

        let pal = self.effective_grid_palette();
        let sh = self.wb.sheet(self.sheet_idx);
        let sid = sh.style_of(r, c);
        let base_st = self.wb.styles.for_display(sid);
        let live_preview = crate::wps_menus::active_live_style_preview(painter.ctx());
        let preview_ov = live_preview.as_ref().and_then(|lp| {
            let preview_rects = self.sel_rects();
            let preview_table_rect = lp
                .table_style_name
                .as_ref()
                .map(|_| super::retained::compute_preview_table_rect(painter.ctx(), sh, self.sel_rect(), self.sel));
            super::retained::apply_live_preview_to_cell(
                base_st,
                lp,
                &preview_rects,
                preview_table_rect,
                r,
                c,
                pal,
            )
        });
        let st = preview_ov
            .as_ref()
            .map_or(base_st, |p| &p.style);
        // 表格样式：标题行、汇总行与隔行条纹按当前主题适配（直接借用，避免逐格克隆 Table）
        let table = sh
            .tables
            .iter()
            .find(|t| r >= t.range.0 && r <= t.range.2 && c >= t.range.1 && c <= t.range.3);
        let table_vis = if let Some(p) = &preview_ov
            && let (Some(th), Some(tf)) = (p.table_header, p.table_fill)
        {
            super::retained::TableCellStyle {
                is_header: th,
                is_total: p.table_total.unwrap_or(false),
                fill: tf,
                borders: [None; 4],
            }
        } else {
            super::retained::resolve_table_cell_style(table, r, st.fill.is_some(), pal)
        };
        let table_header = table_vis.is_header;
        let table_total = table_vis.is_total;
        let table_fill = table_vis.fill;
        let pivot_model = if self.wb.pivots.is_empty() {
            None
        } else {
            self.wb
                .pivots
                .iter()
                .find(|p| p.target_sheet == self.sheet_idx && p.last_meta.contains(r, c))
        };
        let pivot_vis = pivot_model.and_then(|p| p.render_cell_style(r, c));
        let mut effective_bg: Option<Color32> = None;
        let mut pivot_bg_adapted = false;
        let mut cell_bg_adapted = false;
        // 选中不再用整格浅蓝填充（会和真实底色混淆），改成外描边，见选区绘制
        if let Some(tf) = table_fill {
            painter.rect_filled(rect, 0.0, tf);
            effective_bg = Some(tf);
        } else if st.fill.is_none()
            && ov.and_then(|o| o.fill).is_none()
            && let Some(pfill) = pivot_vis.and_then(|pv| pv.fill)
        {
            let col = if let Some(pm) = pivot_model {
                let (c_mapped, adapted) =
                    super::retained::theme_pivot_fill(pm, r, c, pfill, true, pal);
                pivot_bg_adapted = adapted;
                c_mapped
            } else {
                Color32::from_rgb(pfill[0], pfill[1], pfill[2])
            };
            painter.rect_filled(rect, 0.0, col);
            effective_bg = Some(col);
            if dumping {
                dump.push(format!("pivot-fill ({},{}) rect=({:.0},{:.0},{:.0},{:.0}) rgb={:?}", r, c, rect.min.x, rect.min.y, rect.max.x, rect.max.y, pfill));
            }
        }
        let eff_pattern = if preview_ov.as_ref().is_some_and(|p| p.clear_pattern) {
            None
        } else {
            self.wb.styles.display_pattern_of(sid)
        };
        let non_solid_pat = eff_pattern
            .as_deref()
            .filter(|p| !p.kind.is_empty() && p.kind != "solid" && p.kind != "none");
        let cell_bg = if let Some(p) = non_solid_pat { p.bg } else { st.fill };
        if let Some(fill) = cell_bg {
            let col = if let Some(pm) = pivot_model {
                let (c_mapped, adapted) =
                    super::retained::theme_pivot_fill(pm, r, c, fill, false, pal);
                pivot_bg_adapted = adapted;
                adapted.then_some(c_mapped)
            } else {
                None
            };
            let col = col.unwrap_or_else(|| {
                if non_solid_pat.is_some() {
                    return Color32::from_rgb(fill[0], fill[1], fill[2]);
                }
                let (muted, adapted) = super::retained::theme_cell_fill(fill, pal);
                cell_bg_adapted = adapted;
                muted
            });
            painter.rect_filled(rect, 0.0, col);
            effective_bg = Some(col);
            if dumping {
                dump.push(format!("fill ({},{}) rect=({:.0},{:.0},{:.0},{:.0}) rgb={:?}", r, c, rect.min.x, rect.min.y, rect.max.x, rect.max.y, fill));
            }
        }
        if let Some(pat) = non_solid_pat {
            let mut pat_mesh = egui::Mesh::default();
            Self::append_pattern_to_mesh(&mut pat_mesh, rect, pat, painter.clip_rect());
            if !pat_mesh.is_empty() {
                painter.add(egui::Shape::mesh(pat_mesh));
            }
        }
        if let Some(ov) = ov {
            if let Some(f) = ov.fill {
                let col = Color32::from_rgb(f[0], f[1], f[2]);
                cell_bg_adapted = false;
                painter.rect_filled(rect, 0.0, col);
                effective_bg = Some(col);
                if dumping {
                    dump.push(format!("cf-fill ({},{}) rgb={:?}", r, c, f));
                }
            }
            if dumping && let Some(border) = &ov.border {
                for (side, rule) in border.sides.iter().enumerate() {
                    if let Some((style,color)) = rule {
                        dump.push(format!("cf-border ({r},{c}) side={side} style={style} rgb={color:?}"));
                    }
                }
            }
            let bar_eff = ov.bar_ext.or_else(|| {
                ov.bar.map(|(t, color)| sheetcore::cf::BarOverlay {
                    start: 0.0,
                    end: t.clamp(0.0, 1.0),
                    axis: None,
                    color,
                    is_neg: false,
                    show_value: true,
                })
            });
            if let Some(bar) = bar_eff {
                let mut bar_mesh = egui::Mesh::default();
                let painted_w =
                    super::retained::append_cf_data_bar_to_mesh(&mut bar_mesh, rect, bar, pal);
                if !bar_mesh.is_empty() {
                    painter.add(egui::Shape::mesh(bar_mesh));
                }
                if dumping && let Some(w) = painted_w {
                    dump.push(format!("cf-bar ({},{}) w={:.0} rgb={:?}", r, c, w, bar.color));
                }
            }
        }
        if let Some(d) = &st.diagonal {
            let color = border_lines::resolve_border_color_for_theme(d.color, pal);
            let kind = sheetcore::style::Border::from_ooxml_name(&d.style);
            if d.up { border_lines::paint(painter, rect.left_bottom(), rect.right_top(), kind, color, 1.0); }
            if d.down { border_lines::paint(painter, rect.left_top(), rect.right_bottom(), kind, color, 1.0); }
        }
        if let Some(cell) = self.wb.sheet(self.sheet_idx).get(r, c) {
            // UI-14.3：常规格式按当前列宽、缩放与字号估算字符上限（放不下时在排版后自动收起小数或切科学计数）
            let zoom_scale = self.doc.view.zoom * self.interaction.paint_scale;
            let cap = Self::estimate_general_fit_cap(rect.width(), zoom_scale, st.size);
            let format = ov.and_then(|o| o.number_format(&self.wb.sheet(self.sheet_idx).cf))
                .unwrap_or(&st.format);
            let hide_for_icon = ov
                .and_then(|o| o.icon.as_ref())
                .is_some_and(|m| !m.show_value)
                || ov
                    .and_then(|o| o.bar_ext)
                    .is_some_and(|b| !b.show_value);
            let formula_hidden = self.wb.sheet(self.sheet_idx).protection.is_some() && st.hidden;
            let showing_formula = self.doc.view.show_formulas && !formula_hidden && cell.formula.is_some();
            let mut txt = if hide_for_icon {
                String::new()
            } else if showing_formula {
                match &cell.formula {
                    Some(f) => {
                        if f.starts_with('=') {
                            f.to_string()
                        } else {
                            format!("={f}")
                        }
                    }
                    None => sheetcore::style::format_value_in_fit(
                        self.wb.date_system,
                        &cell.value,
                        format,
                        cap,
                    ),
                }
            } else {
                sheetcore::style::format_value_in_fit(
                    self.wb.date_system,
                    &cell.value,
                    format,
                    cap,
                )
            };
            sheetcore::display::normalize_cell_line_breaks(&mut txt, st.wrap);
            if !txt.is_empty() {
                let cf_bold = ov.map(|o| o.bold).unwrap_or(false);
                let cf_italic = ov.is_some_and(|o| o.italic);
                let fmt_color = sheetcore::style::format_color(&cell.value, format);
                let mut base_color = ov.and_then(|o| o.color).or(fmt_color).unwrap_or(st.color);
                let mut explicit_color = ov.and_then(|o| o.color).is_some()
                    || fmt_color.is_some()
                    || st.color != [0, 0, 0];
                if table_header && ov.is_none() {
                    if effective_bg.is_none_or(|bg| super::retained::relative_luminance(bg) < 0.35) {
                        base_color = [255, 255, 255];
                    } else {
                        base_color = [20, 24, 31];
                    }
                    explicit_color = true;
                } else if ov.and_then(|o| o.color).is_none()
                    && fmt_color.is_none()
                    && st.fill.is_none()
                    && st.color == [0, 0, 0]
                    && let Some(pfg) = pivot_vis.and_then(|pv| pv.fg)
                {
                    base_color = pfg;
                    explicit_color = true;
                }
                // 条件格式里指定的字体优先，其次单元格样式；未知字体回退默认
                let font_name = ov.and_then(|o| o.font.as_deref()).unwrap_or(st.font.as_str());
                let bold = st.bold
                    || cf_bold
                    || table_header
                    || table_total
                    || pivot_vis.is_some_and(|pv| pv.bold);
                let italic = st.italic || ov.is_some_and(|o| o.italic);
                // 样式里的 size 是磅值（Excel 的 11 磅 ≈ 14.7px），画到屏幕上要换算
                let fs = (st.size * 4.0 / 3.0 * self.interaction.paint_scale * self.doc.view.zoom).max(5.0);
                let font = cell_display_font(
                    painter.ctx(), font_name, fs, bold, self.app.prefs.tabular_nums, showing_formula, &txt,
                );
                let is_link = sheetcore::hyperlinks::lookup_with_hint(
                    &sh.hyperlinks,
                    r,
                    c,
                    self.has_spanned_hyperlinks(),
                )
                .is_some();
                let is_cf_fill_only = ov.and_then(|o| o.fill).is_some() && ov.and_then(|o| o.color).is_none();
                let mut color = super::retained::resolve_cell_text_color(
                    base_color,
                    is_link,
                    explicit_color,
                    is_cf_fill_only,
                    effective_bg,
                    pal,
                );
                if pivot_bg_adapted
                    && ov.and_then(|o| o.color).is_none()
                    && fmt_color.is_none()
                    && let Some(bg) = effective_bg
                    && theme::contrast_ratio(color, bg) < 5.5
                {
                    color = if pal.theme == theme::AppTheme::HighContrast {
                        pal.text
                    } else {
                        pal.default_cell_text
                    };
                }
                if cell_bg_adapted && let Some(bg) = effective_bg {
                    color = super::retained::lift_text_on_dark(color, bg);
                }
                if st.underline && st.accounting_underline {
                    for line in accounting_underlines(rect, st.double_underline, color) {
                        painter.add(line);
                    }
                }
                let align = cell_text_align(st.halign, &cell.value);
                let pane_clip = if dumping { Rect::EVERYTHING } else { painter.clip_rect() };
                let insets = CellTextInsets::new_scaled(
                    st,
                    has_filter_button_at(sh, &self.caches.cf_inputs.merges, r, c),
                    ov.and_then(|o| o.icon.as_ref()).is_some(),
                    self.doc.view.zoom * self.interaction.paint_scale,
                );
                let CellTextInsets { icon_shift, right_pad, indent_px } = insets;
                let usable_left = rect.min.x + insets.left();
                let usable_right = (rect.max.x - right_pad).max(usable_left);
                let center_x = if icon_shift > 0.0 || right_pad > 6.0 {
                    (usable_left + usable_right) * 0.5
                } else {
                    rect.center().x
                };
                let text_cell_rect = if icon_shift > 0.0 {
                    Rect::from_min_max(
                        egui::pos2((rect.min.x + 18.0).min(rect.max.x), rect.min.y),
                        rect.max,
                    )
                } else {
                    rect
                };
                let tx = match align {
                    Align2::CENTER_CENTER => center_x,
                    Align2::RIGHT_CENTER => rect.min.x + insets.right_edge(rect.width()),
                    // Excel 的缩进 1 级约 3 个字符宽，按字号折算成像素
                    _ => usable_left + indent_px,
                };
                let ty = if st.valign == 1 {
                    rect.min.y + 4.0
                } else if st.valign == 3 {
                    rect.max.y - 4.0
                } else {
                    rect.center().y
                };
                if dumping {
                    // 同一个字符串在不同 family 下的排版宽度不同：这是「真的换了字体数据，
                    // 不只是换了个标签」的直接证据
                    let w = painter
                        .layout_no_wrap(txt.clone(), font.clone(), color)
                        .size()
                        .x;
                    let fam_dbg = if font.family == system_fonts::tabular_bold_family() {
                        system_fonts::CELL_TABULAR_BOLD_FAMILY.to_string()
                    } else if font.family == system_fonts::tabular_family() {
                        system_fonts::CELL_TABULAR_FAMILY.to_string()
                    } else if bold && system_fonts::is_bold_loaded(font_name) {
                        system_fonts::bold_family_key(font_name)
                    } else {
                        sheetcore::style::font_class(font_name).key().to_string()
                    };
                    dump.push(format!(
                        "text ({},{}) {:?} at=({:.0},{:.0}) rgb={:?} size={:.1} bold={} font={:?} family={} w={:.1}",
                        r,
                        c,
                        txt,
                        tx,
                        ty,
                        base_color,
                        st.size,
                        st.bold,
                        font_name,
                        fam_dbg,
                        w
                    ));
                }
                // 多行/自动换行要按单元格宽度排版并裁到格子里，
                // 否则长地址会溢出到右边的发票号上（Excel 会裁掉）。
                let is_num_display = matches!(cell.value, Value::Number(_)) && !showing_formula;
                let multiline = st.wrap && (!is_num_display || txt.contains('\n'));
                if dumping {
                    dump.push(format!("branch ({},{}) ml={} wrap={}", r, c, multiline, st.wrap));
                }
                let rich_runs = self
                    .wb
                    .sheet(self.sheet_idx)
                    .rich
                    .get(&(r, c));
                let pill_dv = if !showing_formula
                    && !st.vertical_text
                    && st.rotation == 0
                    && rich_runs.is_none()
                    && !sh.dv.is_empty()
                {
                    self.dv_find_cached(sh, r, c)
                        .filter(|d| d.kind == sheetcore::dv::DvKind::List && d.pill_style)
                } else {
                    None
                };
                if let Some(dv) = pill_dv {
                    let pills = crate::option_pills::layout_cell_pills(
                        painter,
                        dv,
                        &txt,
                        rect.width(),
                        rect.height(),
                        insets.left() + indent_px,
                        right_pad,
                        fs,
                        st.halign,
                        st.valign,
                        st.wrap,
                        pal,
                    );
                    if !pills.is_empty() {
                        if dumping {
                            dump.push(format!("pills ({},{}) count={}", r, c, pills.len()));
                        }
                        crate::option_pills::paint_prepared_pills(
                            painter,
                            rect.min,
                            text_cell_rect.intersect(painter.clip_rect()),
                            &pills,
                        );
                    }
                } else if let Some(runs) = rich_runs.filter(|_| !st.vertical_text && st.rotation == 0 && !showing_formula) {
                    let max_w = (rect.width() - insets.horizontal()).max(8.0);
                    let job_halign = match align {
                        Align2::CENTER_CENTER => egui::Align::Center,
                        Align2::RIGHT_CENTER => egui::Align::Max,
                        _ => egui::Align::Min,
                    };
                    let mut job = egui::text::LayoutJob::default();
                    job.halign = job_halign;
                    job.wrap.max_width = if multiline { max_w } else { f32::INFINITY };
                    for run in runs {
                        let plain = run.is_plain();
                        let eff_va = if plain { st.vert_align } else { run.vert_align };
                        let base_rsz = (run.size.unwrap_or(st.size) * 4.0 / 3.0
                            * self.interaction.paint_scale
                            * self.doc.view.zoom)
                            .max(5.0);
                        let rsz = if eff_va != 0 {
                            (base_rsz * 0.70).max(5.0)
                        } else {
                            base_rsz
                        };
                        let run_name = run.font.as_deref().filter(|f| !f.is_empty()).unwrap_or(font_name);
                        let rb = (if plain { st.bold } else { run.bold })
                            || cf_bold
                            || table_header
                            || table_total
                            || pivot_vis.is_some_and(|pv| pv.bold);
                        let ri = (if plain { st.italic } else { run.italic }) || cf_italic;
                        let ru = if plain {
                            st.underline && !st.accounting_underline
                        } else {
                            run.underline
                        };
                        let rstrike = if plain {
                            st.strikethrough
                        } else {
                            run.strikethrough
                        };
                        let (rfam, rfsz, _) = if rb {
                            bold_font(run_name, rsz)
                        } else {
                            (cell_family(run_name), rsz, false)
                        };
                        let rc_col = run
                            .color
                            .map(|c| {
                                let col = super::retained::resolve_cell_text_color(
                                    c,
                                    false,
                                    c != [0, 0, 0],
                                    false,
                                    effective_bg,
                                    pal,
                                );
                                match effective_bg {
                                    Some(bg) if cell_bg_adapted => super::retained::lift_text_on_dark(col, bg),
                                    _ => col,
                                }
                            })
                            .unwrap_or(color);
                        job.append(
                            &run.text,
                            0.0,
                            egui::TextFormat {
                                font_id: FontId::new(rfsz, rfam),
                                color: rc_col,
                                italics: ri,
                                underline: if ru {
                                    Stroke::new(1.0_f32, rc_col)
                                } else {
                                    Stroke::NONE
                                },
                                strikethrough: if rstrike {
                                    Stroke::new(1.0_f32, rc_col)
                                } else {
                                    Stroke::NONE
                                },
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
                    let galley = painter.layout_job(job);
                    let gh = galley.size().y;
                    let grect = galley.rect;
                    let x = match align {
                        Align2::CENTER_CENTER => {
                            let raw = center_x - (grect.min.x + grect.width() * 0.5);
                            if icon_shift > 0.0 { raw.max(usable_left - grect.min.x) } else { raw }
                        }
                        Align2::RIGHT_CENTER => rect.min.x + insets.right_edge(rect.width()) - grect.max.x,
                        _ => usable_left + indent_px - grect.min.x,
                    };
                    let y = if st.valign == 1 {
                        rect.min.y + 3.0
                    } else if st.valign == 3 {
                        let base = rect.max.y - 3.0 - gh;
                        if multiline { base.max(rect.min.y + 2.0) } else { base }
                    } else {
                        let base = rect.center().y - gh * 0.5;
                        if multiline { base.max(rect.min.y + 2.0) } else { base }
                    };
                    let mut spill = if !multiline && self.app.text_spill {
                        self.spill_clip_indexed(r, c, rect, align, &self.caches.paint_merges, pane_clip)
                    } else {
                        text_cell_rect
                    };
                    if icon_shift > 0.0 {
                        spill.min.x = spill.min.x.max(text_cell_rect.min.x);
                    }
                    let clipped = painter.with_clip_rect(spill.intersect(painter.clip_rect()));
                    if dumping {
                        dump.push(format!(
                            "textclip ({},{}) [{:.0},{:.0}] cell=[{:.0},{:.0}] rich",
                            r, c, spill.min.x, spill.max.x, rect.min.x, rect.max.x
                        ));
                    }
                    clipped.galley(egui::pos2(x, y), galley, color);
                } else if multiline && !st.vertical_text && st.rotation == 0 {
                    let max_w = (rect.width() - insets.horizontal()).max(8.0);
                    let job_halign = match align {
                        Align2::CENTER_CENTER => egui::Align::Center,
                        Align2::RIGHT_CENTER => egui::Align::Max,
                        _ => egui::Align::Min,
                    };
                    let has_underline = st.underline && !st.accounting_underline;
                    let galley = grid_render_cache::layout_cell_galley_decorated(
                        painter,
                        txt.clone(),
                        font.clone(),
                        color,
                        italic,
                        st.vert_align,
                        Some(max_w),
                        job_halign,
                        has_underline,
                        st.strikethrough,
                    );
                    let h = galley.size().y;
                    let grect = galley.rect;
                    let top = if st.valign == 1 {
                        rect.min.y + 3.0
                    } else if st.valign == 3 {
                        (rect.max.y - 3.0 - h).max(rect.min.y + 2.0)
                    } else {
                        (rect.center().y - h / 2.0).max(rect.min.y + 2.0)
                    };
                    let x = match align {
                        Align2::CENTER_CENTER => {
                            let raw = center_x - (grect.min.x + grect.width() * 0.5);
                            if icon_shift > 0.0 { raw.max(usable_left - grect.min.x) } else { raw }
                        }
                        Align2::RIGHT_CENTER => rect.min.x + insets.right_edge(rect.width()) - grect.max.x,
                        _ => usable_left + indent_px - grect.min.x,
                    };
                    let fits = !dumping
                        && !(has_underline && st.double_underline)
                        && text_cell_rect
                            .shrink(1.0)
                            .contains_rect(galley.mesh_bounds.translate(egui::vec2(x, top)));
                    let clip = if fits { painter.clip_rect() } else { text_cell_rect.intersect(painter.clip_rect()) };
                    let clipped = painter.with_clip_rect(clip);
                    clipped.galley(egui::pos2(x, top), galley.clone(), color);
                    if has_underline && st.double_underline {
                        for row in &galley.rows {
                            if row.glyphs.is_empty() {
                                continue;
                            }
                            let uy2 = top + row.rect.max.y + 1.5;
                            clipped.line_segment(
                                [egui::pos2(x + row.rect.min.x, uy2), egui::pos2(x + row.rect.max.x, uy2)],
                                Stroke::new(1.0_f32, color),
                            );
                        }
                    }
                } else {
                    // 缩小字体填充（shrink_to_fit）与窄列数值 ### 提示
                    let mut eff_font = font.clone();
                    let layout = |text, font| Self::layout_cell_galley(
                        painter, text, font, color, italic, st.vert_align, None, egui::Align::Min,
                    );
                    let mut g = layout(txt.clone(), eff_font.clone());
                    if st.shrink_to_fit && !st.vertical_text && st.rotation == 0 && rect.width() > 8.0 {
                        let avail_w = if icon_shift > 0.0 || right_pad > 6.0 {
                            (rect.width() - insets.horizontal()).max(4.0)
                        } else {
                            (rect.width() - 8.0).max(4.0)
                        };
                        if g.size().x > avail_w && g.size().x > 1.0 {
                            eff_font.size = (eff_font.size * avail_w / g.size().x).max(5.0);
                            g = layout(txt.clone(), eff_font.clone());
                        }
                    }
                    let mut numeric_overflowed = false;
                    if is_num_display && !st.vertical_text && st.rotation == 0 && st.halign != 4 {
                        let available = insets.numeric_available(rect.width());
                        if g.size().x > available {
                            Self::fit_general_number_galley(
                                painter,
                                self.wb.date_system,
                                &cell.value,
                                format,
                                cap,
                                available,
                                &eff_font,
                                color,
                                italic,
                                st.vert_align,
                                &mut txt,
                                &mut g,
                            );
                        }
                        if g.size().x > available {
                            g = Self::overflow_hashes(
                                painter, available, eff_font.clone(), color, italic, st.vert_align,
                            );
                            numeric_overflowed = true;
                        }
                    }
                    let w = g.size().x;
                    // 跨列居中 (halign == 4)：仅跨越右侧同为跨列居中且为空的邻列（不吞并常规对齐空白格）
                    let span_rect = if st.halign == 4 {
                        let sh = self.wb.sheet(self.sheet_idx);
                        let mut end_x = rect.max.x;
                        let col_limit = 16_383;
                        for nc in (c + 1)..=col_limit {
                            let blank = sh.get(r, nc).is_none_or(|x| x.is_blank());
                            let nst = self.wb.styles.get(sh.style_of(r, nc));
                            if blank && nst.halign == 4 {
                                if !sh.hidden_cols.contains(&nc) {
                                    end_x += sh.cols.size(nc) * self.doc.view.zoom * self.interaction.paint_scale;
                                }
                            } else {
                                break;
                            }
                        }
                        Rect::from_min_max(rect.min, egui::pos2(end_x, rect.max.y))
                    } else {
                        rect
                    };
                    let x0 = if st.halign == 4 {
                        span_rect.center().x - w / 2.0
                    } else {
                        match align {
                            Align2::CENTER_CENTER => {
                                let raw = center_x - w / 2.0;
                                if icon_shift > 0.0 { raw.max(usable_left) } else { raw }
                            }
                            Align2::RIGHT_CENTER => {
                                let raw = rect.min.x + insets.right_edge(rect.width()) - w;
                                if numeric_overflowed {
                                    raw.max(rect.min.x + icon_shift)
                                } else {
                                    raw
                                }
                            }
                            _ => tx,
                        }
                    };
                    let gh = g.size().y;
                    let vpad = ((rect.height() - gh) * 0.5).clamp(1.0, 4.0);
                    let y0 = if st.valign == 1 {
                        rect.min.y + vpad
                    } else if st.valign == 3 {
                        rect.max.y - vpad - gh
                    } else {
                        rect.center().y - gh / 2.0
                    };
                    // An untransformed galley whose glyphs fit needs neither a neighbour
                    // search nor its own scissor. Keep decorations and special alignment
                    // on the original clipped path.
                    let fits = !st.vertical_text && st.rotation == 0 && st.halign < 4
                        && !st.underline && !st.strikethrough && !is_link
                        && text_cell_rect.shrink(1.0).contains_rect(g.mesh_bounds.translate(egui::vec2(x0, y0)));
                    let mut clip = if fits && !dumping {
                        painter.clip_rect()
                    } else if st.halign == 4 {
                        span_rect
                    } else if self.app.text_spill && !is_num_display {
                        self.spill_clip_indexed(r, c, rect, align, &self.caches.paint_merges, pane_clip)
                    } else {
                        text_cell_rect
                    };
                    if icon_shift > 0.0 && !(fits && !dumping) {
                        clip.min.x = clip.min.x.max(text_cell_rect.min.x);
                    }
                    if dumping {
                        dump.push(format!(
                            "textclip ({},{}) [{:.0},{:.0}] cell=[{:.0},{:.0}]",
                            r, c, clip.min.x, clip.max.x, rect.min.x, rect.max.x
                        ));
                    }
                    let clipped = painter.with_clip_rect(clip.intersect(painter.clip_rect()));
                    let mut dec_x0 = x0;
                    let mut dec_w = w;
                    if st.vertical_text {
                        // 竖排：每个字符正立，从上往下排，整体在格内水平居中
                        let chs: Vec<char> = txt.chars().collect();
                        let line_h = eff_font.size * 1.35;
                        let total = line_h * chs.len() as f32;
                        let mut yy = (rect.center().y - total / 2.0).max(rect.min.y + 1.0);
                        for ch in chs {
                            let cg = layout(ch.to_string(), eff_font.clone());
                            let xx = rect.center().x - cg.size().x / 2.0;
                            clipped.galley(egui::pos2(xx, yy), cg, color);
                            yy += line_h;
                        }
                    } else if st.rotation != 0 {
                        // 文字旋转：TextShape 的 angle 绕原点转，所以把原点放在
                        // 「单元格中心减去旋转后的半尺寸」处，文字中心才落在格心
                        let angle = -(st.rotation as f32).to_radians();
                        let (sa, ca) = angle.sin_cos();
                        let hx = w * 0.5;
                        let hy = gh * 0.5;
                        let ctr = rect.center();
                        let px = ctr.x - (hx * ca - hy * sa);
                        let py = ctr.y - (hx * sa + hy * ca);
                        clipped.add(egui::Shape::Text(
                            egui::epaint::TextShape::new(egui::pos2(px, py), g.clone(), color)
                                .with_angle(angle),
                        ));
                    } else if st.halign == 5 && g.job.text.chars().nth(1).is_some() && w < (rect.width() - 6.0 - right_pad - icon_shift) {
                        // 分散对齐：将字符按等距分布铺满单元格宽度
                        let chs: Vec<char> = g.job.text.chars().collect();
                        let cg_list: Vec<_> = chs
                            .iter()
                            .map(|ch| layout(ch.to_string(), eff_font.clone()))
                            .collect();
                        let sum_w: f32 = cg_list.iter().map(|gg| gg.size().x).sum();
                        let gap = ((rect.width() - 6.0 - right_pad - icon_shift - sum_w) / (chs.len() - 1) as f32).max(0.0);
                        let mut dx = usable_left;
                        let mut last_end = usable_left;
                        for cg in cg_list {
                            let cw_g = cg.size().x;
                            clipped.galley(egui::pos2(dx, y0), cg, color);
                            last_end = dx + cw_g;
                            dx += cw_g + gap;
                        }
                        dec_x0 = usable_left;
                        dec_w = (last_end - usable_left).max(0.0);
                    } else {
                        clipped.galley(egui::pos2(x0, y0), g.clone(), color);
                    }
                    if st.underline && !st.accounting_underline && st.rotation == 0 {
                        let uy = y0 + gh - 1.0;
                        clipped.line_segment(
                            [egui::pos2(dec_x0, uy), egui::pos2(dec_x0 + dec_w, uy)],
                            Stroke::new(1.0_f32, color),
                        );
                        if st.double_underline {
                            let uy2 = uy + 2.0;
                            clipped.line_segment(
                                [egui::pos2(dec_x0, uy2), egui::pos2(dec_x0 + dec_w, uy2)],
                                Stroke::new(1.0_f32, color),
                            );
                        }
                    }
                    if st.strikethrough && st.rotation == 0 {
                        let sy = y0 + gh * 0.52;
                        clipped.line_segment(
                            [egui::pos2(dec_x0, sy), egui::pos2(dec_x0 + dec_w, sy)],
                            Stroke::new(1.0_f32, color),
                        );
                    }
                    if is_link {
                        // Excel 的超链接是主题蓝色 + 下划线（直接复用前面算好的 `g`，消除重复 `layout_no_wrap`）
                        let uy = y0 + gh - 2.0;
                        painter
                            .with_clip_rect(text_cell_rect.intersect(painter.clip_rect()))
                            .line_segment(
                                [egui::pos2(dec_x0, uy), egui::pos2(dec_x0 + dec_w, uy)],
                                Stroke::new(1.0_f32, color),
                            );
                    }
                }
            }
        }
        // 迷你图：画在文字之上、边框与锁标记之下
        let sparks = &self.wb.sheet(self.sheet_idx).sparklines;
        if !sparks.is_empty() {
            if let Some(si) = sparks.iter().position(|s| (s.r, s.c) == (r, c)) {
                let sp = &sparks[si];
                let vals = spark_view::values(&self.wb, self.sheet_idx, sp);
                spark_view::draw_with_palette(painter, rect, sp, &vals, pal);
                if dumping {
                    dump.push(format!(
                        "sparkline ({},{}) {:?} 点={} 颜色={:?}",
                        r,
                        c,
                        sp.kind,
                        vals.len(),
                        sp.color
                    ));
                }
            }
        }
        // 别人正在编辑：暖琥珀禁用底纹 + 斜纹锁定纹理 + 醒目边框（明确传达「已禁用不可改」）
        if let Some(site) = self.net.as_ref().map(|n| n.site) {
            if self.doc.collab.locks.is_locked_by_other(self.sheet_idx, r, c, site) {
                let wf = pal.canvas_ui_palette().warn_fg;
                painter.rect_filled(
                    rect.shrink(0.5),
                    0.0,
                    egui::Color32::from_rgba_unmultiplied(wf.r(), wf.g(), wf.b(), 34),
                );
                // 轻柔斜纹底影，不遮挡数值阅读，同时一眼区分禁用锁定态
                let inner = rect.shrink(1.5);
                if inner.width() > 4.0 && inner.height() > 4.0 {
                    let stripe_p = painter.with_clip_rect(inner.intersect(painter.clip_rect()));
                    let st = egui::Stroke::new(
                        1.0_f32,
                        egui::Color32::from_rgba_unmultiplied(wf.r(), wf.g(), wf.b(), 44),
                    );
                    let h = inner.height();
                    let mut x0 = inner.left() - h;
                    while x0 < inner.right() {
                        stripe_p.line_segment(
                            [egui::pos2(x0, inner.bottom()), egui::pos2(x0 + h, inner.top())],
                            st,
                        );
                        x0 += 9.0;
                    }
                }
                painter.rect_stroke(
                    rect,
                    0.0,
                    egui::Stroke::new(1.8_f32, wf),
                    egui::StrokeKind::Inside,
                );
                if dumping {
                    dump.push(format!(
                        "locked ({r},{c}) by={:?}",
                        self.doc.collab.locks.holder(self.sheet_idx, r, c).map(|h| h.name.clone())
                    ));
                }
            }
        }
        // 自己持有的编辑租约也要能在 dump 里看到：单机自检无法制造「别人锁住」，但
        // 「这一格被租约占着」是可核查状态，别拿单元格文字冒充锁标记。
        if dumping {
            if let Some((ls, lr, lc)) = self.doc.collab.my_lock {
                if ls == self.sheet_idx && lr == r && lc == c {
                    dump.push(format!("lock ({r},{c}) mine=true ttl_ms={}", self.doc.collab.locks.ttl_ms));
                }
            }
        }
        if let Some(ov) = ov {
            if let Some(mark) = &ov.icon {
                icons::draw_icon(painter, rect, mark);
                if dumping {
                    dump.push(format!("icon ({},{}) {:?} idx={}/{}", r, c, mark.style, mark.idx, mark.levels));
                }
            }
        }
        if let Some(n) = note {
            let (rx, ry) = (rect.right(), rect.top());
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(rx - 7.0, ry),
                    egui::pos2(rx, ry),
                    egui::pos2(rx, ry + 7.0),
                ],
                super::retained::note_triangle_color(pal),
                egui::Stroke::NONE,
            ));
            if dumping {
                dump.push(format!("note ({},{}) 作者={} 文字={:?}", r, c, n.author, n.text));
            }
        }
        let mut base_bd = st.border;
        for (edge, tb) in base_bd.iter_mut().zip(table_vis.borders) {
            if edge.style == 0
                && let Some(b) = tb
            {
                *edge = b;
            }
        }
        if let Some(pv) = pivot_vis {
            for (edge, pb) in base_bd.iter_mut().zip(pv.borders) {
                if edge.style == 0
                    && let Some(b) = pb
                {
                    *edge = b;
                }
            }
        }
        let bd = effective_borders(base_bd, ov);
        if bd[0].style != 0 || bd[1].style != 0 || bd[2].style != 0 || bd[3].style != 0 {
            let (l, t, rr, bb) = (rect.left(), rect.top(), rect.right(), rect.bottom());
            if dumping {
                dump.push(format!("border ({},{}) rect=({:.0},{:.0},{:.0},{:.0}) 左{:?} 右{:?} 上{:?} 下{:?}", r, c, l, t, rr, bb, bd[0].style, bd[1].style, bd[2].style, bd[3].style));
            }
            let resolve = |b: sheetcore::style::Border| {
                let c = border_lines::resolve_border_color_for_theme(b.color, pal);
                sheetcore::style::Border { style: b.style, color: [c.r(), c.g(), c.b()] }
            };
            let (b0, b1, b2, b3) = (resolve(bd[0]), resolve(bd[1]), resolve(bd[2]), resolve(bd[3]));
            draw_edge(painter, egui::pos2(l, t), egui::pos2(l, bb), &b0);
            draw_edge(painter, egui::pos2(rr, t), egui::pos2(rr, bb), &b1);
            draw_edge(painter, egui::pos2(l, t), egui::pos2(rr, t), &b2);
            draw_edge(painter, egui::pos2(l, bb), egui::pos2(rr, bb), &b3);
        }
        if self.app.ec.background && self.caches.error_marks.contains(&(r, c)) {
            // Excel 的背景错误标记：单元格左上角一个 5px 的绿三角
            let s = 5.0;
            painter.add(egui::Shape::convex_polygon(
                vec![
                    rect.left_top(),
                    rect.left_top() + egui::vec2(s, 0.0),
                    rect.left_top() + egui::vec2(0.0, s),
                ],
                super::retained::resolve_error_mark_color(
                    Color32::from_rgb(self.app.ec.color[0], self.app.ec.color[1], self.app.ec.color[2]),
                    pal,
                ),
                Stroke::NONE,
            ));
        }
    }
}
