#![cfg(test)]
//! Shared Headless Interaction Contract Fixtures & End-to-End UI Regression Suite.
//!
//! Provides two reusable headless `egui` test fixtures built on realistic financial spreadsheets:
//! - [`DirtyFinanceSheetFixture`]: composite finance report with merged title `A1:F1`, frozen row 1,
//!   AutoFilter header arrows on row 2, vertical category merges `A3:A5`/`A6:A8`, General decimals /
//!   wide formatted numbers / WPS 万元 format, a native PivotTable, a linked Chart, and a WPS Shape.
//! - [`FragmentedSelectionFixture`]: 11,738-row alternating ledger producing 5,869 disjoint
//!   `extra_sel` rectangles through the real Go To Blanks path.

use super::*;
use crate::app_state::{CanvasFocus, CloseReason, RightSidebarSlot};
use crate::selection_stats::StatNumberSep;
use eframe::egui::{self, Color32, Key, Modifiers, PointerButton, Pos2, Rect, Stroke, Vec2};
use sheetcore::chart_engine::build_smart_chart;
use sheetcore::charts::ChartKind;
use sheetcore::model::Sheet;
use sheetcore::sort_filter::Filter;
use sheetcore::style::CellStyle;
use sheetcore::sync::MAX_ROWS;
use sheetcore::textbox::ShapeKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod m5p2c_heights;

fn cell_num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn cell_text(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn cell_formula(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

fn key_ev(key: Key, pressed: bool, modifiers: Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers,
    }
}

/// Recursively collect `(text, bounding_rect)` from all rendered `ClippedShape`s.
fn collect_text_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, Rect)> {
    fn walk(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
        match shape {
            egui::Shape::Text(t) => out.push((t.galley.text().to_owned(), t.visual_bounding_rect())),
            egui::Shape::Vec(v) => {
                for inner in v {
                    walk(inner, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for cs in shapes {
        walk(&cs.shape, &mut out);
    }
    out
}

/// Find the bounding rect of rendered text (exact match or substring).
fn find_text_rect(
    shapes: &[egui::epaint::ClippedShape],
    needle: &str,
    exact: bool,
) -> Option<Rect> {
    collect_text_rects(shapes).into_iter().find_map(|(t, r)| {
        let matched = if exact {
            t == needle
        } else {
            t.contains(needle)
        };
        matched.then_some(r)
    })
}

/// Find the AccessKit bounds of a labeled UI control (e.g. close icon button `"关闭字段列表"`).
fn find_a11y_rect(out: &egui::FullOutput, label: &str) -> Option<Rect> {
    let update = out.platform_output.accesskit_update.as_ref()?;
    update.nodes.iter().find_map(|(_, node)| {
        if node.label() == Some(label) {
            let b = node.bounds()?;
            Some(Rect::from_min_max(
                egui::pos2(b.x0 as f32, b.y0 as f32),
                egui::pos2(b.x1 as f32, b.y1 as f32),
            ))
        } else {
            None
        }
    })
}

fn copied_texts(out: &egui::FullOutput) -> Vec<String> {
    out.platform_output
        .commands
        .iter()
        .filter_map(|cmd| match cmd {
            egui::OutputCommand::CopyText(s) => Some(s.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn filter_popup_scrolling_keeps_bulk_actions_clickable_until_confirmed() {
    let _env = crate::test_env::TestEnv::new("filter-pinned-header");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, cell_text("编号"));
    for row in 1..=100 {
        sh.set(row, 0, cell_text(&format!("ID-{row:03}")));
    }
    sh.set(101, 0, cell_text("ID-001"));
    let filter = Filter::new(0, 0, 101, 0);
    let range = filter.range;
    sh.filter = Some(filter);
    app.dialogs.data.filter_popup = FilterPopup::open_for_range(
        app.wb.sheet(0), &app.wb.styles, app.wb.date_system, app.doc_gen, range, 0,
        egui::pos2(40.0, 40.0), Some(ctx.clone()),
    );
    let frame = |app: &mut SheetApp, events| ctx.run(egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1024.0, 768.0))),
        events, ..Default::default()
    }, |ctx| app.filter_dialog(ctx));
    frame(&mut app, vec![]);
    let before = frame(&mut app, vec![]);
    let text = |out: &egui::FullOutput, label| find_text_rect(&out.shapes, label, true)
        .unwrap_or_else(|| panic!("missing visible control {label}")).center();
    let pointer = text(&before, "ID-001");
    frame(&mut app, vec![egui::Event::PointerMoved(pointer)]);
    frame(&mut app, vec![egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0.0, -780.0),
        modifiers: Modifiers::NONE,
    }]);
    for _ in 0..15 {
        frame(&mut app, vec![]);
    }
    let scrolled = frame(&mut app, vec![]);
    assert!(find_text_rect(&scrolled.shapes, "ID-001", true).is_none());
    for label in ["(全选)", "重复项", "唯一项", "反选"] {
        assert_eq!(text(&before, label), text(&scrolled, label), "{label}");
    }
    let click = |app: &mut SheetApp, pos| {
        frame(app, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            frame(app, vec![egui::Event::PointerButton {
                pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE,
            }]);
        }
    };
    let history = app.undo.depth();
    for (action, rows) in [("重复项", 2), ("唯一项", 99), ("反选", 2)] {
        click(&mut app, text(&scrolled, action));
        let popup = app.dialogs.data.filter_popup.as_ref().unwrap();
        assert_eq!(popup.list.preview_apply_rows(), rows, "{action}");
        assert!(app.wb.sheet(0).hidden_rows.is_empty());
        assert_eq!(app.undo.depth(), history);
    }
    let out = frame(&mut app, vec![]);
    click(&mut app, text(&out, "确定"));
    assert!(app.dialogs.data.filter_popup.is_none());
    assert_eq!(app.wb.sheet(0).hidden_rows.len(), 99);
    assert!(!app.wb.sheet(0).hidden_rows.contains(&1));
    assert!(!app.wb.sheet(0).hidden_rows.contains(&101));
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(0).hidden_rows.is_empty());
}

/// Collect `(clip_rect, shape_rect, fill, stroke)` for all rectangular/mesh primitives.
fn collect_clipped_rects(
    shapes: &[egui::epaint::ClippedShape],
) -> Vec<(Rect, Rect, Color32, Stroke)> {
    fn walk(clip: Rect, shape: &egui::Shape, acc: &mut Vec<(Rect, Rect, Color32, Stroke)>) {
        match shape {
            egui::Shape::Rect(rs) => acc.push((clip, rs.rect, rs.fill, rs.stroke)),
            egui::Shape::Mesh(m) => {
                if let Some(first) = m.vertices.first() {
                    acc.push((clip, m.calc_bounds(), first.color, Stroke::NONE));
                }
            }
            egui::Shape::Vec(v) => {
                for inner in v {
                    walk(clip, inner, acc);
                }
            }
            _ => {}
        }
    }
    let mut acc = Vec::new();
    for cs in shapes {
        walk(cs.clip_rect, &cs.shape, &mut acc);
    }
    acc
}

/// Structural digest of all painted primitives overlapping a target canvas region.
/// Used to verify that capability/visibility switches genuinely change rendered output.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RegionRenderDigest {
    primitive_count: usize,
    texts: Vec<String>,
    colors: Vec<[u8; 4]>,
    geom_hash: u64,
}

fn snapshot_region_render(
    shapes: &[egui::epaint::ClippedShape],
    region: Rect,
) -> RegionRenderDigest {
    use std::hash::{Hash, Hasher};

    let mut texts = Vec::new();
    let mut colors = Vec::new();
    let mut primitive_count = 0usize;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();

    let quant = |v: f32| (v * 2.0).round() as i32;
    let hash_pos = |h: &mut std::collections::hash_map::DefaultHasher, p: Pos2| {
        quant(p.x).hash(h);
        quant(p.y).hash(h);
    };
    let hash_col = |h: &mut std::collections::hash_map::DefaultHasher, c: Color32, cols: &mut Vec<[u8; 4]>| {
        let arr = c.to_array();
        arr.hash(h);
        if arr[3] > 0 {
            cols.push(arr);
        }
    };

    fn walk(
        shape: &egui::Shape,
        region: Rect,
        texts: &mut Vec<String>,
        colors: &mut Vec<[u8; 4]>,
        primitive_count: &mut usize,
        hasher: &mut std::collections::hash_map::DefaultHasher,
        hash_pos: &dyn Fn(&mut std::collections::hash_map::DefaultHasher, Pos2),
        hash_col: &dyn Fn(&mut std::collections::hash_map::DefaultHasher, Color32, &mut Vec<[u8; 4]>),
    ) {
        let bounds = shape.visual_bounding_rect();
        if !matches!(shape, egui::Shape::Vec(_)) && !bounds.intersects(region) {
            return;
        }
        match shape {
            egui::Shape::Noop => {}
            egui::Shape::Vec(v) => {
                for inner in v {
                    walk(
                        inner,
                        region,
                        texts,
                        colors,
                        primitive_count,
                        hasher,
                        hash_pos,
                        hash_col,
                    );
                }
            }
            egui::Shape::Text(t) => {
                *primitive_count += 1;
                let txt = t.galley.text().to_owned();
                1u8.hash(hasher);
                txt.hash(hasher);
                hash_pos(hasher, t.pos);
                texts.push(txt);
            }
            egui::Shape::Rect(r) => {
                *primitive_count += 1;
                2u8.hash(hasher);
                hash_pos(hasher, r.rect.min);
                hash_pos(hasher, r.rect.max);
                hash_col(hasher, r.fill, colors);
                hash_col(hasher, r.stroke.color, colors);
                ((r.stroke.width * 10.0).round() as i32).hash(hasher);
            }
            egui::Shape::LineSegment { points, stroke } => {
                *primitive_count += 1;
                3u8.hash(hasher);
                hash_pos(hasher, points[0]);
                hash_pos(hasher, points[1]);
                hash_col(hasher, stroke.color, colors);
                ((stroke.width * 10.0).round() as i32).hash(hasher);
            }
            egui::Shape::Path(p) => {
                *primitive_count += 1;
                4u8.hash(hasher);
                p.closed.hash(hasher);
                p.points.len().hash(hasher);
                for &pt in &p.points {
                    hash_pos(hasher, pt);
                }
                hash_col(hasher, p.fill, colors);
                match p.stroke.color {
                    egui::epaint::ColorMode::Solid(c) => hash_col(hasher, c, colors),
                    egui::epaint::ColorMode::UV(_) => 99u8.hash(hasher),
                }
                ((p.stroke.width * 10.0).round() as i32).hash(hasher);
            }
            egui::Shape::Circle(c) => {
                *primitive_count += 1;
                5u8.hash(hasher);
                hash_pos(hasher, c.center);
                ((c.radius * 4.0).round() as i32).hash(hasher);
                hash_col(hasher, c.fill, colors);
                hash_col(hasher, c.stroke.color, colors);
            }
            egui::Shape::Mesh(m) => {
                *primitive_count += 1;
                6u8.hash(hasher);
                m.vertices.len().hash(hasher);
                m.indices.len().hash(hasher);
                for v in &m.vertices {
                    hash_pos(hasher, v.pos);
                    hash_col(hasher, v.color, colors);
                }
            }
            _ => {
                *primitive_count += 1;
                7u8.hash(hasher);
                hash_pos(hasher, bounds.min);
                hash_pos(hasher, bounds.max);
            }
        }
    }

    for cs in shapes {
        if cs.clip_rect.intersects(region) {
            walk(
                &cs.shape,
                region,
                &mut texts,
                &mut colors,
                &mut primitive_count,
                &mut hasher,
                &hash_pos,
                &hash_col,
            );
        }
    }
    colors.sort_unstable();
    colors.dedup();
    RegionRenderDigest {
        primitive_count,
        texts,
        colors,
        geom_hash: hasher.finish(),
    }
}

/// Shared Fixture A: realistic dirty finance report combining merged title + frozen row +
/// vertical category merges + AutoFilter header arrows + General/explicit/WPS-万元 numbers +
/// native PivotTable + linked Chart + WPS Shape, driven by real headless `egui::RawInput`.
struct DirtyFinanceSheetFixture {
    ctx: egui::Context,
    app: Box<SheetApp>,
    frame: eframe::Frame,
    screen: Rect,
    time: f64,
    pivot_id: u64,
    pivot_rect: (u32, u32, u32, u32),
    chart_idx: usize,
    shape_idx: usize,
    ordinary_cell: (u32, u32),
    blank_cell: (u32, u32),
    title_fill_sid: u16,
    /// Must stay the LAST field: Rust drops fields in declaration order, so `app`/`ctx`
    /// drop while `TestEnv` still holds `ENV_LOCK` and isolates `LOCALAPPDATA`/`TEMP`.
    _env: crate::test_env::TestEnv,
}

impl DirtyFinanceSheetFixture {
    fn new(tag: &str, zoom: f32) -> Self {
        let env = crate::test_env::TestEnv::new(tag);
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        crate::clear_test_clipboard();

        let ctx = egui::Context::default();
        install_fonts(&ctx);
        ctx.enable_accesskit();

        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.prefs.name_onboarded = true;
        app.app.autosave = false;

        // Styles for realistic financial report columns
        let title_fill_sid = app.wb.styles.intern(CellStyle {
            bold: true,
            size: 12.0,
            fill: Some([220, 235, 250]),
            ..CellStyle::default()
        });
        let hdr_sid = app.wb.styles.intern(CellStyle {
            bold: true,
            fill: Some([238, 242, 248]),
            ..CellStyle::default()
        });
        let general_14_bold = app.wb.styles.intern(CellStyle {
            size: 14.0,
            bold: true,
            ..CellStyle::default()
        });
        let general_multi_14_bold = app.wb.styles.intern(CellStyle {
            size: 14.0,
            bold: true,
            format: "General;General;General;@".into(),
            ..CellStyle::default()
        });
        let explicit_wide_sid = app.wb.styles.intern(CellStyle {
            size: 14.0,
            bold: true,
            indent: 1,
            format: "#,##0.000000".into(),
            ..CellStyle::default()
        });
        let wan_sid = app.wb.styles.intern(CellStyle {
            format: "0!.0,\"万元\"".into(),
            ..CellStyle::default()
        });

        // Sheet 0: Composite finance summary sheet
        {
            let sh = &mut app.wb.sheets[0];
            sh.name = "财务汇总".into();

            // Row 0: Cross-column merged title A1:F1 + freeze row 1
            sh.set(0, 0, cell_text("2026年度财务经营汇总"));
            for c in 0..=5u32 {
                sh.set_style(0, c, title_fill_sid);
            }
            sh.merge_range(0, 0, 0, 5);
            sh.freeze = Some((1, 0));

            // Row 1: AutoFilter header row A2:F2
            for (c, hdr) in [
                "大区分类",
                "业务部门",
                "常规小数",
                "大额指标",
                "万元口径",
                "核对备注",
            ]
            .iter()
            .enumerate()
            {
                sh.set(1, c as u32, cell_text(hdr));
                sh.set_style(1, c as u32, hdr_sid);
            }
            sh.filter = Some(Filter::new(1, 0, 7, 5));

            // Vertical category merges in Col A: A3:A5 and A6:A8
            sh.set(2, 0, cell_text("华东区"));
            sh.merge_range(2, 0, 4, 0);
            sh.set(5, 0, cell_text("华南区"));
            sh.merge_range(5, 0, 7, 0);

            // Extra numeric + formula cells in Col A (A9, A10) to validate whole-column copy formula translation
            sh.set(8, 0, cell_num(120.0));
            sh.set(9, 0, cell_formula("=A9*3"));

            // Rows 2..=7 data across B..F
            let rows_data: [(&str, Option<&str>, f64, f64, f64, &str); 6] = [
                ("零售部", Some("=10/3"), 10.0 / 3.0, 1_234_567.890123, 123_456.0, "华东零售一季度核对完成"),
                ("政企部", None, 100.0 / 7.0, 987_654.321098, 567_890.0, "政企合同回款周期跟踪"),
                ("电商部", Some("=0.1+0.2"), 0.1 + 0.2, 456_789.123456, 234_500.0, "电商大促毛利复核明细"),
                ("渠道部", None, -123_456_789_012.0, 321_654.987654, 890_120.0, "华南渠道返利核算表"),
                ("大客户", None, 1.0 / 6.0, 765_432.555555, 412_300.0, "重点战略客户应收账款"),
                ("海外部", None, 250.5, 654_321.111111, 998_700.0, "跨境结算汇兑损益确认"),
            ];
            for (idx, &(dept, c_fmla, c_val, d_val, e_val, note)) in rows_data.iter().enumerate() {
                let r = 2 + idx as u32;
                sh.set(r, 1, cell_text(dept));
                sh.set(
                    r,
                    2,
                    Cell {
                        value: Value::Number(c_val),
                        formula: c_fmla.map(Into::into),
                    },
                );
                sh.set_style(r, 2, if idx == 1 { general_multi_14_bold } else { general_14_bold });
                sh.set(r, 3, cell_num(d_val));
                sh.set_style(r, 3, explicit_wide_sid);
                sh.set(r, 4, cell_num(e_val));
                sh.set_style(r, 4, wan_sid);
                sh.set(r, 5, cell_text(note));
            }

            // Wide General column G (col 6) to verify exact 15-sig-digit precision without noise or ###
            sh.set(1, 6, cell_text("高精度对照"));
            sh.set_style(1, 6, hdr_sid);
            sh.set(
                2,
                6,
                Cell {
                    value: Value::Number(10.0 / 3.0),
                    formula: Some("=10/3".into()),
                },
            );
            sh.set_style(2, 6, general_14_bold);
            sh.set(3, 6, cell_num(0.1 + 0.2));
            sh.set_style(3, 6, general_14_bold);
        }

        // Sheet 1: Clean detail data source for the native PivotTable on Sheet 0
        let mut src_sheet = Sheet::new("明细源数据");
        for (c, h) in ["大区", "部门", "收入", "单量"].iter().enumerate() {
            src_sheet.set(0, c as u32, cell_text(h));
        }
        let pivot_seed: [(&str, &str, f64, f64); 6] = [
            ("华东", "零售", 320_000.0, 42.0),
            ("华东", "政企", 480_000.0, 18.0),
            ("华东", "电商", 260_000.0, 65.0),
            ("华南", "渠道", 290_000.0, 31.0),
            ("华南", "大客户", 510_000.0, 14.0),
            ("华南", "海外", 390_000.0, 22.0),
        ];
        for (i, &(reg, dept, rev, cnt)) in pivot_seed.iter().enumerate() {
            let r = 1 + i as u32;
            src_sheet.set(r, 0, cell_text(reg));
            src_sheet.set(r, 1, cell_text(dept));
            src_sheet.set(r, 2, cell_num(rev));
            src_sheet.set(r, 3, cell_num(cnt));
        }
        app.wb.sheets.push(src_sheet);
        sheetcore::formula::recalc_all(&mut app.wb);

        // Create native PivotTable on Sheet 0 at A13 (row 12, col 0) backed by Sheet 1 A1:D7
        assert!(app.switch_sheet_view(1));
        app.sel = (0, 0);
        app.sel_end = (6, 3);
        app.open_pivot_create_wizard(None);
        let mut wiz = app
            .pivot_ui
            .create_wizard
            .take()
            .expect("pivot create wizard should open on clean detail sheet");
        wiz.dest_new_sheet = false;
        wiz.dest_sheet_idx = 0;
        wiz.dest_cell_text = "A13".into();
        wiz.selected_preset = Some(0);
        app.create_pivot_from_wizard(wiz);
        assert_eq!(app.sheet_idx, 0, "creating pivot targeting Sheet 0 should activate Sheet 0");
        assert_eq!(app.wb.pivots.len(), 1, "expected 1 native pivot table");
        let pivot_id = app.wb.pivots[0].id;
        let pivot_rect = app.wb.pivots[0].rect;
        assert!(
            pivot_rect.2 > pivot_rect.0,
            "pivot table should span at least 2 rows: {pivot_rect:?}"
        );

        // Re-apply deliberate column widths AFTER pivot creation so narrow/wide test cols stay exact:
        // Col C (72px) = narrow General, Col D (48px) = narrow explicit wide format (shows ###),
        // Col E (84px) = WPS 万元, Col F (48px) = narrow text for non-contiguous multi-col autofit,
        // Col G (200px) = wide General.
        {
            let sh = &mut app.wb.sheets[0];
            sh.cols.set(0, 72.0);
            sh.cols.set(1, 72.0);
            sh.cols.set(2, 72.0);
            sh.cols.set(3, 48.0);
            sh.cols.set(4, 84.0);
            sh.cols.set(5, 48.0);
            sh.cols.set(6, 200.0);
            sh.layout_dirty = true;
        }

        // Insert 1 linked Chart referencing Sheet 0's numeric table (B2:E8), anchored at H2:L11
        let mut chart = build_smart_chart(
            app.wb.sheet(0),
            "财务汇总",
            (1, 1, 7, 4),
            "部门财务表现",
            ChartKind::Column,
            false,
            Some(&app.wb.styles),
            app.wb.date_system,
        );
        chart.anchor = (1, 7, 11, 11);
        chart.placement = sheetcore::charts::ChartPlacement::CellFit;
        chart.legend = true;
        chart.show_labels = false;
        assert!(!chart.series.is_empty(), "linked chart must extract live series");
        let chart_idx = app
            .insert_chart_in_memory(chart)
            .expect("linked chart insertion must succeed");

        // Insert 1 WPS Shape (RoundedRect) below the chart at H13:K17 (non-overlapping)
        let (cols_ax, rows_ax) = app.view_axes();
        let sx = cols_ax.pos(7) + 4.0;
        let sy = rows_ax.pos(13) + 4.0;
        app.tb_create_kind(sx, sy, 210.0, 88.0, ShapeKind::RoundedRect);
        let shape_idx = app.wb.sheet(0).textboxes.len() - 1;
        {
            let tb = &mut app.wb.sheets[0].textboxes[shape_idx];
            tb.text = "审批要点".into();
            tb.shadow = false;
            tb.fill = Some([0xDE, 0xEB, 0xF7]);
            tb.line = Some([0x2F, 0x55, 0x97]);
            tb.line_width_pt = 1.5;
        }

        // Reset focus cleanly to an ordinary cell below the pivot table with no object/sidebar active
        let ordinary_cell = (pivot_rect.2 + 2, 1);
        let blank_cell = (pivot_rect.2 + 2, 0);
        app.clear_canvas_focus();
        if let Some(slot) = app.active_non_ai_sidebar() {
            app.close_non_ai_sidebar(slot, CloseReason::Preempted);
        }
        app.pivot_ui.sidebar_dismissed_id = None;
        app.pivot_ui.active_pivot_id = None;
        app.sel = ordinary_cell;
        app.sel_end = ordinary_cell;
        app.doc.view.extra_sel.clear();
        app.doc.view.bump_extra_sel_rev();
        app.chrome.ribbon_tab = 1;
        app.set_zoom(zoom);

        let mut fx = Self {
            ctx,
            app,
            frame: eframe::Frame::_new_kittest(),
            screen: Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 920.0)),
            time: 1.0,
            pivot_id,
            pivot_rect,
            chart_idx,
            shape_idx,
            ordinary_cell,
            blank_cell,
            title_fill_sid,
            _env: env,
        };
        // Settle 2 full frames to populate `last_grid_hit` and `last_grid_origin`
        let _ = fx.settle(2);
        fx
    }

    fn run_full_frame(
        &mut self,
        events: Vec<egui::Event>,
        modifiers: Modifiers,
    ) -> egui::FullOutput {
        self.time += 0.05;
        let raw = egui::RawInput {
            screen_rect: Some(self.screen),
            time: Some(self.time),
            modifiers,
            events,
            ..Default::default()
        };
        let app = &mut *self.app;
        let frame = &mut self.frame;
        self.ctx
            .run(raw, |ctx| eframe::App::update(app, ctx, frame))
    }

    fn run_grid_frame(
        &mut self,
        events: Vec<egui::Event>,
        modifiers: Modifiers,
    ) -> egui::FullOutput {
        self.time += 0.04;
        let raw = egui::RawInput {
            screen_rect: Some(self.screen),
            time: Some(self.time),
            modifiers,
            events,
            ..Default::default()
        };
        let app = &mut self.app;
        self.ctx.run(raw, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        })
    }

    fn settle(&mut self, frames: usize) -> egui::FullOutput {
        let mut last = self.run_full_frame(vec![], Modifiers::NONE);
        for _ in 1..frames {
            last = self.run_full_frame(vec![], Modifiers::NONE);
        }
        last
    }

    fn grid_hit_origin(&self) -> (Pos2, Vec2, Pos2) {
        let snap = self
            .app
            .interaction
            .last_grid_hit
            .as_ref()
            .expect("full frame must record last_grid_hit");
        (snap.rect.min, snap.header, snap.rect.min + snap.header)
    }

    fn cell_center(&self, r: u32, c: u32) -> Pos2 {
        let (_, _, cell_origin) = self.grid_hit_origin();
        let (cols, rows) = self.app.view_axes();
        let (fr, fc) = self.app.wb.sheet(self.app.sheet_idx).freeze.unwrap_or((0, 0));
        let scroll = self.app.doc.view.scroll;
        let x =
            cell_origin.x + cols.pos(c) + cols.size(c) * 0.5 - if c >= fc { scroll.x } else { 0.0 };
        let y =
            cell_origin.y + rows.pos(r) + rows.size(r) * 0.5 - if r >= fr { scroll.y } else { 0.0 };
        egui::pos2(x, y)
    }

    fn col_header_center(&self, c: u32) -> Pos2 {
        let (rect_min, header, cell_origin) = self.grid_hit_origin();
        let (cols, _) = self.app.view_axes();
        let (_, fc) = self.app.wb.sheet(self.app.sheet_idx).freeze.unwrap_or((0, 0));
        let scroll_x = if c >= fc { self.app.doc.view.scroll.x } else { 0.0 };
        egui::pos2(
            cell_origin.x + cols.pos(c) + cols.size(c) * 0.5 - scroll_x,
            rect_min.y + header.y * 0.5,
        )
    }

    fn col_header_divider_pt(&self, c: u32, dx: f32) -> Pos2 {
        let (rect_min, header, cell_origin) = self.grid_hit_origin();
        let (cols, _) = self.app.view_axes();
        let (_, fc) = self.app.wb.sheet(self.app.sheet_idx).freeze.unwrap_or((0, 0));
        let scroll_x = if c >= fc { self.app.doc.view.scroll.x } else { 0.0 };
        egui::pos2(
            cell_origin.x + cols.pos(c) + cols.size(c) - scroll_x + dx,
            rect_min.y + header.y * 0.5,
        )
    }

    fn row_header_center(&self, r: u32) -> Pos2 {
        let (rect_min, header, cell_origin) = self.grid_hit_origin();
        let (_, rows) = self.app.view_axes();
        let (fr, _) = self.app.wb.sheet(self.app.sheet_idx).freeze.unwrap_or((0, 0));
        let scroll_y = if r >= fr { self.app.doc.view.scroll.y } else { 0.0 };
        egui::pos2(
            rect_min.x + header.x * 0.5,
            cell_origin.y + rows.pos(r) + rows.size(r) * 0.5 - scroll_y,
        )
    }

    fn row_header_divider_pt(&self, r: u32, dy: f32) -> Pos2 {
        let (rect_min, header, cell_origin) = self.grid_hit_origin();
        let (_, rows) = self.app.view_axes();
        let (fr, _) = self.app.wb.sheet(self.app.sheet_idx).freeze.unwrap_or((0, 0));
        let scroll_y = if r >= fr { self.app.doc.view.scroll.y } else { 0.0 };
        egui::pos2(
            rect_min.x + header.x * 0.5,
            cell_origin.y + rows.pos(r) + rows.size(r) - scroll_y + dy,
        )
    }

    fn chart_rect(&self, idx: usize) -> Rect {
        let (_, _, cell_origin) = self.grid_hit_origin();
        let (cols, rows) = self.app.view_axes();
        let ch = &self.app.wb.sheet(self.app.sheet_idx).charts[idx];
        let (r1, c1, r2, c2) = ch.anchor;
        let scroll = self.app.doc.view.scroll;
        let zoom = self.app.doc.view.zoom;
        let (fr, fc) = self.app.wb.sheet(self.app.sheet_idx).freeze.unwrap_or((0, 0));
        let x0 = cell_origin.x + cols.pos(c1) - if c1 >= fc { scroll.x } else { 0.0 };
        let y0 = cell_origin.y + rows.pos(r1) - if r1 >= fr { scroll.y } else { 0.0 };
        match ch.placement {
            sheetcore::charts::ChartPlacement::CellFit => {
                let x1 = cell_origin.x + cols.pos(c2) - if c2 >= fc { scroll.x } else { 0.0 };
                let y1 = cell_origin.y + rows.pos(r2) - if r2 >= fr { scroll.y } else { 0.0 };
                Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1))
            }
            sheetcore::charts::ChartPlacement::FreeSize {
                col_off,
                row_off,
                width_emu,
                height_emu,
            } => {
                let scale = zoom / (sheetcore::charts::EMU_PER_PX as f32);
                let fx = x0 + (col_off as f32) * scale;
                let fy = y0 + (row_off as f32) * scale;
                let w = ((width_emu as f32) * scale).max(8.0 * zoom);
                let h = ((height_emu as f32) * scale).max(8.0 * zoom);
                Rect::from_min_size(egui::pos2(fx, fy), egui::Vec2::new(w, h))
            }
        }
    }

    fn shape_rect(&self, idx: usize) -> Rect {
        let (_, _, cell_origin) = self.grid_hit_origin();
        let tb = &self.app.wb.sheet(self.app.sheet_idx).textboxes[idx];
        let (x, y, w, h) = self.app.tb_rect_px(tb);
        let scroll = self.app.doc.view.scroll;
        Rect::from_min_size(
            egui::pos2(cell_origin.x + x - scroll.x, cell_origin.y + y - scroll.y),
            Vec2::new(w, h),
        )
    }

    fn park_pointer(&mut self) {
        let _ = self.run_full_frame(
            vec![egui::Event::PointerMoved(egui::pos2(4.0, 4.0))],
            Modifiers::NONE,
        );
    }

    fn click_pos(&mut self, pos: Pos2, mods: Modifiers) -> egui::FullOutput {
        // Space out distinct single clicks so egui never coalesces consecutive single clicks into a double-click.
        self.time += 0.45;
        let _ = self.run_full_frame(vec![egui::Event::PointerMoved(pos)], mods);
        let _ = self.run_full_frame(
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: mods,
                },
            ],
            mods,
        );
        self.run_full_frame(
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: mods,
                },
            ],
            mods,
        )
    }

    fn click_pos_with_jitter(
        &mut self,
        pos: Pos2,
        jitter: Vec2,
        mods: Modifiers,
    ) -> egui::FullOutput {
        self.time += 0.45;
        let _ = self.run_full_frame(vec![egui::Event::PointerMoved(pos)], mods);
        let _ = self.run_full_frame(
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: mods,
                },
            ],
            mods,
        );
        let rel = pos + jitter;
        let _ = self.run_full_frame(vec![egui::Event::PointerMoved(rel)], mods);
        self.run_full_frame(
            vec![
                egui::Event::PointerMoved(rel),
                egui::Event::PointerButton {
                    pos: rel,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: mods,
                },
            ],
            mods,
        )
    }

    fn double_click_pos(&mut self, pos: Pos2, mods: Modifiers) -> egui::FullOutput {
        // Gap > double-click timeout before click #1; fast interval (0.04s) between click #1 and click #2.
        self.time += 0.50;
        let mut last = self.run_full_frame(vec![egui::Event::PointerMoved(pos)], mods);
        for _ in 0..2 {
            let _ = self.run_full_frame(
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: true,
                        modifiers: mods,
                    },
                ],
                mods,
            );
            last = self.run_full_frame(
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: false,
                        modifiers: mods,
                    },
                ],
                mods,
            );
        }
        last
    }

    fn drag_full(&mut self, from: Pos2, to: Pos2, mods: Modifiers) -> egui::FullOutput {
        self.time += 0.45;
        let mid = egui::pos2((from.x + to.x) * 0.5, (from.y + to.y) * 0.5);
        let _ = self.run_full_frame(vec![egui::Event::PointerMoved(from)], mods);
        let _ = self.run_full_frame(
            vec![
                egui::Event::PointerMoved(from),
                egui::Event::PointerButton {
                    pos: from,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: mods,
                },
            ],
            mods,
        );
        let _ = self.run_full_frame(vec![egui::Event::PointerMoved(mid)], mods);
        let _ = self.run_full_frame(vec![egui::Event::PointerMoved(to)], mods);
        self.run_full_frame(
            vec![
                egui::Event::PointerMoved(to),
                egui::Event::PointerButton {
                    pos: to,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: mods,
                },
            ],
            mods,
        )
    }

    fn press_key(&mut self, key: Key, mods: Modifiers) -> egui::FullOutput {
        // Pair press + release so egui `keys_down` never stays stuck and turns later presses into `repeat: true`.
        self.run_full_frame(vec![key_ev(key, true, mods), key_ev(key, false, mods)], mods)
    }

    /// Count how many non-AI right sidebars are simultaneously open.
    fn open_non_ai_sidebars(&self) -> Vec<RightSidebarSlot> {
        let all = [
            RightSidebarSlot::Files,
            RightSidebarSlot::Comments,
            RightSidebarSlot::ChartStudio,
            RightSidebarSlot::ShapeStudio,
            RightSidebarSlot::PivotFields,
            RightSidebarSlot::VersionHistory,
            RightSidebarSlot::Recovery,
        ];
        all.into_iter()
            .filter(|&slot| self.app.is_non_ai_sidebar_open(slot))
            .collect()
    }

    fn assert_single_sidebar_slot(&self, expected: Option<RightSidebarSlot>, step: &str) {
        let open = self.open_non_ai_sidebars();
        assert!(
            open.len() <= 1,
            "[{step}] 同一时刻至多只能有一个非 AI 右侧栏处于打开态: open={open:?}"
        );
        assert_eq!(
            open.first().copied(),
            expected,
            "[{step}] 右侧栏实际打开集合不符合预期: open={open:?}, expected={expected:?}"
        );
        assert_eq!(
            self.app.active_non_ai_sidebar(), expected,
            "[{step}] active_non_ai_sidebar 必须与实际打开槽位一致"
        );
        assert_eq!(
            self.app.center_chrome_key().non_ai_sidebar, expected,
            "[{step}] CenterChromeKey.non_ai_sidebar 必须与单一槽位同步"
        );
    }

    fn assert_context_tabs(
        &self,
        chart: bool,
        pivot_analyze: bool,
        pivot_design: bool,
        drawing: bool,
        step: &str,
    ) {
        use crate::ribbon::ui::context_tab_visible;
        assert_eq!(
            context_tab_visible(&self.app, "TabSetChartTools"),
            chart,
            "[{step}] TabSetChartTools"
        );
        assert_eq!(
            context_tab_visible(&self.app, "TabSetPivotAnalyze"),
            pivot_analyze,
            "[{step}] TabSetPivotAnalyze"
        );
        assert_eq!(
            context_tab_visible(&self.app, "TabSetPivotDesign"),
            pivot_design,
            "[{step}] TabSetPivotDesign"
        );
        assert_eq!(
            context_tab_visible(&self.app, "TabSetDrawingTools"),
            drawing,
            "[{step}] TabSetDrawingTools"
        );
        assert!(
            !context_tab_visible(&self.app, "TabSetTableTools"),
            "[{step}] TabSetTableTools"
        );
        assert!(
            !context_tab_visible(&self.app, "TabSetSparklineTools"),
            "[{step}] TabSetSparklineTools"
        );
    }
}

/// Shared Fixture B: 11,738-row alternating financial ledger producing 5,869 disjoint blank
/// selection rectangles via the real Go To Blanks (`SpecialTarget::Blanks`) path.
struct FragmentedSelectionFixture {
    ctx: egui::Context,
    app: Box<SheetApp>,
    frame: eframe::Frame,
    screen: Rect,
    time: f64,
    total_rows: u32,
    expected_blanks: usize,
    row_amount: f64,
    /// Must stay the LAST field so `app`/`ctx` drop before `TestEnv` releases `ENV_LOCK`.
    _env: crate::test_env::TestEnv,
}

impl FragmentedSelectionFixture {
    fn new(tag: &str) -> Self {
        let env = crate::test_env::TestEnv::new(tag);
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        crate::clear_test_clipboard();

        let ctx = egui::Context::default();
        install_fonts(&ctx);

        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.prefs.name_onboarded = true;
        app.app.autosave = false;

        // 11,738 rows alternating populated/blank (exact real-world financial ledger scale):
        // even rows hold 20,000.25 -> 5,869 blanks filled with `=A1` sum to 117,381,467.25
        // ("1亿1738万1467.25" with Chinese unit separators).
        let total_rows = 11_738u32;
        let expected_blanks = (total_rows / 2) as usize;
        let row_amount = 20_000.25_f64;
        {
            let sh = app.wb.sheet_mut(0);
            sh.name = "万行总账明细".into();
            for r in (0..total_rows).step_by(2) {
                sh.set(r, 0, cell_num(row_amount));
                sh.set(r, 1, cell_text("已对账"));
            }
            // Non-overlapping DV / hyperlink / merge in column D so predicate queries exercise
            // real non-empty collections via SelectionIndex.
            sh.dv.push(sheetcore::dv::DataValidation {
                ranges: vec![(0, 3, total_rows - 1, 3)],
                kind: sheetcore::dv::DvKind::Whole,
                op: sheetcore::dv::DvOp::Between,
                f1: "1".into(),
                f2: "100".into(),
                ..Default::default()
            });
            sh.hyperlinks.insert(
                (10, 3),
                sheetcore::hyperlinks::Hyperlink {
                    target: "https://example.com".into(),
                    external: true,
                    ..Default::default()
                },
            );
            sh.merges.merge_range(10, 3, 11, 3);
        }

        // Real Go To Blanks on A1:A11738 -> 5,869 disjoint rects (primary + 5,868 extra_sel)
        app.sel = (0, 0);
        app.sel_end = (total_rows - 1, 0);
        app.doc.view.extra_sel.clear();
        app.select_special(crate::wps_menus::SpecialTarget::Blanks);
        assert_eq!(app.sel, (1, 0), "Go To Blanks first target must be A2");
        assert_eq!(app.sel_end, (1, 0));
        assert_eq!(
            app.doc.view.extra_sel.len(),
            expected_blanks - 1,
            "Go To Blanks must populate 5,868 disjoint extra_sel rects"
        );

        let mut fx = Self {
            ctx,
            app,
            frame: eframe::Frame::_new_kittest(),
            screen: Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0)),
            time: 1.0,
            total_rows,
            expected_blanks,
            row_amount,
            _env: env,
        };
        let _ = fx.run_full_frame(vec![], Modifiers::NONE);
        fx
    }

    fn run_full_frame(
        &mut self,
        events: Vec<egui::Event>,
        modifiers: Modifiers,
    ) -> egui::FullOutput {
        self.time += 0.05;
        let raw = egui::RawInput {
            screen_rect: Some(self.screen),
            time: Some(self.time),
            modifiers,
            events,
            ..Default::default()
        };
        let app = &mut *self.app;
        let frame = &mut self.frame;
        self.ctx
            .run(raw, |ctx| eframe::App::update(app, ctx, frame))
    }

    fn cell_center(&self, r: u32, c: u32) -> Pos2 {
        let snap = self
            .app
            .interaction
            .last_grid_hit
            .as_ref()
            .expect("full frame must record last_grid_hit");
        let (cols, rows) = self.app.view_axes();
        let scroll = self.app.doc.view.scroll;
        egui::pos2(
            snap.body.x + cols.pos(c) + cols.size(c) * 0.5 - scroll.x,
            snap.body.y + rows.pos(r) + rows.size(r) * 0.5 - scroll.y,
        )
    }

    fn click_pos(&mut self, pos: Pos2, button: PointerButton) -> egui::FullOutput {
        self.time += 0.45;
        let _ = self.run_full_frame(vec![egui::Event::PointerMoved(pos)], Modifiers::NONE);
        let _ = self.run_full_frame(
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            Modifiers::NONE,
        );
        self.run_full_frame(
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            Modifiers::NONE,
        )
    }
}

// ============================================================================
// Contract Test 1: Merged selection closure + frozen highlight + whole-col copy
// ============================================================================

#[test]
fn interaction_contract_merge_ctrl_copy_preserves_all_blocks_on_paste() {
    let mut fx = DirtyFinanceSheetFixture::new("merge-ctrl-paste", 1.);
    let ctrl = Modifiers { ctrl: true, command: true, ..Default::default() };
    let sh = fx.app.wb.sheet_mut(0);
    for r in [9, 11, 13] {
        sh.set(r, 2, cell_num(r as f64));
        sh.merge_range(r, 2, r + 1, 3);
        sh.merge_range(r, 5, r + 1, 6);
    }
    fx.settle(2);
    for r in [9, 11, 13] {
        fx.click_pos(fx.cell_center(r, 2), if r == 9 { Modifiers::NONE } else { ctrl });
    }
    assert_eq!(fx.app.sel_rects(), vec![(9, 2, 10, 3), (11, 2, 12, 3), (13, 2, 14, 3)]);
    fx.press_key(Key::C, ctrl);
    let stamp = fx.app.clipboard.clip_stamp.clone().expect("multi-area clipboard");
    fx.click_pos(fx.cell_center(9, 5), Modifiers::NONE);
    fx.run_full_frame(vec![egui::Event::Paste(stamp)], ctrl);
    for r in [9, 11, 13] {
        let sh = fx.app.wb.sheet(0);
        assert_eq!(sh.value(r, 5), Value::Number(r as f64));
        assert_eq!(sh.merge_at(r, 5), Some((r, 5, r + 1, 6)));
    }
}

#[test]
fn interaction_contract_merge_jump_replaces_selection_only_on_success() {
    let mut fx = DirtyFinanceSheetFixture::new("merge-jump-replace", 1.0);
    let sh = fx.app.wb.sheet_mut(0);
    sh.unmerge_range(0, 0, 0, 5);
    sh.set(0, 0, cell_num(10.));
    sh.set(1, 0, cell_num(20.));
    sh.set(1, 1, cell_num(30.));
    sh.set(1, 2, Cell::default());
    sh.merge_range(1, 1, 1, 2);
    sh.filter = None;
    fx.settle(2);
    let ctrl = Modifiers { ctrl: true, command: true, ..Default::default() };
    let reverse = |fx: &mut DirtyFinanceSheetFixture| {
        fx.drag_full(fx.cell_center(1, 1), fx.cell_center(0, 0), Modifiers::NONE);
        assert_eq!(fx.app.sel_rect(), (0, 0, 1, 2));
        assert!(fx.app.interaction.nav_rect.is_some());
    };
    for (key, mods) in [(Key::Home, Modifiers::NONE), (Key::ArrowLeft, ctrl)] {
        reverse(&mut fx);
        fx.press_key(key, mods);
        assert_eq!(fx.app.sel_rect(), (1, 0, 1, 0), "{key:?} 应仅选中 A2");
        assert!(fx.app.interaction.nav_rect.is_none());
    }
    reverse(&mut fx);
    let before = (fx.app.sel, fx.app.sel_end, fx.app.interaction.nav_rect);
    let mut protection = sheetcore::protection::SheetProtection::new_with_password("pw");
    protection.perms.select_locked = false;
    protection.perms.select_unlocked = false;
    fx.app.wb.sheet_mut(0).protection = Some(protection);
    for mods in [Modifiers::NONE, ctrl, Modifiers::SHIFT] {
        fx.press_key(Key::Home, mods);
        assert_eq!((fx.app.sel, fx.app.sel_end, fx.app.interaction.nav_rect), before);
    }
    fx.app.wb.sheet_mut(0).protection = None;
    fx.press_key(Key::Home, ctrl);
    assert_eq!(fx.app.sel_rect(), (0, 0, 0, 0));
    fx.press_key(Key::Delete, Modifiers::NONE);
    let sh = fx.app.wb.sheet(0);
    assert_eq!(sh.value(0, 0), Value::Empty);
    assert_eq!(sh.value(1, 0), Value::Number(20.));
    assert_eq!(sh.value(1, 1), Value::Number(30.));
    assert_eq!(sh.merge_at(1, 2), Some((1, 1, 1, 2)));
    assert!(fx.app.apply_undo(false));
    assert_eq!(fx.app.wb.sheet(0).value(0, 0), Value::Number(10.));
}

#[test]
fn interaction_contract_merge_shift_shrinks_across_entire_edge() {
    let mut fx = DirtyFinanceSheetFixture::new("merge-shrink-edge", 1.0);
    let sh = fx.app.wb.sheet_mut(0);
    sh.merge_range(9, 2, 9, 3); // C10:D10，移动的尾角在第 11 行
    sh.merge_range(9, 5, 10, 5); // F10:F11，移动的尾角在 G 列
    fx.settle(2);
    for (from, to, key, expected) in [
        ((9, 1), (10, 3), Key::ArrowLeft, (9, 1, 10, 1)),
        ((9, 4), (10, 2), Key::ArrowRight, (9, 4, 10, 4)),
        ((8, 5), (10, 6), Key::ArrowUp, (8, 5, 8, 6)),
        ((11, 5), (9, 6), Key::ArrowDown, (11, 5, 11, 6)),
    ] {
        fx.drag_full(fx.cell_center(from.0, from.1), fx.cell_center(to.0, to.1), Modifiers::NONE);
        assert_eq!(fx.app.sel_rect(), grid::normalize_cell_rect(from, to));
        fx.press_key(key, Modifiers::SHIFT);
        assert_eq!(fx.app.sel, from);
        assert_eq!(fx.app.sel_rect(), expected, "{key:?} 应一次越过整条边上的合并块");
    }
    // C10:D10 跨过锚点 C9 所在列，退到 C11 时仍须高亮 D 列，下一步能继续向左。
    fx.drag_full(fx.cell_center(8, 2), fx.cell_center(10, 3), Modifiers::NONE);
    fx.press_key(Key::ArrowLeft, Modifiers::SHIFT);
    assert_eq!(fx.app.sel_rect(), (8, 2, 10, 3));
    assert_eq!(fx.app.sel_end, (10, 2));
    fx.press_key(Key::ArrowLeft, Modifiers::SHIFT);
    assert_eq!(fx.app.sel_rect(), (8, 1, 10, 3));
}

#[test]
fn interaction_contract_reverse_merge_survives_sheet_switch() {
    let mut fx = DirtyFinanceSheetFixture::new("merge-sheet-switch", 1.0);
    fx.app.wb.sheet_mut(0).merge_range(11, 2, 11, 3);
    fx.drag_full(fx.cell_center(11, 2), fx.cell_center(9, 1), Modifiers::NONE);
    assert_eq!(fx.app.sel_rect(), (9, 1, 11, 3));
    let ctrl = Modifiers { ctrl: true, command: true, ..Default::default() };
    fx.press_key(Key::PageDown, ctrl);
    assert_eq!(fx.app.sheet_idx, 1);
    assert!(fx.app.interaction.nav_rect.is_none());
    fx.press_key(Key::PageUp, ctrl);
    assert_eq!(fx.app.sheet_idx, 0);
    assert_eq!((fx.app.sel, fx.app.sel_end), ((11, 2), (9, 1)));
    assert_eq!(fx.app.sel_rect(), (9, 1, 11, 3));
    fx.press_key(Key::PageDown, Modifiers::SHIFT);
    let paged = fx.app.sel_rect();
    assert!(paged.2 > 11 && paged.3 >= 3, "分页扩选不能截断起始合并块 {paged:?}");
    fx.press_key(Key::PageUp, Modifiers::SHIFT);
    assert_eq!(fx.app.sel_rect(), (9, 1, 11, 3));
    fx.press_key(Key::Home, Modifiers::SHIFT);
    assert_eq!(fx.app.sel_rect(), (9, 0, 11, 3), "扩至 A10 后仍须包括 D 列");
    fx.press_key(Key::Home, Modifiers { shift: true, ..ctrl });
    assert_eq!(fx.app.sel_rect(), (0, 0, 11, 5), "Ctrl+Shift+Home 应闭合 A1:F1 标题");
    fx.app.wb.sheet_mut(0).merge_range(9, 7, 299, 7);
    fx.app.navigate_grid_to((9, 7), false);
    fx.press_key(Key::PageDown, Modifiers::NONE);
    assert_eq!(fx.app.sel, (300, 7), "PageDown must leave a merge taller than the viewport");
    fx.press_key(Key::PageUp, Modifiers::NONE);
    assert_eq!(fx.app.sel, (9, 7), "PageUp must land on the anchor");
}

#[test]
fn interaction_contract_reverse_merge_goto_blanks_fill_and_no_match() {
    let mut fx = DirtyFinanceSheetFixture::new("contract-reverse-merge-goto", 1.0);
    // B10:D12 的右下角为 C12:D12，D10:D11 是反向选区闭合后才覆盖的空格。
    let sh = fx.app.wb.sheet_mut(0);
    for r in 9..=11 {
        for c in 1..=2 {
            sh.set(r, c, cell_num(1.0));
        }
    }
    sh.merge_range(11, 2, 11, 3);
    let from = fx.cell_center(11, 2);
    let to = fx.cell_center(9, 1);
    fx.drag_full(from, to, Modifiers::NONE);
    assert_eq!(fx.app.sel_rect(), (9, 1, 11, 3));
    assert_eq!(fx.app.sel, (11, 2));
    let before = (fx.app.sel, fx.app.sel_end, fx.app.interaction.nav_rect);
    fx.app.select_special(crate::wps_menus::SpecialTarget::Formulas);
    assert_eq!((fx.app.sel, fx.app.sel_end, fx.app.interaction.nav_rect), before);
    fx.app.select_special(crate::wps_menus::SpecialTarget::Blanks);
    assert_eq!(fx.app.sel_rects(), vec![(9, 3, 10, 3)]);
    assert!(fx.app.interaction.nav_rect.is_none());

    fx.app.begin_edit(Some("42".into()));
    fx.run_full_frame(vec![], Modifiers::NONE);
    fx.press_key(Key::Enter, Modifiers { ctrl: true, command: true, ..Default::default() });
    let sh = fx.app.wb.sheet(0);
    for r in 9..=10 {
        assert_eq!(sh.value(r, 3), Value::Number(42.));
    }
    assert_eq!(sh.value(11, 2), Value::Number(1.));
    assert_eq!(sh.merge_at(11, 3), Some((11, 2, 11, 3)));
    assert!(fx.app.apply_undo(false));
    for r in 9..=10 {
        assert_eq!(fx.app.wb.sheet(0).value(r, 3), Value::Empty);
    }
}

#[test]
fn interaction_contract_dirty_sheet_merge_freeze_and_whole_col_copy() {
    let mut fx = DirtyFinanceSheetFixture::new("contract-merge-freeze-col-copy", 1.0);
    let shift = Modifiers {
        shift: true,
        ..Default::default()
    };

    // 1) Drag selection across vertical merges A3:A5 -> A6:A8 must enclose full merge closure (2..=7)
    let a3 = fx.cell_center(2, 0);
    let a6_top = fx.cell_center(5, 0);
    let _ = fx.drag_full(a3, a6_top, Modifiers::NONE);
    assert_eq!(
        fx.app.sel_rect(),
        (2, 0, 7, 0),
        "拖选跨入末尾纵向合并格 A6:A8 首行时必须完整闭合到 A3:A8"
    );

    // 2) Shift+Click from A3:A5 to an interior cell A7 (row 6, col 0) of A6:A8 closes cleanly
    let _ = fx.click_pos(a3, Modifiers::NONE);
    assert_eq!(fx.app.sel_rects(), vec![(2, 0, 4, 0)]);
    let a7 = fx.cell_center(6, 0);
    let _ = fx.click_pos(a7, shift);
    assert_eq!(
        fx.app.sel_rect(),
        (2, 0, 7, 0),
        "Shift+点击合并格内部子格 A7 应完整包住 A3:A8"
    );

    // 3) Shift+ArrowDown / Shift+ArrowUp across vertical merges A3:A5 <-> A6:A8
    let _ = fx.click_pos(a3, Modifiers::NONE);
    let _ = fx.press_key(Key::ArrowDown, shift);
    assert_eq!(
        fx.app.sel_rect(),
        (2, 0, 7, 0),
        "Shift+Down 应一次完整跨入下方合并块 A6:A8"
    );
    let _ = fx.press_key(Key::ArrowUp, shift);
    assert_eq!(
        fx.app.sel_rects(),
        vec![(2, 0, 4, 0)],
        "Shift+Up 应平滑回缩回起始合并块 A3:A5"
    );

    // 4) Frozen row 1 (containing merged title A1:F1 with colored fill) selection tint & border
    //    must render ABOVE frozen pane background even after vertical scroll!
    let pal = theme::palette();
    let accent = pal.accent;
    let grid_bg = pal.grid_bg;
    let expected_tint = accent.gamma_multiply(match pal.theme {
        theme::AppTheme::HighContrast => 0.22,
        theme::AppTheme::Dark => 0.18,
        _ => 0.13,
    });
    assert!(fx.app.select_axis_header(0, false, false, false));
    fx.app.doc.view.scroll.y = 260.0;
    let out_frozen_row = fx.run_grid_frame(vec![], Modifiers::NONE);
    let (_, rows_ax) = fx.app.view_axes();
    let body_y = HEAD_H + rows_ax.pos(1);
    let rects = collect_clipped_rects(&out_frozen_row.shapes);
    let last_frozen_bg = rects
        .iter()
        .enumerate()
        .rev()
        .find(|(_, (clip, r, fill, _))| {
            *fill == grid_bg
                && clip.top() >= HEAD_H - 0.5
                && clip.bottom() <= body_y + 0.5
                && r.height() >= 10.0
        })
        .map(|(i, _)| i)
        .expect("冻结首行必须绘制冻结底色");
    let frozen_tint = rects
        .iter()
        .enumerate()
        .find(|(_, (clip, _, fill, _))| {
            *fill == expected_tint
                && clip.top() >= HEAD_H - 0.5
                && clip.bottom() <= body_y + 0.5
        })
        .map(|(i, _)| i);
    assert!(
        frozen_tint.is_some_and(|i| i > last_frozen_bg),
        "冻结首行选中高亮必须绘制在冻结底色之后（bg={last_frozen_bg}, tint={frozen_tint:?}）"
    );
    assert!(
        rects.iter().any(|(clip, r, fill, stroke)| {
            let is_border = (*fill == accent && (r.width() <= 2.5 || r.height() <= 2.5))
                || (stroke.color == accent && stroke.width >= 1.5);
            is_border && clip.top() >= HEAD_H - 0.5 && clip.bottom() <= body_y + 0.5
        }),
        "深度滚动后冻结首行的绿色选区外框必须仍可见"
    );
    fx.app.doc.view.scroll.y = 0.0;

    // 5) Whole-column A copy/paste (containing straddling title merge A1:F1 + contained vertical
    //    merges A3:A5, A6:A8 + formula A10=`=A9*3`) to free column N (col 13), with Undo/Redo
    let _ = fx.settle(1);
    let col_a_hdr = fx.col_header_center(0);
    let _ = fx.click_pos(col_a_hdr, Modifiers::NONE);
    assert_eq!(
        fx.app.sel_rect(),
        (0, 0, MAX_ROWS - 1, 0),
        "点击 A 列头选中整列不得被跨列标题 A1:F1 横向外扩"
    );
    fx.app.clip_copy(false, &fx.ctx);
    let clip = fx
        .app
        .clipboard
        .clip
        .as_ref()
        .expect("含跨列合并 A1:F1 与列内合并的整列复制必须成功");
    assert_eq!(
        clip.merges,
        vec![(2, 0, 4, 0), (5, 0, 7, 0)],
        "整列剪贴板应仅保留列内完整合并 A3:A5 与 A6:A8，跳过跨列合并 A1:F1"
    );

    fx.app.sel = (0, 13);
    fx.app.sel_end = (MAX_ROWS - 1, 13);
    fx.app.clip_paste(false, None);
    assert_eq!(
        fx.app.wb.sheet(0).value(0, 13),
        Value::Text("2026年度财务经营汇总".into())
    );
    assert_eq!(fx.app.wb.sheet(0).style_of(0, 13), fx.title_fill_sid);
    assert!(
        fx.app.wb.sheet(0).merge_at(0, 13).is_none(),
        "跨列标题合并不得在目标列 N 生成畸形合并"
    );
    assert_eq!(fx.app.wb.sheet(0).value(2, 13), Value::Text("华东区".into()));
    assert_eq!(
        fx.app.wb.sheet(0).merge_at(2, 13),
        Some((2, 13, 4, 13)),
        "列内合并 A3:A5 应完整粘贴为 N3:N5"
    );
    assert_eq!(
        fx.app.wb.sheet(0).merge_at(5, 13),
        Some((5, 13, 7, 13)),
        "列内合并 A6:A8 应完整粘贴为 N6:N8"
    );
    assert_eq!(fx.app.wb.sheet(0).value(8, 13), Value::Number(120.0));
    assert_eq!(
        fx.app.wb.sheet(0).formula_of(9, 13),
        Some("=N9*3"),
        "整列粘贴应正确平移公式引用"
    );
    assert_eq!(fx.app.wb.sheet(0).value(9, 13), Value::Number(360.0));
    assert_eq!(
        fx.app.wb.sheet(0).merge_at(0, 0),
        Some((0, 0, 0, 5)),
        "源跨列合并 A1:F1 必须保持完好"
    );

    // Undo / Redo roundtrip
    fx.app.do_undo(false);
    assert_eq!(fx.app.wb.sheet(0).value(0, 13), Value::Empty);
    assert!(fx.app.wb.sheet(0).merge_at(2, 13).is_none());
    fx.app.do_undo(true);
    assert_eq!(
        fx.app.wb.sheet(0).value(0, 13),
        Value::Text("2026年度财务经营汇总".into())
    );
    assert_eq!(fx.app.wb.sheet(0).merge_at(2, 13), Some((2, 13, 4, 13)));
}

// ============================================================================
// Contract Test 2: 125% zoom symmetric ±4px divider dblclick autofit + General display
// ============================================================================

#[test]
fn interaction_contract_dirty_sheet_zoom_divider_autofit_and_general_display() {
    let mut fx = DirtyFinanceSheetFixture::new("contract-zoom-divider-general", 1.25);
    assert!((fx.app.doc.view.zoom - 1.25).abs() < 1e-4);

    let out_before = fx.settle(2);
    let (_, _, cell_origin) = fx.grid_hit_origin();
    let (cols_z, _) = fx.app.view_axes();
    let col_x = |c: u32| cell_origin.x + cols_z.pos(c);
    let col_end = |c: u32| cell_origin.x + cols_z.pos(c) + cols_z.size(c);

    let all_texts = collect_text_rects(&out_before.shapes);
    let texts_in_col = |texts: &[(String, Rect)], x0: f32, x1: f32| -> Vec<String> {
        texts
            .iter()
            .filter(|(_, r)| {
                r.center().x >= x0 && r.center().x <= x1 && r.top() >= cell_origin.y - 4.0
            })
            .map(|(t, _)| t.clone())
            .collect()
    };

    // 1) Narrow General column C at 125% zoom: exact rounding without ### and without float tail noise
    let col_c_texts = texts_in_col(&all_texts, col_x(2), col_end(2));
    assert!(
        col_c_texts.iter().any(|t| t.starts_with("3.33")),
        "125% 缩放下窄列常规小数 10/3 应自动收起而非显示 ###: {col_c_texts:?}"
    );
    assert!(
        col_c_texts.iter().any(|t| t.starts_with("14.2")),
        "125% 缩放下多段常规格式 100/7 应自动收起: {col_c_texts:?}"
    );
    assert!(
        col_c_texts.iter().any(|t| t == "0.3"),
        "0.1+0.2 必须精确渲染为 0.3 而非浮点尾噪 0.30000000000000004: {col_c_texts:?}"
    );
    assert!(
        !col_c_texts.iter().any(|t| t.contains('#')),
        "常规格式数字列不得出现 ###: {col_c_texts:?}"
    );
    assert!(
        !col_c_texts.iter().any(|t| t.contains("00000000000") || t.ends_with("3335")),
        "常规格式不得泄漏浮点尾噪: {col_c_texts:?}"
    );

    // Wide General column G: exact 15 significant digits without ### or float noise
    let col_g_texts = texts_in_col(&all_texts, col_x(6), col_end(6));
    assert!(
        col_g_texts.iter().any(|t| t == "3.33333333333333"),
        "宽列常规 10/3 应精确保留 15 位有效数字: {col_g_texts:?}"
    );
    assert!(
        col_g_texts.iter().any(|t| t == "0.3"),
        "宽列 0.1+0.2 应显示 0.3: {col_g_texts:?}"
    );
    assert!(!col_g_texts.iter().any(|t| t.contains('#')));

    // WPS 万元 format column E renders formatted 万元 values cleanly
    let col_e_texts = texts_in_col(&all_texts, col_x(4), col_end(4));
    assert!(
        col_e_texts.iter().any(|t| t == "12.3万元"),
        "WPS 万元格式应正确渲染 12.3万元: {col_e_texts:?}"
    );

    // Narrow explicit-format column D initially displays ###
    let col_d_before = texts_in_col(&all_texts, col_x(3), col_end(3));
    assert!(
        col_d_before.iter().any(|t| t.starts_with('#')),
        "窄列显式 6 位小数自适应前应显示 ###: {col_d_before:?}"
    );

    // 2) At 125% zoom, double-click Col D's divider on the LEFT side (-4px) -> autofits Col D
    let w_d_orig = fx.app.wb.sheet(0).cols.size(3);
    let div_d_left = fx.col_header_divider_pt(3, -4.0);
    let _ = fx.double_click_pos(div_d_left, Modifiers::NONE);
    let w_d_left_fit = fx.app.wb.sheet(0).cols.size(3);
    assert!(
        w_d_left_fit > 140.0,
        "125% 缩放下双击列 D 分隔线左侧 -4px 必须触发自适应扩宽，实际={w_d_left_fit}"
    );
    let out_d_fit = fx.settle(1);
    let (cols_after_d, _) = fx.app.view_axes();
    let d_x0 = cell_origin.x + cols_after_d.pos(3);
    let d_x1 = d_x0 + cols_after_d.size(3);
    let col_d_after = texts_in_col(&collect_text_rects(&out_d_fit.shapes), d_x0, d_x1);
    assert!(
        col_d_after.iter().any(|t| t == "1,234,567.890123"),
        "列 D 左侧 -4px 双击自适应后应完整展示显式大数: {col_d_after:?}"
    );
    assert!(!col_d_after.iter().any(|t| t.contains('#')));

    // Undo restores Col D back to original narrow width 48px
    assert!(fx.app.apply_undo(false));
    assert!((fx.app.wb.sheet(0).cols.size(3) - w_d_orig).abs() < 0.2);
    let _ = fx.settle(1);

    // 3) At 125% zoom, double-click Col D's divider on the RIGHT side (+4px) -> symmetric autofit!
    let div_d_right = fx.col_header_divider_pt(3, 4.0);
    let _ = fx.double_click_pos(div_d_right, Modifiers::NONE);
    let w_d_right_fit = fx.app.wb.sheet(0).cols.size(3);
    assert!(
        (w_d_right_fit - w_d_left_fit).abs() < 1.0 && w_d_right_fit > 140.0,
        "125% 缩放下双击分隔线右侧 +4px 必须与左侧 -4px 对称生效（left={w_d_left_fit}, right={w_d_right_fit}）"
    );

    // Undo again to test non-contiguous multi-column autofit at 125% zoom
    assert!(fx.app.apply_undo(false));
    assert!((fx.app.wb.sheet(0).cols.size(3) - w_d_orig).abs() < 0.2);
    let _ = fx.settle(1);

    // 4) Non-contiguous multi-column selection {Col D (3), Col F (5)} via real header Ctrl+Click,
    //    then double-click Col D's divider at +4px -> BOTH Col D and Col F autofit while Col E stays unchanged!
    let ctrl = Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let w_e_before = fx.app.wb.sheet(0).cols.size(4);
    let w_f_before = fx.app.wb.sheet(0).cols.size(5);
    let hdr_d = fx.col_header_center(3);
    let hdr_f = fx.col_header_center(5);
    let _ = fx.click_pos(hdr_d, Modifiers::NONE);
    let _ = fx.click_pos(hdr_f, ctrl);
    let mut sel_cols: Vec<u32> = fx
        .app
        .sel_rects()
        .into_iter()
        .filter(|&(r1, _, r2, _)| r1 == 0 && r2 >= 1_000_000)
        .map(|(_, c1, _, _)| c1)
        .collect();
    sel_cols.sort_unstable();
    assert_eq!(sel_cols, vec![3, 5], "Ctrl+点列头应选中非连续整列 D 与 F");

    let div_d_multi = fx.col_header_divider_pt(3, 4.0);
    let _ = fx.double_click_pos(div_d_multi, Modifiers::NONE);
    assert!(
        fx.app.wb.sheet(0).cols.size(3) > 140.0,
        "非连续多列自适应应扩宽列 D: {}",
        fx.app.wb.sheet(0).cols.size(3)
    );
    assert!(
        fx.app.wb.sheet(0).cols.size(5) > w_f_before + 40.0,
        "非连续多列自适应应同步扩宽列 F: before={w_f_before}, after={}",
        fx.app.wb.sheet(0).cols.size(5)
    );
    assert!(
        (fx.app.wb.sheet(0).cols.size(4) - w_e_before).abs() < 0.2,
        "未选中的中间列 E 宽度必须保持不变: before={w_e_before}, after={}",
        fx.app.wb.sheet(0).cols.size(4)
    );
}

#[test]
fn interaction_contract_column_divider_autofit_fits_tabular_formula_amounts() {
    let mut fx = DirtyFinanceSheetFixture::new("contract-tabular-autofit", 1.0);
    fx.app.app.prefs.tabular_nums = true;
    let si = fx.app.wb.sheets.len();
    let mut sh = Sheet::new("金额汇总");
    sh.set(0, 0, cell_text("A"));
    sh.set(1, 0, cell_text("A"));
    sh.set(0, 1, cell_num(8371.92));
    sh.set(1, 1, cell_num(7137.46));
    // 这笔金额的位数上界与 C3 同分，实际显示少一位。
    sh.set(1, 2, cell_num(9999.90));
    sh.set(2, 2, cell_formula("=SUMIFS(B1:B2,A1:A2,\"A\")"));
    sh.set(2, 3, cell_formula("=C3+331236.10"));
    for col in [2, 3] {
        let sid = fx.app.wb.styles.intern(CellStyle {
            format: "#,##0.00".into(),
            size: 11.0,
            bold: col == 3,
            ..Default::default()
        });
        sh.set_style(2, col, sid);
        if col == 2 {
            sh.set_style(1, col, sid);
        }
        sh.cols.set(col, 52.0);
    }
    fx.app.wb.sheets.push(sh);
    sheetcore::formula::recalc_all(&mut fx.app.wb);
    assert!(fx.app.switch_sheet_view(si));
    let rendered_amounts = |fx: &mut DirtyFinanceSheetFixture| {
        let texts = collect_text_rects(&fx.settle(2).shapes);
        let (cols, rows) = fx.app.view_axes();
        [2, 3].map(|col| {
            let rect = Rect::from_center_size(
                fx.cell_center(2, col),
                Vec2::new(cols.size(col), rows.size(2)),
            );
            texts
                .iter()
                .find(|(_, bounds)| rect.contains(bounds.center()))
                .expect("expected text in the amount cell")
                .0
                .clone()
        })
    };
    let expected = ["15,509.38", "346,745.48"];
    for zoom in [1.0, 0.75, 1.25, 1.5] {
        fx.app.set_zoom(zoom);
        let before = rendered_amounts(&mut fx);
        assert!(before.iter().all(|s| s.starts_with("##")), "{before:?}");
        let _ = fx.click_pos(fx.col_header_center(2), Modifiers::NONE);
        let _ = fx.click_pos(fx.col_header_center(3), Modifiers::SHIFT);
        let _ = fx.double_click_pos(fx.col_header_divider_pt(2, 0.0), Modifiers::NONE);
        let after = rendered_amounts(&mut fx);
        let cols = &fx.app.wb.sheet(si).cols;
        assert_eq!(
            after, expected,
            "zoom={zoom} C={} D={}",
            cols.size(2),
            cols.size(3)
        );
        fx.app.set_zoom(1.0);
        assert_eq!(rendered_amounts(&mut fx), expected, "reset from zoom={zoom}");
        assert!(fx.app.apply_undo(false));
        assert_eq!(fx.app.wb.sheet(si).cols.size(2), 52.0);
        assert_eq!(fx.app.wb.sheet(si).cols.size(3), 52.0);
    }
}

#[test]
fn interaction_contract_row_divider_double_click_autofits_squeezed_wrapped_and_multiselect() {
    let mut fx = DirtyFinanceSheetFixture::new("contract-row-divider-autofit", 1.0);
    let si = fx.app.wb.sheets.len();
    fx.app.wb.sheets.push(sheetcore::Sheet::new_blank("行高自适应验收"));
    fx.app.switch_sheet_view(si);

    let st_bottom_9 = fx.app.wb.styles.intern(CellStyle {
        font: "宋体".into(),
        size: 9.0,
        valign: 3,
        ..Default::default()
    }) as u16;
    let st_bottom_11_red = fx.app.wb.styles.intern(CellStyle {
        font: "宋体".into(),
        size: 11.0,
        color: [220, 0, 0],
        valign: 3,
        ..Default::default()
    }) as u16;
    let st_top_10 = fx.app.wb.styles.intern(CellStyle {
        font: "宋体".into(),
        size: 10.0,
        valign: 1,
        ..Default::default()
    }) as u16;
    let st_center_10 = fx.app.wb.styles.intern(CellStyle {
        font: "宋体".into(),
        size: 10.0,
        valign: 2,
        ..Default::default()
    }) as u16;
    let st_wrap_11 = fx.app.wb.styles.intern(CellStyle {
        size: 11.0,
        wrap: true,
        valign: 2,
        ..Default::default()
    }) as u16;

    {
        let sh = &mut fx.app.wb.sheets[si];
        sh.freeze = Some((0, 2)); // 列冻结 A:B，复现用户截图结构
        sh.cols.set(0, 148.0);
        sh.cols.set(1, 114.0);
        sh.cols.set(2, 92.0);
        sh.cols.set(7, 20.0);
        sh.hidden_cols.insert(7);

        // Row 0 (16px): 9pt 宋体底对齐
        sh.rows.set(0, 16.0);
        sh.set(0, 0, Cell { value: Value::Text("预收款".into()), formula: None });
        sh.set_style(0, 0, st_bottom_9);
        sh.set(0, 1, Cell { value: Value::Text("0.0万元".into()), formula: None });
        sh.set_style(0, 1, st_bottom_9);

        // Row 1 (32px): 空行；Row 2 (12px): 紧缩空行（双击应恢复默认行高 18px）
        sh.rows.set(1, 32.0);
        sh.rows.set(2, 12.0);

        // Row 3 (13px): 11pt 红色底对齐紧缩行
        sh.rows.set(3, 13.0);
        sh.set(
            3,
            0,
            Cell {
                value: Value::Text("货柜整行红字表示缺少销售折扣单据等".into()),
                formula: None,
            },
        );
        sh.set_style(3, 0, st_bottom_11_red);

        // Row 4 (16px, 顶对齐) 与紧邻极窄 Row 5 (10px, 居中)
        sh.rows.set(4, 16.0);
        sh.set(4, 2, Cell { value: Value::Text("1月结转".into()), formula: None });
        sh.set_style(4, 2, st_top_10);

        sh.rows.set(5, 10.0);
        sh.set(5, 2, Cell { value: Value::Text("2月结转".into()), formula: None });
        sh.set_style(5, 2, st_center_10);

        // Row 6 (12px) 与 Row 7 (12px)：用于 Ctrl 非连续多行选中测试
        sh.rows.set(6, 12.0);
        sh.set(6, 2, Cell { value: Value::Text("3月结转".into()), formula: None });
        sh.set_style(6, 2, st_bottom_11_red);

        sh.rows.set(7, 12.0);
        sh.set(7, 2, Cell { value: Value::Text("4月结转".into()), formula: None });
        sh.set_style(7, 2, st_bottom_11_red);

        // Row 8 (13px): 单行横向合并 A9:C9 自动换行，应按合并总宽折行（约 2 行），而非按单列 A 折成 4+ 行
        sh.rows.set(8, 13.0);
        sh.merges.push((8, 0, 8, 2));
        sh.set(
            8,
            0,
            Cell {
                value: Value::Text(
                    "合并单元格自动换行说明文本用于验证按合并总宽度而非单列宽度计算行高并且内容清晰完整显示"
                        .into(),
                ),
                formula: None,
            },
        );
        sh.set_style(8, 0, st_wrap_11);

        // Rows 9..=11: 跨多行纵向合并 A10:A12（双击第 10 行应跳过跨行合并，不把多行高度压到首行）
        sh.merges.push((9, 0, 11, 0));
        sh.set(
            9,
            0,
            Cell {
                value: Value::Text("第一行\n第二行\n第三行\n第四行".into()),
                formula: None,
            },
        );
        sh.set_style(9, 0, st_wrap_11);

        // Row 12 (12px): 富文本含 16pt 片段 + 隐藏列 H 的长自动换行文本（隐藏列不得撑爆行高）
        sh.rows.set(12, 12.0);
        sh.set(12, 0, Cell { value: Value::Text("普通放大字".into()), formula: None });
        sh.rich.insert(
            (12, 0),
            vec![
                sheetcore::richtext::RichRun {
                    size: Some(10.0),
                    ..sheetcore::richtext::RichRun::plain("普通")
                },
                sheetcore::richtext::RichRun {
                    size: Some(16.0),
                    bold: true,
                    ..sheetcore::richtext::RichRun::plain("放大字")
                },
            ],
        );
        sh.set(
            12,
            7,
            Cell {
                value: Value::Text("隐藏列极长自动换行文本".repeat(12).into()),
                formula: None,
            },
        );
        sh.set_style(12, 7, st_wrap_11);
        sh.layout_dirty = true;
    }
    fx.app.sel = (0, 0);
    fx.app.sel_end = (0, 0);
    fx.app.undo.clear();
    let _ = fx.settle(2);

    // 1) 100% 缩放：悬停第 4 行分隔线（±3.5px）显示上下双箭头，双击后自动撑开且文字严格落在单元格上下边界内
    for dy in [-3.5_f32, 3.5_f32] {
        let div_pt = fx.row_header_divider_pt(3, dy);
        let out_hover = fx.run_full_frame(vec![egui::Event::PointerMoved(div_pt)], Modifiers::NONE);
        assert_eq!(
            out_hover.platform_output.cursor_icon,
            egui::CursorIcon::ResizeVertical,
            "悬停第 4 行分隔线 dy={dy} 必须显示上下双箭头"
        );
    }
    let div_r3_top = fx.row_header_divider_pt(3, -3.5);
    let _ = fx.double_click_pos(div_r3_top, Modifiers::NONE);
    let h_r3_fit = fx.app.wb.sheet(si).rows.size(3);
    assert!(
        h_r3_fit >= 20.0,
        "双击紧缩的 11pt 中文行应撑开到足够高度而非停在 15px: {h_r3_fit}"
    );
    let out_r3 = fx.settle(1);
    let (_, _, cell_origin) = fx.grid_hit_origin();
    let (_, rows_after) = fx.app.view_axes();
    let r3_top = cell_origin.y + rows_after.pos(3);
    let r3_bot = r3_top + rows_after.size(3);
    let r3_text_rect = collect_text_rects(&out_r3.shapes)
        .into_iter()
        .find(|(t, _)| t.contains("货柜整行红字"))
        .map(|(_, r)| r)
        .expect("第 4 行红字必须成功渲染");
    assert!(
        r3_text_rect.top() >= r3_top + 0.5 && r3_text_rect.bottom() <= r3_bot - 0.5,
        "自适应后第 4 行底对齐文字应完整落在单元格上下边界内: text={r3_text_rect:?}, row=[{r3_top:.1}, {r3_bot:.1}]"
    );

    // 撤销恢复 13px，再在 125% 缩放下双击分隔线下方 +3.5px，必须对称生效
    assert!(fx.app.apply_undo(false));
    assert!((fx.app.wb.sheet(si).rows.size(3) - 13.0).abs() < 0.1);
    fx.app.set_zoom(1.25);
    let _ = fx.settle(2);
    let div_r3_below = fx.row_header_divider_pt(3, 3.5);
    let _ = fx.double_click_pos(div_r3_below, Modifiers::NONE);
    let h_r3_below = fx.app.wb.sheet(si).rows.size(3);
    assert!(
        (h_r3_below - h_r3_fit).abs() < 0.5,
        "125% 缩放下双击分隔线下方 +3.5px 应与上方 -3.5px 对称: top={h_r3_fit}, below={h_r3_below}"
    );
    // 再次重复双击（无变化）不得新增撤销栈或推进版本
    let undo_before_noop = fx.app.undo.depth();
    let gen_before_noop = fx.app.doc_gen;
    let _ = fx.double_click_pos(fx.row_header_divider_pt(3, -2.0), Modifiers::NONE);
    assert_eq!(fx.app.undo.depth(), undo_before_noop, "重复双击无变化不得压入重复历史");
    assert_eq!(fx.app.doc_gen, gen_before_noop, "重复双击无变化不得推进 doc_gen");

    // 切回 100% 缩放验证相邻极窄行（Row 5 = 10px）下方 +2.5px 命中 Row 4 而非串行命中 Row 5
    fx.app.set_zoom(1.0);
    let _ = fx.settle(2);
    let div_r4_below = fx.row_header_divider_pt(4, 2.5);
    let _ = fx.double_click_pos(div_r4_below, Modifiers::NONE);
    assert!(
        fx.app.wb.sheet(si).rows.size(4) >= 19.0,
        "紧邻 10px 窄行时双击 Row 4 分隔线下方 +2.5px 应自适应 Row 4: {}",
        fx.app.wb.sheet(si).rows.size(4)
    );
    assert!(
        (fx.app.wb.sheet(si).rows.size(5) - 10.0).abs() < 0.1,
        "不应误改紧邻的 Row 5: {}",
        fx.app.wb.sheet(si).rows.size(5)
    );

    // 2) 空紧缩行（Row 2 = 12px）双击恢复默认行高 DEFAULT_ROW_H (18px)
    let _ = fx.double_click_pos(fx.row_header_divider_pt(2, -2.0), Modifiers::NONE);
    assert!(
        (fx.app.wb.sheet(si).rows.size(2) - sheetcore::layout::DEFAULT_ROW_H).abs() < 0.1,
        "空紧缩行双击应恢复默认行高 18px: {}",
        fx.app.wb.sheet(si).rows.size(2)
    );

    // 3) Ctrl+点击非连续整行 {Row 5, Row 7}，双击 Row 5 分隔线 -> 两行同步自适应，中间未选 Row 6 不变，单步撤销/重做
    let ctrl = Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let h_r6_before = fx.app.wb.sheet(si).rows.size(6);
    let _ = fx.click_pos(fx.row_header_center(5), Modifiers::NONE);
    let _ = fx.click_pos(fx.row_header_center(7), ctrl);
    let mut sel_rows: Vec<u32> = fx
        .app
        .sel_rects()
        .into_iter()
        .filter(|&(_, c1, _, c2)| c1 == 0 && c2 >= sheetcore::sync::MAX_COLS - 1)
        .map(|(r1, _, _, _)| r1)
        .collect();
    sel_rows.sort_unstable();
    assert_eq!(sel_rows, vec![5, 7], "Ctrl+点行号应选中非连续整行 6 与 8");

    let undo_before_multi = fx.app.undo.depth().0;
    let _ = fx.double_click_pos(fx.row_header_divider_pt(5, 2.5), Modifiers::NONE);
    let h_r5_fit = fx.app.wb.sheet(si).rows.size(5);
    let h_r7_fit = fx.app.wb.sheet(si).rows.size(7);
    assert!(h_r5_fit >= 19.0, "非连续多行自适应应撑开 Row 5: {h_r5_fit}");
    assert!(h_r7_fit >= 20.0, "非连续多行自适应应撑开 Row 7: {h_r7_fit}");
    assert!(
        (fx.app.wb.sheet(si).rows.size(6) - h_r6_before).abs() < 0.1,
        "未选中的中间行 Row 6 必须保持不变"
    );
    assert_eq!(fx.app.undo.depth().0, undo_before_multi + 1, "多行自适应应合并为单步撤销");
    assert!(fx.app.apply_undo(false));
    assert!((fx.app.wb.sheet(si).rows.size(5) - 10.0).abs() < 0.1);
    assert!((fx.app.wb.sheet(si).rows.size(7) - 12.0).abs() < 0.1);
    assert!(fx.app.apply_undo(true));
    assert!((fx.app.wb.sheet(si).rows.size(5) - h_r5_fit).abs() < 0.1);
    assert!((fx.app.wb.sheet(si).rows.size(7) - h_r7_fit).abs() < 0.1);

    // 4) 单行横向合并折行（Row 8）、跨多行纵向合并跳过（Row 9）、富文本 16pt + 隐藏列不撑爆（Row 12）
    let _ = fx.settle(1);
    let _ = fx.double_click_pos(fx.row_header_divider_pt(8, -2.0), Modifiers::NONE);
    let h_r8_fit = fx.app.wb.sheet(si).rows.size(8);
    assert!(
        h_r8_fit > 30.0 && h_r8_fit < 75.0,
        "横向合并 A9:C9 自动换行应按合并总宽折成约 2–3 行而非单列窄宽: {h_r8_fit}"
    );
    let _ = fx.double_click_pos(fx.row_header_divider_pt(9, -2.0), Modifiers::NONE);
    assert!(
        (fx.app.wb.sheet(si).rows.size(9) - sheetcore::layout::DEFAULT_ROW_H).abs() < 0.1,
        "跨多行纵向合并 A10:A12 应跳过且不把 4 行高度压到首行: {}",
        fx.app.wb.sheet(si).rows.size(9)
    );
    let _ = fx.double_click_pos(fx.row_header_divider_pt(12, -2.0), Modifiers::NONE);
    let h_r12_fit = fx.app.wb.sheet(si).rows.size(12);
    assert!(
        h_r12_fit >= 26.0 && h_r12_fit < 80.0,
        "富文本 16pt 应撑开行高且隐藏列 H 长文本不得撑爆行高: {h_r12_fit}"
    );

    // 5) 保护拒写（禁止调整行高时保留重做分支与行高不变）
    assert!(fx.app.apply_undo(false)); // 制造可重做分支
    let undo_prot = fx.app.undo.depth();
    fx.app.wb.sheets[si].protection = Some(sheetcore::protection::SheetProtection {
        sheet: true,
        ..Default::default()
    });
    let _ = fx.settle(1);
    let _ = fx.double_click_pos(fx.row_header_divider_pt(6, -2.0), Modifiers::NONE);
    assert!(
        (fx.app.wb.sheet(si).rows.size(6) - h_r6_before).abs() < 0.1,
        "工作表保护禁止调整行高时不得修改 Row 6"
    );
    assert_eq!(fx.app.undo.depth(), undo_prot, "保护拒写应保留原撤销/重做分支");
    fx.app.wb.sheets[si].protection = None;
    assert!(fx.app.apply_undo(true));

    // 6) .xlsx 保存重开往返校验
    let save_path = fx._env.path("row_autofit_roundtrip.xlsx");
    sheetcore::xlsx::save_atomic(&save_path, &fx.app.wb).expect("save xlsx");
    let reloaded = sheetcore::xlsx::load(&save_path).expect("reload xlsx");
    let rsh = reloaded.sheet(si);
    assert!((rsh.rows.size(3) - h_r3_fit).abs() <= 1.0, "Row 3 往返行高应保持一致");
    assert!((rsh.rows.size(5) - h_r5_fit).abs() <= 1.0, "Row 5 往返行高应保持一致");
    assert!((rsh.rows.size(8) - h_r8_fit).abs() <= 1.0, "Row 8 往返行高应保持一致");
    assert!((rsh.rows.size(12) - h_r12_fit).abs() <= 1.0, "Row 12 往返行高应保持一致");

    // 7) 真实 TCP 局域网协作对端同步校验（SheetMetaKind::RowHeights）
    let collab_path = fx._env.path("row_autofit_collab.xlsx");
    let mut base_wb = Workbook::new_blank();
    base_wb.sheets[0].rows.set(0, 12.0);
    base_wb.sheets[0].set(0, 0, Cell { value: Value::Text("预收款".into()), formula: None });
    base_wb.sheets[0].rows.set(2, 13.0);
    base_wb.sheets[0].set(2, 0, Cell { value: Value::Text("货柜整行红字".into()), formula: None });
    sheetcore::xlsx::save_atomic(&collab_path, &base_wb).expect("save collab base");

    let (host_net, port) = crate::net::host_for_test(1, "Host", "row_autofit_collab.xlsx", "pw");
    let host_ctx = egui::Context::default();
    let mut host = SheetApp::new_with_context(&host_ctx, None);
    host.wb = sheetcore::xlsx::load(&collab_path).expect("load host");
    let mut host_peer = sheetcore::sync::Peer::new(1);
    host_peer.seed_workbook(&host.wb);
    host_net.seed_snapshot(
        &host_peer,
        &host.wb,
        sheetcore::sync::Cursor {
            site: 1,
            name: "Host".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    host.net = Some(host_net);
    host.doc.collab.peer = Some(host_peer);
    host.doc.collab.joined_doc = true;

    let guest_net = crate::net::join(
        2,
        "Guest".into(),
        "row_autofit_collab.xlsx".into(),
        &format!("127.0.0.1:{port}"),
        "pw".into(),
    )
    .expect("guest join");
    let guest_ctx = egui::Context::default();
    let mut guest = SheetApp::new_with_context(&guest_ctx, None);
    guest.wb = sheetcore::xlsx::load(&collab_path).expect("load guest");
    guest.net = Some(guest_net);
    guest.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));

    let join_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !guest.doc.collab.joined_doc && std::time::Instant::now() < join_deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc, "访客应成功加入协作房间");

    host.sel = (0, 0);
    host.sel_end = (0, sheetcore::sync::MAX_COLS - 1);
    host.doc.view.extra_sel = vec![(2, 0, 2, sheetcore::sync::MAX_COLS - 1)];
    host.doc.view.bump_extra_sel_rev();
    let _ = host_ctx.run(Default::default(), |ctx| host.autofit_sel_rows(ctx));
    let expected_h0 = host.wb.sheet(0).rows.size(0);
    let expected_h2 = host.wb.sheet(0).rows.size(2);
    assert!(expected_h0 >= 20.0 && expected_h2 >= 20.0);

    let sync_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while ((guest.wb.sheet(0).rows.size(0) - expected_h0).abs() > 0.1
        || (guest.wb.sheet(0).rows.size(2) - expected_h2).abs() > 0.1)
        && std::time::Instant::now() < sync_deadline
    {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(
        (guest.wb.sheet(0).rows.size(0) - expected_h0).abs() <= 0.1
            && (guest.wb.sheet(0).rows.size(2) - expected_h2).abs() <= 0.1,
        "TCP 协作对端应同步接收到自适应行高: host=({expected_h0}, {expected_h2}), guest=({}, {})",
        guest.wb.sheet(0).rows.size(0),
        guest.wb.sheet(0).rows.size(2)
    );
}

// ============================================================================
// Contract Test 3: Focus / Contextual Ribbon / Single Right Sidebar Roundtrip
// ============================================================================

#[test]
fn interaction_contract_dirty_sheet_focus_ribbon_sidebar_roundtrip() {
    let mut fx = DirtyFinanceSheetFixture::new("contract-focus-ribbon-sidebar", 1.0);
    let pid = fx.pivot_id;
    let piv_a = (fx.pivot_rect.0 + 1, fx.pivot_rect.1);
    let piv_b = (fx.pivot_rect.2, fx.pivot_rect.1);
    let ordinary = fx.ordinary_cell;
    let blank = fx.blank_cell;

    // Step 1: 普通格
    let _ = fx.click_pos(fx.cell_center(ordinary.0, ordinary.1), Modifiers::NONE);
    assert_eq!(fx.app.sel, ordinary);
    assert!(fx.app.active_pivot().is_none());
    assert_eq!(fx.app.canvas_focus(), &CanvasFocus::Grid);
    assert!(fx.app.interaction.selected_chart().is_none());
    assert!(fx.app.interaction.selected_shape().is_none());
    assert!(fx.app.interaction.selected_picture().is_none());
    fx.assert_context_tabs(false, false, false, false, "Step1: 普通格");
    fx.assert_single_sidebar_slot(None, "Step1: 普通格");

    // Step 2: 编辑中 -> 2px 手抖点透视表（立即提交编辑、落选区、开透视表侧边栏且零滞后渲染）
    fx.app.begin_edit(Some("季度复核".into()));
    let _ = fx.run_full_frame(vec![], Modifiers::NONE);
    assert!(fx.app.editing.is_some());
    let out_piv = fx.click_pos_with_jitter(
        fx.cell_center(piv_a.0, piv_a.1),
        Vec2::new(2.0, 1.5),
        Modifiers::NONE,
    );
    assert!(fx.app.editing.is_none(), "手抖点击透视表应立即提交普通格编辑");
    assert_eq!(
        fx.app.wb.sheet(0).value(ordinary.0, ordinary.1),
        Value::Text("季度复核".into())
    );
    assert_eq!(fx.app.sel, piv_a);
    assert!(fx.app.active_pivot().is_some());
    assert_eq!(fx.app.canvas_focus(), &CanvasFocus::Grid);
    assert!(fx.app.interaction.selected_chart().is_none());
    assert!(fx.app.interaction.selected_shape().is_none());
    fx.assert_context_tabs(false, true, true, false, "Step2: 编辑中2px手抖点透视表");
    fx.assert_single_sidebar_slot(Some(RightSidebarSlot::PivotFields), "Step2: 透视表");
    assert!(
        find_text_rect(&out_piv.shapes, "透视表字段", false).is_some(),
        "Step2: 透视表字段侧边栏必须同帧/零滞后渲染可见"
    );

    // Step 3: 透视表 -> 图表（双击图表打开 Chart Studio，互斥顶掉透视表侧栏但不写 dismissed）
    let chart_pos = fx.chart_rect(fx.chart_idx).center();
    let out_chart = fx.double_click_pos(chart_pos, Modifiers::NONE);
    assert_eq!(fx.app.canvas_focus(), &CanvasFocus::Chart(fx.chart_idx));
    assert_eq!(fx.app.interaction.selected_chart(), Some(fx.chart_idx));
    assert!(fx.app.interaction.selected_shape().is_none());
    assert!(fx.app.interaction.selected_picture().is_none());
    fx.assert_context_tabs(true, false, false, false, "Step3: 图表");
    fx.assert_single_sidebar_slot(Some(RightSidebarSlot::ChartStudio), "Step3: 图表");
    assert_eq!(
        fx.app.pivot_ui.sidebar_dismissed_id, None,
        "Step3: 透视表侧栏被 Chart Studio 顶掉绝不能写入 sidebar_dismissed_id"
    );
    assert!(
        find_text_rect(&out_chart.shapes, "透视表字段", false).is_none(),
        "Step3: 切到图表后透视表字段侧边栏不得残留渲染"
    );

    // Step 4: 图表 -> 形状（点击形状自动清图表与 Chart Studio，开启 Shape Studio 占唯一右侧栏槽位）
    let shape_pos = fx.shape_rect(fx.shape_idx).center();
    let _ = fx.click_pos(shape_pos, Modifiers::NONE);
    assert_eq!(fx.app.canvas_focus(), &CanvasFocus::shape_single(fx.shape_idx));
    assert_eq!(fx.app.interaction.selected_shape(), Some(fx.shape_idx));
    assert!(fx.app.interaction.selected_chart().is_none());
    assert!(fx.app.interaction.selected_picture().is_none());
    fx.assert_context_tabs(false, false, false, true, "Step4: 形状单击");
    fx.assert_single_sidebar_slot(None, "Step4: 形状单击后 Chart Studio 应已收起");
    fx.app.ribbon_action("DrawFormatPanel", &fx.ctx);
    let out_shape = fx.run_full_frame(vec![], Modifiers::NONE);
    assert_eq!(fx.app.interaction.selected_shape(), Some(fx.shape_idx));
    fx.assert_context_tabs(false, false, false, true, "Step4: 形状+格式侧栏");
    fx.assert_single_sidebar_slot(Some(RightSidebarSlot::ShapeStudio), "Step4: 形状格式侧栏");
    assert!(
        find_text_rect(&out_shape.shapes, "设置对象格式", false).is_some()
            || find_text_rect(&out_shape.shapes, "填充与线条", false).is_some(),
        "Step4: 形状格式侧栏必须无滞后渲染"
    );

    // Step 5: 形状 -> 空白格（清形状焦点、收形状侧栏、退所有上下文页签）
    let _ = fx.click_pos(fx.cell_center(blank.0, blank.1), Modifiers::NONE);
    assert_eq!(fx.app.sel, blank);
    assert_eq!(fx.app.canvas_focus(), &CanvasFocus::Grid);
    assert!(fx.app.interaction.selected_shape().is_none());
    assert!(fx.app.interaction.selected_chart().is_none());
    assert!(fx.app.interaction.selected_picture().is_none());
    assert!(fx.app.active_pivot().is_none());
    fx.assert_context_tabs(false, false, false, false, "Step5: 空白格");
    fx.assert_single_sidebar_slot(None, "Step5: 空白格");

    // Step 6: 空白格 -> 回到透视表（立即重开透视表字段侧栏，零滞后）
    let out_back_piv = fx.click_pos(fx.cell_center(piv_a.0, piv_a.1), Modifiers::NONE);
    assert_eq!(fx.app.sel, piv_a);
    assert!(fx.app.active_pivot().is_some());
    fx.assert_context_tabs(false, true, true, false, "Step6: 回到透视表");
    fx.assert_single_sidebar_slot(Some(RightSidebarSlot::PivotFields), "Step6: 回到透视表");
    assert!(
        find_text_rect(&out_back_piv.shapes, "透视表字段", false).is_some(),
        "Step6: 回到透视表后侧栏必须零滞后渲染"
    );

    // Step 7: 真实点击侧边栏右上角 × 关闭按钮 -> 写入 UserDismiss 抑制，同透视表内换格保持收起
    let close_btn = find_a11y_rect(&out_back_piv, "关闭字段列表")
        .expect("Step7: 透视表字段侧边栏必须暴露「关闭字段列表」× 按钮");
    let out_closed = fx.click_pos(close_btn.center(), Modifiers::NONE);
    assert_eq!(
        fx.app.pivot_ui.sidebar_dismissed_id,
        Some(pid),
        "Step7: 手动点 × 关闭必须记录当前透视表的单次关闭抑制"
    );
    fx.assert_single_sidebar_slot(None, "Step7: 点 × 关闭后");
    assert!(
        find_text_rect(&out_closed.shapes, "透视表字段", false).is_none(),
        "Step7: 点 × 后同帧/零滞后停止渲染透视表字段面板"
    );
    let _ = fx.click_pos(fx.cell_center(piv_b.0, piv_b.1), Modifiers::NONE);
    assert_eq!(fx.app.sel, piv_b);
    fx.assert_single_sidebar_slot(None, "Step7b: 同透视表内换格保持收起");

    // Step 8: 离开重进（点空白格清除抑制 -> 再点透视表立即重新弹出）
    let _ = fx.click_pos(fx.cell_center(blank.0, blank.1), Modifiers::NONE);
    assert_eq!(
        fx.app.pivot_ui.sidebar_dismissed_id, None,
        "Step8a: 离开透视表必须清除 sidebar_dismissed_id"
    );
    fx.assert_single_sidebar_slot(None, "Step8a: 离开透视表");
    let out_reenter = fx.click_pos(fx.cell_center(piv_a.0, piv_a.1), Modifiers::NONE);
    assert_eq!(fx.app.sel, piv_a);
    fx.assert_context_tabs(false, true, true, false, "Step8b: 离开重进透视表");
    fx.assert_single_sidebar_slot(Some(RightSidebarSlot::PivotFields), "Step8b: 离开重进透视表");
    assert!(
        find_text_rect(&out_reenter.shapes, "透视表字段", false).is_some(),
        "Step8b: 离开重进透视表侧栏必须零滞后弹出"
    );

    // Step 9: 切文档（新建空白标签页 -> 零残留焦点/侧栏/上下文页签 -> 切回原文档恢复干净）
    fx.app.open_in_new_tab(PathBuf::new());
    let out_doc2 = fx.run_full_frame(vec![], Modifiers::NONE);
    assert!(fx.app.active_pivot().is_none());
    assert_eq!(fx.app.canvas_focus(), &CanvasFocus::Grid);
    assert!(fx.app.interaction.selected_chart().is_none());
    assert!(fx.app.interaction.selected_shape().is_none());
    assert!(fx.app.interaction.selected_picture().is_none());
    assert_eq!(fx.app.pivot_ui.sidebar_dismissed_id, None);
    fx.assert_context_tabs(false, false, false, false, "Step9: 切到新文档");
    fx.assert_single_sidebar_slot(None, "Step9: 切到新文档");
    assert!(
        find_text_rect(&out_doc2.shapes, "透视表字段", false).is_none(),
        "Step9: 切到新文档后旧透视表侧栏不得残留渲染"
    );

    // Switch back to Document 0 and verify pivot state re-syncs cleanly without ghost sidebars
    fx.app.switch_tab(0);
    let _ = fx.settle(2);
    assert_eq!(fx.app.sel, piv_a);
    assert!(fx.app.active_pivot().is_some());
    fx.assert_context_tabs(false, true, true, false, "Step9b: 切回原文档");
    fx.assert_single_sidebar_slot(Some(RightSidebarSlot::PivotFields), "Step9b: 切回原文档");
}

// ============================================================================
// Additional focus and chart data-source regressions
// ============================================================================

#[test]
fn interaction_contract_chart_source_follows_document_sheet_and_chart_identity() {
    use crate::chart_ui::ChartStudioTab;

    let mut fx = DirtyFinanceSheetFixture::new("contract-chart-source-identity", 1.0);
    let pos = fx.chart_rect(0).center();
    let _ = fx.double_click_pos(pos, Modifiers::NONE);
    fx.app.chart_studio.active_tab = ChartStudioTab::Data;
    let _ = fx.settle(2);
    let original = fx.app.wb.sheet(0).charts[0].source_range.clone();
    assert_eq!(fx.app.chart_studio.source_edit_buf, original);
    let old_doc = fx.app.doc_uid;
    let mut other = fx.app.wb.sheet(0).charts[0].clone();
    other.source_range = "A1:B4".into();
    fx.app.chart_studio.source_edit_buf = "D8:E14".into();
    fx.app.chart_studio.source_edit_dirty = true;
    let _ = fx.settle(1);
    assert_eq!(fx.app.chart_studio.source_edit_buf, "D8:E14", "重绘不能覆盖编辑中的输入");

    fx.app.open_in_new_tab(PathBuf::new());
    let _ = fx.settle(1);
    assert_ne!(fx.app.doc_uid, old_doc);
    assert!(fx.app.chart_studio.source_edit_buf.is_empty());
    assert!(!fx.app.chart_studio.source_edit_dirty);
    // 刻意复用相同的图表 UID 和下标，只有工作簿/工作表身份不同。
    assert_eq!(fx.app.insert_chart_in_memory(other), Some(0));
    let out = fx.settle(2);
    assert_eq!(fx.app.chart_studio.source_edit_buf, "A1:B4");
    assert!(find_text_rect(&out.shapes, "源数据区域", true).is_some());

    // 同一槽位替换图表，即便源范围相同，也必须丢弃前一个对象的草稿。
    fx.app.chart_studio.source_edit_buf = "Z1:Z3".into();
    fx.app.chart_studio.source_edit_dirty = true;
    fx.app.wb.sheets[0].charts[0].uid = sheetcore::charts::ChartUid::next();
    let _ = fx.settle(1);
    assert_eq!(fx.app.chart_studio.source_edit_buf, "A1:B4");
    assert!(!fx.app.chart_studio.source_edit_dirty);
    assert!(fx.app.mutate_chart_at(0, "更改图表数据区域", |chart| {
        chart.source_range = "A1:C5".into();
        true
    }));
    let _ = fx.settle(1);
    assert_eq!(fx.app.chart_studio.source_edit_buf, "A1:C5");
    assert!(fx.app.apply_undo(false));
    let _ = fx.settle(1);
    assert_eq!(fx.app.chart_studio.source_edit_buf, "A1:B4");
    assert!(fx.app.apply_undo(true));
    let _ = fx.settle(1);
    assert_eq!(fx.app.chart_studio.source_edit_buf, "A1:C5");

    fx.app.switch_tab(0);
    let _ = fx.settle(2);
    let pos = fx.chart_rect(0).center();
    let _ = fx.double_click_pos(pos, Modifiers::NONE);
    let _ = fx.settle(1);
    assert_eq!(fx.app.chart_studio.source_edit_buf, original);
    assert_eq!(fx.app.wb.sheet(0).charts[0].source_range, original);

    // 改变层级但保留同一图表时，编辑中的范围必须跟随图表。
    let mut second = fx.app.wb.sheet(0).charts[0].clone();
    second.uid = sheetcore::charts::ChartUid::next();
    fx.app.wb.sheets[0].charts.push(second);
    fx.app.chart_studio.source_edit_buf = "A1:C3".into();
    fx.app.chart_studio.source_edit_dirty = true;
    fx.app.reorder_chart(0, true);
    let _ = fx.settle(1);
    assert_eq!(fx.app.canvas_focus(), &CanvasFocus::Chart(1));
    assert_eq!(fx.app.chart_studio.source_edit_buf, "A1:C3");
    assert!(fx.app.chart_studio.source_edit_dirty);
}

#[test]
fn interaction_contract_chart_source_rejects_missing_sheet_and_applies_valid_range() {
    let mut fx = DirtyFinanceSheetFixture::new("contract-source-apply", 1.0);
    let pos = fx.chart_rect(0).center();
    let _ = fx.double_click_pos(pos, Modifiers::NONE);
    fx.app.chart_studio.active_tab = crate::chart_ui::ChartStudioTab::Data;
    let out = fx.settle(2);
    let apply = find_text_rect(&out.shapes, "应用", true).unwrap().center();
    let original = fx.app.wb.sheet(0).charts[0].clone();
    let history = fx.app.undo.top_undo_id();
    fx.app.chart_studio.source_edit_buf = "'已删除的工作表'!B2:D6".into();
    let _ = fx.click_pos(apply, Modifiers::NONE);
    assert!(fx.app.status.contains("找不到图表数据源工作表"), "{}", fx.app.status);
    assert_eq!(fx.app.undo.top_undo_id(), history);
    assert_eq!(fx.app.wb.sheet(0).charts[0], original);

    fx.app.chart_studio.source_edit_buf = "'明细源数据'!A1:D7".into();
    let _ = fx.click_pos(apply, Modifiers::NONE);
    let _ = fx.settle(1);
    let changed = &fx.app.wb.sheet(0).charts[0];
    assert_eq!(changed.source_range, "'明细源数据'!$A$1:$D$7");
    assert_eq!(fx.app.chart_studio.source_edit_buf, changed.source_range);
    assert_ne!(fx.app.undo.top_undo_id(), history);
    assert!(fx.app.apply_undo(false));
    let _ = fx.settle(1);
    assert_eq!(fx.app.chart_studio.source_edit_buf, original.source_range);

    // 导入图表可能只有每个系列的引用。跨表时不得推断出虚构的单表范围。
    assert!(fx.app.mutate_chart_at(0, "切换系列引用", |chart| {
        chart.source_range.clear();
        chart.series.truncate(1);
        let series = &mut chart.series[0];
        series.name_ref = "'明细源数据'!B1".into();
        series.cat_ref = "'明细源数据'!A2:A7".into();
        series.val_ref = "'明细源数据'!B2:B7".into();
        series.size_ref.clear();
        true
    }));
    let _ = fx.settle(1);
    assert_eq!(fx.app.chart_studio.source_edit_buf, "'明细源数据'!A1:B7");
    assert!(fx.app.mutate_chart_at(0, "切换系列引用", |chart| {
        chart.series[0].val_ref = "'财务汇总'!C2:C7".into();
        true
    }));
    let _ = fx.settle(1);
    assert!(fx.app.chart_studio.source_edit_buf.is_empty());
}

#[test]
fn interaction_contract_delete_sheet_clears_same_index_chart_focus_and_sidebar() {
    let mut fx = DirtyFinanceSheetFixture::new("contract-sheet-identity", 1.0);
    let mut other = fx.app.wb.sheet(0).charts[0].clone();
    other.uid = sheetcore::charts::ChartUid::next();
    other.title = "明细表图表".into();
    fx.app.wb.sheets[1].charts.push(other);
    let original_id = fx.app.wb.sheet(0).identity;
    let other_id = fx.app.wb.sheet(1).identity;
    let pos = fx.chart_rect(0).center();
    let _ = fx.double_click_pos(pos, Modifiers::NONE);
    fx.assert_single_sidebar_slot(Some(RightSidebarSlot::ChartStudio), "删除前");
    fx.app.ribbon_action("DeleteCurrentSheet", &fx.ctx);
    fx.app.cancel_delete_sheet();
    assert_eq!(fx.app.canvas_focus(), &CanvasFocus::Chart(0));
    fx.assert_single_sidebar_slot(Some(RightSidebarSlot::ChartStudio), "取消删除");
    fx.app.ribbon_action("DeleteCurrentSheet", &fx.ctx);
    assert!(fx.app.confirm_delete_sheet(), "{}", fx.app.status);

    for (step, expected_id, redo) in [
        ("删除", other_id, None),
        ("撤销", original_id, Some(false)),
        ("重做", other_id, Some(true)),
    ] {
        if let Some(redo) = redo {
            fx.app.set_canvas_focus(CanvasFocus::Chart(0));
            fx.app.open_non_ai_sidebar(RightSidebarSlot::ChartStudio);
            assert!(fx.app.apply_undo(redo), "{step}: {}", fx.app.status);
        }
        assert_eq!(fx.app.wb.sheet(fx.app.sheet_idx).identity, expected_id, "{step}");
        assert_eq!(fx.app.canvas_focus(), &CanvasFocus::Grid, "{step}");
        let _ = fx.settle(2);
        fx.assert_single_sidebar_slot(None, step);
        assert!(!crate::ribbon::ui::context_tab_visible(&fx.app, "TabSetChartTools"));
        assert!(fx.app.chart_studio.source_edit_buf.is_empty());
    }
    assert_eq!(fx.app.wb.sheet(0).charts[0].title, "明细表图表");
}

// ============================================================================
// Contract Test 4: Shared ui_kit TextEdit Context Menu + Chinese IME Enter Guard
// ============================================================================

#[test]
fn interaction_contract_dirty_sheet_ui_kit_textedit_ime_and_context_menu() {
    let mut fx = DirtyFinanceSheetFixture::new("contract-textedit-ime-ctx-menu", 1.0);
    let ctx = fx.ctx.clone();

    // ------------------------------------------------------------------
    // Part A: Shared ui_kit::text_input & ui_kit::password_input right-click menu
    //         (Paste / Select All / Copy / Cut + password mask copy guard)
    // ------------------------------------------------------------------
    let mut draft = String::new();
    let mut secret = String::new();
    let mut input_rect = Rect::NOTHING;
    let mut pw_rect = Rect::NOTHING;
    let mut input_focused = false;
    let mut input_changed = false;
    let mut submitted_by_primary = false;
    let mut modal_open = true;

    let run_dialog = |events: Vec<egui::Event>,
                      draft: &mut String,
                      secret: &mut String,
                      input_rect: &mut Rect,
                      pw_rect: &mut Rect,
                      input_focused: &mut bool,
                      input_changed: &mut bool,
                      submitted_by_primary: &mut bool,
                      modal_open: &mut bool,
                      t: &mut f64|
     -> egui::FullOutput {
        *t += 0.05;
        *input_focused = false;
        let mut body_ran = false;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 620.0))),
                time: Some(*t),
                events,
                ..Default::default()
            },
            |ctx| {
                ui_kit::window(ctx, "财务参数输入测试", 420.0)
                    .id_salt("interaction_contract_ui_kit_textedit_dlg")
                    .open(modal_open)
                    .show(ctx, |ui| {
                        body_ran = true;
                        let r1 = ui_kit::text_input(ui, draft, "请输入科目备注");
                        *input_rect = r1.rect;
                        *input_focused = r1.has_focus();
                        if r1.changed() {
                            *input_changed = true;
                        }
                        ui.add_space(8.0);
                        let r2 = ui_kit::password_input(ui, "contract_pw", secret, "请输入密钥");
                        *pw_rect = r2.rect;
                        ui.add_space(12.0);
                        if ui_kit::primary_button(ui, "确定").clicked() {
                            *submitted_by_primary = true;
                        }
                    });
            },
        );
        assert!(body_ran && *modal_open, "测试弹窗体必须保持打开渲染态");
        out
    };

    let click_in_dlg = |pos: Pos2,
                        button: PointerButton,
                        draft: &mut String,
                        secret: &mut String,
                        input_rect: &mut Rect,
                        pw_rect: &mut Rect,
                        input_focused: &mut bool,
                        input_changed: &mut bool,
                        submitted_by_primary: &mut bool,
                        modal_open: &mut bool,
                        t: &mut f64|
     -> egui::FullOutput {
        let mut last = run_dialog(
            vec![egui::Event::PointerMoved(pos)],
            draft,
            secret,
            input_rect,
            pw_rect,
            input_focused,
            input_changed,
            submitted_by_primary,
            modal_open,
            t,
        );
        for pressed in [true, false] {
            last = run_dialog(
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ],
                draft,
                secret,
                input_rect,
                pw_rect,
                input_focused,
                input_changed,
                submitted_by_primary,
                modal_open,
                t,
            );
        }
        last
    };

    for _ in 0..3 {
        let _ = run_dialog(
            vec![],
            &mut draft,
            &mut secret,
            &mut input_rect,
            &mut pw_rect,
            &mut input_focused,
            &mut input_changed,
            &mut submitted_by_primary,
            &mut modal_open,
            &mut fx.time,
        );
    }

    // 1) Right-click -> Paste (strips \r\n for singleline input)
    crate::set_test_clipboard("2026Q1财务复核\r\n");
    let menu_paste = click_in_dlg(
        input_rect.center(),
        PointerButton::Secondary,
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    let paste_btn = find_text_rect(&menu_paste.shapes, "粘贴", true)
        .expect("共享输入框右键菜单必须包含「粘贴」");
    assert!(find_text_rect(&menu_paste.shapes, "剪切", true).is_some());
    assert!(find_text_rect(&menu_paste.shapes, "复制", true).is_some());
    assert!(find_text_rect(&menu_paste.shapes, "全选", true).is_some());
    let _ = click_in_dlg(
        paste_btn.center(),
        PointerButton::Primary,
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    assert_eq!(draft, "2026Q1财务复核");
    assert!(input_changed, "右键粘贴必须触发 response.changed()");

    // 2) Right-click -> Select All -> Right-click -> Copy -> verify CopyText command
    let _ = run_dialog(
        vec![],
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    let menu_sa = click_in_dlg(
        input_rect.center(),
        PointerButton::Secondary,
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    let sa_btn = find_text_rect(&menu_sa.shapes, "全选", true).expect("应显示「全选」");
    let _ = click_in_dlg(
        sa_btn.center(),
        PointerButton::Primary,
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    let _ = run_dialog(
        vec![],
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    let menu_copy = click_in_dlg(
        input_rect.center(),
        PointerButton::Secondary,
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    let copy_btn = find_text_rect(&menu_copy.shapes, "复制", true).expect("应显示「复制」");
    let out_copy = click_in_dlg(
        copy_btn.center(),
        PointerButton::Primary,
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    assert_eq!(copied_texts(&out_copy), vec!["2026Q1财务复核".to_string()]);
    assert_eq!(draft, "2026Q1财务复核", "右键复制不应清空输入框内容");

    // 3) Right-click -> Select All -> Right-click -> Cut -> verify CopyText and cleared buffer
    let _ = run_dialog(
        vec![],
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    let menu_sa2 = click_in_dlg(
        input_rect.center(),
        PointerButton::Secondary,
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    let sa_btn2 = find_text_rect(&menu_sa2.shapes, "全选", true).expect("应显示「全选」");
    let _ = click_in_dlg(
        sa_btn2.center(),
        PointerButton::Primary,
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    let _ = run_dialog(
        vec![],
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    let menu_cut = click_in_dlg(
        input_rect.center(),
        PointerButton::Secondary,
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    let cut_btn = find_text_rect(&menu_cut.shapes, "剪切", true).expect("应显示「剪切」");
    let out_cut = click_in_dlg(
        cut_btn.center(),
        PointerButton::Primary,
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    assert_eq!(copied_texts(&out_cut), vec!["2026Q1财务复核".to_string()]);
    assert!(draft.is_empty(), "全选后右键剪切应清空输入框");

    // 3b) Masked password_input right-click paste works, while Copy & Cut must NEVER leak secrets
    let _ = run_dialog(
        vec![],
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    crate::set_test_clipboard("sk-finance-secret\r\n");
    let pw_click = egui::pos2(pw_rect.left() + 40.0, pw_rect.center().y);
    let menu_pw_paste = click_in_dlg(
        pw_click,
        PointerButton::Secondary,
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    let pw_paste_btn = find_text_rect(&menu_pw_paste.shapes, "粘贴", true)
        .expect("密文输入框右键菜单应包含「粘贴」");
    let _ = click_in_dlg(
        pw_paste_btn.center(),
        PointerButton::Primary,
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    assert_eq!(
        secret, "sk-finance-secret",
        "密文框右键粘贴应写入文本并剔除换行"
    );
    for act_label in ["复制", "剪切"] {
        let _ = run_dialog(
            vec![],
            &mut draft,
            &mut secret,
            &mut input_rect,
            &mut pw_rect,
            &mut input_focused,
            &mut input_changed,
            &mut submitted_by_primary,
            &mut modal_open,
            &mut fx.time,
        );
        let menu_pw_sa = click_in_dlg(
            pw_click,
            PointerButton::Secondary,
            &mut draft,
            &mut secret,
            &mut input_rect,
            &mut pw_rect,
            &mut input_focused,
            &mut input_changed,
            &mut submitted_by_primary,
            &mut modal_open,
            &mut fx.time,
        );
        let pw_sa_btn = find_text_rect(&menu_pw_sa.shapes, "全选", true).expect("应显示「全选」");
        let _ = click_in_dlg(
            pw_sa_btn.center(),
            PointerButton::Primary,
            &mut draft,
            &mut secret,
            &mut input_rect,
            &mut pw_rect,
            &mut input_focused,
            &mut input_changed,
            &mut submitted_by_primary,
            &mut modal_open,
            &mut fx.time,
        );
        let _ = run_dialog(
            vec![],
            &mut draft,
            &mut secret,
            &mut input_rect,
            &mut pw_rect,
            &mut input_focused,
            &mut input_changed,
            &mut submitted_by_primary,
            &mut modal_open,
            &mut fx.time,
        );
        let menu_pw_guard = click_in_dlg(
            pw_click,
            PointerButton::Secondary,
            &mut draft,
            &mut secret,
            &mut input_rect,
            &mut pw_rect,
            &mut input_focused,
            &mut input_changed,
            &mut submitted_by_primary,
            &mut modal_open,
            &mut fx.time,
        );
        let guard_btn = find_text_rect(&menu_pw_guard.shapes, act_label, true)
            .unwrap_or_else(|| panic!("密文框右键菜单应渲染「{act_label}」项"));
        let out_guard = click_in_dlg(
            guard_btn.center(),
            PointerButton::Primary,
            &mut draft,
            &mut secret,
            &mut input_rect,
            &mut pw_rect,
            &mut input_focused,
            &mut input_changed,
            &mut submitted_by_primary,
            &mut modal_open,
            &mut fx.time,
        );
        assert!(
            copied_texts(&out_guard).is_empty(),
            "密文状态下右键「{act_label}」绝不得向剪贴板泄露密钥"
        );
        assert_eq!(
            secret, "sk-finance-secret",
            "密文状态下右键「{act_label}」不得篡改或清空密钥"
        );
        // Dismiss context menu cleanly without pressing Escape (which closes ui_kit::window).
        let after_dismiss = click_in_dlg(
            input_rect.center(),
            PointerButton::Primary,
            &mut draft,
            &mut secret,
            &mut input_rect,
            &mut pw_rect,
            &mut input_focused,
            &mut input_changed,
            &mut submitted_by_primary,
            &mut modal_open,
            &mut fx.time,
        );
        assert!(
            find_text_rect(&after_dismiss.shapes, "全选", true).is_none(),
            "点击弹窗内空白/其他输入框应关闭密文右键菜单"
        );
    }

    // ------------------------------------------------------------------
    // Part B: Chinese IME Enter guard & post-commit plain Enter submit on
    //         DirtyFinanceSheetFixture grid & formula bar editors
    // ------------------------------------------------------------------
    for (idx, spot) in [EditSpot::Grid, EditSpot::FormulaBar].into_iter().enumerate() {
        let target = (fx.ordinary_cell.0 + 1 + idx as u32, fx.ordinary_cell.1);
        fx.app.sel = target;
        fx.app.sel_end = target;

        // B1) Formula input: Preedit + Enter must NOT accept formula autocomplete or commit cell
        fx.app.begin_edit_at(Some("=SU".into()), spot);
        let _ = fx.run_full_frame(vec![], Modifiers::NONE);
        let _ = fx.run_full_frame(
            vec![
                egui::Event::Ime(egui::ImeEvent::Enabled),
                egui::Event::Ime(egui::ImeEvent::Preedit("caiwu".into())),
                key_ev(Key::Enter, true, Modifiers::NONE),
                key_ev(Key::Enter, false, Modifiers::NONE),
            ],
            Modifiers::NONE,
        );
        assert!(
            fx.app.editing.is_some(),
            "[{spot:?}] 公式中文 IME 组字期按 Enter 不得提前提交单元格编辑"
        );
        assert!(
            !fx.app.editing.as_ref().unwrap().buf.contains('('),
            "[{spot:?}] 中文 IME 候选期 Enter 不得误选中公式补全"
        );
        fx.app.cancel_edit();

        // B2) Plain text input: Preedit + Enter is guarded; after Commit + Disabled,
        //     a subsequent plain Enter MUST unlock and commit the Chinese text into the sheet!
        fx.app.sel = target;
        fx.app.sel_end = target;
        fx.app.begin_edit_at(Some(String::new()), spot);
        let _ = fx.run_full_frame(vec![], Modifiers::NONE);
        let _ = fx.run_full_frame(
            vec![
                egui::Event::Ime(egui::ImeEvent::Enabled),
                egui::Event::Ime(egui::ImeEvent::Preedit("caiwu".into())),
                key_ev(Key::Enter, true, Modifiers::NONE),
                key_ev(Key::Enter, false, Modifiers::NONE),
            ],
            Modifiers::NONE,
        );
        assert!(
            fx.app.editing.is_some(),
            "[{spot:?}] 文本中文 IME 组字期按 Enter 不得提前提交"
        );
        let _ = fx.run_full_frame(
            vec![
                egui::Event::Ime(egui::ImeEvent::Preedit(String::new())),
                egui::Event::Ime(egui::ImeEvent::Commit("财务".into())),
                egui::Event::Ime(egui::ImeEvent::Disabled),
            ],
            Modifiers::NONE,
        );
        assert!(
            fx.app.editing.is_some(),
            "[{spot:?}] 候选词上屏后应仍保持编辑态等待继续输入或回车提交"
        );
        assert_eq!(
            fx.app.editing.as_ref().map(|e| e.buf.as_str()),
            Some("财务"),
            "[{spot:?}] 候选词上屏内容应精确为「财务」"
        );
        // Subsequent plain Enter must NOT remain wedged by the IME guard; it must commit to sheet
        let _ = fx.run_full_frame(
            vec![
                key_ev(Key::Enter, true, Modifiers::NONE),
                key_ev(Key::Enter, false, Modifiers::NONE),
            ],
            Modifiers::NONE,
        );
        assert!(
            fx.app.editing.is_none(),
            "[{spot:?}] IME 提交解除后的普通 Enter 必须正常提交并退出编辑态"
        );
        assert_eq!(
            fx.app.wb.sheet(0).value(target.0, target.1),
            Value::Text("财务".into()),
            "[{spot:?}] 普通 Enter 提交后单元格必须落盘「财务」"
        );
    }

    // ------------------------------------------------------------------
    // Part C: Chinese IME Enter guard in shared ui_kit::text_input inside modal dialog:
    //         Enter while composing Chinese pinyin MUST NOT surrender focus or trigger
    //         the dialog's primary submit button!
    // ------------------------------------------------------------------
    let _ = run_dialog(
        vec![],
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    let _ = click_in_dlg(
        input_rect.center(),
        PointerButton::Primary,
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    assert!(input_focused, "点击共享输入框后应获得焦点");
    submitted_by_primary = false;
    let _ = run_dialog(
        vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Preedit("caiwu".into())),
        ],
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    assert!(input_focused, "IME 组字期间共享输入框应保持焦点");
    let _ = run_dialog(
        vec![
            egui::Event::Ime(egui::ImeEvent::Preedit("caiwu".into())),
            key_ev(Key::Enter, true, Modifiers::NONE),
            key_ev(Key::Enter, false, Modifiers::NONE),
        ],
        &mut draft,
        &mut secret,
        &mut input_rect,
        &mut pw_rect,
        &mut input_focused,
        &mut input_changed,
        &mut submitted_by_primary,
        &mut modal_open,
        &mut fx.time,
    );
    assert!(
        input_focused,
        "共享输入框 ui_kit::text_input 在中文 IME 组字期间按 Enter 确认候选词不得失焦退出编辑"
    );
    assert!(
        !submitted_by_primary,
        "中文 IME 组字期间按 Enter 不得误触弹窗主确定按钮提前提交"
    );
}

// ============================================================================
// Contract Test 5: Capability-to-Render (No Dead / Shell Controls)
// ============================================================================

#[test]
fn interaction_contract_dirty_sheet_capability_to_render_no_dead_controls() {
    let mut fx = DirtyFinanceSheetFixture::new("contract-capability-no-dead-controls", 1.0);
    let _ = fx.settle(2);

    // ------------------------------------------------------------------
    // 1) Chart visible toggles must genuinely change rendered Chart shapes
    // ------------------------------------------------------------------
    let ci = fx.chart_idx;
    let chart_rect = fx.chart_rect(ci);
    let _ = fx.click_pos(chart_rect.center(), Modifiers::NONE);
    assert_eq!(fx.app.interaction.selected_chart(), Some(ci));
    // Park pointer outside chart so hover quick-bar/tooltip state stays identical across snapshots
    fx.park_pointer();

    let baseline_chart = snapshot_region_render(&fx.settle(2).shapes, chart_rect);
    assert!(
        baseline_chart.primitive_count > 10,
        "图表区域应渲染真实矢量图元: count={}",
        baseline_chart.primitive_count
    );

    // 1a) Toggle data labels ON via real ribbon action `ChartToggleLabels`
    assert!(fx.app.ctl_state("ChartToggleLabels").enabled);
    assert!(!fx.app.ctl_state("ChartToggleLabels").checked);
    fx.app.ribbon_action("ChartToggleLabels", &fx.ctx);
    assert!(fx.app.ctl_state("ChartToggleLabels").checked);
    let after_labels_on = snapshot_region_render(&fx.settle(1).shapes, chart_rect);
    assert_ne!(
        after_labels_on, baseline_chart,
        "开启图表数据标签（ChartToggleLabels）后，真实渲染输出必须发生变化"
    );
    assert!(
        after_labels_on.texts.len() > baseline_chart.texts.len(),
        "开启图表数据标签后渲染文本图元数量应增加: before={}, after={}",
        baseline_chart.texts.len(),
        after_labels_on.texts.len()
    );
    // Toggle data labels OFF -> restores baseline
    fx.app.ribbon_action("ChartToggleLabels", &fx.ctx);
    let after_labels_off = snapshot_region_render(&fx.settle(1).shapes, chart_rect);
    assert_eq!(
        after_labels_off, baseline_chart,
        "关闭图表数据标签后应还原回基线渲染输出"
    );

    // 1b) Toggle legend OFF via chart mutation (same path as Chart Studio legend checkbox)
    assert!(fx.app.wb.sheet(0).charts[ci].legend);
    fx.app.mutate_chart_at(ci, "隐藏图例", |ch| {
        ch.legend = false;
        true
    });
    let after_legend_off = snapshot_region_render(&fx.settle(1).shapes, chart_rect);
    assert_ne!(
        after_legend_off, baseline_chart,
        "关闭图表图例后，真实渲染输出必须发生变化"
    );

    // 1c) Toggle trendline ON via real ribbon action `ChartToggleTrendline`
    let before_trend = after_legend_off;
    fx.app.ribbon_action("ChartToggleTrendline", &fx.ctx);
    assert!(fx.app.ctl_state("ChartToggleTrendline").checked);
    let after_trend_on = snapshot_region_render(&fx.settle(1).shapes, chart_rect);
    assert_ne!(
        after_trend_on, before_trend,
        "开启趋势线（ChartToggleTrendline）后，真实渲染输出必须发生变化"
    );

    // ------------------------------------------------------------------
    // 2) WPS Shape visible toggles must genuinely change rendered Shape shapes
    // ------------------------------------------------------------------
    let si = fx.shape_idx;
    let shape_rect = fx.shape_rect(si).expand(16.0);
    let _ = fx.click_pos(fx.shape_rect(si).center(), Modifiers::NONE);
    assert_eq!(fx.app.interaction.selected_shape(), Some(si));
    fx.park_pointer();

    let baseline_shape = snapshot_region_render(&fx.settle(2).shapes, shape_rect);
    assert!(
        baseline_shape.texts.iter().any(|t| t.contains("审批要点")),
        "形状区域应真实渲染形状内文字: {:?}",
        baseline_shape.texts
    );

    // 2a) Toggle shadow ON (`DrawShapeShadow`)
    assert!(!fx.app.ctl_state("DrawShapeShadow").checked);
    fx.app.ribbon_action("DrawShapeShadow", &fx.ctx);
    assert!(fx.app.ctl_state("DrawShapeShadow").checked);
    let after_shadow = snapshot_region_render(&fx.settle(1).shapes, shape_rect);
    assert_ne!(
        after_shadow, baseline_shape,
        "开启形状阴影（DrawShapeShadow）后，真实渲染输出必须发生变化"
    );
    assert!(
        after_shadow.primitive_count > baseline_shape.primitive_count,
        "开启阴影应增加阴影图元: before={}, after={}",
        baseline_shape.primitive_count,
        after_shadow.primitive_count
    );

    // 2b) Change fill color (`ShapeFill:ED7D31`)
    fx.app.ribbon_action("ShapeFill:ED7D31", &fx.ctx);
    let after_fill = snapshot_region_render(&fx.settle(1).shapes, shape_rect);
    assert_ne!(
        after_fill, after_shadow,
        "切换形状填充色（ShapeFill:ED7D31）后，真实渲染输出必须发生变化"
    );
    assert!(
        after_fill
            .colors
            .iter()
            .any(|c| c[0] == 0xED && c[1] == 0x7D && c[2] == 0x31),
        "填充色 #ED7D31 必须实际出现在渲染输出色板中: {:?}",
        after_fill.colors
    );

    // 2c) Change outline dash style (`ShapeLineDash:dash`)
    fx.app.ribbon_action("ShapeLineDash:dash", &fx.ctx);
    let after_dash = snapshot_region_render(&fx.settle(1).shapes, shape_rect);
    assert_ne!(
        after_dash, after_fill,
        "切换形状虚线轮廓（ShapeLineDash:dash）后，真实渲染输出必须发生变化"
    );

    // 2d) Change shape geometry kind (`ChangeShape:Diamond`)
    fx.app.ribbon_action("ChangeShape:Diamond", &fx.ctx);
    let after_kind = snapshot_region_render(&fx.settle(1).shapes, shape_rect);
    assert_ne!(
        after_kind, after_dash,
        "更改形状几何类型（ChangeShape:Diamond）后，真实渲染输出必须发生变化"
    );

    // 2e) Arrow-line endpoint toggle (`InsertShape:ArrowLine` -> `ShapeArrows:triangle:triangle` vs `none:none`)
    fx.app.sel = (18, 7);
    fx.app.sel_end = (18, 7);
    fx.app.ribbon_action("InsertShape:ArrowLine", &fx.ctx);
    let line_idx = fx.app.wb.sheet(0).textboxes.len() - 1;
    let line_rect = fx.shape_rect(line_idx).expand(20.0);
    fx.app.ribbon_action("ShapeArrows:none:none", &fx.ctx);
    let line_no_arrows = snapshot_region_render(&fx.settle(1).shapes, line_rect);
    fx.app.ribbon_action("ShapeArrows:triangle:triangle", &fx.ctx);
    let line_both_arrows = snapshot_region_render(&fx.settle(1).shapes, line_rect);
    assert_ne!(
        line_both_arrows, line_no_arrows,
        "切换连接线起止箭头开关（ShapeArrows）后，真实渲染输出必须发生变化"
    );

    // 2f) ShapeCapabilities UI gating in ShapeStudio: no dead controls across closed vs line vs deformable shapes
    // ArrowLine (open stroke, no fill/text/rotation/adj, supports arrows) -> Text tab auto-falls back to 0, Fill/Text/No-Outline hidden, Arrows visible
    fx.app.set_canvas_focus(CanvasFocus::shape_single(line_idx));
    for id in ["DrawShapeFillMenu", "DrawEditText", "DrawTextBold", "DrawRotCw", "DrawResetAdj"] {
        assert!(!fx.app.ctl_state(id).enabled, "箭头线不支持 {id}");
    }
    assert!(fx.app.ctl_state("DrawRotFlipH").enabled);
    assert!(fx.app.ctl_state("DrawArrowBoth").enabled);
    let line_before = fx.app.wb.sheet(0).textboxes[line_idx].clone();
    let history = fx.app.undo.top_undo_id();
    for action in ["ShapeFill:01FE03", "ShapeOutline:None", "DrawRotateCw", "DrawTextBold"] {
        fx.app.ribbon_action(action, &fx.ctx);
        assert_eq!(fx.app.wb.sheet(0).textboxes[line_idx], line_before, "{action}");
        assert_eq!(fx.app.undo.top_undo_id(), history, "{action}");
    }
    fx.app.dialogs.collab_chart_app.shape_studio_tab = 2;
    fx.app.open_non_ai_sidebar(RightSidebarSlot::ShapeStudio);
    let out_line_studio = fx.settle(2);
    assert_eq!(
        fx.app.dialogs.collab_chart_app.shape_studio_tab, 0,
        "不支持文本的线条形状在 ShapeStudio 停留在文本页签时必须自动回退到填充与线条页签"
    );
    assert!(
        find_text_rect(&out_line_studio.shapes, "文本选项", false).is_none(),
        "线条形状不得暴露空壳「文本选项」页签"
    );
    assert!(
        find_text_rect(&out_line_studio.shapes, "形状填充", false).is_none(),
        "开放线条形状不得暴露无效果的「形状填充」区块"
    );
    assert!(
        find_text_rect(&out_line_studio.shapes, "无轮廓", false).is_none(),
        "开放线条形状不得暴露「无轮廓」选项"
    );
    assert!(
        find_text_rect(&out_line_studio.shapes, "起点箭头", false).is_some()
            && find_text_rect(&out_line_studio.shapes, "终点箭头", false).is_some(),
        "线条形状必须暴露真实生效的起止箭头控件"
    );

    // Closed Diamond shape (supports fill/text/rotation/no-outline, no arrows, no adj) -> Fill/Text/No-Outline visible, Arrows hidden, Deformation hidden on Tab 1
    fx.app.set_canvas_focus(CanvasFocus::shape_single(si));
    fx.app.dialogs.collab_chart_app.shape_studio_tab = 0;
    let out_diamond_tab0 = fx.settle(1);
    assert!(
        find_text_rect(&out_diamond_tab0.shapes, "形状填充", false).is_some()
            && find_text_rect(&out_diamond_tab0.shapes, "文本选项", false).is_some(),
        "闭合形状必须暴露「形状填充」与「文本选项」"
    );
    assert!(
        find_text_rect(&out_diamond_tab0.shapes, "起点箭头", false).is_none(),
        "闭合形状不得暴露无效果的「起点箭头」控件"
    );
    fx.app.dialogs.collab_chart_app.shape_studio_tab = 1;
    let out_diamond_tab1 = fx.settle(1);
    assert!(
        find_text_rect(&out_diamond_tab1.shapes, "形状变形控制", false).is_none(),
        "无调节点的菱形不得暴露「形状变形控制」区块"
    );

    // Switch to RoundedRect (supports_adj1 == true) -> Deformation control appears and genuinely changes rendered shape
    fx.app.ribbon_action("ChangeShape:RoundedRect", &fx.ctx);
    assert_eq!(fx.app.wb.sheet(0).textboxes[si].kind, ShapeKind::RoundedRect);
    let out_round_tab1 = fx.settle(1);
    assert!(
        find_text_rect(&out_round_tab1.shapes, "形状变形控制", false).is_some(),
        "支持调节点的圆角矩形必须在大小与变形页签暴露「形状变形控制」"
    );
    let round_before_adj = snapshot_region_render(&out_round_tab1.shapes, shape_rect);
    fx.app.wb.sheets[0].textboxes[si].adj1 = Some(0.45);
    let round_after_adj = snapshot_region_render(&fx.settle(1).shapes, shape_rect);
    assert_ne!(
        round_after_adj, round_before_adj,
        "调节圆角矩形 adj1 变形参数后真实渲染输出必须发生变化"
    );
}

// ============================================================================
// Contract Test 6: Fragmented 5,869-Rect Selection Budget (Render, Stats+Copy, CtxMenu, Ctrl+Enter)
// ============================================================================

#[test]
fn interaction_contract_fragmented_selection_render_stats_menu_and_fill_budget() {
    let mut fx = FragmentedSelectionFixture::new("contract-fragmented-selection-budget");

    // 1) Algorithmic fast-path + steady-state multi-frame rendering budget on 5,869 disjoint rects
    let idx_before = fx.app.selection_index();
    assert_eq!(idx_before.rect_count(), fx.expected_blanks);
    assert!(
        idx_before.known_disjoint(),
        "Go To Blanks 产生的 5,869 个离散选区必须命中 SelectionIndex::known_disjoint 快路径"
    );
    // Verify viewport row-band culling visits O(visible_rows), NOT O(5,869)
    let mut visited_in_viewport = 0usize;
    idx_before.visit_extra_in_row_bands(None, Some((0, 45)), |_| {
        visited_in_viewport += 1;
    });
    assert!(
        visited_in_viewport <= 30,
        "视口行带裁剪应只访问可见行内的离散选区，不应全扫 5,868 块: visited={visited_in_viewport}"
    );

    let t_render = Instant::now();
    let mut max_shapes = 0usize;
    for _ in 0..5 {
        let out = fx.run_full_frame(vec![], Modifiers::NONE);
        max_shapes = max_shapes.max(out.shapes.len());
    }
    let render_elapsed = t_render.elapsed();
    let idx_after = fx.app.selection_index();
    assert!(
        Arc::ptr_eq(&idx_before, &idx_after),
        "稳态多帧渲染期间 SelectionIndex 必须保持 O(1) 缓存命中零重建"
    );
    assert!(
        max_shapes < 1_500,
        "5,869 离散选区经视口裁剪+Mesh 合批后，整帧 shape 总数应保持远低于选区数: max_shapes={max_shapes}"
    );
    assert!(
        render_elapsed < Duration::from_secs(10),
        "5 帧稳态渲染总耗时超出 CI 安全上限: {render_elapsed:?}"
    );

    // 2) Right-click context menu preflight on a selected blank cell preserves all 5,869 rects
    let target_cell_pt = fx.cell_center(1, 0);
    let t_menu = Instant::now();
    let _ = fx.click_pos(target_cell_pt, PointerButton::Secondary);
    let out_menu = fx.run_full_frame(vec![], Modifiers::NONE);
    let menu_elapsed = t_menu.elapsed();
    let menu = fx
        .app
        .interaction
        .ctx_menu
        .as_ref()
        .expect("右键选中区内的空值格应打开单元格右键菜单");
    assert_eq!(menu.kind, CtxKind::Cell);
    assert_eq!(
        fx.app.doc.view.extra_sel.len(),
        fx.expected_blanks - 1,
        "右键选中区内的空值格不得破坏 5,869 个离散选区"
    );
    assert!(
        !fx.app.selection_has_dv()
            && !fx.app.selection_has_hyperlink()
            && !fx.app.selection_has_merge()
            && !fx.app.selection_has_pictures_or_textboxes(),
        "SelectionIndex 预检谓词应对 D 列无关元素精准返回 false"
    );
    assert!(
        find_text_rect(&out_menu.shapes, "清除内容", false).is_some()
            || find_text_rect(&out_menu.shapes, "设置单元格格式", false).is_some(),
        "右键菜单面板应真实渲染单元格菜单项"
    );
    assert!(
        menu_elapsed < Duration::from_secs(5),
        "5,869 离散选区打开右键菜单预检耗时过长: {menu_elapsed:?}"
    );
    // Dismiss context menu via Escape
    let _ = fx.run_full_frame(
        vec![
            key_ev(Key::Escape, true, Modifiers::NONE),
            key_ev(Key::Escape, false, Modifiers::NONE),
        ],
        Modifiers::NONE,
    );
    assert!(fx.app.interaction.ctx_menu.is_none());

    // 3) Real Ctrl+Enter batch fill (`=A1`) across all 5,869 disjoint blank rects
    fx.app.begin_edit(Some("=A1".into()));
    let _ = fx.run_full_frame(vec![], Modifiers::NONE);
    let ctrl = Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let t_fill = Instant::now();
    let _ = fx.run_full_frame(
        vec![
            key_ev(Key::Enter, true, ctrl),
            key_ev(Key::Enter, false, ctrl),
        ],
        ctrl,
    );
    let fill_elapsed = t_fill.elapsed();
    assert!(
        fx.app.editing.is_none(),
        "Ctrl+Enter 应提交并退出编辑态: status={}",
        fx.app.status
    );
    assert!(
        fill_elapsed < Duration::from_secs(10),
        "Ctrl+Enter 批量填充 5,869 离散空值格耗时超出 CI 安全上限: {fill_elapsed:?}"
    );
    assert_eq!(
        fx.app.doc.view.extra_sel.len(),
        fx.expected_blanks - 1,
        "Ctrl+Enter 批量填充后必须保留全部 5,869 个离散选区"
    );
    assert_eq!(fx.app.wb.sheet(0).formula_of(1, 0), Some("=A1"));
    assert_eq!(fx.app.wb.sheet(0).formula_of(5_001, 0), Some("=A5001"));
    assert_eq!(
        fx.app.wb.sheet(0).formula_of(fx.total_rows - 1, 0),
        Some("=A11737")
    );
    // Wait briefly if async recalc is running, or verify recalculated numeric values
    let recalc_deadline = Instant::now() + Duration::from_secs(10);
    while fx.app.wb.sheet(0).value(fx.total_rows - 1, 0) != Value::Number(fx.row_amount)
        && Instant::now() < recalc_deadline
    {
        let _ = fx.run_full_frame(vec![], Modifiers::NONE);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(fx.app.wb.sheet(0).value(1, 0), Value::Number(fx.row_amount));
    assert_eq!(
        fx.app.wb.sheet(0).value(fx.total_rows - 1, 0),
        Value::Number(fx.row_amount)
    );

    // 4) Status bar statistics (with Chinese 万/亿 unit separator) + left-click copy pure numeric text
    fx.app.app.prefs.stat_mask = 0b00_1011; // Average, Count, Sum
    fx.app.app.prefs.stat_num_sep = StatNumberSep::ChineseUnit as u8;
    let expected_sum_display = "求和: 1亿1738万1467.25";
    let expected_avg_display = "平均值: 2万0000.25";
    let expected_cnt_display = "计数: 5869";

    let t_stats = Instant::now();
    let mut sum_rect = None;
    let mut settled_out = None;
    let stats_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < stats_deadline {
        let out = fx.run_full_frame(vec![], Modifiers::NONE);
        if let Some(r) = find_text_rect(&out.shapes, expected_sum_display, true) {
            sum_rect = Some(r);
            settled_out = Some(out);
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let stats_elapsed = t_stats.elapsed();
    let sum_rect = sum_rect.expect("5,869 个离散数值选区应在状态栏渲染中文万/亿分隔求和");
    let settled_out = settled_out.unwrap();
    assert!(
        find_text_rect(&settled_out.shapes, expected_avg_display, true).is_some(),
        "状态栏应显示中文万/亿分隔平均值「{expected_avg_display}」"
    );
    assert!(
        find_text_rect(&settled_out.shapes, expected_cnt_display, true).is_some(),
        "状态栏应显示精确计数「{expected_cnt_display}」"
    );
    assert!(
        stats_elapsed < Duration::from_secs(10),
        "5,869 离散选区状态栏统计耗时超出 CI 安全上限: {stats_elapsed:?}"
    );

    // Left-click the rendered Chinese-unit Sum pill -> copies pure numeric "117381467.25" + toast
    let out_copy = fx.click_pos(sum_rect.center(), PointerButton::Primary);
    assert_eq!(
        copied_texts(&out_copy),
        vec!["117381467.25".to_string()],
        "单击状态栏中文万/亿分隔求和项应复制纯净可计算数值（不含万/亿）"
    );
    assert_eq!(crate::clipboard::read_text().as_deref(), Some("117381467.25"));
    assert!(
        find_text_rect(&out_copy.shapes, "复制成功", false).is_some(),
        "左键单击状态栏统计项后应弹出「复制成功」提示"
    );
}

#[test]
fn interaction_contract_single_click_ime_and_enter_stays_on_clicked_cell() {
    let mut fx = DirtyFinanceSheetFixture::new("contract-single-click-ime-enter", 1.0);
    let phys_key = |key: Key, pressed: bool| egui::Event::Key {
        key,
        physical_key: Some(key),
        pressed,
        repeat: false,
        modifiers: Modifiers::NONE,
    };
    let base_r = fx.ordinary_cell.0;

    // 1) 无 Preedit 的第三方中文输入法：单击未双击选中单元格 -> 仅收到 Enabled ->
    //    候选翻页 ↓ 不切格 -> 按 Enter 上屏（VK_PROCESSKEY Enter + Commit 同帧）留在单击格，
    //    再次按普通 Enter 才提交到单击格并跳到下一格。
    let c1 = (base_r, 1);
    let _ = fx.click_pos(fx.cell_center(c1.0, c1.1), Modifiers::NONE);
    assert_eq!(fx.app.sel, c1);
    assert!(fx.app.editing.is_none());

    let _ = fx.run_full_frame(
        vec![
            phys_key(Key::N, true),
            egui::Event::Ime(egui::ImeEvent::Enabled),
        ],
        Modifiers::NONE,
    );
    assert_eq!(fx.app.sel, c1);
    assert!(fx.app.editing.is_none());
    assert!(fx.app.editor.idle_ime_composing);

    let _ = fx.run_full_frame(vec![phys_key(Key::ArrowDown, true)], Modifiers::NONE);
    assert_eq!(
        fx.app.sel, c1,
        "无 Preedit 的 IME 组字期间按 ↓ 选候选词不得移动活动单元格"
    );

    let _ = fx.run_full_frame(
        vec![
            phys_key(Key::Enter, true),
            egui::Event::Ime(egui::ImeEvent::Disabled),
            egui::Event::Ime(egui::ImeEvent::Commit("nihao".into())),
            egui::Event::Ime(egui::ImeEvent::Disabled),
        ],
        Modifiers::NONE,
    );
    assert_eq!(
        fx.app.sel, c1,
        "单击格无 Preedit 时按 Enter 上屏不得先跳到下一格"
    );
    assert_eq!(
        fx.app.editing.as_ref().map(|e| e.buf.as_str()),
        Some("nihao"),
        "上屏内容应留在单击格编辑框内"
    );
    assert_eq!(fx.app.wb.sheet(0).value(c1.0 + 1, c1.1), Value::Empty);

    let _ = fx.run_full_frame(
        vec![phys_key(Key::Enter, true), phys_key(Key::Enter, false)],
        Modifiers::NONE,
    );
    assert!(fx.app.editing.is_none());
    assert_eq!(fx.app.wb.sheet(0).value(c1.0, c1.1), Value::Text("nihao".into()));
    assert_eq!(fx.app.sel, (c1.0 + 1, c1.1));

    // 2) TSF 跨帧拆分 VK_PROCESSKEY(Enter) 与 Commit，且后续普通 Enter 同帧附带迟到的 Disabled
    let c2 = (base_r, 2);
    let _ = fx.click_pos(fx.cell_center(c2.0, c2.1), Modifiers::NONE);
    assert_eq!(fx.app.sel, c2);
    assert!(fx.app.editing.is_none());

    let _ = fx.run_full_frame(
        vec![
            phys_key(Key::Z, true),
            egui::Event::Ime(egui::ImeEvent::Enabled),
        ],
        Modifiers::NONE,
    );
    let _ = fx.run_full_frame(vec![phys_key(Key::Enter, true)], Modifiers::NONE);
    assert_eq!(
        fx.app.sel, c2,
        "跨帧先到达的 VK_PROCESSKEY Enter 不得让单击格提前跳到下一格"
    );
    let _ = fx.run_full_frame(
        vec![
            egui::Event::Ime(egui::ImeEvent::Commit("摘要".into())),
            egui::Event::Ime(egui::ImeEvent::Disabled),
        ],
        Modifiers::NONE,
    );
    assert_eq!(fx.app.sel, c2);
    assert_eq!(fx.app.editing.as_ref().map(|e| e.buf.as_str()), Some("摘要"));

    let _ = fx.run_full_frame(
        vec![
            egui::Event::Ime(egui::ImeEvent::Disabled),
            phys_key(Key::Enter, true),
            phys_key(Key::Enter, false),
        ],
        Modifiers::NONE,
    );
    assert!(fx.app.editing.is_none(), "迟到的孤立 Disabled 不得吞掉正常 Enter");
    assert_eq!(fx.app.wb.sheet(0).value(c2.0, c2.1), Value::Text("摘要".into()));
    assert_eq!(fx.app.sel, (c2.0 + 1, c2.1));

    // 3) 无 Preedit 组字中途按 Esc 取消：原单元格内容不被清空，且后续 Enter 恢复正常导航
    let c3 = (base_r, 3);
    fx.app.wb.sheet_mut(0).set(c3.0, c3.1, cell_text("原值"));
    let _ = fx.click_pos(fx.cell_center(c3.0, c3.1), Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            phys_key(Key::A, true),
            egui::Event::Ime(egui::ImeEvent::Enabled),
        ],
        Modifiers::NONE,
    );
    let _ = fx.run_full_frame(
        vec![
            phys_key(Key::Escape, true),
            egui::Event::Ime(egui::ImeEvent::Disabled),
        ],
        Modifiers::NONE,
    );
    assert!(fx.app.editing.is_none());
    assert!(!fx.app.editor.idle_ime_composing);
    assert_eq!(fx.app.wb.sheet(0).value(c3.0, c3.1), Value::Text("原值".into()));

    // 4) Windows VK_PROCESSKEY(Enter) + WM_CHAR 直接合成 Text（无 Event::Ime）
    let c4 = (base_r, 4);
    let _ = fx.click_pos(fx.cell_center(c4.0, c4.1), Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            phys_key(Key::Enter, true),
            egui::Event::Text("科目".into()),
        ],
        Modifiers::NONE,
    );
    assert_eq!(fx.app.sel, c4, "VK_PROCESSKEY Enter 配对 WM_CHAR 不得跳格");
    assert_eq!(fx.app.editing.as_ref().map(|e| e.buf.as_str()), Some("科目"));
    let _ = fx.run_full_frame(
        vec![phys_key(Key::Enter, true), phys_key(Key::Enter, false)],
        Modifiers::NONE,
    );
    assert!(fx.app.editing.is_none());
    assert_eq!(fx.app.wb.sheet(0).value(c4.0, c4.1), Value::Text("科目".into()));
    assert_eq!(fx.app.sel, (c4.0 + 1, c4.1));

    // 5) 非 IME 极速输入：单击单元格同帧输入字符 + Enter，必须写入单击格并只跳一格
    let c5 = (base_r, 5);
    let _ = fx.click_pos(fx.cell_center(c5.0, c5.1), Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            phys_key(Key::Num1, true),
            egui::Event::Text("1".into()),
            phys_key(Key::Num1, false),
            phys_key(Key::Enter, true),
            phys_key(Key::Enter, false),
        ],
        Modifiers::NONE,
    );
    assert!(fx.app.editing.is_none());
    assert_eq!(
        fx.app.wb.sheet(0).value(c5.0, c5.1),
        Value::Number(1.0),
        "同帧先输入后 Enter 必须写入单击格本身"
    );
    assert_eq!(fx.app.wb.sheet(0).value(c5.0 + 1, c5.1), Value::Empty);
    assert_eq!(fx.app.sel, (c5.0 + 1, c5.1));

    // 6) 同帧先 Enter 跳格再键入下一格：Enter 消费后不得把新格误提交并连跳两格
    let _ = fx.run_full_frame(
        vec![
            phys_key(Key::Enter, true),
            phys_key(Key::Enter, false),
            phys_key(Key::Num2, true),
            egui::Event::Text("2".into()),
        ],
        Modifiers::NONE,
    );
    assert_eq!(fx.app.sel, (c5.0 + 2, c5.1));
    assert_eq!(fx.app.editing.as_ref().map(|e| e.buf.as_str()), Some("2"));
    let _ = fx.run_full_frame(
        vec![phys_key(Key::Enter, true), phys_key(Key::Enter, false)],
        Modifiers::NONE,
    );
    assert!(fx.app.editing.is_none());
    assert_eq!(fx.app.wb.sheet(0).value(c5.0 + 2, c5.1), Value::Number(2.0));
    assert_eq!(fx.app.sel, (c5.0 + 3, c5.1));

    // 7) 上一格拼音组字中途鼠标点切到新格，再单击输入 1 个字符并按 Enter：
    //    ui_kit 残留的 composing 必须已重置，Enter 正常提交并跳到下一格，不得卡死在原格。
    let c6 = (base_r, 6);
    let c7 = (base_r + 1, 6);
    let _ = fx.click_pos(fx.cell_center(c6.0, c6.1), Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Preedit("shui".into())),
        ],
        Modifiers::NONE,
    );
    assert!(fx.app.editing.as_ref().is_some_and(|e| e.ime_composing));
    assert!(ui_kit::text_edit_ime_busy(&fx.ctx, egui::Id::new("grid_edit")));

    let _ = fx.click_pos(fx.cell_center(c7.0, c7.1), Modifiers::NONE);
    assert!(fx.app.editing.is_none());
    assert_eq!(fx.app.sel, c7);

    let _ = fx.run_full_frame(
        vec![phys_key(Key::Num5, true), egui::Event::Text("5".into())],
        Modifiers::NONE,
    );
    assert_eq!(fx.app.editing.as_ref().map(|e| e.buf.as_str()), Some("5"));

    let _ = fx.run_full_frame(
        vec![phys_key(Key::Enter, true), phys_key(Key::Enter, false)],
        Modifiers::NONE,
    );
    assert!(
        fx.app.editing.is_none(),
        "上一格组字中途点击失焦不得残留 ui_kit composing 吞掉下一格单字输入的 Enter"
    );
    assert_eq!(fx.app.wb.sheet(0).value(c7.0, c7.1), Value::Number(5.0));
    assert_eq!(fx.app.sel, (c7.0 + 1, c7.1));
}

#[test]
fn ctrl_shift_arrow_up_reaches_top_after_filter_focus_drag_press_and_ime() {
    let mut fx = DirtyFinanceSheetFixture::new("ctrl-shift-up-regression", 1.0);
    // Construct a realistic second sheet mirroring the reported layout:
    // - Rows 1..11 frozen (fy = 11), merged title A2:J2, C5..C10 + C11 filled
    // - AutoFilter on A11:C12093 hiding rows 12..12093 (0-based 11..=12092)
    // - Blank tail starting at row 12094, active cell C12100 (0-based (12099, 2)), Spotlight ON
    let mut report = Sheet::new("客户销售明细账");
    report.set(0, 0, cell_text("预收款"));
    report.set(0, 1, cell_text("462.3万元"));
    report.set(1, 0, cell_text("货柜跟踪表-客户销售明细账"));
    report.merge_range(1, 0, 1, 9);
    report.set(2, 0, cell_text("单位：美金"));
    report.set(3, 0, cell_text("货柜整行红字表示缺少销售折扣单据等"));
    for (idx, label) in [
        "1月结转",
        "2月结转",
        "3月结转",
        "4月结转",
        "5月结转",
        "6月结转",
    ]
    .iter()
    .enumerate()
    {
        report.set(4 + idx as u32, 2, cell_text(label));
    }
    report.set(10, 0, cell_text("客户"));
    report.set(10, 1, cell_text("订货单号"));
    report.set(10, 2, cell_text("预计到港时间"));
    report.set(11, 0, cell_text("客户甲"));
    report.set(12, 0, cell_text("客户乙"));
    report.set(12092, 0, cell_text("客户甲"));
    let mut flt = Filter::new(10, 0, 12092, 2);
    flt.allows
        .insert(0, std::collections::HashSet::from(["不存在的客户".to_string()]));
    report.filter = Some(flt);
    for r in 11..=12092u32 {
        report.hidden_rows.insert(r);
    }
    report.freeze = Some((11, 0));

    let report_si = fx.app.wb.sheets.len();
    fx.app.wb.sheets.push(report);
    fx.app.switch_sheet_view(report_si);
    fx.app.app.prefs.spotlight = true;
    fx.app.sel = (12099, 2);
    fx.app.sel_end = (12099, 2);
    fx.app.ensure_visible();
    let _ = fx.settle(2);

    let ctrl_shift = Modifiers::CTRL | Modifiers::SHIFT;
    let arrow_up = |repeat: bool, modifiers: Modifiers| egui::Event::Key {
        key: Key::ArrowUp,
        physical_key: Some(Key::ArrowUp),
        pressed: true,
        repeat,
        modifiers,
    };

    // 1) Opening and confirming AutoFilter popup must release its search box focus immediately
    //    so held Ctrl+Shift+ArrowUp jumps straight to C11 -> C5 -> row 1 instead of stalling at C12100.
    let filter_range = fx.app.wb.sheet(report_si).filter.as_ref().unwrap().range;
    fx.app.dialogs.data.filter_popup = FilterPopup::open_for_range(
        fx.app.wb.sheet(report_si),
        &fx.app.wb.styles,
        fx.app.wb.date_system,
        fx.app.doc_gen,
        filter_range,
        0,
        egui::pos2(120.0, 240.0),
        Some(fx.ctx.clone()),
    );
    let start = Instant::now();
    loop {
        let _ = fx.run_full_frame(vec![], Modifiers::NONE);
        let ready = fx
            .app
            .dialogs
            .data
            .filter_popup
            .as_ref()
            .is_some_and(|p| p.loading.is_none() && p.meta.is_some());
        if ready {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    }
    let mut prev_area = None;
    let mut out = fx.run_full_frame(vec![], Modifiers::NONE);
    for _ in 0..15 {
        out = fx.run_full_frame(vec![], Modifiers::NONE);
        let cur_area = fx.ctx.memory(|m| m.area_rect(egui::Id::new("filter_dd")));
        if cur_area.is_some() && cur_area == prev_area {
            break;
        }
        prev_area = cur_area;
    }
    assert!(
        fx.ctx.wants_keyboard_input(),
        "筛选弹窗打开后搜索框应自动获焦"
    );
    let ok_rect = find_text_rect(&out.shapes, "确定", true)
        .or_else(|| find_a11y_rect(&out, "确定"))
        .expect("筛选弹窗确定按钮应可见");
    let ok_pos = ok_rect.center();
    let _ = fx.click_pos(ok_pos, Modifiers::NONE);
    assert!(
        fx.app.dialogs.data.filter_popup.is_none(),
        "点击确定后筛选弹窗应关闭: ok_rect={ok_rect:?}, area={:?}",
        fx.ctx.memory(|m| m.area_rect(egui::Id::new("filter_dd"))),
    );
    assert!(
        !fx.ctx.wants_keyboard_input(),
        "关闭筛选弹窗后必须立刻交出键盘焦点，不得残留至下一帧拦截方向键"
    );

    let _ = fx.run_full_frame(vec![arrow_up(false, ctrl_shift)], ctrl_shift);
    assert_eq!(fx.app.sel, (12099, 2));
    assert_eq!(
        fx.app.sel_end,
        (10, 2),
        "第 1 次 Ctrl+Shift+↑ 应跨过筛选隐藏行跳选到 C11"
    );
    assert!(!fx.ctx.wants_keyboard_input());

    let _ = fx.run_full_frame(vec![arrow_up(true, ctrl_shift)], ctrl_shift);
    assert_eq!(fx.app.sel, (12099, 2));
    assert_eq!(
        fx.app.sel_end,
        (4, 2),
        "长按重复 Ctrl+Shift+↑ 应沿连续数据块跳选到 C5"
    );

    let _ = fx.run_full_frame(vec![arrow_up(true, ctrl_shift)], ctrl_shift);
    assert_eq!(fx.app.sel, (12099, 2));
    assert_eq!(
        fx.app.sel_rect(),
        (0, 0, 12099, 9),
        "继续按住 Ctrl+Shift+↑ 应直达第 1 行并自动闭合 A2:J2 合并标题"
    );

    // 2) Stale widget focus + slight-drag press (!resp.clicked()) onto C12100 + column header click
    //    must surrender widget focus immediately so Ctrl+Shift+ArrowUp works on the very next frame.
    let search_btn_id = egui::Id::new("title_command_search");
    fx.ctx.memory_mut(|m| m.request_focus(search_btn_id));
    let _ = fx.run_full_frame(vec![], Modifiers::NONE);
    assert!(fx.ctx.wants_keyboard_input());

    let c12100 = fx.cell_center(12099, 2);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(c12100)], Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: c12100,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
    // Slight 7px pointer jitter before release so egui treats it as a tiny drag rather than clicked().
    let jitter = c12100 + Vec2::new(7.0, 2.0);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(jitter)], Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: jitter,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
    assert_eq!(fx.app.sel, (12099, 2));
    assert!(
        !fx.ctx.wants_keyboard_input(),
        "网格按下带轻微位移时仍须立即释放旧控件焦点"
    );
    let _ = fx.run_full_frame(vec![arrow_up(false, ctrl_shift)], ctrl_shift);
    assert_eq!(fx.app.sel_end, (10, 2));

    // Column header click must also release stale focus.
    fx.ctx.memory_mut(|m| m.request_focus(search_btn_id));
    let _ = fx.run_full_frame(vec![], Modifiers::NONE);
    assert!(fx.ctx.wants_keyboard_input());
    let _ = fx.click_pos(fx.col_header_center(2), Modifiers::NONE);
    assert!(!fx.ctx.wants_keyboard_input());

    // 3) Chinese Windows IME active/stuck state must still protect unmodified ArrowUp,
    //    yet allow Ctrl+Shift+ArrowUp (initial, same-frame repeat, and event-only modifiers).
    let _ = fx.click_pos(fx.cell_center(12099, 2), Modifiers::NONE);
    assert_eq!((fx.app.sel, fx.app.sel_end), ((12099, 2), (12099, 2)));

    let _ = fx.run_full_frame(
        vec![egui::Event::Ime(egui::ImeEvent::Enabled)],
        Modifiers::NONE,
    );
    assert!(fx.app.editor.idle_ime_composing);

    // Unmodified ArrowUp remains guarded during IME composition.
    let _ = fx.run_full_frame(vec![arrow_up(false, Modifiers::NONE)], Modifiers::NONE);
    assert_eq!(
        (fx.app.sel, fx.app.sel_end),
        ((12099, 2), (12099, 2)),
        "IME 组字态下无修饰方向键仍应受保护"
    );

    // Ctrl+Shift+ArrowUp unlocks stale idle_ime_composing and jumps immediately.
    let _ = fx.run_full_frame(vec![arrow_up(false, ctrl_shift)], ctrl_shift);
    assert_eq!(fx.app.sel_end, (10, 2));
    assert!(!fx.app.editor.idle_ime_composing);

    // Same-frame ImeEvent::Enabled + held repeat Ctrl+Shift+ArrowUp still jumps to C5.
    let _ = fx.run_full_frame(
        vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            arrow_up(true, ctrl_shift),
        ],
        ctrl_shift,
    );
    assert_eq!(fx.app.sel_end, (4, 2));

    // Event-level CTRL|SHIFT with frame-end Modifiers::NONE (fast modifier release / RDP) reaches row 0.
    let _ = fx.run_full_frame(vec![arrow_up(true, ctrl_shift)], Modifiers::NONE);
    assert_eq!(fx.app.sel_rect().0, 0);

    // 4) Closing PivotTable grid filter popup via Esc must also surrender focus before next Ctrl+Shift+ArrowUp.
    fx.app.switch_sheet_view(0);
    fx.app.sel = (9, 0);
    fx.app.sel_end = (9, 0);
    let _ = fx.settle(2);
    fx.app.open_pivot_grid_filter(
        fx.pivot_id,
        sheetcore::pivot_engine::PivotFilterTarget::RowField(0),
        egui::pos2(200.0, 240.0),
    );
    let _ = fx.settle(2);
    assert!(fx.app.pivot_ui.grid_filter.is_some());
    assert!(fx.ctx.wants_keyboard_input());
    let _ = fx.run_full_frame(vec![key_ev(Key::Escape, true, Modifiers::NONE)], Modifiers::NONE);
    assert!(fx.app.pivot_ui.grid_filter.is_none());
    assert!(
        !fx.ctx.wants_keyboard_input(),
        "透视表筛选弹窗关闭后必须立刻交出键盘焦点"
    );
    let _ = fx.run_full_frame(vec![arrow_up(false, ctrl_shift)], ctrl_shift);
    assert!(
        fx.app.sel_end.0 < 9,
        "关闭透视表筛选弹窗后立即按 Ctrl+Shift+↑ 应向上扩展选区，实际 sel_end={:?}",
        fx.app.sel_end
    );
}

#[test]
fn filter_arrow_click_preserves_selection_through_filter_clear_and_enter_return() {
    let _env = crate::test_env::TestEnv::new("filter-arrow-preserves-sel-enter-return");
    let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
    for freeze in [Some((1, 0)), None] {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.prefs.name_onboarded = true;
        app.app.autosave = false;
        {
            let sh = app.wb.sheet_mut(0);
            sh.freeze = freeze;
            sh.set(0, 0, cell_text("分类"));
            sh.set(0, 1, cell_text("项目"));
            sh.set(0, 2, cell_text("金额"));
            for r in 1..=200u32 {
                let cat = if r <= 5 { "Group-A" } else { "Group-B" };
                sh.set(r, 0, cell_text(cat));
                sh.set(r, 1, cell_text(&format!("Item-{r:03}")));
                sh.set(r, 2, cell_num(f64::from(r) * 10.0));
            }
            sh.filter = Some(Filter::new(0, 0, 200, 2));
        }

        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let mut frame = eframe::Frame::_new_kittest();
        let mut time = 1.0_f64;
        let mut step = |app: &mut SheetApp, events: Vec<egui::Event>, modifiers: Modifiers| {
            time += 0.05;
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                modifiers,
                events,
                ..Default::default()
            };
            ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame))
        };

        let _ = step(&mut app, vec![], Modifiers::NONE);
        let _ = step(&mut app, vec![], Modifiers::NONE);
        app.sel = (150, 2);
        app.sel_end = (150, 2);
        app.ensure_visible();
        let _ = step(&mut app, vec![], Modifiers::NONE);
        let _ = step(&mut app, vec![], Modifiers::NONE);
        let initial_scroll_y = app.doc.view.scroll.y;
        assert!(
            initial_scroll_y > 1000.0,
            "定位 C151 后应滚至第 151 行附近，实际 scroll.y={initial_scroll_y} ({freeze:?})"
        );
        if freeze.is_none() {
            // 未冻结表头时滚回顶部点表头筛选，单元格定位仍在 C151
            app.doc.view.scroll.y = 0.0;
            let _ = step(&mut app, vec![], Modifiers::NONE);
            let _ = step(&mut app, vec![], Modifiers::NONE);
        }

        let arrow_pos = |app: &SheetApp, col: u32| -> Pos2 {
            let snap = app
                .interaction
                .last_grid_hit
                .as_ref()
                .expect("full frame must record last_grid_hit");
            let (cols, rows) = app.view_axes();
            let (fr, fc) = app.wb.sheet(app.sheet_idx).freeze.unwrap_or((0, 0));
            let scroll = app.doc.view.scroll;
            let cell_origin = snap.rect.min + snap.header;
            let x = cell_origin.x + cols.pos(col + 1) - 8.0 - if col >= fc { scroll.x } else { 0.0 };
            let y = cell_origin.y + rows.pos(0) + rows.size(0) * 0.5 - if 0 >= fr { scroll.y } else { 0.0 };
            egui::pos2(x, y)
        };
        let a1_arrow = arrow_pos(&app, 0);
        let b1_arrow = arrow_pos(&app, 1);

        let find_popup_text = |out: &egui::FullOutput, needle: &str| -> Rect {
            let popup_rect = ctx
                .memory(|m| m.area_rect(egui::Id::new("filter_dd")))
                .expect("filter_dd area must exist");
            collect_text_rects(&out.shapes)
                .into_iter()
                .find_map(|(t, r)| (t == needle && popup_rect.contains(r.center())).then_some(r))
                .or_else(|| {
                    find_a11y_rect(out, needle).filter(|r| popup_rect.contains(r.center()))
                })
                .unwrap_or_else(|| {
                    panic!("筛选弹窗 {popup_rect:?} 内应显示控件「{needle}」")
                })
        };

        let wait_popup_ready = |app: &mut SheetApp,
                                step: &mut dyn FnMut(&mut SheetApp, Vec<egui::Event>, Modifiers) -> egui::FullOutput|
         -> egui::FullOutput {
            let start = Instant::now();
            loop {
                let _ = step(app, vec![], Modifiers::NONE);
                let ready = app
                    .dialogs
                    .data
                    .filter_popup
                    .as_ref()
                    .is_some_and(|p| p.loading.is_none() && p.meta.is_some());
                if ready {
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(10));
                std::thread::yield_now();
            }
            let mut prev = None;
            let mut out = step(app, vec![], Modifiers::NONE);
            for _ in 0..15 {
                out = step(app, vec![], Modifiers::NONE);
                let cur = ctx.memory(|m| m.area_rect(egui::Id::new("filter_dd")));
                if cur.is_some() && cur == prev {
                    break;
                }
                prev = cur;
            }
            out
        };

        let click_with_jitter = |app: &mut SheetApp,
                                 step: &mut dyn FnMut(&mut SheetApp, Vec<egui::Event>, Modifiers) -> egui::FullOutput,
                                 pos: Pos2,
                                 delta: Vec2| {
            let _ = step(app, vec![egui::Event::PointerMoved(pos)], Modifiers::NONE);
            let _ = step(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                }],
                Modifiers::NONE,
            );
            assert_eq!(
                (app.sel, app.sel_end),
                ((150, 2), (150, 2)),
                "按下表头筛选箭头瞬间不得改变单元格定位 ({freeze:?})"
            );
            let rel = pos + delta;
            let _ = step(app, vec![egui::Event::PointerMoved(rel)], Modifiers::NONE);
            let _ = step(
                app,
                vec![egui::Event::PointerButton {
                    pos: rel,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                }],
                Modifiers::NONE,
            );
        };

        // 1) 点 A1 筛选箭头（带 2px 微抖）：打开 A 列筛选面板，且活动格始终留在 C151
        click_with_jitter(&mut app, &mut step, a1_arrow, Vec2::new(2.0, 1.0));
        assert_eq!(
            app.dialogs.data.filter_popup.as_ref().map(|p| p.col),
            Some(0),
            "点 A1 筛选箭头应打开 A 列筛选面板 ({freeze:?})"
        );
        assert_eq!(
            (app.sel, app.sel_end),
            ((150, 2), (150, 2)),
            "打开筛选面板后活动格不得跳到表头 A1 ({freeze:?})"
        );
        let out = wait_popup_ready(&mut app, &mut step);

        // 2) 弹窗开启时勾选列表项使搜索框失焦后，按方向键与 Enter 不得穿透到底层网格改写 sel
        let group_b_pos = find_popup_text(&out, "Group-B").center();
        click_with_jitter(&mut app, &mut step, group_b_pos, Vec2::ZERO);
        assert!(app.dialogs.data.filter_popup.is_some());
        let _ = step(
            &mut app,
            vec![egui::Event::Key {
                key: Key::ArrowDown,
                physical_key: Some(Key::ArrowDown),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
        let _ = step(
            &mut app,
            vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: Some(Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
        assert_eq!(
            (app.sel, app.sel_end),
            ((150, 2), (150, 2)),
            "筛选弹窗打开时按键不得穿透移动单元格 ({freeze:?})"
        );

        // 3) 弹窗开着时直接点 B1 筛选箭头切列、再点 B1 筛选箭头收起，全程保持 C151
        click_with_jitter(&mut app, &mut step, b1_arrow, Vec2::ZERO);
        assert_eq!(
            app.dialogs.data.filter_popup.as_ref().map(|p| p.col),
            Some(1),
            "直接点击另一列筛选箭头应切换至 B 列筛选 ({freeze:?})"
        );
        assert_eq!((app.sel, app.sel_end), ((150, 2), (150, 2)));
        let _ = wait_popup_ready(&mut app, &mut step);
        click_with_jitter(&mut app, &mut step, b1_arrow, Vec2::ZERO);
        assert!(
            app.dialogs.data.filter_popup.is_none(),
            "再次点击同一列筛选箭头应平滑收起面板 ({freeze:?})"
        );
        assert_eq!((app.sel, app.sel_end), ((150, 2), (150, 2)));

        // 4) 重新点 A1 筛选箭头 -> 取消勾选 Group-B（仅保留 Group-A，隐藏第 151 行）-> 点「确定」
        click_with_jitter(&mut app, &mut step, a1_arrow, Vec2::ZERO);
        let out = wait_popup_ready(&mut app, &mut step);
        let group_b_pos = find_popup_text(&out, "Group-B").center();
        click_with_jitter(&mut app, &mut step, group_b_pos, Vec2::ZERO);
        let out = step(&mut app, vec![], Modifiers::NONE);
        let ok_pos = find_popup_text(&out, "确定").center();
        click_with_jitter(&mut app, &mut step, ok_pos, Vec2::ZERO);
        assert!(app.dialogs.data.filter_popup.is_none());
        assert!(
            app.wb.sheet(0).hidden_rows.contains(&150),
            "筛选 Group-A 后 C151 所在行应被筛选隐藏 ({freeze:?})"
        );
        assert_eq!(
            (app.sel, app.sel_end),
            ((150, 2), (150, 2)),
            "应用筛选后单元格定位必须保留在原 C151 ({freeze:?})"
        );
        // 模拟用户在顶部查看筛选结果（仅剩前 5 行），此时视口位于顶部而活动格仍在 C151
        app.doc.view.scroll.y = 0.0;
        let _ = step(&mut app, vec![], Modifiers::NONE);
        assert!(
            app.doc.view.scroll.y < 100.0,
            "查看筛选结果时视口应处于顶部区域，实际 scroll.y={} ({freeze:?})",
            app.doc.view.scroll.y
        );

        // 5) 看完筛选结果后再点 A1 筛选箭头 -> 点「从“分类”中清除筛选器」取消筛选
        let a1_arrow_now = arrow_pos(&app, 0);
        click_with_jitter(&mut app, &mut step, a1_arrow_now, Vec2::ZERO);
        assert_eq!((app.sel, app.sel_end), ((150, 2), (150, 2)));
        let out = wait_popup_ready(&mut app, &mut step);
        let clear_pos = find_popup_text(&out, "从“分类”中清除筛选器").center();
        click_with_jitter(&mut app, &mut step, clear_pos, Vec2::ZERO);
        assert!(app.dialogs.data.filter_popup.is_none());
        assert!(
            app.wb.sheet(0).hidden_rows.is_empty(),
            "清除筛选后所有行应恢复可见 ({freeze:?})"
        );
        assert_eq!(
            (app.sel, app.sel_end),
            ((150, 2), (150, 2)),
            "取消筛选后单元格定位仍应保留在 C151 ({freeze:?})"
        );
        assert!(
            !ctx.wants_keyboard_input(),
            "清除筛选关闭弹窗后必须立即释放键盘焦点 ({freeze:?})"
        );

        // 6) 取消筛选后按 Enter：回到 C151 附近（下移一格至 C152）且视口自动滚回该处
        let _ = step(
            &mut app,
            vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: Some(Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
        assert_eq!(
            (app.sel, app.sel_end),
            ((151, 2), (151, 2)),
            "取消筛选后按 Enter 应从原定位 C151 下移至 C152 ({freeze:?})"
        );
        assert!(
            app.doc.view.scroll.y > 1000.0,
            "按 Enter 后视口必须自动滚回 C152 附近，实际 scroll.y={} ({freeze:?})",
            app.doc.view.scroll.y
        );
    }
}

#[test]
fn filter_arrow_guards_multisel_drag_dblclick_hyperlink_editing_painter_and_formula_pick() {
    let _env = crate::test_env::TestEnv::new("filter-arrow-edge-guards");
    let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    ctx.enable_accesskit();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.prefs.name_onboarded = true;
    app.app.autosave = false;
    app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, cell_text("分类"));
        sh.set(0, 1, cell_text("链接表头"));
        sh.set(0, 2, cell_text("备注"));
        sh.hyperlinks.insert(
            (0, 1),
            sheetcore::hyperlinks::Hyperlink {
                external: false,
                target: String::new(),
                location: "Sheet2!A1".into(),
                ..Default::default()
            },
        );
        for r in 1..=30u32 {
            sh.set(r, 0, cell_text(if r % 2 == 0 { "A" } else { "B" }));
            sh.set(r, 1, cell_text(&format!("V{r}")));
            sh.set(r, 2, cell_num(f64::from(r)));
        }
        sh.filter = Some(Filter::new(0, 0, 30, 2));
        // 同表右侧再建一个 Excel Table 验证表格筛选箭头同样保选区
        sh.tables.push(sheetcore::table::Table {
            name: "T1".into(),
            range: (0, 4, 5, 4),
            columns: vec!["表列".into()],
            filter: Some(Box::new(Filter::new(0, 4, 5, 4))),
            ..Default::default()
        });
        sh.set(0, 4, cell_text("表列"));
        sh.set(1, 4, cell_text("X"));
    }

    let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 800.0));
    let mut frame = eframe::Frame::_new_kittest();
    let mut time = 1.0_f64;
    let mut step = |app: &mut SheetApp, events: Vec<egui::Event>, modifiers: Modifiers| {
        time += 0.05;
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(time),
            modifiers,
            events,
            ..Default::default()
        };
        ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame))
    };
    let _ = step(&mut app, vec![], Modifiers::NONE);
    let _ = step(&mut app, vec![], Modifiers::NONE);

    let arrow_pos = |app: &SheetApp, col: u32| -> Pos2 {
        let snap = app.interaction.last_grid_hit.as_ref().unwrap();
        let (cols, rows) = app.view_axes();
        let cell_origin = snap.rect.min + snap.header;
        egui::pos2(
            cell_origin.x + cols.pos(col + 1) - 8.0,
            cell_origin.y + rows.pos(0) + rows.size(0) * 0.5,
        )
    };
    let a1_arrow = arrow_pos(&app, 0);
    let b1_arrow = arrow_pos(&app, 1);
    let e1_arrow = arrow_pos(&app, 4);

    let click_mod = |app: &mut SheetApp,
                     step: &mut dyn FnMut(&mut SheetApp, Vec<egui::Event>, Modifiers) -> egui::FullOutput,
                     pos: Pos2,
                     mods: Modifiers| {
        let _ = step(app, vec![egui::Event::PointerMoved(pos)], mods);
        for pressed in [true, false] {
            let _ = step(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: mods,
                }],
                mods,
            );
        }
    };

    // 1) 多选区 + 修饰键（普通 / Ctrl / Shift）点筛选箭头与表格筛选箭头均保留完整选区
    app.sel = (10, 1);
    app.sel_end = (12, 2);
    app.doc.view.extra_sel = vec![(15, 0, 16, 1)];
    app.doc.view.bump_extra_sel_rev();
    for (pos, mods, want_col) in [
        (a1_arrow, Modifiers::NONE, 0),
        (a1_arrow, Modifiers::CTRL, 0),
        (a1_arrow, Modifiers::SHIFT, 0),
        (e1_arrow, Modifiers::NONE, 4),
    ] {
        app.dialogs.data.filter_popup = None;
        click_mod(&mut app, &mut step, pos, mods);
        assert_eq!(app.dialogs.data.filter_popup.as_ref().map(|p| p.col), Some(want_col));
        assert_eq!(app.sel, (10, 1), "mods={mods:?}");
        assert_eq!(app.sel_end, (12, 2), "mods={mods:?}");
        assert_eq!(app.doc.view.extra_sel, vec![(15, 0, 16, 1)], "mods={mods:?}");
    }
    app.dialogs.data.filter_popup = None;

    // 2) 表头自带超链接时点筛选箭头：只弹筛选，不跳转 Sheet2 也不改选区
    click_mod(&mut app, &mut step, b1_arrow, Modifiers::NONE);
    assert_eq!(app.sheet_idx, 0, "点带超链接表头的筛选箭头不得触发超链接跳转");
    assert_eq!(app.dialogs.data.filter_popup.as_ref().map(|p| p.col), Some(1));
    assert_eq!((app.sel, app.sel_end), ((10, 1), (12, 2)));
    app.dialogs.data.filter_popup = None;

    // 3) 快速双击筛选箭头不得进入表头原地编辑，也不改选区
    click_mod(&mut app, &mut step, a1_arrow, Modifiers::NONE);
    click_mod(&mut app, &mut step, a1_arrow, Modifiers::NONE);
    assert!(app.editing.is_none(), "连续快速双击筛选箭头不得触发单元格编辑");
    assert_eq!((app.sel, app.sel_end), ((10, 1), (12, 2)));
    app.dialogs.data.filter_popup = None;

    // 4) 从筛选箭头按下并大幅拖出释放：不得误触发拖选扩选，也不弹筛选
    let _ = step(&mut app, vec![egui::Event::PointerMoved(a1_arrow)], Modifiers::NONE);
    let _ = step(
        &mut app,
        vec![egui::Event::PointerButton {
            pos: a1_arrow,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
    let far = a1_arrow + Vec2::new(60.0, 50.0);
    let _ = step(&mut app, vec![egui::Event::PointerMoved(far)], Modifiers::NONE);
    let _ = step(
        &mut app,
        vec![egui::Event::PointerButton {
            pos: far,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
    assert!(app.dialogs.data.filter_popup.is_none());
    assert_eq!((app.sel, app.sel_end), ((10, 1), (12, 2)));
    assert_eq!(app.doc.view.extra_sel, vec![(15, 0, 16, 1)]);

    // 5) 选中表头单元格本身（B1）时，其筛选箭头仍可正常点开（不被选区边框/填充柄劫持）
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.doc.view.extra_sel.clear();
    app.doc.view.bump_extra_sel_rev();
    let _ = step(&mut app, vec![], Modifiers::NONE);
    click_mod(&mut app, &mut step, b1_arrow, Modifiers::NONE);
    assert_eq!(app.dialogs.data.filter_popup.as_ref().map(|p| p.col), Some(1));
    assert_eq!((app.sel, app.sel_end), ((0, 1), (0, 1)));
    app.dialogs.data.filter_popup = None;

    // 6) 普通格内编辑中点筛选箭头：先提交当前格草稿、保留当前格定位，再打开筛选
    app.sel = (10, 2);
    app.sel_end = (10, 2);
    app.begin_edit(Some("999".into()));
    let _ = step(&mut app, vec![], Modifiers::NONE);
    click_mod(&mut app, &mut step, a1_arrow, Modifiers::NONE);
    assert!(app.editing.is_none(), "普通编辑态点筛选箭头应先提交草稿");
    assert_eq!(app.wb.sheet(0).value(10, 2), Value::Number(999.0));
    assert_eq!((app.sel, app.sel_end), ((10, 2), (10, 2)));
    assert_eq!(app.dialogs.data.filter_popup.as_ref().map(|p| p.col), Some(0));
    app.dialogs.data.filter_popup = None;

    // 7) 公式拾取引用态点表头右缘：应插入引用而非弹出筛选
    app.sel = (11, 2);
    app.sel_end = (11, 2);
    app.begin_edit(Some("=SUM(".into()));
    let _ = step(&mut app, vec![], Modifiers::NONE);
    click_mod(&mut app, &mut step, a1_arrow, Modifiers::NONE);
    assert!(
        app.dialogs.data.filter_popup.is_none(),
        "公式引用拾取态不得被筛选箭头劫持弹出菜单"
    );
    assert!(
        app.editing
            .as_ref()
            .is_some_and(|ed| ed.buf.contains("A1")),
        "公式引用拾取态点击 A1 应正常插入引用，实际 editing={:?}",
        app.editing.as_ref().map(|ed| ed.buf.as_str())
    );
    app.cancel_edit();

    // 8) 格式刷激活时点表头：正常刷格式而非弹出筛选
    let bold_sid = app.wb.styles.intern(CellStyle {
        bold: true,
        ..Default::default()
    });
    app.wb.sheet_mut(0).set_style(10, 2, bold_sid);
    app.sel = (10, 2);
    app.sel_end = (10, 2);
    app.ribbon_action("FormatPainter", &ctx);
    let _ = step(&mut app, vec![], Modifiers::NONE);
    click_mod(&mut app, &mut step, a1_arrow, Modifiers::NONE);
    assert!(
        app.dialogs.data.filter_popup.is_none(),
        "格式刷激活时点表头应刷格式而非弹筛选"
    );
    assert!(
        app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold,
        "格式刷点击 A1 后应将加粗样式应用到 A1"
    );
}

#[test]
fn drag_selection_live_count_hud_and_name_box_cells_hidden_merges_and_reverse() {
    let mut fx = DirtyFinanceSheetFixture::new("drag-selection-count-hud", 1.0);
    let r0 = fx.ordinary_cell.0 + 2; // blank area below pivot table

    // 1) Plain click and 2px micro-jitter on an empty cell or a single merged cell must NOT show a drag count HUD.
    let p_blank = fx.cell_center(r0, 0);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(p_blank)], Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::PointerMoved(p_blank),
            egui::Event::PointerButton {
                pos: p_blank,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    let out_jitter = fx.run_full_frame(
        vec![egui::Event::PointerMoved(p_blank + egui::vec2(1.5, 1.5))],
        Modifiers::NONE,
    );
    assert!(
        find_text_rect(&out_jitter.shapes, "行 × ", false).is_none(),
        "2px micro-jitter inside single cell must not flash drag count HUD"
    );
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: p_blank + egui::vec2(1.5, 1.5),
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
    assert_eq!(fx.app.editor.name_buf, cell_name(r0, 0));

    // Clicking & jittering inside merged cell A3:A5 (rows 2..=4, col 0) also must not flash HUD.
    let p_merge = fx.cell_center(2, 0);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(p_merge)], Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::PointerMoved(p_merge),
            egui::Event::PointerButton {
                pos: p_merge,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    let out_merge_inside = fx.run_full_frame(
        vec![egui::Event::PointerMoved(p_merge + egui::vec2(4.0, 4.0))],
        Modifiers::NONE,
    );
    assert!(
        find_text_rect(&out_merge_inside.shapes, "行 × ", false).is_none(),
        "dragging slightly inside a single merged cell must not show count HUD"
    );
    // Extending out of A3:A5 into A6:A8 (row 5) expands merge closure to 6 rows (A3:A8).
    let p_merge2 = fx.cell_center(5, 0);
    let out_merge_drag = fx.run_full_frame(
        vec![egui::Event::PointerMoved(p_merge2)],
        Modifiers::NONE,
    );
    assert!(
        find_text_rect(&out_merge_drag.shapes, "6 行 × 1 列", true).is_some(),
        "dragging across vertical merges A3:A5 -> A6:A8 must report 6 行 × 1 列"
    );
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: p_merge2,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );

    // 2) Downward drag across 11 empty rows (exact workflow: counting empty rows before inserting):
    //    must show HUD next to cursor, stay visible when pointer is stationary, update Name Box,
    //    and disappear cleanly on release.
    let p_start = fx.cell_center(r0, 0);
    let p_end = fx.cell_center(r0 + 10, 0);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(p_start)], Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::PointerMoved(p_start),
            egui::Event::PointerButton {
                pos: p_start,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    let out_drag = fx.run_full_frame(
        vec![egui::Event::PointerMoved(p_end)],
        Modifiers::NONE,
    );
    let hud_rect = find_text_rect(&out_drag.shapes, "11 行 × 1 列", true)
        .expect("downward drag over 11 blank rows must render 11 行 × 1 列 HUD");
    assert!(
        fx.screen.contains_rect(hud_rect),
        "HUD rect {hud_rect:?} must stay inside screen {:?}",
        fx.screen
    );
    assert!(
        hud_rect.left() >= p_end.x,
        "HUD near column A should sit cleanly to the right of cursor ({p_end:?}), got {hud_rect:?}"
    );
    // Stationary frame while still holding button: HUD remains painted and Name Box displays compact dimensions.
    let out_hold = fx.run_full_frame(vec![], Modifiers::NONE);
    assert!(
        find_text_rect(&out_hold.shapes, "11 行 × 1 列", true).is_some(),
        "HUD must stay visible while user holds mouse still to read row count"
    );
    assert_eq!(fx.app.editor.name_buf, "11行 × 1列");
    // Release mouse button: HUD disappears and Name Box reverts immediately.
    let out_release = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: p_end,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
    assert!(
        find_text_rect(&out_release.shapes, "11 行 × 1 列", true).is_none(),
        "HUD must vanish on mouse release"
    );
    assert_eq!(
        fx.app.editor.name_buf,
        format!("{}:{}", cell_name(r0, 0), cell_name(r0 + 10, 0))
    );

    // 3) Reverse upward-left multi-column drag (5 rows × 3 cols).
    let p_rev_start = fx.cell_center(r0 + 8, 3);
    let p_rev_end = fx.cell_center(r0 + 4, 1);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(p_rev_start)], Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::PointerMoved(p_rev_start),
            egui::Event::PointerButton {
                pos: p_rev_start,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    let out_rev = fx.run_full_frame(
        vec![egui::Event::PointerMoved(p_rev_end)],
        Modifiers::NONE,
    );
    assert!(
        find_text_rect(&out_rev.shapes, "5 行 × 3 列", true).is_some(),
        "reverse multi-column drag must show 5 行 × 3 列"
    );
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: p_rev_end,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );

    // 4) Hidden rows inside dragged range: show both total and visible row counts.
    {
        let sh = fx.app.wb.sheet_mut(0);
        for hr in (r0 + 2)..=(r0 + 4) {
            sh.hidden_rows_user.insert(hr);
        }
        sh.layout_dirty = true;
    }
    let _ = fx.settle(1);
    let p_h_start = fx.cell_center(r0, 0);
    let p_h_end = fx.cell_center(r0 + 10, 0);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(p_h_start)], Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::PointerMoved(p_h_start),
            egui::Event::PointerButton {
                pos: p_h_start,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    let out_hidden = fx.run_full_frame(
        vec![egui::Event::PointerMoved(p_h_end)],
        Modifiers::NONE,
    );
    assert!(
        find_text_rect(&out_hidden.shapes, "11 行 × 1 列 · 可见 8 行", true).is_some(),
        "drag crossing 3 hidden rows must show visible row count suffix"
    );
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: p_h_end,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
    {
        let sh = fx.app.wb.sheet_mut(0);
        for hr in (r0 + 2)..=(r0 + 4) {
            sh.hidden_rows_user.remove(&hr);
        }
        sh.layout_dirty = true;
    }
    let _ = fx.settle(1);

    // 5) Ctrl+drag add & Ctrl+drag deselect, plus Esc cancellation while primary button is held.
    let p_add_start = fx.cell_center(r0, 1);
    let p_add_end = fx.cell_center(r0 + 3, 1);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(p_add_start)], Modifiers::CTRL);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::PointerMoved(p_add_start),
            egui::Event::PointerButton {
                pos: p_add_start,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::CTRL,
            },
        ],
        Modifiers::CTRL,
    );
    let out_add = fx.run_full_frame(
        vec![egui::Event::PointerMoved(p_add_end)],
        Modifiers::CTRL,
    );
    assert!(
        find_text_rect(&out_add.shapes, "4 行 × 1 列", true).is_some(),
        "Ctrl+drag add must report added block dimensions"
    );
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: p_add_end,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::CTRL,
        }],
        Modifiers::CTRL,
    );

    let p_desel_start = fx.cell_center(r0, 0);
    let p_desel_end = fx.cell_center(r0 + 2, 0);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(p_desel_start)], Modifiers::CTRL);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::PointerMoved(p_desel_start),
            egui::Event::PointerButton {
                pos: p_desel_start,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::CTRL,
            },
        ],
        Modifiers::CTRL,
    );
    let out_desel = fx.run_full_frame(
        vec![egui::Event::PointerMoved(p_desel_end)],
        Modifiers::CTRL,
    );
    assert!(
        find_text_rect(&out_desel.shapes, "取消 3 行 × 1 列", true).is_some(),
        "Ctrl+drag deselect must show 取消 prefix with dimensions"
    );
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: p_desel_end,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::CTRL,
        }],
        Modifiers::CTRL,
    );

    // Dragging back to the 1x1 anchor hides the HUD cleanly while held, then extending again restores it.
    let p_back_start = fx.cell_center(r0, 2);
    let p_back_end = fx.cell_center(r0 + 5, 2);
    let p_back_mid = fx.cell_center(r0 + 2, 2);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(p_back_start)], Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::PointerMoved(p_back_start),
            egui::Event::PointerButton {
                pos: p_back_start,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    let out_ext = fx.run_full_frame(
        vec![egui::Event::PointerMoved(p_back_end)],
        Modifiers::NONE,
    );
    assert!(find_text_rect(&out_ext.shapes, "6 行 × 1 列", true).is_some());
    let out_home = fx.run_full_frame(
        vec![egui::Event::PointerMoved(p_back_start)],
        Modifiers::NONE,
    );
    assert_eq!(
        fx.app.sel_rect(),
        (r0, 2, r0, 2),
        "dragging back onto the anchor cell must shrink selection back to 1x1"
    );
    assert!(
        find_text_rect(&out_home.shapes, " 行 × ", false).is_none(),
        "dragging back onto the 1x1 anchor must hide the floating count HUD"
    );
    let out_home_sync = fx.run_full_frame(vec![], Modifiers::NONE);
    assert!(
        find_text_rect(&out_home_sync.shapes, "行 × ", false).is_none(),
        "after 1 frame sync neither floating HUD nor Name Box should display dimensions at 1x1"
    );
    assert_eq!(fx.app.editor.name_buf, cell_name(r0, 2));
    let out_re_ext = fx.run_full_frame(
        vec![egui::Event::PointerMoved(p_back_mid)],
        Modifiers::NONE,
    );
    assert!(
        find_text_rect(&out_re_ext.shapes, "3 行 × 1 列", true).is_some(),
        "re-extending selection must restore live count HUD"
    );
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: p_back_mid,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
}

#[test]
fn drag_selection_live_count_hud_headers_fill_handle_and_formula_pick() {
    let mut fx = DirtyFinanceSheetFixture::new("drag-count-headers-fill-formula", 1.25);
    let r0 = fx.ordinary_cell.0 + 2;

    // 1) Row header drag crossing 2 hidden rows at 125% zoom.
    {
        let sh = fx.app.wb.sheet_mut(0);
        sh.hidden_rows_user.insert(r0 + 2);
        sh.hidden_rows_user.insert(r0 + 3);
        sh.layout_dirty = true;
    }
    let _ = fx.settle(1);
    let rh_start = fx.row_header_center(r0);
    let rh_end = fx.row_header_center(r0 + 9);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(rh_start)], Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::PointerMoved(rh_start),
            egui::Event::PointerButton {
                pos: rh_start,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    // Intermediate move so egui's drag_started triggers cleanly.
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerMoved(fx.row_header_center(r0 + 4))],
        Modifiers::NONE,
    );
    let out_rh = fx.run_full_frame(
        vec![egui::Event::PointerMoved(rh_end)],
        Modifiers::NONE,
    );
    assert!(
        find_text_rect(&out_rh.shapes, "10 行 · 可见 8 行", true).is_some(),
        "row header drag across 10 rows with 2 hidden must show 10 行 · 可见 8 行"
    );
    let out_rh_hold = fx.run_full_frame(vec![], Modifiers::NONE);
    assert!(find_text_rect(&out_rh_hold.shapes, "10 行 · 可见 8 行", true).is_some());
    // Item #24a: Name Box reports visible row count ("8行") while floating HUD shows "10 行 · 可见 8 行".
    assert_eq!(fx.app.editor.name_buf, "8行");
    let out_rh_rel = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: rh_end,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
    assert!(find_text_rect(&out_rh_rel.shapes, "10 行 · 可见 8 行", true).is_none());

    // Unhide for subsequent checks.
    {
        let sh = fx.app.wb.sheet_mut(0);
        sh.hidden_rows_user.remove(&(r0 + 2));
        sh.hidden_rows_user.remove(&(r0 + 3));
        sh.layout_dirty = true;
    }
    let _ = fx.settle(1);

    // 2) Column header drag across 4 columns (B..E).
    let ch_start = fx.col_header_center(1);
    let ch_end = fx.col_header_center(4);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(ch_start)], Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::PointerMoved(ch_start),
            egui::Event::PointerButton {
                pos: ch_start,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerMoved(fx.col_header_center(2))],
        Modifiers::NONE,
    );
    let out_ch = fx.run_full_frame(
        vec![egui::Event::PointerMoved(ch_end)],
        Modifiers::NONE,
    );
    assert!(
        find_text_rect(&out_ch.shapes, "4 列", true).is_some(),
        "column header drag across B..E must show 4 列"
    );
    let _ = fx.run_full_frame(vec![], Modifiers::NONE);
    assert_eq!(fx.app.editor.name_buf, "4列");
    let out_ch_rel = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: ch_end,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
    assert!(find_text_rect(&out_ch_rel.shapes, "4 列", true).is_none());

    // 3) Fill handle drag: expand down 5 rows (+5 行) and shrink back up to clear 3 rows.
    fx.app.wb.sheet_mut(0).set(r0, 1, cell_num(10.0));
    fx.app.sel = (r0, 1);
    fx.app.sel_end = (r0, 1);
    let _ = fx.settle(2);
    let fill_handle_pos = |fx: &DirtyFinanceSheetFixture, r_bot: u32, c_right: u32| {
        let (_, _, cell_origin) = fx.grid_hit_origin();
        let (cols, rows) = fx.app.view_axes();
        let (fr, fc) = fx.app.wb.sheet(fx.app.sheet_idx).freeze.unwrap_or((0, 0));
        let scroll = fx.app.doc.view.scroll;
        let x = cell_origin.x + cols.pos(c_right) + cols.size(c_right)
            - if c_right >= fc { scroll.x } else { 0.0 };
        let y = cell_origin.y + rows.pos(r_bot) + rows.size(r_bot)
            - if r_bot >= fr { scroll.y } else { 0.0 };
        egui::pos2(x, y)
    };
    let fh1 = fill_handle_pos(&fx, r0, 1);
    let fh_dst = fx.cell_center(r0 + 5, 1);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(fh1)], Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::PointerMoved(fh1),
            egui::Event::PointerButton {
                pos: fh1,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerMoved(fx.cell_center(r0 + 2, 1))],
        Modifiers::NONE,
    );
    let out_fill = fx.run_full_frame(
        vec![egui::Event::PointerMoved(fh_dst)],
        Modifiers::NONE,
    );
    assert!(
        find_text_rect(&out_fill.shapes, "6 行 × 1 列 · +5 行", true).is_some(),
        "fill handle drag downward 5 rows must show 6 行 × 1 列 · +5 行"
    );
    let _ = fx.run_full_frame(vec![], Modifiers::NONE);
    assert_eq!(fx.app.editor.name_buf, "6行 × 1列");
    let out_fill_rel = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: fh_dst,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
    assert!(find_text_rect(&out_fill_rel.shapes, "6 行 × 1 列 · +5 行", true).is_none());
    assert_eq!(fx.app.sel_rect(), (r0, 1, r0 + 5, 1));

    // Drag fill handle back up inside B26:B31 to B28 -> clears bottom 3 rows, leaves 3 rows.
    let _ = fx.settle(1);
    let fh2 = fill_handle_pos(&fx, r0 + 5, 1);
    let fh_clear_dst = fx.cell_center(r0 + 2, 1);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(fh2)], Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::PointerMoved(fh2),
            egui::Event::PointerButton {
                pos: fh2,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerMoved(fx.cell_center(r0 + 4, 1))],
        Modifiers::NONE,
    );
    let out_clear = fx.run_full_frame(
        vec![egui::Event::PointerMoved(fh_clear_dst)],
        Modifiers::NONE,
    );
    assert!(
        find_text_rect(&out_clear.shapes, "清除 3 行 · 剩余 3 行", true).is_some(),
        "fill handle drag back up must show 清除 3 行 · 剩余 3 行"
    );
    let out_clear_rel = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: fh_clear_dst,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
    assert!(find_text_rect(&out_clear_rel.shapes, "清除 3 行 · 剩余 3 行", true).is_none());

    // Pressing Escape while dragging the fill handle cancels the fill and immediately dismisses the HUD.
    let _ = fx.settle(1);
    let fh3 = fill_handle_pos(&fx, r0 + 2, 1);
    let fh_esc_dst = fx.cell_center(r0 + 6, 1);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(fh3)], Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::PointerMoved(fh3),
            egui::Event::PointerButton {
                pos: fh3,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerMoved(fx.cell_center(r0 + 4, 1))],
        Modifiers::NONE,
    );
    let out_fill_pre_esc = fx.run_full_frame(
        vec![egui::Event::PointerMoved(fh_esc_dst)],
        Modifiers::NONE,
    );
    assert!(find_text_rect(&out_fill_pre_esc.shapes, "7 行 × 1 列 · +4 行", true).is_some());
    let out_fill_esc = fx.run_full_frame(
        vec![key_ev(Key::Escape, true, Modifiers::NONE)],
        Modifiers::NONE,
    );
    assert!(
        find_text_rect(&out_fill_esc.shapes, "7 行 × 1 列 · +4 行", true).is_none(),
        "Escape during fill handle drag must cancel drag and dismiss count HUD immediately"
    );
    let _ = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: fh_esc_dst,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );

    // 4) Formula reference drag (`=SUM(` then dragging across 5 rows × 1 col).
    let _ = fx.click_pos(fx.cell_center(r0, 4), Modifiers::NONE);
    let _ = fx.run_full_frame(vec![egui::Event::Text("=SUM(".into())], Modifiers::NONE);
    assert!(fx.app.editing.as_ref().is_some_and(|e| e.buf == "=SUM("));
    let fp_start = fx.cell_center(r0, 1);
    let fp_end = fx.cell_center(r0 + 4, 1);
    let _ = fx.run_full_frame(vec![egui::Event::PointerMoved(fp_start)], Modifiers::NONE);
    let _ = fx.run_full_frame(
        vec![
            egui::Event::PointerMoved(fp_start),
            egui::Event::PointerButton {
                pos: fp_start,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        Modifiers::NONE,
    );
    let out_fp = fx.run_full_frame(
        vec![egui::Event::PointerMoved(fp_end)],
        Modifiers::NONE,
    );
    assert!(
        find_text_rect(&out_fp.shapes, "5 行 × 1 列", true).is_some(),
        "formula range drag across 5 rows must show 5 行 × 1 列 HUD"
    );
    let _ = fx.run_full_frame(vec![], Modifiers::NONE);
    assert_eq!(fx.app.editor.name_buf, "5行 × 1列");
    let out_fp_rel = fx.run_full_frame(
        vec![egui::Event::PointerButton {
            pos: fp_end,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        Modifiers::NONE,
    );
    assert!(find_text_rect(&out_fp_rel.shapes, "5 行 × 1 列", true).is_none());
}

#[test]
fn paste_options_badge_switches_modes_and_dismisses_on_next_action() {
    crate::clear_test_clipboard();
    let mut fx = DirtyFinanceSheetFixture::new("paste-options-lifecycle", 1.0);
    fx.ctx.enable_accesskit();
    fx.app.wb.sheets.push(Sheet::new("Sheet2"));
    let bold_sid = fx.app.wb.styles.intern(CellStyle {
        bold: true,
        ..Default::default()
    });
    let src = (12u32, 1u32); // B13
    let dst = (12u32, 3u32); // D13
    let other = (12u32, 4u32); // E13
    {
        let sh = fx.app.wb.sheet_mut(0);
        sh.set(src.0, src.1, cell_formula("=10+5"));
        sh.set_style(src.0, src.1, bold_sid);
    }
    fx.app.recalc_all_and_deps_adaptive();

    let copy_and_paste = |fx: &mut DirtyFinanceSheetFixture| -> egui::FullOutput {
        fx.app.sel = src;
        fx.app.sel_end = src;
        fx.app.doc.view.extra_sel.clear();
        fx.app.doc.view.bump_extra_sel_rev();
        let ctx = fx.ctx.clone();
        fx.app.clip_copy(false, &ctx);
        fx.app.sel = dst;
        fx.app.sel_end = dst;
        let stamp = fx.app.clipboard.clip_stamp.clone();
        fx.app.clip_paste(false, stamp);
        fx.settle(2)
    };

    // 1) After paste, badge renders, toggles popup without clicking through to grid, and switches modes.
    let out = copy_and_paste(&mut fx);
    assert!(fx.app.editor.last_paste.is_some());
    let badge_rect = find_text_rect(&out.shapes, "粘贴选项", true)
        .expect("Paste Options badge must render immediately after paste");
    let _ = fx.click_pos(badge_rect.center(), Modifiers::NONE);
    let out_open = fx.settle(2);
    assert!(
        fx.app.editor.last_paste.as_ref().is_some_and(|lp| lp.popup_open),
        "clicking Paste Options badge must open its dropdown"
    );
    assert_eq!(fx.app.sel, dst, "clicking Paste Options badge must not move selection");
    let val_item = find_a11y_rect(&out_open, "仅粘贴数值 (123)")
        .expect("Values Only item must be visible when Paste Options popup is open");

    let _ = fx.click_pos(val_item.center(), Modifiers::NONE);
    let out_val = fx.settle(2);
    assert_eq!(fx.app.sel, dst, "clicking popup item must not click through to grid");
    assert_eq!(fx.app.wb.sheet(0).value(dst.0, dst.1), Value::Number(15.0));
    assert!(fx.app.wb.sheet(0).formula_of(dst.0, dst.1).is_none());
    assert!(
        fx.app.editor.last_paste.as_ref().is_some_and(|lp| !lp.popup_open && lp.mode == 1),
        "switching paste mode must close popup while keeping switcher ready for another immediate switch"
    );
    let badge_rect2 = find_text_rect(&out_val.shapes, "粘贴选项", true)
        .expect("badge stays available for immediate second mode switch");
    let _ = fx.click_pos(badge_rect2.center(), Modifiers::NONE);
    let out_open2 = fx.settle(2);
    let fx_item = find_a11y_rect(&out_open2, "仅粘贴公式 (fx)")
        .expect("Formulas Only item must be visible");
    let _ = fx.click_pos(fx_item.center(), Modifiers::NONE);
    let _ = fx.settle(2);
    assert_eq!(fx.app.wb.sheet(0).formula_of(dst.0, dst.1), Some("=10+5"));

    // 2) Clicking another cell dismisses the badge immediately.
    let out_other = fx.click_pos(fx.cell_center(other.0, other.1), Modifiers::NONE);
    assert_eq!(fx.app.sel, other);
    assert!(fx.app.editor.last_paste.is_none());
    assert!(find_text_rect(&out_other.shapes, "粘贴选项", true).is_none());

    // 3) Clicking even the exact same pasted cell dismisses the badge.
    let out = copy_and_paste(&mut fx);
    assert!(find_text_rect(&out.shapes, "粘贴选项", true).is_some());
    let out_same = fx.click_pos(fx.cell_center(dst.0, dst.1), Modifiers::NONE);
    assert!(fx.app.editor.last_paste.is_none());
    assert!(find_text_rect(&out_same.shapes, "粘贴选项", true).is_none());

    // 4) Keyboard navigation (ArrowDown) dismisses the badge.
    let _ = copy_and_paste(&mut fx);
    let out_nav = fx.run_full_frame(
        vec![key_ev(Key::ArrowDown, true, Modifiers::NONE)],
        Modifiers::NONE,
    );
    assert_eq!(fx.app.sel, (dst.0 + 1, dst.1));
    assert!(fx.app.editor.last_paste.is_none());
    assert!(find_text_rect(&out_nav.shapes, "粘贴选项", true).is_none());

    // 5) Escape: 1st Esc closes open dropdown (preserving marching ants), 2nd Esc dismisses badge + clip.
    let out = copy_and_paste(&mut fx);
    let badge_rect = find_text_rect(&out.shapes, "粘贴选项", true).unwrap();
    let _ = fx.click_pos(badge_rect.center(), Modifiers::NONE);
    assert!(fx.app.editor.last_paste.as_ref().is_some_and(|lp| lp.popup_open));
    let _ = fx.run_full_frame(
        vec![key_ev(Key::Escape, true, Modifiers::NONE)],
        Modifiers::NONE,
    );
    assert!(
        fx.app.editor.last_paste.as_ref().is_some_and(|lp| !lp.popup_open),
        "first Escape closes open Paste Options dropdown without discarding the switcher"
    );
    assert!(fx.app.clipboard.clip.is_some(), "first Escape must keep clipboard marching ants");
    let out_esc2 = fx.run_full_frame(
        vec![key_ev(Key::Escape, true, Modifiers::NONE)],
        Modifiers::NONE,
    );
    assert!(fx.app.editor.last_paste.is_none(), "second Escape dismisses Paste Options badge");
    assert!(fx.app.clipboard.clip.is_none(), "second Escape clears clipboard marching ants");
    assert!(find_text_rect(&out_esc2.shapes, "粘贴选项", true).is_none());

    // External paste (no internal clip): single Escape dismisses badge.
    fx.app.sel = dst;
    fx.app.sel_end = dst;
    fx.app.clip_paste(false, Some("999".into()));
    let _ = fx.settle(1);
    assert!(fx.app.clipboard.clip.is_none());
    assert!(fx.app.editor.last_paste.is_some());
    let out_ext_esc = fx.run_full_frame(
        vec![key_ev(Key::Escape, true, Modifiers::NONE)],
        Modifiers::NONE,
    );
    assert!(fx.app.editor.last_paste.is_none());
    assert!(find_text_rect(&out_ext_esc.shapes, "粘贴选项", true).is_none());

    // 6) Entering cell edit mode (even canceled via Esc) dismisses badge so it never pops back up.
    let _ = copy_and_paste(&mut fx);
    fx.app.begin_edit(None);
    assert!(fx.app.editing.is_some());
    assert!(fx.app.editor.last_paste.is_none());
    let out_cancel_edit = fx.run_full_frame(
        vec![key_ev(Key::Escape, true, Modifiers::NONE)],
        Modifiers::NONE,
    );
    assert!(fx.app.editing.is_none());
    assert!(fx.app.editor.last_paste.is_none());
    assert!(find_text_rect(&out_cancel_edit.shapes, "粘贴选项", true).is_none());

    // 7) Undo, Delete/Clear, new Copy, Sheet Switch (roundtrip), Save, and Canvas Object focus all dismiss badge.
    let _ = copy_and_paste(&mut fx);
    assert!(fx.app.apply_undo(false));
    let out_undo = fx.settle(1);
    assert!(fx.app.editor.last_paste.is_none());
    assert!(find_text_rect(&out_undo.shapes, "粘贴选项", true).is_none());

    let _ = copy_and_paste(&mut fx);
    fx.app.clear_selection();
    assert!(fx.app.editor.last_paste.is_none());

    let _ = copy_and_paste(&mut fx);
    let ctx = fx.ctx.clone();
    fx.app.clip_copy(false, &ctx);
    assert!(fx.app.editor.last_paste.is_none());

    let _ = copy_and_paste(&mut fx);
    assert!(fx.app.switch_sheet_view(1));
    assert!(fx.app.switch_sheet_view(0));
    let out_back = fx.settle(1);
    assert!(fx.app.editor.last_paste.is_none());
    assert!(find_text_rect(&out_back.shapes, "粘贴选项", true).is_none());

    let _ = copy_and_paste(&mut fx);
    fx.app.wb.path = Some(fx._env.path("saved_paste_badge.xlsx"));
    fx.app.save(false);
    assert!(fx.app.editor.last_paste.is_none());
    let save_deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while fx.app.tasks.saving.is_some() {
        assert!(
            std::time::Instant::now() < save_deadline,
            "background save timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        let _ = fx.settle(1);
    }

    let _ = copy_and_paste(&mut fx);
    fx.app.set_canvas_focus(CanvasFocus::Chart(fx.chart_idx));
    let out_obj = fx.settle(1);
    assert!(fx.app.editor.last_paste.is_none());
    assert!(find_text_rect(&out_obj.shapes, "粘贴选项", true).is_none());
    fx.app.clear_canvas_focus();

    // 8) Protection denial inside reapply_last_paste closes popup while keeping the accepted paste.
    let unlocked = fx.app.wb.styles.intern(CellStyle {
        locked: false,
        ..Default::default()
    });
    fx.app.wb.sheet_mut(0).set_style(dst.0, dst.1, unlocked);
    fx.app.sel = src;
    fx.app.sel_end = src;
    fx.app.clip_copy(false, &ctx);
    fx.app.sel = dst;
    fx.app.sel_end = dst;
    fx.app.wb.sheet_mut(0).protection = Some(Default::default());
    let stamp = fx.app.clipboard.clip_stamp.clone();
    fx.app.clip_paste(true, stamp);
    let out_prot = fx.settle(2);
    let badge_rect = find_text_rect(&out_prot.shapes, "粘贴选项", true).unwrap();
    let _ = fx.click_pos(badge_rect.center(), Modifiers::NONE);
    let out_prot_open = fx.settle(2);
    let keep_src = find_a11y_rect(&out_prot_open, "保留源格式").unwrap();
    let _ = fx.click_pos(keep_src.center(), Modifiers::NONE);
    let _ = fx.settle(2);
    assert!(fx.app.status.contains("受保护"), "{}", fx.app.status);
    assert!(
        fx.app.editor.last_paste.as_ref().is_some_and(|lp| !lp.popup_open && lp.mode == 1),
        "denied paste-option switch must close popup and preserve accepted mode"
    );
}

#[test]
fn paste_options_badge_clamps_inside_grid_and_hides_when_scrolled_out_or_modal() {
    crate::clear_test_clipboard();
    let mut fx = DirtyFinanceSheetFixture::new("paste-options-bounds", 1.0);
    // Build a 45-row block whose bottom extends below the visible grid viewport.
    {
        let sh = fx.app.wb.sheet_mut(0);
        for r in 10..55u32 {
            sh.set(r, 1, cell_num(-915_084.64));
        }
    }
    fx.app.sel = (10, 1);
    fx.app.sel_end = (54, 1);
    let ctx = fx.ctx.clone();
    fx.app.clip_copy(false, &ctx);
    fx.app.sel = (10, 4);
    fx.app.sel_end = (10, 4);
    let stamp = fx.app.clipboard.clip_stamp.clone();
    fx.app.clip_paste(false, stamp);

    let out = fx.settle(2);
    let content_rect = fx
        .app
        .interaction
        .last_grid_hit
        .as_ref()
        .expect("grid hit snapshot")
        .content_rect;
    let badge_rect = find_text_rect(&out.shapes, "粘贴选项", true)
        .expect("tall pasted block intersecting grid viewport must show Paste Options badge");
    assert!(
        badge_rect.top() >= content_rect.top()
            && badge_rect.bottom() <= content_rect.bottom()
            && badge_rect.left() >= content_rect.left()
            && badge_rect.right() <= content_rect.right(),
        "badge {badge_rect:?} must stay strictly inside grid content rect {content_rect:?} (never overlapping sheet tabs or ribbon)"
    );

    // Scrolling completely past the pasted block hides the badge instead of pinning it onto the ribbon.
    fx.app.doc.view.scroll.y = 5_000.0;
    let out_far = fx.settle(2);
    assert!(
        find_text_rect(&out_far.shapes, "粘贴选项", true).is_none(),
        "badge must hide when pasted range is scrolled completely out of the grid viewport"
    );
    assert!(
        fx.app.editor.last_paste.is_some(),
        "scrolling alone without moving selection or editing keeps last_paste until user moves on"
    );

    // Scrolling back reveals it again cleanly.
    fx.app.doc.view.scroll.y = 0.0;
    let out_back = fx.settle(2);
    let badge_rect = find_text_rect(&out_back.shapes, "粘贴选项", true)
        .expect("badge reappears when scrolling back to the untouched pasted range");

    // Opening a real modal dialog (e.g. Format Cells) hides the badge and closes its open dropdown.
    let _ = fx.click_pos(badge_rect.center(), Modifiers::NONE);
    let _ = fx.settle(1);
    assert!(fx.app.editor.last_paste.as_ref().is_some_and(|lp| lp.popup_open));
    fx.app.dialogs.format.fmt_dlg = true;
    let out_modal = fx.settle(1);
    assert!(find_text_rect(&out_modal.shapes, "粘贴选项", true).is_none());
    assert!(
        fx.app.editor.last_paste.as_ref().is_some_and(|lp| !lp.popup_open),
        "opening a modal overlay must close the Paste Options dropdown"
    );
}
