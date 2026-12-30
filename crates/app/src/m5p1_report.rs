//! 形状、导入、预测、合并计算和图片从界面命令到保存重开的回归。
#![cfg(test)]
use crate::SheetApp;
use crate::test_env::TestEnv;
use eframe::egui;
use sheetcore::{Cell, Value, Workbook};
use std::path::Path;

mod books;
mod shapes;

fn number(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}

/// 打开磁盘上的工作簿，关掉自动保存、备份和自动分享。
fn open(path: &Path, ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.doc.collab.auto_share = false;
    app.app.autosave = false;
    app.app.prefs.backup_enabled = false;
    app.app.prefs.autorecover = false;
    app.wb = sheetcore::xlsx::load(path).unwrap();
    app.wb.path = Some(path.to_owned());
    app
}

fn frame(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0))),
        events,
        ..Default::default()
    };
    let mut native = eframe::Frame::_new_kittest();
    let _ = ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut native));
}

/// 按保存按钮的路径存回原文件，再从磁盘重新读一份。
fn save(app: &mut SheetApp) -> Workbook {
    let path = app.wb.path.clone().unwrap();
    app.save(false);
    let started = std::time::Instant::now();
    while app.has_pending_save() {
        assert!(started.elapsed() < std::time::Duration::from_secs(30), "保存超时");
        app.poll_save();
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    assert!(!app.wb.dirty, "{}", app.status);
    sheetcore::xlsx::load(&path).unwrap()
}

fn part(path: &Path, name: &str) -> String {
    String::from_utf8(sheetcore::xlsx::read_part(path, name).unwrap()).unwrap()
}
