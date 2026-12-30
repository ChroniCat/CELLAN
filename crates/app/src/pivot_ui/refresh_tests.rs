use super::*;
use super::wps_interact::PivotCellContext;
use crate::test_env::TestEnv;

mod m417;
mod m4x17;
mod m5p1_edit_pivot;

#[cfg(test)]
#[test]
fn classic_field_drag_does_not_reinterpret_another_reports_column() {
    use egui::{Event as E, Modifiers as M, Pos2, RawInput};
    let env = TestEnv::new("pivot-drag-cross");
    let _display_guard = env.chinese_controls();
    env.sc("SC_AUTO_SHARE", "0");
    for mode in ["cross", "same", "inactive", "overlap"] {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut a = report_app(false);
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.user_name = "测试甲".into();
        a.app.my_name = "测试甲".into();
        a.app.prefs.name_onboarded = true;
        a.wb.sheets.push(Sheet::new("Other"));
        {
            let s = &mut a.wb.sheets[2];
            s.set(0, 0, text("Buyer"));
            s.set(0, 1, text("Fee"));
            s.set(0, 2, text("Qty"));
            s.set(1, 0, text("North"));
            s.set(1, 1, number(12.));
            s.set(1, 2, number(5.));
        }
        a.wb.sheets[0].set(0, 2, text("Budget"));
        a.wb.sheets[0].set(1, 2, number(95000.));
        let p = &mut a.wb.pivots[0];
        p.spec.source = (0, 0, 1, 2);
        p.options.classic_layout = true;
        p.ensure_ext_synced();
        let mut b = PivotTableModel::new(
            "Purchases".into(),
            "Other".into(),
            Some(a.wb.sheet(2).identity),
            1,
            (if mode == "overlap" { 4 } else { 9 }, 0),
            a.wb.pivots[0].spec.clone(),
        );
        b.options.classic_layout = mode != "inactive";
        b.ensure_ext_synced();
        a.wb.pivots.push(b);
        for i in 0..2 {
            let id = a.wb.pivots[i].id;
            a.recompute_pivot_by_id(id, "init", false);
        }
        a.sel = (1, 0);
        a.sel_end = a.sel;
        a.on_pivot_cell_clicked();
        a.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::PivotFields);
        a.pivot_ui.sidebar_pinned = true;
        let frame = |a: &mut SheetApp, events: Vec<E>| {
            let mut fr = eframe::Frame::_new_kittest();
            ctx.run(
                RawInput {
                    events,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1440., 990.))),
                    ..Default::default()
                },
                |ctx| eframe::App::update(a, ctx, &mut fr),
            )
        };
        let labels = |out: &egui::FullOutput| {
            out.shapes
                .iter()
                .filter_map(|v| {
                    if let egui::Shape::Text(t) = &v.shape {
                        let p = t.galley.rect.translate(t.pos.to_vec2()).center();
                        v.clip_rect
                            .contains(p)
                            .then_some((t.galley.text().to_string(), p))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        };
        for _ in 0..10 {
            let _ = frame(&mut a, vec![]);
        }
        let obs = |w: &sheetcore::Workbook| {
            w.pivots
                .iter()
                .map(|p| {
                    format!(
                        "{} values={:?} cells={:?}",
                        p.name,
                        p.spec.values.iter().map(|v| v.col).collect::<Vec<_>>(),
                        (p.rect.0..=p.rect.2)
                            .map(|r| (p.rect.1..=p.rect.3)
                                .map(|c| w.display_cell(1, r, c))
                                .collect::<Vec<_>>())
                            .collect::<Vec<_>>()
                    )
                })
                .collect::<Vec<_>>()
        };
        let lab = labels(&frame(&mut a, vec![]));
        let Some((_, start)) = lab.iter().find(|(s, _)| s == "Budget") else {
            panic!("mode={mode} missing drag source")
        };
        let start = *start;
        let button = |pos, pressed| E::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: M::NONE,
        };
        let _ = frame(&mut a, vec![E::PointerMoved(start)]);
        let _ = frame(&mut a, vec![button(start, true)]);
        let _ = frame(&mut a, vec![E::PointerMoved(start + egui::vec2(-30., 35.))]);
        let zones = labels(&frame(&mut a, vec![]))
            .into_iter()
            .filter(|(s, _)| s.contains("将数据项拖"))
            .collect::<Vec<_>>();
        println!(
            "mode={mode} payload={:?} start={start:?} zones={zones:?} old={:?}",
            a.pivot_ui.drag,
            obs(&a.wb)
        );
        assert!(a.pivot_ui.drag.is_some() && !zones.is_empty());
        let history = a.undo.depth();
        let dirty = a.wb.dirty;
        let baseline = obs(&a.wb);
        let mut pos = if mode == "same" {
            zones[0].1
        } else {
            zones.last().unwrap().1
        };
        if mode == "inactive" || (mode == "cross" && zones.len() == 1) {
            pos.y += 9. * 20.;
        }
        if mode == "overlap" {
            pos.y = zones[0].1.y + 16.;
        }
        let _ = frame(&mut a, vec![E::PointerMoved(pos)]);
        let dep = a.undo.depth().0;
        let _ = frame(&mut a, vec![button(pos, false)]);
        for _ in 0..3 {
            let _ = frame(&mut a, vec![]);
        }

        let chip = false;
        let verify = |w: &sheetcore::Workbook| {
            let other = w.pivots.iter().find(|p| p.name == "Purchases").unwrap();
            let own = w.pivots.iter().find(|p| p.name == "Sales").unwrap();
            assert_eq!(
                other.spec.values.iter().map(|v| v.col).collect::<Vec<_>>(),
                [1]
            );
            assert!(other.spec.filters.is_empty());
            assert_eq!(other.spec.rows.len(), 1);
            assert!(other.spec.cols.is_empty());
            assert_eq!(
                w.sheet(1).value(other.rect.2, other.rect.3),
                sheetcore::Value::Number(12.)
            );
            if mode == "same" {
                if chip {
                    assert!(own.spec.values.is_empty());
                    assert_eq!(
                        own.spec.filters.iter().map(|f| f.col).collect::<Vec<_>>(),
                        [1]
                    );
                } else {
                    assert_eq!(
                        own.spec.values.iter().map(|v| v.col).collect::<Vec<_>>(),
                        [1, 2]
                    );
                    assert_eq!(
                        w.sheet(1).value(own.rect.2, own.rect.3),
                        sheetcore::Value::Number(95_000.)
                    );
                }
            }
        };
        verify(&a.wb);
        if mode == "same" {
            assert_eq!(a.undo.depth(), (dep + 1, 0));
        } else if mode != "overlap" {
            assert_eq!((a.undo.depth(), a.wb.dirty), (history, dirty));
            assert_eq!(obs(&a.wb), baseline);
        } else {
            // The drag hits the boundary between zones. It may be a no-op or affect
            // the owner's layout only. No other report is allowed to change.
            assert!(a.undo.depth().0 <= dep + 1);
        }
        let path = env.path(&format!("drop-{mode}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        verify(&sheetcore::xlsx::load(&path).unwrap());
        if a.undo.depth().0 > dep {
            a.do_undo(false);
            assert_eq!(obs(&a.wb), baseline);
            a.do_undo(true);
            verify(&a.wb);
        }
    }
}

#[cfg(test)]
#[test]
fn classic_chip_drag_does_not_reinterpret_another_reports_column() {
    use egui::{Event as E, Modifiers as M, Pos2, RawInput};
    let env = TestEnv::new("pivot-chip-cross");
    let _display_guard = env.chinese_controls();
    env.sc("SC_AUTO_SHARE", "0");
    for mode in ["cross", "same", "inactive", "overlap"] {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut a = report_app(false);
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.user_name = "测试甲".into();
        a.app.my_name = "测试甲".into();
        a.app.prefs.name_onboarded = true;
        a.wb.sheets.push(Sheet::new("Other"));
        {
            let s = &mut a.wb.sheets[2];
            s.set(0, 0, text("Buyer"));
            s.set(0, 1, text("Fee"));
            s.set(0, 2, text("Qty"));
            s.set(1, 0, text("North"));
            s.set(1, 1, number(12.));
            s.set(1, 2, number(5.));
        }
        a.wb.sheets[0].set(0, 2, text("Budget"));
        a.wb.sheets[0].set(1, 2, number(95000.));
        let p = &mut a.wb.pivots[0];
        p.spec.source = (0, 0, 1, 2);
        p.options.classic_layout = true;
        p.ensure_ext_synced();
        let mut b = PivotTableModel::new(
            "Purchases".into(),
            "Other".into(),
            Some(a.wb.sheet(2).identity),
            1,
            (if mode == "overlap" { 4 } else { 9 }, 0),
            a.wb.pivots[0].spec.clone(),
        );
        b.options.classic_layout = mode != "inactive";
        b.ensure_ext_synced();
        a.wb.pivots.push(b);
        for i in 0..2 {
            let id = a.wb.pivots[i].id;
            a.recompute_pivot_by_id(id, "init", false);
        }
        a.sel = (1, 0);
        a.sel_end = a.sel;
        a.on_pivot_cell_clicked();
        a.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::PivotFields);
        a.pivot_ui.sidebar_pinned = true;
        let frame = |a: &mut SheetApp, events: Vec<E>| {
            let mut fr = eframe::Frame::_new_kittest();
            ctx.run(
                RawInput {
                    events,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1440., 990.))),
                    ..Default::default()
                },
                |ctx| eframe::App::update(a, ctx, &mut fr),
            )
        };
        let labels = |out: &egui::FullOutput| {
            out.shapes
                .iter()
                .filter_map(|v| {
                    if let egui::Shape::Text(t) = &v.shape {
                        let p = t.galley.rect.translate(t.pos.to_vec2()).center();
                        v.clip_rect
                            .contains(p)
                            .then_some((t.galley.text().to_string(), p))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        };
        for _ in 0..10 {
            let _ = frame(&mut a, vec![]);
        }
        let obs = |w: &sheetcore::Workbook| {
            w.pivots
                .iter()
                .map(|p| {
                    format!(
                        "{} values={:?} cells={:?}",
                        p.name,
                        p.spec.values.iter().map(|v| v.col).collect::<Vec<_>>(),
                        (p.rect.0..=p.rect.2)
                            .map(|r| (p.rect.1..=p.rect.3)
                                .map(|c| w.display_cell(1, r, c))
                                .collect::<Vec<_>>())
                            .collect::<Vec<_>>()
                    )
                })
                .collect::<Vec<_>>()
        };
        let lab = labels(&frame(&mut a, vec![]));
        let Some((_, start)) = lab
            .iter()
            .filter(|(s, p)| s.contains("Amount") && p.x > 1050.)
            .max_by_key(|(_, p)| p.y as i32)
        else {
            panic!("mode={mode} missing drag source")
        };
        let start = *start;
        let button = |pos, pressed| E::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: M::NONE,
        };
        let _ = frame(&mut a, vec![E::PointerMoved(start)]);
        let _ = frame(&mut a, vec![button(start, true)]);
        let _ = frame(&mut a, vec![E::PointerMoved(start + egui::vec2(-30., 35.))]);
        let zones = labels(&frame(&mut a, vec![]))
            .into_iter()
            .filter(|(s, _)| s.contains("将页字段拖"))
            .collect::<Vec<_>>();
        println!(
            "mode={mode} payload={:?} start={start:?} zones={zones:?} old={:?}",
            a.pivot_ui.drag,
            obs(&a.wb)
        );
        assert!(a.pivot_ui.drag.is_some() && !zones.is_empty());
        let history = a.undo.depth();
        let dirty = a.wb.dirty;
        let baseline = obs(&a.wb);
        let mut pos = if mode == "same" {
            zones[0].1
        } else {
            zones.last().unwrap().1
        };
        if mode == "inactive" || (mode == "cross" && zones.len() == 1) {
            pos.y += 9. * 20.;
        }
        if mode == "overlap" {
            pos.y = zones[0].1.y + 16.;
        }
        let _ = frame(&mut a, vec![E::PointerMoved(pos)]);
        let dep = a.undo.depth().0;
        let _ = frame(&mut a, vec![button(pos, false)]);
        for _ in 0..3 {
            let _ = frame(&mut a, vec![]);
        }

        let chip = true;
        let verify = |w: &sheetcore::Workbook| {
            let other = w.pivots.iter().find(|p| p.name == "Purchases").unwrap();
            let own = w.pivots.iter().find(|p| p.name == "Sales").unwrap();
            assert_eq!(
                other.spec.values.iter().map(|v| v.col).collect::<Vec<_>>(),
                [1]
            );
            assert!(other.spec.filters.is_empty());
            assert_eq!(other.spec.rows.len(), 1);
            assert!(other.spec.cols.is_empty());
            assert_eq!(
                w.sheet(1).value(other.rect.2, other.rect.3),
                sheetcore::Value::Number(12.)
            );
            if mode == "same" {
                if chip {
                    assert!(own.spec.values.is_empty());
                    assert_eq!(
                        own.spec.filters.iter().map(|f| f.col).collect::<Vec<_>>(),
                        [1]
                    );
                } else {
                    assert_eq!(
                        own.spec.values.iter().map(|v| v.col).collect::<Vec<_>>(),
                        [1, 2]
                    );
                    assert_eq!(
                        w.sheet(1).value(own.rect.2, own.rect.3),
                        sheetcore::Value::Number(95_000.)
                    );
                }
            }
        };
        verify(&a.wb);
        if mode == "same" {
            assert_eq!(a.undo.depth(), (dep + 1, 0));
        } else if mode != "overlap" {
            assert_eq!((a.undo.depth(), a.wb.dirty), (history, dirty));
            assert_eq!(obs(&a.wb), baseline);
        } else {
            // The drag hits the boundary between zones. It may be a no-op or affect
            // the owner's layout only. No other report is allowed to change.
            assert!(a.undo.depth().0 <= dep + 1);
        }
        let path = env.path(&format!("drop-{mode}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        verify(&sheetcore::xlsx::load(&path).unwrap());
        if a.undo.depth().0 > dep {
            a.do_undo(false);
            assert_eq!(obs(&a.wb), baseline);
            a.do_undo(true);
            verify(&a.wb);
        }
    }
}

#[cfg(test)]
mod disk_drop_owner {
    use super::*;
    use crate::SheetApp;
    use eframe::egui;
    use egui::{Event as E, Pos2};
    fn frame(a: &mut SheetApp, ctx: &egui::Context, mode: u8, events: Vec<E>) -> egui::FullOutput {
        let mut f = eframe::Frame::_new_kittest();
        let modifiers = events
            .iter()
            .find_map(|e| match e {
                E::PointerButton { modifiers, .. } | E::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default();
        ctx.run(
            egui::RawInput {
                modifiers,
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(2040., 840.),
                )),
                ..Default::default()
            },
            |ctx| {
                if mode == 1 {
                    a.note_dialog(ctx);
                } else if mode == 2 {
                    eframe::App::update(a, ctx, &mut f);
                } else {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| a.draw_grid_pane(ui, ctx, false));
                }
            },
        )
    }
    fn key(k: egui::Key, ctrl: bool) -> E {
        let mut e = E::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        if let E::Key { modifiers, .. } = &mut e {
            modifiers.ctrl = ctrl;
            modifiers.command = ctrl;
        }
        e
    }
    fn opt(a: &mut SheetApp) {
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.local_history = false;
    }

    fn send(a: &mut SheetApp, ctx: &egui::Context, k: egui::Key, ctrl: bool) {
        for pressed in [true, false] {
            let mut e = key(k, ctrl);
            if let E::Key { pressed: b, .. } = &mut e {
                *b = pressed;
            }
            let _ = frame(a, ctx, 2, vec![e]);
        }
    }

    use sheetcore::{Cell, Sheet, Value};
    fn num(n: f64) -> Cell {
        Cell {
            value: Value::Number(n),
            formula: None,
        }
    }
    #[test]
    fn centered_owner_zone_remains_on_the_same_report_after_ctrl_s() {
        let env = TestEnv::new("qcpivdrop");
        let _display_guard = env.chinese_controls();
        env.sc("SC_AUTO_SHARE", "0");

        for (offset, kind) in [(4, "adjacent"), (4, "off"), (4, "pinned"), (6, "first")] {
            let path = env.path(&format!("d{offset}{kind}.xlsx"));
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            ctx.enable_accesskit();
            let mut a = report_app(false);
            opt(&mut a);
            a.wb.sheets.push(Sheet::new("Other"));
            for (si, heads, nums) in [
                (0, ["Region", "Amount", "Budget"], [120., 45000.]),
                (2, ["Customer", "Due", "Trips"], [76., 2.]),
            ] {
                let s = a.wb.sheet_mut(si);
                for (c, h) in heads.iter().enumerate() {
                    s.set(0, c as u32, text(h));
                }
                s.set(1, 0, text(if si == 0 { "South" } else { "AA" }));
                s.set(1, 1, num(nums[0]));
                s.set(1, 2, num(nums[1]));
            }
            {
                let p = &mut a.wb.pivots[0];
                p.spec.source = (0, 0, 1, 2);
                p.options.classic_layout = true;
                p.ensure_ext_synced();
            }
            let mut p = PivotTableModel::new(
                "Bills".into(),
                "Other".into(),
                Some(a.wb.sheet(2).identity),
                1,
                (offset, 0),
                a.wb.pivots[0].spec.clone(),
            );
            p.options.classic_layout = kind != "off";
            if kind == "othercol" {
                p.spec.source.3 = 1;
            }
            p.ensure_ext_synced();
            a.wb.pivots.push(p);
            for i in 0..2 {
                let id = a.wb.pivots[i].id;
                a.recompute_pivot_by_id(id, "setup", false);
            }
            sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
            let mut a = crate::audit_history_tests::open(&path, "测试甲");
            opt(&mut a);
            a.app.prefs.user_name = "测试甲".into();
            a.app.my_name = "测试甲".into();
            a.app.prefs.name_onboarded = true;
            let settle = |a: &mut SheetApp| {
                for i in 0..300 {
                    let _ = frame(a, &ctx, 2, vec![]);
                    if i >= 7
                        && a.tasks.saving.is_none()
                        && !a.tasks.recalc_pending()
                        && !a.tasks.checking_open_formulas
                        && a.pivot_ui.bg_rx.is_none()
                    {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            };
            settle(&mut a);
            assert!(a.switch_sheet_view(1));
            a.sel = (1, 0);
            a.sel_end = a.sel;
            a.on_pivot_cell_clicked();
            a.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::PivotFields);
            a.pivot_ui.sidebar_pinned = kind == "pinned";
            settle(&mut a);
            let state = |w: &sheetcore::Workbook| {
                w.pivots
                    .iter()
                    .map(|p| {
                        format!(
                            "{} classic={} values={:?} filters={:?} cells={:?}",
                            p.name,
                            p.options.classic_layout,
                            p.spec.values.iter().map(|v| v.col).collect::<Vec<_>>(),
                            p.spec.filters.iter().map(|v| v.col).collect::<Vec<_>>(),
                            (p.rect.0..=p.rect.2)
                                .map(|r| (p.rect.1..=p.rect.3)
                                    .map(|c| w.display_cell(1, r, c))
                                    .collect::<Vec<_>>())
                                .collect::<Vec<_>>()
                        )
                    })
                    .collect::<Vec<_>>()
            };
            let labels = |a: &mut SheetApp| {
                frame(a, &ctx, 2, vec![])
                    .shapes
                    .iter()
                    .filter_map(|v| {
                        if let egui::Shape::Text(t) = &v.shape {
                            let pos = t.galley.rect.translate(t.pos.to_vec2()).center();
                            v.clip_rect
                                .contains(pos)
                                .then_some((t.galley.text().to_string(), pos))
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
            };
            let lab = labels(&mut a);
            let start = lab
                .iter()
                .filter(|(s, p)| {
                    p.x > 1500.
                        && if kind == "chip" {
                            s.contains("Amount")
                        } else {
                            s == "Budget"
                        }
                })
                .max_by_key(|(_, p)| p.y as i32)
                .map(|v| v.1);
            let start = start.expect("Budget field");
            let action = |a: &mut SheetApp, pos: Pos2, pressed: Option<bool>| {
                let mut ev = vec![E::PointerMoved(pos)];
                if let Some(pressed) = pressed {
                    ev.push(E::PointerButton {
                        pressed,
                        pos,
                        button: egui::PointerButton::Primary,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                let _ = frame(a, &ctx, 2, ev);
            };
            action(&mut a, start, None);
            action(&mut a, start, Some(true));
            action(&mut a, start + egui::vec2(-30., 5.), None);
            let zones = labels(&mut a)
                .into_iter()
                .filter(|(s, _)| {
                    s.contains(if kind == "chip" {
                        "将页字段拖"
                    } else {
                        "将数据项拖"
                    })
                })
                .map(|v| v.1)
                .collect::<Vec<_>>();
            println!(
                "kind={kind} pinned={} drag={:?} positions={zones:?} before={:?}",
                a.pivot_ui.sidebar_pinned,
                a.pivot_ui.drag,
                state(&a.wb)
            );
            assert!(!zones.is_empty());
            assert!(a.pivot_ui.drag.is_some());
            let previous = a.undo.depth();
            let baseline = state(&a.wb);
            let drop = if offset == 9 {
                *zones.last().unwrap()
            } else {
                zones[0]
            };
            action(&mut a, drop, None);
            action(&mut a, drop, Some(false));
            settle(&mut a);
            println!(
                "kind={kind} released={drop:?} status={} after={:?}",
                a.status,
                state(&a.wb)
            );

            let check = |w: &sheetcore::Workbook| {
                let own = w.pivots.iter().find(|p| p.name == "Sales").unwrap();
                let other = w.pivots.iter().find(|p| p.name == "Bills").unwrap();
                assert_eq!(
                    own.spec.values.iter().map(|v| v.col).collect::<Vec<_>>(),
                    [1, 2]
                );
                assert_eq!(
                    w.sheet(1).value(own.rect.2, own.rect.3),
                    Value::Number(45_000.)
                );
                assert!(other.spec.filters.is_empty() && other.spec.cols.is_empty());
                assert_eq!(
                    other.spec.values.iter().map(|v| v.col).collect::<Vec<_>>(),
                    [1]
                );
                assert_eq!(
                    w.sheet(1).value(other.rect.2, other.rect.3),
                    Value::Number(76.)
                );
            };
            assert_eq!(a.undo.depth(), (previous.0 + 1, 0));
            check(&a.wb);
            send(&mut a, &ctx, egui::Key::S, true);
            settle(&mut a);
            assert!(!a.has_pending_save() && !a.wb.dirty);
            check(&sheetcore::xlsx::load(&path).unwrap());
            send(&mut a, &ctx, egui::Key::Z, true);
            settle(&mut a);
            assert_eq!(state(&a.wb), baseline);
        }
    }
}

#[cfg(test)]
#[test]
fn pivot_preset_reprofiles_same_size_budget_after_switch_or_pick() {
    use egui::{Event as E, Modifiers as M, Pos2};
    let env = TestEnv::new("translated-wizard");
    let _display_guard = env.chinese_controls();
    env.sc("SC_AUTO_SHARE", "0");
    for mode in ["same", "larger", "pick", "direct"] {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.wb.sheets[0].name = "Actuals".into();
        a.wb.sheets.push(Sheet::new("Budget"));
        for (i, cols) in [["部门", "金额", "数量"], ["区域", "数量", "金额"]]
            .into_iter()
            .enumerate()
        {
            let sh = &mut a.wb.sheets[i];
            for (j, col) in cols.iter().enumerate() {
                sh.set(0, j as u32, text(col));
            }
            for (r, label, n, m) in [
                (1, "North", 1., 1000.),
                (2, "South", 2., 8000.),
                (3, "West", 3., 500.),
            ] {
                if r == 3 && (i == 0 || mode != "larger") {
                    continue;
                }
                sh.set(r, 0, text(label));
                sh.set(r, 1, number(if i == 0 { m } else { n }));
                sh.set(r, 2, number(if i == 0 { n } else { m }));
            }
        }
        let frame = |a: &mut SheetApp, events: Vec<E>| {
            let raw = egui::RawInput {
                events,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1690., 1050.))),
                ..Default::default()
            };
            ctx.run(raw, |ctx| a.draw_pivot_create_wizard(ctx))
        };
        let labels = |out: &egui::FullOutput| {
            out.shapes
                .iter()
                .filter_map(|v| {
                    if let egui::Shape::Text(t) = &v.shape {
                        let p = t.galley.rect.translate(t.pos.to_vec2()).center();
                        v.clip_rect
                            .contains(p)
                            .then_some((t.galley.text().to_string(), p))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        };
        let click = |a: &mut SheetApp, label: &str, scroll: bool| {
            for _ in 0..5 {
                let _ = frame(a, vec![]);
            }
            let mut out = frame(a, vec![]);
            if scroll {
                let row = labels(&out)
                    .into_iter()
                    .find(|(s, _)| s.contains("美元") || s.contains("USD"));
                if let Some((_, pos)) = row {
                    let _ = frame(a, vec![E::PointerMoved(pos)]);
                    for _ in 0..3 {
                        let _ = frame(
                            a,
                            vec![E::MouseWheel {
                                unit: egui::MouseWheelUnit::Point,
                                delta: egui::vec2(0., -265.),
                                modifiers: M::NONE,
                            }],
                        );
                    }
                    for _ in 0..38 {
                        out = frame(a, vec![]);
                    }
                }
            }
            let Some((_, pos)) = labels(&out).into_iter().find(|(s, _)| s == label) else {
                println!("missing {label}: {:?}", labels(&out));
                return false;
            };
            let _ = frame(a, vec![E::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = frame(
                    a,
                    vec![
                        E::PointerMoved(pos),
                        E::PointerButton {
                            pressed,
                            pos,
                            button: egui::PointerButton::Primary,
                            modifiers: M::NONE,
                        },
                    ],
                );
            }
            println!("clicked {label} at {pos:?}");
            true
        };

        if mode == "direct" {
            a.sheet_idx = 1;
        }
        a.sel = (0, 0);
        a.sel_end = (2, 2);
        a.open_pivot_create_wizard(Some((0, 0, 2, 2)));
        let show = |a: &SheetApp, s: &str| {
            if let Some(w) = &a.pivot_ui.create_wizard {
                println!(
                    "mode={mode} {s} name={} rect={:?} profiles={:?} presets={:?} selected={:?} err={:?}",
                    w.source_sheet_name,
                    w.source_rect,
                    w.profiles.iter().map(|x| &x.name).collect::<Vec<_>>(),
                    w.presets
                        .iter()
                        .map(|p| (&p.title, &p.subtitle))
                        .collect::<Vec<_>>(),
                    w.selected_preset,
                    w.error_msg
                );
            }
        };
        show(&a, "initial");

        if mode == "pick" {
            assert!(click(&mut a, "拾取", false));
            assert!(a.switch_sheet_view(1));
            a.sel = (0, 0);
            a.sel_end = (2, 2);
            assert!(click(&mut a, "完成拾取", false));
        } else if mode != "direct" {
            assert!(click(&mut a, "Actuals", false));
            assert!(click(&mut a, "Budget", false));
        }
        show(&a, "switched");
        let title = a
            .pivot_ui
            .create_wizard
            .as_ref()
            .and_then(|w| w.presets.first())
            .map(|p| p.title.clone())
            .unwrap_or_default();

        {
            let w = a.pivot_ui.create_wizard.as_ref().unwrap();
            assert_eq!(w.source_sheet_name, "Budget");
            assert_eq!(
                w.profiles
                    .iter()
                    .map(|f| f.name.as_str())
                    .collect::<Vec<_>>(),
                ["区域", "数量", "金额"]
            );
            assert!(title.contains("区域") && w.presets[0].subtitle.contains("金额"));
        }
        assert!(click(&mut a, "空白数据透视表", false));
        assert!(click(&mut a, &title, false));
        let history = a.undo.depth();
        assert!(click(&mut a, "确定", false));
        show(&a, "accepted");

        let check = |w: &sheetcore::Workbook| {
            assert_eq!(w.pivots.len(), 1);
            let p = &w.pivots[0];
            assert_eq!(p.source_sheet, "Budget");
            assert_eq!(
                p.spec.source,
                (0, 0, if mode == "larger" { 3 } else { 2 }, 2)
            );
            assert_eq!(
                p.spec.values.iter().map(|v| v.col).collect::<Vec<_>>(),
                [2, 2]
            );
            let out = w.sheet(p.target_sheet);
            assert_eq!(
                out.value(p.rect.2, p.rect.1 + 1),
                sheetcore::Value::Number(if mode == "larger" { 9500. } else { 9000. }),
                "{mode}"
            );
            let budget = w.sheets.iter().find(|sh| sh.name == "Budget").unwrap();
            assert_eq!(budget.value(1, 1), sheetcore::Value::Number(1.));
            assert_eq!(budget.value(2, 2), sheetcore::Value::Number(8000.));
        };
        assert_eq!(a.undo.depth(), (history.0 + 1, 0));
        check(&a.wb);
        let file = env.path(&format!("budget-{mode}.xlsx"));
        sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
        check(&sheetcore::xlsx::load(&file).unwrap());
        a.do_undo(false);
        assert!(a.wb.pivots.is_empty());
        a.do_undo(true);
        check(&a.wb);
    }
}

#[cfg(test)]
#[test]
fn pivot_options_keep_refreshed_extent_when_removing_grand_total() {
    use egui::{Event, Modifiers, PointerButton};
    let env = crate::test_env::TestEnv::new("qvpvthreeind");
    let _display_guard = env.chinese_controls();
    env.sc("SC_AUTO_SHARE", "0");
    fn create(rows: u32) -> (egui::Context, Box<SheetApp>) {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut prefs = crate::ui_prefs::UiPrefs::default();
        prefs.user_name = "Synthetic".into();
        prefs.name_onboarded = true;
        let mut a = crate::SheetApp::new_with_prefs(&ctx, None, Some(prefs));
        a.workspace.show_start = false;
        a.workspace.detached_canvas = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        let src = a.wb.sheet_mut(0);
        src.name = "Data".into();
        src.set(0, 0, text("Market"));
        src.set(0, 1, text("Stock"));
        src.set(0, 2, text("Value"));
        for r in 1..=rows {
            src.set(r, 0, text(if r % 2 == 1 { "North" } else { "South" }));
            src.set(r, 1, text("Cup"));
            src.set(
                r,
                2,
                number(if rows == 8001 {
                    if r % 2 == 1 { 100. } else { 200. }
                } else if r % 2 == 1 {
                    24.
                } else {
                    57.
                }),
            );
        }
        a.wb.sheets.push(Sheet::new("Summary"));
        a.wb.sheets.push(Sheet::new("Additional"));
        a.sheet_idx = 1;
        a.sel = (0, 0);
        a.sel_end = a.sel;
        (ctx, a)
    }
    fn add(a: &mut SheetApp, n: &str, anchor: u32, rows: u32, field: u32, page: bool) -> u64 {
        let spec = PivotSpec2 {
            source: (0, 0, rows, 2),
            rows: vec![AxisField::plain(field)],
            cols: vec![],
            values: vec![ValueField {
                col: 2,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: if page {
                vec![FilterField {
                    col: 0,
                    keep: vec![],
                }]
            } else {
                vec![]
            },
            layout: Default::default(),
        };
        let mut p = PivotTableModel::new(
            n.into(),
            "Data".into(),
            Some(a.wb.sheet(0).identity),
            1,
            (0, anchor),
            spec,
        );
        p.options.auto_expand_source = false;
        p.options.auto_refresh = false;
        p.ensure_ext_synced();
        let id = p.id;
        a.wb.pivots.push(p);
        id
    }
    fn wait(a: &mut SheetApp) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while a.pivot_ui.bg_rx.is_some()
            || a.pivot_ui.bg_filter_pages_rx.is_some()
            || a.pivot_ui.bg_drill_rx.is_some()
        {
            a.poll_pivot_model_bg();
            std::thread::sleep(std::time::Duration::from_millis(2));
            assert!(std::time::Instant::now() < until);
        }
    }
    fn locate(s: &egui::Shape, labels: &[&str]) -> Option<egui::Pos2> {
        match s {
            egui::Shape::Text(t)
                if labels.iter().any(|l| t.galley.text().trim().starts_with(l)) =>
            {
                Some(t.galley.rect.translate(t.pos.to_vec2()).center())
            }
            egui::Shape::Vec(all) => all.iter().find_map(|z| locate(z, labels)),
            _ => None,
        }
    }
    fn click(
        a: &mut SheetApp,
        ctx: &egui::Context,
        paint: fn(&mut SheetApp, &egui::Context),
        labels: &[&str],
    ) -> bool {
        let frame = |a: &mut SheetApp, events: Vec<Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1550., 1200.),
                    )),
                    events,
                    ..Default::default()
                },
                |c| paint(a, c),
            )
        };
        for _ in 0..5 {
            let _ = frame(a, vec![]);
        }
        let out = frame(a, vec![]);
        let Some(pos) = out.shapes.iter().find_map(|s| locate(&s.shape, labels)) else {
            return false;
        };
        let _ = frame(a, vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = frame(
                a,
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ],
            );
        }
        true
    }
    let reopen = |a: &SheetApp, n: &str| {
        let path = env.path(&format!("p-{n}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        sheetcore::xlsx::load(&path).unwrap()
    };
    for (rows, total) in [(8001u32, 1_200_100.), (8200, 332_100.)] {
        for early in [false, true] {
            let (ctx, mut a) = create(rows);
            let id = add(&mut a, "Report", 0, rows, 0, false);
            a.wb.pivots[0].options.auto_refresh = true;
            assert!(a.recompute_pivot_by_id_checked(id, "source", false));
            wait(&mut a);
            a.pivot_ui.active_pivot_id = Some(id);
            a.sel = (1, 0);
            a.sel_end = a.sel;
            a.wb.sheet_mut(0).set(5, 0, text("Center"));
            a.tick_pivot_auto_refresh();
            let queued = a.pivot_ui.bg_rx.is_some();
            assert!(queued);
            assert_eq!(a.wb.pivots[0].rect, (0, 0, 3, 1));
            if !early {
                wait(&mut a);
            }
            let enabled = a.ctl_state("PivotOptions").enabled;
            a.ribbon_action("PivotOptions", &ctx);
            wait(&mut a);
            let live = a.wb.pivots[0].rect;
            let draft = a.pivot_ui.options_draft.as_ref().map(|d| d.model.rect);
            assert!(enabled && draft.is_some());
            assert_eq!(live, (0, 0, 4, 1));
            assert_eq!(a.wb.sheet(1).value(4, 1), sheetcore::Value::Number(total));
            let history = a.undo.depth();
            let paint = SheetApp::draw_pivot_options_dialog;
            let clicked = click(&mut a, &ctx, paint, &["汇总和筛选", "Totals & Filters"])
                && click(
                    &mut a,
                    &ctx,
                    paint,
                    &["显示列总计", "Show grand totals for columns"],
                )
                && click(&mut a, &ctx, paint, &["确定", "OK"]);
            wait(&mut a);
            let w = reopen(&a, &format!("opt-{rows}-{early}"));

            assert!(clicked && a.pivot_ui.options_draft.is_none());
            assert_eq!(a.undo.depth(), (history.0 + 1, 0));
            for check in [&a.wb, &w] {
                assert_eq!(check.pivots[0].rect, (0, 0, 3, 1));
                assert!(!check.pivots[0].options.col_grand_totals);
                assert_eq!(check.sheet(1).value(4, 0), sheetcore::Value::Empty);
                assert_eq!(check.sheet(1).value(4, 1), sheetcore::Value::Empty);
                let labels = (1..=3)
                    .map(|r| check.display_cell(1, r, 0))
                    .collect::<Vec<_>>();
                assert!(labels.iter().any(|s| s == "Center"));
                let sum = (1..=3)
                    .map(|r| match check.sheet(1).value(r, 1) {
                        sheetcore::Value::Number(n) => n,
                        _ => panic!("detail missing at row {r}"),
                    })
                    .sum::<f64>();
                assert_eq!(sum, total);
            }
            a.do_undo(false);
            wait(&mut a);
            assert!(a.wb.pivots[0].options.col_grand_totals);
            assert_eq!(a.wb.sheet(1).value(4, 1), sheetcore::Value::Number(total));
            a.do_undo(true);
            wait(&mut a);
            assert_eq!(a.wb.sheet(1).value(4, 1), sheetcore::Value::Empty);
        }
    }
}

#[test]
fn pivot_design_refresh_move_delete_and_undo_keep_generated_merges_with_the_report() {
    let _env = TestEnv::new("pivot-design-merge-history");
    let mut app = report_app(false);
    let src = &mut app.wb.sheets[0];
    src.set(0, 2, text("City"));
    src.set(1, 2, text("A"));
    src.set(2, 0, text("North"));
    src.set(2, 1, number(50.));
    src.set(2, 2, text("B"));
    let p = &mut app.wb.pivots[0];
    let id = p.id;
    p.spec.rows.push(AxisField::plain(2));
    p.spec.source = (0, 0, 2, 2);
    p.options.report_layout = ReportLayout::Tabular;
    p.options.merge_labels = true;
    p.ensure_ext_synced();
    app.recompute_pivot_by_id(id, "refresh design", false);
    let original: Vec<_> = app.wb.pivots[0].last_meta.label_merge_ranges().collect();
    assert!(original.contains(&(1, 0, 2, 0)));
    assert!(original.iter().all(|r| app.wb.sheet(1).merges.contains(r)));
    app.wb.sheets[1].merge_range(15, 7, 16, 7);
    app.recompute_pivot_by_id(id, "refresh same layout", false);
    app.sel = (0,0);
    app.sel_end = app.sel;
    app.run_pivot_command("PivotMove");
    let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
    wiz.dest_new_sheet = true;
    app.try_create_pivot_from_plan(&wiz,None).unwrap();
    assert_eq!(app.wb.pivots[0].target_sheet, 2);
    assert_eq!(app.wb.sheet(1).merges.as_ref(), &[(15,7,16,7)]);
    assert!(app.wb.sheet(2).merges.contains(&(3,0,4,0)));
    assert!(app.apply_undo(false));
    assert!(original.iter().all(|r| app.wb.sheet(1).merges.contains(r)));
    app.delete_pivot_by_id(id);
    assert!(app.wb.pivots.is_empty());
    assert_eq!(app.wb.sheet(1).merges.as_ref(), &[(15,7,16,7)]);
    assert!(app.apply_undo(false));
    assert!(original.iter().all(|r| app.wb.sheet(1).merges.contains(r)));
}

pub(super) fn number(value: f64) -> Cell {
    Cell {
        value: Value::Number(value),
        formula: None,
    }
}

pub(super) fn text(value: &str) -> Cell {
    Cell {
        value: Value::Text(value.into()),
        formula: None,
    }
}

fn formula(expression: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(expression.into()),
    }
}

pub(super) fn report_app(auto_refresh: bool) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let data = &mut app.wb.sheets[0];
    data.name = "Data".into();
    data.set(0, 0, text("Region"));
    data.set(0, 1, text("Amount"));
    data.set(1, 0, text("North"));
    data.set(1, 1, number(100.));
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
    let mut pivot = PivotTableModel::new(
        "Sales".into(),
        "Data".into(),
        Some(source_id),
        1,
        (0, 0),
        spec,
    );
    pivot.options.auto_refresh = auto_refresh;
    pivot.options.auto_expand_source = true;
    let id = pivot.id;
    app.wb.pivots.push(pivot);
    app.sheet_idx = 1;
    app.recompute_pivot_by_id(id, "initialize pivot", false);
    assert_eq!(app.wb.pivots[0].rect, (0, 0, 2, 1));
    app
}

#[test]
fn pivot_chart_commands_resolve_bound_report_and_reject_stale_targets() {
    use crate::app_state::CanvasFocus;
    let _env = TestEnv::new("pivot-chart-command-target");
    let ctx = egui::Context::default();
    let mut app = report_app(false);
    app.wb.sheets[0].set(2, 0, text("South"));
    app.wb.sheets[0].set(2, 1, number(50.));
    app.wb.pivots[0].spec.source = (0, 0, 2, 1);
    let second = PivotTableModel::new(
        "Other".into(), "Data".into(), Some(app.wb.sheet(0).identity),
        1, (10, 0), app.wb.pivots[0].spec.clone(),
    );
    app.wb.pivots.push(second);
    for i in 0..2 {
        let p = &mut app.wb.pivots[i];
        p.ensure_ext_synced();
        p.options.row_ext[0].hidden_items = vec!["South".into()];
        let id = p.id;
        assert!(app.recompute_pivot_by_id_checked(id, "initialize", false));
    }
    app.sel = (1, 0);
    app.sel_end = app.sel;
    assert!(app.run_pivot_command("PivotChart"));
    let source = app.wb.sheet(1).charts[0].pivot_source.clone();
    assert_eq!(app.find_pivot_for_chart_source(&source), Some(0));
    app.clear_canvas_focus();
    app.sel = (11, 0);
    app.sel_end = app.sel;
    app.on_pivot_cell_clicked();
    assert_eq!(app.active_pivot_index(), Some(1));
    app.set_canvas_focus(CanvasFocus::Chart(0));
    app.sync_pivot_sidebar_selection();
    assert_eq!(app.active_pivot_index(), Some(0));
    assert!(crate::ribbon::ui::context_tab_visible(&app, "TabSetPivotAnalyze"));
    assert!(!app.ctl_state("PivotDrillDown").enabled);
    app.wb.sheets[0].set(1, 1, number(200.));
    app.ribbon_action("PivotRefresh", &ctx);
    assert_eq!(app.wb.sheet(1).value(1, 1), Value::Number(200.));
    assert_eq!(app.wb.sheet(1).value(11, 1), Value::Number(100.));
    app.ribbon_action("PivotClearFilters", &ctx);
    assert!(app.wb.pivots[0].options.row_ext[0].hidden_items.is_empty());
    assert_eq!(app.wb.pivots[1].options.row_ext[0].hidden_items, ["South"]);
    app.ribbon_action("PivotToggleFieldHeaders", &ctx);
    assert!(!app.wb.pivots[0].options.show_headers);
    assert!(app.wb.pivots[1].options.show_headers);

    // Selecting the chart's report must also discard an old navigation
    // rectangle that contains the report, plus any disjoint selections.
    app.interaction.nav_rect = Some((0, 0, 20, 8));
    app.doc.view.extra_sel.push((23, 1, 24, 1));
    let rev = app.doc.view.extra_sel_rev;
    app.ribbon_action("PivotSelectReport", &ctx);
    assert_eq!(app.sel_rects(), [app.wb.pivots[0].rect]);
    assert_ne!(app.doc.view.extra_sel_rev, rev);
    assert_eq!(app.canvas_focus(), &CanvasFocus::Grid);
    app.set_canvas_focus(CanvasFocus::Chart(0));
    let history = app.undo.depth();
    assert_eq!(app.find_pivot_for_chart_source("[0]Report!Sales"), Some(0));
    // A local PivotChart may retain its original name after Save As.
    app.wb.path = Some("Renamed.xlsx".into());
    app.wb.links.push(sheetcore::xlinks::ExternalBook {
        index: 1, target: "Other.xlsx".into(), ..Default::default()
    });
    assert_eq!(app.find_pivot_for_chart_source("'[Local Report.xlsx]Report'!Sales"), Some(0));
    for broken in ["", "[]Report!Missing", "[]Missing!Sales", "[1]Report!Sales", "[Other.xlsx]Report!Sales"] {
        app.wb.sheets[1].charts[0].pivot_source = broken.into();
        assert!(!crate::ribbon::ui::context_tab_visible(&app, "TabSetPivotAnalyze"));
        assert!(!app.ctl_state("PivotDelete").enabled);
        for action in ["PivotClearFilters", "PivotRefresh", "PivotDelete"] {
            app.ribbon_action(action, &ctx);
        }
        assert_eq!(app.wb.pivots.len(), 2);
        assert_eq!(app.undo.depth(), history);
    }
    // A linked chart on another sheet may refresh its report, but operations
    // requiring the report view must first switch to that sheet.
    let mut chart = app.wb.sheets[1].charts.remove(0);
    chart.pivot_source = source;
    app.wb.sheets[0].charts.push(chart);
    assert!(app.switch_sheet_view(0));
    app.set_canvas_focus(CanvasFocus::Chart(0));
    app.wb.sheets[0].set(1, 1, number(300.));
    app.ribbon_action("PivotRefresh", &ctx);
    assert_eq!(app.wb.sheet(1).value(1, 1), Value::Number(300.));
    assert!(!app.ctl_state("PivotDelete").enabled);
    app.ribbon_action("PivotDelete", &ctx);
    assert_eq!(app.wb.pivots.len(), 2);
    app.ribbon_action("PivotSelectReport", &ctx);
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.canvas_focus(), &CanvasFocus::Grid);
    assert_eq!(app.sel_rect(), app.wb.pivots[0].rect);
}

#[test]
fn pivot_hide_last_member_rejection_preserves_model_and_history() {
    let _env = TestEnv::new("pivot-hide-last");
    let mut app = report_app(false);
    app.wb.pivots[0].ensure_ext_synced();
    app.sel = (1, 0);
    app.sel_end = app.sel;
    app.on_pivot_cell_clicked();
    let before = app.wb.pivots[0].options.clone();
    let state = (app.undo.depth(), app.doc_gen, app.wb.dirty);
    app.pivot_filter_keep_or_hide_selected(false);
    assert!(app.status.contains("无法隐藏全部项目"), "{}", app.status);
    assert_eq!(app.wb.pivots[0].options, before);
    assert_eq!((app.undo.depth(), app.doc_gen, app.wb.dirty), state);
    assert!(app.pivot_ui.pending_undo_pivots_before.is_none());
    app.refresh_pivots_modern(false);
    assert_eq!(app.wb.sheet(1).value(1, 0), Value::text("North"));
    assert_eq!(app.wb.sheet(1).value(1, 1), Value::Number(100.));
}

#[test]
fn pivot_manual_move_preserves_hidden_slots_and_dialog_order() {
    let env = TestEnv::new("pivot-manual-hidden-slots");
    let mut app = report_app(false);
    for (i, label) in ["A", "B", "C", "D"].into_iter().enumerate() {
        app.wb.sheets[0].set(i as u32 + 1, 0, text(label));
        app.wb.sheets[0].set(i as u32 + 1, 1, number(i as f64 + 1.));
    }
    let p = &mut app.wb.pivots[0];
    p.spec.source = (0, 0, 4, 1);
    p.ensure_ext_synced();
    let ext = &mut p.options.row_ext[0];
    ext.sort = FieldSortMode::Manual;
    ext.manual_order = ["A", "B", "C", "D"].map(String::from).to_vec();
    let pid = p.id;
    assert!(app.recompute_pivot_by_id_checked(pid, "manual", false));
    app.sel = (2, 0);
    app.sel_end = app.sel;
    app.pivot_filter_keep_or_hide_selected(false);
    assert_eq!(app.wb.pivots[0].options.row_ext[0].hidden_items, ["B"]);
    app.sel = (3, 0);
    app.sel_end = app.sel;
    assert_eq!(app.wb.sheet(1).value(3, 0), Value::text("D"));
    app.pivot_move_selected_item(-1);
    let expected = ["A", "B", "D", "C"];
    assert_eq!(app.wb.pivots[0].options.row_ext[0].manual_order, expected);
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.pivots[0].options.row_ext[0].manual_order, ["A", "B", "C", "D"]);
    assert!(app.apply_undo(true));
    app.pivot_open_more_sort_dialog_for_target(pid, true, 0);
    let dlg = app.pivot_ui.more_sort.take().unwrap();
    assert_eq!(dlg.manual_items.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(), expected);
    let history = app.undo.depth();
    app.apply_pivot_more_sort(dlg);
    assert_eq!(app.undo.depth(), history);
    assert!(app.run_pivot_command("PivotClearFilters"));
    let labels = (1..=4).map(|r| app.wb.display_cell(1, r, 0)).collect::<Vec<_>>();
    assert_eq!(labels, expected);
    let path = env.path("manual-sort.xlsx");
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened.pivots[0].options.row_ext[0].manual_order, expected);
}

#[test]
fn pivot_first_manual_move_preserves_hidden_ranks_on_both_axes() {
    let _env = TestEnv::new("pivot-first-manual-move");
    for is_row in [true, false] {
        for (sort, hidden, moved, expected) in [
            (FieldSortMode::default(), "B", "D", ["A", "B", "D", "C"]),
            (FieldSortMode::PinyinDesc, "C", "A", ["D", "C", "A", "B"]),
        ] {
            let mut app = report_app(false);
            for (i, label) in ["D", "B", "A", "C"].into_iter().enumerate() {
                app.wb.sheets[0].set(i as u32 + 1, 0, text(label));
                app.wb.sheets[0].set(i as u32 + 1, 1, number(i as f64 + 1.));
            }
            let p = &mut app.wb.pivots[0];
            p.spec.source = (0, 0, 4, 1);
            if !is_row {
                p.spec.cols = std::mem::take(&mut p.spec.rows);
            }
            p.ensure_ext_synced();
            let ext = if is_row { &mut p.options.row_ext[0] } else { &mut p.options.col_ext[0] };
            ext.sort = sort;
            ext.hidden_items = vec![hidden.to_owned()];
            assert!(ext.manual_order.is_empty());
            let pid = p.id;
            assert!(app.recompute_pivot_by_id_checked(pid, "filtered", false));
            app.pivot_move_item(0, is_row, 0, moved, -1);
            let opts = &app.wb.pivots[0].options;
            let ext = if is_row { &opts.row_ext[0] } else { &opts.col_ext[0] };
            assert_eq!(ext.sort, FieldSortMode::Manual);
            assert_eq!(ext.manual_order, expected, "row={is_row} sort={sort:?}");
            app.pivot_open_more_sort_dialog_for_target(pid, is_row, 0);
            let dlg = app.pivot_ui.more_sort.take().unwrap();
            assert_eq!(dlg.manual_items.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(), expected);
            app.sel = (0, 0);
            app.sel_end = app.sel;
            assert!(app.run_pivot_command("PivotClearFilters"));
            let meta = &app.wb.pivots[0].last_meta;
            let paths = if is_row { &meta.row_paths_by_grid_row } else { &meta.col_paths_by_grid_col };
            let labels = paths.iter().flatten().filter_map(|path| path.first()).cloned().collect::<Vec<_>>();
            assert_eq!(labels, expected, "row={is_row} sort={sort:?}");
        }
    }
}

#[test]
fn pivot_refresh_keys_keep_fixed_ranges_and_target_the_selected_report() {
    let _env = TestEnv::new("pivot-wps-refresh-keys");
    let mut app = report_app(false);
    app.wb.pivots[0].options.auto_expand_source = false;
    app.wb.sheet_mut(0).set(1, 1, number(200.));
    app.wb.sheet_mut(0).set(2, 0, text("South"));
    app.wb.sheet_mut(0).set(2, 1, number(50.));
    let ctx = egui::Context::default();
    let refresh = |app: &mut SheetApp, all: bool| {
        let mods = egui::Modifiers { alt: true, ctrl: all, command: all, ..Default::default() };
        let raw = egui::RawInput {
            modifiers: mods,
            events: vec![egui::Event::Key {
                key: egui::Key::F5, physical_key: None, pressed: true, repeat: false, modifiers: mods,
            }],
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| app.handle_keys(ctx));
        assert!(app.dialogs.cell_sheet.goto_dlg.is_none());
    };
    app.sel = (10, 10);
    app.sel_end = app.sel;
    refresh(&mut app, false);
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(100.));
    app.sel = (1, 1);
    app.sel_end = app.sel;
    refresh(&mut app, false);
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(200.));
    app.sheet_idx = 0;
    app.wb.sheet_mut(0).set(1, 1, number(300.));
    refresh(&mut app, true);
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(300.));
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 1, 1));
}

#[test]
fn selected_pivot_alt_f5_matches_sheet_rounding_before_and_after_save_as() {
    use crate::open_formula_tests::recalc_receipts::{
        edit, finish_calculation, finish_save, offline_open,
    };
    let env = TestEnv::new("m2-pivot-round-client");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = report_app(false);
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    a.app.autosave = false;
    a.app.prefs.backup_enabled = false;
    a.doc.collab.auto_share = false;
    let funcs = ["ROUND", "ROUNDUP", "ROUNDDOWN", "TRUNC"];
    let fields = ["Nearest", "Away", "Toward", "Chopped"];
    let p = &mut a.wb.pivots[0];
    let id = p.id;
    p.options.auto_expand_source = false;
    p.options.calc_fields = fields
        .iter()
        .zip(funcs.iter())
        .map(|(name, f)| (name.to_string(), format!("{f}(Amount,2)")))
        .collect();
    p.ensure_ext_synced();
    for (i, f) in funcs.iter().enumerate() {
        a.wb.sheet_mut(0)
            .set(1, i as u32 + 2, formula(&format!("={f}(B2,2)")));
    }
    a.recalc_all_and_deps_adaptive();
    finish_calculation(&mut a, &ctx);
    assert!(a.recompute_pivot_by_id_checked(id, "seed", false), "{}", a.status);

    let check = |wb: &sheetcore::Workbook, number: f64, expected: [f64; 4]| {
        assert_eq!(wb.pivots.len(), 1);
        assert_eq!(wb.pivots[0].options.calc_fields.len(), 4);
        assert_eq!(wb.sheet(0).value(1, 1), Value::Number(number));
        assert_eq!(
            wb.sheet(1).value(1, 1),
            Value::Number(number),
            "unrounded subtotal"
        );
        for (i, n) in expected.into_iter().enumerate() {
            let c = i as u32 + 2;
            assert!(wb.sheet(0).formula_of(1, c).is_some());
            assert_eq!(wb.sheet(0).value(1, c), Value::Number(n), "ordinary {}", funcs[i]);
            assert_eq!(wb.sheet(1).value(1, c), Value::Number(n), "pivot {}", funcs[i]);
        }
    };
    check(&a.wb, 100., [100.; 4]);

    let update = |a: &mut SheetApp, ctx: &egui::Context, amount: &str, expected| {
        let old = a.wb.sheet(1).value(1, 1);
        edit(a, 0, 1, 1, amount);
        finish_calculation(a, ctx);
        assert_eq!(a.wb.sheet(1).value(1, 1), old, "the pivot must await refresh");
        a.sheet_idx = 1;
        a.sel = (1, 1);
        a.sel_end = a.sel;
        let modifiers = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        for pressed in [true, false] {
            let raw = egui::RawInput {
                modifiers,
                events: vec![egui::Event::Key {
                    key: egui::Key::F5,
                    physical_key: Some(egui::Key::F5),
                    pressed,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| a.handle_keys(ctx));
        }
        assert!(a.dialogs.cell_sheet.goto_dlg.is_none());
        assert!(a.pivot_ui.bg_rx.is_none(), "one record should run synchronously");
        finish_calculation(a, ctx);
        check(&a.wb, amount.parse().unwrap(), expected);
    };
    // Exact non-midpoint versus three historically incorrect cases.
    update(&mut a, &ctx, "0.021", [0.02, 0.03, 0.02, 0.02]);
    update(&mut a, &ctx, "1.005", [1.01, 1.01, 1., 1.]);
    update(&mut a, &ctx, "-0.07", [-0.07; 4]);
    update(&mut a, &ctx, "0.29", [0.29; 4]);
    let path = env.path("pivot-calcs.xlsx");
    env.sc("SC_SAVE_AS", path.to_str().unwrap());
    assert!(a.command_exec("FileSaveAs", &ctx));
    assert!(a.has_pending_save(), "{}", a.status);
    finish_save(&mut a, &ctx, &path);
    env.retain_xlsx("1414-app", &path);
    check(&sheetcore::xlsx::load(&path).unwrap(), 0.29, [0.29; 4]);
    drop(a);

    let (mut fresh, ctx) = offline_open(&path);
    check(&fresh.wb, 0.29, [0.29; 4]);
    update(&mut fresh, &ctx, "-1.005", [-1.01, -1.01, -1., -1.]);
}


#[test]
fn pivot_checks_actual_destination_protection_for_creation_and_refresh() {
    let _env = TestEnv::new("pivot-protected-output");
    let mut app = report_app(false);
    app.sheet_idx = 0;
    let target = &mut app.wb.sheets[1];
    target.protection = Some(Default::default());
    app.open_pivot_create_wizard(Some((0, 0, 1, 1)));
    let mut wizard = app.pivot_ui.create_wizard.take().unwrap();
    wizard.dest_new_sheet = false;
    wizard.dest_cell_text = "Report!D1".into();
    let depth = app.undo.depth();
    assert!(app.try_create_pivot_from_plan(&wizard, None).unwrap_err().contains("保护"));
    app.wb.protection = Some(Default::default());
    wizard.dest_new_sheet = true;
    assert!(app.try_create_pivot_from_plan(&wizard, None).unwrap_err().contains("结构"));
    app.wb.sheet_mut(0).set(1, 1, number(999.));
    app.refresh_pivots_modern(true);
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.pivots.len(), 1);
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(100.));
    assert_eq!(app.undo.depth(), depth);
}

#[test]
fn pivot_named_table_tracks_table_size_excludes_totals_and_survives_reopen() {
    let env = TestEnv::new("pivot-structured-source");
    let mut app = report_app(false);
    app.sheet_idx = 0;
    app.wb.sheet_mut(0).set(2, 0, text("Total"));
    app.wb.sheet_mut(0).set(2, 1, number(100.));
    app.wb.sheet_mut(0).tables.push(sheetcore::table::Table {
        name: "SalesTable".into(), display: "SalesTable".into(), range: (0, 0, 2, 1),
        columns: vec!["Region".into(), "Amount".into()], column_ids: vec![1, 2],
        totals_row: true, ..Default::default()
    });
    app.wb.sheet_mut(0).tables_dirty = true;
    app.sel = (1, 1);
    app.sel_end = app.sel;
    app.ribbon_action("TablePivot", &egui::Context::default());
    let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
    assert_eq!(wiz.source_text, "SalesTable");
    assert_eq!(wiz.source_rect, (0, 0, 1, 1));
    wiz.presets[0].spec = app.wb.pivots[0].spec.clone();
    wiz.selected_preset = Some(0);
    app.try_create_pivot_from_plan(&wiz, None).unwrap();
    let pid = app.wb.pivots[1].id;
    let data = app.wb.sheet_mut(0);
    data.set(2, 0, text("South"));
    data.set(2, 1, number(40.));
    data.set(3, 0, text("Total"));
    data.set(3, 1, number(140.));
    data.set(4, 0, text("Other table"));
    data.set(4, 1, number(800.));
    data.tables[0].range.2 = 3;
    app.recompute_pivot_by_id(pid, "refresh", false);
    let p = &app.wb.pivots[1];
    assert_eq!(p.spec.source, (0, 0, 2, 1));
    assert_eq!(p.source_name.as_deref(), Some("SalesTable"));
    assert_eq!(app.wb.sheet(p.target_sheet).value(p.rect.2, p.rect.3), Value::Number(140.));
    let path = env.path("named.xlsx");
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    let opened = sheetcore::xlsx::load(&path).unwrap();
    let p = opened.pivots.iter().find(|p| p.source_name.as_deref() == Some("SalesTable")).unwrap();
    assert_eq!(p.spec.source, (0, 0, 2, 1));
}

#[test]
fn pivot_duplicate_headers_follow_wps_names_and_leave_the_source_intact() {
    let _env = TestEnv::new("pivot-header-aliases");
    let mut app = report_app(false);
    let data = app.wb.sheet_mut(0);
    for (c, label) in ["N", "n2", "n", "N2"].iter().enumerate() {
        data.set(0, c as u32, text(label));
    }
    let names = source_field_names(data, (0, 0, 1, 3));
    assert_eq!(names, ["N", "n2", "n22", "N23"]);
    assert_eq!(data.value(0, 2), Value::Text("n".into()));
    let mut pivot = app.wb.pivots[0].clone();
    pivot.spec.source.3 = 3;
    assert_eq!(app.field_header_name(&pivot, 2), "n22");
    let (cache, _, _) = sheetcore::pivot_parts2::build_model_wb(&app.wb, &pivot, 1, "Report", "CELLAN").unwrap();
    assert!(cache.contains("name=\"n22\""));
    assert!(cache.contains("name=\"N23\""));
}

#[test]
fn pivot_move_preserves_displayed_values_refs_and_report_identity_across_undo_and_save() {
    let env = TestEnv::new("pivot-wps-move");
    let mut app = report_app(false);
    app.wb.sheets.push(Sheet::new("Destination"));
    let note = sheetcore::notes::Note { r: 1, c: 0, author: "Analyst".into(), text: "比较基准".into() };
    let link = sheetcore::hyperlinks::Hyperlink { location: "Data!A2".into(), ..Default::default() };
    let run = sheetcore::richtext::RichRun { bold: true, ..sheetcore::richtext::RichRun::plain("North") };
    app.wb.sheets[1].notes.insert(sheetcore::CellRef::new(1, 0), note);
    app.wb.sheets[1].rich.insert((1, 0), vec![run.clone()]);
    app.wb.sheets[1].hyperlinks.insert((1, 0), link.clone());
    app.wb.names.push(("SalesTotal".into(), None, "Report!$B$3".into()));
    app.wb.sheets[0].set_with_dynamic_declaration(0, 5, formula("=Report!$B$3"), true);
    app.recalc_all_and_deps_adaptive();
    let id = app.wb.pivots[0].id;
    app.wb.sheets[0].set(1, 1, number(999.));
    app.sel = (0, 0);
    app.sel_end = app.sel;
    for (new_sheet, expected_sheet) in [(false, 2), (true, 3)] {
        app.run_pivot_command("PivotMove");
        let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
        wiz.dest_new_sheet = new_sheet;
        wiz.dest_cell_text = "Destination!D5".into();
        app.try_create_pivot_from_plan(&wiz, None).unwrap();
        let p = &app.wb.pivots[0];
        assert_eq!((p.target_sheet, p.id), (expected_sheet, id));
        assert_eq!(app.wb.sheet(1).value(2, 1), Value::Empty);
        assert_eq!(app.wb.sheet(expected_sheet).value(p.rect.2, p.rect.3), Value::Number(100.));
        assert_eq!(app.wb.sheet(0).value(0, 5), Value::Number(100.));
        assert!(app.wb.sheet(0).is_declared_dynamic_formula(0, 5));
        let pos = (p.anchor.0 + 1, p.anchor.1);
        let moved = app.wb.sheet(expected_sheet);
        assert_eq!(moved.notes.get(&sheetcore::CellRef::new(pos.0, pos.1)).unwrap().text, "比较基准");
        assert_eq!(moved.rich[&pos], [run.clone()]);
        assert_eq!(moved.hyperlinks[&pos], link);
        assert!(!app.wb.names[0].2.contains("Report!"));
        assert!(!app.wb.sheet(0).formula_of(0, 5).unwrap().contains("Report!"));
        let file = env.path(if new_sheet { "new.xlsx" } else { "other.xlsx" });
        sheetcore::xlsx::save(&file, &app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&file).unwrap();
        assert_eq!(reopened.pivots.len(), 1);
        assert_eq!(reopened.pivots[0].target_sheet, expected_sheet);
        assert!(reopened.sheet(0).is_declared_dynamic_formula(0, 5));
        assert_eq!(reopened.sheet(expected_sheet).rich[&pos], [run.clone()]);
        assert!(!reopened.names.iter().find(|(n,_,_)| n == "SalesTotal").unwrap().2.contains("Report!"));
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheets.len(), 3);
        assert_eq!(app.wb.pivots[0].target_sheet, 1);
        assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(100.));
        assert_eq!(app.wb.sheet(0).formula_of(0, 5), Some("=Report!$B$3"));
        assert!(app.wb.sheet(0).is_declared_dynamic_formula(0, 5));
        assert_eq!(app.wb.sheet(1).rich[&(1,0)], [run.clone()]);
        assert_eq!(app.wb.sheet(1).hyperlinks[&(1,0)], link);
        assert_eq!(app.wb.names[0].2, "Report!$B$3");
        assert!(app.apply_undo(true));
        assert_eq!(app.wb.pivots[0].target_sheet, expected_sheet);
        assert!(app.wb.sheet(0).is_declared_dynamic_formula(0, 5));
        assert_eq!(app.wb.sheet(expected_sheet).rich[&pos], [run.clone()]);
        assert!(app.apply_undo(false));
    }
}

#[test]
fn pivot_move_and_clear_keep_the_report_intact_when_an_edit_cannot_be_applied() {
    let _env = TestEnv::new("pivot-wps-move-preflight");
    let mut app = report_app(false);
    app.wb.sheets[0].set(0, 5, formula("=Report!B3"));
    app.wb.sheets[0].protection = Some(Default::default());
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.run_pivot_command("PivotMove");
    let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
    wiz.dest_new_sheet = true;
    let depth = app.undo.depth();
    assert!(app.try_create_pivot_from_plan(&wiz, None).unwrap_err().contains("保护"));
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.sheet(0).formula_of(0,5), Some("=Report!B3"));
    assert_eq!(app.wb.sheet(1).value(2,1), Value::Number(100.));
    app.wb.sheets[0].protection = None;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let _host = crate::net::host_on(listener, 1, "主持人".into(), "透视表".into(), "pw".into()).unwrap();
    app.net = Some(crate::net::join(2, "访客".into(), "透视表".into(), &addr, "pw".into()).unwrap());
    app.doc.collab.joined_doc = true;
    wiz.dest_new_sheet = false;
    wiz.dest_cell_text = "Report!F1".into();
    assert!(app.try_create_pivot_from_plan(&wiz, None).is_ok());
    assert_eq!(app.wb.pivots[0].anchor, (0, 5));
    app.sel = (0, 5);
    app.sel_end = app.sel;
    app.run_pivot_command("PivotClearFields");
    assert!(app.wb.pivots[0].spec.values.is_empty());
    assert_eq!(app.undo.depth().0, depth.0 + 2);
}

#[test]
fn pivot_select_clear_filter_and_remove_all_fields_undo_as_separate_actions() {
    let _env = TestEnv::new("pivot-wps-clear");
    let mut app = report_app(false);
    let id = app.wb.pivots[0].id;
    app.wb.pivots[0].spec.filters.push(FilterField { col: 0, keep: vec!["North".into()] });
    app.recompute_pivot_by_id(id, "筛选", false);
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.run_pivot_command("PivotSelectReport");
    assert_eq!(app.sel_rect(), app.wb.pivots[0].rect);
    app.run_pivot_command("PivotClearFilters");
    assert!(app.wb.pivots[0].spec.filters[0].keep.is_empty());
    app.run_pivot_command("PivotClearFields");
    assert!(!pivot_has_fields(&app.wb.pivots[0]));
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.pivots[0].spec.values.len(), 1);
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.pivots[0].spec.filters[0].keep, ["North"]);
    app.capture_pivot_undo_before();
    app.wb.pivots[0].spec.rows.clear();
    app.wb.pivots[0].spec.values.clear();
    app.recompute_pivot_by_id(id, "只筛选", true);
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::text("Region"));
    assert_eq!(app.wb.sheet(1).value(0, 1), Value::text("North"));
    assert!(app.wb.pivots[0].last_meta.filter_buttons.iter()
        .any(|b| b.target == PivotFilterTarget::PageFilter(0)));
}

#[test]
fn pivot_refresh_on_open_runs_once_after_source_formulas_are_ready() {
    let _env = TestEnv::new("pivot-refresh-on-open");
    let mut app = report_app(false);
    app.wb.pivots[0].options.refresh_on_load = true;
    let id = app.wb.pivots[0].id;
    app.tasks.refresh_pivots_on_open = vec![id];
    app.tasks.checking_open_formulas = true;
    app.sheet_idx = 0;
    app.wb.sheet_mut(0).set(1, 1, number(250.));
    app.tick_pivot_auto_refresh();
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(100.));
    app.tasks.checking_open_formulas = false;
    app.tick_pivot_auto_refresh();
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(250.));
    app.wb.sheet_mut(0).set(1, 1, number(500.));
    app.tick_pivot_auto_refresh();
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(250.));
}

fn save_and_reopen(app: &mut SheetApp) -> sheetcore::Workbook {
    let path = app.wb.path.clone().unwrap();
    app.save(false);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while app.has_pending_save() && std::time::Instant::now() < deadline {
        app.poll_pivot_model_bg();
        app.poll_save();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!app.has_pending_save(), "{}", app.status);
    sheetcore::xlsx::load(&path).unwrap()
}

#[test]
fn pivot_refresh_expansion_preserves_adjacent_formula_after_save() {
    let env = TestEnv::new("pivot-refresh-collision");
    let mut app = report_app(true);
    app.wb.sheet_mut(1).set(3, 1, formula("=12345+1"));
    app.recalc_all_and_deps_adaptive();
    app.wb.path = Some(env.path("report.xlsx"));
    let depth = app.undo.depth();
    app.wb.sheet_mut(0).set(2, 0, text("South"));
    app.wb.sheet_mut(0).set(2, 1, number(50.));
    app.tick_pivot_auto_refresh();
    assert!(app.status.contains("覆盖"), "{}", app.status);
    assert_eq!(app.wb.pivots[0].rect, (0, 0, 2, 1));
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 1, 1));
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(100.));
    assert_eq!(app.undo.depth(), depth);
    let saved = save_and_reopen(&mut app);
    assert_eq!(
        saved
            .sheet(1)
            .formula_of(3, 1)
            .unwrap()
            .trim_start_matches('='),
        "12345+1"
    );
    assert_eq!(saved.sheet(1).value(3, 1), Value::Number(12346.));
    assert_eq!(saved.sheet(0).value(2, 1), Value::Number(50.));

    // Clearing the obstruction allows the same source revision to be refreshed manually.
    app.wb.sheet_mut(1).remove(3, 1);
    app.refresh_pivots_modern(false);
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(150.));
    let refreshed = save_and_reopen(&mut app);
    assert_eq!(refreshed.sheet(1).value(3, 1), Value::Number(150.));
    assert!(refreshed.sheet(1).formula_of(3, 1).is_none());
}

#[test]
fn pivot_refresh_updates_getpivotdata_and_downstream_through_save() {
    let env = TestEnv::new("pivot-refresh-formula");
    for auto in [false, true] {
        let mut app = report_app(auto);
        app.wb
            .sheet_mut(1)
            .set(0, 4, formula(r#"=GETPIVOTDATA("Amount",$A$1)"#));
        app.wb.sheet_mut(1).set(1, 4, formula("=E1*2"));
        app.wb.sheet_mut(1).set(2, 4, formula("=B3"));
        app.recalc_all_and_deps_adaptive();
        assert_eq!(app.wb.sheet(1).value(0, 4), Value::Number(100.));
        // A full calculation initially records only the evaluated formula values.
        // Run two edits so the second one must use populated dynamic watches.
        for amount in [200., 300.] {
            app.wb.sheet_mut(0).set(1, 1, number(amount));
            app.fast_recalc_cells(&[(0, 1, 1)]);
            if auto {
                app.tick_pivot_auto_refresh();
            } else {
                app.refresh_pivots_modern(false);
            }
            assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(amount));
            assert_eq!(app.wb.sheet(1).value(0, 4), Value::Number(amount));
            assert_eq!(app.wb.sheet(1).value(1, 4), Value::Number(amount * 2.));
            assert_eq!(app.wb.sheet(1).value(2, 4), Value::Number(amount));
        }
        app.wb.path = Some(env.path(if auto { "auto.xlsx" } else { "manual.xlsx" }));
        let saved = save_and_reopen(&mut app);
        assert_eq!(saved.sheet(1).value(0, 4), Value::Number(300.));
        assert_eq!(saved.sheet(1).value(1, 4), Value::Number(600.));
        assert_eq!(saved.sheet(1).value(2, 4), Value::Number(300.));
        for (row, expression) in [
            (0, r#"GETPIVOTDATA("Amount",$A$1)"#),
            (1, "E1*2"),
            (2, "B3"),
        ] {
            assert_eq!(
                saved
                    .sheet(1)
                    .formula_of(row, 4)
                    .unwrap()
                    .trim_start_matches('='),
                expression
            );
        }
    }
}

fn linked_north_reports(end: u32, target: usize, anchors: &[(u32, u32)]) -> Box<SheetApp> {
    let mut app = report_app(false);
    for r in 2..=end {
        app.wb.sheet_mut(0).set(r, 0, text("South"));
        app.wb.sheet_mut(0).set(r, 1, number(20.));
    }
    let base = app.wb.pivots[0].clone();
    app.wb.pivots.clear();
    let mut report = if target == 0 { app.wb.sheet(0).clone() } else { Sheet::new("Report") };
    for (i, &(r, c)) in anchors.iter().enumerate() {
        let mut model = base.clone();
        model.id = next_pivot_id();
        model.name = format!("Summary{i}");
        model.target_sheet = target;
        model.anchor = (r, c);
        model.rect = (r, c, r + 2, c + 1);
        model.spec.source.2 = end;
        model.options.auto_expand_source = false;
        model.imported_cache = Some("cellan_shared_cache_10".into());
        model.options.slicers.push(PivotSlicerSpec {
            id: next_pivot_id(), col: 0, title: "Region".into(),
            cache_name: "Regions_Cache".into(), native_name: "Regions".into(),
            ..Default::default()
        });
        slicer_ui::set_slicer_keep_non_intrusive(&mut model, 0, vec!["North".into()]);
        let computed = compute_table_with_styles(app.wb.sheet(0), &app.wb.styles, &model);
        assert_eq!(pivot_output_rect(&model, &computed).unwrap(), model.rect);
        SheetApp::write_pivot_report(&mut report, &mut app.wb.styles, &model, &computed);
        model.last_meta = computed.meta;
        model.last_meta.record_written_styles(&report);
        app.wb.pivots.push(model);
    }
    app.wb.sheets[target] = report;
    app.sheet_idx = target;
    app
}

#[test]
fn slicer_batch_never_commits_an_overflowing_peer_or_a_later_definition() {
    let env = TestEnv::new("pivot-slicer-batch-capacity");
    let last = sheetcore::sync::MAX_ROWS - 1;
    for background in [false, true] {
        let end = if background { 8_001 } else { 2 };
        let mut app = linked_north_reports(end, 1, &[(0, 0), (0, 3), (last - 2, 6), (0, 9)]);
        let before = app.wb.pivots.clone();
        let depth = app.undo.depth();
        let host = before[0].id;
        let sid = before[0].options.slicers[0].id;
        app.apply_pivot_report_connections(host, sid, &[host]);
        if background {
            assert!(app.pivot_ui.bg_rx.is_some());
            assert!(app.pivot_definition_pending(before[2].id));
            assert_eq!(app.wb.pivots[2..], before[2..]);
            app.park_pivot_refreshes();
            app.restore_pivot_refreshes();
            assert!(app.pivot_definition_pending(before[2].id));
            app.finish_pivot_refreshes_before_park();
        }
        assert!(app.status.contains("1/3"), "{}", app.status);
        assert!(app.pivot_ui.slicer_batches.is_empty());
        assert!(!app.pivot_definition_pending(before[2].id));
        assert_eq!(app.undo.depth(), (depth.0 + 1, 0));
        assert_eq!(app.wb.pivots[2..], before[2..]);
        assert!(app.wb.pivots[1].options.slicers.is_empty());
        assert!(app.wb.pivots[1].options.slicer_filters.is_empty());
        let sum = Value::Number(100. + f64::from(end - 1) * 20.);
        assert_eq!(app.wb.sheet(1).value(3, 4), sum);
        assert_eq!(app.wb.sheet(1).value(last, 7), Value::Number(100.));
        assert_eq!(app.wb.sheet(1).value(2, 10), Value::Number(100.));
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(1).value(2, 4), Value::Number(100.));
        assert_eq!(app.wb.pivots[1].options.slicers, before[1].options.slicers);
        assert!(app.apply_undo(true));
        assert_eq!(app.wb.pivots[2..], before[2..]);
        let path = env.path(&format!("batch-{background}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let disk = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(disk.sheet(1).value(3, 4), sum);
        assert_eq!(disk.sheet(1).value(last, 7), Value::Number(100.));
        assert_eq!(disk.sheet(1).value(2, 10), Value::Number(100.));
        let edge = disk.pivots.iter().find(|p| p.name == "Summary2").unwrap();
        assert_eq!(edge.rect, before[2].rect);
        assert_eq!(slicer_ui::slicer_active_keep(edge, 0), vec!["North".to_owned()]);
    }
}

#[test]
fn slicer_batch_accepts_same_sheet_revision_from_the_previous_report() {
    let _env = TestEnv::new("pivot-slicer-batch-same-sheet");
    for end in [2, 8_001] {
        // A:B is the only source. Writing G:H updates the sheet revision for J:K too.
        let mut app = linked_north_reports(end, 0, &[(0, 3), (0, 6), (0, 9)]);
        let rev = app.wb.sheet(0).cell_revision();
        for report in &mut app.wb.pivots {
            report.last_source_rev = rev;
        }
        let host = app.wb.pivots[0].id;
        let sid = app.wb.pivots[0].options.slicers[0].id;
        let depth = app.undo.depth().0;
        app.apply_pivot_report_connections(host, sid, &[host]);
        assert_eq!(app.pivot_ui.bg_rx.is_some(), end > 8_000);
        app.finish_pivot_refreshes_before_park();
        assert_ne!(app.wb.sheet(0).cell_revision(), rev);
        assert_eq!(app.undo.depth(), (depth + 2, 0), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(2, 4), Value::Number(100.));
        assert_eq!(app.wb.sheet(0).value(end, 1), Value::Number(20.));
        let sum = Value::Number(100. + f64::from(end - 1) * 20.);
        for (index, col) in [(1, 7), (2, 10)] {
            assert!(app.wb.pivots[index].options.slicers.is_empty());
            assert_eq!(app.wb.sheet(0).value(3, col), sum);
        }
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).value(3, 7), sum);
        assert!(app.wb.pivots[1].options.slicers.is_empty());
        assert_eq!(app.wb.sheet(0).value(2, 10), Value::Number(100.));
        assert_eq!(slicer_ui::slicer_active_keep(&app.wb.pivots[2], 0), ["North"]);
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).value(2, 7), Value::Number(100.));
        assert_eq!(slicer_ui::slicer_active_keep(&app.wb.pivots[1], 0), ["North"]);
    }
}

#[test]
fn slicer_clear_filters_waits_for_the_first_report_before_changing_followers() {
    let env = TestEnv::new("pivot-slicer-host-capacity");
    let last = sheetcore::sync::MAX_ROWS - 1;
    for end in [2, 8_001] {
        for fits in [false, true] {
            // Both start with three rows. Showing South needs exactly one more.
            let top = if fits { last - 3 } else { last - 2 };
            let mut app = linked_north_reports(end, 1, &[(top, 0), (0, 3)]);
            app.sel = (top + 1, 0);
            app.sel_end = app.sel;
            assert_eq!(app.active_pivot_index(), Some(0));
            let before = app.wb.pivots.clone();
            let history = (app.undo.depth(), app.doc_gen);
            assert!(app.run_pivot_command("PivotClearFilters"));
            assert_eq!(app.pivot_ui.bg_rx.is_some(), end > 8_000);
            if end > 8_000 {
                assert_eq!(app.wb.pivots[1], before[1], "the first result is still pending");
            }
            app.finish_pivot_refreshes_before_park();
            assert!(app.pivot_ui.slicer_batches.is_empty());
            if fits {
                let sum = Value::Number(100. + f64::from(end - 1) * 20.);
                assert_eq!(app.wb.sheet(1).value(last, 1), sum);
                assert_eq!(app.wb.sheet(1).value(3, 4), sum);
                assert!(app.wb.pivots.iter().all(|p| slicer_ui::slicer_active_keep_slice(p, 0).is_empty()));
                continue;
            }
            assert!(app.doc.load.notice.iter().chain(app.doc.load.notice_queue.iter())
                .any(|n| n.tag == Some("pivot_capacity")), "{}", app.status);
            assert_eq!((app.undo.depth(), app.doc_gen), history, "{}", app.status);
            assert_eq!(app.wb.pivots, before);
            assert_eq!(app.wb.sheet(1).value(last, 1), Value::Number(100.));
            assert_eq!(app.wb.sheet(1).value(2, 4), Value::Number(100.));
            assert_eq!(app.wb.sheet(1).value(3, 4), Value::Empty);
            app.wb.path = Some(env.path(&format!("first-failed-{end}.xlsx")));
            let disk = save_and_reopen(&mut app);
            assert_eq!(disk.pivots.len(), 2);
            for report in &disk.pivots {
                assert_eq!(slicer_ui::slicer_active_keep(report, 0), ["North"]);
            }
            assert_eq!(disk.sheet(1).value(last, 1), Value::Number(100.));
            assert_eq!(disk.sheet(1).value(2, 4), Value::Number(100.));
            assert_eq!(disk.sheet(1).value(3, 4), Value::Empty);
        }
    }
}

#[test]
fn disconnected_slicer_worker_restores_its_definition_before_save() {
    let env = TestEnv::new("pivot-interrupted-slicer");
    let mut app = report_app(false);
    let id = app.wb.pivots[0].id;
    let old = app.wb.pivots.clone();
    let depth = app.undo.depth();
    let generation = app.doc_gen;
    let first = app.wb.sheet(1).value(2, 1);
    app.wb.pivots[0].options.grand_total_caption = Some("Incomplete".into());
    let before = PivotRefreshBefore::capture(old.clone(), &app.wb.pivots);
    let (tx, rx) = std::sync::mpsc::channel();
    app.pivot_ui.running_before = Some((id, before));
    app.pivot_ui.bg_rx = Some(rx);
    app.pivot_ui.slicer_batches.push(SlicerRefreshBatch {
        current: id, label: "断开连接", record_undo: true,
        total: 2, completed: 0, remaining: Default::default(),
    });
    assert!(app.pivot_definition_pending(id));
    app.park_pivot_refreshes();
    drop(tx);
    app.restore_pivot_refreshes();
    app.finish_pivot_refreshes_before_park();
    assert!(app.status.contains("0/2") && app.status.contains("中断"), "{}", app.status);
    assert!(!app.pivot_definition_pending(id));
    assert!(app.pivot_ui.slicer_batches.is_empty());
    assert_eq!(app.wb.pivots, old);
    assert_eq!(app.wb.sheet(1).value(2, 1), first);
    assert_eq!(app.undo.depth(), depth);
    assert_eq!(app.doc_gen, generation);
    let file = env.path("last-good.xlsx");
    sheetcore::xlsx::save_atomic(&file, &app.wb).unwrap();
    let disk = sheetcore::xlsx::load(&file).unwrap();
    assert_ne!(disk.pivots[0].options.grand_total_caption.as_deref(), Some("Incomplete"));
    assert_eq!(disk.sheet(1).value(2, 1), first);
}

#[test]
fn both_background_capacity_outcomes_require_the_actual_source_before_save() {
    let env = TestEnv::new("pivot-stale-capacity-and-save");
    let last = sheetcore::sync::MAX_ROWS - 1;
    for old_fits in [false, true] {
        let mut app = bottom_report_app();
        let id = app.wb.pivots[0].id;
        for r in 3..=8_001 {
            app.wb.sheet_mut(0).set(r, 0, text("North"));
            app.wb.sheet_mut(0).set(r, 1, number(1.0));
        }
        let mut other = app.wb.sheet(0).clone();
        other.set(2, 0, text(if old_fits { "Other" } else { "North" }));
        app.wb.sheet_mut(0).set(2, 0, text(if old_fits { "North" } else { "Other" }));
        assert_eq!(other.cell_revision(), app.wb.sheet(0).cell_revision());
        assert_ne!(other.cell_version(), app.wb.sheet(0).cell_version());
        let file = env.path(&format!("current-{old_fits}.xlsx"));
        app.wb.path = Some(file.clone());
        let depth = app.undo.depth();
        app.capture_pivot_undo_before();
        app.wb.pivots[0].spec.source.2 = 8_001;
        assert!(app.recompute_pivot_by_id_checked(id, "capacity", true));
        app.save(false);
        assert!(app.pivot_ui.save_after_refresh.is_some());
        app.wb.sheets[0] = other;
        app.advance_pivot_refreshes(Some(std::time::Duration::from_secs(30)));
        let notices = |app: &SheetApp| {
            app.doc.load.notice.iter().chain(app.doc.load.notice_queue.iter())
                .filter(|n| n.tag == Some("pivot_capacity")).count()
        };
        assert!(app.pivot_definition_pending(id));
        assert!(app.pivot_ui.save_after_refresh.is_some());
        assert!(!file.exists());
        assert_eq!(app.undo.depth(), depth);
        assert_eq!(app.wb.sheet(1).value(last, 1), Value::Number(100.));
        assert_eq!(notices(&app), 0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while app.has_pending_save() && std::time::Instant::now() < deadline {
            app.poll_pivot_model_bg();
            app.poll_save();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!app.has_pending_save(), "{}", app.status);
        assert!(!app.pivot_definition_pending(id));
        let disk = sheetcore::xlsx::load(&file).unwrap();
        let expected = if old_fits { 100. } else { 8_119. };
        assert_eq!(disk.sheet(1).value(last, 1), Value::Number(expected));
        assert_eq!(app.wb.sheet(1).value(last, 1), Value::Number(expected));
        assert_eq!(disk.pivots[0].spec.source.2, if old_fits { 1 } else { 8_001 });
        assert_eq!(notices(&app), usize::from(old_fits));
        if old_fits {
            assert_eq!(app.undo.depth(), depth);
        } else {
            assert_eq!(app.undo.depth(), (depth.0 + 1, 0));
            assert!(app.apply_undo(false));
            assert_eq!(app.wb.sheet(1).value(last, 1), Value::Number(100.));
            assert_eq!(app.wb.pivots[0].spec.source.2, 1);
            assert!(app.apply_undo(true));
            assert_eq!(app.wb.sheet(1).value(last, 1), Value::Number(8_119.));
        }
    }
}

fn bottom_report_app() -> Box<SheetApp> {
    let last = sheetcore::sync::MAX_ROWS - 1;
    let mut app = report_app(false);
    let mut model = app.wb.pivots[0].clone();
    model.anchor = (last - 2, 0);
    model.rect = (last - 2, 0, last, 1);
    model.options.auto_expand_source = false;
    let computed = compute_table_with_styles(app.wb.sheet(0), &app.wb.styles, &model);
    assert_eq!(pivot_output_rect(&model, &computed).unwrap(), model.rect);
    let mut report = Sheet::new("Report");
    assert_eq!(
        SheetApp::write_pivot_report(&mut report, &mut app.wb.styles, &model, &computed),
        model.rect,
    );
    model.last_meta = computed.meta;
    model.last_meta.record_written_styles(&report);
    app.wb.pivots[0] = model;
    app.wb.sheets[1] = report;
    assert_eq!(app.wb.sheet(1).value(last, 1), Value::Number(100.0));
    app.wb.sheet_mut(0).set(2, 0, text("South"));
    app.wb.sheet_mut(0).set(2, 1, number(20.));
    app
}

fn start_bottom_source_change(app: &mut SheetApp) -> u64 {
    let id = app.wb.pivots[0].id;
    app.sel = app.wb.pivots[0].anchor;
    app.sel_end = app.sel;
    app.apply_pivot_source_change(id, 0, "Data!A1:B8002", false).unwrap();
    assert!(app.pivot_ui.bg_rx.is_some());
    assert!(app.pivot_definition_pending(id));
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 8_001, 1));
    id
}

fn p20_input(key: Option<egui::Key>) -> egui::RawInput {
    let mut input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440., 900.))),
        ..Default::default()
    };
    if let Some(key) = key {
        for pressed in [true, false] {
            input.events.push(egui::Event::Key {
                key,
                physical_key: Some(key),
                pressed,
                repeat: false,
                modifiers: egui::Modifiers {
                    ctrl: pressed,
                    command: pressed,
                    ..Default::default()
                },
            });
        }
    }
    input
}

fn p20_frame(app: &mut SheetApp, key: Option<egui::Key>) {
    let ctx = app.caches.ui_ctx.clone().unwrap();
    let mut frame = eframe::Frame::_new_kittest();
    let _ = ctx.run(p20_input(key), |ctx| {
        eframe::App::update(app, ctx, &mut frame)
    });
}

fn p20_prepare(app: &mut SheetApp, path: &std::path::Path) {
    app.app.prefs.name_onboarded = true;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;
    app.app.prefs.local_history = false;
    app.app.autosave = false;
    app.doc.collab.auto_share = false;
    app.wb.path = Some(path.to_owned());
    for _ in 0..3 {
        p20_frame(app, None);
    }
    assert_eq!(app.sheet_idx, 1);
    type_at(app, (5, 12), "731");
    assert_eq!(app.wb.sheet(1).value(5, 12), Value::Number(731.));
    assert!(app.editing.is_none() && app.command_enabled("Undo"));
    assert!(!path.exists());
}

fn p20_hold(app: &mut SheetApp) -> (std::sync::mpsc::Sender<BgModelPivotDone>, BgModelPivotDone) {
    let done = app
        .pivot_ui
        .bg_rx
        .take()
        .expect("must use the real background path")
        .recv_timeout(std::time::Duration::from_secs(20))
        .unwrap();
    assert_eq!(done.doc_uid, app.doc_uid);
    // Keep running_before, the slicer queue and other owner state exactly as created.
    let (tx, rx) = std::sync::mpsc::channel();
    app.pivot_ui.bg_rx = Some(rx);
    (tx, done)
}

fn p20_drain(app: &mut SheetApp, foreground: u64, path: &std::path::Path) -> sheetcore::Workbook {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        p20_frame(app, None);
        assert_eq!(
            app.doc_uid, foreground,
            "a deferred save must not steal focus"
        );
        if !app.has_pending_save()
            && path.exists()
            && app.doc.calc.waiting_undo.is_empty()
            && app.pivot_ui.bg_rx.is_none()
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "save/undo stalled: {}",
            app.status
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    sheetcore::xlsx::load(path).unwrap()
}

#[test]
fn rejected_pivot_definition_waiting_ctrl_z_does_not_undo_the_previous_input_on_save() {
    let env = TestEnv::new("pivot-held-undo-save");
    env.sc("SC_AUTO_SHARE", "0");
    for save_first in [false, true] {
        let path = env.path(&format!("held-{save_first}.xlsx"));
        let mut app = bottom_report_app();
        p20_prepare(&mut app, &path);
        let owner = app.doc_uid;
        let prior = (app.undo.depth(), app.undo.top_undo_id());
        let id = start_bottom_source_change(&mut app);
        let (tx, done) = p20_hold(&mut app);
        assert!(done.record_undo && done.computed.check_capacity().is_err());
        assert!(app.pivot_definition_pending(id));
        let keys = if save_first {
            [egui::Key::S, egui::Key::Z]
        } else {
            [egui::Key::Z, egui::Key::S]
        };
        for key in keys {
            p20_frame(&mut app, Some(key));
        }
        assert_eq!(
            app.doc.calc.waiting_undo.len(),
            1,
            "Ctrl+Z was not queued: {}",
            app.status
        );
        assert_eq!(app.doc.calc.waiting_undo[0].after_save, save_first);
        assert!(app.pivot_ui.save_after_refresh.is_some() && !path.exists());
        assert_eq!(app.undo.depth(), prior.0);
        tx.send(done).unwrap();
        let disk = p20_drain(&mut app, owner, &path);
        assert!(!app.pivot_definition_pending(id));
        assert_eq!(disk.pivots[0].spec.source, (0, 0, 1, 1));
        assert_eq!(
            disk.sheet(1).value(sheetcore::sync::MAX_ROWS - 1, 1),
            Value::Number(100.)
        );
        let expected = Value::Number(731.);
        assert_eq!(
            (app.wb.sheet(1).value(5, 12), disk.sheet(1).value(5, 12)),
            (expected.clone(), expected),
            "save_first={save_first}"
        );
        assert_eq!((app.undo.depth(), app.undo.top_undo_id()), prior);
        // A fresh press after the rejection is settled still owns the ordinary edit.
        p20_frame(&mut app, Some(egui::Key::Z));
        assert_eq!(app.wb.sheet(1).value(5, 12), Value::Empty);
        assert_eq!(app.undo.depth(), ((prior.0).0 - 1, 1));
    }
}

#[test]
fn rejected_pivot_definition_ready_during_ctrl_z_dispatch_keeps_the_previous_input() {
    let env = TestEnv::new("pivot-ready-undo");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = bottom_report_app();
    p20_prepare(&mut app, &env.path("ready.xlsx"));
    let prior = (app.undo.depth(), app.undo.top_undo_id());
    let id = start_bottom_source_change(&mut app);
    let (tx, done) = p20_hold(&mut app);
    assert!(done.computed.check_capacity().is_err());
    // Deterministic ordering at the command boundary. A full frame would poll the result
    // in phase 2 before dispatch, exercising a different (already rejected) operation.
    let ctx = app.caches.ui_ctx.clone().unwrap();
    let mut delivery = Some((tx, done));
    let _ = ctx.run(p20_input(Some(egui::Key::Z)), |ctx| {
        let Some((tx, done)) = delivery.take() else {
            return;
        };
        assert!(app.command_enabled("Undo") && app.pivot_definition_pending(id));
        tx.send(done).unwrap();
        assert!(app.handle_command_keys(ctx));
        assert!(
            app.pivot_ui.bg_rx.is_none() || !app.doc.calc.waiting_undo.is_empty(),
            "Ctrl+Z must reach pivot handling, not merely be consumed by a dialog"
        );
    });
    assert!(delivery.is_none());
    p20_frame(&mut app, None);
    assert!(!app.pivot_definition_pending(id));
    assert!(app.doc.calc.waiting_undo.is_empty());
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 1, 1));
    assert_eq!((app.undo.depth(), app.undo.top_undo_id()), prior);
    assert_eq!(app.wb.sheet(1).value(5, 12), Value::Number(731.));
}

#[test]
fn failed_automatic_pivot_refresh_does_not_swallow_ctrl_z_for_a_real_edit() {
    let env = TestEnv::new("pivot-auto-undo-control");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = bottom_report_app();
    p20_prepare(&mut app, &env.path("automatic.xlsx"));
    // The existing report follows its source but no user action changed its definition.
    // While the background worker runs, the last user edit is still Report!M6.
    app.wb.pivots[0].options.auto_expand_source = true;
    app.wb.pivots[0].options.auto_refresh = true;
    for row in 3..=8_001 {
        app.wb.sheet_mut(0).set(row, 0, text("South"));
        app.wb.sheet_mut(0).set(row, 1, number(1.));
    }
    app.tick_pivot_auto_refresh();
    let (tx, done) = p20_hold(&mut app);
    assert!(!done.record_undo && done.computed.check_capacity().is_err());
    let depth = app.undo.depth().0;
    p20_frame(&mut app, Some(egui::Key::Z));
    tx.send(done).unwrap();
    p20_frame(&mut app, None);
    assert!(app.pivot_ui.bg_rx.is_none() && app.doc.calc.waiting_undo.is_empty());
    assert_eq!(app.undo.depth(), (depth - 1, 1));
    assert_eq!(app.wb.sheet(1).value(5, 12), Value::Empty);
    assert_eq!(
        app.wb.sheet(1).value(sheetcore::sync::MAX_ROWS - 1, 1),
        Value::Number(100.)
    );
}

#[test]
fn parked_slicer_failure_notice_keeps_owner_progress_and_reason_through_ctrl_s() {
    let env = TestEnv::new("pivot-parked-failure");
    env.sc("SC_AUTO_SHARE", "0");
    let last = sheetcore::sync::MAX_ROWS - 1;
    for interrupted in [false, true] {
        let path = env.path(&format!("slicer-{interrupted}.xlsx"));
        let mut app = linked_north_reports(8_001, 1, &[(0, 0), (0, 3), (last - 2, 6), (0, 9)]);
        p20_prepare(&mut app, &path);
        let owner = app.doc_uid;
        let depth = app.undo.depth().0;
        let host = app.wb.pivots[0].id;
        let sid = app.wb.pivots[0].options.slicers[0].id;
        app.apply_pivot_report_connections(host, sid, &[host]);
        let (tx, done) = p20_hold(&mut app);
        assert!(
            done.computed.check_capacity().is_ok(),
            "only the second follower overflows"
        );
        p20_frame(&mut app, Some(egui::Key::S));
        assert!(app.pivot_ui.save_after_refresh.is_some());
        app.new_document();
        let other = app.doc_uid;
        assert_ne!(owner, other);
        type_at(&mut app, (0, 0), "812");
        let other_depth = app.undo.depth();
        assert!(app.has_pending_save() && !path.exists());
        if interrupted {
            drop((tx, done)); // simulate disconnection of the first result
        } else {
            tx.send(done).unwrap(); // let the real second computation fail on the row limit
        }
        let disk = p20_drain(&mut app, other, &path);
        assert!(app.wb.path.is_none());
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(812.));
        assert_eq!(app.undo.depth(), other_depth);
        assert!(
            app.doc
                .load
                .notice
                .iter()
                .chain(&app.doc.load.notice_queue)
                .all(|n| {
                    let msg = format!("{} {}", n.title, n.detail);
                    n.target_doc_uid != Some(owner) && !msg.contains("1/3") && !msg.contains("0/3")
                })
        );
        assert_eq!(disk.sheet(1).value(5, 12), Value::Number(731.));
        assert_eq!(disk.sheet(1).value(last, 7), Value::Number(100.));
        assert_eq!(disk.sheet(1).value(2, 10), Value::Number(100.));
        let (row, value, count, reason) = if interrupted {
            (2, 100., "0/3", "中断")
        } else {
            (3, 160_100., "1/3", "边界")
        };
        assert_eq!(disk.sheet(1).value(row, 4), Value::Number(value));
        let idx = app
            .find_tab_by_uid(owner)
            .expect("original document still open");
        app.switch_tab(idx);
        p20_frame(&mut app, None);
        assert_eq!(app.doc_uid, owner);
        assert_eq!(app.wb.path.as_ref(), Some(&path));
        assert_eq!(app.undo.depth(), (depth + usize::from(!interrupted), 0));
        assert!(app.pivot_ui.slicer_batches.is_empty());
        let notices: Vec<_> = app
            .doc
            .load
            .notice
            .iter()
            .chain(&app.doc.load.notice_queue)
            .collect();
        assert!(
            notices.iter().any(|n| {
                let msg = format!("{} {}", n.title, n.detail);
                n.target_doc_uid == Some(owner)
                    && matches!(
                        n.level,
                        crate::NoticeLevel::Warn | crate::NoticeLevel::Error
                    )
                    && msg.contains(count)
                    && msg.contains(reason)
            }),
            "owner={owner}, interrupted={interrupted}, notices={notices:?}"
        );
    }
}

#[test]
fn waiting_ctrl_z_does_not_move_to_a_later_or_coalesced_pivot_edit() {
    let env = TestEnv::new("pivot-queued-target");
    env.sc("SC_AUTO_SHARE", "0");
    for second in [Some(1usize), Some(0), None] {
        let path = env.path(&format!("queued-{}.xlsx", second.unwrap_or(2)));
        let mut app = two_reports_with_pending_source_growth(false);
        app.wb.sheet_mut(0).set(8002, 0, text("North"));
        app.wb.sheet_mut(0).set(8002, 1, number(3.));
        p20_prepare(&mut app, &path);
        let owner = app.doc_uid;
        let initial = app.undo.depth().0;
        let first = app.wb.pivots[0].id;
        app.apply_pivot_source_change(first, 0, "Data!A1:B8002", false)
            .unwrap();
        let (tx, done) = p20_hold(&mut app);
        assert!(done.record_undo && done.computed.check_capacity().is_ok());
        p20_frame(&mut app, Some(egui::Key::Z));
        assert_eq!(app.doc.calc.waiting_undo.len(), 1);
        if let Some(i) = second {
            let range = if i == 0 {
                "Data!A1:B8003"
            } else {
                "Data!A1:B8002"
            };
            let pid = app.wb.pivots[i].id;
            app.apply_pivot_source_change(pid, 0, range, false).unwrap();
            assert!(app.pivot_definition_pending(pid));
        }
        p20_frame(&mut app, Some(egui::Key::S));
        assert!(app.pivot_ui.save_after_refresh.is_some());
        tx.send(done).unwrap();
        let disk = p20_drain(&mut app, owner, &path);
        let (first_end, other_end, b3, e3, depth) = match second {
            Some(1) => (8001, 8001, 8300., 8300., (initial + 2, 0)),
            Some(0) => (8002, 1, 8303., 100., (initial + 1, 0)),
            None => (1, 1, 100., 100., (initial, 1)),
            _ => unreachable!(),
        };
        for w in [&app.wb, &disk] {
            assert_eq!(w.sheet(1).value(5, 12), Value::Number(731.));
            assert_eq!(
                w.sheet(1).value(2, 1),
                Value::Number(b3),
                "second={second:?}"
            );
            assert_eq!(
                w.sheet(1).value(2, 4),
                Value::Number(e3),
                "second={second:?}"
            );
            assert_eq!(w.pivots.len(), 2);
            for (anchor, end) in [(0, first_end), (3, other_end)] {
                let model = w.pivots.iter().find(|p| p.anchor == (0, anchor)).unwrap();
                assert_eq!(model.spec.source.2, end, "second={second:?}");
            }
        }
        assert_eq!(app.undo.depth(), depth, "second={second:?}");
    }
}

#[test]
fn pivot_rejected_source_change_keeps_sheet_edits_and_original_report_on_save() {
    let env = TestEnv::new("pivot-source-retry-tab");
    let last = sheetcore::sync::MAX_ROWS - 1;
    for interrupted in [false, true] {
        let mut app = bottom_report_app();
        app.wb.path = Some(env.path(&format!("source-{interrupted}.xlsx")));
        let report_id = app.wb.sheet(1).identity;
        let epoch = app.wb.coord_epoch();
        let depth = app.undo.depth().0;
        let id = start_bottom_source_change(&mut app);
        let (target, empty) = if interrupted {
            // Drop only the actual worker's single result. The UI still owns the original
            // receiver and rollback state and will see Disconnected on its next poll.
            let done = app.pivot_ui.bg_rx.as_ref().unwrap()
                .recv_timeout(std::time::Duration::from_secs(15)).unwrap();
            assert_eq!(done.pivot_id, id);
            assert!(pivot_output_rect(&app.wb.pivots[0], &done.computed).is_err());
            drop(done);
            app.insert_sheet_after(0);
            (2, 1)
        } else {
            app.add_sheet();
            (1, 2)
        };
        assert_eq!(app.wb.sheets.len(), 3, "{}", app.status);
        assert_ne!(app.wb.coord_epoch(), epoch);
        assert_eq!(app.wb.sheet(target).identity, report_id);
        assert_eq!(app.wb.pivots[0].target_sheet, target);
        assert!(app.pivot_ui.bg_rx.is_some());
        let added = app.wb.sheet(empty).name.clone();
        let disk = save_and_reopen(&mut app);
        assert!(!app.pivot_definition_pending(id));
        assert_eq!(app.undo.depth(), (depth + 1, 0), "{}", app.status);
        assert_eq!(app.wb.pivots[0].target_sheet, target);
        assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 1, 1));
        assert_eq!(disk.sheets.len(), 3);
        assert_eq!(disk.sheet(empty).name, added);
        assert_eq!(disk.sheet(empty).value(last, 1), Value::Empty);
        assert_eq!(disk.sheet(target).name, "Report");
        assert_eq!(disk.pivots.len(), 1);
        assert_eq!(disk.pivots[0].target_sheet, target);
        assert_eq!(disk.pivots[0].spec.source, (0, 0, 1, 1));
        assert_eq!(disk.sheet(target).value(last, 1), Value::Number(100.));
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheets.len(), 2);
        assert_eq!(app.wb.sheet(1).identity, report_id);
        assert_eq!(app.wb.pivots[0].target_sheet, 1);
        assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 1, 1));
    }
}

#[test]
fn pivot_pending_definition_blocks_standalone_history_and_keeps_slicer_picker_draft() {
    let _env = TestEnv::new("pivot-pending-object-history");
    let mut app = bottom_report_app();
    app.wb.pivots[0].options.auto_refresh = true;
    let history = (app.undo.depth(), app.doc_gen);
    let id = start_bottom_source_change(&mut app);
    let pending = app.wb.pivots.clone();
    for action in ["PivotToggleAutoRefresh", "PivotDelete"] {
        app.status.clear();
        assert!(app.run_pivot_command(action));
        assert!(!app.status.is_empty(), "{action}");
        assert_eq!(app.wb.pivots, pending, "{action}");
        assert_eq!((app.undo.depth(), app.doc_gen), history, "{action}");
    }
    app.apply_pivot_slicer_picker_selection(0, false, vec![0], &[]);
    assert_eq!(app.wb.pivots, pending);
    assert!(app.run_pivot_command("PivotInsertSlicer"));
    assert_eq!(app.pivot_ui.slicer_picker_pivot_id, Some(id));
    app.pivot_ui.slicer_picker_checked = vec![0];
    let submit_picker = |app: &mut SheetApp| {
        let ctx = egui::Context::default();
        for submit in [false, false, true] {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280., 900.))),
                ..Default::default()
            };
            if submit {
                app.status.clear();
                input.events.push(egui::Event::Key {
                    key: egui::Key::Enter, physical_key: Some(egui::Key::Enter),
                    pressed: true, repeat: false, modifiers: egui::Modifiers::NONE,
                });
            }
            let _ = ctx.run(input, |ctx| app.draw_pivot_slicer_picker(ctx));
        }
    };
    submit_picker(&mut app);
    assert!(!app.status.is_empty());
    assert_eq!(app.pivot_ui.slicer_picker_pivot_id, Some(id));
    assert_eq!(app.pivot_ui.slicer_picker_checked, [0]);
    assert_eq!(app.wb.pivots, pending);
    assert_eq!((app.undo.depth(), app.doc_gen), history);
    app.finish_pivot_refreshes_before_park();
    assert!(!app.pivot_definition_pending(id));
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 1, 1));
    assert_eq!((app.undo.depth(), app.doc_gen), history);

    // All three commands remain available after the rejection. Each undo must
    // return to the committed source, never to the failed 8,001-row proposal.
    submit_picker(&mut app);
    assert!(app.pivot_ui.slicer_picker_pivot_id.is_none());
    assert_eq!(app.wb.pivots[0].options.slicers.len(), 1);
    assert!(app.apply_undo(false));
    assert!(app.wb.pivots[0].options.slicers.is_empty());
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 1, 1));
    assert!(app.run_pivot_command("PivotToggleAutoRefresh"));
    assert!(!app.wb.pivots[0].options.auto_refresh);
    assert!(app.apply_undo(false));
    assert!(app.wb.pivots[0].options.auto_refresh);
    assert!(app.run_pivot_command("PivotDelete"));
    assert!(app.wb.pivots.is_empty());
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 1, 1));
    assert_eq!(app.wb.sheet(1).value(sheetcore::sync::MAX_ROWS - 1, 1), Value::Number(100.));
}

#[test]
fn waiting_save_keeps_the_last_valid_report_and_shows_its_capacity_warning() {
    let env = TestEnv::new("pivot-save-on-capacity-rejection");
    let last = sheetcore::sync::MAX_ROWS - 1;
    let mut app = bottom_report_app();
    let id = app.wb.pivots[0].id;
    let sid = next_pivot_id();
    app.wb.pivots[0].options.slicers.push(PivotSlicerSpec {
        id: sid, col: 0, title: "Region".into(), ..Default::default()
    });
    let draft = PivotSlicerSettingsDialog {
        pivot_id: id, slicer_id: sid, title: "Regions".into(),
        columns: 2, style_preset: 1, timeline: false,
    };
    let path = env.path("last-valid.xlsx");
    app.wb.path = Some(path.clone());
    let old_depth = app.undo.depth();
    app.capture_pivot_undo_before();
    app.wb.pivots[0].spec.source.2 = 8_001;
    assert!(app.recompute_pivot_by_id_checked(id, "capacity", true));
    assert!(app.pivot_definition_pending(id));
    assert!(!app.apply_pivot_slicer_settings(&draft));
    assert_eq!(app.wb.pivots[0].options.slicers[0].title, "Region");
    app.save(false);
    assert!(app.pivot_ui.save_after_refresh.is_some());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while app.has_pending_save() && std::time::Instant::now() < deadline {
        app.poll_pivot_model_bg();
        app.poll_save();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!app.has_pending_save(), "{}", app.status);
    assert!(!app.pivot_definition_pending(id));
    assert_eq!(app.undo.depth(), old_depth);
    let notice = app.doc.load.notice.iter().chain(app.doc.load.notice_queue.iter())
        .find(|n| n.tag == Some("pivot_capacity")).expect("save must not hide refresh rejection");
    assert_eq!(notice.target_doc_uid, Some(app.doc_uid));
    assert!(notice.detail.contains("刷新已停止"));
    let saved = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(saved.sheet(1).value(last, 1), Value::Number(100.0));
    assert_eq!(saved.pivots[0].spec.source, (0, 0, 1, 1));
    assert!(app.apply_pivot_slicer_settings(&draft));
    assert_eq!(app.wb.pivots[0].options.slicers[0].title, "Regions");
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.pivots[0].options.slicers[0].title, "Region");
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.pivots[0].options.slicers[0].title, "Regions");
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 1, 1));
    let retry = env.path("slicer-edited.xlsx");
    sheetcore::xlsx::save_atomic(&retry, &app.wb).unwrap();
    let after = sheetcore::xlsx::load(&retry).unwrap();
    assert_eq!(after.pivots[0].spec.source, (0, 0, 1, 1));
    assert_eq!(after.sheet(1).value(last, 1), Value::Number(100.0));
    assert_eq!(after.pivots[0].options.slicers[0].title, "Regions");
}

#[test]
fn capacity_keeps_the_last_report_when_source_growth_would_cross_the_bottom() {
    let env = TestEnv::new("pivot-refresh-capacity");
    let last = sheetcore::sync::MAX_ROWS - 1;
    for background in [false, true] {
        let mut app = bottom_report_app();
        let id = app.wb.pivots[0].id;
        let old_rect = app.wb.pivots[0].rect;
        let before = (
            app.undo.depth(), app.doc_gen, app.wb.dirty, app.wb.styles.len(),
            app.wb.sheet(1).cell_revision(), app.wb.sheet(1).display_style_revision(),
        );
        app.capture_pivot_undo_before();
        app.wb.pivots[0].spec.source.2 = if background { 8_001 } else { 2 };
        assert_eq!(app.recompute_pivot_by_id_checked(id, "capacity", true), background);
        if background {
            assert!(app.pivot_ui.bg_rx.is_some());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while app.pivot_ui.bg_rx.is_some() {
                assert!(std::time::Instant::now() < deadline, "{}", app.status);
                app.poll_pivot_model_bg();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        assert!(app.status.contains("刷新已停止"), "{}", app.status);
        assert!(app.pivot_ui.queued_refreshes.is_empty());
        assert!(app.pivot_ui.ready_bg_writeback.is_none());
        assert_eq!(app.wb.pivots[0].rect, old_rect);
        assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 1, 1));
        assert_eq!(
            (app.undo.depth(), app.doc_gen, app.wb.dirty, app.wb.styles.len(),
             app.wb.sheet(1).cell_revision(), app.wb.sheet(1).display_style_revision()),
            before,
        );
        assert_eq!(app.wb.sheet(1).value(last, 1), Value::Number(100.0));
        let path = env.path(&format!("capacity-{background}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(reopened.pivots[0].rect, old_rect);
        assert_eq!(reopened.sheet(1).value(last, 1), Value::Number(100.0));
        assert_eq!(reopened.sheet(0).value(2, 1), Value::Number(20.0));
    }
}

#[test]
fn pivot_wizard_rejects_existing_formulas_and_overlapping_source() {
    let _env = TestEnv::new("pivot-wizard-overlap");
    let mut app = report_app(false);
    app.sheet_idx = 0;
    app.wb.sheet_mut(0).set(0, 3, formula("=12345+1"));
    // Both a computed report and an empty placeholder need a free destination.
    for (dest, blank) in [("D1", false), ("D1", true), ("A1", true)] {
        app.open_pivot_create_wizard(Some((0, 0, 1, 1)));
        let mut wizard = app.pivot_ui.create_wizard.take().unwrap();
        wizard.dest_new_sheet = false;
        wizard.dest_cell_text = dest.into();
        if blank {
            wizard.selected_preset = None;
        } else {
            wizard.selected_preset = Some(0);
        }
        app.create_pivot_from_wizard(wizard);
        assert!(app.status.contains("覆盖"), "{}", app.status);
        assert_eq!(app.wb.pivots.len(), 1);
        assert_eq!(app.wb.sheet(0).formula_of(0, 3), Some("=12345+1"));
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(100.));
    }
}

#[test]
fn parked_refresh_remote_model_supersedes_local_output_without_losing_save() {
    let env = TestEnv::new("pivot-parked-remote");
    let mut app = report_app(false);
    app.wb.path = Some(env.path("pending.xlsx"));
    let mut remote = app.wb.pivots[0].clone();
    remote.options.grand_total_caption = Some("Remote".into());
    let patch = sheetcore::pivot_sync::PivotSyncPatch {
        label: "设置透视表".into(),
        pivots: vec![sheetcore::pivot_sync::PortablePivotModel::from_model(&remote, &app.wb)],
        ..Default::default()
    };
    let (_worker, rx) = std::sync::mpsc::channel();
    app.pivot_ui.bg_rx = Some(rx);
    app.save(false);
    let uid = app.doc_uid;
    app.new_document();
    let (_foreground, front_rx) = std::sync::mpsc::channel();
    app.pivot_ui.bg_rx = Some(front_rx);
    app.with_parked_doc_shielded(0, |background| {
        background.apply_committed_pivot_sync(2, 3, 4, 5, std::sync::Arc::new(patch));
        assert_eq!(background.wb.pivots[0].options.grand_total_caption.as_deref(), Some("Remote"));
        let job = background.doc.calc.parked_pivot.as_ref().unwrap();
        assert!(job.running.is_none() && job.queue.is_empty());
        assert_eq!(job.save.as_ref().map(|s| s.0), Some(uid));
    }).unwrap();
    assert!(app.pivot_ui.bg_rx.is_some());
    assert!(app.wb.pivots.is_empty());
}

#[test]
fn parked_refresh_resumes_save_deferred_by_formulas() {
    let env = TestEnv::new("parked-save-recalc");
    let ctx = egui::Context::default();
    let mut app = report_app(false);
    let path = env.path("deferred.xlsx");
    app.wb.path = Some(path.clone());
    app.app.autosave = false;
    app.tasks.needs_full = true;
    let (_inflight, rx) = std::sync::mpsc::channel();
    app.doc.calc.bg_recalc_rx = Some(rx);
    app.save(false);
    assert!(app.tasks.save_after_recalc);
    app.new_document();
    let front = app.doc_uid;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
    while app.has_pending_save() {
        app.poll_parked_pivot_refreshes(&ctx);
        app.poll_save();
        assert!(std::time::Instant::now() < deadline, "background Ctrl+S did not finish");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(app.doc_uid, front);
    assert!(app.wb.path.is_none());
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(1).value(2, 1), Value::Number(100.));
}

#[test]
fn parked_refresh_switches_before_completion_and_saves_only_the_original_report() {
    use std::time::{Duration, Instant};
    let env = TestEnv::new("pivot-switch-save");
    let path = env.path("parked.xlsx");
    let ctx = egui::Context::default();
    let mut app = report_app(false);
    app.wb.path = Some(path.clone());
    app.wb.sheet_mut(0).set(1, 1, number(185.));
    let model = app.wb.pivots[0].clone();
    let result = BgModelPivotDone {
        doc_uid: app.doc_uid,
        coord_epoch: app.wb.coord_epoch(),
        source_id: app.wb.sheets[0].identity,
        target_id: app.wb.sheets[1].identity,
        pivot_id: model.id,
        source_rev: app.wb.sheet(0).cell_revision(),
        source_rect: model.spec.source,
        source: PivotSourceGuard::capture(
            app.wb.sheet(0), &app.wb.pivots[0], app.wb.date_system, &app.wb.styles,
        ),
        computed: compute_table(app.wb.sheet(0), &model),
        label: "refresh".into(),
        record_undo: true,
        top_undo_id: app.undo.top_undo_id(),
        doc_rev_len: app.doc.audit.rev.len(),
        prepared: None,
    };
    let before = app.undo.depth().0;
    let (tx, rx) = std::sync::mpsc::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        wait.recv_timeout(Duration::from_secs(5)).expect("tab switch waited for pivot");
        tx.send(result).unwrap();
    });
    app.pivot_ui.bg_rx = Some(rx);
    app.save(false);
    assert!(app.pivot_ui.save_after_refresh.is_some());
    app.new_document();
    let front = app.doc_uid;
    assert_eq!(app.workspace.active_tab, 1);
    assert!(app.pivot_ui.bg_rx.is_none());
    assert!(crate::doc_io::save::has_pending_save(&*app));
    app.poll_parked_pivot_refreshes(&ctx);
    assert!(!path.exists());
    release.send(()).unwrap();
    worker.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while crate::doc_io::save::has_pending_save(&*app) {
        app.poll_parked_pivot_refreshes(&ctx);
        app.poll_save();
        assert!(Instant::now() < deadline, "save did not complete");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(app.doc_uid, front);
    assert!(app.wb.pivots.is_empty());
    assert!(app.wb.path.is_none());
    let saved = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(saved.sheet(1).value(2, 1), Value::Number(185.));
    app.switch_tab(0);
    assert_eq!(app.undo.depth().0, before + 1);
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(185.));
    app.ribbon_action("Undo", &ctx);
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(100.));
}

#[test]
fn pivot_refresh_recomputes_stale_background_geometry_and_source_values() {
    let _env = TestEnv::new("pivot-late-result");
    for change_anchor in [false, true] {
        let mut app = report_app(false);
        app.wb.sheet_mut(0).set(2, 0, text("South"));
        app.wb.sheet_mut(0).set(2, 1, number(50.));
        let mut snapshot = app.wb.pivots[0].clone();
        snapshot.spec.source.2 = 2;
        let result = BgModelPivotDone {
            doc_uid: app.doc_uid,
            coord_epoch: app.wb.coord_epoch(),
            source_id: app.wb.sheets[0].identity,
            target_id: app.wb.sheets[1].identity,
            pivot_id: snapshot.id,
            source_rev: app.wb.sheet(0).cell_revision(),
            source_rect: snapshot.spec.source,
            source: PivotSourceGuard::capture(
                app.wb.sheet(0), &app.wb.pivots[0], app.wb.date_system, &app.wb.styles,
            ),
            computed: compute_table(app.wb.sheet(0), &snapshot),
            label: "refresh".into(),
            record_undo: true,
            top_undo_id: app.undo.top_undo_id(),
            doc_rev_len: app.doc.audit.rev.len(),
            prepared: None,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        app.pivot_ui.bg_rx = Some(rx);
        tx.send(result).unwrap();
        if change_anchor {
            let p = &mut app.wb.pivots[0];
            p.anchor = (5, 2);
            p.rect = (5, 2, 7, 3);
            app.wb.sheet_mut(1).set(8, 3, formula("=12345+1"));
            app.poll_pivot_model_bg();
            assert!(app.status.contains("覆盖"), "{}", app.status);
            assert_eq!(app.wb.sheet(1).formula_of(8, 3), Some("=12345+1"));
        } else {
            app.wb.sheet_mut(0).set(2, 1, number(80.));
            app.poll_pivot_model_bg();
            assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(180.));
        }
    }
}

#[test]
fn pivot_refresh_resolves_new_item_outside_previously_watched_output() {
    let _env = TestEnv::new("pivot-refresh-new-item");
    let mut app = report_app(false);
    app.wb.pivots[0].options.row_grand_totals = false;
    app.refresh_pivots_modern(false);
    app.wb.sheet_mut(1).set(
        0,
        4,
        formula(r#"=GETPIVOTDATA("Amount",$A$1,"Region","South")"#),
    );
    app.recalc_all_and_deps_adaptive();
    app.fast_recalc_cells(&[(1, 0, 4)]);
    assert_eq!(
        app.wb.sheet(1).value(0, 4),
        Value::Error(sheetcore::formula::ErrKind::Ref)
    );
    app.wb.sheet_mut(0).set(2, 0, text("South"));
    app.wb.sheet_mut(0).set(2, 1, number(50.));
    app.refresh_pivots_modern(false);
    assert_eq!(app.wb.sheet(1).value(0, 4), Value::Number(50.));
}

fn two_reports_with_pending_source_growth(auto: bool) -> Box<SheetApp> {
    let mut app = report_app(auto);
    let mut second = app.wb.pivots[0].clone();
    second.id = next_pivot_id();
    second.name = "Department".into();
    second.anchor = (0, 3);
    second.rect = (0, 3, 0, 3);
    let id = second.id;
    app.wb.pivots.push(second);
    app.recompute_pivot_by_id(id, "initialize", false);
    for row in 2..=8001 {
        app.wb.sheet_mut(0).set(row, 0, text("North"));
        app.wb.sheet_mut(0).set(row, 1, number(1.));
    }
    app.wb.sheet_mut(0).set(1, 1, number(300.));
    app
}

#[test]
fn pivot_single_bg_refresh_undo_preserves_sibling_changes_and_deletion() {
    let _env = TestEnv::new("pivot-bg-independent-history");
    let ctx = egui::Context::default();
    for delete in [false, true] {
        let mut app = two_reports_with_pending_source_growth(true);
        let second = app.wb.pivots[1].id;
        let depth = app.undo.depth().0;
        app.sel = (1, 0);
        app.sel_end = app.sel;
        assert!(app.run_pivot_command("PivotRefresh"));
        assert!(app.pivot_ui.bg_rx.is_some());
        // Commit an independent action before consuming the result from the worker.
        app.sel = (1, 3);
        app.sel_end = app.sel;
        assert!(app.run_pivot_command(if delete { "PivotDelete" } else { "PivotToggleAutoRefresh" }));
        assert_eq!(app.undo.depth().0, depth + 1);
        app.finish_pivot_refreshes_before_park();
        assert_eq!(app.undo.depth().0, depth + 2);
        for (action, amount, sibling_changed) in [
            ("", 8300., true),
            ("Undo", 100., true),
            ("Undo", 100., false),
            ("Redo", 100., true),
            ("Redo", 8300., true),
        ] {
            if !action.is_empty() {
                app.ribbon_action(action, &ctx);
            }
            assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(amount));
            let sibling = app.wb.pivots.iter().find(|p| p.id == second);
            if delete && sibling_changed {
                assert!(sibling.is_none(), "{action} restored a deleted report");
                assert_eq!(app.wb.sheet(1).value(2, 4), Value::Empty);
            } else {
                assert_eq!(sibling.unwrap().options.auto_refresh, !sibling_changed, "{action}");
                assert_eq!(app.wb.sheet(1).value(2, 4), Value::Number(100.));
            }
        }
    }
}

#[test]
fn pivot_bg_refresh_undo_includes_shared_slicer_connections() {
    let _env = TestEnv::new("pivot-bg-linked-history");
    for already_running in [false, true] {
        let mut app = two_reports_with_pending_source_growth(false);
        let (host, other) = (app.wb.pivots[0].id, app.wb.pivots[1].id);
        let sid = next_pivot_id();
        app.wb.pivots[0].options.slicers.push(PivotSlicerSpec {
            id: sid,
            col: 0,
            title: "Region".into(),
            ..Default::default()
        });
        if already_running {
            app.recompute_pivot_by_id(other, "刷新数据透视表", true);
            assert!(app.pivot_ui.bg_rx.is_some());
        }
        // The connection changes both models, although only the linked report is recomputed.
        app.apply_pivot_report_connections(host, sid, &[host, other]);
        assert!(app.pivot_ui.bg_rx.is_some());
        app.finish_pivot_refreshes_before_park();
        assert_eq!(app.undo.depth(), (1, 0));
        let cache = app.wb.pivots[0].imported_cache.clone();
        assert!(cache.is_some());
        assert_eq!(app.wb.pivots[1].imported_cache, cache);
        assert_eq!(app.wb.pivots[1].options.slicers.len(), 1);
        assert!(app.apply_undo(false));
        assert!(app.wb.pivots[0].imported_cache.is_none());
        assert!(app.wb.pivots[0].options.slicers[0].cache_name.is_empty());
        assert!(app.wb.pivots[1].imported_cache.is_none());
        assert!(app.wb.pivots[1].options.slicers.is_empty());
        assert_eq!(app.wb.sheet(1).value(2, 4), Value::Number(100.));
        assert!(app.apply_undo(true));
        assert_eq!(app.wb.pivots[0].imported_cache, cache);
        assert_eq!(app.wb.pivots[1].imported_cache, cache);
        assert_eq!(app.wb.pivots[1].options.slicers.len(), 1);
        assert_eq!(app.wb.sheet(1).value(2, 4), Value::Number(8300.));
    }
}

#[test]
fn pivot_rejected_bg_refresh_restores_linked_models_and_preserves_independent_edit() {
    let _env = TestEnv::new("pivot-bg-rejection");
    let mut app = two_reports_with_pending_source_growth(false);
    let (host, other) = (app.wb.pivots[0].id, app.wb.pivots[1].id);
    let sid = next_pivot_id();
    app.wb.pivots[0].options.slicers.push(PivotSlicerSpec {
        id: sid,
        col: 0,
        title: "Region".into(),
        ..Default::default()
    });
    let before = app.wb.pivots.clone();
    let depth = app.undo.depth();
    app.apply_pivot_report_connections(host, sid, &[host, other]);
    assert!(app.pivot_ui.bg_rx.is_some());
    assert!(app.wb.pivots[0].imported_cache.is_some());
    // Both reports must roll back if output becomes read-only during computation.
    app.wb.sheets[1].set(15, 7, text("保留"));
    app.wb.sheets[1].protection = Some(Default::default());
    app.finish_pivot_refreshes_before_park();
    assert!(app.status.contains("保护"), "{}", app.status);
    assert_eq!(app.undo.depth(), depth);
    assert_eq!(app.wb.sheet(1).value(15, 7), Value::text("保留"));
    assert_eq!(app.wb.sheet(1).value(2, 4), Value::Number(100.));
    assert_eq!(app.wb.pivots, before);
}

#[test]
fn deferred_pivot_save_preserves_next_draft_and_writes_refreshed_results() {
    let env = TestEnv::new("pivot-save-next-draft");
    let mut app = two_reports_with_pending_source_growth(false);
    let path = env.path("reports.xlsx");
    app.wb.path = Some(path.clone());
    app.refresh_pivots_modern(true);
    assert!(app.pivot_ui.bg_rx.is_some());
    app.save(false);
    assert!(app.pivot_ui.save_after_refresh.is_some());
    app.sel = (15, 7);
    app.sel_end = app.sel;
    app.begin_edit(Some("777".into()));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while app.has_pending_save() && std::time::Instant::now() < deadline {
        app.poll_pivot_model_bg();
        app.poll_save();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!app.has_pending_save(), "{}", app.status);
    assert_eq!(app.editing.as_ref().map(|ed| ed.buf.as_str()), Some("777"));
    let saved = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(saved.sheet(1).value(2, 1), Value::Number(8300.));
    assert_eq!(saved.sheet(1).value(2, 4), Value::Number(8300.));
    assert_eq!(saved.sheet(app.sheet_idx).value(15, 7), Value::Empty);
    assert_eq!(app.undo.depth(), (2, 0));
}

#[test]
fn pivot_batch_refresh_all_large_reports_save_and_history() {
    let env = TestEnv::new("large-pivot-batch");
    let ctx = egui::Context::default();
    for auto in [false, true] {
        let mut app = two_reports_with_pending_source_growth(auto);
        let depth = app.undo.depth();
        if auto { app.tick_pivot_auto_refresh(); }
        else { app.refresh_pivots_modern(true); }
        assert!(app.pivot_ui.bg_rx.is_some());
        // Saving immediately must wait for both independent workers to finish.
        app.wb.path = Some(env.path(if auto { "auto.xlsx" } else { "manual.xlsx" }));
        let saved = save_and_reopen(&mut app);
        assert_eq!(saved.sheet(1).value(2, 1), Value::Number(8300.));
        assert_eq!(saved.sheet(1).value(2, 4), Value::Number(8300.));
        assert!(saved.pivots.iter().all(|p| p.spec.source.2 == 8001));
        if auto {
            assert_eq!(app.undo.depth(), depth);
        } else {
            for (action, first, second) in [("Undo", 8300., 100.), ("Undo", 100., 100.),
                ("Redo", 8300., 100.), ("Redo", 8300., 8300.)] {
                app.ribbon_action(action, &ctx);
                assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(first));
                assert_eq!(app.wb.sheet(1).value(2, 4), Value::Number(second));
                assert_eq!(app.wb.pivots[0].spec.source.2, if first == 100. { 1 } else { 8001 });
                assert_eq!(app.wb.pivots[1].spec.source.2, if second == 100. { 1 } else { 8001 });
            }
        }
    }
}

#[test]
fn pivot_custom_sort_preserves_report_amounts_and_drilldown_when_selection_overlaps() {
    let _env = TestEnv::new("pivot-custom-sort-overlap");
    let ctx = egui::Context::default();
    let mut app = report_app(false);
    app.wb.sheet_mut(0).set(2, 0, text("South"));
    app.wb.sheet_mut(0).set(2, 1, number(240.));
    let pivot = &mut app.wb.pivots[0];
    pivot.spec.source.2 = 2;
    let id = pivot.id;
    app.recompute_pivot_by_id(id, "refresh", false);
    let report = app.wb.sheet_mut(1);
    assert!(report.merges.is_empty());
    report.set(0, 2, text("Priority"));
    report.set(1, 2, number(1.));
    report.set(2, 2, number(9.));

    let members = |app: &SheetApp| {
        let report = app.wb.sheet(1);
        [1, 2].map(|row| (report.value(row, 0), report.value(row, 1)))
    };
    let expected = [
        (Value::text("North"), Value::Number(100.)),
        (Value::text("South"), Value::Number(240.)),
    ];
    assert_eq!(members(&app), expected);
    let depth = app.undo.depth();

    // Keep B2:B3, expand C2:C3 into the report, then keep C2:C3 on its own.
    for (col, expand) in [(1, false), (2, true), (2, false)] {
        app.sel = (1, col);
        app.sel_end = (2, col);
        app.status.clear();
        app.ribbon_action("MultiSort", &ctx);
        if let Some(mut warn) = app.dialogs.data.sort_warn_dlg.take() {
            assert_eq!(warn.current_rect, (1, col, 2, col));
            assert!(app.rect_overlaps_any_pivot(1, warn.expanded_rect));
            warn.expand = expand;
            app.apply_sort_warn(warn);
        } else {
            assert_eq!(col, 1, "the adjacent ordinary column must offer the range choice");
        }
        if let Some(mut dlg) = app.dialogs.data.data_dlg.take() {
            assert_eq!(dlg.keys[0].0, col);
            dlg.keys[0].1 = false;
            dlg.header = expand;
            app.run_sort(&dlg);
        }

        assert_eq!(members(&app), expected, "column {col}, expand {expand}");
        assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(340.));
        let priority = [1, 2].map(|row| app.wb.sheet(1).value(row, 2));
        if col == 1 || expand {
            assert_eq!(priority, [Value::Number(1.), Value::Number(9.)]);
            assert_eq!(app.undo.depth(), depth);
            assert!(app.status.contains("透视"), "{}", app.status);
        } else {
            assert_eq!(priority, [Value::Number(9.), Value::Number(1.)]);
            assert_eq!(app.undo.depth(), (depth.0 + 1, 0));
        }
    }

    for (row, (region, amount)) in [1, 2].into_iter().zip(expected) {
        app.sheet_idx = 1;
        let sheets = app.wb.sheets.len();
        assert!(app.try_drill_down_pivot_at(row, 1));
        assert_eq!(app.wb.sheets.len(), sheets + 1);
        let details = app.wb.sheet(app.sheet_idx);
        assert_eq!((details.value(1, 0), details.value(1, 1)), (region, amount));
        assert_eq!(details.value(2, 0), Value::Empty);
    }
}

#[test]
fn pivot_protection_blocks_mutation_paths_and_partial_structural_slices() {
    let _env = TestEnv::new("pivot-batch1-protection-guards");
    let mut app = report_app(false);
    // Move pivot down to row 2 so we can test inserting a row above (allowed) vs slicing middle (blocked).
    let pid = app.wb.pivots[0].id;
    app.wb.pivots[0].anchor = (2, 0);
    app.wb.pivots[0].spec.rows.push(AxisField::plain(0));
    app.wb.pivots[0].spec.rows.truncate(1);
    app.recompute_pivot_by_id(pid, "reanchor", false);
    assert_eq!(app.wb.pivots[0].rect, (2, 0, 4, 1));
    let orig_val = app.wb.sheet(1).value(3, 1);
    assert_eq!(orig_val, Value::Number(100.0));

    // 1. Drag move overlapping pivot is refused
    app.sheet_idx = 1;
    app.sel = (3, 1);
    app.sel_end = (3, 1);
    assert!(!app.move_selection_with_history(0, 3, true));
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(100.0));

    // 2. Drag copy INTO pivot is refused
    app.wb.sheet_mut(1).set(3, 4, number(999.0));
    app.sel = (3, 4);
    app.sel_end = (3, 4);
    app.copy_selection_by(0, -3);
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(100.0));

    // 3. Smart fill / fill_cmd / fill_down overlapping pivot are refused
    app.wb.sheet_mut(1).set(1, 1, number(777.0));
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.smart_fill_to_mode(3, true, crate::fill_seq::FillMode::CopyCells, false);
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(100.0));

    app.sel = (1, 1);
    app.sel_end = (3, 1);
    app.fill_down();
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(100.0));

    app.fill_cmd(true);
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(100.0));

    // 4. Ctrl+Enter bulk fill overlapping pivot is refused
    app.sel = (1, 1);
    app.sel_end = (3, 1);
    app.editing = Some(crate::EditState::new("888".into()));
    assert!(!app.commit_edit_fill_selection());
    app.editing = None;
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(100.0));

    // 5. Partial row/col delete or insert slicing the pivot is refused, while inserting above shifts it cleanly
    app.structural(sheetcore::structural::Structural::DeleteRows { at: 3, n: 1 });
    assert_eq!(app.wb.pivots[0].rect, (2, 0, 4, 1));
    assert!(app.status.contains("透视表"), "{}", app.status);

    app.structural(sheetcore::structural::Structural::InsertRows { at: 3, n: 1 });
    assert_eq!(app.wb.pivots[0].rect, (2, 0, 4, 1));

    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(app.wb.pivots[0].rect, (3, 0, 5, 1));

    // 6. Format Painter copies style onto pivot WITHOUT injecting merges
    app.wb.sheet_mut(1).merge_range(10, 0, 10, 1);
    let yellow = app.wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([255, 255, 0]),
        ..Default::default()
    });
    app.wb.sheet_mut(1).set_style(10, 0, yellow);
    app.sel = (10, 0);
    app.sel_end = (10, 1);
    app.ribbon_action("FormatPainter", &egui::Context::default());
    app.sel = (4, 0);
    app.sel_end = (4, 1);
    app.apply_format_painter();
    assert!(!app.wb.sheet(1).merges.contains(&(4, 0, 4, 1)));
    assert_eq!(app.wb.styles.get(app.wb.sheet(1).style_of(4, 0)).fill, Some([255, 255, 0]));
}

#[test]
fn pivot_chart_compact_layout_unlink_on_delete_cross_sheet_auto_refresh_and_ext_delete() {
    let _env = TestEnv::new("pivot-batch1-chart-autorefresh-ext");
    let mut app = report_app(true);
    // Rename report sheet to contain a space to verify pivot_source quoting
    app.wb.sheets[1].name = "Q1 Report".into();
    // Add a second row field in Compact layout so GroupHeader rows exist
    let src = &mut app.wb.sheets[0];
    src.set(0, 2, text("City"));
    src.set(1, 2, text("Beijing"));
    src.set(2, 0, text("South"));
    src.set(2, 1, number(250.0));
    src.set(2, 2, text("Shanghai"));
    let pid = app.wb.pivots[0].id;
    app.wb.pivots[0].spec.source = (0, 0, 2, 2);
    app.wb.pivots[0].spec.rows = vec![AxisField::plain(0), AxisField::plain(2)];
    app.wb.pivots[0].options.report_layout = ReportLayout::Compact;
    app.wb.pivots[0].ensure_ext_synced();
    app.recompute_pivot_by_id(pid, "compact", false);

    // Create PivotChart from Compact layout
    app.sheet_idx = 1;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    assert!(app.run_pivot_command("PivotChart"));
    assert_eq!(app.wb.sheet(1).charts.len(), 1);
    assert_eq!(app.wb.sheet(1).charts[0].pivot_source, "'[]Q1 Report'!Sales");

    // Delete pivot unlinks chart.pivot_source; Undo restores it
    app.delete_pivot_by_id(pid);
    assert!(app.wb.pivots.is_empty());
    assert!(app.wb.sheet(1).charts[0].pivot_source.is_empty());
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.pivots.len(), 1);
    assert_eq!(app.wb.sheet(1).charts[0].pivot_source, "'[]Q1 Report'!Sales");

    // Cross-sheet auto_refresh: edit Data sheet while sheet_idx == 0 (NOT viewing Report sheet!)
    app.sheet_idx = 0;
    app.wb.sheet_mut(0).set(1, 1, number(500.0));
    app.tick_pivot_auto_refresh();
    let p_rect = app.wb.pivots[0].rect;
    assert_eq!(app.wb.sheet(1).value(p_rect.2, p_rect.3), Value::Number(750.0));

    // Toggle row/col headers via ribbon command
    app.sheet_idx = 1;
    app.sel = (0, 0);
    assert!(app.wb.pivots[0].options.show_col_headers);
    assert!(app.run_pivot_command("PivotShowColHeaders"));
    assert!(!app.wb.pivots[0].options.show_col_headers);
    assert!(app.run_pivot_command("PivotShowRowHeaders"));
    assert!(!app.wb.pivots[0].options.show_row_headers);

    // External pivot FieldList toggle & PivotDelete
    let report_id = app.wb.sheet(1).identity;
    app.wb.sheet_mut(1).set(20, 0, text("ExtPivotHeader"));
    app.wb.external_pivots.push(
        sheetcore::pivot_parse::external::ExternalPivot::stub_for_test(
            report_id,
            "ExtSales".into(),
            "xl/pivotTables/pivotTable9.xml".into(),
            (20, 0, 22, 2),
        ),
    );
    app.clear_canvas_focus();
    app.sel = (20, 0);
    app.sel_end = (20, 0);
    app.sync_pivot_sidebar_selection();
    assert!(app.is_external_pivot_sidebar_open());
    assert!(app.run_pivot_command("PivotFieldList"));
    assert!(!app.is_external_pivot_sidebar_open());
    assert!(app.run_pivot_command("PivotDelete"));
    assert!(app.wb.external_pivots.is_empty());
    assert_eq!(app.wb.sheet(1).value(20, 0), Value::Empty);
    assert!(app.wb.pivots_removed_parts.iter().any(|p| p == "xl/pivotTables/pivotTable9.xml"));
}

#[test]
fn pivot_wps_role_ctx_menus_values_virtual_drag_and_manual_grouping() {
    let _env = TestEnv::new("pivot-batch2-roles-virtual-group");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].name = "Data".into();
    let rows_data = [
        ["Region", "City", "Sales", "Qty"],
        ["East", "SH", "100", "2"],
        ["North", "BJ", "200", "5"],
        ["West", "CD", "150", "3"],
    ];
    for (r, row) in rows_data.iter().enumerate() {
        for (c, v) in row.iter().enumerate() {
            let cell = v.parse::<f64>().map(number).unwrap_or_else(|_| text(v));
            app.wb.sheet_mut(0).set(r as u32, c as u32, cell);
        }
    }
    app.wb.sheets.push(Sheet::new("Report"));
    let mut model = PivotTableModel::new(
        "Sales".into(),
        "Data".into(),
        Some(app.wb.sheet(0).identity),
        1,
        (0, 0),
        PivotSpec2 {
            source: (0, 0, 3, 3),
            rows: vec![AxisField::plain(0)],
            cols: vec![],
            values: vec![
                ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
                ValueField { col: 3, agg: Agg::Count, label: None, show_as: ShowAs::Normal, base: None },
            ],
            filters: vec![],
            layout: PivotLayout::default(),
        },
    );
    model.options.report_layout = ReportLayout::Tabular;
    model.ensure_ext_synced();
    let pid = model.id;
    app.wb.pivots.push(model);
    app.sheet_idx = 1;
    assert!(app.recompute_pivot_by_id_checked(pid, "init", false));

    // 1) Drag Σ 值 virtual chip to Row zone via apply_field_drop
    let mut edited = app.wb.pivots[0].clone();
    let payload = super::PivotDragPayload {
        source: super::PivotDragSource::ValuesVirtual,
        col: u32::MAX,
        label: "Σ 值".into(),
    };
    let changed = super::fields::apply_field_drop(
        &mut edited,
        &payload,
        super::PivotZone::Row,
        Some(1),
        app.wb.sheet(0),
        &app.wb.styles,
    );
    assert!(changed);
    assert_eq!(edited.options.values_axis, sheetcore::pivot_engine::ValuesAxis::Row);
    app.wb.pivots[0] = edited;
    assert!(app.recompute_pivot_by_id_checked(pid, "move-values-to-rows", true));
    assert_eq!(app.wb.pivots[0].last_meta.row_label_cols, 2);

    // 2) Role-differentiated context menu on ValueCell vs RowLabel vs GrandTotal
    // Row 1 is East / Sum(Sales), col 2 is value cell
    app.sel = (1, 2);
    app.sel_end = (1, 2);
    let val_rows = app.cell_ctx_menu_rows();
    assert!(val_rows.iter().any(|r| r.label == "值汇总方式" && r.children.iter().any(|k| k.act == Some(crate::CtxAct::PivotAgg(Agg::Sum)) && k.checked)));
    assert!(val_rows.iter().any(|r| r.label == "值显示方式" && r.children.len() == sheetcore::pivot_multi::ShowAs::ALL.len()));
    assert!(val_rows.iter().any(|r| r.label == "查看明细（下钻）"));
    assert!(!val_rows.iter().any(|r| r.label.starts_with("分类汇总")));

    // Row 1, col 0 is RowLabel ("East")
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    let lbl_rows = app.cell_ctx_menu_rows();
    assert!(lbl_rows.iter().any(|r| r.label.contains("分类汇总") && r.checked));
    assert!(lbl_rows.iter().any(|r| r.label.contains("删除“Region”")));
    assert!(lbl_rows.iter().any(|r| r.label == "移动"));
    assert!(lbl_rows.iter().any(|r| r.label == "创建组…"));

    // GrandTotal row
    let gt_r = app.wb.pivots[0].rect.2;
    app.sel = (gt_r, 0);
    app.sel_end = (gt_r, 0);
    let gt_rows = app.cell_ctx_menu_rows();
    assert!(gt_rows.iter().any(|r| r.label == "删除总计"));

    // 3) Manual item move ("North" -> move to top)
    // Switch back to Col values for simpler 1-row-per-region coordinates
    app.wb.pivots[0].options.values_axis = sheetcore::pivot_engine::ValuesAxis::Col;
    assert!(app.recompute_pivot_by_id_checked(pid, "values-back-to-col", false));
    // Rows: 1=East, 2=North, 3=West
    app.sel = (2, 0);
    app.sel_end = (2, 0);
    app.pivot_move_selected_item(-2);
    assert_eq!(app.wb.pivots[0].options.row_ext[0].sort, sheetcore::pivot_engine::FieldSortMode::Manual);
    assert_eq!(app.wb.sheet(1).value(1, 0), Value::text("North"));

    // 4) Manual selection grouping on rows 1..=2 ("North" & "East") -> "数据分组1", then Ungroup
    app.sel = (1, 0);
    app.sel_end = (2, 0);
    assert!(app.run_pivot_command("PivotGroupSelection"));
    assert!(matches!(app.wb.pivots[0].spec.rows[0].group, sheetcore::pivot::GroupBy::Manual(_)));
    let grp_row = (1..=3)
        .find(|&r| app.wb.sheet(1).value(r, 0) == Value::text("数据分组1"))
        .expect("grouped label row should exist");
    assert_eq!(app.wb.sheet(1).value(grp_row, 1), Value::Number(300.0));
    app.sel = (grp_row, 0);
    app.sel_end = (grp_row, 0);
    assert!(app.run_pivot_command("PivotUngroup"));
    assert_eq!(app.wb.pivots[0].spec.rows[0].group, sheetcore::pivot::GroupBy::None);
}

#[test]
fn pivot_direct_grid_double_click_collapse_getpivotdata_inline_rename_and_preserve_fmt() {
    let _env = TestEnv::new("pivot-batch2-direct-grid");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].name = "Data".into();
    let rows_data = [
        ["Region", "City", "Sales"],
        ["East", "HZ", "40"],
        ["East", "SH", "60"],
        ["West", "CD", "80"],
    ];
    for (r, row) in rows_data.iter().enumerate() {
        for (c, v) in row.iter().enumerate() {
            let cell = v.parse::<f64>().map(number).unwrap_or_else(|_| text(v));
            app.wb.sheet_mut(0).set(r as u32, c as u32, cell);
        }
    }
    app.wb.sheets.push(Sheet::new("Report"));
    let mut model = PivotTableModel::new(
        "Sales".into(),
        "Data".into(),
        Some(app.wb.sheet(0).identity),
        1,
        (0, 0),
        PivotSpec2 {
            source: (0, 0, 3, 2),
            rows: vec![AxisField::plain(0), AxisField::plain(1)],
            cols: vec![],
            values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
            filters: vec![],
            layout: PivotLayout::default(),
        },
    );
    model.options.report_layout = ReportLayout::Tabular;
    model.ensure_ext_synced();
    let pid = model.id;
    app.wb.pivots.push(model);
    app.sheet_idx = 1;
    assert!(app.recompute_pivot_by_id_checked(pid, "init", false));
    let rows_before_collapse = app.wb.pivots[0].rect.2;

    // 1) Double-click outer row label ("East" at (1, 0)) toggles collapse & expand
    assert!(app.try_toggle_pivot_label_collapse_at(1, 0));
    assert!(app.wb.pivots[0].rect.2 < rows_before_collapse, "collapsing East must shrink report height");
    assert!(app.try_toggle_pivot_label_collapse_at(1, 0));
    assert_eq!(app.wb.pivots[0].rect.2, rows_before_collapse, "double-clicking again must re-expand");

    // 2) Auto-generate GETPIVOTDATA on formula pick, toggleable via PivotToggleGenerateGetPivotData
    app.sel = (0, 6);
    app.sel_end = (0, 6);
    app.begin_edit(Some("=".into()));
    let picked = app.insert_pick_reference(1, 2);
    assert!(picked.starts_with("GETPIVOTDATA("), "expected GETPIVOTDATA, got {picked}");
    app.commit_edit(None);
    assert_eq!(app.wb.sheet(1).value(0, 6), Value::Number(40.0));

    app.sel = (0, 0);
    app.sel_end = (0, 0);
    assert!(app.run_pivot_command("PivotToggleGenerateGetPivotData"));
    assert!(!app.app.prefs.generate_getpivotdata);
    app.sel = (1, 6);
    app.sel_end = (1, 6);
    app.begin_edit(Some("=".into()));
    let plain_pick = app.insert_pick_reference(1, 2);
    assert_eq!(plain_pick, "C2");
    app.commit_edit(None);

    // 3) Inline rename: field header, item label, value caption, grand total — while data cells remain protected
    app.sel = (1, 2);
    app.sel_end = (1, 2);
    app.begin_edit(None);
    assert!(app.editing.is_none(), "data value cell must reject direct editing");

    // Rename Region header at (0, 0) -> "大区"
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit(Some("大区".into()));
    assert!(app.editing.is_some());
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::text("大区"));

    // Rename "East" item label at (1, 0) -> "华东"
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.begin_edit(Some("华东".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(1).value(1, 0), Value::text("华东"));

    // 4) Alt+Down on header filter button cell opens grid filter popup
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    assert!(app.try_open_pivot_filter_at_sel());
    assert!(app.pivot_ui.grid_filter.is_some());
    app.pivot_ui.grid_filter = None;

    // 5) Preserve cell formatting across sort refresh
    let mut custom = app.wb.styles.get(app.wb.sheet(1).style_of(1, 2)).clone();
    custom.fill = Some([255, 220, 180]);
    let custom_sid = app.wb.styles.intern(custom);
    app.wb.sheet_mut(1).set_style(1, 2, custom_sid);
    // Reverse outer Region sort so East (HZ/SH) moves down and West moves to row 1
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.pivot_quick_sort(sheetcore::pivot_engine::FieldSortMode::PinyinDesc);
    // Row 1 is now West (CD) — must NOT have custom orange fill; East/HZ moved down — MUST keep fill!
    assert_ne!(app.wb.styles.get(app.wb.sheet(1).style_of(1, 2)).fill, Some([255, 220, 180]));
    let hz_row = (1..=app.wb.pivots[0].rect.2)
        .find(|&r| app.wb.sheet(1).value(r, 1) == Value::text("HZ"))
        .expect("HZ row present");
    assert_eq!(app.wb.styles.get(app.wb.sheet(1).style_of(hz_row, 2)).fill, Some([255, 220, 180]));
}

#[test]
fn pivot_batch3_calc_suite_list_formulas_multi_subtotals_drill_guard_and_styles() {
    let _env = TestEnv::new("pivot-batch3-calc-subtotals-styles");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let src = app.wb.sheet_mut(0);
    src.name = "Sales".into();
    for (r, row) in [
        [Value::text("Region"), Value::text("City"), Value::text("Rev"), Value::text("Cost")],
        [Value::text("East"), Value::text("SH"), Value::Number(100.0), Value::Number(60.0)],
        [Value::text("East"), Value::text("HZ"), Value::Number(200.0), Value::Number(140.0)],
        [Value::text("West"), Value::text("CD"), Value::Number(50.0), Value::Number(30.0)],
    ]
    .into_iter()
    .enumerate()
    {
        for (c, v) in row.into_iter().enumerate() {
            src.set(r as u32, c as u32, Cell { value: v, formula: None });
        }
    }
    app.wb.sheets.push(Sheet::new("Report"));
    let mut model = PivotTableModel::new(
        "P1".into(),
        "Sales".into(),
        Some(app.wb.sheet(0).identity),
        1,
        (0, 0),
        PivotSpec2 {
            source: (0, 0, 3, 3),
            rows: vec![AxisField::plain(0), AxisField::plain(1)],
            cols: vec![],
            values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
            filters: vec![],
            layout: PivotLayout::default(),
        },
    );
    model.options.report_layout = ReportLayout::Tabular;
    model.options.calc_fields = vec![("Tier".into(), "=IF(Rev>150, 2, 1)".into())];
    model.options.calc_items = vec![("AllRegions".into(), "East + West".into())];
    model.options.solve_order = vec![("AllRegions".into(), 1)];
    model.ensure_ext_synced();
    model.options.row_ext[0].set_subtotal_mode(SubtotalMode::Custom(vec![Agg::Sum, Agg::Avg]));
    let pid = model.id;
    app.wb.pivots.push(model);
    app.sheet_idx = 1;
    assert!(app.recompute_pivot_by_id_checked(pid, "init", false));

    // 1) Multi-function subtotals (Sum + Average) emitted for East
    let sub_labels: Vec<String> = (0..=app.wb.pivots[0].rect.2)
        .filter_map(|r| match app.wb.sheet(1).value(r, 0) {
            Value::Text(s) if s.contains("East") => Some(s.to_string()),
            _ => None,
        })
        .collect();
    assert!(sub_labels.iter().any(|s| s.contains("求和")), "expected Sum subtotal in {sub_labels:?}");
    assert!(sub_labels.iter().any(|s| s.contains("平均值")), "expected Average subtotal in {sub_labels:?}");

    // 2) Command wiring: PivotCalcField / PivotCalcItem / PivotSolveOrder / PivotListFormulas
    app.sel = (1, 2);
    app.sel_end = (1, 2);
    assert!(app.run_pivot_command("PivotCalcField"));
    assert!(app.pivot_ui.calc_field_dialog.is_some());
    app.pivot_ui.calc_field_dialog = None;

    assert!(app.run_pivot_command("PivotCalcItem"));
    assert!(app.pivot_ui.calc_item_dialog.is_some());
    app.pivot_ui.calc_item_dialog = None;

    assert!(app.run_pivot_command("PivotSolveOrder"));
    assert!(app.pivot_ui.solve_order_dialog.is_some());
    app.pivot_ui.solve_order_dialog = None;

    let sheets_before = app.wb.sheets.len();
    assert!(app.run_pivot_command("PivotListFormulas"));
    assert_eq!(app.wb.sheets.len(), sheets_before + 1);
    let formula_sh = app.wb.sheet(app.sheet_idx);
    assert!(formula_sh.name.starts_with("透视公式"));
    let mut found_cf = false;
    let mut found_ci = false;
    for r in 0..20 {
        for c in 0..4 {
            if let Value::Text(t) = formula_sh.value(r, c) {
                if t.as_ref() == "Tier" { found_cf = true; }
                if t.as_ref() == "AllRegions" { found_ci = true; }
            }
        }
    }
    assert!(found_cf && found_ci, "List Formulas sheet must list both calc field & calc item");
    // Undo cleanly removes the inserted 透视公式 sheet
    app.do_undo(false);
    assert_eq!(app.wb.sheets.len(), sheets_before);

    // 3) enable_drill = false blocks double-click drill-down
    app.sheet_idx = 1;
    app.wb.pivots[0].options.enable_drill = false;
    let sheets_before_drill = app.wb.sheets.len();
    assert!(app.try_drill_down_pivot_at(1, 2));
    assert_eq!(app.wb.sheets.len(), sheets_before_drill, "drill-down must be blocked when enable_drill=false");

    // 4) 21-preset OOXML PivotStyle Gallery command + ClearStyle
    app.sel = (1, 2);
    app.sel_end = (1, 2);
    assert!(app.run_pivot_command("PivotApplyStyle:PivotStyleDark2"));
    assert_eq!(app.wb.pivots[0].options.style_name.as_deref(), Some("PivotStyleDark2"));
    assert!(app.run_pivot_command("PivotClearStyle"));
    assert_eq!(app.wb.pivots[0].options.style_name.as_deref(), Some(""));
    assert_eq!(app.wb.pivots[0].options.style_theme, PivotStyleTheme::Minimal);

    // 5) Standard Insert Chart wizard auto-binds PivotChart when cursor is inside a PivotTable
    app.open_chart_create_wizard(None);
    let wiz = app.chart_studio.wizard.take().expect("chart wizard should open inside pivot");
    assert!(wiz.pivot_source.ends_with("!P1"), "expected linked pivot_source, got {:?}", wiz.pivot_source);
    assert_eq!(wiz.preview_chart.pivot_source, wiz.pivot_source);
}

#[test]
fn pivot_batch3_non_intrusive_slicer_report_connections_select_regions_and_grid_filter() {
    let _env = TestEnv::new("pivot-batch3-slicer-connections-select");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let src = app.wb.sheet_mut(0);
    src.name = "Data".into();
    for (r, row) in [
        [Value::text("Region"), Value::text("Item"), Value::text("Sales"), Value::text("Qty")],
        [Value::text("East"), Value::text("Pen"), Value::Number(100.0), Value::Number(10.0)],
        [Value::text("West"), Value::text("Book"), Value::Number(200.0), Value::Number(2.0)],
    ]
    .into_iter()
    .enumerate()
    {
        for (c, v) in row.into_iter().enumerate() {
            src.set(r as u32, c as u32, Cell { value: v, formula: None });
        }
    }
    app.wb.sheets.push(Sheet::new("Dash"));
    let src_id = app.wb.sheet(0).identity;
    let make_pivot = |name: &str, anchor: (u32, u32)| -> PivotTableModel {
        let mut m = PivotTableModel::new(
            name.into(),
            "Data".into(),
            Some(src_id),
            1,
            anchor,
            PivotSpec2 {
                source: (0, 0, 2, 3),
                rows: vec![AxisField::plain(0)],
                cols: vec![],
                values: vec![
                    ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
                    ValueField { col: 3, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
                ],
                filters: vec![],
                layout: PivotLayout::default(),
            },
        );
        m.options.report_layout = ReportLayout::Tabular;
        m.ensure_ext_synced();
        m
    };
    let mut p1 = make_pivot("P1", (0, 0));
    let sid = next_pivot_id();
    p1.options.slicers.push(PivotSlicerSpec {
        id: sid,
        col: 0,
        title: "Region".into(),
        ..Default::default()
    });
    let p2 = make_pivot("P2", (0, 5));
    let (pid1, pid2) = (p1.id, p2.id);
    app.wb.pivots.push(p1);
    app.wb.pivots.push(p2);
    app.sheet_idx = 1;
    assert!(app.recompute_pivot_by_id_checked(pid1, "init1", false));
    assert!(app.recompute_pivot_by_id_checked(pid2, "init2", false));

    // 1) Report Connections links slicer from P1 to P2 and shares cache_name + imported_cache
    app.apply_pivot_report_connections(pid1, sid, &[pid1, pid2]);
    assert_eq!(app.wb.pivots[1].options.slicers.len(), 1);
    assert!(!app.wb.pivots[0].options.slicers[0].cache_name.is_empty());
    assert_eq!(
        app.wb.pivots[0].options.slicers[0].cache_name,
        app.wb.pivots[1].options.slicers[0].cache_name
    );
    assert_eq!(app.wb.pivots[0].imported_cache, app.wb.pivots[1].imported_cache);

    // 2) Non-intrusive slicer filter filters BOTH pivots without injecting Page Filter rows!
    for idx in 0..2 {
        slicer_ui::set_slicer_keep_non_intrusive(&mut app.wb.pivots[idx], 0, vec!["East".into()]);
    }
    assert!(app.recompute_pivot_by_id_checked(pid1, "slice1", false));
    assert!(app.recompute_pivot_by_id_checked(pid2, "slice2", false));
    for idx in 0..2 {
        assert!(app.wb.pivots[idx].spec.filters.is_empty(), "slicer must NOT inject Page Filter field");
        assert_eq!(app.wb.pivots[idx].last_meta.page_filter_rows, 0);
        assert_eq!(app.wb.pivots[idx].last_meta.matched_row_count, 1);
    }

    // 3) PivotClearFilters clears non-intrusive slicer_filters too
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    assert!(app.run_pivot_command("PivotClearFilters"));
    assert!(app.wb.pivots[0].options.slicer_filters.is_empty());
    assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 2);

    // 4) Select Labels / Select Values / Select Labels & Data
    assert!(app.run_pivot_command("PivotSelectLabels"));
    assert_eq!(app.sel.1, 0);
    assert_eq!(app.sel_end.1, 0);
    assert!(app.run_pivot_command("PivotSelectValues"));
    assert_eq!(app.sel.1, 1);
    assert_eq!(app.sel_end.1, app.wb.pivots[0].rect.3);

    // 5) Grid filter decoupled sort_value_idx vs filter_value_idx & clear_field_filter
    app.open_pivot_grid_filter(pid1, PivotFilterTarget::RowField(0), Pos2::ZERO);
    let mut gf = app.pivot_ui.grid_filter.take().unwrap();
    let f = &mut gf.fields[0];
    f.sort_value_idx = 0;
    f.filter_value_idx = 1;
    f.sort = FieldSortMode::ValueDesc(f.sort_value_idx);
    f.top_n = Some(TopNFilter::items(TopNKind::Top, 1, f.filter_value_idx));
    assert!(f.has_active_filter());
    let s = f.settings();
    assert_eq!(s.sort, FieldSortMode::ValueDesc(0));
    assert_eq!(s.top_n.unwrap().value_idx, 1);
    f.clear_field_filter();
    assert!(!f.has_active_filter());
}

#[test]
fn pivot_operations_have_zero_collab_restrictions_across_all_session_modes() {
    use sheetcore::pivot_sync::pivots_digest;
    use sheetcore::sync::{Cursor, Peer};
    use std::time::{Duration, Instant};

    #[track_caller]
    fn poll_room_until(
        app: &mut SheetApp,
        mut other: Option<&mut SheetApp>,
        ready: impl Fn(&SheetApp, Option<&SheetApp>) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            app.poll_net();
            if let Some(peer) = other.as_deref_mut() {
                peer.poll_net();
            }
            if ready(app, other.as_deref()) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "pivot room timed out: app={}, peer={:?}",
                app.status,
                other.as_deref().map(|peer| peer.status.as_str())
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    let _env = TestEnv::new("pivot-zero-collab-restrictions");

    enum Mode {
        SoloHost,
        MultiHost,
        CollabGuest,
        OfflineRoomLost,
        OfflineRoomLostNoNet,
    }

    for mode in [
        Mode::SoloHost,
        Mode::MultiHost,
        Mode::CollabGuest,
        Mode::OfflineRoomLost,
        Mode::OfflineRoomLostNoNet,
    ] {
        let mut app = report_app(false);
        // Add a second row so drill-down, filter pages, calc fields, and slicers have rich data.
        let src = app.wb.sheet_mut(0);
        src.set(2, 0, text("South"));
        src.set(2, 1, number(250.0));
        app.wb.pivots[0].spec.source = (0, 0, 2, 1);
        app.wb.pivots[0].spec.filters = vec![FilterField { col: 0, keep: Vec::new() }];
        app.wb.pivots[0].options.calc_fields = vec![("Double".into(), "Amount * 2".into())];
        let pid0 = app.wb.pivots[0].id;
        assert!(app.recompute_pivot_by_id_checked(pid0, "seed", false));

        let mut other = None;
        match mode {
            Mode::SoloHost | Mode::MultiHost | Mode::CollabGuest | Mode::OfflineRoomLost => {
                let (host_net, port) = crate::net::host_for_test(1, "Host", "pivot.xlsx", "pw");
                let mut peer = Peer::new(1);
                peer.seed_workbook(&app.wb);
                host_net.seed_snapshot(&peer, &app.wb, Cursor {
                    site: 1, name: "Host".into(), color: 1, sheet: 0,
                    row: 0, col: 0, end_row: None, end_col: None,
                });
                app.doc.collab.peer = Some(peer);
                app.undo.set_site(1);
                app.net = Some(host_net);
                app.poll_net();
                if !matches!(mode, Mode::SoloHost) {
                    let mut guest = SheetApp::new_with_context(&egui::Context::default(), None);
                    guest.workspace.show_start = false;
                    guest.workspace.has_open_workbook = true;
                    guest.wb = app.wb.clone();
                    let addr = format!("127.0.0.1:{port}");
                    guest.net = Some(
                        crate::net::join(2, "Guest".into(), "pivot.xlsx".into(), &addr, "pw".into())
                            .unwrap(),
                    );
                    guest.doc.collab.peer = Some(Peer::new(2));
                    guest.undo.set_site(2);
                    poll_room_until(&mut guest, Some(&mut app), |guest, _| {
                        guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot
                    });
                    if matches!(mode, Mode::CollabGuest | Mode::OfflineRoomLost) {
                        std::mem::swap(&mut app, &mut guest);
                    }
                    if matches!(mode, Mode::OfflineRoomLost) {
                        // #675: before Welcome, the guest has not negotiated pivot sync.
                        // Disconnect only after a real handshake. Drop the host so a
                        // background reconnect cannot race the offline assertions.
                        assert!(app.net.as_ref().unwrap().supports_pivot_sync());
                        app.net.as_ref().unwrap().disconnect_socket_for_test();
                        drop(guest);
                        poll_room_until(&mut app, None, |guest, _| {
                            guest.doc.collab.room_lost
                                && guest.net.as_ref().is_some_and(|net| !net.is_live())
                        });
                    } else {
                        other = Some(guest);
                    }
                }
            }
            Mode::OfflineRoomLostNoNet => {
                app.doc.collab.room_lost = true;
            }
        }

        // 0) New-sheet helper has zero collab restriction (only lock_structure / open_rx).
        assert!(app.pivot_new_sheet_unavailable_reason().is_none());

        // 1) Create pivot on existing sheet
        app.sheet_idx = 0;
        app.sel = (1, 0);
        app.sel_end = app.sel;
        app.open_pivot_create_wizard(Some((0, 0, 2, 1)));
        let mut wiz_same = app.pivot_ui.create_wizard.take().unwrap();
        wiz_same.dest_new_sheet = false;
        wiz_same.dest_cell_text = "E1".into();
        app.try_create_pivot_from_plan(&wiz_same, None).unwrap();
        let pid_same = app.wb.pivots.last().unwrap().id;
        assert_eq!(app.wb.pivots.last().unwrap().anchor, (0, 4));

        // 2) Create pivot on NEW sheet
        app.sheet_idx = 0;
        app.open_pivot_create_wizard(Some((0, 0, 2, 1)));
        let mut wiz_new = app.pivot_ui.create_wizard.take().unwrap();
        wiz_new.dest_new_sheet = true;
        let sheets_before_new = app.wb.sheets.len();
        app.try_create_pivot_from_plan(&wiz_new, None).unwrap();
        assert_eq!(app.wb.sheets.len(), sheets_before_new + 1);
        let pid_new = app.wb.pivots.last().unwrap().id;

        // 3) Edit fields & refresh
        let idx_same = app.wb.pivots.iter().position(|p| p.id == pid_same).unwrap();
        let mut edited = app.wb.pivots[idx_same].clone();
        edited.spec.rows = vec![AxisField::plain(0)];
        edited.spec.values = vec![ValueField {
            col: 1,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }];
        app.apply_pivot_field_layout(idx_same, edited, "添加字段", true);
        assert_eq!(app.wb.pivots[idx_same].spec.values.len(), 1);
        app.wb.sheet_mut(0).set(2, 1, number(300.0));
        assert!(app.recompute_pivot_by_id_checked(pid_same, "手动刷新", true));

        // 4) Move pivot (existing sheet AND new sheet)
        let target_si = app.wb.pivots[idx_same].target_sheet;
        app.sheet_idx = target_si;
        app.sel = app.wb.pivots[idx_same].anchor;
        app.sel_end = app.sel;
        app.run_pivot_command("PivotMove");
        let mut move_wiz = app.pivot_ui.create_wizard.take().unwrap();
        move_wiz.dest_new_sheet = false;
        move_wiz.dest_cell_text = "K1".into();
        app.try_create_pivot_from_plan(&move_wiz, None).unwrap();
        let idx_same = app.wb.pivots.iter().position(|p| p.id == pid_same).unwrap();
        assert_eq!(app.wb.pivots[idx_same].anchor, (0, 10));

        app.sel = (0, 10);
        app.sel_end = app.sel;
        app.run_pivot_command("PivotMove");
        let mut move_new_wiz = app.pivot_ui.create_wizard.take().unwrap();
        move_new_wiz.dest_new_sheet = true;
        let sheets_before_move_new = app.wb.sheets.len();
        app.try_create_pivot_from_plan(&move_new_wiz, None).unwrap();
        assert_eq!(app.wb.sheets.len(), sheets_before_move_new + 1);

        // 5) Insert slicer + click-filter + draw_modern_pivot_slicers not blocked
        let idx_p0 = app.wb.pivots.iter().position(|p| p.id == pid0).unwrap();
        let p0_sheet = app.wb.pivots[idx_p0].target_sheet;
        app.sheet_idx = p0_sheet;
        app.sel = app.wb.pivots[idx_p0].anchor;
        app.sel_end = app.sel;
        app.pivot_ui.active_pivot_id = Some(pid0);
        let sid = next_pivot_id();
        app.wb.pivots[idx_p0].options.slicers.push(PivotSlicerSpec {
            id: sid,
            col: 0,
            title: "Region".into(),
            ..Default::default()
        });
        assert!(!app.is_edit_blocked());
        app.apply_pivot_report_connections(pid0, sid, &[pid0, pid_same]);
        let idx_same = app.wb.pivots.iter().position(|p| p.id == pid_same).unwrap();
        assert_eq!(app.wb.pivots[idx_same].options.slicers.len(), 1);

        // 6) Online PivotCharts must reach both peers. Offline report edits
        // have a replay queue, but chart objects do not (#680).
        // Let both peers apply the preceding pivot edits before submitting the chart.
        if let Some(peer) = other.as_mut() {
            let expected = pivots_digest(&app.wb);
            poll_room_until(&mut app, Some(peer), |app, peer| {
                app.doc.collab.shift_intro.pending_pivot_sync.is_empty()
                    && peer.is_some_and(|p| pivots_digest(&p.wb) == expected)
            });
        }
        let charts_before = app.wb.sheet(p0_sheet).charts.len();
        let state_before = (app.undo.depth(), app.doc_gen, app.wb.dirty);
        let queued_reports = app.doc.collab.rejoin_pivot_outbox.len();
        assert!(app.run_pivot_command("PivotChart"));
        if matches!(mode, Mode::SoloHost | Mode::MultiHost | Mode::CollabGuest) {
            poll_room_until(&mut app, other.as_deref_mut(), |app, peer| {
                app.wb.sheet(p0_sheet).charts.len() == charts_before + 1
                    && peer.is_none_or(|p| p.wb.sheet(p0_sheet).charts.len() == charts_before + 1)
            });
            assert_eq!(app.wb.sheet(p0_sheet).charts.len(), charts_before + 1);
        } else {
            assert!(app.doc.collab.room_lost);
            assert!(
                app.status.contains("协作已断开") || app.status.contains("Disconnected"),
                "{}",
                app.status
            );
            assert_eq!(app.wb.sheet(p0_sheet).charts.len(), charts_before);
            assert_eq!((app.undo.depth(), app.doc_gen, app.wb.dirty), state_before);
            assert_eq!(app.doc.collab.rejoin_pivot_outbox.len(), queued_reports);
        }

        // 7) Filter pages & can_show_pivot_filter_pages
        app.sheet_idx = p0_sheet;
        app.sel = app.wb.pivots[idx_p0].anchor;
        app.sel_end = app.sel;
        app.pivot_ui.active_pivot_id = Some(pid0);
        assert!(app.can_show_pivot_filter_pages());
        let sheets_before_fp = app.wb.sheets.len();
        let created_pages = app.show_pivot_filter_pages(pid0, 0).unwrap();
        assert!(created_pages >= 2);
        assert_eq!(app.wb.sheets.len(), sheets_before_fp + created_pages);

        // 8) List formulas (creates new sheet)
        let idx_p0 = app.wb.pivots.iter().position(|p| p.id == pid0).unwrap();
        let p0_sheet = app.wb.pivots[idx_p0].target_sheet;
        app.sheet_idx = p0_sheet;
        app.sel = app.wb.pivots[idx_p0].anchor;
        app.sel_end = app.sel;
        app.pivot_ui.active_pivot_id = Some(pid0);
        let sheets_before_lf = app.wb.sheets.len();
        app.pivot_list_formulas();
        assert_eq!(app.wb.sheets.len(), sheets_before_lf + 1);

        // 9) Drill-down (creates new sheet via commit_pivot_tx)
        let idx_p0 = app.wb.pivots.iter().position(|p| p.id == pid0).unwrap();
        let p0_sheet = app.wb.pivots[idx_p0].target_sheet;
        let (drill_r, drill_c) = {
            let p = &app.wb.pivots[idx_p0];
            let rel_r = p
                .last_meta
                .row_kinds
                .iter()
                .position(|k| *k == PivotRowKind::Detail)
                .unwrap();
            (p.anchor.0 + rel_r as u32, p.anchor.1 + p.last_meta.row_label_cols)
        };
        app.sheet_idx = p0_sheet;
        app.sel = (drill_r, drill_c);
        app.sel_end = app.sel;
        let sheets_before_dd = app.wb.sheets.len();
        assert!(app.try_drill_down_pivot_at(drill_r, drill_c));
        assert_eq!(app.wb.sheets.len(), sheets_before_dd + 1);

        // 10) Clear filters, clear fields, and delete pivot
        let idx_p0 = app.wb.pivots.iter().position(|p| p.id == pid0).unwrap();
        app.sheet_idx = app.wb.pivots[idx_p0].target_sheet;
        app.sel = app.wb.pivots[idx_p0].anchor;
        app.sel_end = app.sel;
        app.pivot_ui.active_pivot_id = Some(pid0);
        assert!(app.run_pivot_command("PivotClearFilters"));
        assert!(app.run_pivot_command("PivotClearFields"));
        let pivots_before_del = app.wb.pivots.len();
        app.delete_pivot_by_id(pid_new);
        assert_eq!(app.wb.pivots.len(), pivots_before_del - 1);

        // 11) Workbook structure protection still gates new-sheet creation!
        app.wb.protection = Some(sheetcore::protection::WorkbookProtection {
            lock_structure: true,
            ..Default::default()
        });
        assert!(app.pivot_new_sheet_unavailable_reason().is_some());
    }
}

#[test]
fn pivot_drill_down_uses_pivot_tx_and_roundtrips_undo_redo_preserving_other_pivots() {
    let _env = TestEnv::new("pivot-drill-down-tx");
    let mut app = report_app(false);
    // Add a 3rd sheet with a second pivot so inserting a drill-down sheet after Sheet[1] shifts it.
    app.wb.sheets.push(Sheet::new("Later"));
    let mut p2 = PivotTableModel::new(
        "LaterPivot".into(),
        "Data".into(),
        Some(app.wb.sheets[0].identity),
        2,
        (0, 0),
        app.wb.pivots[0].spec.clone(),
    );
    p2.ensure_ext_synced();
    let pid2 = p2.id;
    app.wb.pivots.push(p2);
    assert!(app.recompute_pivot_by_id_checked(pid2, "init2", false));

    app.sheet_idx = 1;
    let (drill_r, drill_c) = {
        let p = &app.wb.pivots[0];
        let rel_r = p
            .last_meta
            .row_kinds
            .iter()
            .position(|k| *k == PivotRowKind::Detail)
            .unwrap();
        (p.anchor.0 + rel_r as u32, p.anchor.1 + p.last_meta.row_label_cols)
    };
    app.sel = (drill_r, drill_c);
    app.sel_end = app.sel;
    let ep0 = app.wb.coord_epoch();
    assert!(app.try_drill_down_pivot_at(drill_r, drill_c));
    assert_eq!(app.wb.sheets.len(), 4);
    assert_eq!(app.sheet_idx, 2);
    assert!(app.wb.coord_epoch() > ep0);
    assert_eq!(app.wb.pivots[1].target_sheet, 3, "later pivot target_sheet must shift on drill-down insert");

    // Undo restores sheet count, focus, and later pivot target_sheet
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheets.len(), 3);
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.sel, (drill_r, drill_c));
    assert_eq!(app.wb.pivots[1].target_sheet, 2);

    // Redo re-inserts detail sheet and shifts later pivot again
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.sheets.len(), 4);
    assert_eq!(app.sheet_idx, 2);
    assert_eq!(app.wb.pivots[1].target_sheet, 3);
}

#[test]
fn pivot_default_destination_ignores_full_row_iv_styles_and_still_rejects_real_content() {
    let _env = TestEnv::new("pivot-ix1-iv-styles");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    let style_id = app.wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([245, 247, 250]),
        ..sheetcore::style::CellStyle::default_dark()
    });

    // 1) A1:F20 data + full-row explicit styling across A1:IV20 (cols 0..=255) -> must pick H1 (not IX1!)
    {
        let sh = app.wb.sheet_mut(0);
        for c in 0..=5u32 {
            sh.set(0, c, text(&format!("Col{c}")));
        }
        for r in 1..=19u32 {
            sh.set(r, 0, text(if r % 2 == 0 { "East" } else { "West" }));
            for c in 1..=5u32 {
                sh.set(r, c, number((r * 10 + c) as f64));
            }
        }
        for r in 0..=19u32 {
            for c in 0..=255u32 {
                sh.set_style(r, c, style_id);
            }
        }
    }
    app.sel = (1, 0);
    app.sel_end = app.sel;
    app.open_pivot_create_wizard(None);
    let wiz = app.pivot_ui.create_wizard.take().unwrap();
    assert_eq!(wiz.dest_cell_text, "H1", "full-row IV styling must NOT push default dest to IX1");
    app.try_create_pivot_from_plan(&wiz, None).unwrap();
    assert_eq!(app.wb.pivots[0].anchor, (0, 7));
    // Refresh & Undo must succeed and restore original styled blank cells
    assert!(app.apply_undo(false));
    assert!(app.wb.pivots.is_empty());
    assert_eq!(app.wb.sheet(0).style_of(0, 7), style_id);

    // 2) Real cell content at H1 is still avoided AND manually targeting H1 is rejected
    app.wb.sheet_mut(0).set(0, 7, text("ExistingHeader"));
    app.sel = (1, 0);
    app.sel_end = app.sel;
    app.open_pivot_create_wizard(None);
    let mut wiz2 = app.pivot_ui.create_wizard.take().unwrap();
    assert_ne!(wiz2.dest_cell_text, "H1");
    assert_ne!(wiz2.dest_cell_text, "IX1");
    assert_eq!(wiz2.dest_cell_text, "L1", "should scan nearby rightward slot instead of jumping past IV");
    wiz2.dest_cell_text = "H1".into();
    let err = app.try_create_pivot_from_plan(&wiz2, None).unwrap_err();
    assert!(err.contains("覆盖"), "expected collision error for real cell at H1, got: {err}");

    // 3) Even with a real stray cell at IV1 + blocker at H1, nearby rightward scan picks L1 (not IX1!)
    app.wb.sheet_mut(0).set(0, 255, text("FarNote"));
    app.open_pivot_create_wizard(None);
    let wiz3 = app.pivot_ui.create_wizard.take().unwrap();
    assert_eq!(wiz3.dest_cell_text, "L1");

    // 4) D3:I10 data + full-row explicit styling across A1:IV20 -> must pick K3 (not IX3!)
    let mut app2 = SheetApp::new_with_context(&ctx, None);
    app2.workspace.show_start = false;
    app2.workspace.has_open_workbook = true;
    let st2 = app2.wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([240, 248, 255]),
        ..sheetcore::style::CellStyle::default_dark()
    });
    {
        let sh = app2.wb.sheet_mut(0);
        for c in 3..=8u32 {
            sh.set(2, c, text(&format!("H{c}")));
        }
        for r in 3..=9u32 {
            sh.set(r, 3, text("North"));
            for c in 4..=8u32 {
                sh.set(r, c, number((r + c) as f64));
            }
        }
        for r in 0..=19u32 {
            for c in 0..=255u32 {
                sh.set_style(r, c, st2);
            }
        }
    }
    app2.sel = (4, 4); // E5 inside D3:I10
    app2.sel_end = app2.sel;
    app2.open_pivot_create_wizard(None);
    let wiz4 = app2.pivot_ui.create_wizard.take().unwrap();
    assert_eq!(wiz4.source_rect, (2, 3, 9, 8));
    assert_eq!(wiz4.dest_cell_text, "K3", "D3:I10 with full-row IV styling must pick K3");
    app2.try_create_pivot_from_plan(&wiz4, None).unwrap();
    assert_eq!(app2.wb.pivots[0].anchor, (2, 10));
}

#[test]
fn pivot_chart_slicer_filter_excludes_totals_preserves_series_style_and_supports_empty_sheet_source() {
    let _env = TestEnv::new("pivot-chart-slicer-fidelity");
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures/pivot-review/native-pivot-controls.xlsx");
    let wb = sheetcore::xlsx::load(&fixture).expect("load native-pivot-controls.xlsx");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb = wb;
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let report_idx = app
        .wb
        .sheets
        .iter()
        .position(|s| s.name == "Report")
        .expect("Report sheet");
    app.sheet_idx = report_idx;

    // 1) Initial sync_live_charts on open must keep cached PivotChart names & non-total categories
    app.doc_gen = app.doc_gen.wrapping_add(1);
    app.sync_live_charts();
    {
        let ch = &app.wb.sheet(report_idx).charts[0];
        let names: Vec<&str> = ch.series.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["2024", "2025", "2026"]);
        assert_eq!(ch.series[0].cats, vec!["East", "West"]);
    }

    // 2) Customize series "2024" styling, then filter Slicer to ONLY "East"
    {
        let mut charts: Vec<_> = app.wb.sheet(report_idx).charts.iter().cloned().collect();
        charts[0].series[0].color = Some([0x12, 0x34, 0x56]);
        charts[0].series[0].smooth = true;
        charts[0].series[0].line_width = 3.5_f32;
        app.wb.sheets[report_idx].charts = sheetcore::model::SharedList::from(charts);
    }
    let pid = app.wb.pivots[0].id;
    slicer_ui::set_slicer_keep_non_intrusive(&mut app.wb.pivots[0], 0, vec!["East".into()]);
    assert!(app.recompute_pivot_by_id_checked(pid, "切片器仅选 East", true));
    app.doc_gen = app.doc_gen.wrapping_add(1);
    app.sync_live_charts();

    {
        let ch = &app.wb.sheet(report_idx).charts[0];
        assert_eq!(
            ch.series[0].cats,
            vec!["East"],
            "slicer selecting East must narrow PivotChart to East only (no West, no Grand Total)"
        );
        assert_eq!(ch.series[0].name, "2024");
        assert_eq!(ch.series[0].vals, vec![20.0]);
        assert_eq!(
            ch.series[0].color,
            Some([0x12, 0x34, 0x56]),
            "custom series color must survive PivotChart refresh"
        );
        assert!(ch.series[0].smooth);
        assert_eq!(ch.series[0].line_width, 3.5_f32);
    }

    // 3) Empty-sheet pivot_source ("[]!SalesPivot") must match both find_pivot_for_chart_source and update_pivot_charts,
    //    and clearing slicer filter restores East + West with sparse 2026 NaN alignment preserved!
    {
        let mut charts: Vec<_> = app.wb.sheet(report_idx).charts.iter().cloned().collect();
        charts[0].pivot_source = "[]!SalesPivot".into();
        app.wb.sheets[report_idx].charts = sheetcore::model::SharedList::from(charts);
    }
    assert_eq!(app.find_pivot_for_chart_source("[]!SalesPivot"), Some(0));
    slicer_ui::set_slicer_keep_non_intrusive(&mut app.wb.pivots[0], 0, Vec::new());
    assert!(app.recompute_pivot_by_id_checked(pid, "清除切片器筛选", true));
    {
        let ch = &app.wb.sheet(report_idx).charts[0];
        let names: Vec<&str> = ch.series.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["2024", "2025", "2026"]);
        assert_eq!(ch.series[0].cats, vec!["East", "West"]);
        assert_eq!(ch.series[0].vals, vec![20.0, 30.0]);
        assert!(
            ch.series[2].vals[0].is_nan(),
            "sparse 2026 East slot must stay NaN instead of shifting West's 50 left"
        );
        assert_eq!(ch.series[2].vals[1], 50.0);
        assert_eq!(ch.series[0].color, Some([0x12, 0x34, 0x56]));
    }
}

#[test]
fn pivot_chart_excludes_subtotal_and_group_header_rows() {
    let _env = TestEnv::new("pivot-chart-strip-subtotals");
    let mut app = report_app(false);
    {
        let src = &mut app.wb.sheets[0];
        src.set(0, 2, text("City"));
        src.set(1, 2, text("A"));
        src.set(2, 0, text("North"));
        src.set(2, 1, number(50.0));
        src.set(2, 2, text("B"));
        src.set(3, 0, text("South"));
        src.set(3, 1, number(80.0));
        src.set(3, 2, text("C"));
    }
    let pid = app.wb.pivots[0].id;
    {
        let p = &mut app.wb.pivots[0];
        p.spec.rows = vec![AxisField::plain(0), AxisField::plain(2)];
        p.spec.source = (0, 0, 3, 2);
        p.options.report_layout = ReportLayout::Tabular;
        p.options.subtotal_pos = SubtotalPos::Bottom;
        p.ensure_ext_synced();
    }
    assert!(app.recompute_pivot_by_id_checked(pid, "build multi-row pivot with subtotals", false));
    let p = &app.wb.pivots[0];
    assert!(
        p.last_meta
            .row_kinds
            .iter()
            .any(|k| matches!(k, PivotRowKind::Subtotal(_))),
        "fixture pivot must actually contain Subtotal rows"
    );
    let ch = pivot_chart(
        p,
        app.wb.sheet(p.target_sheet),
        &app.wb.styles,
        app.wb.date_system,
        sheetcore::charts::ChartKind::Column,
    )
    .expect("build pivot_chart");
    assert_eq!(
        ch.series[0].cats.len(),
        3,
        "pivot_chart must include only the 3 Detail rows, excluding Subtotal and GrandTotal: {:?}",
        ch.series[0].cats
    );
    assert_eq!(ch.series[0].vals, vec![100.0, 50.0, 80.0]);
}

#[test]
fn pivot_coalesced_bg_undo_preserves_concurrent_other_pivot_edits_and_additions() {
    let _env = TestEnv::new("pivot-coalesced-bg-undo");
    for add_third_pivot in [false, true] {
        let mut app = report_app(false);
        let ctx = egui::Context::default();
        // Add a second pivot P2 on the same target sheet
        let mut p2 = app.wb.pivots[0].clone();
        p2.id = next_pivot_id();
        p2.name = "P2_v0".into();
        p2.anchor = (0, 3);
        p2.rect = (0, 3, 0, 3);
        let p1_id = app.wb.pivots[0].id;
        let p2_id = p2.id;
        app.wb.pivots.push(p2);
        app.recompute_pivot_by_id(p2_id, "init p2", false);

        // Snapshot P1_v0 and [P1_v0, P2_v0] before in-flight bg edit #1 on P1
        app.wb.pivots[0].options.grand_total_caption = Some("GT_v0".into());
        let p1_v0 = app.wb.pivots[0].clone();
        let pivots_before_v0 = app.wb.pivots.clone();

        // Edit #1 on P1 starts bg job #1 (simulated via bg_rx)
        app.wb.pivots[0].options.grand_total_caption = Some("GT_v1".into());
        let p1_v1 = app.wb.pivots[0].clone();
        app.pivot_ui.running_before = Some((
            p1_id, PivotRefreshBefore::capture(pivots_before_v0, &app.wb.pivots)
        ));
        let bg_done = BgModelPivotDone {
            doc_uid: app.doc_uid,
            coord_epoch: app.wb.coord_epoch(),
            source_id: app.wb.sheets[0].identity,
            target_id: app.wb.sheets[1].identity,
            pivot_id: p1_id,
            source_rev: app.wb.sheet(0).cell_revision(),
            source_rect: p1_v1.spec.source,
            source: PivotSourceGuard::capture(
                app.wb.sheet(0), &app.wb.pivots[0], app.wb.date_system, &app.wb.styles,
            ),
            computed: compute_table(app.wb.sheet(0), &p1_v1),
            label: "edit p1 v1".into(),
            record_undo: true,
            top_undo_id: app.undo.top_undo_id(),
            doc_rev_len: app.doc.audit.rev.len(),
            prepared: None,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        app.pivot_ui.bg_rx = Some(rx);

        // Concurrent modification to P2 while P1's bg job #1 is still in flight
        let p2_mut = app.wb.pivots.iter_mut().find(|p| p.id == p2_id).unwrap();
        p2_mut.name = "P2_v1".into();
        p2_mut.options.grand_total_caption = Some("P2_GT_v1".into());

        // Optionally add P3 while P1's bg job #1 is in flight (changes wb.pivots.len())
        let mut p3_id = None;
        if add_third_pivot {
            let mut p3 = app.wb.pivots[0].clone();
            p3.id = next_pivot_id();
            p3.name = "P3_new".into();
            p3.anchor = (0, 6);
            p3.rect = (0, 6, 0, 6);
            p3_id = Some(p3.id);
            app.wb.pivots.push(p3);
        }

        // Edit #2 on P1 queues while bg_rx is active (captures P1_v1 as its before snapshot)
        app.pivot_ui.pending_undo_pivots_before = Some(app.wb.pivots.clone());
        app.wb.pivots[0].options.grand_total_caption = Some("GT_v2".into());
        assert!(app.recompute_pivot_by_id_checked(p1_id, "edit p1 v2", true));
        assert_eq!(app.pivot_ui.queued_refreshes.len(), 1);

        // Deliver bg job #1 -> poll_running_pivot coalesces with queued edit #2 and recomputes P1_v2
        let depth_before = app.undo.depth();
        tx.send(bg_done).unwrap();
        app.poll_pivot_model_bg();

        assert!(app.pivot_ui.bg_rx.is_none());
        assert!(app.pivot_ui.queued_refreshes.is_empty());
        assert_eq!(app.undo.depth().0, depth_before.0 + 1);
        assert_eq!(
            app.wb.pivots.iter().find(|p| p.id == p1_id).unwrap().options.grand_total_caption.as_deref(),
            Some("GT_v2")
        );
        assert_eq!(
            app.wb.pivots.iter().find(|p| p.id == p2_id).unwrap().name,
            "P2_v1"
        );

        // Undo the coalesced P1 edit: must restore earliest P1_v0 (NOT P1_v1) AND must NOT clobber P2_v1 or P3!
        app.ribbon_action("Undo", &ctx);
        let p1_after_undo = app.wb.pivots.iter().find(|p| p.id == p1_id).unwrap();
        assert_eq!(
            p1_after_undo.options.grand_total_caption,
            p1_v0.options.grand_total_caption,
            "undo must restore earliest pre-edit P1_v0 (add_third_pivot={add_third_pivot})"
        );
        let p2_after_undo = app.wb.pivots.iter().find(|p| p.id == p2_id).unwrap();
        assert_eq!(
            p2_after_undo.name, "P2_v1",
            "undoing coalesced P1 must not clobber concurrent P2_v1 edit (add_third_pivot={add_third_pivot})"
        );
        assert_eq!(
            p2_after_undo.options.grand_total_caption.as_deref(),
            Some("P2_GT_v1")
        );
        if let Some(id3) = p3_id {
            assert!(
                app.wb.pivots.iter().any(|p| p.id == id3 && p.name == "P3_new"),
                "undoing coalesced P1 must preserve concurrently added P3"
            );
        }
    }
}

#[test]
fn pivot_wps_header_page_filter_and_subtotal_ctx_menus_roundtrip_and_undo() {
    let env = TestEnv::new("pivot-wps-header-page-filter-subtotals-ctx");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    let src = app.wb.sheet_mut(0);
    src.name = "Data".into();
    let rows_data = [
        ["Region", "Province", "City", "Year", "Quarter", "Channel", "Sales", "Qty"],
        ["East", "ZJ", "HZ", "2024", "Q1", "Online", "100", "2"],
        ["East", "ZJ", "NB", "2024", "Q2", "Store", "150", "3"],
        ["East", "JS", "NJ", "2025", "Q1", "Online", "200", "4"],
        ["West", "SC", "CD", "2025", "Q2", "Store", "80", "1"],
    ];
    for (r, row) in rows_data.iter().enumerate() {
        for (c, v) in row.iter().enumerate() {
            let cell = if r > 0 && c >= 6 {
                number(v.parse::<f64>().unwrap())
            } else {
                text(v)
            };
            src.set(r as u32, c as u32, cell);
        }
    }
    app.wb.sheets.push(Sheet::new("Report"));
    let mut model = PivotTableModel::new(
        "SalesPivot".into(),
        "Data".into(),
        Some(app.wb.sheet(0).identity),
        1,
        (0, 0),
        PivotSpec2 {
            source: (0, 0, 4, 7),
            rows: vec![AxisField::plain(0), AxisField::plain(1), AxisField::plain(2)],
            cols: vec![AxisField::plain(3), AxisField::plain(4)],
            values: vec![
                ValueField {
                    col: 6,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                },
                ValueField {
                    col: 7,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                },
            ],
            filters: vec![sheetcore::pivot_multi::FilterField {
                col: 5,
                keep: Vec::new(),
            }],
            layout: PivotLayout::default(),
        },
    );
    model.options.report_layout = ReportLayout::Compact;
    model.ensure_ext_synced();
    let pid = model.id;
    app.wb.pivots.push(model);
    app.sheet_idx = 1;
    assert!(app.recompute_pivot_by_id_checked(pid, "init", false));

    let find_cell = |app: &SheetApp, pred: &dyn Fn(&PivotCellContext) -> bool| -> (u32, u32) {
        let p = &app.wb.pivots[0];
        let r0 = p.rect.0.min(p.anchor.0);
        let c0 = p.rect.1.min(p.anchor.1);
        for r in r0..=p.rect.2 {
            for c in c0..=p.rect.3 {
                let cctx = app.pivot_cell_context_at(0, r, c);
                if pred(&cctx) {
                    return (r, c);
                }
            }
        }
        panic!("matching pivot cell context not found in rect {:?}", p.rect);
    };

    // 1) Compact 行标签筛选表头右键菜单：完整包含排序/筛选/移动字段/分类汇总拆分项/展开折叠/组/布局与显示
    let row_hdr = find_cell(&app, &|c| {
        matches!(
            c,
            PivotCellContext::Header {
                is_row: Some(true),
                field_idx: Some(0),
                ..
            }
        )
    });
    app.sel = row_hdr;
    app.sel_end = row_hdr;
    let hdr_rows = app.cell_ctx_menu_rows();
    assert!(hdr_rows.iter().any(|r| r.label == "排序"));
    let flt_row = hdr_rows
        .iter()
        .find(|r| r.label == "筛选")
        .expect("header 筛选 submenu");
    assert!(flt_row
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotFilterOpenPopup(2))));
    assert!(flt_row
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotFilterOpenPopup(3))));
    assert!(hdr_rows.iter().any(|r| r.label == "移动字段"));
    let sub_row = hdr_rows
        .iter()
        .find(|r| r.label == "分类汇总“Region”")
        .expect("checked split 分类汇总 row on header");
    assert!(sub_row.is_split() && sub_row.checked);
    assert!(sub_row
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotSubtotalAuto)));
    assert!(sub_row
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotSubtotalNone)));
    assert!(sub_row
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotSubtotalCustomAgg(Agg::Avg))));
    assert!(sub_row
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotToggleSubtotalAxisField(true, 1))));
    let exp_row = hdr_rows
        .iter()
        .find(|r| r.label == "展开/折叠")
        .expect("header 展开/折叠 submenu");
    assert!(exp_row
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotExpandToLevel(true, 1))));
    assert!(hdr_rows.iter().any(|r| r.label == "布局与显示"));
    assert!(hdr_rows.iter().any(|r| r.label == "删除“Region”"));

    // 驱动右键菜单直达标签筛选与值筛选弹窗
    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotFilterOpenPopup(2), 0, &ctx);
    assert_eq!(
        app.pivot_ui
            .grid_filter
            .as_ref()
            .and_then(|g| g.active_dialog_kind()),
        Some("label")
    );
    app.pivot_ui.grid_filter = None;

    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotFilterOpenPopup(3), 0, &ctx);
    assert_eq!(
        app.pivot_ui
            .grid_filter
            .as_ref()
            .and_then(|g| g.active_dialog_kind()),
        Some("value")
    );
    app.pivot_ui.grid_filter = None;

    // 切换为表格形式布局
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotReportLayout(ReportLayout::Tabular),
        0,
        &ctx,
    );
    assert_eq!(app.wb.pivots[0].options.report_layout, ReportLayout::Tabular);

    // 2) Tabular 行表头自定义多函数分类汇总（求和 + 平均值）+ 位置切换 + 按级折叠 + OOXML 往返 + 撤销/重做
    let tab_reg_hdr = find_cell(&app, &|c| {
        matches!(
            c,
            PivotCellContext::Header {
                is_row: Some(true),
                field_idx: Some(0),
                ..
            }
        )
    });
    app.sel = tab_reg_hdr;
    app.sel_end = tab_reg_hdr;
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotSubtotalCustomAgg(Agg::Sum),
        0,
        &ctx,
    );
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotSubtotalCustomAgg(Agg::Avg),
        0,
        &ctx,
    );
    assert_eq!(
        app.wb.pivots[0].options.row_ext[0].effective_subtotal_mode(),
        SubtotalMode::Custom(vec![Agg::Sum, Agg::Avg])
    );
    let has_avg_sub = (app.wb.pivots[0].rect.0..=app.wb.pivots[0].rect.2).any(|r| {
        matches!(app.wb.sheet(1).value(r, 0), Value::Text(ref s) if s.contains("平均值"))
    });
    assert!(has_avg_sub, "custom Average subtotal row must render in report");

    // 位置切换 Top -> Off -> Auto 自动恢复 Bottom，再恢复自定义 [Sum, Avg]
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotSubtotalPos(SubtotalPos::Top),
        0,
        &ctx,
    );
    assert_eq!(app.wb.pivots[0].options.subtotal_pos, SubtotalPos::Top);
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotSubtotalPos(SubtotalPos::Off),
        0,
        &ctx,
    );
    assert_eq!(app.wb.pivots[0].options.subtotal_pos, SubtotalPos::Off);
    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotSubtotalAuto, 0, &ctx);
    assert_eq!(app.wb.pivots[0].options.subtotal_pos, SubtotalPos::Bottom);
    assert_eq!(
        app.wb.pivots[0].options.row_ext[0].effective_subtotal_mode(),
        SubtotalMode::Auto
    );
    // 重新设为自定义 [Sum, Avg] 并从表头直接折叠整个字段 / 按级展开
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotSubtotalCustomAgg(Agg::Sum),
        0,
        &ctx,
    );
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotSubtotalCustomAgg(Agg::Avg),
        0,
        &ctx,
    );
    let bottom_before_cf = app.wb.pivots[0].rect.2;
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotCollapseEntireField,
        0,
        &ctx,
    );
    assert!(!app.wb.pivots[0].options.row_ext[0].collapsed_items.is_empty());
    assert!(app.wb.pivots[0].rect.2 < bottom_before_cf);
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotExpandEntireField,
        0,
        &ctx,
    );
    assert!(app.wb.pivots[0].options.collapsed_rows.is_empty());
    assert!(app.wb.pivots[0].options.row_ext[0].collapsed_items.is_empty());
    assert_eq!(app.wb.pivots[0].rect.2, bottom_before_cf);
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotExpandToLevel(true, 1),
        0,
        &ctx,
    );
    assert!(app.wb.pivots[0].options.collapsed_rows.is_empty());
    assert!(!app.wb.pivots[0].options.row_ext[1].collapsed_items.is_empty());

    // OOXML 保存与重开往返校验
    let xlsx = env.path("pivot_header_subtotals_and_level_collapse.xlsx");
    sheetcore::xlsx::save(&xlsx, &app.wb).expect("save xlsx");
    let reopened = sheetcore::xlsx::load(&xlsx).expect("reload xlsx");
    assert_eq!(
        reopened.pivots[0].options.row_ext[0].effective_subtotal_mode(),
        SubtotalMode::Custom(vec![Agg::Sum, Agg::Avg]),
        "custom multi-function subtotals must survive XLSX roundtrip"
    );
    let reloaded_collapsed: std::collections::BTreeSet<_> = reopened.pivots[0].options.row_ext[1]
        .collapsed_items
        .iter()
        .cloned()
        .collect();
    let expected_collapsed: std::collections::BTreeSet<_> = app.wb.pivots[0].options.row_ext[1]
        .collapsed_items
        .iter()
        .cloned()
        .collect();
    assert_eq!(
        reloaded_collapsed,
        expected_collapsed,
        "level-2 collapsed items must survive XLSX roundtrip"
    );

    // 撤销与重做按级展开
    app.do_undo(false);
    assert!(app.wb.pivots[0].options.row_ext[1].collapsed_items.is_empty());
    app.do_undo(true);
    assert!(!app.wb.pivots[0].options.row_ext[1].collapsed_items.is_empty());

    // 3) 页筛选器（Channel）专属 WPS 右键菜单 + 清除筛选 + 移动字段 + 删除字段与撤销
    let pf_cell = find_cell(&app, &|c| matches!(c, PivotCellContext::PageFilter { filter_idx: 0 }));
    app.sel = pf_cell;
    app.sel_end = pf_cell;
    app.wb.pivots[0].spec.filters[0].keep = vec!["Online".into()];
    assert!(app.recompute_pivot_by_id_checked(pid, "filter page", false));
    let pf_rows = app.cell_ctx_menu_rows();
    let pf_flt = pf_rows.iter().find(|r| r.label == "筛选").expect("page filter 筛选");
    assert!(pf_flt
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotFilterClearField) && k.enabled));
    assert!(pf_flt
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotShowFilterPages)));
    assert!(pf_rows.iter().any(|r| r.label == "移动字段"));
    assert!(pf_rows.iter().any(|r| r.label == "分类汇总"));
    assert!(pf_rows.iter().any(|r| r.label == "展开/折叠"));
    assert!(pf_rows.iter().any(|r| r.label == "布局与显示"));
    assert!(pf_rows.iter().any(|r| r.label == "删除“Channel”"));

    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotFilterClearField, 0, &ctx);
    assert!(app.wb.pivots[0].spec.filters[0].keep.is_empty());

    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotMoveField(10), 0, &ctx);
    assert!(app.wb.pivots[0].spec.filters.is_empty());
    assert_eq!(app.wb.pivots[0].spec.rows.len(), 4);
    app.do_undo(false);
    assert_eq!(app.wb.pivots[0].spec.filters.len(), 1);
    assert_eq!(app.wb.pivots[0].spec.rows.len(), 3);

    app.sel = pf_cell;
    app.sel_end = pf_cell;
    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotRemoveField, 0, &ctx);
    assert!(app.wb.pivots[0].spec.filters.is_empty());
    app.do_undo(false);
    assert_eq!(app.wb.pivots[0].spec.filters.len(), 1);

    // 4) 值表头右键更改汇总方式（Sum -> Max）并撤销
    let val_hdr = find_cell(&app, &|c| {
        matches!(c, PivotCellContext::Header { val_idx: Some(0), .. })
    });
    app.sel = val_hdr;
    app.sel_end = val_hdr;
    let vh_rows = app.cell_ctx_menu_rows();
    assert!(vh_rows.iter().any(|r| r.label == "值汇总方式"));
    assert!(vh_rows.iter().any(|r| r.label == "移动字段"));
    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotAgg(Agg::Max), 0, &ctx);
    assert_eq!(app.wb.pivots[0].spec.values[0].agg, Agg::Max);
    app.do_undo(false);
    assert_eq!(app.wb.pivots[0].spec.values[0].agg, Agg::Sum);

    // 5) 受保护工作表：表头菜单保持「复制」可用并禁用全部写操作，直接派发也必须无副作用拒绝
    let mut prot = sheetcore::protection::SheetProtection::default();
    prot.sheet = true;
    app.wb.sheets[1].protection = Some(prot);
    app.sel = tab_reg_hdr;
    app.sel_end = tab_reg_hdr;
    let prot_rows = app.cell_ctx_menu_rows();
    assert!(prot_rows
        .iter()
        .any(|r| r.act == Some(crate::CtxAct::Copy) && r.enabled));
    assert!(prot_rows
        .iter()
        .any(|r| r.label == "分类汇总“Region”" && !r.enabled));
    assert!(prot_rows
        .iter()
        .any(|r| r.label == "展开/折叠" && !r.enabled));
    let depth_before_prot = app.undo.depth();
    let mode_before_prot = app.wb.pivots[0].options.row_ext[0].effective_subtotal_mode();
    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotCollapseAll, 0, &ctx);
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotSubtotalCustomAgg(Agg::Max),
        0,
        &ctx,
    );
    assert!(app.wb.pivots[0].options.collapsed_rows.is_empty());
    assert_eq!(
        app.wb.pivots[0].options.row_ext[0].effective_subtotal_mode(),
        mode_before_prot
    );
    assert_eq!(app.undo.depth(), depth_before_prot);
}

#[test]
fn pivot_auto_refresh_deferred_during_initial_discovery_and_pending_host_start() {
    let _env = TestEnv::new("pivot-h8-auto-refresh-discovery-guard");
    let mut app = report_app(true);
    app.tasks.refresh_pivots_on_open.clear();
    app.wb.dirty = false;

    // Simulate open-time formula recalculation mutating a source cell (bumping `cell_revision`)
    // without dirtying the workbook before async shared-file discovery settles.
    app.wb.sheet_mut(0).set(1, 1, number(777.));
    assert!(!app.wb.dirty);

    // 1. Blocked while `awaiting_initial_discovery == true`.
    app.doc.collab.awaiting_initial_discovery = true;
    app.tick_pivot_auto_refresh();
    assert_eq!(
        app.wb.sheet(1).value(2, 1),
        Value::Number(100.),
        "auto_refresh pivot must not refresh during awaiting_initial_discovery"
    );
    assert!(
        !app.wb.dirty,
        "auto_refresh pivot must not dirty workbook before discovery settles"
    );

    // 2. Blocked while `pending_host_start.is_some()`.
    app.doc.collab.awaiting_initial_discovery = false;
    let (_tx, rx) = std::sync::mpsc::channel();
    app.doc.collab.pending_host_start = Some(crate::doc_session::PendingHostStart {
        doc_uid: app.doc_uid,
        wb_epoch: app.workspace.wb_epoch,
        path: app.wb.path.clone(),
        kind: crate::doc_session::HostStartKind::AutoJoin,
        allow_auto_join: true,
        cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        rx,
    });
    app.tick_pivot_auto_refresh();
    assert_eq!(
        app.wb.sheet(1).value(2, 1),
        Value::Number(100.),
        "auto_refresh pivot must not refresh while pending_host_start is active"
    );
    assert!(!app.wb.dirty);

    // 3. Once discovery settles (`awaiting_initial_discovery == false` and `pending_host_start == None`),
    //    auto_refresh runs normally.
    app.doc.collab.pending_host_start = None;
    app.tick_pivot_auto_refresh();
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(777.));
}

/// A refresh that is still running, and the sender that lets it finish.
fn held_refresh(app: &mut SheetApp) -> (std::sync::mpsc::Sender<BgModelPivotDone>, BgModelPivotDone) {
    app.sel = (1, 0);
    app.sel_end = app.sel;
    assert!(app.run_pivot_command("PivotRefresh"));
    let done = app.pivot_ui.bg_rx.take().unwrap().recv().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    app.pivot_ui.bg_rx = Some(rx);
    (tx, done)
}

fn type_at(app: &mut SheetApp, at: (u32, u32), text: &str) {
    app.sel = at;
    app.sel_end = at;
    app.begin_edit(Some(text.into()));
    assert!(app.commit_edit(None), "{}", app.status);
}

fn total(app: &SheetApp) -> Value {
    app.wb.sheet(1).value(2, 1)
}

#[test]
fn perf_stalls_undo_during_a_refresh_waits_without_blocking_and_takes_the_refresh_back() {
    let _env = TestEnv::new("pivot-undo-waits");
    let mut app = two_reports_with_pending_source_growth(true);
    let (tx, done) = held_refresh(&mut app);
    // The refresh cannot finish before it is released below, so a blocking wait would hang here.
    app.do_undo(false);
    app.do_undo(true);
    assert_eq!(app.doc.calc.waiting_undo.len(), 2);
    assert!(!app.status.is_empty());
    app.poll_pivot_model_bg();
    assert_eq!((total(&app), app.undo.depth()), (Value::Number(100.), (0, 0)));
    app.doc.calc.waiting_undo.truncate(1);
    tx.send(done).unwrap();
    app.poll_pivot_model_bg();
    assert!(app.doc.calc.waiting_undo.is_empty());
    assert_eq!((total(&app), app.undo.depth()), (Value::Number(100.), (0, 1)));
    app.do_undo(true);
    assert_eq!((total(&app), app.undo.depth()), (Value::Number(8300.), (1, 0)));

    // One that is as good as finished is taken in at once, and both requests keep their order.
    let mut app = two_reports_with_pending_source_growth(true);
    let (tx, done) = held_refresh(&mut app);
    tx.send(done).unwrap();
    app.do_undo(false);
    assert!(app.doc.calc.waiting_undo.is_empty());
    assert_eq!((total(&app), app.undo.depth()), (Value::Number(100.), (0, 1)));
    app.do_undo(true);
    let mut app = two_reports_with_pending_source_growth(true);
    let (tx, done) = held_refresh(&mut app);
    app.do_undo(false);
    app.do_undo(true);
    tx.send(done).unwrap();
    app.poll_pivot_model_bg();
    assert_eq!((total(&app), app.undo.depth()), (Value::Number(8300.), (1, 0)));
}

#[test]
fn perf_stalls_waiting_undo_never_takes_back_a_later_edit_or_reaches_another_document() {
    let _env = TestEnv::new("pivot-undo-waits-elsewhere");
    let mut app = two_reports_with_pending_source_growth(true);
    // An older step, one made while the undo waits, and a refresh that turns out to be void.
    type_at(&mut app, (20, 6), "before");
    let (tx, done) = held_refresh(&mut app);
    app.do_undo(false);
    type_at(&mut app, (21, 6), "after");
    let depth = app.undo.depth();
    drop((tx, done));
    app.poll_pivot_model_bg();
    assert!(app.doc.calc.waiting_undo.is_empty());
    assert_eq!(app.undo.depth(), depth, "{}", app.status);
    assert_eq!(app.wb.sheet(1).value(21, 6), Value::text("after"));
    assert!(app.status.contains("没有撤销") || app.status.contains("Not undone"), "{}", app.status);

    // The request stays with its document.
    let (tx, done) = held_refresh(&mut app);
    app.do_undo(false);
    let (uid, old) = (app.doc_uid, app.undo.depth());
    app.open_in_new_tab(std::path::PathBuf::new());
    assert_ne!(app.doc_uid, uid);
    type_at(&mut app, (0, 0), "other");
    let other = app.undo.depth();
    tx.send(done).unwrap();
    let ctx = egui::Context::default();
    app.poll_pivot_model_bg();
    app.poll_parked_pivot_refreshes(&ctx);
    assert_eq!(app.undo.depth(), other);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("other"));
    let parked = app.workspace.tabs.iter().find_map(|t| match t {
        crate::TabSlot::Parked(d) if d.core.doc_uid == uid => Some(d),
        _ => None,
    }).unwrap();
    assert_eq!(parked.state.calc.waiting_undo.len(), 1);
    app.switch_tab(0);
    assert_eq!(app.doc_uid, uid);
    app.poll_pivot_model_bg();
    assert!(app.doc.calc.waiting_undo.is_empty());
    assert_eq!(app.undo.depth(), (old.0, 1));
    assert_eq!(app.wb.sheet(1).value(21, 6), Value::text("after"));
}

#[test]
fn rejected_pivot_source_stays_out_of_another_reports_rejoin_patch() {
    let _env = TestEnv::new("pivot-capacity-rejoin-sibling");
    let mut app = bottom_report_app();
    let mut other = PivotTableModel::new(
        "Department".into(), "Data".into(), Some(app.wb.sheet(0).identity),
        1, (0, 3), app.wb.pivots[0].spec.clone(),
    );
    other.options.auto_expand_source = false;
    other.options.auto_refresh = false;
    let other_id = other.id;
    app.wb.pivots.push(other);
    assert!(app.recompute_pivot_by_id_checked(other_id, "initialize", false));
    let toggle = |app: &mut SheetApp| {
        app.sel = (1, 4);
        app.sel_end = app.sel;
        assert_eq!(app.active_pivot_index(), Some(1));
        app.status.clear();
        assert!(app.run_pivot_command("PivotToggleAutoRefresh"));
    };
    // The ordinary first toggle establishes the actual shared base for the next patch.
    app.doc.collab.room_lost = true;
    toggle(&mut app);
    assert!(app.wb.pivots[1].options.auto_refresh, "{}", app.status);
    assert_eq!(app.doc.collab.rejoin_pivot_outbox.len(), 1);
    let mut peer = app.wb.clone();
    let depth = app.undo.depth().0;
    let id = start_bottom_source_change(&mut app);
    let (tx, done) = p20_hold(&mut app);
    assert!(done.computed.check_capacity().is_err());
    toggle(&mut app);
    // Either block the independent command visibly or publish only committed definitions.
    let blocked = app.wb.pivots[1].options.auto_refresh;
    if blocked {
        assert!(!app.status.is_empty());
        assert_eq!(app.doc.collab.rejoin_pivot_outbox.len(), 1);
        assert_eq!(app.undo.depth().0, depth);
    }
    tx.send(done).unwrap();
    app.poll_pivot_model_bg();
    assert!(!app.pivot_definition_pending(id));
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 1, 1));
    if blocked {
        toggle(&mut app);
    }
    assert!(!app.wb.pivots[1].options.auto_refresh, "{}", app.status);
    assert_eq!(app.undo.depth().0, depth + 1);
    assert_eq!(app.doc.collab.rejoin_pivot_outbox.len(), 2);
    let entry = &app.doc.collab.rejoin_pivot_outbox[1];
    assert_eq!(entry.doc_uid, app.doc_uid);
    assert_eq!(entry.patch.base_pivots_digest, Some(sheetcore::pivot_sync::pivots_digest(&peer)));
    entry.patch.apply_to_workbook(&mut peer).unwrap();
    assert_eq!(peer.pivots[1].id, other_id);
    assert!(!peer.pivots[1].options.auto_refresh);
    assert_eq!(peer.pivots[0].id, id);
    assert_eq!(peer.sheet(1).value(sheetcore::sync::MAX_ROWS - 1, 1), Value::Number(100.));
    assert_eq!(peer.pivots[0].spec.source, app.wb.pivots[0].spec.source,
        "the independent patch carried the rejected source to the receiving workbook");
}

#[test]
fn rejected_pivot_source_cannot_publish_details_for_the_previous_grand_total() {
    let env = TestEnv::new("pivot-capacity-drill");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = bottom_report_app();
    app.doc.collab.auto_share = false;
    app.wb.path = Some(env.path("details.xlsx"));
    let total = (sheetcore::sync::MAX_ROWS - 1, 1);
    let drill = |app: &mut SheetApp| {
        app.sel = total;
        app.sel_end = total;
        assert_eq!(app.wb.sheet(1).value(total.0, total.1), Value::Number(100.));
        assert!(app.wb.pivots[0].last_meta.drill_filter_at(total.0, total.1).unwrap().is_grand_row);
        assert!(app.run_pivot_command("PivotDrillDown"));
    };
    let before = (app.undo.depth(), app.doc_gen, app.wb.coord_epoch(), app.wb.styles.len());
    let id = start_bottom_source_change(&mut app);
    let (tx, done) = p20_hold(&mut app);
    assert!(done.computed.check_capacity().is_err());
    drill(&mut app);
    // Let the refresh roll back first. poll_pivot_model_bg drains drill-down second.
    tx.send(done).unwrap();
    app.poll_pivot_model_bg();
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while app.pivot_ui.bg_drill_rx.is_some() {
        assert!(std::time::Instant::now() < limit, "{}", app.status);
        app.poll_pivot_model_bg();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!app.pivot_definition_pending(id));
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 1, 1));
    if app.wb.sheets.len() == 2 {
        // An explicit refusal must leave no transaction, even if a worker was already queued.
        assert_eq!((app.undo.depth(), app.doc_gen, app.wb.coord_epoch(), app.wb.styles.len()), before);
        drill(&mut app);
    }
    // Resolving the first request against the last committed definition is also valid.
    assert_eq!(app.wb.sheets.len(), 3, "{}", app.status);
    assert_eq!(app.undo.depth().0, before.0.0 + 1);
    let disk = save_and_reopen(&mut app);
    assert_eq!(disk.sheets.len(), 3);
    assert_eq!(disk.sheet(0).value(2, 1), Value::Number(20.));
    assert_eq!(disk.sheet(1).value(total.0, total.1), Value::Number(100.));
    assert_eq!(disk.sheet(2).value(1, 0), Value::text("North"));
    assert_eq!(disk.sheet(2).value(1, 1), Value::Number(100.));
    assert_eq!((disk.sheet(2).value(2, 0), disk.sheet(2).value(2, 1)), (Value::Empty, Value::Empty),
        "South 20 belongs only to the rejected source, not to the displayed total of 100");
}

#[test]
fn queued_pivot_changes_publish_only_completed_definitions_and_keep_history_aligned() {
    let _env = TestEnv::new("pivot-pending-two-shared");
    for record_first in [true, false] {
        let mut app = two_reports_with_pending_source_growth(false);
        let mut peer = app.wb.clone();
        let base = app.undo.depth().0;
        let first = app.wb.pivots[0].id;
        let second = app.wb.pivots[1].id;
        app.doc.collab.room_lost = true;
        if record_first {
            app.apply_pivot_source_change(first, 0, "Data!A1:B8002", false).unwrap();
        } else {
            assert!(app.recompute_pivot_by_id_checked(first, "automatic", false));
        }
        let (tx, done) = p20_hold(&mut app);
        app.apply_pivot_source_change(second, 0, "Data!A1:B8002", false).unwrap();
        assert!(app.pivot_definition_pending(second));
        assert_eq!(app.wb.pivots[1].spec.source.2, 8001);
        tx.send(done).unwrap();
        app.finish_pivot_refreshes_before_park();
        assert_eq!(app.doc.collab.rejoin_pivot_outbox.len(), 2, "{}", app.status);
        for (i, entry) in app.doc.collab.rejoin_pivot_outbox.iter().enumerate() {
            assert_eq!(entry.patch.base_pivots_digest, Some(sheetcore::pivot_sync::pivots_digest(&peer)));
            entry.patch.apply_to_workbook(&mut peer).unwrap();
            assert_eq!(peer.pivots[0].spec.source.2, 8001);
            assert_eq!(peer.sheet(1).value(2, 1), Value::Number(8300.));
            assert_eq!(peer.pivots[1].spec.source.2, if i == 0 { 1 } else { 8001 });
            assert_eq!(peer.sheet(1).value(2, 4), Value::Number(if i == 0 { 100. } else { 8300. }));
        }
        assert_eq!(app.doc.collab.shift_intro.last_known_pivots_digest,
            Some(sheetcore::pivot_sync::pivots_digest(&peer)));
        assert_eq!(app.wb.pivots[1].spec.source.2, 8001);
        assert_eq!(app.undo.depth().0, base + 1 + usize::from(record_first));
        assert!(app.apply_undo(false), "{}", app.status);
        assert_eq!(app.wb.pivots[1].spec.source.2, 1);
        assert_eq!(app.wb.pivots[0].spec.source.2, 8001);
        if record_first {
            assert!(app.apply_undo(false), "{}", app.status);
            assert!(app.wb.pivots.iter().all(|p| p.spec.source.2 == 1));
        }
    }
}

#[test]
fn background_drill_down_rechecks_report_input_before_inserting_a_sheet() {
    let _env = TestEnv::new("pivot-drill-current");
    for change in 0..3 {
        let mut app = two_reports_with_pending_source_growth(false);
        let id = app.wb.pivots[0].id;
        app.apply_pivot_source_change(id, 0, "Data!A1:B8002", false).unwrap();
        app.finish_pivot_refreshes_before_park();
        assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(8300.));
        assert!(app.try_drill_down_pivot_at(2, 1));
        let done = app.pivot_ui.bg_drill_rx.take().unwrap()
            .recv_timeout(std::time::Duration::from_secs(15)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        app.pivot_ui.bg_drill_rx = Some(rx);
        let before = (app.doc_gen, app.undo.depth(), app.wb.styles.len(), app.wb.coord_epoch());
        if change == 1 {
            app.wb.pivots[0].options.row_ext[0].hidden_items.push("North".into());
        } else if change == 2 {
            app.wb.pivots[0].id = next_pivot_id();
        }
        tx.send(done).unwrap();
        app.poll_bg_drill_down();
        if change == 0 {
            assert_eq!(app.wb.sheets.len(), 3, "{}", app.status);
            assert_eq!(app.undo.depth().0, before.1.0 + 1);
            assert_eq!(app.wb.sheet(2).value(8001, 1), Value::Number(1.));
        } else {
            assert_eq!(app.wb.sheets.len(), 2);
            assert_eq!((app.doc_gen, app.undo.depth(), app.wb.styles.len(), app.wb.coord_epoch()), before);
        }
    }
}

#[test]
fn joining_and_deferred_copies_never_persist_a_provisional_pivot_definition() {
    let env = TestEnv::new("pivot-waiting-member-copy");
    env.sc("SC_AUTO_SHARE", "0");
    let addr = "127.0.0.1:9";
    for mode in ["join", "parked", "deferred", "guest"] {
        let mut app = bottom_report_app();
        let original = env.path(&format!("source-{mode}.xlsx"));
        let copy = env.path(&format!("copy-{mode}.xlsx"));
        p20_prepare(&mut app, &original);
        let depth = app.undo.depth();
        let uid = app.doc_uid;
        let id = start_bottom_source_change(&mut app);
        let (tx, result) = p20_hold(&mut app);
        assert!(result.computed.check_capacity().is_err());
        if mode == "parked" {
            app.park_pivot_refreshes();
            assert!(app.doc.calc.parked_pivot.is_some());
            assert!(crate::doc_io::open::join_draft_pending(&*app));
            app.restore_pivot_refreshes();
        } else if mode == "join" {
            let attempt = app.save_copy_to_path_and_join_host(copy.clone(), addr.into());
            assert!(attempt.is_err());
        } else {
            let target = sheetcore::xlsx::SaveTarget::prepare_deferred(&app.wb, &copy).unwrap();
            if mode == "guest" {
                crate::doc_io::save::save_guest_copy(&mut *app, true, target, None);
            } else {
                crate::doc_io::save::resume_deferred_media_save(&mut *app, true, Some(target));
            }
        }
        assert!(app.tasks.saving.is_none(), "{mode}: {}", app.status);
        if mode != "parked" {
            assert!(app.status.contains("透视表") || app.status.contains("PivotTable"));
        }
        assert!(app.tasks.member_join.is_none() && app.tasks.open_rx.is_none());
        assert!(!copy.exists() && !original.exists());
        assert_eq!(app.wb.path.as_ref(), Some(&original));
        assert!(app.wb.dirty && app.pivot_definition_pending(id));
        assert_eq!((app.doc_uid, app.undo.depth()), (uid, depth));
        tx.send(result).unwrap();
        app.poll_pivot_model_bg();
        assert!(!app.pivot_definition_pending(id));
        assert!(!crate::doc_io::open::join_draft_pending(&*app));
        assert_eq!(app.wb.pivots[0].spec.source.2, 1);
        app.save_copy_to_path_and_join_host(copy.clone(), addr.into()).unwrap();
        assert!(app.tasks.saving.is_some() && app.tasks.member_join.is_some());
        // A subsequent draft must still cancel the handoff, leaving the copy.
        app.sel = (6, 12);
        app.sel_end = app.sel;
        app.begin_edit(Some("newer".into()));
        assert!(app.editing.is_some());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while app.tasks.saving.is_some() {
            app.poll_save();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(app.tasks.member_join.is_none() && app.tasks.open_rx.is_none() && app.net.is_none());
        assert_eq!(app.editing.as_ref().unwrap().buf, "newer");
        assert!(!original.exists());
        let disk = sheetcore::xlsx::load(&copy).unwrap();
        assert_eq!(disk.pivots[0].spec.source, (0, 0, 1, 1));
        assert_eq!(disk.sheet(1).value(sheetcore::sync::MAX_ROWS - 1, 1), Value::Number(100.));
        assert_eq!(disk.sheet(1).value(5, 12), Value::Number(731.));
    }
}

// #1253
#[test]
fn xml12_repeat_labels_keep_the_second_filter_when_the_ribbon_refreshes() {
    let env = TestEnv::new("xml12-repeat");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for repeat in [false, true] {
        let mut a = report_app(false);
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        let s = a.wb.sheet_mut(0);
        s.set(0, 2, text("Product"));
        s.set(0, 3, text("Seller"));
        for (r, product, seller, amount) in [(1, "GPU", "A", 20.), (2, "CPU", "B", 80.)] {
            s.set(r, 0, text("North"));
            s.set(r, 1, number(amount));
            s.set(r, 2, text(product));
            s.set(r, 3, text(seller));
        }
        let p = &mut a.wb.pivots[0];
        p.spec.source = (0, 0, 2, 3);
        p.options.auto_expand_source = false;
        p.spec.rows.push(AxisField::plain(2));
        p.options.report_layout = ReportLayout::Tabular;
        p.ensure_ext_synced();
        p.options.row_ext[1].hidden_items = vec!["GPU".into()];
        let id = p.id;
        assert!(a.recompute_pivot_by_id_checked(id, "init", false));
        a.pivot_ui.active_pivot_id = Some(id);
        a.sel = (a.wb.pivots[0].last_meta.header_rows, 1);
        a.sel_end = a.sel;
        assert!(a.ctl_state("PivotRepeatLabels").enabled);
        if repeat { a.ribbon_action("PivotRepeatLabels", &ctx); }
        let check = |a: &SheetApp, amount| {
            let p = &a.wb.pivots[0];
            assert_eq!(p.options.repeat_labels, repeat);
            assert_eq!(p.spec.rows.iter().map(|f| f.col).collect::<Vec<_>>(), [0, 2]);
            assert_eq!(p.options.row_ext[1].hidden_items, ["GPU"]);
            assert_eq!(a.wb.sheet(1).value(p.rect.2, p.rect.3), sheetcore::Value::Number(amount));
        };
        check(&a, 80.);
        let path = env.path(&format!("repeat-{repeat}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        let mut b = report_app(false);
        b.doc.collab.auto_share = false;
        b.app.autosave = false;
        b.wb = sheetcore::xlsx::load(&path).unwrap();
        b.sheet_idx = 1;
        b.pivot_ui.active_pivot_id = Some(b.wb.pivots[0].id);
        b.sel = b.wb.pivots[0].anchor;
        b.sel_end = b.sel;
        check(&b, 80.);
        b.ribbon_action("PivotRefresh", &ctx);
        check(&b, 80.);
        // A changed visible value proves the command actually recomputed the result.
        b.wb.sheet_mut(0).set(2, 1, number(81.));
        b.ribbon_action("PivotRefresh", &ctx);
        check(&b, 81.);
        let copy = env.path(&format!("refreshed-{repeat}.xlsx"));
        sheetcore::xlsx::save_atomic(&copy, &b.wb).unwrap();
        b.wb = sheetcore::xlsx::load(&copy).unwrap();
        check(&b, 81.);
    }
}

mod slicer_input_regressions {
    use super::*;
    use egui::{Event, Modifiers, PointerButton, Shape, pos2, vec2};
    use sheetcore::{Workbook, xlsx};
    use std::time::{Duration, Instant};

    type Draw = fn(&mut SheetApp, &egui::Context);

    fn settle(app: &mut SheetApp) {
        let until = Instant::now() + Duration::from_secs(25);
        while app.pivot_ui.bg_rx.is_some() || app.pivot_ui.bg_filter_pages_rx.is_some()
            || app.pivot_ui.bg_drill_rx.is_some() || app.has_pending_save()
        {
            app.poll_pivot_model_bg();
            app.poll_save();
            assert!(Instant::now() < until, "{}", app.status);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn books(env: &TestEnv, east_only: bool) -> (egui::Context, Box<SheetApp>) {
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::install_fonts(&ctx);
        app.doc.collab.auto_share = false;
        app.app.autosave = false;
        app.app.prefs.backup_enabled = false;
        app.app.prefs.autorecover = false;
        app.app.prefs.local_history = false;
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.workspace.detached_canvas = false;
        assert!(app.net.is_none());
        app.wb.sheets.truncate(1);
        let s = app.wb.sheet_mut(0);
        s.name = "Data".into();
        for (col, name) in ["Region", "Item", "Amount"].into_iter().enumerate() {
            s.set(0, col as u32, text(name));
        }
        for (row, region, amount) in [(1, "East", 100.), (2, "West", 200.)] {
            s.set(row, 0, text(region));
            s.set(row, 1, text("Pen"));
            s.set(row, 2, number(amount));
        }
        let source_id = s.identity;
        app.wb.sheets.push(Sheet::new("Report"));
        app.sheet_idx = 1;
        for (name, x) in [("Host", 0), ("Another", 3)] {
            let spec = PivotSpec2 {
                source: (0, 0, 2, 2), rows: vec![AxisField::plain(1)], cols: vec![],
                values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
                filters: if east_only && x == 3 {
                    vec![FilterField { col: 0, keep: vec!["East".into()] }]
                } else { Vec::new() },
                layout: Default::default(),
            };
            let mut p = PivotTableModel::new(name.into(), "Data".into(), Some(source_id), 1, (0, x), spec);
            p.options.auto_refresh = false;
            p.options.auto_expand_source = false;
            p.ensure_ext_synced();
            if x == 0 {
                p.options.slicers.push(PivotSlicerSpec {
                    id: next_pivot_id(), col: 0, title: "Region".into(), pos: [160., 160.],
                    ..Default::default()
                });
            }
            let id = p.id;
            app.wb.pivots.push(p);
            assert!(app.recompute_pivot_by_id_checked(id, "seed", false), "{}", app.status);
            settle(&mut app);
        }
        app.sel = (1, 0);
        app.sel_end = app.sel;
        assert_eq!(app.undo.depth(), (0, 0));
        (ctx, app)
    }

    fn frame(app: &mut SheetApp, ctx: &egui::Context, draw: Draw, events: Vec<Event>) -> egui::FullOutput {
        ctx.run(egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1800., 1300.))),
            events, ..Default::default()
        }, |ctx| draw(app, ctx))
    }

    fn quiet(app: &mut SheetApp, ctx: &egui::Context, draw: Draw) -> egui::FullOutput {
        for _ in 0..5 { let _ = frame(app, ctx, draw, vec![]); }
        frame(app, ctx, draw, vec![])
    }

    fn mouse(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton { pos, pressed, button: PointerButton::Primary, modifiers: Modifiers::NONE }
    }

    fn click(app: &mut SheetApp, ctx: &egui::Context, draw: Draw, pos: Pos2) {
        let _ = frame(app, ctx, draw, vec![Event::PointerMoved(pos)]);
        for down in [true, false] { let _ = frame(app, ctx, draw, vec![mouse(pos, down)]); }
    }

    fn label(app: &mut SheetApp, ctx: &egui::Context, draw: Draw, zh: &str, en: &str) {
        fn find(shape: &Shape, zh: &str, en: &str) -> Option<Pos2> {
            match shape {
                Shape::Text(t) if t.galley.text() == zh || t.galley.text() == en =>
                    Some(t.pos + t.galley.size() * 0.5),
                Shape::Vec(v) => v.iter().find_map(|s| find(s, zh, en)),
                _ => None,
            }
        }
        let out = quiet(app, ctx, draw);
        let pos = out.shapes.iter().find_map(|s| find(&s.shape, zh, en))
            .unwrap_or_else(|| panic!("missing control {zh} / {en}"));
        click(app, ctx, draw, pos);
    }

    fn visible(right: f32) -> Rect {
        Rect::from_min_max(pos2(100., 100.), pos2(right, 600.))
    }

    fn drag(app: &mut SheetApp, ctx: &egui::Context, from: f32, to: f32) {
        let draw = SheetApp::draw_modern_pivot_slicers;
        let _ = quiet(app, ctx, draw);
        let (start, end) = (pos2(from, 174.), pos2(to, 174.));
        let original = app.wb.pivots.clone();
        let history = app.undo.depth();
        let _ = frame(app, ctx, draw, vec![Event::PointerMoved(start)]);
        let _ = frame(app, ctx, draw, vec![mouse(start, true)]);
        let _ = frame(app, ctx, draw, vec![Event::PointerMoved(end)]);
        assert!(app.pivot_ui.slicer_drag_before.is_some());
        let draft = app.pivot_ui.slicer_drag_before.as_ref().unwrap();
        assert_eq!(draft.preview_position(), [to - 24., 160.]);
        assert_eq!(app.wb.pivots, original, "held previews cannot leak into another save or undo");
        assert_eq!(app.undo.depth(), history);
        let _ = frame(app, ctx, draw, vec![mouse(end, false)]);
        let _ = quiet(app, ctx, draw);
        assert!(app.pivot_ui.slicer_drag_before.is_none());
        assert_eq!(app.wb.pivots[0].options.slicers[0].pos, [to - 24., 160.]);
        assert_eq!(app.undo.depth(), (history.0 + 1, 0));
    }

    fn verify_amount(book: &Workbook, east_only: bool) {
        let p = book.pivots.iter().find(|p| p.name == "Another").unwrap();
        let expected = Value::Number(if east_only { 100. } else { 300. });
        let rows = if east_only { 1 } else { 2 };
        let keep = slicer_ui::slicer_active_keep(p, 0);
        if east_only { assert_eq!(keep, ["East"]); } else { assert!(keep.is_empty()); }
        let report = book.sheet(p.target_sheet);
        assert_eq!(report.value(p.rect.2, p.rect.3), expected);
        let title = report.value(0, 4);
        if east_only {
            assert_eq!(title, Value::Text("East".into()));
        } else {
            assert!(matches!(title, Value::Text(t) if matches!(t.as_ref(), "(全部)" | "(All)")));
        }
        let computed = compute_table_with_styles(book.sheet(0), &book.styles, p);
        assert_eq!(computed.meta.matched_row_count, rows);
        assert_eq!(p.last_meta.matched_row_count, rows);
        assert_eq!(computed.grid.rows.last().and_then(|r| r.last()), Some(&expected));
    }

    #[test]
    fn releasing_outside_grid_does_not_restore_another_reports_old_filter_on_undo() {
        let env = TestEnv::new("input-slicer-offscreen");
        for dest in [350., 850.] {
            let (ctx, mut app) = books(&env, true);
            verify_amount(&app.wb, true);
            let other = app.wb.pivots[1].id;
            app.pivot_ui.last_grid_origin = Some((0., 0., 1., visible(700.)));
            drag(&mut app, &ctx, 184., dest);
            let first = app.wb.pivots[0].options.slicers[0].pos;
            let first_depth = app.undo.depth().0;
            let restored = first == [160., 160.];
            if restored {
                assert!(dest > 700., "an in-grid drag must commit");
            } else {
                assert_eq!(first, [dest - 24., 160.]);
            }
            verify_amount(&app.wb, true);
            app.sel = (3, 3);
            app.sel_end = app.sel;
            app.pivot_ui.active_pivot_id = Some(other);
            assert!(app.run_pivot_command("PivotClearFilters"));
            settle(&mut app);
            verify_amount(&app.wb, false);
            assert_eq!(app.undo.depth(), (first_depth + 1, 0));
            app.pivot_ui.last_grid_origin = Some((0., 0., 1., visible(1400.)));
            let start = first[0] + 24.;
            drag(&mut app, &ctx, start, start + 90.);
            assert_eq!(app.wb.pivots[0].options.slicers[0].pos[0], first[0] + 90.);
            assert_eq!(app.undo.depth(), (first_depth + 2, 0));
            assert!(app.apply_undo(false));
            settle(&mut app);
            assert_eq!(app.undo.depth(), (first_depth + 1, 1));
            assert_eq!(app.wb.pivots[0].options.slicers[0].pos, first);
            verify_amount(&app.wb, false);
            let path = env.path(&format!("released-{dest}.xlsx"));
            xlsx::save_atomic(&path, &app.wb).unwrap();
            verify_amount(&xlsx::load(&path).unwrap(), false);
            // Even when an earlier fix prevents the old model leaking, a retained drag still needs an undo.
            assert_eq!(first_depth, usize::from(!restored));
            assert!(app.apply_undo(false));
            settle(&mut app);
            verify_amount(&app.wb, true);
            if !restored {
                assert!(app.apply_undo(false));
                assert_eq!(app.wb.pivots[0].options.slicers[0].pos, [160., 160.]);
            }
        }
    }

    #[test]
    fn offscreen_slicer_move_obeys_escape_and_the_original_release_point() {
        let env = TestEnv::new("input-slicer-release");
        for mode in ["escape", "blocked", "replaced", "release"] {
            let (ctx, mut app) = books(&env, false);
            let draw = SheetApp::draw_modern_pivot_slicers;
            app.pivot_ui.last_grid_origin = Some((0., 0., 1., visible(700.)));
            let _ = quiet(&mut app, &ctx, draw);
            let before = app.wb.pivots.clone();
            let dirty = app.wb.dirty;
            let start = pos2(184., 174.);
            let outside = pos2(850., 174.);
            let end = pos2(910., 184.);
            for ev in [Event::PointerMoved(start), mouse(start, true), Event::PointerMoved(outside)] {
                let _ = frame(&mut app, &ctx, draw, vec![ev]);
            }
            let _ = quiet(&mut app, &ctx, draw);
            let draft = app.pivot_ui.slicer_drag_before.as_ref().unwrap();
            assert_eq!(draft.preview_position(), [826., 160.]);
            assert_eq!(app.wb.pivots, before);
            assert_eq!(app.undo.depth(), (0, 0));
            if mode == "escape" {
                let _ = frame(&mut app, &ctx, draw, vec![Event::Key {
                    key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false,
                    modifiers: Modifiers::NONE,
                }]);
                assert!(!ctx.input(|i| i.key_pressed(egui::Key::Escape)));
            } else if mode == "blocked" {
                app.chrome.dialog_modal = true;
            } else if mode == "replaced" {
                app.wb.pivots[0].options.slicers[0].pos = [500., 160.];
            }
            let prior = app.wb.pivots.clone();
            let _ = frame(&mut app, &ctx, draw, vec![
                Event::PointerMoved(end), mouse(end, false), Event::PointerMoved(start),
            ]);
            assert!(app.pivot_ui.slicer_drag_before.is_none());
            if mode == "release" {
                assert_eq!(app.wb.pivots[0].options.slicers[0].pos, [886., 170.]);
                assert_eq!(app.undo.depth(), (1, 0));
                assert!(app.apply_undo(false));
                assert_eq!(app.wb.pivots[0].options.slicers[0].pos, [160., 160.]);
            } else {
                assert_eq!(app.undo.depth(), (0, 0), "{mode}");
                assert_eq!(app.wb.pivots, prior, "{mode}");
                assert_eq!(app.wb.dirty, dirty, "{mode}");
            }
        }
    }

    #[test]
    fn half_zoom_clipping_agrees_with_the_actual_slicer_card_width() {
        let env = TestEnv::new("input-slicer-half-zoom");
        let (ctx, mut app) = books(&env, false);
        let p = &app.wb.pivots[0];
        let area = egui::Id::new(("modern_slicer", p.id, p.options.slicers[0].id));
        let draw = SheetApp::draw_modern_pivot_slicers;
        let grid = visible(700.);
        app.pivot_ui.last_grid_origin = Some((100., 100., 0.5, grid));
        let _ = quiet(&mut app, &ctx, draw);
        let actual_width = ctx.memory(|m| m.area_rect(area)).unwrap().width();
        assert!(actual_width > 0.);
        for ox in [-90., -110., -240.] {
            let left = ox + 160. * 0.5;
            app.pivot_ui.last_grid_origin = Some((ox, 100., 0.5, grid));
            let _ = quiet(&mut app, &ctx, draw);
            assert_eq!(app.pivot_ui.last_slicer_rendered_rows > 0, left + actual_width > grid.left(),
                "ox={ox} left={left} width={actual_width}");
            assert!(app.pivot_ui.slicer_drag_before.is_none());
            assert_eq!(app.undo.depth(), (0, 0));
        }
    }

    #[test]
    fn connection_child_returns_to_the_same_unsaved_slicer_title() {
        let env = TestEnv::new("input-slicer-settings");
        for mode in ["direct", "cancel", "accept", "close"] {
            let (ctx, mut app) = books(&env, false);
            let host = app.wb.pivots[0].id;
            let sid = app.wb.pivots[0].options.slicers[0].id;
            let draw = SheetApp::draw_modern_pivot_slicers;
            let _ = quiet(&mut app, &ctx, draw);
            click(&mut app, &ctx, draw, pos2(349., 175.));
            assert!(app.pivot_ui.slicer_settings_dialog.is_some());
            let parent = SheetApp::draw_pivot_slicer_settings_dialog;
            label(&mut app, &ctx, parent, "Region", "Region");
            let _ = frame(&mut app, &ctx, parent, vec![Event::Text("Revised".into())]);
            assert_eq!(app.pivot_ui.slicer_settings_dialog.as_ref().unwrap().title, "Revised");
            assert_eq!(app.wb.pivots[0].options.slicers[0].title, "Region");
            if mode != "direct" {
                label(&mut app, &ctx, parent, "管理报表连接…", "Manage Report Connections…");
                let child = SheetApp::draw_pivot_report_connections_dialog;
                let _ = quiet(&mut app, &ctx, child);
                let dlg = app.pivot_ui.report_connections_dialog.as_ref().unwrap();
                assert_eq!((dlg.host_pivot_id, dlg.slicer_id), (host, sid));
                match mode {
                    "accept" => label(&mut app, &ctx, child, "确定", "OK"),
                    "cancel" => label(&mut app, &ctx, child, "取消", "Cancel"),
                    _ => {
                        let caption = if crate::i18n::is_en() {
                            format!("Report Connections ({})", dlg.slicer_title)
                        } else {
                            format!("报表连接（{}）", dlg.slicer_title)
                        };
                        let id = egui::Id::new(("dlgwin", &caption)).with("close");
                        let pos = ctx.read_response(id).expect("title-bar close button").rect.center();
                        click(&mut app, &ctx, child, pos);
                    }
                }
                settle(&mut app);
                assert!(app.pivot_ui.report_connections_dialog.is_none());
                let _ = quiet(&mut app, &ctx, parent);
                let restored = app.pivot_ui.slicer_settings_dialog.as_ref().expect("settings draft lost");
                assert_eq!((restored.pivot_id, restored.slicer_id), (host, sid));
                assert_eq!(restored.title, "Revised");
                assert_eq!(app.wb.pivots[0].options.slicers[0].title, "Region");
            }
            let depth = app.undo.depth().0;
            label(&mut app, &ctx, parent, "确定", "OK");
            settle(&mut app);
            assert!(app.pivot_ui.slicer_settings_dialog.is_none());
            assert_eq!(app.wb.pivots[0].options.slicers[0].title, "Revised");
            assert_eq!(app.undo.depth(), (depth + 1, 0));
            assert!(app.apply_undo(false));
            assert_eq!(app.wb.pivots[0].options.slicers[0].title, "Region");
        }
    }
}

fn insertion_with_pending_edit(pages: bool, mode: &str) {
    use egui::{Event, Key, Modifiers};
    use sheetcore::{
        dv::{DataValidation, DvKind, DvStyle},
        xlsx,
    };
    use std::time::{Duration, Instant};
    let env = TestEnv::new("pivot-insert-pending");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("workbook.xlsx");
    env.sc("SC_SAVE_AS", path.to_str().unwrap());
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut a = report_app(false);
    a.doc.collab.auto_share = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.backup_enabled = false;
    a.app.prefs.name_onboarded = true;
    a.app.autosave = false;
    a.wb.sheets.push(Sheet::new("Later"));
    let id = a.wb.pivots[0].id;
    let src = a.wb.sheet_mut(0);
    src.set(0, 2, text("Area"));
    for r in 1..=8001 {
        src.set(r, 0, text("Sales"));
        src.set(r, 1, number(r as f64));
        src.set(r, 2, text(if r % 2 == 0 { "West" } else { "East" }));
    }
    let (owner, target) = if pages { (1, (15, 7)) } else { (2, (3, 1)) };
    let original = a.wb.sheet(owner).identity;
    if mode != "commit" {
        a.wb.sheet_mut(owner).dv.push(DataValidation {
            kind: DvKind::Whole,
            f1: "1".into(),
            f2: "10".into(),
            error_style: if mode == "stop" {
                DvStyle::Stop
            } else {
                DvStyle::Warning
            },
            show_error: true,
            ranges: vec![(target.0, target.1, target.0, target.1)],
            ..Default::default()
        });
    }
    let p = &mut a.wb.pivots[0];
    p.spec.source = (0, 0, 8001, 2);
    p.options.auto_expand_source = false;
    if pages {
        p.spec.filters = vec![FilterField {
            col: 2,
            keep: vec![],
        }];
    }
    p.ensure_ext_synced();
    assert!(a.recompute_pivot_by_id_checked(id, "setup", false));
    let start = Instant::now();
    let tick = || {
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(3));
    };
    while a.pivot_ui.bg_rx.is_some() {
        a.poll_pivot_model_bg();
        tick();
    }
    let v = &a.wb.pivots[0];
    let r = v
        .last_meta
        .row_kinds
        .iter()
        .position(|k| *k == PivotRowKind::Detail)
        .unwrap() as u32
        + v.anchor.0;
    let c = v.anchor.1 + v.last_meta.row_label_cols;
    a.sel = (r, c);
    a.sel_end = a.sel;
    let frame = |a: &mut SheetApp, events: Vec<Event>| {
        let mut f = eframe::Frame::_new_kittest();
        let modifiers = events
            .iter()
            .find_map(|e| match e {
                Event::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default();
        let _ = ctx.run(
            egui::RawInput {
                events,
                modifiers,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1580., 980.))),
                ..Default::default()
            },
            |c| eframe::App::update(a, c, &mut f),
        );
    };
    let key = |a: &mut SheetApp, key: Key| {
        for pressed in [true, false] {
            let modifiers = if key == Key::S {
                Modifiers::CTRL | Modifiers::COMMAND
            } else {
                Modifiers::NONE
            };
            frame(
                a,
                vec![Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed,
                    repeat: false,
                    modifiers,
                }],
            );
        }
    };
    for _ in 0..3 {
        frame(&mut a, vec![]);
    }
    if pages {
        a.show_pivot_filter_pages(id, 2).unwrap();
    } else {
        assert!(a.try_drill_down_pivot_at(r, c));
        assert!(a.switch_sheet_view(owner));
    }
    a.sel = target;
    a.sel_end = target;
    assert_eq!(a.wb.sheet(a.sheet_idx).identity, original);
    let before = a.undo.depth();
    // Delay delivery, not the worker. Never manufacture a successful payload.
    macro_rules! deliver_after_typing {
        ($rx:ident) => {{
            let live = a.pivot_ui.$rx.take().expect("real asynchronous insert");
            let (tx, rx) = std::sync::mpsc::channel();
            a.pivot_ui.$rx = Some(rx);
            frame(&mut a, vec![Event::Text("887".into())]);
            assert_eq!(a.editing.as_ref().unwrap().buf, "887");
            if mode != "commit" {
                assert!(!a.commit_edit(None));
            }
            if mode == "warn" {
                assert!(a.editor.dv_alert.is_some());
            }
            if mode == "stop" {
                assert!(a.editing.as_ref().unwrap().dv_error.is_some());
            }
            assert!(
                tx.send(live.recv_timeout(Duration::from_secs(15)).unwrap())
                    .is_ok()
            );
            frame(&mut a, vec![]);
        }};
    }
    if pages {
        deliver_after_typing!(bg_filter_pages_rx);
    } else {
        deliver_after_typing!(bg_drill_rx);
    }
    assert_eq!(a.wb.sheets.len(), 3);
    assert_eq!(a.wb.sheet(a.sheet_idx).identity, original);
    assert_eq!(a.undo.depth(), before);
    assert_eq!(a.wb.sheet(owner).value(target.0, target.1), Value::Empty);
    if mode == "warn" {
        assert_eq!(a.editor.dv_alert.as_ref().unwrap().buf, "887");
        key(&mut a, Key::Escape);
        assert!(a.editor.dv_alert.is_none());
    } else {
        assert_eq!(a.editing.as_ref().unwrap().buf, "887");
        key(
            &mut a,
            if mode == "stop" {
                Key::Escape
            } else {
                Key::Enter
            },
        );
    }
    assert!(a.editing.is_none());
    while a.pivot_ui.bg_filter_pages_rx.is_some() || a.pivot_ui.bg_drill_rx.is_some() {
        frame(&mut a, vec![]);
        tick();
    }
    if mode == "commit" {
        // The foreground edit invalidates the old generation. The user can
        // retry explicitly, with the new amount and an up-to-date source.
        assert_eq!(a.wb.sheets.len(), 3);
        assert_eq!(a.wb.sheet(owner).value(target.0, target.1), Value::Number(887.));
        assert!(a.status.contains("重试") || a.status.contains("retry"), "{}", a.status);
        assert!(a.switch_sheet_view(1));
        a.sel = (r, c);
        a.sel_end = a.sel;
        if pages {
            a.show_pivot_filter_pages(id, 2).unwrap();
        } else {
            assert!(a.try_drill_down_pivot_at(r, c));
        }
        while a.pivot_ui.bg_filter_pages_rx.is_some() || a.pivot_ui.bg_drill_rx.is_some() {
            frame(&mut a, vec![]);
            tick();
        }
    }
    for _ in 0..3 {
        frame(&mut a, vec![]);
    }
    let check = |wb: &sheetcore::Workbook| {
        let name = if pages { "Report" } else { "Later" };
        let sh = wb.sheets.iter().find(|sh| sh.name() == name).unwrap();
        let expected = if mode == "commit" {
            Value::Number(887.)
        } else {
            Value::Empty
        };
        assert_eq!(sh.value(target.0, target.1), expected, "{name} {mode}");
        assert_eq!(wb.sheet(0).value(3, 1), Value::Number(3.));
        assert!(
            wb.sheets
                .iter()
                .filter(|s| s.name() != name)
                .all(|s| s.value(target.0, target.1) != Value::Number(887.))
        );
        if pages {
            assert_eq!(wb.sheets.len(), 5);
            for label in ["East", "West"] {
                let page = wb.sheets.iter().find(|s| s.name().contains(label)).unwrap();
                assert_eq!(page.value(15, 7), Value::Empty);
            }
        } else {
            assert_eq!(wb.sheets.len(), 4);
            let details = wb
                .sheets
                .iter()
                .find(|s| !matches!(s.name(), "Data" | "Report" | "Later"))
                .unwrap();
            assert_eq!(details.value(3, 1), Value::Number(3.));
        }
    };
    check(&a.wb);
    key(&mut a, Key::S);
    while a.has_pending_save() || a.tasks.busy || a.wb.dirty {
        frame(&mut a, vec![]);
        tick();
    }
    assert_eq!(a.wb.path.as_deref(), Some(path.as_path()));
    check(&xlsx::load(&path).unwrap());
}

#[test]
fn filter_pages_do_not_take_a_report_draft_or_its_validation_decision() {
    for mode in ["commit", "warn", "stop"] {
        insertion_with_pending_edit(true, mode);
    }
}

#[test]
fn drilling_down_does_not_take_a_later_sheet_draft_or_overwrite_the_detail() {
    for mode in ["commit", "warn", "stop"] {
        insertion_with_pending_edit(false, mode);
    }
}

use crate::test_env::FixtureSheets as _;

#[test]
fn pivot_date_calculated_field_keeps_epoch_across_two_refreshes() {
    use crate::open_formula_tests::recalc_receipts::{
        edit, finish_calculation, finish_save, offline_open,
    };
    use sheetcore::{model::DateSystem, xlsx};
    let env = TestEnv::new("m2-pivot-epoch");
    env.sc("SC_AUTO_SHARE", "0");
    for (ds, day0, tag) in [
        (DateSystem::D1900, 45658., "1900"),
        (DateSystem::D1904, 44196., "1904"),
    ] {
        let mut a = report_app(false);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        a.wb.date_system = ds;
        let p = &mut a.wb.pivots[0];
        let id = p.id;
        p.options.auto_expand_source = false;
        p.options.calc_fields = vec![("NextDay".into(), "DATE(2025,1,1)+Amount".into())];
        p.ensure_ext_synced();
        a.wb.fixture_sheet_mut(0)
            .set(1, 2, formula("=DATE(2025,1,1)+B2"));
        a.recalc_all_and_deps_adaptive();
        finish_calculation(&mut a, &ctx);
        assert!(
            a.recompute_pivot_by_id_checked(id, "seed", false),
            "{}",
            a.status
        );
        let check = |w: &sheetcore::Workbook, n: f64| {
            assert_eq!(w.date_system, ds);
            assert_eq!(w.pivots.len(), 1);
            assert_eq!(w.pivots[0].options.calc_fields.len(), 1);
            for si in [0, 1] {
                assert_eq!(w.sheet(si).value(1, 1), Value::Number(n));
                assert_eq!(
                    w.sheet(si).value(1, 2),
                    Value::Number(day0 + n),
                    "sheet {si} {ds:?}"
                );
            }
        };
        check(&a.wb, 100.);
        edit(&mut a, 0, 12, 10, "39");
        finish_calculation(&mut a, &ctx);
        check(&a.wb, 100.);
        let update = |a: &mut SheetApp, ctx: &egui::Context, amount: &str, pass: u32| {
            let before = a.wb.sheet(1).value(1, 2);
            edit(a, 0, 1, 1, amount);
            finish_calculation(a, ctx);
            assert_eq!(a.wb.sheet(1).value(1, 2), before);
            a.sheet_idx = 1;
            a.sel = (1, 1);
            a.sel_end = a.sel;
            let modifiers = egui::Modifiers {
                alt: true,
                ..Default::default()
            };
            for pressed in [true, false] {
                let raw = egui::RawInput {
                    modifiers,
                    events: vec![egui::Event::Key {
                        key: egui::Key::F5,
                        physical_key: Some(egui::Key::F5),
                        pressed,
                        repeat: false,
                        modifiers,
                    }],
                    ..Default::default()
                };
                let _ = ctx.run(raw, |ctx| a.handle_keys(ctx));
            }
            assert!(a.dialogs.cell_sheet.goto_dlg.is_none());
            assert!(a.pivot_ui.bg_rx.is_none());
            finish_calculation(a, ctx);
            let n = amount.parse::<f64>().unwrap();
            check(&a.wb, n);
            let key = format!("1405-{tag}-{pass}");
            let path = env.path(&format!("{key}.xlsx"));
            env.sc("SC_SAVE_AS", path.to_str().unwrap());
            assert!(a.command_exec("FileSaveAs", ctx));
            assert!(a.has_pending_save(), "{}", a.status);
            finish_save(a, ctx, &path);
            check(&xlsx::load(&path).unwrap(), n);
            env.retain_xlsx(&key, &path);
            path
        };
        let first = update(&mut a, &ctx, "1", 1);
        drop(a);
        let (mut fresh, ctx) = offline_open(&first);
        check(&fresh.wb, 1.);
        // Save a fresh, unrelated edit without ever requesting another pivot refresh.
        edit(&mut fresh, 0, 12, 10, "40");
        finish_calculation(&mut fresh, &ctx);
        check(&fresh.wb, 1.);
        let control = env.path(&format!("1405-{tag}-control.xlsx"));
        env.sc("SC_SAVE_AS", control.to_str().unwrap());
        assert!(fresh.command_exec("FileSaveAs", &ctx));
        assert!(fresh.has_pending_save());
        finish_save(&mut fresh, &ctx, &control);
        check(&xlsx::load(&control).unwrap(), 1.);
        env.retain_xlsx(&format!("1405-{tag}-control"), &control);
        let second = update(&mut fresh, &ctx, "2", 2);
        drop(fresh);
        let (final_book, _) = offline_open(&second);
        check(&final_book.wb, 2.);
    }
}

#[test] // #1053
fn error_badge_conversion_rechecks_current_report_output() {
    let env = TestEnv::new("m2x04-code");
    env.sc("SC_AUTO_SHARE", "0");
    for report in [false, true] {
        let mut a = report_app(false);
        a.doc.collab.auto_share = false;
        crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).set(1, 0, text("001"));
        let id = a.wb.pivots[0].id;
        a.recompute_pivot_by_id(id, "prepare", false);
        let r = if report { 1 } else { 12 };
        if !report {
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 1).set(r, 0, text("001"));
        }
        assert_eq!(a.sheet_idx, 1);
        crate::cell_shift_band_tests::select(&mut a, (r, 0, r, 0));
        assert_eq!(a.wb.sheet(1).value(r, 0), Value::text("001"));
        let before = (a.doc_gen, a.undo.depth(), a.wb.dirty);
        let count = a.convert_selection_text_to_numbers();
        if report {
            assert_eq!(count, 0);
            assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), before);
        } else {
            assert_eq!(count, 1);
            assert_eq!(a.wb.sheet(1).value(r, 0), Value::Number(1.));
            assert!(a.apply_undo(false));
        }
        assert_eq!(a.wb.sheet(1).value(r, 0), Value::text("001"));
        assert_eq!(a.wb.sheet(0).value(1, 0), Value::text("001"));
    }
}

#[test]
fn m314x_save_queued_after_undo_waits_for_that_undo_while_a_draft_is_open() {
    let env = TestEnv::new("m314x-undo-before-save");
    env.sc("SC_AUTO_SHARE", "0");
    // Undo then save, the draft cancelled or committed; and the reverse order, where the save
    // rightly holds the refreshed report.
    for (name, undo_first, commit, expected) in [
        ("cancel", true, false, 100.),
        ("commit", true, true, 8300.),
        ("save-first", false, false, 8300.),
    ] {
        let path = env.path(&format!("{name}.xlsx"));
        let mut app = two_reports_with_pending_source_growth(true);
        app.app.autosave = false;
        app.app.prefs.backup_enabled = false;
        app.doc.collab.auto_share = false;
        app.wb.path = Some(path.clone());
        let (tx, done) = held_refresh(&mut app);
        if undo_first {
            app.do_undo(false);
            app.save(false);
        } else {
            app.save(false);
            app.do_undo(false);
        }
        assert!(app.pivot_ui.save_after_refresh.is_some(), "{name}");
        app.sel = (15, 7);
        app.sel_end = app.sel;
        app.begin_edit(Some("777".into()));
        tx.send(done).unwrap();
        let pump = |app: &mut SheetApp, until: &dyn Fn(&SheetApp) -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !until(app) {
                app.poll_pivot_model_bg();
                app.poll_save();
                assert!(std::time::Instant::now() < deadline, "{name}: {}", app.status);
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
        };
        pump(&mut app, &|a| a.pivot_ui.bg_rx.is_none());
        if undo_first {
            for _ in 0..20 {
                app.poll_pivot_model_bg();
                app.poll_save();
            }
            assert!(!path.exists() && !app.tasks.saving.is_some(), "{name}: saved before the undo");
            assert!(app.pivot_ui.save_after_refresh.is_some(), "{name}");
            assert_eq!(app.editing.as_ref().unwrap().buf, "777");
        }
        if commit {
            assert!(app.commit_edit(None));
        } else if undo_first {
            app.cancel_edit();
        }
        pump(&mut app, &|a| path.exists() && !a.has_pending_save() && a.pivot_ui.save_after_refresh.is_none());
        let disk = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(disk.sheet(1).value(2, 1), Value::Number(expected), "{name}: {}", app.status);
        assert_eq!(
            disk.sheet(1).value(15, 7),
            if commit { Value::Number(777.) } else { Value::Empty },
            "{name}"
        );
        if undo_first {
            assert_eq!(total(&app), Value::Number(expected), "{name}");
            assert!(!app.wb.dirty && app.doc.calc.waiting_undo.is_empty(), "{name}: {}", app.status);
        } else {
            app.cancel_edit();
            app.poll_pivot_model_bg();
            assert_eq!(total(&app), Value::Number(100.));
            assert!(app.wb.dirty);
        }
    }
}

#[test]
fn m314x_save_pressed_during_the_draft_still_runs_the_earlier_undo_first() {
    let env = TestEnv::new("m314x-undo-then-late-save");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("late.xlsx");
    let mut app = two_reports_with_pending_source_growth(true);
    app.app.autosave = false;
    app.app.prefs.backup_enabled = false;
    app.doc.collab.auto_share = false;
    app.wb.path = Some(path.clone());
    let (tx, done) = held_refresh(&mut app);
    app.do_undo(false);
    // Reopening an empty cell and leaving it unchanged adds no history of its own.
    app.sel = (15, 7);
    app.sel_end = app.sel;
    app.begin_edit(None);
    tx.send(done).unwrap();
    app.poll_pivot_model_bg();
    assert_eq!((total(&app), app.doc.calc.waiting_undo.len()), (Value::Number(8300.), 1));
    app.save(false);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !path.exists() || app.has_pending_save() {
        app.poll_pivot_model_bg();
        app.poll_save();
        assert!(std::time::Instant::now() < deadline, "{}", app.status);
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(1).value(2, 1), Value::Number(100.));
    assert_eq!(total(&app), Value::Number(100.));
}

#[test]
fn m314x_undo_of_a_rejected_refresh_keeps_the_earlier_edit_and_the_reason() {
    let env = TestEnv::new("m314x-refused-refresh");
    env.sc("SC_AUTO_SHARE", "0");
    for (blocked, deliver_first) in [(true, false), (true, true), (false, false)] {
        let mut app = two_reports_with_pending_source_growth(false);
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.wb.pivots.truncate(1);
        app.wb.pivots[0].spec.source.2 = 8001;
        // A new group makes the report grow one row, onto the cell below it.
        app.wb.sheet_mut(0).set(2, 0, text("West"));
        let below = app.wb.pivots[0].rect.2 + 1;
        for (r, c) in (0..40).flat_map(|r| (3..13).map(move |c| (r, c))) {
            app.wb.sheet_mut(1).remove(r, c);
        }
        if blocked {
            type_at(&mut app, (below, 1), "711");
        }
        type_at(&mut app, (4, 9), "333");
        let prior = (app.undo.depth(), app.undo.top_undo_id());
        let (tx, done) = held_refresh(&mut app);
        assert!(done.record_undo);
        if deliver_first {
            tx.send(done).unwrap();
            app.do_undo(false);
        } else {
            app.do_undo(false);
            assert_eq!(app.doc.calc.waiting_undo.len(), 1);
            tx.send(done).unwrap();
        }
        app.poll_pivot_model_bg();
        assert!(app.doc.calc.waiting_undo.is_empty());
        assert_eq!(app.wb.sheet(1).value(4, 9), Value::Number(333.), "{blocked} {deliver_first}: {}", app.status);
        if blocked {
            assert_eq!((app.undo.depth(), app.undo.top_undo_id()), prior);
            assert_eq!(app.wb.sheet(1).value(below, 1), Value::Number(711.));
            assert!(app.status.contains("没有撤销之前的编辑"), "{}", app.status);
            assert!(app.status.chars().count() > 25, "the reason is gone: {}", app.status);
            // A fresh request is an ordinary undo again.
            app.do_undo(false);
            assert_eq!(app.wb.sheet(1).value(4, 9), Value::Empty);
        } else {
            assert_eq!(app.undo.depth(), ((prior.0).0, 1), "{}", app.status);
        }
    }
}

#[cfg(test)]
mod m3x_e_move {
    use super::*;

    use crate::test_env::FixtureSheets as _;
    #[test]
    fn m3x605_pivot_move_keeps_hidden_destination_notes_or_rejects_before_moving() {
        let env = TestEnv::new("m3x605");
        for mode in ["visible", "manual", "filtered"] {
            let mut a = report_app(false);
            let mut dest = Sheet::new("Destination");
            if mode == "filtered" {
                dest.hidden_rows.insert(5);
            }
            if mode == "manual" {
                dest.hidden_rows_user.insert(5);
            }
            a.wb.sheets.push(dest);
            let key = sheetcore::CellRef::new(1, 0);
            let sh = a.wb.fixture_sheet_mut(1);
            sh.notes.insert(
                key,
                sheetcore::notes::Note { r: 1, c: 0, text: "Memo".into(), author: "A".into() },
            );
            sh.notes_dirty = true;
            let check = |w: &sheetcore::Workbook, moved: bool| {
                let (si, row, col) = if moved { (2, 5, 3) } else { (1, 1, 0) };
                assert_eq!(w.pivots[0].target_sheet, si);
                let sh = w.sheet(si);
                assert_eq!(sh.value(row, col), Value::Text("North".into()));
                let note = &sh.notes[&sheetcore::CellRef::new(row, col)];
                assert_eq!(note.text, "Memo");
                assert_eq!(note.author, "A");
                let (other, r, c) = if moved { (1, 1, 0) } else { (2, 5, 3) };
                assert!(w.sheet(other).notes.get(&sheetcore::CellRef::new(r, c)).is_none());
                assert_eq!(w.sheet(other).value(r, c), Value::Empty);
            };
            check(&a.wb, false);
            let old = (a.undo.depth(), a.doc_gen, a.wb.dirty);
            a.sel = (0, 0);
            a.sel_end = a.sel;
            a.run_pivot_command("PivotMove");
            let mut w = a.pivot_ui.create_wizard.take().unwrap();
            w.dest_new_sheet = false;
            w.dest_cell_text = "Destination!D5".into();
            let moved = match a.try_create_pivot_from_plan(&w, None) {
                Ok(_) => true,
                Err(e) => {
                    assert_eq!(mode, "filtered", "{e}");
                    assert!(!e.is_empty());
                    assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), old);
                    false
                }
            };
            check(&a.wb, moved);
            let p = env.path(&format!("memo-{mode}.xlsx"));
            sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
            check(&sheetcore::xlsx::load(&p).unwrap(), moved);
            if moved {
                a.do_undo(false);
                check(&a.wb, false);
                a.do_undo(true);
                check(&a.wb, true);
            }
        }
    }
}

#[cfg(test)]
mod m3x_h_slicer {

    use super::*;
    use crate::test_env::FixtureSheets as _;
    use std::time::{Duration, Instant};
    fn fresh() -> (egui::Context, Box<SheetApp>) {
        let ctx = eframe::egui::Context::default();
        let mk = || {
            let mut p = crate::ui_prefs::UiPrefs::default();
            p.user_name = "synthetic".into();
            let mut app = crate::SheetApp::new_with_prefs(&ctx, None, Some(p));
            app.workspace.detached_canvas = false;
            app
        };

        crate::install_fonts(&ctx);
        let mut a = mk();
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        assert!(a.net.is_none() && !a.doc.audit.audit_state.tracking_active(&a.wb));
        a.wb.sheets.truncate(1);
        a.wb.fixture_sheet_mut(0).name = "Data".into();
        a.wb.sheets.push(Sheet::new("Report"));
        a.sheet_idx = 1;
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.app.prefs.backup_enabled = false;
        (ctx, a)
    }
    fn val(col: u32) -> ValueField {
        ValueField { col, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }
    }
    fn spec(last_row: u32, row_col: u32, val_col: u32) -> PivotSpec2 {
        PivotSpec2 {
            source: (0, 0, last_row, val_col),
            rows: vec![AxisField::plain(row_col)],
            cols: vec![],
            values: vec![val(val_col)],
            filters: vec![],
            layout: PivotLayout::default(),
        }
    }
    fn create(a: &mut SheetApp, n: &str, anchor: (u32, u32), spec: PivotSpec2) -> u64 {
        let mut p =
            PivotTableModel::new(n.into(), "Data".into(), Some(a.wb.sheet(0).identity), 1, anchor, spec);
        p.options.auto_refresh = false;
        p.options.auto_expand_source = false;
        p.ensure_ext_synced();
        let id = p.id;
        a.wb.pivots.push(p);
        id
    }
    fn refresh(a: &mut SheetApp, id: u64) {
        assert!(a.recompute_pivot_by_id_checked(id, "seed", false), "{}", a.status);
        settle(a);
    }
    fn settle(a: &mut SheetApp) {
        let until = Instant::now() + Duration::from_secs(25);
        while !a.pivot_ui.slicer_batches.is_empty()
            || a.pivot_ui.bg_rx.is_some()
            || a.pivot_ui.bg_filter_pages_rx.is_some()
            || a.pivot_ui.bg_drill_rx.is_some()
            || a.has_pending_save()
        {
            a.poll_pivot_model_bg();
            a.poll_save();
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn source(a: &mut SheetApp, n: u32, different: bool) {
        let s = a.wb.fixture_sheet_mut(0);
        for (c, h) in ["Region", "Item", "Amount"].into_iter().enumerate() {
            s.set(0, c as u32, text(h));
        }
        for r in 1..=n {
            s.set(r, 0, text(if r % 2 == 1 { "East" } else { "West" }));
            s.set(r, 1, text(if !different || r % 2 == 1 { "Pen" } else { "Book" }));
            s.set(r, 2, number(if r % 2 == 1 { 100. } else { 200. }));
        }
    }
    fn slicers(a: &mut SheetApp, n: usize, chosen: bool, different: bool) -> (Vec<u64>, u64) {
        source(a, 2, different);
        let ids = (0..n)
            .map(|i| create(a, &format!("Report{}", i + 1), (0, 3 * i as u32), spec(2, 1, 2)))
            .collect::<Vec<_>>();
        let sid = next_pivot_id();
        a.wb.pivots[0].options.slicers.push(PivotSlicerSpec {
            id: sid,
            col: 0,
            title: "Region".into(),
            pos: [160., 160.],
            ..Default::default()
        });
        if chosen {
            slicer_ui::set_slicer_keep_non_intrusive(&mut a.wb.pivots[0], 0, vec!["East".into()]);
        }
        for &id in &ids {
            refresh(a, id);
        }
        a.sel = (1, 0);
        a.sel_end = a.sel;
        (ids, sid)
    }
    fn button(o: &egui::FullOutput, n: &str) -> Option<egui::Pos2> {
        fn walk(s: &egui::Shape, n: &str) -> Option<egui::Pos2> {
            match s {
                egui::Shape::Text(t) if t.galley.text() == n => Some(t.pos + t.galley.size() * 0.5),
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, n)),
                _ => None,
            }
        }
        o.shapes.iter().find_map(|s| walk(&s.shape, n))
    }

    type Paint = fn(&mut SheetApp, &egui::Context);
    fn frame(
        a: &mut SheetApp,
        ctx: &egui::Context,
        paint: Paint,
        ev: Vec<egui::Event>,
    ) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1800., 1300.))),
                events: ev,
                ..Default::default()
            },
            |ctx| paint(a, ctx),
        )
    }
    fn quiet(a: &mut SheetApp, ctx: &egui::Context, paint: Paint) -> egui::FullOutput {
        for _ in 0..5 {
            let _ = frame(a, ctx, paint, vec![]);
        }
        frame(a, ctx, paint, vec![])
    }
    fn mouse(pos: Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        }
    }
    fn click(a: &mut SheetApp, ctx: &egui::Context, paint: Paint, pos: Pos2) {
        let _ = frame(a, ctx, paint, vec![egui::Event::PointerMoved(pos)]);
        let _ = frame(a, ctx, paint, vec![mouse(pos, true)]);
        let _ = frame(a, ctx, paint, vec![mouse(pos, false)]);
    }
    fn label(a: &mut SheetApp, ctx: &egui::Context, paint: Paint, name: &str, en: &str) -> bool {
        let o = quiet(a, ctx, paint);
        if let Some(pos) = button(&o, name).or_else(|| button(&o, en)) {
            click(a, ctx, paint, pos);
            true
        } else {
            let labels = o
                .shapes
                .iter()
                .filter_map(
                    |e| if let egui::Shape::Text(t) = &e.shape { Some(t.galley.text()) } else { None },
                )
                .collect::<Vec<_>>();
            println!("miss={name} labels={labels:?}");
            false
        }
    }
    fn cell(a: &mut SheetApp, s: (u32, u32), v: &str) {
        a.sel = s;
        a.sel_end = a.sel;
        a.begin_edit(Some(v.into()));
    }
    fn move_title(a: &mut SheetApp, ctx: &egui::Context, from: f32, to: f32) {
        let paint = SheetApp::draw_modern_pivot_slicers;
        let _ = quiet(a, ctx, paint);
        let s = egui::pos2(from, 174.);
        let e = egui::pos2(to, 174.);
        let _ = frame(a, ctx, paint, vec![egui::Event::PointerMoved(s)]);
        let _ = frame(a, ctx, paint, vec![mouse(s, true)]);
        let _ = frame(a, ctx, paint, vec![egui::Event::PointerMoved(e)]);
        let _ = frame(a, ctx, paint, vec![mouse(e, false)]);
        let _ = quiet(a, ctx, paint);
    }

    fn totals(w: &sheetcore::Workbook, expected: &[(usize, f64)]) {
        assert_eq!(w.pivots.len(), expected.len());
        for (idx, &(n, v)) in expected.iter().enumerate() {
            let p = w
                .pivots
                .iter()
                .find(|p| p.name == format!("Report{}", idx + 1))
                .expect("all named reports");
            assert_eq!(p.options.slicers.len(), n, "{}", p.name);
            let cp = compute_table_with_styles(w.sheet(0), &w.styles, p);
            cp.check_capacity().unwrap();
            assert_eq!(
                cp.grid.rows.last().and_then(|row| row.last()),
                Some(&Value::Number(v)),
                "{}: recomputation",
                p.name
            );
            assert_eq!(
                w.sheet(p.target_sheet).value(p.rect.2, p.rect.3),
                Value::Number(v),
                "{}: actual grid",
                p.name
            );
        }
    }
    fn disk(env: &TestEnv, a: &SheetApp, stem: &str) -> sheetcore::Workbook {
        let path = env.path(&format!("{stem}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        sheetcore::xlsx::load(&path).unwrap()
    }
    fn close_card(a: &mut SheetApp, ctx: &egui::Context) {
        let paint = SheetApp::draw_modern_pivot_slicers;
        let _ = quiet(a, ctx, paint);
        click(a, ctx, paint, egui::pos2(371., 175.));
        settle(a);
    }

    #[test]
    fn m3x1442_every_delivered_connection_restores_its_own_report_on_undo() {
        let env = TestEnv::new("m3x1442-connect");
        let _ui = env.chinese_controls();
        env.sc("SC_AUTO_SHARE", "0");
        for n in [2usize, 3] {
            let (_ctx, mut a) = fresh();
            let (ids, sid) = slicers(&mut a, n, true, false);
            let snapshot = |a: &SheetApp, active: usize, phase: &str| {
                let mut expected = vec![(0, 300.); n];
                expected[..active].fill((1, 100.));
                totals(&a.wb, &expected);
                totals(&disk(&env, a, &format!("connection-{n}-{phase}-{active}")), &expected);
            };
            snapshot(&a, 1, "seed");
            let before = a.undo.depth().0;
            a.apply_pivot_report_connections(ids[0], sid, &ids);
            settle(&mut a);
            snapshot(&a, n, "connected");
            assert_eq!(a.undo.depth().0, before + n - 1, "one committed refresh per follower");
            for active in (1..n).rev() {
                a.do_undo(false);
                settle(&mut a);
                snapshot(&a, active, "undo");
            }
            assert_eq!(a.undo.depth().0, before);
            for active in 2..=n {
                a.do_undo(true);
                settle(&mut a);
                snapshot(&a, active, "redo");
            }
        }
    }
    #[test]
    fn m3x1442_removal_preserves_the_rejected_follower_and_undo_replays_only_accepted_reports() {
        let env = TestEnv::new("m3x1442-delete");
        let _ui = env.chinese_controls();
        env.sc("SC_AUTO_SHARE", "0");
        for conflict in [false, true] {
            let (ctx, mut a) = fresh();
            let (ids, sid) = slicers(&mut a, 2, true, conflict);
            a.apply_pivot_report_connections(ids[0], sid, &ids);
            settle(&mut a);
            if conflict {
                a.wb.fixture_sheet_mut(1).set(3, 4, text("Reserved"));
            }
            let follower = a.wb.pivots[1].clone();
            let snapshot = |a: &SheetApp, delivered: usize, phase: &str| {
                let mut expected = [(1, 100.); 2];
                expected[..delivered].fill((0, 300.));
                let disk = disk(&env, a, &format!("remove-{conflict}-{phase}-{delivered}"));
                for w in [&a.wb, &disk] {
                    totals(w, &expected);
                    if conflict {
                        assert_eq!(w.sheet(1).value(3, 4), Value::Text("Reserved".into()));
                    }
                }
                if conflict {
                    let p = &a.wb.pivots[1];
                    assert_eq!(p.spec, follower.spec);
                    assert_eq!(p.rect, follower.rect);
                    assert_eq!(p.options, follower.options);
                }
            };
            snapshot(&a, 0, "seed");
            let before = a.undo.depth().0;
            a.status.clear();
            close_card(&mut a, &ctx);
            let delivered = if conflict { 1 } else { 2 };
            if conflict {
                assert!(a.status.contains("1/2"), "{}", a.status);
            }
            assert_eq!(a.undo.depth().0, before + delivered);
            snapshot(&a, delivered, "remove");
            for i in (0..delivered).rev() {
                a.do_undo(false);
                settle(&mut a);
                snapshot(&a, i, "undo");
            }
            assert_eq!(a.undo.depth().0, before);
            for i in 1..=delivered {
                a.do_undo(true);
                settle(&mut a);
                snapshot(&a, i, "redo");
            }
        }
    }
    #[test]
    fn m3x1491_removing_the_only_region_control_matches_the_close_button() {
        let env = TestEnv::new("m3x1491-last");
        let _ui = env.chinese_controls();
        env.sc("SC_AUTO_SHARE", "0");
        for how in ["close", "remove", "unchanged"] {
            let (ctx, mut a) = fresh();
            let (ids, _) = slicers(&mut a, 1, true, false);
            a.pivot_ui.active_pivot_id = Some(ids[0]);
            totals(&a.wb, &[(1, 100.)]);
            if how == "close" {
                close_card(&mut a, &ctx);
            } else {
                a.run_pivot_command("PivotInsertSlicer");
                let paint = SheetApp::draw_pivot_slicer_picker;
                if how == "remove" {
                    assert!(label(&mut a, &ctx, paint, "Region (2 项)", "Region (2 items)"));
                }
                assert!(label(&mut a, &ctx, paint, "确定", "OK"));
                settle(&mut a);
            }
            let result = if how == "unchanged" { [(1, 100.)] } else { [(0, 300.)] };
            totals(&a.wb, &result);
            totals(&disk(&env, &a, how), &result);
            if how != "unchanged" {
                a.do_undo(false);
                settle(&mut a);
                totals(&a.wb, &[(1, 100.)]);
            }
        }
    }
    fn change_control(env: &TestEnv, shared: bool, timeline: bool) {
        let (ctx, mut a) = fresh();
        let n = if shared { 2 } else { 1 };
        let (ids, sid) = slicers(&mut a, n, false, false);
        if timeline {
            let style = a
                .wb
                .styles
                .intern(sheetcore::style::CellStyle { format: "yyyy-mm-dd".into(), ..Default::default() });
            let sh = a.wb.fixture_sheet_mut(0);
            sh.set(0, 0, text("Date"));
            for (r, serial) in [(1, 45672.), (2, 45703.)] {
                sh.set(r, 0, number(serial));
                sh.set_style(r, 0, style);
            }
            let sl = &mut a.wb.pivots[0].options.slicers[0];
            sl.timeline = true;
            sl.title = "Date".into();
            sl.width = 312.;
            sl.height = 138.;
            for &id in &ids {
                refresh(&mut a, id);
            }
        }
        if shared {
            a.apply_pivot_report_connections(ids[0], sid, &ids);
            settle(&mut a);
        }
        cell(&mut a, (15, 7), "777");
        assert!(a.commit_edit(None));
        settle(&mut a);
        let check = |w: &sheetcore::Workbook, changed: bool| {
            assert_eq!(w.sheet(1).value(15, 7), Value::Number(777.));
            assert_eq!(w.pivots.len(), n);
            for p in &w.pivots {
                assert_eq!(p.options.slicers.len(), 1);
                let sl = &p.options.slicers[0];
                assert_eq!(sl.timeline, timeline);
                if timeline {
                    assert_eq!(sl.timeline_level, if changed { 3 } else { 2 }, "{}", p.name);
                } else {
                    let want = if changed { 326. } else { 160. };
                    assert!((sl.pos[0] - want).abs() < 1.1, "{}: {:?}", p.name, sl.pos);
                }
            }
        };
        check(&a.wb, false);
        let old = (a.undo.depth(), a.doc_gen);
        if timeline {
            let paint = SheetApp::draw_modern_pivot_slicers;
            assert!(label(&mut a, &ctx, paint, "月", "Month"));
            assert!(label(&mut a, &ctx, paint, "日", "Day"));
        } else {
            move_title(&mut a, &ctx, 184., 350.);
        }
        settle(&mut a);
        check(&a.wb, true);
        check(&disk(env, &a, &format!("card-{shared}-{timeline}")), true);
        assert_eq!(a.undo.depth().0, old.0.0 + 1);
        assert!(a.doc_gen > old.1);
        a.do_undo(false);
        settle(&mut a);
        check(&a.wb, false);
        a.do_undo(true);
        settle(&mut a);
        check(&a.wb, true);
    }
    #[test]
    fn m3x1490_timeline_level_is_an_edit_and_keeps_the_previous_cell() {
        let env = TestEnv::new("m3x1490-level");
        let _ui = env.chinese_controls();
        env.sc("SC_AUTO_SHARE", "0");
        for timeline in [false, true] {
            change_control(&env, false, timeline);
        }
    }
    #[test]
    fn m3x1493_card_position_and_timeline_are_shared_before_save_and_after_reopen() {
        let env = TestEnv::new("m3x1493-shared");
        let _ui = env.chinese_controls();
        env.sc("SC_AUTO_SHARE", "0");
        for timeline in [false, true] {
            change_control(&env, true, timeline);
        }
    }
}

#[cfg(test)]
mod m5p2c_n1021;

#[cfg(test)]
mod m5p2d_sync;
