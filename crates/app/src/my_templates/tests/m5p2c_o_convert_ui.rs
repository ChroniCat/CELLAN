#![cfg(test)]

use super::*;

fn right_click_convert(p: &mut Probe, label: &str) {
    let pos = p
        .nodes(Role::Button)
        .into_iter()
        .find(|(v, _)| v == label)
        .unwrap()
        .1;
    let _ = p.step(vec![egui::Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        let _ = p.step(vec![egui::Event::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Secondary,
            modifiers: Default::default(),
        }]);
    }
    let hit = p
        .nodes(Role::MenuItem)
        .into_iter()
        .chain(p.nodes(Role::Button))
        .find(|(v, _)| v == "转换为 XLSX")
        .expect("转换菜单");
    p.click_at(hit.1);
    p.settle();
}

#[test]
fn xls_template_context_menu_creates_a_copy_from_home_and_gallery() {
    for gallery in [true, false] {
        let env = TestEnv::new("template-context-conversion");
        let dir = dir(&env);
        let path = env.path("收支.XLS");
        sheetcore::xls_write::write(&path, &crate::document_tests::book(32.)).unwrap();
        store::add_file(&dir, &path).unwrap();
        let old = store::list(&dir).pop().unwrap();
        let original = std::fs::read(dir.join(&old.file)).unwrap();
        let mut p = Probe::new();
        p.go_home();
        p.until("模板缩略图", |a| a.app.my_templates.items().len() == 1);
        if gallery {
            p.click("模板库");
        }
        right_click_convert(&mut p, "收支");
        p.until("列出副本", |a| a.app.my_templates.items().len() == 2);
        assert!(p.app.workspace.show_start);
        assert_eq!(p.app.workspace.tabs.len(), 1);
        assert_eq!(std::fs::read(dir.join(old.file)).unwrap(), original);
        let copy = store::list(&dir)
            .into_iter()
            .find(|v| v.file.ends_with(".xlsx"))
            .unwrap();
        assert!(p.has(&copy.name));
        assert_eq!(
            sheetcore::xlsx::load(&dir.join(copy.file)).unwrap().sheets[0].value(0, 0),
            Value::Number(32.)
        );
    }
}

#[test]
fn recent_context_menu_creates_an_xlsx_without_opening_a_tab() {
    let env = TestEnv::new("recent-ui-conversion");
    let path = env.path("旧账.xls");
    sheetcore::xls_write::write(&path, &crate::document_tests::book(46.)).unwrap();
    let original = std::fs::read(&path).unwrap();
    crate::recent::touch(&path);
    let mut p = Probe::new();
    p.app.workspace.show_start = true;
    for _ in 0..4 {
        let _ = p.step(vec![]);
    }
    right_click_convert(&mut p, "旧账.xls");
    let copy = path.with_extension("xlsx");
    assert!(p.app.workspace.show_start);
    assert_eq!(p.app.workspace.tabs.len(), 1);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(
        sheetcore::xlsx::load(&copy).unwrap().sheets[0].value(0, 0),
        Value::Number(46.)
    );
    for _ in 0..4 {
        let _ = p.step(vec![]);
    }
    assert!(p.has("旧账.xlsx"));
    assert!(p.has("旧账.xls"));
}
