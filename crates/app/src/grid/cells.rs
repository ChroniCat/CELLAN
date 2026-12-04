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

        let sid = self.wb.sheet(self.sheet_idx).style_of(r, c);
        let st = self.wb.styles.get(sid);
        // 表格样式（TableStyleMedium2）：标题行深绿白字、数据行隔行浅绿（直接借用，避免逐格克隆 Table）
        let table = self
            .wb
            .sheet(self.sheet_idx)
            .tables
            .iter()
            .find(|t| r >= t.range.0 && r <= t.range.2 && c >= t.range.1 && c <= t.range.3);
        let table_header = table
            .map(|t| t.header_row && r == t.range.0)
            .unwrap_or(false);
        let table_band = table
            .map(|t| {
                !table_header && t.header_row && (r - t.range.0 - 1) % 2 == 1
            })
            .unwrap_or(false);
        let pivot_vis = if self.wb.pivots.is_empty() {
            None
        } else {
            self.wb
                .pivots
                .iter()
                .find(|p| p.target_sheet == self.sheet_idx && p.last_meta.contains(r, c))
                .and_then(|p| p.render_cell_style(r, c))
        };
        let mut has_bg_fill = st.fill.is_some() || ov.and_then(|o| o.fill).is_some();
        // 选中不再用整格浅蓝填充（会和真实底色混淆），改成外描边，见选区绘制
        if table_header && st.fill.is_none() {
            painter.rect_filled(rect, 0.0, Color32::from_rgb(33, 122, 76));
            has_bg_fill = true;
        } else if table_band && st.fill.is_none() {
            painter.rect_filled(rect, 0.0, Color32::from_rgb(226, 240, 231));
            has_bg_fill = true;
        } else if st.fill.is_none()
            && ov.and_then(|o| o.fill).is_none()
            && let Some(pfill) = pivot_vis.and_then(|pv| pv.fill)
        {
            painter.rect_filled(rect, 0.0, Color32::from_rgb(pfill[0], pfill[1], pfill[2]));
            has_bg_fill = true;
            if dumping {
                dump.push(format!("pivot-fill ({},{}) rect=({:.0},{:.0},{:.0},{:.0}) rgb={:?}", r, c, rect.min.x, rect.min.y, rect.max.x, rect.max.y, pfill));
            }
        }
        if let Some(fill) = st.fill {
            painter.rect_filled(rect, 0.0, Color32::from_rgb(fill[0], fill[1], fill[2]));
            if dumping {
                dump.push(format!("fill ({},{}) rect=({:.0},{:.0},{:.0},{:.0}) rgb={:?}", r, c, rect.min.x, rect.min.y, rect.max.x, rect.max.y, fill));
            }
        }
        if let Some(ov) = ov {
            if let Some(f) = ov.fill {
                painter.rect_filled(rect, 0.0, Color32::from_rgb(f[0], f[1], f[2]));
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
            if let Some(bar) = ov.bar_ext {
                let x0 = rect.min.x + rect.width() * bar.start.clamp(0.0, 1.0);
                let x1 = rect.min.x + rect.width() * bar.end.clamp(0.0, 1.0);
                let w = (x1 - x0).max(0.0);
                if w > 0.5 {
                    painter.rect_filled(
                        Rect::from_min_max(egui::pos2(x0, rect.min.y + 1.5), egui::pos2(x1, rect.max.y - 1.5)),
                        0.0,
                        Color32::from_rgba_unmultiplied(bar.color[0], bar.color[1], bar.color[2], 165),
                    );
                    if dumping {
                        dump.push(format!("cf-bar ({},{}) w={:.0} rgb={:?}", r, c, w, bar.color));
                    }
                }
                if let Some(ax) = bar.axis {
                    let ax_x = rect.min.x + rect.width() * ax.clamp(0.0, 1.0);
                    painter.line_segment(
                        [egui::pos2(ax_x, rect.min.y + 0.5), egui::pos2(ax_x, rect.max.y - 0.5)],
                        egui::Stroke::new(1.0, Color32::from_rgb(100, 108, 120)),
                    );
                }
            } else if let Some((t, col)) = ov.bar {
                let w = (rect.width() * t).max(0.0);
                if w > 0.5 {
                    painter.rect_filled(
                        Rect::from_min_size(rect.min, Vec2::new(w, rect.height())),
                        0.0,
                        Color32::from_rgba_unmultiplied(col[0], col[1], col[2], 150),
                    );
                    if dumping {
                        dump.push(format!("cf-bar ({},{}) w={:.0} rgb={:?}", r, c, w, col));
                    }
                }
            }
        }
        if let Some(d) = &st.diagonal {
            let color = Color32::from_rgb(d.color[0], d.color[1], d.color[2]);
            let kind = sheetcore::style::Border::from_ooxml_name(&d.style);
            if d.up { border_lines::paint(painter, rect.left_bottom(), rect.right_top(), kind, color, 1.0); }
            if d.down { border_lines::paint(painter, rect.left_top(), rect.right_bottom(), kind, color, 1.0); }
        }
        if let Some(cell) = self.wb.sheet(self.sheet_idx).get(r, c) {
            // UI-14.3：常规格式按当前列宽决定显示（放不下就科学计数），
            // 宽度换算回字符数：px = 字符×8+5，再按缩放折回逻辑像素。
            let cap = (((rect.width() / self.doc.view.zoom.max(0.01)) - 5.0) / 8.0)
                .floor()
                .max(1.0) as usize;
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
                        &st.format,
                        cap,
                    ),
                }
            } else {
                sheetcore::style::format_value_in_fit(
                    self.wb.date_system,
                    &cell.value,
                    &st.format,
                    cap,
                )
            };
            sheetcore::display::normalize_cell_line_breaks(&mut txt, st.wrap);
            if !txt.is_empty() {
                let cf_bold = ov.map(|o| o.bold).unwrap_or(false);
                let fmt_color = sheetcore::style::format_color(&cell.value, &st.format);
                let mut base_color = ov.and_then(|o| o.color).or(fmt_color).unwrap_or(st.color);
                if table_header && ov.is_none() {
                    base_color = [255, 255, 255];
                } else if ov.and_then(|o| o.color).is_none()
                    && fmt_color.is_none()
                    && st.fill.is_none()
                    && st.color == [0, 0, 0]
                    && let Some(pfg) = pivot_vis.and_then(|pv| pv.fg)
                {
                    base_color = pfg;
                }
                // 条件格式里指定的字体优先，其次单元格样式；未知字体回退默认
                let font_name = ov.and_then(|o| o.font.as_deref()).unwrap_or(st.font.as_str());
                let bold = st.bold
                    || cf_bold
                    || table_header
                    || pivot_vis.is_some_and(|pv| pv.bold);
                let italic = st.italic || ov.is_some_and(|o| o.italic);
                // 样式里的 size 是磅值（Excel 的 11 磅 ≈ 14.7px），画到屏幕上要换算
                let fs = (st.size * 4.0 / 3.0 * self.interaction.paint_scale * self.doc.view.zoom).max(5.0);
                let (family, fs_bold, _synth_bold) = if bold {
                    bold_font(font_name, fs)
                } else {
                    (cell_family(font_name), fs, false)
                };
                let font = FontId::new(fs_bold, family.clone());
                let is_link = self
                    .wb
                    .sheet(self.sheet_idx)
                    .hyperlinks
                    .contains_key(&(r, c));
                if is_link {
                    base_color = [5, 99, 193];
                }
                let color = if !is_link
                    && base_color == [0, 0, 0]
                    && !has_bg_fill
                    && theme::current_theme().is_dark()
                {
                    theme::palette().default_cell_text
                } else {
                    Color32::from_rgb(base_color[0], base_color[1], base_color[2])
                };
                if st.underline && st.accounting_underline {
                    for line in accounting_underlines(rect, st.double_underline, color) {
                        painter.add(line);
                    }
                }
                let align = cell_text_align(st.halign, &cell.value);
                let pane_clip = if dumping { Rect::EVERYTHING } else { painter.clip_rect() };
                let icon_shift = if ov.and_then(|o| o.icon.as_ref()).is_some() {
                    18.0
                } else {
                    0.0
                };
                let tx = match align {
                    Align2::CENTER_CENTER => rect.center().x + icon_shift / 2.0,
                    Align2::RIGHT_CENTER => rect.max.x - 6.0,
                    // Excel 的缩进 1 级约 3 个字符宽，按字号折算成像素
                    _ => rect.min.x + 6.0 + icon_shift + st.indent as f32 * st.size * (4.0 / 3.0) * 2.0,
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
                    let fam_dbg = if bold && system_fonts::is_bold_loaded(font_name) {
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
                // 竖排必须走普通文本路径；富文本分支按 run 横排，会吞掉 textRotation=255。
                if let Some(runs) = rich_runs.filter(|_| !multiline && !st.vertical_text) {
                    // 富文本：逐段排版、按段推进 x（Excel 的 run 顺序就是显示顺序）
                    let fonts: Vec<(FontId, Color32)> = runs
                        .iter()
                        .map(|run| {
                            let size = (run.size.unwrap_or(st.size) * 4.0 / 3.0
                                * self.interaction.paint_scale
                                * self.doc.view.zoom)
                                .max(5.0);
                            let run_name = run.font.as_deref().unwrap_or(font_name);
                            // 富文本 run 没写 b 时继承单元格字重（Excel 的语义），
                            // 只认 run.bold 的话整格粗体会在富文本路径里丢掉
                            let rb = run.bold || st.bold;
                            let (fam, fsz, synth) = if rb {
                                bold_font(run_name, size)
                            } else {
                                (cell_family(run_name), size, false)
                            };
                            let _ = synth;
                            (
                                FontId::new(fsz, fam),
                                run.color
                                    .map(|c| Color32::from_rgb(c[0], c[1], c[2]))
                                    .unwrap_or(color),
                            )
                        })
                        .collect();
                    let galleys: Vec<_> = runs
                        .iter()
                        .zip(fonts.iter())
                        .map(|(run, (f, c))| {
                            let mut text = run.text.clone();
                            sheetcore::display::normalize_cell_line_breaks(&mut text, st.wrap);
                            Self::layout_cell_galley(
                                painter, text, f.clone(), *c, run.italic || italic,
                                run.vert_align, None, egui::Align::Min,
                            )
                        })
                        .collect();
                    let total: f32 = galleys.iter().map(|g| g.size().x).sum();
                    let mut x = match align {
                        Align2::CENTER_CENTER => rect.center().x - total / 2.0,
                        Align2::RIGHT_CENTER => rect.max.x - 6.0 - total,
                        // Excel 的缩进 1 级约 3 个字符宽，按字号折算成像素
                    _ => rect.min.x + 6.0 + icon_shift + st.indent as f32 * st.size * (4.0 / 3.0) * 2.0,
                    };
                    let spill = if self.app.text_spill {
                        self.spill_clip_indexed(r, c, rect, align, &self.caches.paint_merges, pane_clip)
                    } else {
                        rect
                    };
                    let clipped = painter.with_clip_rect(spill.intersect(painter.clip_rect()));
                    if dumping {
                        dump.push(format!(
                            "textclip ({},{}) [{:.0},{:.0}] cell=[{:.0},{:.0}] rich",
                            r, c, spill.min.x, spill.max.x, rect.min.x, rect.max.x
                        ));
                    }
                    for (i_run, (g, (_, c))) in galleys.into_iter().zip(fonts.iter()).enumerate() {
                        let w = g.size().x;
                        let gh = g.size().y;
                        let y = if st.valign == 1 {
                            rect.min.y + 3.0
                        } else if st.valign == 3 {
                            rect.max.y - 3.0 - gh
                        } else {
                            rect.center().y - gh / 2.0
                        };

                        clipped.galley(egui::pos2(x, y), g.clone(), *c);
                        if st.underline && !st.accounting_underline {
                            let uy = y + gh - 1.0;
                            clipped.line_segment(
                                [egui::pos2(x, uy), egui::pos2(x + w, uy)],
                                Stroke::new(1.0, color),
                            );
                            if st.double_underline {
                                let uy2 = uy + 2.0;
                                clipped.line_segment(
                                    [egui::pos2(x, uy2), egui::pos2(x + w, uy2)],
                                    Stroke::new(1.0, color),
                                );
                            }
                        }
                        x += w;
                    }
                } else if multiline && !st.vertical_text {
                    let max_w = (rect.width() - 12.0).max(8.0);
                    let galley = Self::layout_cell_galley(
                        painter, txt.clone(), font.clone(), color, italic, st.vert_align,
                        Some(max_w), egui::Align::Min,
                    );
                    let h = galley.size().y;
                    let top = if st.valign == 1 {
                        rect.min.y + 3.0
                    } else if st.valign == 3 {
                        (rect.max.y - 3.0 - h).max(rect.min.y + 2.0)
                    } else {
                        (rect.center().y - h / 2.0).max(rect.min.y + 2.0)
                    };
                    let x = match align {
                        Align2::CENTER_CENTER => rect.center().x - galley.size().x / 2.0,
                        Align2::RIGHT_CENTER => rect.max.x - 6.0 - galley.size().x,
                        _ => rect.min.x + 6.0 + st.indent as f32 * st.size * (4.0 / 3.0) * 2.0,
                    };
                    let fits = !dumping && !st.underline && !st.strikethrough &&
                        rect.shrink(1.0).contains_rect(galley.mesh_bounds.translate(egui::vec2(x, top)));
                    let clip = if fits { painter.clip_rect() } else { rect.intersect(painter.clip_rect()) };
                    let clipped = painter.with_clip_rect(clip);
                    let uw = galley.size().x;
                    let uh = galley.size().y;
                    clipped.galley(egui::pos2(x, top), galley.clone(), color);
                    if st.underline && !st.accounting_underline {
                        let uy = top + uh - 1.0;
                        clipped.line_segment(
                            [egui::pos2(x, uy), egui::pos2(x + uw, uy)],
                            Stroke::new(1.0, color),
                        );
                        if st.double_underline {
                            let uy2 = uy + 2.0;
                            clipped.line_segment(
                                [egui::pos2(x, uy2), egui::pos2(x + uw, uy2)],
                                Stroke::new(1.0, color),
                            );
                        }
                    }
                    if st.strikethrough {
                        let sy = top + uh * 0.52;
                        clipped.line_segment(
                            [egui::pos2(x, sy), egui::pos2(x + uw, sy)],
                            Stroke::new(1.0, color),
                        );
                    }
                } else {
                    // 缩小字体填充（shrink_to_fit）与窄列数值 ### 提示
                    let mut eff_font = font.clone();
                    let layout = |text, font| Self::layout_cell_galley(
                        painter, text, font, color, italic, st.vert_align, None, egui::Align::Min,
                    );
                    let mut g = layout(txt.clone(), eff_font.clone());
                    if st.shrink_to_fit && !st.vertical_text && st.rotation == 0 && rect.width() > 8.0 {
                        let avail_w = (rect.width() - 8.0).max(4.0);
                        if g.size().x > avail_w && g.size().x > 1.0 {
                            eff_font.size = (eff_font.size * avail_w / g.size().x).max(5.0);
                            g = layout(txt.clone(), eff_font.clone());
                        }
                    }
                    if is_num_display && !st.vertical_text && st.rotation == 0 && st.halign != 4 {
                        let indent_px = st.indent as f32 * st.size * (4.0 / 3.0) * 2.0;
                        let available = (rect.width() - 6.0 - icon_shift - indent_px).max(0.0);
                        if g.size().x > available {
                            g = Self::overflow_hashes(
                                painter, available, eff_font.clone(), color, italic, st.vert_align,
                            );
                        }
                    }
                    let w = g.size().x;
                    // 跨列居中 (halign == 4)：仅跨越右侧同为跨列居中且为空的邻列（不吞并常规对齐空白格）
                    let span_rect = if st.halign == 4 {
                        let sh = self.wb.sheet(self.sheet_idx);
                        let mut end_x = rect.max.x;
                        let col_limit = (c + 32).min(16_383);
                        for nc in (c + 1)..=col_limit {
                            let blank = sh.get(r, nc).is_none_or(|x| x.is_blank());
                            let nst = self.wb.styles.get(sh.style_of(r, nc));
                            if blank && nst.halign == 4 {
                                end_x += sh.cols.size(nc) * self.doc.view.zoom * self.interaction.paint_scale;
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
                            Align2::CENTER_CENTER => rect.center().x - w / 2.0,
                            Align2::RIGHT_CENTER => rect.max.x - 6.0 - w,
                            _ => tx,
                        }
                    };
                    let gh = g.size().y;
                    let y0 = if st.valign == 1 {
                        rect.min.y + 4.0
                    } else if st.valign == 3 {
                        rect.max.y - 4.0 - gh
                    } else {
                        rect.center().y - gh / 2.0
                    };
                    // An untransformed galley whose glyphs fit needs neither a neighbour
                    // search nor its own scissor. Keep decorations and special alignment
                    // on the original clipped path.
                    let fits = !st.vertical_text && st.rotation == 0 && st.halign < 4
                        && !st.underline && !st.strikethrough && !is_link
                        && rect.shrink(1.0).contains_rect(g.mesh_bounds.translate(egui::vec2(x0, y0)));
                    let clip = if fits && !dumping {
                        painter.clip_rect()
                    } else if st.halign == 4 {
                        span_rect
                    } else if self.app.text_spill && !is_num_display {
                        self.spill_clip_indexed(r, c, rect, align, &self.caches.paint_merges, pane_clip)
                    } else {
                        rect
                    };
                    if dumping {
                        dump.push(format!(
                            "textclip ({},{}) [{:.0},{:.0}] cell=[{:.0},{:.0}]",
                            r, c, clip.min.x, clip.max.x, rect.min.x, rect.max.x
                        ));
                    }
                    let clipped = painter.with_clip_rect(clip.intersect(painter.clip_rect()));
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
                    } else if st.halign == 5 && g.job.text.chars().nth(1).is_some() && w < (rect.width() - 12.0) {
                        // 分散对齐：将字符按等距分布铺满单元格宽度
                        let chs: Vec<char> = g.job.text.chars().collect();
                        let cg_list: Vec<_> = chs
                            .iter()
                            .map(|ch| layout(ch.to_string(), eff_font.clone()))
                            .collect();
                        let sum_w: f32 = cg_list.iter().map(|gg| gg.size().x).sum();
                        let gap = ((rect.width() - 12.0 - sum_w) / (chs.len() - 1) as f32).max(0.0);
                        let mut dx = rect.min.x + 6.0;
                        for cg in cg_list {
                            let cw_g = cg.size().x;
                            clipped.galley(egui::pos2(dx, y0), cg, color);
                            dx += cw_g + gap;
                        }
                    } else {
                        clipped.galley(egui::pos2(x0, y0), g.clone(), color);
                    }
                    if st.underline && !st.accounting_underline && st.rotation == 0 {
                        let uy = y0 + gh - 1.0;
                        clipped.line_segment(
                            [egui::pos2(x0, uy), egui::pos2(x0 + w, uy)],
                            Stroke::new(1.0, color),
                        );
                        if st.double_underline {
                            let uy2 = uy + 2.0;
                            clipped.line_segment(
                                [egui::pos2(x0, uy2), egui::pos2(x0 + w, uy2)],
                                Stroke::new(1.0, color),
                            );
                        }
                    }
                    if st.strikethrough && st.rotation == 0 {
                        let sy = y0 + gh * 0.52;
                        clipped.line_segment(
                            [egui::pos2(x0, sy), egui::pos2(x0 + w, sy)],
                            Stroke::new(1.0, color),
                        );
                    }
                    if is_link {
                        // Excel 的超链接是蓝色 + 下划线（直接复用前面算好的 `g`，消除重复 `layout_no_wrap`）
                        let lw = g.size().x;
                        let lx0 = match align {
                            Align2::CENTER_CENTER => tx - lw / 2.0,
                            Align2::RIGHT_CENTER => tx - lw,
                            _ => tx,
                        };
                        let uy = y0 + gh - 2.0;
                        painter
                            .with_clip_rect(rect.intersect(painter.clip_rect()))
                            .line_segment(
                                [egui::pos2(lx0, uy), egui::pos2(lx0 + lw, uy)],
                                Stroke::new(1.0, color),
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
                spark_view::draw(painter, rect, sp, &vals);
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
                painter.rect_filled(
                    rect.shrink(0.5),
                    0.0,
                    egui::Color32::from_rgba_unmultiplied(245, 158, 11, 30),
                );
                // 轻柔斜纹底影，不遮挡数值阅读，同时一眼区分禁用锁定态
                let inner = rect.shrink(1.5);
                if inner.width() > 4.0 && inner.height() > 4.0 {
                    let stripe_p = painter.with_clip_rect(inner.intersect(painter.clip_rect()));
                    let st = egui::Stroke::new(
                        1.0,
                        egui::Color32::from_rgba_unmultiplied(217, 119, 6, 30),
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
                    egui::Stroke::new(1.8, egui::Color32::from_rgb(217, 119, 6)),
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
                Color32::from_rgb(192, 0, 0),
                egui::Stroke::NONE,
            ));
            if dumping {
                dump.push(format!("note ({},{}) 作者={} 文字={:?}", r, c, n.author, n.text));
            }
        }
        let mut base_bd = st.border;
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
            draw_edge(painter, egui::pos2(l, t), egui::pos2(l, bb), &bd[0]);
            draw_edge(painter, egui::pos2(rr, t), egui::pos2(rr, bb), &bd[1]);
            draw_edge(painter, egui::pos2(l, t), egui::pos2(rr, t), &bd[2]);
            draw_edge(painter, egui::pos2(l, bb), egui::pos2(rr, bb), &bd[3]);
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
                Color32::from_rgb(self.app.ec.color[0], self.app.ec.color[1], self.app.ec.color[2]),
                Stroke::NONE,
            ));
        }
    }
}
