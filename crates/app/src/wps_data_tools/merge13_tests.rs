//! Child of wps_data_tools/merge_tests.rs.
use crate::test_env::FixtureSheets as _;
use super::*;
use crate::audit_history_tests::{open, save as save_live};
use sheetcore::textbox::{ShapeKind, TextBox};

fn rect(id: u32, text: &str) -> TextBox {
    TextBox {
        id,
        name: format!("Rect{id}"),
        kind: ShapeKind::Rect,
        from: (id * 3, 0, 3, 0),
        to: (id * 3 + 2, 0, 7, 0),
        text: text.to_owned(),
        ..Default::default()
    }
}

#[test]
fn combine_1683_live_saved_target_keeps_new_and_old_shapes_on_undo_redo() {
    let env = TestEnv::new("m13-merge-undo");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut source = Workbook::new_blank();
    let sh = source.fixture_sheet_mut(0);
    sh.name = "Source".into();
    sh.set(0, 0, crate::audit_history_tests::num(42.));
    sh.textboxes = vec![rect(2, "First"), rect(3, "Second")];
    sh.textboxes_dirty = true;
    let input = save(&env, "Input.xlsx", &source);
    let raw = std::fs::read(&input).unwrap();
    for existing in [false, true] {
        let mut base = Workbook::new_blank();
        let sh = base.fixture_sheet_mut(0);
        sh.name = "Base".into();
        if existing {
            sh.set(0, 0, crate::audit_history_tests::num(71.));
            sh.textboxes = vec![rect(2, "BaseOnly")];
            sh.textboxes_dirty = true;
        }
        let dst = save(&env, &format!("Target-{existing}.xlsx"), &base);
        let mut app = open(&dst, "Merge");
        assert!(app.net.is_none());
        app.app.autosave = false;
        let depth = app.undo.depth().0;
        run_merge(&mut app, &ctx, |opts, a| {
            opts.selected_current.clear();
            opts.options.mode = MergeMode::CombineAsSheets;
            opts.options.target = MergeTarget::CurrentWorkbook;
            opts.options.sheet_name_prefix = true;
            opts.add_sources(vec![a.other_source(input.clone())], a.data_tool_asker());
        })
        .unwrap();
        assert_eq!(app.undo.depth().0, depth + 1);
        let check = |w: &Workbook| {
            assert_eq!(names(w), ["Base", "Input-Source"]);
            assert_eq!(w.sheet(1).value(0, 0), Value::Number(42.));
            let mut text = w
                .sheet(1)
                .textboxes
                .iter()
                .map(|t| t.text.as_str())
                .collect::<Vec<_>>();
            text.sort_unstable();
            assert_eq!(text, ["First", "Second"]);
            if existing {
                assert_eq!(w.sheet(0).value(0, 0), Value::Number(71.));
                assert_eq!(w.sheet(0).textboxes.len(), 1);
                assert_eq!(w.sheet(0).textboxes[0].text, "BaseOnly");
            }
        };
        for i in 0..2 {
            if i == 1 {
                assert!(app.apply_undo(false), "{}", app.status);
                assert_eq!(app.undo.depth().0, depth);
                save_live(&mut app);
                assert!(!app.wb.dirty && !app.has_pending_save(), "{}", app.status);
                let removed = sheetcore::xlsx::load(&dst).unwrap();
                assert_eq!(names(&removed), ["Base"]);
                assert!(app.apply_undo(true), "{}", app.status);
            }
            check(&app.wb);
            save_live(&mut app);
            assert!(!app.wb.dirty && !app.has_pending_save(), "{}", app.status);
            check(&sheetcore::xlsx::load(&dst).unwrap());
            assert_eq!(std::fs::read(&input).unwrap(), raw);
        }
        drop(app);
        let back = open(&dst, "Reopen");
        assert_eq!(back.wb.path.as_deref(), Some(dst.as_path()));
        check(&back.wb);
    }
}
