#![cfg(test)]

use crate::app_state::StatusLevel;
use crate::cell_images::worker::{SheetCommitStamp, spawn_convert_prepare_job};
use crate::i18n::{self, AppLang};
use crate::long_edit::{PlanControl, Rect, SelectionPlan};
use crate::small_dialogs::review_security::{revert_revision, revision_panel};
use crate::test_env::TestEnv;
use crate::{SheetApp, theme};
use eframe::egui::{self, Color32, Pos2, RawInput, Vec2};
use sheetcore::cell_images::CellImage;
use sheetcore::image_batch::{
    ConvertDirection, ConvertOptions, EmbeddedConvertScope, FloatingConvertScope,
    plan_embedded_to_floating, plan_floating_to_embedded,
};
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::pic::Picture;
use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::PivotTableModel;
use sheetcore::pivot_multi::{AxisField, PivotSpec2, ShowAs, ValueField};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct LangGuard(AppLang);

impl LangGuard {
    fn set(lang: AppLang) -> Self {
        let prev = i18n::current_lang();
        i18n::set_current_lang(lang);
        Self(prev)
    }
}

impl Drop for LangGuard {
    fn drop(&mut self) {
        i18n::set_current_lang(self.0);
    }
}

fn find_text_color(out: &egui::FullOutput, needle: &str) -> Option<Color32> {
    fn walk(shape: &egui::Shape, needle: &str) -> Option<Color32> {
        match shape {
            egui::Shape::Text(t) if t.galley.text().contains(needle) => {
                let sec = t.galley.job.sections.first().map(|s| s.format.color);
                match sec {
                    Some(c) if c != Color32::PLACEHOLDER => Some(c),
                    _ => t.override_text_color.or(Some(t.fallback_color)),
                }
            }
            egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, needle)),
            _ => None,
        }
    }
    out.shapes.iter().find_map(|cs| walk(&cs.shape, needle))
}

fn encode_solid_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut cur = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(w, h, image::Rgba(rgba))
        .write_to(&mut cur, image::ImageFormat::Png)
        .unwrap();
    cur.into_inner()
}

fn sample_svg_bytes() -> Vec<u8> {
    br#"<svg width="40" height="30" xmlns="http://www.w3.org/2000/svg"><rect width="40" height="30" fill="blue"/></svg>"#
        .to_vec()
}

fn make_pivot_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.doc.collab.auto_share = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;

    let data = &mut app.wb.sheets[0];
    data.name = "Data".into();
    data.set(0, 0, Cell { value: Value::text("Region"), formula: None });
    data.set(0, 1, Cell { value: Value::text("Amount"), formula: None });
    data.set(1, 0, Cell { value: Value::text("North"), formula: None });
    data.set(1, 1, Cell { value: Value::Number(100.0_f64), formula: None });
    let source_id = data.identity;

    app.wb.sheets.push(Sheet::new("Report"));
    let spec = PivotSpec2 {
        source: (0, 0, 1, 1),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![ValueField {
            col: 1,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: vec![],
        layout: Default::default(),
    };
    let pivot = PivotTableModel::new(
        "Sales".into(),
        "Data".into(),
        Some(source_id),
        1,
        (0, 0),
        spec,
    );
    let id = pivot.id;
    app.wb.pivots.push(pivot);
    app.sheet_idx = 1;
    app.recompute_pivot_by_id(id, "init pivot", false);
    app
}

#[test]
fn m5p3b_526_multi_range_selection_plan_polls_cancel_and_accumulates_progress() {
    let _env = TestEnv::new("m5p3b-526-multi-range-cancel");

    // 1. Disjoint small rectangles (10 x 3,000 = 30,000 cells): cancel on first cell must stop
    //    within one poll window (<= 4,096 calls) and advance progress instead of visiting all 30k.
    let rects: Vec<Rect> = (0..10u32)
        .map(|i| (i * 3_001, 0, i * 3_001 + 2_999, 0))
        .collect();
    let mut wb = Workbook::new_blank();
    for &(r1, _, r2, _) in &rects {
        for r in r1..=r2 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number(4.0_f64),
                    formula: None,
                },
            );
        }
    }

    let ctl = Arc::new(PlanControl::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let cancel_ctl = Arc::clone(&ctl);
    let seen = Arc::clone(&calls);
    let plan = SelectionPlan::Literals(Arc::new(move |_| {
        if seen.fetch_add(1, Ordering::Relaxed) == 0 {
            cancel_ctl.cancel();
        }
        Ok(Some(Value::Number(3.0_f64)))
    }));

    let result = plan.work_out(&wb, 0, &rects, &ctl);
    let total_calls = calls.load(Ordering::Relaxed);
    assert!(matches!(result, Ok(None)), "cancelled plan must return Ok(None)");
    assert!(ctl.is_cancelled());
    assert!(
        total_calls <= 4_096,
        "multi-range cancel must stop within one poll window, visited {total_calls} cells"
    );
    assert!(
        ctl.done() > 0,
        "multi-range cancel must advance progress counter across rectangles, got done={}",
        ctl.done()
    );

    // 2. Uncancelled multi-range (10 x 500 = 5,000 cells): progress must accumulate mid-scan
    //    across small rectangles rather than staying 0.
    let small_rects: Vec<Rect> = (0..10u32)
        .map(|i| (i * 501, 0, i * 501 + 499, 0))
        .collect();
    let mut small_wb = Workbook::new_blank();
    for &(r1, _, r2, _) in &small_rects {
        for r in r1..=r2 {
            small_wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number(1.0_f64),
                    formula: None,
                },
            );
        }
    }
    let ctl2 = Arc::new(PlanControl::default());
    let count2 = Arc::new(AtomicUsize::new(0));
    let mid_done = Arc::new(AtomicUsize::new(0));
    let ctl2_ref = Arc::clone(&ctl2);
    let count2_ref = Arc::clone(&count2);
    let mid_done_ref = Arc::clone(&mid_done);
    let plan2 = SelectionPlan::Literals(Arc::new(move |_| {
        let idx = count2_ref.fetch_add(1, Ordering::Relaxed);
        if idx == 4_500 {
            mid_done_ref.store(ctl2_ref.done(), Ordering::Relaxed);
        }
        Ok(Some(Value::Number(2.0_f64)))
    }));

    let planned = match plan2.work_out(&small_wb, 0, &small_rects, &ctl2) {
        Ok(Some(p)) => p,
        Ok(None) => panic!("uncancelled plan must succeed"),
        Err(_) => panic!("uncancelled plan returned EditError"),
    };
    assert_eq!(planned.writes.len(), 5_000);
    assert!(
        mid_done.load(Ordering::Relaxed) >= 4_096,
        "progress must accumulate across 500-cell rectangles, observed mid_done={}",
        mid_done.load(Ordering::Relaxed)
    );
}

#[test]
fn m5p3b_1155_english_audit_revert_success_uses_accent_not_error_color() {
    let env = TestEnv::new("m5p3b-1155-audit-revert-color");
    env.sc("SC_AUTO_SHARE", "0");

    for (lang, ok_needle, err_needle) in [
        (AppLang::EnUs, "Reverted", "Later edits prevent reverting"),
        (AppLang::ZhCn, "已撤回", "目标已有后续改动"),
    ] {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        let _lang_guard = LangGuard::set(lang);
        app.app.prefs.lang = lang as u8;
        theme::set_current_theme(theme::AppTheme::Light);
        let pal = theme::palette();
        assert_ne!(pal.accent, pal.err_fg, "accent and err_fg must differ for test validity");
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.doc.collab.auto_share = false;

        let make_entry = |app: &SheetApp| {
            let mut entry = sheetcore::revision::Entry::new("tester", 0, "edit", "Sheet1");
            entry.cells.push(sheetcore::revision::Change {
                r: 0,
                c: 0,
                before: sheetcore::revision::Snap::from_cell(&Cell {
                    value: Value::text("before"),
                    formula: None,
                }),
                after: sheetcore::revision::Snap::from_cell(&Cell {
                    value: Value::text("after"),
                    formula: None,
                }),
                before_style: None,
                after_style: None,
            });
            entry.bind_local(app.doc_uid, &app.wb, [(0, 0, 0)].into_iter(), 1);
            entry
        };

        // 1. Successful revert must render in accent (success) color in both EN and ZH.
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::text("after"),
                formula: None,
            },
        );
        app.doc.audit.rev = vec![make_entry(&app)];
        app.dialogs.review.rev_open = true;
        revert_revision(&mut *app, 0);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("before"));

        let run_panel = |ctx: &egui::Context, app: &mut SheetApp| {
            let input = RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    Vec2::new(1280.0_f32, 800.0_f32),
                )),
                ..Default::default()
            };
            let _ = ctx.run(input.clone(), |c| revision_panel(&mut *app, c));
            ctx.run(input, |c| revision_panel(&mut *app, c))
        };

        let out_ok = run_panel(&ctx, &mut app);
        let ok_color = find_text_color(&out_ok, ok_needle).unwrap_or_else(|| {
            panic!("lang={lang:?} expected revert success label containing {ok_needle:?}")
        });
        assert_eq!(
            ok_color, pal.accent,
            "lang={lang:?} revert success message must use pal.accent, not pal.err_fg"
        );

        // 2. Conflicting revert (subsequent edit) must render in err_fg color in both EN and ZH.
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::text("later"),
                formula: None,
            },
        );
        app.doc.audit.rev = vec![make_entry(&app)];
        revert_revision(&mut *app, 0);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("later"));

        let out_err = run_panel(&ctx, &mut app);
        let err_color = find_text_color(&out_err, err_needle).unwrap_or_else(|| {
            panic!("lang={lang:?} expected revert conflict label containing {err_needle:?}")
        });
        assert_eq!(
            err_color, pal.err_fg,
            "lang={lang:?} revert conflict message must use pal.err_fg"
        );
    }
}

#[test]
fn m5p3b_1178_english_pivot_list_formulas_empty_emits_warn_notice() {
    let env = TestEnv::new("m5p3b-1178-pivot-list-formulas");
    env.sc("SC_AUTO_SHARE", "0");

    for lang in [AppLang::ZhCn, AppLang::EnUs] {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = make_pivot_app(&ctx);
        let _lang_guard = LangGuard::set(lang);
        app.app.prefs.lang = lang as u8;
        let sheets_before = app.wb.sheets.len();

        // 1. Inside PivotTable with no calculated fields/items: must warn in both ZH and EN.
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        app.app.feedback.note_input(10.0_f64);
        app.pivot_list_formulas();
        assert_eq!(app.wb.sheets.len(), sheets_before, "no sheet should be inserted");
        let notice = app.app.take_action_notice(&app.status, 10.1_f64);
        assert_eq!(
            app.app.status_level,
            StatusLevel::Warn,
            "lang={lang:?} empty pivot_list_formulas must set Warn level, status={}",
            app.status
        );
        assert_eq!(
            notice.as_ref().map(|n| n.level),
            Some(StatusLevel::Warn),
            "lang={lang:?} empty pivot_list_formulas must emit Warn action notice, status={}",
            app.status
        );

        // 2. Outside PivotTable: must also emit Warn notice in both ZH and EN.
        app.sel = (20, 20);
        app.sel_end = (20, 20);
        app.app.feedback.note_input(20.0_f64);
        app.pivot_list_formulas();
        assert_eq!(app.wb.sheets.len(), sheets_before);
        let notice_outside = app.app.take_action_notice(&app.status, 20.1_f64);
        assert_eq!(
            notice_outside.as_ref().map(|n| n.level),
            Some(StatusLevel::Warn),
            "lang={lang:?} outside-pivot list_formulas must emit Warn notice, status={}",
            app.status
        );
    }
}

#[test]
fn m5p3b_1565_batch_image_convert_partial_failure_reports_failed_items_both_directions() {
    let env = TestEnv::new("m5p3b-1565-convert-partial");
    env.sc("SC_AUTO_SHARE", "0");
    let _lang_guard = LangGuard::set(AppLang::ZhCn);

    let png_bytes = encode_solid_png(32, 24, [192, 70, 45, 255]);
    let svg_bytes = sample_svg_bytes();

    // 1. Floating -> Embedded partial failure (1 valid PNG at C13 + 1 unsupported SVG at C22).
    {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.doc.collab.auto_share = false;

        let sh = &mut app.wb.sheets[0];
        sh.pictures.push(Picture {
            rect: (12, 2, 15, 4),
            ext: "png".into(),
            name: "banner".into(),
            part: sheetcore::pic_write::memory_part(&png_bytes, "png"),
            data: Some(Arc::new(png_bytes.clone())),
            ..Default::default()
        });
        sh.pictures.push(Picture {
            rect: (21, 2, 24, 4),
            ext: "svg".into(),
            name: "vector".into(),
            part: "xl/media/vector.svg".into(),
            data: Some(Arc::new(svg_bytes.clone())),
            ..Default::default()
        });

        let opts = ConvertOptions {
            direction: ConvertDirection::FloatingToEmbedded,
            floating_scope: FloatingConvertScope::EntireSheet,
            ..Default::default()
        };
        let plan = plan_floating_to_embedded(&app.wb, 0, &[], &[], &opts);
        assert_eq!(plan.ready_count, 2);
        let stamp = SheetCommitStamp::capture(app.doc_uid, app.workspace.wb_epoch, &app.wb, 0)
            .expect("stamp");
        let prepared = spawn_convert_prepare_job(&app.wb, stamp, &plan, opts, false)
            .wait()
            .expect("partial floating->embedded prepare must succeed");
        assert_eq!(prepared.converted_count, 1);
        assert_eq!(prepared.failed_items.len(), 1);

        let msg = app
            .commit_prepared_convert_images(prepared)
            .expect("partial floating->embedded commit must succeed");
        assert!(app.wb.sheet(0).formula_of(12, 2).is_some(), "C13 should hold embedded PNG");
        assert_eq!(
            app.wb.sheet(0).pictures.len(),
            1,
            "failed SVG original must remain on sheet"
        );
        assert_eq!(app.wb.sheet(0).pictures[0].name, "vector");
        assert!(
            msg.contains("失败") && msg.contains("vector") && msg.contains("C22"),
            "Floating->Embedded partial completion feedback must include failure count, item name, location, and reason; got: {msg}"
        );
        assert!(
            msg.contains("不支持") || msg.contains("无法识别") || msg.contains("格式"),
            "Floating->Embedded partial completion feedback must include failure reason; got: {msg}"
        );
    }

    // 2. Embedded -> Floating partial failure (1 valid PNG at B2 + 1 unsupported SVG at B3).
    {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.doc.collab.auto_share = false;

        app.wb.cell_images.insert(
            "ID_GOOD".into(),
            CellImage {
                data: Arc::new(png_bytes.clone()),
                ext: "png".into(),
                alt: "good_cell".into(),
                width: 32,
                height: 24,
            },
        );
        app.wb.cell_images.insert(
            "ID_BAD".into(),
            CellImage {
                data: Arc::new(svg_bytes.clone()),
                ext: "svg".into(),
                alt: "bad_svg_cell".into(),
                width: 40,
                height: 30,
            },
        );
        app.wb.sheets[0].set(
            1,
            1,
            Cell {
                value: Value::text("good_cell"),
                formula: Some("_xlfn.DISPIMG(\"ID_GOOD\",1)".into()),
            },
        );
        app.wb.sheets[0].set(
            2,
            1,
            Cell {
                value: Value::text("bad_svg_cell"),
                formula: Some("_xlfn.DISPIMG(\"ID_BAD\",1)".into()),
            },
        );

        let opts = ConvertOptions {
            direction: ConvertDirection::EmbeddedToFloating,
            embedded_scope: EmbeddedConvertScope::EntireSheet,
            clear_source_cell: true,
            ..Default::default()
        };
        let plan = plan_embedded_to_floating(&app.wb, 0, &[], &opts);
        assert_eq!(plan.ready_count, 2);
        let stamp = SheetCommitStamp::capture(app.doc_uid, app.workspace.wb_epoch, &app.wb, 0)
            .expect("stamp");
        let prepared = spawn_convert_prepare_job(&app.wb, stamp, &plan, opts, false)
            .wait()
            .expect("partial embedded->floating prepare must succeed");
        assert_eq!(prepared.converted_count, 1);
        assert_eq!(prepared.failed_items.len(), 1);

        let msg = app
            .commit_prepared_convert_images(prepared)
            .expect("partial embedded->floating commit must succeed");
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);
        assert_eq!(app.wb.sheet(0).pictures[0].name, "good_cell");
        assert!(app.wb.sheet(0).formula_of(1, 1).is_none(), "B2 should be cleared");
        assert!(
            app.wb.sheet(0).formula_of(2, 1).is_some(),
            "failed B3 embedded image must remain untouched"
        );
        assert!(
            msg.contains("失败") && msg.contains("bad_svg_cell") && msg.contains("B3"),
            "Embedded->Floating partial completion feedback must include failure count, item name, location, and reason; got: {msg}"
        );
        assert!(
            msg.contains("不支持") || msg.contains("无法识别") || msg.contains("格式"),
            "Embedded->Floating partial completion feedback must include failure reason; got: {msg}"
        );
    }

    // 3. Control: all-succeed and all-fail Floating -> Embedded.
    {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        for (idx, row) in [(0u32, 2u32), (1, 6)] {
            app.wb.sheets[0].pictures.push(Picture {
                rect: (row, 1, row + 2, 3),
                ext: "png".into(),
                name: format!("ok_{idx}"),
                part: sheetcore::pic_write::memory_part(&png_bytes, "png"),
                data: Some(Arc::new(png_bytes.clone())),
                ..Default::default()
            });
        }
        let opts = ConvertOptions {
            direction: ConvertDirection::FloatingToEmbedded,
            floating_scope: FloatingConvertScope::EntireSheet,
            ..Default::default()
        };
        let plan = plan_floating_to_embedded(&app.wb, 0, &[], &[], &opts);
        let stamp = SheetCommitStamp::capture(app.doc_uid, app.workspace.wb_epoch, &app.wb, 0)
            .expect("stamp");
        let prepared = spawn_convert_prepare_job(&app.wb, stamp, &plan, opts, false)
            .wait()
            .expect("all-PNG prepare must succeed");
        let msg = app.commit_prepared_convert_images(prepared).unwrap();
        assert!(!msg.contains("失败"), "all-succeed message must not report failure: {msg}");
        assert!(app.wb.sheet(0).pictures.is_empty());

        // All-fail: 2 SVGs -> Err with item name/reason, sheet unchanged.
        app.wb.sheets[0].pictures.push(Picture {
            rect: (10, 1, 12, 3),
            ext: "svg".into(),
            name: "only_svg".into(),
            part: "xl/media/only.svg".into(),
            data: Some(Arc::new(svg_bytes)),
            ..Default::default()
        });
        let opts_fail = ConvertOptions {
            direction: ConvertDirection::FloatingToEmbedded,
            floating_scope: FloatingConvertScope::EntireSheet,
            ..Default::default()
        };
        let plan_fail = plan_floating_to_embedded(&app.wb, 0, &[], &[], &opts_fail);
        let stamp_fail =
            SheetCommitStamp::capture(app.doc_uid, app.workspace.wb_epoch, &app.wb, 0)
                .expect("stamp");
        let err = spawn_convert_prepare_job(&app.wb, stamp_fail, &plan_fail, opts_fail, false)
            .wait()
            .expect_err("all-SVG prepare must fail");
        assert!(err.contains("only_svg"), "all-fail error must name failed item: {err}");
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);
    }
}
