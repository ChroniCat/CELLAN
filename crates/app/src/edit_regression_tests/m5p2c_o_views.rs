#![cfg(test)]

use super::*;
fn base(ctx: &egui::Context) -> Box<SheetApp> {
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.doc.collab.auto_share = false;
    a.app.autosave = false;
    a.app.prefs.backup_enabled = false;
    a
}
fn window_click(a: &mut SheetApp, ctx: &egui::Context, rename: bool, s: &str) {
    fn find(shapes: &[egui::Shape], s: &str) -> Option<egui::Pos2> {
        shapes.iter().find_map(|v| match v {
            egui::Shape::Text(t) if t.galley.text() == s => {
                Some(t.galley.rect.translate(t.pos.to_vec2()).center())
            }
            egui::Shape::Vec(v) => find(v, s),
            _ => None,
        })
    }
    let run = |a: &mut SheetApp, events| {
        ctx.run(
            egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1024., 768.),
                )),
                ..Default::default()
            },
            |ctx| {
                if rename {
                    a.rename_dialog(ctx)
                } else {
                    a.view_new_dialog(ctx)
                }
            },
        )
    };
    for _ in 0..3 {
        let _ = run(a, vec![]);
    }
    let out = run(a, vec![]);
    let pos = out
        .shapes
        .iter()
        .find_map(|v| find(std::slice::from_ref(&v.shape), s))
        .unwrap();
    let _ = run(a, vec![egui::Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        let _ = run(
            a,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pressed,
                    pos,
                    button: egui::PointerButton::Primary,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }
}

fn view(a: &mut SheetApp, ctx: &egui::Context, n: &str) {
    a.ribbon_action("ViewNew", ctx);
    *a.dialogs.cell_sheet.view_new.as_mut().unwrap() = n.into();
    window_click(a, ctx, false, "确定");
}
fn write(path: &std::path::Path) -> sheetcore::Workbook {
    let mut w = sheetcore::Workbook::new_blank();
    w.sheets[0].name = "Origin".into();
    w.sheets[0].set(0, 0, number(50.));
    sheetcore::xlsx::save_atomic(path, &w).unwrap();
    sheetcore::xlsx::load(path).unwrap()
}
fn stored(w: &sheetcore::Workbook) -> Vec<crate::ui_prefs::SavedView> {
    crate::ui_prefs::bind_views(
        w,
        crate::ui_prefs::load_views(&w.path.as_ref().unwrap().to_string_lossy()),
    )
}
#[test]
fn creating_a_view_during_open_merges_the_disk_views() {
    let env = crate::test_env::TestEnv::new("qcview-aux");
    env.sc("SC_AUTO_SHARE", "0");
    for mode in ["early", "late"] {
        let ctx = egui::Context::default();
        let mut a = base(&ctx);
        let path = env.path(&format!("{mode}.xlsx"));
        a.wb = write(&path);
        view(&mut a, &ctx, "V1");
        view(&mut a, &ctx, "V2");
        let old = ui_prefs::load_views(&path.to_string_lossy());
        let before = old.len();
        let (tx, rx) = std::sync::mpsc::channel();
        let (at, ar) = std::sync::mpsc::channel();
        a.tasks.open_rx = Some(rx);
        a.tasks.open_aux_rx = Some(ar);
        a.tasks.open_aux_pending = true;
        a.tasks.busy = true;
        if mode == "parked" {
            a.open_in_new_tab(std::path::PathBuf::new());
            a.doc.collab.auto_share = false;
        }
        let disk = sheetcore::xlsx::load(&path).unwrap();
        tx.send(OpenMsg::Loaded(
            Box::new(disk),
            false,
            Box::default(),
            String::new(),
        ))
        .unwrap();
        a.poll_open();
        let pending = a.tasks.open_aux_pending;
        let busy = a.tasks.busy;
        if mode == "early" {
            view(&mut a, &ctx, "V3");
        }
        at.send(OpenAuxData {
            audit_verification: None,
            revisions: vec![],
            views: old,
            recent_paths: None,
            device_pubkey: None,
        })
        .unwrap();
        a.poll_open();
        if mode == "parked" {
            a.switch_tab(0);
        }

        assert!(pending && !busy);
        assert_eq!(before, 2);
        if mode == "late" {
            view(&mut a, &ctx, "V3");
        }
        let disk = stored(&a.wb);
        for list in [&disk, &a.doc.analysis.views] {
            assert_eq!(
                list.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(),
                ["V1", "V2", "V3"]
            );
            assert!(list.iter().all(|v| v.target(&a.wb) == Some(0)));
        }
        assert_eq!(a.doc.analysis.view_active, Some(2));
    }
}
#[test]
fn failed_view_save_keeps_the_old_view_and_allows_retry() {
    let env = crate::test_env::TestEnv::new("locked-view");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = base(&ctx);
    let path = env.path("views.xlsx");
    a.wb = write(&path);
    view(&mut a, &ctx, "V1");
    let entry = ui_prefs::views_path(&path.to_string_lossy()).unwrap();
    use std::os::windows::fs::OpenOptionsExt;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(entry)
        .unwrap();
    view(&mut a, &ctx, "V2");
    let status = a.status.clone();
    drop(lock);
    assert_eq!(stored(&a.wb).len(), 1);
    assert_eq!(a.doc.analysis.views.len(), 1);
    assert_eq!(a.doc.analysis.view_active, Some(0));
    assert_eq!(a.dialogs.cell_sheet.view_new.as_deref(), Some("V2"));
    assert!(!status.contains("已保存"));
    window_click(&mut a, &ctx, false, "确定");
    assert_eq!(stored(&a.wb).len(), 2);
    assert_eq!(a.doc.analysis.view_active, Some(1));
}
