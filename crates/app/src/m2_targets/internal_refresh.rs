use super::*;

mod array_coverage;
mod batches;
mod checkpoints;
use sheetcore::{external::Kind, formula::recalc_all_force, structural::Structural};

#[cfg(test)]
fn coord(horizontal: bool, offset: u32) -> (u32, u32) {
    if horizontal { (0, offset) } else { (offset, 0) }
}

#[cfg(test)]
fn set_at(w: &mut Workbook, si: usize, horizontal: bool, offset: u32, n: f64) {
    let (r, c) = coord(horizontal, offset);
    w.fixture_sheet_mut(si).set(r, c, number(n));
}

#[cfg(test)]
pub(super) fn line(w: &Workbook, horizontal: bool) -> [(Value, Option<String>); 5] {
    let mut w = w.clone();
    recalc_all_force(&mut w);
    std::array::from_fn(|i| {
        let (r, c) = coord(horizontal, i as u32);
        (
            w.sheet(0).value(r, c),
            w.sheet(0).formula_of(r, c).map(str::to_owned),
        )
    })
}

#[cfg(test)]
fn binding(w: &Workbook, horizontal: bool, old_output: u32, current_source: u32) {
    assert_eq!(w.sources.len(), 1);
    let src = &w.sources[0];
    let (r, c) = coord(horizontal, current_source - 1);
    assert_eq!(src.at, (0, 0));
    assert_eq!(src.target_sheet.as_deref(), Some("Data"));
    assert_eq!(
        src.kind,
        Kind::Internal {
            sheet: "Report".into(),
            rect: (0, 0, r, c)
        }
    );
    let (end_r, end_c) = coord(horizontal, old_output - 1);
    assert_eq!((src.rows, src.cols), (end_r + 1, end_c + 1));
}

#[cfg(test)]
fn add_link(a: &mut SheetApp, ctx: &egui::Context, at: (u32, u32), spec: &str) {
    assert_eq!(a.sheet_idx, 0);
    let count = a.wb.sources.len();
    a.sel = at;
    a.sel_end = at;
    a.ribbon_action("LinkSheet", ctx);
    let (t, _) = a.dialogs.formula.link_dlg.take().expect("LinkSheet dialog");
    assert_eq!(t.at, at);
    a.start_sheet_link(spec, t);
    a.finish_csv_probe();
    assert_eq!(a.wb.sources.len(), count + 1, "{}", a.status);
    let last = a.wb.sources.last().unwrap();
    assert_eq!(last.at, at);
    assert_eq!(last.target_sheet.as_deref(), Some("Data"));
}

#[cfg(test)]
pub(super) fn link(a: &mut SheetApp, ctx: &egui::Context, spec: &str) {
    add_link(a, ctx, (0, 0), spec);
    assert_eq!(a.wb.sources.len(), 1);
}

#[cfg(test)]
pub(super) fn shift(a: &mut SheetApp, horizontal: bool, insert: bool, at: u32) {
    let prior = a.undo.depth().0;
    request_shift(a, horizontal, insert, at);
    assert_eq!(a.undo.depth(), (prior + 1, 0), "{}", a.status);
    assert!(a.switch_sheet_view(0));
}

#[cfg(test)]
pub(super) fn request_shift(a: &mut SheetApp, horizontal: bool, insert: bool, at: u32) {
    assert!(a.switch_sheet_view(1));
    (a.sel, a.sel_end) = if horizontal {
        ((0, at), (1_048_575, at))
    } else {
        ((at, 0), (at, 16_383))
    };
    a.structural(match (horizontal, insert) {
        (true, true) => Structural::InsertCols { at, n: 1 },
        (true, false) => Structural::DeleteCols { at, n: 1 },
        (false, true) => Structural::InsertRows { at, n: 1 },
        (false, false) => Structural::DeleteRows { at, n: 1 },
    });
}

#[cfg(test)]
fn shifted(
    env: &TestEnv,
    h: bool,
    insert: bool,
    at: u32,
    occupied: bool,
) -> (egui::Context, Box<SheetApp>) {
    let (ctx, mut a) = pair(env);
    for offset in 0..4 {
        set_at(&mut a.wb, 1, h, offset, 11. * f64::from(offset + 1));
    }
    if occupied {
        set_at(&mut a.wb, 0, h, 3, 999.);
    }
    set_at(&mut a.wb, 0, h, 4, 777.);
    link(
        &mut a,
        &ctx,
        if h { "Report!A1:C1" } else { "Report!A1:A3" },
    );
    binding(&a.wb, h, 3, 3);
    let initial = line(&a.wb, h);
    for (i, n) in [11., 22., 33.].into_iter().enumerate() {
        assert_eq!(initial[i].0, Value::Number(n));
        assert!(initial[i].1.is_some());
    }
    shift(&mut a, h, insert, at);
    binding(&a.wb, h, 3, if insert { 4 } else { 2 });
    (ctx, a)
}

#[cfg(test)]
pub(super) fn expect_line(w: &Workbook, h: bool, expected: &[f64]) {
    binding(w, h, expected.len() as u32, expected.len() as u32);
    let actual = line(w, h);
    for (i, &n) in expected.iter().enumerate() {
        let (r, c) = coord(h, i as u32);
        let formula = format!("=Report!{}", sheetcore::cell_name(r, c));
        assert_eq!(
            actual[i],
            (Value::Number(n), Some(formula)),
            "offset {i}, horizontal={h}"
        );
    }
    if expected.len() == 2 {
        assert_eq!(actual[2], (Value::Empty, None));
        assert_eq!(actual[3], (Value::Number(999.), None));
    }
    assert_eq!(actual[4], (Value::Number(777.), None));
}

#[cfg(test)]
fn check_refresh(
    env: &TestEnv,
    ctx: &egui::Context,
    a: &mut SheetApp,
    h: bool,
    expected: &[f64],
    name: &str,
) {
    let before = line(&a.wb, h);
    let old_sources = a.wb.sources.clone();
    let depth = a.undo.depth().0;
    a.ribbon_action("RefreshImport", ctx);
    a.finish_csv_probe();
    assert_eq!(a.undo.depth(), (depth + 1, 0), "{}", a.status);
    expect_line(&a.wb, h, expected);
    a.do_undo(false);
    assert_eq!(a.undo.depth(), (depth, 1));
    assert_eq!(a.wb.sources, old_sources);
    assert_eq!(line(&a.wb, h), before);
    a.do_undo(true);
    assert_eq!(a.undo.depth(), (depth + 1, 0));
    expect_line(&a.wb, h, expected);
    expect_line(&reopen(env, name, &a.wb), h, expected);
}

// 未确认的扩展及失去归属的旧尾均按单来源拒绝。真实 UI 若增加确认，另测该分支。
#[cfg(test)]
fn reject(ctx: &egui::Context, a: &mut SheetApp, h: bool) {
    let before = line(&a.wb, h);
    let old_sources = a.wb.sources.clone();
    let stamp = (a.doc_gen, a.wb.dirty, a.undo.depth());
    a.ribbon_action("RefreshImport", ctx);
    a.finish_csv_probe();
    assert!(
        a.status.contains("失败") || a.status.contains("冲突"),
        "{}",
        a.status
    );
    let retired = matches!(&old_sources[0].kind,
        Kind::Internal { rect, .. } if rect.2.max(rect.3) == 1);
    let (r, c) = coord(h, if retired { 2 } else { 3 });
    let pos = sheetcore::cell_name(r, c);
    assert!(
        a.status.contains(pos.as_str()),
        "expected {pos} in {}",
        a.status
    );
    assert_eq!(line(&a.wb, h), before);
    assert_eq!(a.wb.sources, old_sources);
    assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), stamp);
}

#[test]
fn unchanged_projection_replaces_only_its_existing_output_and_can_be_undone() {
    let env = fixture("m2-link-fixed");
    for h in [false, true] {
        let (ctx, mut a) = pair(&env);
        for i in 0..3 {
            set_at(&mut a.wb, 1, h, i, f64::from(11 * (i + 1)));
        }
        set_at(&mut a.wb, 0, h, 3, 999.);
        link(
            &mut a,
            &ctx,
            if h { "Report!A1:C1" } else { "Report!A1:A3" },
        );
        binding(&a.wb, h, 3, 3);
        a.sel = coord(h, 1);
        a.sel_end = a.sel;
        a.begin_edit(Some("55".into()));
        assert!(a.commit_edit(None), "{}", a.status);
        let prior = line(&a.wb, h);
        assert_eq!(prior[1], (Value::Number(55.), None));
        let depth = a.undo.depth().0;
        a.ribbon_action("RefreshImport", &ctx);
        a.finish_csv_probe();
        let current = line(&a.wb, h);
        let source = if h { "=Report!B1" } else { "=Report!A2" };
        assert_eq!(current[1], (Value::Number(22.), Some(source.to_string())));
        assert_eq!(current[3], (Value::Number(999.), None));
        assert_eq!(a.undo.depth(), (depth + 1, 0), "{}", a.status);
        binding(&a.wb, h, 3, 3);
        a.do_undo(false);
        assert_eq!(line(&a.wb, h), prior);
    }
}

#[test]
fn internal_growth_refuses_occupied_extension_and_accepts_empty_both_axes() {
    let env = fixture("m2-internal-grow");
    let _lang = env.chinese_controls();
    for h in [false, true] {
        let (ctx, mut a) = shifted(&env, h, true, 1, true);
        let before = line(&a.wb, h);
        assert_eq!(before[3], (Value::Number(999.), None));
        assert_eq!(before[1].0, Value::Number(22.));
        reject(&ctx, &mut a, h);
        let saved = reopen(&env, &format!("conflict-{h}.xlsx"), &a.wb);
        assert_eq!(line(&saved, h), before);
        binding(&saved, h, 3, 4);
        let (ctx, mut a) = shifted(&env, h, true, 1, false);
        check_refresh(
            &env,
            &ctx,
            &mut a,
            h,
            &[11., 0., 22., 33.],
            &format!("grow-{h}.xlsx"),
        );
    }
}

#[test]
fn internal_shrink_retires_only_owned_tail_after_middle_or_last_deletion() {
    let env = fixture("m2-internal-shrink");
    for h in [false, true] {
        for at in [1, 2] {
            let (ctx, mut a) = shifted(&env, h, false, at, true);
            let before = line(&a.wb, h);
            assert_eq!(before[at as usize].1.as_deref(), Some("=Report!#REF!"));
            let expected = [11., if at == 1 { 33. } else { 22. }];
            check_refresh(
                &env,
                &ctx,
                &mut a,
                h,
                &expected,
                &format!("shrink-{h}-{at}.xlsx"),
            );
        }
    }
}

#[test]
fn internal_shrink_preserves_user_replacement_even_when_display_is_identical() {
    let env = fixture("m2-internal-literal");
    let _lang = env.chinese_controls();
    for h in [false, true] {
        let (ctx, mut a) = shifted(&env, h, false, 1, true);
        assert_eq!(line(&a.wb, h)[2].0, Value::Number(33.));
        a.sel = coord(h, 2);
        a.sel_end = a.sel;
        a.begin_edit(Some("33".into()));
        assert!(a.commit_edit(None), "{}", a.status);
        assert_eq!(line(&a.wb, h)[2], (Value::Number(33.), None));
        reject(&ctx, &mut a, h);
    }
}

#[test]
fn internal_refresh_late_writes_to_added_or_retired_cells_invalidate_receipt() {
    let env = fixture("m2-internal-stale");
    let _lang = env.chinese_controls();
    for insert in [true, false] {
        let (ctx, mut a) = shifted(&env, false, insert, 1, false);
        a.ribbon_action("RefreshImport", &ctx);
        assert!(a.app.csv_job.is_some(), "{}", a.status);
        // 同现有 csv_import 回归，直接设置模拟先到的其他写入，未改动结构与绑定。
        set_at(&mut a.wb, 0, false, if insert { 3 } else { 2 }, 707.);
        let after_edit = line(&a.wb, false);
        let stamp = (a.doc_gen, a.wb.dirty, a.undo.depth());
        a.finish_csv_probe();
        assert!(a.status.contains("已改变"), "{}", a.status);
        assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), stamp);
        assert_eq!(line(&a.wb, false), after_edit);
        binding(&a.wb, false, 3, if insert { 4 } else { 2 });
    }
}

#[test]
fn internal_mixed_resize_updates_two_strips_but_not_bounding_corner() {
    let env = fixture("m2-internal-strip");
    let (ctx, mut a) = pair(&env);
    for r in 0..2 {
        for c in 0..3 {
            a.wb.fixture_sheet_mut(1)
                .set(r, c, number(f64::from(10 * (r + 1) + c + 1)));
        }
    }
    a.wb.fixture_sheet_mut(0).set(2, 2, number(555.));
    link(&mut a, &ctx, "Report!A1:C2");
    shift(&mut a, false, true, 1);
    shift(&mut a, true, false, 2);
    let old = a.wb.sources[0].clone();
    assert_eq!((old.rows, old.cols), (2, 3));
    assert_eq!(
        old.kind,
        Kind::Internal {
            sheet: "Report".into(),
            rect: (0, 0, 2, 1)
        }
    );
    let depth = a.undo.depth().0;
    a.ribbon_action("RefreshImport", &ctx);
    a.finish_csv_probe();
    assert_eq!(a.undo.depth(), (depth + 1, 0), "{}", a.status);
    fn check(w: &Workbook) {
        let mut w = w.clone();
        recalc_all_force(&mut w);
        assert_eq!((w.sources[0].rows, w.sources[0].cols), (3, 2));
        for (r, values) in [[11., 12.], [0., 0.], [21., 22.]].into_iter().enumerate() {
            for (c, value) in values.into_iter().enumerate() {
                assert_eq!(w.sheet(0).value(r as u32, c as u32), Value::Number(value));
                assert!(w.sheet(0).formula_of(r as u32, c as u32).is_some());
            }
        }
        for r in 0..2 {
            assert_eq!(w.sheet(0).value(r, 2), Value::Empty);
            assert!(w.sheet(0).formula_of(r, 2).is_none());
        }
        assert_eq!(w.sheet(0).value(2, 2), Value::Number(555.));
    }
    check(&a.wb);
    a.do_undo(false);
    assert_eq!(a.wb.sources[0], old);
    assert_eq!(a.wb.sheet(0).formula_of(1, 2), Some("=Report!#REF!"));
    assert_eq!(a.wb.sheet(0).value(2, 2), Value::Number(555.));
    a.do_undo(true);
    check(&reopen(&env, "mixed.xlsx", &a.wb));
}
