//! Optional guesses from two consecutive examples. The worker owns a bounded
//! read-only plan. Only an explicit Enter on a painted suggestion may submit it.
use crate::flash_fill::{Request, Stamp};
use crate::sheet_edit_target::SheetEditTarget;
use eframe::egui::{self, Event, Key, Modifiers};
use sheetcore::flashfill::{FlashFillPlan, flash_fill_snapshot};
use sheetcore::{Sheet, Workbook};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

const MAX_ROWS: u32 = 1024;
const MAX_EXAMPLE_BYTES: usize = 384;
type Suggestion = (Request, FlashFillPlan);

pub(super) struct Ghost {
    pub target: SheetEditTarget,
    pub stamp: Stamp,
    rx: mpsc::Receiver<Suggestion>,
    cancel: Arc<AtomicBool>,
    pub ready: Option<Suggestion>,
    pub shown: bool,
}

impl Drop for Ghost {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

pub(super) fn hint() -> &'static str {
    crate::i18n::pick(
        "智能填充预览 · 按 Enter 填充灰色建议，按 Esc 取消",
        "Flash Fill preview · Enter to accept the gray suggestions, Esc to dismiss",
    )
}

fn hidden(sheet: &Sheet, row: u32) -> bool {
    sheet.hidden_rows.contains(&row) || sheet.hidden_rows_user.contains(&row)
}

impl Ghost {
    pub fn start(
        wb: &Workbook,
        target: SheetEditTarget,
        stamp: Stamp,
        row: u32,
        col: u32,
    ) -> Option<Self> {
        let include_source_totals = stamp.include_source_totals;
        let sh = wb.sheets.get(target.sheet)?;
        let (next, selected_col) = target.at;
        if selected_col != col
            || next <= row
            || next - row > MAX_ROWS
            || hidden(sh, row)
            || hidden(sh, next)
            || !sh.input_state(next, col).is_empty()
            || !sh.input_state(row, col).is_literal()
        {
            return None;
        }
        let prev = (row.saturating_sub(MAX_ROWS)..row)
            .rev()
            .find(|&r| !hidden(sh, r))?;
        if !sh.input_state(prev, col).is_literal() {
            return None;
        }
        let first = wb.display_cell(target.sheet, prev, col);
        let second = wb.display_cell(target.sheet, row, col);
        if first == second
            || [&first, &second].iter().any(|s| {
                s.trim().is_empty() || s.len() > MAX_EXAMPLE_BYTES || s.contains(['\r', '\n'])
            })
        {
            return None;
        }
        // Automatic suggestions are deliberately local. Ctrl+E remains available
        // for wide tables, distant source columns, irregular or much larger blocks.
        let lo = col.saturating_sub(2);
        let hi = (col + 2).min(16_383);
        let sources: Vec<_> = (lo..=hi)
            .filter(|&c| {
                c != col
                    && [prev, row, next].into_iter().all(|r| {
                        sh.get_view(r, c)
                            .is_some_and(|cell| !cell.value().is_empty())
                    })
            })
            .collect();
        if sources.is_empty() {
            return None;
        }
        let mut snapshot = Workbook::default();
        snapshot.sheets.push(flash_fill_snapshot(sh));
        snapshot.styles = wb.styles.clone();
        snapshot.date_system = wb.date_system;
        let (tx, rx) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        std::thread::Builder::new()
            .name("flash-preview".into())
            .spawn(move || {
                let started = Instant::now();
                let live = |_: u32, _: u32| {
                    !stop.load(Ordering::Acquire) && started.elapsed() < Duration::from_millis(750)
                };
                let sheet = snapshot.sheet(0);
                for c in lo..=hi {
                    if [prev, row]
                        .iter()
                        .any(|&r| snapshot.display_cell(0, r, c).len() > MAX_EXAMPLE_BYTES)
                    {
                        return;
                    }
                }
                let mut bottom = row;
                for r in next..1_048_576 {
                    if !live(0, 0) {
                        return;
                    }
                    if !hidden(sheet, r) {
                        if !sheet.input_state(r, col).is_empty()
                            || !sources.iter().any(|&c| {
                                sheet.get_view(r, c).is_some_and(|v| !v.value().is_empty())
                            })
                        {
                            break;
                        }
                        bottom = r;
                    }
                    // Never present a truncated block as a complete suggestion.
                    if r - row > MAX_ROWS {
                        return;
                    }
                }
                if bottom < next {
                    return;
                }
                let req = Request {
                    rect: (prev, lo, bottom, hi),
                    anchor: (next, col),
                    examples: Some(vec![prev, row]),
                    include_source_totals,
                    ..Default::default()
                };
                let Ok(plan) = req.plan(&snapshot, 0, Some(&live)) else {
                    return;
                };
                if !live(0, 0)
                    || plan.needs_confirmation
                    || plan.unmatched > 0
                    || plan.example_rows != [prev, row]
                    || plan.dst_col != col
                    || plan.writes.first().is_none_or(|w| w.row != next)
                    || plan.writes.iter().any(|w| {
                        w.col != col
                            || w.row < next
                            || w.row > bottom
                            || w.text.len() > MAX_EXAMPLE_BYTES
                            || w.text.contains(['\r', '\n'])
                    })
                {
                    return;
                }
                let _ = tx.send((req, plan));
            })
            .ok()?;
        Some(Self {
            target,
            stamp,
            rx,
            cancel,
            ready: None,
            shown: false,
        })
    }

    pub fn poll(&mut self, ctx: &egui::Context) -> bool {
        if self.ready.is_none() {
            match self.rx.try_recv() {
                Ok(value) => self.ready = Some(value),
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(30))
                }
                Err(mpsc::TryRecvError::Disconnected) => return false,
            }
        }
        true
    }
}

pub(super) enum KeyAction {
    Wait,
    Dismiss,
    Escape,
    Accept,
}

pub(super) fn key_action(ctx: &egui::Context, shown: bool) -> KeyAction {
    if ctx.wants_keyboard_input()
        || ctx.is_context_menu_open()
        || ["grid_edit", "fx_edit"]
            .into_iter()
            .any(|id| crate::ui_kit::text_edit_ime_busy(ctx, egui::Id::new(id)))
    {
        return KeyAction::Dismiss;
    }
    ctx.input(|input| {
        let mut action = KeyAction::Wait;
        for event in &input.events {
            match event {
                Event::Ime(_)
                | Event::Text(_)
                | Event::Paste(_)
                | Event::Cut
                | Event::WindowFocused(false)
                | Event::PointerButton { pressed: true, .. } => return KeyAction::Dismiss,
                Event::Key {
                    key,
                    pressed: true,
                    repeat,
                    modifiers,
                    ..
                } => {
                    if *repeat
                        || *modifiers != Modifiers::NONE
                        || !matches!(action, KeyAction::Wait)
                    {
                        return KeyAction::Dismiss;
                    }
                    action = match key {
                        Key::Escape => KeyAction::Escape,
                        Key::Enter if shown => KeyAction::Accept,
                        _ => return KeyAction::Dismiss,
                    };
                }
                _ => {}
            }
        }
        action
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SheetApp, test_env::TestEnv, ui_prefs::UiPrefs};
    use sheetcore::{Cell, Value};

    fn text(s: &str) -> Cell {
        Cell {
            value: Value::text(s),
            formula: None,
        }
    }

    fn app(ctx: &egui::Context) -> Box<SheetApp> {
        let mut a = SheetApp::new_with_context(ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.prefs.name_onboarded = true;
        a.app.prefs.flash_fill_preview = true;
        a.app.prefs.autocomplete = false;
        a.doc.view.zoom = 1.25;
        a.wb.sheet_mut(0).freeze = Some((1, 2));
        for (r, value) in ["张三-研发", "李四-销售", "王五-财务", "陈六-人事"]
            .iter()
            .enumerate()
        {
            a.wb.sheet_mut(0).set(r as u32, 0, text(value));
        }
        a.sel = (0, 1);
        a.sel_end = a.sel;
        a
    }

    fn example(a: &mut SheetApp, value: &str) {
        a.begin_edit(Some(value.to_owned()));
        assert!(a.commit_edit(Some((1, 0))), "{}", a.status);
    }

    fn key(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn frame(a: &mut SheetApp, ctx: &egui::Context, events: Vec<Event>) -> egui::FullOutput {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(850., 460.),
            )),
            events,
            ..Default::default()
        };
        ctx.run(raw, |ctx| {
            a.handle_keys(ctx);
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| a.draw_grid_pane(ui, ctx, false));
        })
    }

    fn settle(a: &mut SheetApp, ctx: &egui::Context) -> egui::FullOutput {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let out = frame(a, ctx, vec![]);
            if a.editor.flash_ghost.as_ref().is_none_or(|g| g.shown) {
                return out;
            }
            assert!(Instant::now() < deadline, "灰色预览未结束 {}", a.status);
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    #[test]
    fn m6_flash_ghost_opt_in_enter_undo_and_persist() {
        let env = TestEnv::new("flash-ghost-enter");
        let path = env.path("settings.ini");
        assert!(!UiPrefs::load_from(&path).flash_fill_preview);
        assert!(!UiPrefs::load_from(&path).flash_fill_source_totals);
        let prefs = UiPrefs {
            flash_fill_preview: true,
            flash_fill_source_totals: true,
            ..Default::default()
        };
        prefs.save_to(&path);
        assert!(UiPrefs::load_from(&path).flash_fill_preview);
        assert!(UiPrefs::load_from(&path).flash_fill_source_totals);
        let ctx = egui::Context::default();
        let mut a = app(&ctx);
        example(&mut a, "研发");
        assert!(a.editor.flash_ghost.is_none());
        // Let the grid editor consume the first Enter. Only a distinct press
        // after it has surrendered focus may confirm the visible suggestion.
        a.begin_edit(Some("销售".into()));
        let _ = frame(&mut a, &ctx, vec![]);
        let _ = frame(&mut a, &ctx, vec![key(Key::Enter)]);
        let mut release = key(Key::Enter);
        if let Event::Key { pressed, .. } = &mut release {
            *pressed = false;
        }
        let _ = frame(&mut a, &ctx, vec![release]);
        assert!(a.editing.is_none());
        assert_eq!(a.sel, (2, 1));
        assert_eq!(a.wb.sheet(0).value(1, 1), Value::text("销售"));
        let original = (
            a.doc_gen,
            a.undo.top_undo_id(),
            a.wb.sheet(0).cell_version().clone(),
        );
        let out = settle(&mut a, &ctx);
        assert!(
            a.editor.flash_ghost.as_ref().is_some_and(|g| g.shown),
            "{}",
            a.status
        );
        let paint = out
            .shapes
            .iter()
            .find(|s| {
                matches!(&s.shape, egui::Shape::Text(t)
            if t.galley.text()=="财务" && t.fallback_color==crate::theme::palette().text_muted)
            })
            .expect("应在冻结列 B3 画出灰色建议");
        assert_eq!(a.grid_cell_at_pos(paint.clip_rect.center()), Some((2, 1)));
        assert_eq!(
            original,
            (
                a.doc_gen,
                a.undo.top_undo_id(),
                a.wb.sheet(0).cell_version().clone()
            )
        );
        assert!(a.wb.sheet(0).input_state(2, 1).is_empty());
        let _ = frame(&mut a, &ctx, vec![key(Key::Enter)]);
        assert!(a.editor.flash_ghost.is_none());
        assert_eq!(
            a.wb.sheet(0).value(2, 1),
            Value::text("财务"),
            "{}",
            a.status
        );
        assert_eq!(a.wb.sheet(0).value(3, 1), Value::text("人事"));
        assert!(a.apply_undo(false));
        assert_eq!(a.undo.top_undo_id(), original.1);
        assert_eq!(a.wb.sheet(0).value(1, 1), Value::text("销售"));
        assert!(a.wb.sheet(0).input_state(2, 1).is_empty());
        assert!(a.apply_undo(true));
        assert_eq!(a.wb.sheet(0).value(3, 1), Value::text("人事"));
    }

    #[test]
    fn m6_flash_ghost_escape_ime_edit_and_stale_selection() {
        let _env = TestEnv::new("flash-ghost-cancel");
        for case in [
            "escape", "ime", "edit", "move", "tab", "stale", "sheet", "disabled", "totals",
        ] {
            let ctx = egui::Context::default();
            let mut a = app(&ctx);
            example(&mut a, "研发");
            example(&mut a, "销售");
            let _ = settle(&mut a, &ctx);
            assert!(
                a.editor.flash_ghost.as_ref().is_some_and(|g| g.shown),
                "{case} {}",
                a.status
            );
            let original = a.undo.top_undo_id();
            let mut events = vec![key(Key::Enter)];
            match case {
                "escape" => events = vec![key(Key::Escape)],
                "ime" => events.insert(0, Event::Ime(egui::ImeEvent::Commit("字".into()))),
                "edit" => {
                    a.begin_edit(Some("另填".into()));
                    events.clear();
                }
                "move" => {
                    a.sel = (3, 1);
                    a.sel_end = a.sel;
                }
                "tab" => events = vec![key(Key::Tab)],
                "stale" => a.wb.sheet_mut(0).set(2, 0, text("已更改-后勤")),
                "sheet" => {
                    a.wb.sheets.push(Sheet::new("新表"));
                    a.switch_sheet_view(1);
                }
                "disabled" => a.app.prefs.flash_fill_preview = false,
                "totals" => a.app.prefs.flash_fill_source_totals = true,
                _ => unreachable!(),
            }
            let _ = frame(&mut a, &ctx, events);
            assert!(a.editor.flash_ghost.is_none(), "{case}");
            assert!(a.wb.sheet(0).input_state(2, 1).is_empty(), "{case}");
            assert!(a.wb.sheet(0).input_state(3, 1).is_empty(), "{case}");
            assert_eq!(a.undo.top_undo_id(), original, "{case}");
            if case == "ime" {
                assert_eq!(a.sel, (2, 1), "候选词确认不能换行");
                assert_eq!(a.editing.as_ref().map(|e| e.buf.as_str()), Some("字"));
            }
        }
    }

    #[test]
    fn m6_flash_ghost_refuses_invalid_or_oversized_ranges() {
        let _env = TestEnv::new("flash-ghost-bounds");
        for case in [
            "defaults",
            "oversize",
            "formula",
            "validation",
            "duplicate",
            "multiline",
        ] {
            let ctx = egui::Context::default();
            let mut a = app(&ctx);
            match case {
                "defaults" => {
                    a.app.prefs.flash_fill_preview = UiPrefs::default().flash_fill_preview
                }
                "oversize" => {
                    for r in 4..=MAX_ROWS + 2 {
                        a.wb.sheet_mut(0).set(r, 0, text("用户-财务"));
                    }
                }
                "formula" => a.wb.sheet_mut(0).set(
                    2,
                    1,
                    Cell {
                        value: Value::Empty,
                        formula: Some("=\"\"".into()),
                    },
                ),
                "validation" => a.wb.sheet_mut(0).dv.push(sheetcore::dv::DataValidation {
                    ranges: vec![(2, 1, 3, 1)],
                    kind: sheetcore::dv::DvKind::Whole,
                    f1: "1".into(),
                    f2: "10".into(),
                    ..Default::default()
                }),
                _ => {}
            }
            example(&mut a, "研发");
            example(
                &mut a,
                match case {
                    "duplicate" => "研发",
                    "multiline" => "销\n售",
                    _ => "销售",
                },
            );
            let before = (a.undo.top_undo_id(), a.doc_gen);
            let _ = settle(&mut a, &ctx);
            assert!(a.editor.flash_ghost.is_none(), "{case} {}", a.status);
            assert_eq!((a.undo.top_undo_id(), a.doc_gen), before);
            assert!(a.wb.sheet(0).input_state(3, 1).is_empty(), "{case}");
        }
    }

    #[test]
    fn m6_flash_unmatched_markers_follow_frozen_view_and_dismiss() {
        let _env = TestEnv::new("flash-markers");
        let ctx = egui::Context::default();
        let mut a = app(&ctx);
        for (r, value) in ["13812345678", "13900001111", "1234567", "13611112222"]
            .iter()
            .enumerate()
        {
            a.wb.sheet_mut(0).set(r as u32, 0, text(value));
        }
        a.wb.sheet_mut(0).set(0, 1, text("138****5678"));
        a.sel = (1, 1);
        a.sel_end = a.sel;
        a.flash_fill_from_shortcut();
        let marks = |a: &SheetApp, out: &egui::FullOutput| {
            out.shapes.iter().filter(|s| {
            matches!(&s.shape,egui::Shape::Path(p) if p.fill==crate::theme::palette().warn_fg
                && p.points.len()==3 && a.grid_cell_at_pos(s.clip_rect.center())==Some((2,1)))
        }).count()
        };
        let out = frame(&mut a, &ctx, vec![]);
        assert_eq!(marks(&a, &out), 1, "{}", a.status);
        assert!(a.wb.sheet(0).input_state(2, 1).is_empty());
        a.editor.last_flash_fill.as_mut().unwrap().dismissed = true;
        let out = frame(&mut a, &ctx, vec![]);
        assert_eq!(marks(&a, &out), 0);
    }
}
