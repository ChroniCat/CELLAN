//! The number format presets of a value field, chosen from the list the user sees.
#![cfg(test)]

use super::refresh_tests::report_app;
use super::{FieldSettingsPopup, SheetApp};
use crate::test_env::TestEnv;
use eframe::egui::{self, Event, Pos2, Rect};
use sheetcore::{Cell, Value, Workbook, print};
use std::time::{Duration, Instant};

const AMOUNTS: [f64; 4] = [120_000.0, -35_000.0, 0.0, 123_456_789.25];
const SHOWN: [&str; 5] = ["12.0万", "-3.5万", "0.0万", "12345.7万", "12354.2万"];

struct Ui {
    app: Box<SheetApp>,
    ctx: egui::Context,
    labels: Vec<(String, Pos2)>,
}

impl Ui {
    fn new(mut app: Box<SheetApp>) -> Self {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        crate::ui_kit::apply_theme(&ctx);
        app.app.autosave = false;
        app.app.prefs.autorecover = false;
        app.app.prefs.local_history = false;
        app.app.prefs.backup_enabled = false;
        app.app.prefs.name_onboarded = true;
        app.doc.collab.auto_share = false;
        Self { app, ctx, labels: Vec::new() }
    }

    fn frame(&mut self, events: Vec<Event>) {
        let input = egui::RawInput {
            events,
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1690.0, 1050.0))),
            ..Default::default()
        };
        let mut frame = eframe::Frame::_new_kittest();
        let app = &mut self.app;
        let out = self.ctx.run(input, |ctx| eframe::App::update(&mut **app, ctx, &mut frame));
        self.labels.clear();
        fn collect(labels: &mut Vec<(String, Pos2)>, shape: &egui::Shape, clip: Rect) {
            match shape {
                egui::Shape::Text(t) => {
                    let at = t.galley.rect.translate(t.pos.to_vec2()).center();
                    if clip.contains(at) {
                        labels.push((t.galley.text().to_string(), at));
                    }
                }
                egui::Shape::Vec(all) => all.iter().for_each(|s| collect(labels, s, clip)),
                _ => {}
            }
        }
        for s in out.shapes {
            collect(&mut self.labels, &s.shape, s.clip_rect);
        }
    }

    fn settle(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut quiet = 0;
        while quiet < 6 {
            assert!(Instant::now() < deadline, "{}", self.app.status);
            self.frame(vec![]);
            std::thread::sleep(Duration::from_millis(4));
            let a = &self.app;
            let busy = a.tasks.busy || a.tasks.open_rx.is_some() || a.tasks.recalc_pending();
            quiet = if busy { 0 } else { quiet + 1 };
        }
    }

    fn find(&self, label: &str) -> Option<Pos2> {
        self.labels.iter().rev().find(|(s, _)| s == label).map(|(_, at)| *at)
    }

    fn click(&mut self, label: &str) {
        let at = self.find(label).unwrap_or_else(|| panic!("{label} is not shown"));
        self.frame(vec![Event::PointerMoved(at)]);
        for pressed in [true, false] {
            let button = egui::PointerButton::Primary;
            let modifiers = egui::Modifiers::NONE;
            self.frame(vec![Event::PointerButton { pos: at, button, pressed, modifiers }]);
        }
        for _ in 0..4 {
            self.frame(vec![]);
        }
    }
}

fn check(wb: &Workbook, step: &str) {
    for (r, raw) in AMOUNTS.iter().enumerate() {
        let r = r as u32 + 1;
        assert_eq!(wb.sheet(0).value(r, 1), Value::Number(*raw), "{step}");
        assert_eq!(wb.sheet(1).value(r, 1), Value::Number(*raw), "{step}");
    }
    assert_eq!(wb.sheet(1).value(5, 1), Value::Number(AMOUNTS.iter().sum()), "{step}");
    let shown: Vec<_> = (1..=5).map(|r| wb.display_cell(1, r, 1)).collect();
    assert_eq!(shown, SHOWN, "{step}");
}

#[test]
fn m5p1_1590_ten_thousands_are_scaled_and_not_only_labelled() {
    let env = TestEnv::new("m5p1-1590");
    let _chinese = env.chinese_controls();
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = report_app(false);
    for (r, (name, n)) in ["A", "B", "C", "D"].iter().zip(AMOUNTS).enumerate() {
        let sh = &mut app.wb.sheets[0];
        sh.set(r as u32 + 1, 0, Cell { value: Value::text(*name), formula: None });
        sh.set(r as u32 + 1, 1, Cell { value: Value::Number(n), formula: None });
    }
    let id = app.wb.pivots[0].id;
    app.wb.pivots[0].spec.source = (0, 0, 4, 1);
    assert!(app.recompute_pivot_by_id_checked(id, "seed", false));
    app.wb.sheets[1].cols.set(1, 245.0);
    app.sel = (1, 1);
    app.sel_end = app.sel;
    app.on_pivot_cell_clicked();

    let mut ui = Ui::new(app);
    ui.settle();
    assert!(ui.app.run_pivot_command("PivotActiveFieldSettings"));
    for _ in 0..5 {
        ui.frame(vec![]);
    }
    ui.click("自动（推荐）");
    // The preset is the last one of a scrolled list.
    let over = ui.labels.iter().find(|(s, _)| s.contains("美元")).unwrap().1;
    ui.frame(vec![Event::PointerMoved(over)]);
    for _ in 0..200 {
        if ui.find("万元显示").is_some() {
            break;
        }
        ui.frame(vec![Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -60.0),
            modifiers: egui::Modifiers::NONE,
        }]);
    }
    for _ in 0..40 {
        ui.frame(vec![]);
    }
    ui.click("万元显示");
    let Some(FieldSettingsPopup::Value { fmt_draft, .. }) = &ui.app.pivot_ui.field_settings else {
        panic!("the settings were closed")
    };
    // Excel reads `!` as a plain character, so the point has to be written another way.
    assert!(!fmt_draft.is_empty() && !fmt_draft.contains('!'), "{fmt_draft}");
    ui.click("应用");
    ui.settle();
    assert!(ui.app.pivot_ui.field_settings.is_none());
    check(&ui.app.wb, "applied");

    let path = env.path("wan.xlsx");
    sheetcore::xlsx::save_atomic(&path, &ui.app.wb).unwrap();
    let wb = sheetcore::xlsx::load(&path).unwrap();
    check(&wb, "reopened");

    let setup = print::effective_page_setup(&wb, 1);
    let layout = print::paginate(wb.sheet(1), &setup);
    let page = print::SheetPageRenderer::new(&wb, 1).page_ops(&layout, 0, wb.path.as_deref());
    let font = |bytes| sheetcore::pdf::Font::parse_static(bytes).unwrap();
    let pdf = env.path("wan.pdf");
    let bold = Some(font(crate::FONT_SANS_BOLD));
    print::export_pdf_pages_with_fonts(&wb, 1, &pdf, font(crate::FONT_SANS), bold, None, None).unwrap();
    let bytes = std::fs::read(&pdf).unwrap();
    let parsed =
        sheetcore::pdf_import::inspect_pdf(&bytes, &Default::default(), &Default::default()).unwrap();
    for s in SHOWN {
        assert!(page.texts.iter().any(|t| t.text == s), "{s} is not on the printed page");
        assert!(parsed.preview_rows.iter().flatten().any(|t| t == s), "{s} is not in the PDF");
    }
}
