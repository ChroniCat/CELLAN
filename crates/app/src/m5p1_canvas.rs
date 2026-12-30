#![cfg(test)]
//! 画布、输入、单元格状态与异步任务的整帧回归。操作经 `eframe::App::update` 和真实 egui 事件进入，
//! 结果同时核对内存、历史和重开后的文件。

use crate::SheetApp;
use crate::test_env::TestEnv;
use eframe::egui::{self, Context, Event, Key, Modifiers, PointerButton, Pos2, Rect, Shape};
use sheetcore::{Cell, Value, Workbook, xlsx};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod atlas;
mod chart;
mod input;
mod loading;
mod native;
mod picture;
mod print;
mod room;
mod state;

pub(crate) const CTRL: Modifiers =
    Modifiers { alt: false, ctrl: true, shift: false, mac_cmd: false, command: true };

pub(crate) fn num(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}

pub(crate) fn text(s: &str) -> Cell {
    Cell { value: Value::Text(s.into()), formula: None }
}

pub(crate) fn formula(s: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(s.into()) }
}

/// 一个单元格的公式与结果，便于整格比较。
pub(crate) fn cell(wb: &Workbook, sheet: usize, r: u32, c: u32) -> (Option<String>, String) {
    let sh = wb.sheet(sheet);
    (sh.formula_of(r, c).map(str::to_owned), sh.value(r, c).display())
}

pub(crate) fn reopen(env: &TestEnv, tag: &str, wb: &Workbook) -> (PathBuf, Workbook) {
    let path = env.path(&format!("{tag}.xlsx"));
    xlsx::save_atomic(&path, wb).unwrap();
    let back = xlsx::load(&path).unwrap();
    (path, back)
}

fn painted_text(shape: &Shape, out: &mut Vec<(String, Pos2)>) {
    match shape {
        Shape::Text(t) => out.push((
            t.galley.text().to_owned(),
            Rect::from_min_size(t.pos, t.galley.size()).center(),
        )),
        Shape::Vec(all) => all.iter().for_each(|s| painted_text(s, out)),
        _ => {}
    }
}

/// 整个应用的一扇测试窗口。
pub(crate) struct Ui {
    pub(crate) a: Box<SheetApp>,
    pub(crate) ctx: Context,
    pub(crate) time: f64,
    pub(crate) paint: Vec<(String, Pos2)>,
}

impl Ui {
    pub(crate) fn new() -> Self {
        let ctx = Context::default();
        crate::install_fonts(&ctx);
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.local_history = false;
        a.app.prefs.name_onboarded = true;
        a.doc.collab.auto_share = false;
        Self { a, ctx, time: 0.0, paint: Vec::new() }
    }

    /// 已打开一份内存工作簿的窗口。
    pub(crate) fn with(build: impl FnOnce(&mut Workbook)) -> Self {
        let mut t = Self::new();
        t.a.workspace.show_start = false;
        t.a.workspace.has_open_workbook = true;
        build(&mut t.a.wb);
        sheetcore::formula::recalc_all_force(&mut t.a.wb);
        t.a.doc.calc.deps = sheetcore::formula::deps::Deps::build(&t.a.wb).into();
        t.a.doc.calc.deps_built = true;
        t.a.wb.dirty = false;
        t.idle(4);
        t
    }

    /// 从文件拖入打开，直到读盘和计算都结束。
    pub(crate) fn open(file: &Path) -> Self {
        let mut t = Self::new();
        t.idle(3);
        t.raw(Vec::new(), Modifiers::NONE, Some(file));
        t.settle(file);
        t
    }

    pub(crate) fn raw(&mut self, events: Vec<Event>, modifiers: Modifiers, drop: Option<&Path>) {
        let dropped_files = drop
            .map(|p| vec![egui::DroppedFile { path: Some(p.into()), ..Default::default() }])
            .unwrap_or_default();
        self.frame(egui::RawInput { events, modifiers, dropped_files, ..Default::default() });
    }

    /// 文件拖到 `at` 上方但还没有松手。
    pub(crate) fn hover_file(&mut self, file: egui::HoveredFile, at: Pos2) {
        for _ in 0..2 {
            self.frame(egui::RawInput {
                events: vec![Event::PointerMoved(at)],
                hovered_files: vec![file.clone()],
                ..Default::default()
            });
        }
    }

    fn frame(&mut self, input: egui::RawInput) {
        self.time += 0.04;
        let input = egui::RawInput {
            time: Some(self.time),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1500.0, 900.0))),
            ..input
        };
        let mut native = eframe::Frame::_new_kittest();
        let out = self.ctx.run(input, |ctx| eframe::App::update(&mut *self.a, ctx, &mut native));
        self.paint.clear();
        for s in &out.shapes {
            painted_text(&s.shape, &mut self.paint);
        }
    }

    pub(crate) fn idle(&mut self, frames: usize) {
        for _ in 0..frames {
            self.raw(Vec::new(), Modifiers::NONE, None);
        }
    }

    pub(crate) fn wait(&mut self, what: &str, mut done: impl FnMut(&mut SheetApp) -> bool) {
        let start = Instant::now();
        while !done(&mut self.a) {
            assert!(start.elapsed() < Duration::from_secs(20), "waiting for {what}");
            std::thread::sleep(Duration::from_millis(4));
            self.idle(1);
        }
    }

    pub(crate) fn settle(&mut self, file: &Path) {
        for _ in 0..4 {
            self.wait("the workbook to settle", |a| {
                a.wb.path.as_deref() == Some(file)
                    && !a.tasks.busy
                    && !a.has_pending_save()
                    && !a.tasks.recalc_pending()
                    && a.doc.calc.bg_recalc_rx.is_none()
                    && a.tasks.open_rx.is_none()
                    && a.tasks.open_aux_rx.is_none()
            });
            self.idle(1);
        }
    }

    /// 按下并松开一个键；`typed` 是同一帧到达的文字。
    pub(crate) fn key(&mut self, key: Key, modifiers: Modifiers, typed: Option<&str>) {
        for pressed in [true, false] {
            let mut events = vec![Event::Key {
                key,
                physical_key: Some(key),
                pressed,
                repeat: false,
                modifiers,
            }];
            if pressed && let Some(s) = typed {
                events.push(Event::Text(s.into()));
            }
            self.raw(events, modifiers, None);
        }
        self.idle(1);
    }

    pub(crate) fn click(&mut self, pos: Pos2, modifiers: Modifiers) {
        self.time += 0.65;
        self.raw(vec![Event::PointerMoved(pos)], modifiers, None);
        for pressed in [true, false] {
            let button = Event::PointerButton {
                pos,
                pressed,
                button: PointerButton::Primary,
                modifiers,
            };
            self.raw(vec![Event::PointerMoved(pos), button], modifiers, None);
        }
        self.idle(2);
    }

    /// 屏幕上某段文字的中心。
    pub(crate) fn find(&self, label: &str) -> Pos2 {
        self.paint
            .iter()
            .find(|(s, _)| s == label)
            .unwrap_or_else(|| panic!("{label:?} is not on screen"))
            .1
    }

    pub(crate) fn click_text(&mut self, label: &str, modifiers: Modifiers) {
        let pos = self.find(label);
        self.click(pos, modifiers);
    }

    /// 主网格里一个单元格的屏幕中心。
    pub(crate) fn grid(&self, r: u32, c: u32) -> Pos2 {
        let sh = self.a.wb.sheet(self.a.sheet_idx);
        self.a.interaction.last_pane
            + egui::vec2(
                crate::HEAD_W + sh.cols.pos(c) + sh.cols.size(c) * 0.5,
                crate::HEAD_H + sh.rows.pos(r) + sh.rows.size(r) * 0.5,
            )
    }

    pub(crate) fn select(&mut self, a: (u32, u32), b: (u32, u32)) {
        self.a.sel = a;
        self.a.sel_end = b;
        self.idle(1);
    }

    pub(crate) fn save(&mut self, file: &Path) -> Workbook {
        self.key(Key::S, CTRL, None);
        self.settle(file);
        assert!(!self.a.wb.dirty, "{}", self.a.status);
        xlsx::load(file).unwrap()
    }
}
