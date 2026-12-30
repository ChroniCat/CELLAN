#![cfg(test)]

use super::*;
#[test]
fn m5p2a_1354_explicit_period_one_disables_seasonality() {
    let env = crate::test_env::TestEnv::new("forecast-period");
    env.sc("SC_AUTO_SHARE", "0");
    for (season, expected) in [(0, 2.), (1, 1.), (2, 2.)] {
        let ctx = egui::Context::default();
        let mut a = SheetApp::new_with_context(&ctx, None);
        for i in 0..32 {
            a.wb.sheets[0].set(
                i,
                0,
                Cell {
                    value: Value::Number(if i % 2 == 0 { 10. } else { 20. }),
                    formula: None,
                },
            );
        }
        a.forecast_run_opts("A1:A32", 1, season, 95).unwrap();
        assert_eq!(a.wb.sheets[1].value(4, 8), Value::Number(expected));
    }
}

#[test]
fn m5p2a_566_reply_count_excludes_first_entry() {
    let _env = crate::test_env::TestEnv::new("comments-root");
    let ctx = egui::Context::default();
    let mut a = SheetApp::new_with_context(&ctx, None);
    a.set_comment_cell(0, 0, 0, "legacy", Some("Q"), false)
        .unwrap();
    a.set_comment_cell(0, 1, 0, "just me", Some("Q"), true)
        .unwrap();
    a.set_comment_cell(0, 2, 0, "topic", Some("Q"), true)
        .unwrap();
    a.reply_comment_cell(0, 2, 0, "reply", Some("T")).unwrap();
    let counts = a
        .collect_comment_items(false)
        .iter()
        .map(|v| v.reply_count)
        .collect::<Vec<_>>();
    let j = a.export_comments_summary_sheet(false).unwrap();
    assert_eq!(
        [1, 2, 3].map(|r| a.wb.sheet(j).value(r, 7)),
        [0., 0., 1.].map(Value::Number)
    );
    assert_eq!(counts, [0, 0, 1]);
}
#[test]
fn m5p2a_1087_whole_book_preview_includes_later_and_sparse_cells() {
    let _env = crate::test_env::TestEnv::new("zh-whole");
    let generic = sheetcore::zhconv::Variant::Generic;
    let text = sheetcore::wps_data::text_cell;
    for n in [5000, 5001, 400001] {
        let ctx = egui::Context::default();
        let mut a = SheetApp::new_with_context(&ctx, None);
        if n < 10000 {
            for i in 0..n {
                a.wb.sheets[0].set(i, 0, text("以后"));
            }
            a.wb.sheets.push(sheetcore::Sheet::new("Other"));
            a.wb.sheets[1].set(0, 0, text("以后"));
        } else {
            a.wb.sheets[0].set(0, 0, text("以后"));
            a.wb.sheets[0].set(n, 1, text("以后"));
        }
        a.dialogs.review.zh_preview_variant = generic;
        a.dialogs.review.zh_preview_all_sheets = true;
        a.zh_preview_scan();
        let len = a.dialogs.review.zh_preview.len();
        assert_eq!(len, if n < 10000 { n as usize + 1 } else { 2 });
        a.zh_apply_preview();
        let (sheet, r, c) = if n < 10000 { (1, 0, 0) } else { (0, n, 1) };
        assert_eq!(a.wb.sheet(sheet).value(r, c), Value::text("以後"));
        assert_eq!(a.undo.depth(), (1, 0));
    }
}
#[test]
fn m5p2a_1350_dedup_count_tracks_filtered_rows_across_async_threshold() {
    use crate::test_env::TestEnv;
    fn number(v: f64) -> Cell {
        Cell {
            value: Value::Number(v),
            formula: None,
        }
    }
    fn settle(a: &mut crate::SheetApp) {
        let t = std::time::Instant::now();
        while a.tasks.reorder.is_some() {
            a.poll_reorder();
            assert!(t.elapsed().as_secs() < 60);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    let _e = TestEnv::new("qhtools7hidden");
    let ctx = eframe::egui::Context::default();
    let mk = || {
        let mut p = crate::ui_prefs::UiPrefs::default();
        p.user_name = "synthetic".into();
        let mut app = crate::SheetApp::new_with_prefs(&ctx, None, Some(p));
        app.workspace.detached_canvas = false;
        app
    };

    for (n, hide) in [(50000, true), (50001, true), (50001, false)] {
        let mut a = mk();
        let sh = a.wb.sheet_mut(0);
        for r in 0..n {
            sh.set(r, 0, number(if r == 2 { 1. } else { r as f64 }));
            sh.set(r, 1, number(r as f64));
        }
        if hide {
            sh.hidden_rows.insert(2);
        }
        a.sel = (0, 0);
        a.sel_end = (n - 1, 1);
        a.open_dedup_dialog();
        let d = a.dialogs.data.dedup_dlg.as_mut().unwrap();
        d.header = false;
        d.cols = vec![true, false];
        let rect = d.rect;
        let t = std::time::Instant::now();
        let preview = loop {
            let _ = ctx.run(Default::default(), |ctx| a.dedup_dialog(ctx));
            if let Some(x) = &a.dialogs.data.dedup_dlg.as_ref().unwrap().cached_dup {
                break x.1;
            }
            assert!(t.elapsed().as_secs() < 25);
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        if n==50000 && hide {
            a.wb.sheet_mut(0).hidden_rows.remove(&2);
            let _ = ctx.run(Default::default(), |ctx| a.dedup_dialog(ctx));
            assert_eq!(a.dialogs.data.dedup_dlg.as_ref().unwrap().cached_dup.as_ref().unwrap().1,1);
            a.wb.sheet_mut(0).hidden_rows.insert(2);
        }
        a.dialogs.data.dedup_dlg.take();
        a.apply_dedup(rect, false, &[0]);
        settle(&mut a);
        assert_eq!(a.undo.depth(), (usize::from(!hide), 0));
        assert_eq!(preview, usize::from(!hide));
    }
}
