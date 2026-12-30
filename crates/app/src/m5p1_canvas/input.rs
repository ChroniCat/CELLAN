#![cfg(test)]
//! 工作组、重复操作、拖入图片与粘贴的按键和焦点回归。

use super::*;
use sheetcore::Sheet;

fn four_sheets(env: &TestEnv, tag: &str) -> PathBuf {
    let path = env.path(&format!("{tag}.xlsx"));
    let mut wb = Workbook::new_blank();
    wb.sheets = ["TabA", "TabB", "TabC", "TabD"].map(Sheet::new).into();
    for (i, sh) in wb.sheets.iter_mut().enumerate() {
        let n = (i + 1) as f64 * 100.0;
        sh.set(0, 1, num(n));
        sh.set(0, 0, if i % 2 == 0 { formula("=B1+1") } else { num(n + 1.0) });
    }
    sheetcore::formula::recalc_all_force(&mut wb);
    xlsx::save_atomic(&path, &wb).unwrap();
    path
}

fn a1(wb: &Workbook) -> Vec<(Option<String>, String)> {
    (0..4).map(|i| cell(wb, i, 0, 0)).collect()
}

#[test]
fn m5p1_543_leaving_the_group_by_keyboard_or_click_edits_only_the_new_group() {
    let env = TestEnv::new("m5p1-543");
    for by_keyboard in [true, false] {
        let path = four_sheets(&env, &format!("group-{by_keyboard}"));
        let mut t = Ui::open(&path);
        let original = a1(&t.a.wb);
        assert_eq!(original[0], (Some("=B1+1".into()), "101".into()));
        t.click_text("TabB", CTRL);
        assert_eq!(t.a.interaction.selected_sheets, [0, 1].into());

        if by_keyboard {
            t.key(Key::PageDown, CTRL, None);
        } else {
            t.click_text("TabC", Modifiers::NONE);
        }
        assert_eq!(t.a.sheet_idx, 2);
        assert!(t.a.interaction.selected_sheets.len() < 2, "TabC is outside the old group");
        t.click_text("TabD", CTRL);
        assert_eq!(t.a.interaction.selected_sheets, [2, 3].into(), "keyboard={by_keyboard}");

        t.key(Key::Num9, Modifiers::NONE, Some("9"));
        t.key(Key::Num1, Modifiers::NONE, Some("1"));
        t.key(Key::Enter, Modifiers::NONE, None);
        t.settle(&path);
        let typed = (None, "91".to_owned());
        let edited = [original[0].clone(), original[1].clone(), typed.clone(), typed];
        assert_eq!(a1(&t.a.wb), edited, "keyboard={by_keyboard}");

        t.key(Key::Z, CTRL, None);
        t.settle(&path);
        assert_eq!(a1(&t.a.wb), original);
        t.key(Key::Y, CTRL, None);
        t.settle(&path);
        assert_eq!(a1(&t.a.wb), edited);
        assert_eq!(a1(&t.save(&path)), edited);
    }
}

#[test]
fn m5p1_543_keyboard_switch_inside_the_group_keeps_it_and_hidden_sheets_are_skipped() {
    let env = TestEnv::new("m5p1-543-inside");
    let path = four_sheets(&env, "inside");
    let mut t = Ui::open(&path);
    t.click_text("TabB", CTRL);
    t.key(Key::PageUp, CTRL, None);
    assert_eq!(t.a.sheet_idx, 0);
    assert_eq!(t.a.interaction.selected_sheets, [0, 1].into(), "both sheets are still grouped");

    // 从组内往回绕到组外最后一张，同样离组。
    t.key(Key::PageUp, CTRL, None);
    assert_eq!(t.a.sheet_idx, 3);
    assert!(t.a.interaction.selected_sheets.len() < 2);
    t.key(Key::Num8, Modifiers::NONE, Some("8"));
    t.key(Key::Enter, Modifiers::NONE, None);
    t.settle(&path);
    assert_eq!(cell(&t.a.wb, 3, 0, 0), (None, "8".into()));
    assert_eq!(cell(&t.a.wb, 0, 0, 0), (Some("=B1+1".into()), "101".into()));
    assert_eq!(cell(&t.a.wb, 1, 0, 0), (None, "201".into()));
}

#[test]
fn m5p1_1122_only_a_bare_f4_repeats_the_last_clear() {
    let env = TestEnv::new("m5p1-1122");
    let shift = Modifiers::SHIFT;
    let ctrl_shift = Modifiers { shift: true, ..CTRL };
    for (tag, mods) in [("ctrl", CTRL), ("shift", shift), ("both", ctrl_shift)] {
        let mut t = Ui::with(|wb| {
            wb.sheet_mut(0).set(0, 0, num(1.0));
            wb.sheet_mut(0).set(1, 0, num(2.0));
        });
        t.select((0, 0), (0, 0));
        t.key(Key::Delete, Modifiers::NONE, None);
        assert_eq!(t.a.undo.depth(), (1, 0));
        t.select((1, 0), (1, 0));
        t.key(Key::F4, mods, None);
        assert_eq!(cell(&t.a.wb, 0, 1, 0).1, "2", "{tag}+F4 is another command");
        assert_eq!(t.a.undo.depth(), (1, 0), "{tag}+F4 leaves no history");
        let (_, back) = reopen(&env, tag, &t.a.wb);
        assert_eq!(cell(&back, 0, 1, 0).1, "2");

        t.key(Key::F4, Modifiers::NONE, None);
        assert_eq!(cell(&t.a.wb, 0, 1, 0).1, "");
        assert_eq!(t.a.undo.depth(), (2, 0));
    }

    // 公式编辑中的 F4 仍切换引用形式。
    let mut t = Ui::with(|wb| wb.sheet_mut(0).set(0, 1, num(5.0)));
    t.select((2, 2), (2, 2));
    for (key, s) in [(Key::Equals, "="), (Key::B, "b"), (Key::Num1, "1")] {
        t.key(key, Modifiers::NONE, Some(s));
    }
    t.key(Key::F4, Modifiers::NONE, None);
    assert_eq!(t.a.editing.as_ref().unwrap().buf.to_uppercase(), "=$B$1");
}

/// 左侧主表选中公式，右侧为只读比较表。返回被拖入的图片文件。
fn beside(env: &TestEnv, compare: bool) -> (Ui, PathBuf) {
    let png = env.path("tiny.png");
    image::RgbaImage::from_pixel(4, 4, image::Rgba([20, 110, 180, 255])).save(&png).unwrap();
    let mut t = Ui::with(|wb| wb.sheet_mut(0).set(0, 0, formula("=5*2")));
    if compare {
        let mut other = Workbook::new_blank();
        other.sheet_mut(0).set(2, 2, num(9.0));
        t.a.doc.compare.compare = Some((Box::new(other), 0, egui::Vec2::ZERO));
        t.a.doc.compare.compare_window = false;
    }
    t.select((0, 0), (0, 0));
    t.idle(3);
    (t, png)
}

fn drop_image(t: &mut Ui, png: &Path, pos: Pos2, shift: bool) {
    let mods = if shift { Modifiers::SHIFT } else { Modifiers::NONE };
    t.raw(vec![Event::PointerMoved(pos)], mods, None);
    t.raw(vec![Event::PointerMoved(pos)], mods, Some(png));
    // 等落点检查和插图结束，无论结果是写入还是拒绝。
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(4));
        t.idle(1);
    }
}

#[test]
fn m5p1_1102_a_dropped_picture_lands_on_the_cell_under_the_pointer_in_side_by_side_view() {
    let env = TestEnv::new("m5p1-1102-left");
    for compare in [false, true] {
        for shift in [true, false] {
            let (mut t, png) = beside(&env, compare);
            let at = t.grid(2, 2);
            drop_image(&mut t, &png, at, shift);
            let (_, back) = reopen(&env, &format!("left-{compare}-{shift}"), &t.a.wb);
            let sh = back.sheet(0);
            let tag = format!("compare={compare} shift={shift}");
            assert_eq!(cell(&back, 0, 0, 0), (Some("=5*2".into()), "10".into()), "{tag}");
            if shift {
                assert!(sh.formula_of(2, 2).is_some_and(|f| f.contains("DISPIMG")), "{tag}");
                assert!(sh.pictures.is_empty());
            } else {
                assert_eq!(sh.pictures.len(), 1, "{tag}");
                assert_eq!((sh.pictures[0].rect.0, sh.pictures[0].rect.1), (2, 2), "{tag}");
            }
            assert_eq!(t.a.undo.depth().0, 1);
        }
    }
}

#[test]
fn m5p1_1102_the_read_only_comparison_pane_refuses_dropped_pictures() {
    let env = TestEnv::new("m5p1-1102-right");
    for shift in [true, false] {
        let (mut t, png) = beside(&env, true);
        let main = t.a.interaction.last_grid_hit.as_ref().unwrap();
        let at = egui::pos2(main.rect.right() + 250.0, main.content_rect.top() + 48.0);
        assert!(!main.rect.contains(at));
        drop_image(&mut t, &png, at, shift);
        let tag = format!("shift={shift} status={}", t.a.status);
        assert_eq!(cell(&t.a.wb, 0, 0, 0), (Some("=5*2".into()), "10".into()), "{tag}");
        assert!(t.a.wb.sheet(0).pictures.is_empty(), "{tag}");
        assert_eq!(t.a.undo.depth(), (0, 0), "{tag}");
        assert!(!t.a.wb.dirty, "{tag}");
        assert!(t.a.status.contains("只读"), "{tag}");
        let compared = &t.a.doc.compare.compare.as_ref().unwrap().0;
        assert_eq!(cell(compared, 0, 2, 2).1, "9");
        assert!(compared.sheet(0).pictures.is_empty());
        // 悬停时就说明右侧不接收图片，不预告会写到左表的选中格。
        let hovered = egui::HoveredFile { path: Some(png.clone()), ..Default::default() };
        t.hover_file(hovered, at);
        let shown = |t: &Ui, s: &str| t.paint.iter().any(|(text, _)| text.contains(s));
        assert!(shown(&t, "只读") && !shown(&t, "松手"), "{:?}", t.paint);
    }
}

/// 拆分窗格里，落点按指针所在窗格换算，不受哪一格最后绘制影响。
#[test]
fn m5p1_1102_split_panes_use_the_pane_under_the_pointer() {
    let env = TestEnv::new("m5p1-1102-split");
    let (mut t, png) = beside(&env, false);
    let top_c3 = t.grid(2, 2);
    t.a.doc.view.split_panes = Some((10, 0));
    t.idle(3);
    let active = t.a.interaction.last_grid_hit.as_ref().unwrap().rect;
    assert!(!active.contains(top_c3), "the lower pane is the active one");
    drop_image(&mut t, &png, top_c3, true);
    let status = t.a.status.clone();
    assert_eq!(cell(&t.a.wb, 0, 0, 0), (Some("=5*2".into()), "10".into()), "{status}");
    assert!(
        t.a.wb.sheet(0).formula_of(2, 2).is_some_and(|f| f.contains("DISPIMG")),
        "{status}"
    );

    let lower = active.min + egui::vec2(crate::HEAD_W + 12.0, crate::HEAD_H + 8.0);
    drop_image(&mut t, &png, lower, true);
    assert!(
        t.a.wb.sheet(0).formula_of(10, 0).is_some_and(|f| f.contains("DISPIMG")),
        "{}",
        t.a.status
    );
}

#[cfg(windows)]
mod native_paste {
    use super::*;
    use crate::office_clipboard::shortcut::GridPaste;
    use sheetcore::textbox::TextBox;
    use std::rc::Rc;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Via {
        CtrlV,
        ShiftInsert,
        PasteEvent,
        Ribbon,
    }

    /// B2 是公式，系统剪贴板留有旧文字，刚复制或剪切了一个形状并点回 B2。
    fn prepared(cut: bool, object: bool) -> (Ui, Rc<GridPaste>) {
        crate::clipboard::set_test_clipboard("777");
        let mut t = Ui::with(|wb| {
            let sh = wb.sheet_mut(0);
            sh.set(1, 1, formula("=7*6"));
            if object {
                sh.textboxes.push(TextBox {
                    id: 1,
                    from: (3, 0, 5, 0),
                    to: (6, 0, 10, 0),
                    text: "示例".into(),
                    ..Default::default()
                });
                sh.textboxes_dirty = true;
            }
        });
        let hook = Rc::new(GridPaste::default());
        hook.test_attach();
        t.a.clipboard.grid_paste = Some(hook.clone());
        t.idle(2);
        if object {
            t.a.focus_shape_multi(Some(0), vec![0]);
            t.raw(vec![if cut { Event::Cut } else { Event::Copy }], CTRL, None);
        }
        let b2 = t.grid(1, 1);
        t.click(b2, Modifiers::NONE);
        assert_eq!(t.a.sel, (1, 1));
        (t, hook)
    }

    fn paste(t: &mut Ui, hook: &GridPaste, via: Via, values_only: bool) {
        match via {
            Via::CtrlV => assert!(hook.test_key(b'V' as u16, true, values_only)),
            Via::ShiftInsert => assert!(hook.test_key(0x2D, false, true)),
            Via::PasteEvent => {
                t.raw(vec![Event::Paste("777".into())], CTRL, None);
            }
            Via::Ribbon => {
                let ctx = t.ctx.clone();
                t.a.ribbon_action("Paste", &ctx);
            }
        }
        t.idle(4);
    }

    #[test]
    fn m5p1_1153_every_paste_route_restores_the_shape_and_leaves_the_formula_alone() {
        let env = TestEnv::new("m5p1-1153");
        for via in [Via::CtrlV, Via::ShiftInsert, Via::PasteEvent, Via::Ribbon] {
            for cut in [true, false] {
                let (mut t, hook) = prepared(cut, true);
                let steps = t.a.undo.depth().0;
                paste(&mut t, &hook, via, false);
                let tag = format!("{via:?} cut={cut} status={}", t.a.status);
                let expected = if cut { 1 } else { 2 };
                assert_eq!(cell(&t.a.wb, 0, 1, 1), (Some("=7*6".into()), "42".into()), "{tag}");
                assert_eq!(t.a.wb.sheet(0).textboxes.len(), expected, "{tag}");
                assert_eq!(t.a.undo.depth().0, steps + 1, "{tag}");
                let (_, back) = reopen(&env, "shape", &t.a.wb);
                assert_eq!(cell(&back, 0, 1, 1), (Some("=7*6".into()), "42".into()), "{tag}");
                assert_eq!(back.sheet(0).textboxes.len(), expected, "{tag}");
                assert!(back.sheet(0).textboxes.iter().all(|s| s.text == "示例"));
                t.a.do_undo(false);
                assert_eq!(t.a.wb.sheet(0).textboxes.len(), expected - 1, "{tag}");
                crate::clipboard::clear_test_clipboard();
            }
        }
    }

    #[test]
    fn m5p1_1153_values_only_and_a_newer_outside_copy_still_paste_text() {
        let _env = TestEnv::new("m5p1-1153-text");
        // 明确要求只贴数值时不涉及形状。
        let (mut t, hook) = prepared(false, true);
        paste(&mut t, &hook, Via::CtrlV, true);
        assert_eq!(cell(&t.a.wb, 0, 1, 1), (None, "777".into()));
        assert_eq!(t.a.wb.sheet(0).textboxes.len(), 1);
        crate::clipboard::clear_test_clipboard();

        // 没有复制过对象时照常粘贴文字。
        let (mut t, hook) = prepared(false, false);
        paste(&mut t, &hook, Via::CtrlV, false);
        assert_eq!(cell(&t.a.wb, 0, 1, 1), (None, "777".into()));
        crate::clipboard::clear_test_clipboard();

        // 复制形状后又在别的程序里复制了文字，以后者为准。
        let seq = crate::clipboard::TestOsClipSeqGuard::set(Some(41));
        for via in [Via::CtrlV, Via::PasteEvent] {
            seq.update(Some(41));
            let (mut t, hook) = prepared(false, true);
            seq.update(Some(42));
            paste(&mut t, &hook, via, false);
            assert_eq!(cell(&t.a.wb, 0, 1, 1), (None, "777".into()), "{via:?}");
            assert_eq!(t.a.wb.sheet(0).textboxes.len(), 1, "{via:?}");
            crate::clipboard::clear_test_clipboard();
        }
    }

    #[test]
    fn m5p1_1153_pictures_and_charts_follow_the_same_native_route() {
        let env = TestEnv::new("m5p1-1153-objects");
        let png = env.path("dot.png");
        image::RgbaImage::from_pixel(6, 6, image::Rgba([200, 30, 30, 255])).save(&png).unwrap();
        for chart in [false, true] {
            let (mut t, hook) = prepared(false, false);
            t.select((9, 4), (9, 4));
            if chart {
                use sheetcore::charts::{Chart, ChartKind, Series};
                t.a.wb.sheet_mut(0).charts.push(Chart {
                    kind: ChartKind::Column,
                    anchor: (9, 4, 20, 9),
                    series: vec![Series { vals: vec![1.0, 2.0], ..Default::default() }],
                    ..Default::default()
                });
                t.idle(2);
                t.a.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));
            } else {
                t.a.insert_picture_files_at(std::slice::from_ref(&png), (9, 4));
                t.idle(2);
                t.a.set_canvas_focus(crate::app_state::CanvasFocus::Picture(0));
            }
            t.raw(vec![Event::Copy], CTRL, None);
            let b2 = t.grid(1, 1);
            t.click(b2, Modifiers::NONE);
            paste(&mut t, &hook, Via::CtrlV, false);
            let sh = t.a.wb.sheet(0);
            let count = if chart { sh.charts.len() } else { sh.pictures.len() };
            assert_eq!(count, 2, "chart={chart} status={}", t.a.status);
            assert_eq!(cell(&t.a.wb, 0, 1, 1), (Some("=7*6".into()), "42".into()));
            crate::clipboard::clear_test_clipboard();
        }
    }
}
