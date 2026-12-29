//! 只用真实命令执行。与既有测试分开看不同目标、被过滤位置及门槛最后一格。
use super::styles::percent;
use super::*;
use crate::border_brush::{BorderBrush, BorderHit};
use sheetcore::style::{Border, CellStyle};

#[test]
fn secondary_merged_target_uses_its_own_anchor_for_validation_lease_and_history() {
    let env = fixture("m2-dv-anchor");
    let _lang = env.chinese_controls();
    for rule in ["stop", "lease", "accept"] {
        let mut a = table(&env);
        a.wb.fixture_sheet_mut(0).set(1, 1, number(7.));
        let s = a.wb.fixture_sheet_mut(1);
        s.set(1, 1, Cell::default());
        s.merges.push((1, 0, 1, 1));
        s.merges_dirty = true;
        limit(s, DvStyle::Stop);
        assert_eq!(s.merges.at(1, 1), Some((1, 0, 1, 1)));
        if rule == "lease" {
            let now = a.lock_now();
            a.doc.collab.locks.request(1, 1, 0, 51, "Peer", now);
            assert_eq!(a.lock_holder_on(1, 1, 0).as_deref(), Some("Peer"));
        }
        let check = |w: &Workbook, saved: bool| {
            assert_eq!(w.sheet(0).value(1, 0), Value::Number(1.));
            assert_eq!(
                w.sheet(0).value(1, 1),
                Value::Number(if saved { 4. } else { 7. })
            );
            assert_eq!(
                w.sheet(1).value(1, 0),
                Value::Number(if saved { 4. } else { 1. })
            );
            assert!(
                w.sheet(1).authored_input(1, 1).is_none(),
                "a hidden B2 input is never allowed"
            );
            assert_eq!(w.sheet(1).merges.at(1, 1), Some((1, 0, 1, 1)));
        };
        check(&a.wb, false);
        a.sel = (1, 1);
        a.sel_end = a.sel;
        let stamp = (a.doc_gen, a.wb.dirty, a.undo.depth());
        let buf = if rule == "stop" { "88" } else { "4" };
        let ok = input(&mut a, buf);
        if rule == "accept" {
            assert!(ok, "{}", a.status);
            assert_eq!(a.undo.depth(), (1, 0));
            check(&a.wb, true);
            a.do_undo(false);
            check(&a.wb, false);
            assert_eq!(a.undo.depth(), (0, 1));
            a.do_undo(true);
            check(&reopen(&env, "merged-target.xlsx", &a.wb), true);
        } else {
            assert!(!ok);
            assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), stamp);
            assert_eq!(a.editing.as_ref().map(|ed| ed.buf.as_str()), Some(buf));
            assert_eq!(a.sel, (1, 1));
            assert!(a.status.contains("A2"), "{}", a.status);
            assert!(
                a.status
                    .contains(if rule == "stop" { "Report" } else { "Peer" }),
                "{}",
                a.status
            );
            check(&a.wb, false);
        }
    }
}

#[test]
fn primary_warning_cannot_approve_a_newly_visible_secondary_stop() {
    let env = fixture("m2-warn-mask");
    for show_after_prompt in [false, true] {
        let mut a = table(&env);
        limit(a.wb.fixture_sheet_mut(0), DvStyle::Warning);
        limit(a.wb.fixture_sheet_mut(1), DvStyle::Stop);
        let s = a.wb.fixture_sheet_mut(1);
        let mut filter = Filter::new(0, 0, 2, 1);
        filter
            .allows
            .insert(1, std::iter::once("Show".to_owned()).collect());
        s.hidden_rows = filter.hidden_rows(s).into();
        s.filter = Some(filter);
        assert!(s.hidden_rows.contains(&1));
        let stamp = (a.doc_gen, a.wb.dirty, a.undo.depth());
        assert!(!input(&mut a, "88"));
        assert_eq!(
            a.editor.dv_alert.as_ref().map(|v| v.buf.as_str()),
            Some("88")
        );
        check_amounts(&a.wb, 1., 1.);
        if show_after_prompt {
            // 用合成的状态更新隔离行掩码变化，文档 UID、选区、两页内容均未变化。
            let sh = a.wb.fixture_sheet_mut(1);
            sh.filter = None;
            sh.hidden_rows = Default::default();
            assert!(!sh.hidden_rows.contains(&1));
        }
        a.resolve_dv_alert(DvAlertChoice::Primary);
        if show_after_prompt {
            check_amounts(&a.wb, 1., 1.);
            assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), stamp);
            let draft = a
                .editing
                .as_ref()
                .map(|ed| ed.buf.as_str())
                .or_else(|| a.editor.dv_alert.as_ref().map(|ed| ed.buf.as_str()));
            assert_eq!(draft, Some("88"), "{}", a.status);
        } else {
            check_amounts(&a.wb, 88., 1.);
            assert_eq!(a.undo.depth(), (1, 0));
            a.do_undo(false);
            check_amounts(&a.wb, 1., 1.);
        }
    }
}

#[test]
fn unchanged_primary_axis_still_updates_only_the_other_visible_group_member() {
    let env = fixture("m2-axis-no-primary-delta");
    for main in [0usize, 1] {
        let (ctx, mut a) = pair(&env);
        let mut ignored = Sheet::new("Ignored");
        ignored.set_visibility(sheetcore::model::SheetVisibility::VeryHidden);
        a.wb.sheets.push(ignored);
        let base = a.wb.styles.intern(CellStyle {
            format: "0%".into(),
            ..Default::default()
        });
        for si in 0..3 {
            a.wb.fixture_sheet_mut(si).set(7, 3, number(0.5));
        }
        a.wb.fixture_sheet_mut(main).set_col_style(3, base);
        if main != 0 {
            assert!(a.switch_sheet_view(main));
        }
        select_all_sheets(&mut a, &ctx);
        assert_eq!(a.interaction.selected_sheets.len(), 2);
        // 反向整列，主表已是 0%，次表要发生真实变化，隐藏表始终不参与。
        a.sel = (1_048_575, 3);
        a.sel_end = (0, 3);
        let check = |w: &Workbook, applied: bool| {
            for si in 0..3 {
                let changed = si == main || (si < 2 && applied);
                for r in [0, 7, 500_000, 1_048_575] {
                    assert_eq!(
                        percent(w, si, r, 3),
                        changed,
                        "main {main} sheet {si} row {r}"
                    );
                    assert!(!percent(w, si, r, 4));
                }
                assert!(w.sheet(si).styles.len() < 16);
                assert_eq!(w.sheet(si).value(7, 3), Value::Number(0.5));
            }
        };
        check(&a.wb, false);
        a.ribbon_action("PercentStyle", &ctx);
        check(&a.wb, true);
        assert_eq!(a.undo.depth(), (1, 0));
        a.do_undo(false);
        check(&a.wb, false);
        a.do_undo(true);
        check(&a.wb, true);
        // 相同操作再次提交，三张表业务结果与历史均应不变。
        if a.sheet_idx != main {
            assert!(a.switch_sheet_view(main));
        }
        if a.interaction.selected_sheets.len() != 2 {
            select_all_sheets(&mut a, &ctx);
        }
        a.sel = (1_048_575, 3);
        a.sel_end = (0, 3);
        let old = (a.undo.depth(), a.undo.top_undo_id(), a.doc_gen);
        a.ribbon_action("PercentStyle", &ctx);
        assert_eq!((a.undo.depth(), a.undo.top_undo_id(), a.doc_gen), old);
        check(&a.wb, true);
    }
}

#[test]
fn dense_primary_checks_the_first_lease_beyond_the_half_million_cutoff() {
    let env = fixture("m2-last-lease");
    let _lang = env.chinese_controls();
    let (ctx, mut a) = grouped(&env);
    let last = 500_000;
    a.sel = (0, 0);
    a.sel_end = (last, 0);
    a.wb.fixture_sheet_mut(1).hidden_rows.insert_range(1, last);
    for si in 0..2 {
        for r in [0, last - 1, last, last + 1] {
            a.wb.fixture_sheet_mut(si).set(r, 0, number(0.5));
        }
    }
    let now = a.lock_now();
    a.doc.collab.locks.request(0, last, 0, 51, "Peer", now);
    assert_eq!(a.lock_holder_on(0, last, 0).as_deref(), Some("Peer"));
    let before = a.wb.clone();
    let stamp = (a.undo.depth(), a.doc_gen, a.wb.dirty);
    a.ribbon_action("PercentStyle", &ctx);
    assert!(
        a.status.contains("Peer") && a.status.contains("A500001"),
        "{}",
        a.status
    );
    assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), stamp);
    for si in 0..2 {
        assert!(a.wb.sheet(si).matches_reorder_source(before.sheet(si)));
    }
    // 同坐标只在被筛掉的附表有租约，不应再挡主表。与已有 500050 重开样本分开计。
    a.doc.collab.locks.release(0, last, 0, 51);
    let now = a.lock_now();
    a.doc.collab.locks.request(1, last, 0, 51, "Peer", now);
    assert_eq!(a.lock_holder_on(1, last, 0).as_deref(), Some("Peer"));
    a.ribbon_action("PercentStyle", &ctx);
    assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
    for r in [0, last - 1, last] {
        assert!(percent(&a.wb, 0, r, 0));
        assert_eq!(percent(&a.wb, 1, r, 0), r == 0);
        assert_eq!(a.wb.sheet(0).value(r, 0), Value::Number(0.5));
    }
    assert!(!percent(&a.wb, 0, last + 1, 0));
    a.do_undo(false);
    for si in 0..2 {
        assert_eq!(a.wb.sheet(si).styles.len(), 0);
        assert!(!percent(&a.wb, si, last, 0));
    }
}

#[test]
fn four_shared_edge_directions_never_add_an_opposing_line_to_the_wrong_sheet() {
    let env = fixture("m2-brush-reverse-owner");
    let old = Border {
        style: 2,
        color: [10, 20, 30],
    };
    let next = Border {
        style: 1,
        color: [80, 90, 100],
    };
    for (side, (r, c)) in [(0usize, (1, 0)), (1, (1, 2)), (2, (0, 1)), (3, (2, 1))] {
        for owner in [0usize, 1] {
            let (_, mut a) = grouped(&env);
            a.clipboard.border_brush_style = next.style;
            a.clipboard.last_border_color = next.color;
            for si in 0..2 {
                let mut main = CellStyle::default();
                main.border[side] = old;
                let mut neighbor = CellStyle::default();
                if owner == si {
                    neighbor.border[side ^ 1] = old;
                }
                neighbor.border[side ^ 2] = old; // 不相干的垂直边
                let first = a.wb.styles.intern(main);
                let second = a.wb.styles.intern(neighbor);
                let s = a.wb.fixture_sheet_mut(si);
                s.set_style(1, 1, first);
                s.set_style(r, c, second);
                s.set(r, c, number(8.));
            }
            let check = |w: &Workbook, applied: bool| {
                let pen = if applied { next } else { old };
                for si in 0..2 {
                    let s = w.sheet(si);
                    assert_eq!(w.styles.get(s.style_of(1, 1)).border[side], pen);
                    let other = w.styles.get(s.style_of(r, c));
                    assert_eq!(
                        other.border[side ^ 1],
                        if si == owner { pen } else { Border::default() },
                        "owner={owner} side={side} si={si}"
                    );
                    assert_eq!(other.border[side ^ 2], old);
                    assert_eq!(s.value(r, c), Value::Number(8.));
                }
            };
            check(&a.wb, false);
            a.sel = (6, 6);
            a.sel_end = (8, 8);
            a.doc.view.extra_sel.push((9, 9, 10, 10));
            a.interaction.nav_rect = Some((6, 6, 8, 8));
            let old_selection = (
                a.sel,
                a.sel_end,
                a.doc.view.extra_sel.clone(),
                a.interaction.nav_rect,
            );
            let hit = BorderHit {
                row: 1,
                col: 1,
                side: Some(side),
            };
            a.paint_border_drag(hit, hit, BorderBrush::Outline);
            assert_eq!(
                (
                    a.sel,
                    a.sel_end,
                    a.doc.view.extra_sel.clone(),
                    a.interaction.nav_rect
                ),
                old_selection
            );
            check(&a.wb, true);
            assert_eq!(a.undo.depth(), (1, 0));
            a.do_undo(false);
            check(&a.wb, false);
            a.do_undo(true);
            check(&a.wb, true);
        }
    }
}

#[test]
fn grouped_entry_parses_against_each_target_format_with_either_sheet_as_text() {
    let env = fixture("m2-grouped-formats");
    for text_sheet in [0, 1] {
        for raw in ["0012", "=1+2"] {
            let mut a = table(&env);
            let mut format = a.wb.styles.get(0).clone();
            format.format = "@".into();
            let id = a.wb.styles.intern(format);
            a.wb.fixture_sheet_mut(text_sheet).set_style(1, 0, id);
            let plain = 1 - text_sheet;
            assert!(input(&mut a, raw), "{}", a.status);
            let check = |w: &Workbook| {
                assert_eq!(w.sheet(text_sheet).value(1, 0), Value::Text(raw.into()));
                assert_eq!(w.sheet(text_sheet).formula_of(1, 0), None);
                assert_eq!(w.styles.get(w.sheet(text_sheet).style_of(1, 0)).format, "@");
                assert_eq!(
                    w.sheet(plain).value(1, 0),
                    Value::Number(if raw == "0012" { 12. } else { 3. })
                );
                assert_eq!(
                    w.sheet(plain).formula_of(1, 0),
                    (raw == "=1+2").then_some(raw)
                );
            };
            check(&a.wb);
            assert_eq!(a.undo.depth(), (1, 0));
            a.do_undo(false);
            check_amounts(&a.wb, 1., 1.);
            a.do_undo(true);
            check(&a.wb);
            let label = format!("target-{text_sheet}-{}.xlsx", raw == "0012");
            check(&reopen(&env, &label, &a.wb));
        }
    }
}
