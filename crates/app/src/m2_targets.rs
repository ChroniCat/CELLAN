//! 机制 04 真实命令与数据落点检查。TestEnv 必须比该例的所有应用实例活得更久。
#[cfg(test)]
use crate::{SheetApp, test_env::TestEnv};
use eframe::egui;
use sheetcore::{Cell, Sheet, Value, Workbook, xlsx};

mod internal_refresh;
mod room;

#[cfg(test)]
fn fixture(tag: &str) -> TestEnv {
    let env = TestEnv::new(tag);
    env.sc("SC_AUTO_SHARE", "0");
    env
}

#[cfg(test)]
fn pair(_env: &TestEnv) -> (egui::Context, Box<SheetApp>) {
    let ctx = egui::Context::default();
    let mut a = SheetApp::new_with_context(&ctx, None);
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.backup_enabled = false;
    a.doc.collab.auto_share = false;
    assert!(a.net.is_none());
    a.wb.sheets.truncate(1);
    a.wb.sheet_mut(0).name = "Data".into();
    a.wb.sheets.push(Sheet::new("Report"));
    a.sheet_idx = 0;
    a.sel = (0, 0);
    a.sel_end = a.sel;
    (ctx, a)
}

#[cfg(test)]
fn number(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

#[cfg(test)]
fn reopen(env: &TestEnv, path: &str, wb: &Workbook) -> Workbook {
    let path = env.path(path);
    assert!(!path.exists());
    xlsx::save_atomic(&path, wb).unwrap();
    let after = xlsx::load(&path).unwrap();
    assert_eq!(after.sheets.len(), 2);
    assert_eq!(after.sheet(0).name, "Data");
    assert_eq!(after.sheet(1).name, "Report");
    after
}
