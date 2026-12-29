#![cfg(test)] // TEST-ONLY, loaded by its existing test parent.
use super::*;
use crate::test_env::FixtureSheets as _;
use sheetcore::{cf::*, style::CellStyle};

fn paint(a: &mut SheetApp, styles: Vec<Vec<u16>>, merge: bool, cf: bool) {
    a.clipboard.format_painter = Some(FormatPainter {
        rect: (0, 1, styles.len() as u32 - 1, styles[0].len() as u32),
        styles,
        merges: if merge { vec![(0, 0, 0, 1)] } else { vec![] },
        cf_blocks: if cf {
            vec![CfBlock {
                ranges: vec![(0, 0, 0, 0)],
                rules: vec![CfRule {
                    priority: 1,
                    stop: false,
                    kind: CfKind::Expr {
                        formula: "=B1>0".into(),
                        dxf: 0,
                    },
                }],
                pivot: false,
            }]
        } else {
            vec![]
        },
        cf_dxfs: if cf {
            vec![Dxf {
                bold: true,
                ..Default::default()
            }]
        } else {
            vec![]
        },
        continuous: false,
        wb_epoch: a.workspace.wb_epoch,
        sheet: 0,
    });
    a.apply_format_painter();
}

#[test] // #489
fn a_finite_tall_style_range_never_mutates_the_tail() {
    let env = TestEnv::new("m2x04-tall");
    env.sc("SC_AUTO_SHARE", "0");
    for n in [1_000_000u32, 1_000_001, MAX_ROWS] {
        for mode in ["style", "clear", "paint"] {
            let mut a = fresh(&egui::Context::default());
            let red = [255, 0, 0];
            let blue = [0, 0, 255];
            let sr = a.wb.styles.intern(CellStyle {
                fill: Some(red),
                ..Default::default()
            });
            let sb = a.wb.styles.intern(CellStyle {
                fill: Some(blue),
                ..Default::default()
            });
            let last = MAX_ROWS - 1;
            let s = a.wb.fixture_sheet_mut(0);
            s.set(last, 0, text("tail"));
            for r in [0, n - 1, last] {
                s.set_style(r, 0, sr);
            }
            s.set_style(0, 1, sb);
            let fill = |w: &Workbook, r| w.styles.get(w.sheet(0).style_of(r, 0)).fill;
            select(&mut a, (0, 0, n - 1, 0));
            match mode {
                "style" => a.apply_style(|x| x.fill = Some(blue)),
                "clear" => a.clear_formats(),
                _ => paint(&mut a, vec![vec![sb]], false, false),
            }
            let changed = if mode == "clear" { None } else { Some(blue) };
            assert_eq!(fill(&a.wb, 0), changed, "{mode}/{n} {}", a.status);
            assert_eq!(fill(&a.wb, n - 1), changed);
            assert_eq!(
                fill(&a.wb, last),
                if n == MAX_ROWS { changed } else { Some(red) }
            );
            assert_eq!(a.wb.sheet(0).value(last, 0), Value::text("tail"));
            if mode == "clear" {
                crate::edit_regression_tests::m204_probe_file(
                    &env,
                    &a.wb,
                    &format!("finite-tall-{n}"),
                );
            }
            assert_eq!(a.undo.depth(), (1, 0));
            assert!(a.apply_undo(false));
            for r in [0, n - 1, last] {
                assert_eq!(fill(&a.wb, r), Some(red));
            }
        }
    }
}

#[test] // #596
fn blank_paste_clears_only_its_selected_width_even_when_it_uses_axis_styles() {
    let env = TestEnv::new("m2x04-wide");
    env.sc("SC_AUTO_SHARE", "0");
    for width in [16_000, 16_001, MAX_COLS] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        let pct = a.wb.styles.intern(CellStyle {
            format: "0%".into(),
            ..Default::default()
        });
        for c in [0, width - 1, MAX_COLS - 1] {
            a.wb.fixture_sheet_mut(0).set(3, c, number(0.25));
            a.wb.fixture_sheet_mut(0).set_style(3, c, pct);
        }
        select(&mut a, (45, 0, 45, 0));
        a.clip_copy(false, &ctx);
        select(&mut a, (0, 0, 39, width - 1));
        a.clip_paste(false, None);
        let check = |w: &Workbook, undone: bool| {
            for c in [0, width - 1, MAX_COLS - 1] {
                let kept = undone || c >= width;
                assert_eq!(
                    w.sheet(0).value(3, c),
                    if kept {
                        Value::Number(0.25)
                    } else {
                        Value::Empty
                    }
                );
                assert_eq!(w.styles.get(w.sheet(0).style_of(3, c)).format == "0%", kept);
            }
        };
        check(&a.wb, false);
        check(&reopened(&env, &format!("width-{width}.xlsx"), &a), false);
        assert_eq!(a.undo.depth(), (1, 0));
        assert!(a.apply_undo(false));
        check(&a.wb, true);
    }
}

#[test] // #432
fn fill_blanks_last_real_cell_is_not_a_whole_axis() {
    use sheetcore::row_col_clean::*;
    let mut w = Workbook::new_blank();
    w.fixture_sheet_mut(0).set(0, 0, number(1.));
    let req = FillRequest {
        strategy: FillStrategy::Fixed,
        fixed_value: "0".into(),
        ..Default::default()
    };
    let plan = |r, c, b, d| {
        plan_fill_blanks(
            w.sheet(0),
            &w.styles,
            w.date_system,
            &[(r, c, b, d)],
            &req,
            &|| false,
        )
        .unwrap()
    };
    for (r, c) in [
        (MAX_ROWS - 2, 0),
        (MAX_ROWS - 1, 0),
        (1, MAX_COLS - 2),
        (1, MAX_COLS - 1),
    ] {
        let p = plan(r, c, r, c);
        assert!(!p.clamped);
        assert_eq!(p.writes.len(), 1);
        assert_eq!(
            (p.writes[0].row, p.writes[0].col, p.writes[0].value.clone()),
            (r, c, Value::Number(0.))
        );
    }
    let all = plan(0, 0, MAX_ROWS - 1, 0);
    assert!(all.clamped && all.writes.is_empty());
}

#[test] // #55
fn mixed_axis_and_finite_rectangle_are_both_formatted_once() {
    let env = TestEnv::new("m2x04-mixed");
    env.sc("SC_AUTO_SHARE", "0");
    for n in [200_000u32, 200_001] {
        for overlapped in [false, true] {
            let mut a = fresh(&egui::Context::default());
            a.wb.fixture_sheet_mut(0).set(n - 1, 2, number(5.));
            select(&mut a, (0, 2, n - 1, 2));
            also(&mut a, (0, 0, MAX_ROWS - 1, 0));
            if overlapped {
                also(&mut a, (n - 2, 0, n - 1, 2));
            }
            a.apply_style(|s| s.bold = true);
            let check = |w: &Workbook, on: bool| {
                let bold = |r, c| w.styles.get(w.sheet(0).style_of(r, c)).bold;
                for (r, c) in [(0, 0), (MAX_ROWS - 1, 0), (0, 2), (n - 1, 2)] {
                    assert_eq!(bold(r, c), on, "n={n} ({r},{c})");
                }
                assert_eq!(bold(n - 1, 1), on && overlapped);
                assert!(!bold(n, 2));
                assert_eq!(w.sheet(0).value(n - 1, 2), Value::Number(5.));
            };
            check(&a.wb, true);
            if n > 200_000 && !overlapped {
                check(&reopened(&env, "mix.xlsx", &a), true);
            }
            assert_eq!(a.undo.depth(), (1, 0));
            assert!(a.apply_undo(false));
            check(&a.wb, false);
            assert!(a.apply_undo(true));
            check(&a.wb, true);
        }
    }
}

#[test] // #61. Boundary for each kind of repeated object is independent.
fn repeated_merges_and_cf_are_never_committed_as_a_silent_prefix() {
    let env = TestEnv::new("m2x04-objects");
    env.sc("SC_AUTO_SHARE", "0");
    for cf in [false, true] {
        let limit = if cf { 65_536u32 } else { 100_000 };
        for n in [limit, limit + 1] {
            let mut a = fresh(&egui::Context::default());
            let last = if cf { 2 * (n - 1) } else { n - 1 };
            select(
                &mut a,
                if cf {
                    (0, 3, last + 1, 3)
                } else {
                    (0, 3, last, 4)
                },
            );
            let before = state(&a);
            let status = a.status.clone();
            paint(
                &mut a,
                if cf {
                    vec![vec![0], vec![0]]
                } else {
                    vec![vec![0, 0]]
                },
                !cf,
                cf,
            );
            let count = |w: &Workbook| {
                let sh = w.sheet(0);
                if cf {
                    sh.cf.blocks.iter().map(|b| b.ranges.len()).sum::<usize>()
                } else {
                    sh.merges.len()
                }
            };
            if n > limit {
                assert_eq!(count(&a.wb), 0, "cf={cf}, n={n}");
                assert_eq!(state(&a), before);
                assert!(!a.status.is_empty() && a.status != status);
                continue;
            }
            assert_eq!(count(&a.wb), n as usize, "cf={cf}, n={n}, {}", a.status);
            let sh = a.wb.sheet(0);
            if cf {
                assert!(
                    sh.cf
                        .blocks
                        .iter()
                        .any(|b| b.ranges.contains(&(last, 3, last, 3)))
                );
            } else {
                assert!(sh.merges.iter().any(|&r| r == (last, 3, last, 4)));
            }
            assert_eq!(a.undo.depth(), (1, 0));
            assert!(a.apply_undo(false));
            assert_eq!(count(&a.wb), 0);
        }
    }
}

#[test] // #539
fn rejected_double_click_cannot_supply_next_fill_style_after_filter_change() {
    let env = TestEnv::new("m2x04-cache");
    env.sc("SC_AUTO_SHARE", "0");
    for stopped in [false, true] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        let bold = a.wb.styles.intern(CellStyle {
            bold: true,
            ..Default::default()
        });
        let sh = a.wb.fixture_sheet_mut(0);
        sh.set(0, 0, text("example"));
        sh.set(2, 0, text("next"));
        sh.set_style(1, 0, bold);
        sh.merges.push((2, 0, 2, 1));
        for (r, v) in ["Show", "no", "yes"].iter().enumerate() {
            sh.set(r as u32, 3, text(v));
        }
        let mut f = sheetcore::sort_filter::Filter::new(0, 3, 2, 3);
        f.allows
            .insert(3, ["yes".to_string()].into_iter().collect());
        sh.filter = Some(f);
        a.recalc_filter_hidden();
        select(&mut a, (0, 0, 0, 0));
        let last = a.fill_down_limit(0, 0);
        assert_eq!(last, 2);
        assert!(a.wb.sheet(0).hidden_rows.contains(&1));
        if stopped {
            let before = state(&a);
            assert!(!a.fill_to_checked(last, true));
            assert_eq!(state(&a), before);
        }
        select(&mut a, (0, 3, 0, 3));
        a.ribbon_action("FilterClear", &ctx);
        select(&mut a, (2, 0, 2, 1));
        a.ribbon_action("UnmergeCells", &ctx);
        assert!(!a.wb.sheet(0).hidden_rows.contains(&1));
        assert!(a.wb.sheet(0).merges.is_empty());
        let depth = a.undo.depth();
        select(&mut a, (0, 0, 0, 0));
        assert!(a.smart_fill_to_mode_checked(
            last,
            true,
            crate::fill_seq::FillMode::CopyCells,
            true
        ));
        assert_eq!(a.wb.sheet(0).value(1, 0), Value::text("example"));
        assert!(!a.wb.styles.get(a.wb.sheet(0).style_of(1, 0)).bold);
        assert_eq!(a.undo.depth(), (depth.0 + 1, 0));
        assert!(a.apply_undo(false));
        assert_eq!(a.wb.sheet(0).style_of(1, 0), bold);
    }
}

#[test] // #1031
fn ignore_badge_uses_marks_even_if_the_rectangle_is_large() {
    let env = TestEnv::new("m2x04-errors");
    env.sc("SC_AUTO_SHARE", "0");
    let _language = env.chinese_controls();
    for count in [200_000, 200_001, MAX_ROWS] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        for (r, c) in [(0, 0), (2, 0), (0, 1)] {
            a.wb.fixture_sheet_mut(0).set(r, c, text("123"));
            a.caches.error_marks.insert((r, c));
        }
        select(&mut a, (0, 0, count - 1, 0));
        a.chrome.error_badge_open = true;
        click_badge(&mut a, &ctx, "忽略错误");
        let verify = |w: &Workbook| {
            let s = &w.sheet(0).ignored_errors;
            assert_eq!(s.len(), 2);
            assert!(s.contains(&(0, 0)) && s.contains(&(2, 0)));
        };
        verify(&a.wb);
        assert_eq!(a.undo.depth(), (1, 0));
        assert!(a.apply_undo(false));
        assert!(a.wb.sheet(0).ignored_errors.is_empty());
        assert!(a.apply_undo(true));
        verify(&a.wb);
    }
}

fn click_badge(a: &mut SheetApp, ctx: &egui::Context, label: &str) {
    fn target(shapes: &[egui::Shape], label: &str) -> Option<egui::Pos2> {
        shapes.iter().find_map(|s| match s {
            egui::Shape::Text(t) if t.galley.text() == label => {
                Some(t.galley.rect.translate(t.pos.to_vec2()).center())
            }
            egui::Shape::Vec(v) => target(v, label),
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
            |ctx| a.draw_error_badge(ctx, egui::pos2(90., 110.)),
        )
    };
    for _ in 0..3 {
        let _ = run(a, vec![]);
    }
    let pos = run(a, vec![])
        .shapes
        .iter()
        .find_map(|v| target(std::slice::from_ref(&v.shape), label))
        .unwrap();
    for pressed in [None, Some(true), Some(false)] {
        let mut ev = vec![egui::Event::PointerMoved(pos)];
        if let Some(pressed) = pressed {
            ev.push(egui::Event::PointerButton {
                pos,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: egui::Modifiers::NONE,
            });
        }
        let _ = run(a, ev);
    }
}

#[test] // #489
fn a_finite_wide_style_range_never_mutates_the_xfd_sentinel() {
    let env = TestEnv::new("m2x04-finite-width");
    env.sc("SC_AUTO_SHARE", "0");
    for width in [16_000u32, 16_001, MAX_COLS] {
        for mode in ["style", "clear", "paint"] {
            let mut a = fresh(&egui::Context::default());
            let red = [255, 0, 0];
            let blue = [0, 0, 255];
            let sr = a.wb.styles.intern(CellStyle {
                fill: Some(red),
                ..Default::default()
            });
            let sb = a.wb.styles.intern(CellStyle {
                fill: Some(blue),
                ..Default::default()
            });
            let sh = a.wb.fixture_sheet_mut(0);
            sh.set(1, MAX_COLS - 1, number(0.25));
            for c in [0, width - 1, MAX_COLS - 1] {
                sh.set_style(1, c, sr);
            }
            sh.set_style(0, 1, sb);
            let fill = |w: &Workbook, c| w.styles.get(w.sheet(0).style_of(1, c)).fill;
            select(&mut a, (1, 0, 1, width - 1));
            match mode {
                "style" => a.apply_style(|s| s.fill = Some(blue)),
                "clear" => a.clear_formats(),
                _ => paint(&mut a, vec![vec![sb]], false, false),
            }
            let changed = if mode == "clear" { None } else { Some(blue) };
            for c in [0, width - 1] {
                assert_eq!(fill(&a.wb, c), changed, "{mode}/{width} {}", a.status);
            }
            assert_eq!(
                fill(&a.wb, MAX_COLS - 1),
                if width == MAX_COLS {
                    changed
                } else {
                    Some(red)
                }
            );
            assert_eq!(a.wb.sheet(0).value(1, MAX_COLS - 1), Value::Number(0.25));
            if mode == "clear" {
                crate::edit_regression_tests::m204_probe_file(
                    &env,
                    &a.wb,
                    &format!("finite-wide-{width}"),
                );
            }
            assert_eq!(a.undo.depth(), (1, 0));
            assert!(a.apply_undo(false));
            for c in [0, width - 1, MAX_COLS - 1] {
                assert_eq!(fill(&a.wb, c), Some(red));
            }
        }
    }
}

// A width-only check cannot exercise the one-million-row shortcut in #596.
#[test]
fn blank_paste_at_row_threshold_preserves_outside_percent_and_outside_note() {
    use sheetcore::{CellRef, notes::Note};
    let env = TestEnv::new("m2x04-tall-blank");
    env.sc("SC_AUTO_SHARE", "0");
    for n in [1_000_000u32, 1_000_001, MAX_ROWS] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        let p = a.wb.styles.intern(CellStyle {
            format: "0%".into(),
            ..Default::default()
        });
        let sh = a.wb.fixture_sheet_mut(0);
        sh.set(MAX_ROWS - 1, 0, number(0.25));
        sh.set_style(MAX_ROWS - 1, 0, p);
        sh.set(49, 0, number(333.));
        sh.notes.insert(
            CellRef::new(49, 2),
            Note {
                r: 49,
                c: 2,
                text: "333".into(),
                author: "test".into(),
            },
        );
        sh.notes.insert(
            CellRef::new(49, 0),
            Note {
                r: 49,
                c: 0,
                text: "inside".into(),
                author: "test".into(),
            },
        );
        sh.notes_dirty = true;
        select(&mut a, (0, 1, 0, 1));
        a.clip_copy(false, &ctx);
        select(&mut a, (0, 0, n - 1, 0));
        a.clip_paste(false, None);
        let check = |w: &Workbook, undo: bool| {
            let sh = w.sheet(0);
            let keep = undo || n < MAX_ROWS;
            assert_eq!(
                sh.value(MAX_ROWS - 1, 0),
                if keep {
                    Value::Number(0.25)
                } else {
                    Value::Empty
                },
                "{n}"
            );
            assert_eq!(
                w.styles.get(sh.style_of(MAX_ROWS - 1, 0)).format == "0%",
                keep,
                "{n}"
            );
            assert_eq!(
                sh.value(49, 0),
                if undo {
                    Value::Number(333.)
                } else {
                    Value::Empty
                }
            );
            assert_eq!(
                sh.notes.get(&CellRef::new(49, 0)).map(|s| s.text.as_str()),
                undo.then_some("inside"),
            );
            assert_eq!(
                sh.notes.get(&CellRef::new(49, 2)).map(|s| s.text.as_str()),
                Some("333")
            );
        };
        check(&a.wb, false);
        assert_eq!(a.undo.depth(), (1, 0));
        let name = format!("height04-{n}.xlsx");
        check(&reopened(&env, &name, &a), false);
        env.retain_xlsx(&format!("04-height04-{n}"), &env.path(&name));
        assert!(a.apply_undo(false));
        check(&a.wb, true);
        assert!(a.apply_undo(true));
        check(&a.wb, false);
    }
}

#[test]
fn finite_only_and_mixed_reach_the_same_last_style_without_spilling_to_next_row() {
    let env = TestEnv::new("m2x04-relative-axis");
    env.sc("SC_AUTO_SHARE", "0");
    for mixed in [false, true] {
        let mut a = fresh(&egui::Context::default());
        a.wb.fixture_sheet_mut(0).set(200000, 2, number(17.));
        select(&mut a, (0, 2, 200000, 2));
        if mixed {
            also(&mut a, (0, 0, MAX_ROWS - 1, 0));
        }
        a.apply_style(|st| st.bold = true);
        let check = |w: &Workbook| {
            let bold = |r, c| w.styles.get(w.sheet(0).style_of(r, c)).bold;
            assert_eq!(bold(0, 0), mixed);
            assert_eq!(bold(MAX_ROWS - 1, 0), mixed);
            assert!(bold(0, 2) && bold(200000, 2));
            assert!(!bold(200001, 2) && !bold(200000, 1));
            assert_eq!(w.sheet(0).value(200000, 2), Value::Number(17.));
        };
        check(&a.wb);
        check(&reopened(&env, &format!("axis-{mixed}.xlsx"), &a));
        assert_eq!(a.undo.depth(), (1, 0));
        assert!(a.apply_undo(false));
        let sh = a.wb.sheet(0);
        assert!(!a.wb.styles.get(sh.style_of(200000, 2)).bold);
        assert!(!a.wb.styles.get(sh.style_of(MAX_ROWS - 1, 0)).bold);
    }
}

#[test]
fn blank_full_column_paste_respects_filter_tail_on_protected_and_plain_sheets() {
    use sheetcore::protection::{ProtPerms, SheetProtection};
    let env = TestEnv::new("m2x04-protected-filter-tail");
    env.sc("SC_AUTO_SHARE", "0");
    for protected in [false, true] {
        for hide_last in [true, false] {
            let ctx = egui::Context::default();
            let mut a = fresh(&ctx);
            let open = a.wb.styles.intern(CellStyle {
                locked: false,
                ..Default::default()
            });
            let percent = a.wb.styles.intern(CellStyle {
                format: "0%".into(),
                locked: false,
                ..Default::default()
            });
            let sh = a.wb.fixture_sheet_mut(0);
            sh.set_col_style(0, open);
            sh.set_col_style(1, open);
            sh.set(49, 0, number(333.));
            sh.set(MAX_ROWS - 1, 0, number(0.25));
            sh.set_style(MAX_ROWS - 1, 0, percent);
            if hide_last {
                sh.hidden_rows.insert(MAX_ROWS - 1);
            }
            if protected {
                sh.protection = Some(SheetProtection {
                    sheet: true,
                    perms: ProtPerms {
                        edit_objects: true,
                        format_cells: true,
                        ..ProtPerms::select_only()
                    },
                    ..Default::default()
                });
            }
            select(&mut a, (0, 1, 0, 1));
            a.clip_copy(false, &ctx);
            let stamp = a.clipboard.clip_stamp.clone();
            select(&mut a, (0, 0, MAX_ROWS - 1, 0));
            a.clip_paste(false, stamp);
            let check = |book: &Workbook, undo: bool| {
                let sh = book.sheet(0);
                let keep = undo || hide_last;
                assert_eq!(
                    sh.value(49, 0),
                    if undo {
                        Value::Number(333.)
                    } else {
                        Value::Empty
                    }
                );
                assert_eq!(
                    sh.value(MAX_ROWS - 1, 0),
                    if keep {
                        Value::Number(0.25)
                    } else {
                        Value::Empty
                    }
                );
                let st = book.styles.get(sh.style_of(MAX_ROWS - 1, 0));
                assert_eq!(st.format == "0%", keep, "{protected} {hide_last} {undo}");
                assert!(!st.locked);
            };
            assert_eq!(
                a.undo.depth(),
                (1, 0),
                "{protected} {hide_last}: {}",
                a.status
            );
            check(&a.wb, false);
            check(
                &reopened(&env, &format!("edge04-{protected}-{hide_last}.xlsx"), &a),
                false,
            );
            assert!(a.apply_undo(false));
            check(&a.wb, true);
            assert!(a.apply_undo(true));
            check(&a.wb, false);
        }
    }
}

#[test]
fn second_fill_rechecks_format_changes_after_the_first_target_had_no_visible_rows() {
    use sheetcore::protection::{ProtPerms, SheetProtection};
    let env = TestEnv::new("filter-after-fill");
    env.sc("SC_AUTO_SHARE", "0");
    for first in [false, true] {
        for format_cells in [false, true] {
            let ctx = egui::Context::default();
            let mut a = fresh(&ctx);
            let bold = a.wb.styles.intern(CellStyle {
                locked: false,
                bold: true,
                ..Default::default()
            });
            let unlocked = a.wb.styles.intern(CellStyle {
                locked: false,
                ..Default::default()
            });
            let sh = a.wb.fixture_sheet_mut(0);
            sh.set(0, 0, text("example"));
            sh.set_style(0, 0, unlocked);
            sh.set(1, 0, text("keep"));
            sh.set_style(1, 0, bold);
            sh.set(0, 3, text("show"));
            sh.set(1, 3, text("no"));
            let mut filter = sheetcore::sort_filter::Filter::new(0, 3, 1, 3);
            filter
                .allows
                .insert(3, ["yes".to_owned()].into_iter().collect());
            sh.filter = Some(filter);
            sh.protection = Some(SheetProtection {
                sheet: true,
                perms: ProtPerms {
                    auto_filter: true,
                    format_cells,
                    ..ProtPerms::select_only()
                },
                ..Default::default()
            });
            a.recalc_filter_hidden();
            select(&mut a, (0, 0, 0, 0));
            let diff = |a: &SheetApp| {
                crate::fill_ops::smart_fill_styles_change(
                    &a.wb.styles,
                    a.wb.sheet(0),
                    (0, 0, 0, 0),
                    (1, 0, 1, 0),
                    1,
                    true,
                )
            };
            assert!(!diff(&a));
            if first {
                assert!(!a.fill_to_checked(1, true));
            }
            select(&mut a, (0, 3, 0, 3));
            a.ribbon_action("FilterClear", &ctx);
            assert!(diff(&a), "{}", a.status);
            select(&mut a, (0, 0, 0, 0));
            let before = state(&a);
            assert_eq!(
                a.smart_fill_to_mode_checked(1, true, crate::fill_seq::FillMode::CopyCells, true),
                format_cells,
                "first={first} format={format_cells} {}",
                a.status
            );
            if format_cells {
                assert_eq!(a.wb.sheet(0).value(1, 0), Value::text("example"));
                assert!(!a.wb.styles.get(a.wb.sheet(0).style_of(1, 0)).bold);
                assert!(a.apply_undo(false));
            } else {
                assert_eq!(state(&a), before);
            }
            assert_eq!(a.wb.sheet(0).value(1, 0), Value::text("keep"));
            assert_eq!(a.wb.sheet(0).style_of(1, 0), bold);
        }
    }
}
