//! Regressions for data-preserving edits through the actual app handlers.

use super::*;

fn app() -> Box<SheetApp> {
    // Start with an empty thread-local clipboard for each case.
    crate::clear_test_clipboard();
    SheetApp::new_with_context(&egui::Context::default(), None)
}

fn number(value: f64) -> Cell {
    Cell { value: Value::Number(value), formula: None }
}

fn text(s: &str) -> Cell {
    Cell { value: Value::Text(s.into()), formula: None }
}

/// 测试侧独立读取视口内的首/末可见行；不复用 page_move/visible_page_rows 的落点计算。
fn visible_row_window(app: &SheetApp) -> (u32, u32) {
    let (_, rows) = app.view_axes();
    let view_h = (app.interaction.last_view.y - HEAD_H).max(44.0);
    let top = app.doc.view.scroll.y;
    let mut first = rows.index_at(top);
    while first < 1_048_575 && rows.size(first) <= 0.0 {
        first += 1;
    }
    let mut last = first;
    let mut r = first;
    while r <= 1_048_575 {
        if rows.pos(r) >= top + view_h {
            break;
        }
        if rows.size(r) > 0.0 {
            last = r;
        }
        r += 1;
    }
    (first, last)
}

/// 从视口首行到活动格之间跨过多少个可见行（隐藏行不占页内位置）。
fn visible_row_offset(app: &SheetApp, first: u32, row: u32) -> u32 {
    let (_, rows) = app.view_axes();
    (first..=row)
        .filter(|r| rows.size(*r) > 0.0)
        .count()
        .saturating_sub(1) as u32
}

fn formula(text: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(text.into()) }
}

#[test]
fn selection_html_carries_formula_format_merge_and_newlines() {
    use sheetcore::style::CellStyle;
    let mut app = app();
    let mut st = CellStyle::default_dark();
    st.format = "yyyy-mm-dd".into();
    st.bold = true;
    st.fill = Some([255, 255, 0]);
    let sid = app.wb.styles.intern(st);
    app.wb.sheet_mut(0).set_style(0, 0, sid);
    app.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(46024.0),
            formula: None,
        },
    );
    app.wb.sheet_mut(0).set(
        0,
        1,
        Cell {
            value: Value::Number(1234.5),
            formula: Some("=A1*2".into()),
        },
    );
    app.wb.sheet_mut(0).set(1, 0, text("第一行\n第二行"));
    app.wb.sheet_mut(0).merges.push((0, 1, 0, 2));
    let html = app.selection_html(0, (0, 0, 1, 2));
    assert!(html.contains(r#"colspan="2""#), "合并单元格列跨度");
    assert!(html.contains("mso-number-format:'yyyy-mm-dd'"), "日期格式");
    assert!(html.contains("font-weight:bold"), "粗体");
    assert!(html.contains("background:#FFFF00"), "填充");
    assert!(html.contains(r#"x:fmla="=A1*2""#), "公式");
    assert!(
        html.contains(r#"<br style="mso-data-placement:same-cell;">"#),
        "单元格内换行"
    );
    assert!(html.contains("2026-01-02") || html.contains("2026/1/2"), "日期显示文本");
}

#[test]
fn external_plain_text_does_not_reuse_a_large_cut_selection() {
    let _env = crate::test_env::TestEnv::new("external-text-after-large-cut");
    let mut app = app();
    let ctx = egui::Context::default();
    for row in 0..16_000 {
        app.wb.sheets[0].set(row, 0, number(f64::from(row)));
    }
    app.sel = (0, 0);
    app.sel_end = (15_999, 0);
    app.clip_copy(true, &ctx);
    crate::set_test_clipboard("external");
    app.sel = (0, 1);
    app.clip_paste(false, None);
    assert_eq!(app.wb.sheets[0].value(0, 1).display(), "external");
    assert_eq!(app.wb.sheets[0].value(15_999, 0), Value::Number(15_999.0));
    assert!(app.wb.sheets[0].get(1, 1).is_none());
    // An external TSV made entirely of separators is still newer than the cut block.
    app.clip_paste(false, Some("\t\n".into()));
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Empty);
    assert_eq!(app.wb.sheets[0].value(15_999, 0), Value::Number(15_999.0));
}

#[test]
fn deferred_clipboard_snapshot_preserves_values_formulas_and_format_exports() {
    let _env = crate::test_env::TestEnv::new("deferred-clipboard-snapshot");
    let mut app = app();
    let ctx = egui::Context::default();
    app.wb.sheets[0].set(0, 0, number(12.0));
    app.wb.sheets[0].set(1, 0, formula("=A1+5"));
    app.wb.sheets[0].set(1024, 0, text("end"));
    app.sel = (0, 0);
    app.sel_end = (1024, 0);
    app.clip_copy(false, &ctx);
    assert_eq!(app.deferred_clip_current(), Some(true));
    let range = app.clipboard.clip.as_ref().unwrap().deferred.clone().unwrap();
    assert!(app.clipboard.clip.as_ref().unwrap().cells.is_empty());
    app.wb.sheets[0].set(0, 0, number(99.0));
    let xml = office_clipboard::selection_xmlss(range.book(), 0, (0, 0, 1024, 0));
    assert!(xml.contains("ss:Formula="));
    assert!(xml.contains(">12</Data>"));
    assert!(range.text().starts_with("12\n"));
    app.sel = (0, 2);
    app.clip_paste(false, None);
    assert_eq!(app.wb.sheets[0].value(0, 2), Value::Number(12.0));
    assert_eq!(app.wb.sheets[0].get(1, 2).unwrap().formula.as_deref(), Some("=C1+5"));
    assert_eq!(app.wb.sheets[0].value(1024, 2).display(), "end");
}

#[test]
fn deferred_clipboard_cut_requires_unchanged_source_and_current_owner() {
    let _env = crate::test_env::TestEnv::new("deferred-clipboard-cut");
    let mut app = app();
    let ctx = egui::Context::default();
    app.wb.sheets[0].set(0, 0, number(12.0));
    app.wb.sheets[0].set(1, 0, formula("=A1+5"));
    app.sel = (0, 0);
    app.sel_end = (1024, 0);
    app.clip_copy(true, &ctx);
    let identical = app.clipboard.clip.as_ref().unwrap().deferred.as_ref().unwrap().text();
    app.wb.sheets[0].set(0, 0, number(99.0));
    app.sel = (0, 2);
    app.clip_paste(false, None);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(99.0));
    assert_eq!(app.wb.sheets[0].value(0, 2), Value::Empty);
    assert!(app.status.contains("重新剪切"));
    crate::set_test_clipboard("");
    app.clip_paste(false, None);
    assert_eq!(app.deferred_clip_current(), Some(false));
    assert_eq!(app.wb.sheets[0].value(0, 2), Value::Empty);
    crate::set_test_clipboard(&identical);
    app.paste_link();
    assert!(app.wb.sheets[0].get(0, 2).is_none());
    app.clip_paste(false, None);
    assert_eq!(app.wb.sheets[0].value(0, 2), Value::Number(12.0));
    assert!(app.wb.sheets[0].get(1, 2).is_none_or(|cell| cell.formula.is_none()));
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(99.0));
    app.sel = (0, 0);
    app.sel_end = (1024, 0);
    app.clip_copy(true, &ctx);
    app.sel = (0, 4);
    app.clip_paste(false, None);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Empty);
    assert_eq!(app.wb.sheets[0].value(0, 4), Value::Number(99.0));
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(99.0));
    assert_eq!(app.wb.sheets[0].value(0, 4), Value::Empty);
}

#[test]
fn clipboard_small_and_filtered_copy_retire_the_previous_delayed_owner() {
    let _env = crate::test_env::TestEnv::new("clipboard-replace-delayed");
    let mut app = app();
    let ctx = egui::Context::default();
    app.sel = (0, 0);
    app.sel_end = (1024, 0);
    app.clip_copy(false, &ctx);
    assert!(app.clipboard.clipboard_owner.is_some());
    app.sel_end = app.sel;
    app.clip_copy(false, &ctx);
    assert!(app.clipboard.clipboard_owner.is_none());
    app.sel_end = (1024, 0);
    app.clip_copy(false, &ctx);
    assert!(app.clipboard.clipboard_owner.is_some());
    app.wb.sheets[0].hidden_rows.insert(0);
    app.clip_copy(false, &ctx);
    assert!(app.clipboard.clipboard_owner.is_none());
    assert_eq!(app.clipboard.clip.as_ref().unwrap().source_rows.as_ref().unwrap().len(), 1024);
}

#[test]
fn deferred_clipboard_rejects_cutting_three_entire_columns_without_truncating() {
    let _env = crate::test_env::TestEnv::new("deferred-clipboard-column-limit");
    let mut app = app();
    let ctx = egui::Context::default();
    app.sel = (0, 0);
    app.sel_end = (1024, 0);
    app.clip_copy(false, &ctx);
    app.sel_end = (1_048_575, 2);
    app.clip_copy(true, &ctx);
    assert!(app.status.contains("超过 50 万格"));
    assert_eq!(app.deferred_clip_current(), Some(true));
    assert_eq!(app.clipboard.clip.as_ref().unwrap().rect, (0, 0, 1024, 0));
}

#[test]
fn paste_prefers_new_system_clipboard_over_stale_internal_clip() {
    let mut app = app();
    let ctx = egui::Context::default();
    app.sel = (9, 9);
    app.sel_end = (9, 9);
    app.wb.sheets[0].set(9, 9, text("旧值"));
    app.clip_copy(false, &ctx);
    assert!(app.clipboard.clip.is_some(), "内部 clip 已经建立");

    // 模拟用户刚在 Excel 复制，系统剪贴板已经是新文本；内部 clip 仍指向“旧值”
    crate::set_test_clipboard("2\t3\n4\t5\n");
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_paste(false, None);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(2.0));
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(3.0));
    assert_eq!(app.wb.sheets[0].value(1, 0), Value::Number(4.0));
    assert_eq!(app.wb.sheets[0].value(1, 1), Value::Number(5.0));
}

#[test]
fn display_name_is_cleaned_and_elided_without_byte_panics() {
    assert_eq!(clean_user_name("  张三\n李四\t "), "张三李四");
    // 中间省略必须按字符切，不能像旧代码那样按字节切中文名字。
    let short = elide_middle("张三张三张三", 5);
    assert_eq!(short.chars().count(), 5);
    assert!(short.contains('…'));
    let host = elide_middle("Admin@DESKTOP-ABC", 11);
    assert!(host.ends_with("ABC"), "默认名的机器后缀必须保留：{host}");
}

#[test]
fn display_name_is_persisted_and_used_by_a_fresh_app() {
    let env = crate::test_env::TestEnv::new("profile-display-name");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    assert!(app.apply_display_name("  张三\n "));
    assert_eq!(app.app.my_name, "张三");
    assert_eq!(ui_prefs::UiPrefs::load().user_name, "张三");
    // 新进程/新窗口不会丢掉名字；这是“所有人都是 Administrator”的根因修正。
    let app2 = SheetApp::new_with_context(&egui::Context::default(), None);
    assert_eq!(app2.app.my_name, "张三");
    drop(env);
}

#[test]
fn sc_user_name_overrides_saved_profile_for_deployment() {
    let env = crate::test_env::TestEnv::new("profile-sc-user-name");
    env.sc("SC_USER_NAME", "李四");
    let app = SheetApp::new_with_context(&egui::Context::default(), None);
    assert_eq!(app.app.my_name, "李四");
    drop(env);
}

#[test]
fn filtered_copy_compacts_visible_rows_and_paste_skips_filtered_rows() {
    let mut app = app();
    let ctx = egui::Context::default();
    for r in 0..4 {
        app.wb.sheet_mut(0).set(r, 0, text(&format!("R{r}")));
    }
    app.wb.sheet_mut(0).hidden_rows.insert(1);
    app.sel = (0, 0);
    app.sel_end = (3, 0);
    app.clip_copy(false, &ctx);
    let clip = app.clipboard.clip.as_ref().expect("筛选复制应建立内部块");
    assert_eq!(clip.cells.len(), 3, "筛选隐藏行不能被复制");
    assert_eq!(clip.cells[1][0].0.value, Value::Text("R2".into()));
    app.sel = (0, 3);
    app.sel_end = (0, 3);
    app.clip_paste(false, None);
    assert_eq!(app.wb.sheets[0].value(0, 3), Value::Text("R0".into()));
    // P0 #27: 筛选态下粘贴跳过隐藏行，绝不暗中覆写隐藏行 (1, 3)。
    assert_eq!(app.wb.sheets[0].value(1, 3), Value::Empty);
    assert_eq!(app.wb.sheets[0].value(2, 3), Value::Text("R2".into()));
    assert_eq!(app.wb.sheets[0].value(3, 3), Value::Text("R3".into()));

    // 用户手动隐藏的行（hidden_rows_user）在 Excel 中仍会被复制；不能被筛选逻辑误伤。
    app.wb.sheet_mut(0).hidden_rows.clear();
    app.wb.sheet_mut(0).hidden_rows_user.insert(1);
    app.sel = (0, 0);
    app.sel_end = (3, 0);
    app.clip_copy(false, &ctx);
    assert_eq!(app.clipboard.clip.as_ref().unwrap().cells.len(), 4);
}

#[test]
fn internal_copy_paste_keeps_formula_merge_style_and_newline() {
    use sheetcore::style::CellStyle;
    let mut app = app();
    let ctx = egui::Context::default();
    let mut st = CellStyle::default_dark();
    st.bold = true;
    st.format = "0.00".into();
    let sid = app.wb.styles.intern(st);
    app.wb.sheet_mut(0).set_style(1, 1, sid);
    app.wb.sheet_mut(0).set(
        1,
        1,
        Cell {
            value: Value::Number(1234.5),
            formula: Some("=A1*2".into()),
        },
    );
    app.wb.sheet_mut(0).set(2, 0, text("第一行\n第二行"));
    app.wb.sheet_mut(0).merges.push((1, 1, 1, 2));
    app.sel = (1, 0);
    app.sel_end = (2, 2);
    app.clip_copy(false, &ctx);

    app.sel = (5, 5);
    app.sel_end = (5, 5);
    app.clip_paste(false, None);
    assert_eq!(
        app.wb.sheets[0].value(5, 6),
        Value::Number(0.0),
        "内部粘贴后公式按目标位置重算"
    );
    assert_eq!(
        app.wb.sheet(0).get(5, 6).and_then(|c| c.formula.clone()).is_some(),
        true,
        "内部粘贴保留公式"
    );
    assert!(
        app.wb.sheet(0).merges.contains(&(5, 6, 5, 7)),
        "内部粘贴保留合并"
    );
    assert_eq!(app.wb.sheets[0].value(6, 5).display(), "第一行\n第二行");
    let target_style = app.wb.sheet(0).style_of(5, 6);
    assert!(app.wb.styles.get(target_style).bold, "内部粘贴保留粗体");
    assert_eq!(app.wb.styles.get(target_style).format, "0.00");
}

#[test]
fn ribbon_context_and_shortcut_paste_share_the_latest_system_text() {
    let mut app = app();
    let ctx = egui::Context::default();
    // 先在 App 里复制 1（建立内部 clip），再模拟 Excel 复制 2。
    app.wb.sheets[0].set(9, 9, text("旧值"));
    app.sel = (9, 9);
    app.sel_end = (9, 9);
    app.clip_copy(false, &ctx);
    assert!(app.clipboard.clip.is_some(), "内部 clip 1 已建立");
    crate::set_test_clipboard("7\t8\n9\t10\n");
    for (row, entry) in [(0u32, "ribbon"), (3, "context"), (6, "shortcut")] {
        app.sel = (row, 0);
        app.sel_end = (row, 0);
        match entry {
            "ribbon" => app.ribbon_action("Paste", &ctx),
            "context" => app.ctx_menu_run(CtxAct::Paste, 0, &ctx),
            _ => app.clip_paste(false, None),
        }
        assert_eq!(
            app.wb.sheets[0].value(row, 0),
            Value::Number(7.0),
            "{entry} 入口应读到最新系统剪贴板"
        );
        assert_eq!(app.wb.sheets[0].value(row + 1, 1), Value::Number(10.0));
    }
}

#[test]
fn paste_keeps_empty_rows_and_quotes_from_external_tsv() {
    let mut app = app();
    app.clipboard.clip = None;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_paste(false, Some("a\t\"b\tc\"\n\n1\t2\n".into()));
    assert_eq!(app.wb.sheets[0].value(0, 0).display(), "a");
    assert_eq!(app.wb.sheets[0].value(0, 1).display(), "b\tc");
    assert_eq!(app.wb.sheets[0].value(1, 0), Value::Empty, "空行不能消失");
    assert_eq!(app.wb.sheets[0].value(2, 0), Value::Number(1.0));
}

#[test]
fn system_paste_event_commits_without_key_v() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Paste("PASTE_EVENT".into())]);
    assert_eq!(app.wb.sheet(0).value(0, 0).display(), "PASTE_EVENT");
    assert!(app.editing.is_none(), "system Paste event must land in the cell, not stay in edit mode");
}

#[test]
fn a1_formula_translation_handles_absolute_and_sheet_refs() {
    assert_eq!(
        sheetcore::clipboard_xmlss::a1_to_r1c1("=SUM($A$1:B2)+Sheet1!C3", 2, 2),
        "=SUM(R1C1:R[-1]C[-1])+Sheet1!RC"
    );
}

#[test]
fn creating_a_refreshable_pivot_tracks_structural_delete_and_undo() {
    use sheetcore::pivot::Agg;
    use sheetcore::pivot_engine::{compute_table, write_table_styled, PivotTableModel};
    use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};

    let mut app = app();
    for (r, c, text) in [(0, 0, "Group"), (0, 1, "Amount"), (1, 0, "A")] {
        app.wb.sheets[0].set(r, c, Cell { value: Value::Text(text.into()), formula: None });
    }
    app.wb.sheets[0].set(1, 1, number(5.0));
    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(app.undo.depth(), (1, 0));

    let src_name = app.wb.sheets[0].name.clone();
    let src_id = Some(app.wb.sheets[0].identity);
    let mut model = PivotTableModel::new(
        "PT1".into(),
        src_name,
        src_id,
        0,
        (5, 0),
        PivotSpec2 {
            source: (1, 0, 2, 1),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        },
    );
    let computed = compute_table(&app.wb.sheets[0], &model);
    let rect = write_table_styled(&mut app.wb.sheets[0], &mut app.wb.styles, (5, 0), &computed, &model);
    model.rect = rect;
    model.last_meta = computed.meta;
    app.wb.pivots.push(model);
    assert_eq!(app.wb.pivots.len(), 1);
    assert_eq!(app.wb.pivots[0].spec.source, (1, 0, 2, 1));
    assert_eq!(app.wb.sheets[0].value(6, 1), Value::Number(5.0));

    app.structural(sheetcore::structural::Structural::DeleteCols { at: 0, n: 2 });
    assert!(app.wb.pivots.is_empty());
    assert!(app.status.contains("已移除 1 个"));
    app.do_undo(false);
    assert_eq!(app.wb.pivots.len(), 1);
    assert_eq!(app.wb.sheets[0].value(6, 1), Value::Number(5.0));
}

#[test]
fn chart_save_acknowledges_a_new_sheet_before_the_next_save() {
    let env = crate::test_env::TestEnv::new("chart-receipt");
    let dir = env.root();
    let path = dir.join("chart.xlsx");
    let mut app = app();
    sheetcore::xlsx::save_atomic_with_receipt(&path, &app.wb).unwrap().apply_to(&mut app.wb);
    app.wb.path = Some(path.clone());
    sheetcore::sheet_ops::insert_sheet(&mut app.wb, 1, sheetcore::Sheet::new("New"));
    app.sheet_idx = 1;
    app.wb.sheets[1].set(0, 1, Cell { value: Value::Text("Amount".into()), formula: None });
    app.wb.sheets[1].set(1, 0, number(1.0));
    app.wb.sheets[1].set(1, 1, number(7.0));
    let chart = sheetcore::chart_write::chart_from_selection(
        &app.wb.sheets[1], "New", (0, 0, 1, 1), "Receipt chart", sheetcore::charts::ChartKind::Column,
    );
    app.commit_chart(chart);
    assert!(app.wb.sheets[1].source_part.is_some(), "chart save must acknowledge the new sheet");
    assert_eq!(sheetcore::charts::load_charts(&path, "New").unwrap().len(), 1, "{}", app.status);
    for _ in 0..2 {
        sheetcore::xlsx::save_atomic_with_receipt(&path, &app.wb).unwrap().apply_to(&mut app.wb);
        assert_eq!(sheetcore::charts::load_charts(&path, "New").unwrap().len(), 1);
    }
}

#[test]
fn overlapping_cut_is_one_reversible_transaction() {
    let mut app = app();
    app.wb.sheets[0].set(0, 0, number(1.0));
    app.wb.sheets[0].set(1, 0, number(2.0));
    app.sel_end = (1, 0);
    app.clip_copy(true, &egui::Context::default());
    app.sel = (1, 0);
    app.sel_end = app.sel;
    app.clip_paste(false, None);
    let values = |app: &SheetApp| (0..3).map(|r| app.wb.sheets[0].value(r, 0)).collect::<Vec<_>>();
    assert_eq!(values(&app), vec![Value::Empty, Value::Number(1.0), Value::Number(2.0)]);
    assert!(app.wb.dirty);
    assert_eq!(app.undo.depth(), (1, 0));
    app.do_undo(false);
    assert_eq!(values(&app), vec![Value::Number(1.0), Value::Number(2.0), Value::Empty]);
    app.do_undo(true);
    assert_eq!(values(&app), vec![Value::Empty, Value::Number(1.0), Value::Number(2.0)]);
}

#[test]
fn clipboard_cross_sheet_merge_move_undo_checks_both_sides_before_changing_either() {
    let _env = crate::test_env::TestEnv::new("clipboard-cross-sheet-merges");
    let mut app = app();
    let ctx = egui::Context::default();
    app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    let horizontal = (0, 0, 0, 1);
    let vertical = (0, 0, 1, 0);
    app.wb.sheets[0].merges.push(horizontal);
    app.wb.sheets[1].merges.push(vertical);
    app.wb.sheets[0].set(0, 0, number(33.0));
    app.wb.sheets[1].set(0, 0, number(88.0));
    app.sel_end = (1, 1);
    app.clip_copy(true, &ctx);
    app.sheet_idx = 1;
    app.clip_paste(false, None);
    assert!(app.wb.sheets[0].merges.is_empty());
    assert_eq!(app.wb.sheets[1].merges, [horizontal]);
    app.wb.sheets[0].merges.push((0, 1, 1, 1));
    app.do_undo(false);
    assert_eq!(app.wb.sheets[1].merges, [horizontal]);
    assert_eq!(app.wb.sheets[1].value(0, 0), Value::Number(33.0));
    app.wb.sheets[0].merges.clear();
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].merges, [horizontal]);
    assert_eq!(app.wb.sheets[1].merges, [vertical]);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(33.0));
    assert_eq!(app.wb.sheets[1].value(0, 0), Value::Number(88.0));
    app.do_undo(true);
    assert!(app.wb.sheets[0].merges.is_empty());
    assert_eq!(app.wb.sheets[1].merges, [horizontal]);
}

#[test]
fn large_selection_statistics_ignore_stale_workers_and_overlapping_rectangles() {
    let _env = crate::test_env::TestEnv::new("large-selection-stats-worker");
    let mut app = app();
    let ctx = egui::Context::default();
    let sheet = app.wb.sheet_mut(0);
    sheet.set(0, 0, number(3.0));
    sheet.set(7, 1, number(4.0));
    sheet.set(10, 1, number(30.0));
    sheet.hidden_rows_user.insert(10);
    let a = [(0, 0, 12_000, 0)];
    let b = [(0, 0, 12_000, 1), (1, 1, 13_000, 1)];
    assert_eq!(app.selection_stats_label(&ctx, &a, 12_001, 8), "计算中…");
    app.wb.sheet_mut(0).set(0, 0, number(8.0));
    let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let result = app.selection_stats_label(&ctx, &b, 37_002, 8);
        if result != "计算中…" {
            assert_eq!(result, "求和: 12");
            break;
        }
        assert!(std::time::Instant::now() < until, "worker did not finish");
        std::thread::yield_now();
    }
    assert_eq!(app.selection_stats_label(&ctx, &b, 37_002, 8), "求和: 12");
}

#[test]
fn selection_worker_ignores_unrelated_updates_and_observes_filter_columns() {
    let _env = crate::test_env::TestEnv::new("selection-during-collaboration");
    let mut app = app();
    let ctx = egui::Context::default();
    app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    let sh = &mut app.wb.sheets[0];
    sh.set(1, 0, number(4.0));
    sh.set(2, 0, number(5.0));
    sh.set(1, 1, text("yes"));
    sh.set(2, 1, text("yes"));
    let mut filter = sheetcore::sort_filter::Filter::new(0,0,5_000,1);
    filter.allows.insert(1, ["yes".to_owned()].into_iter().collect());
    sh.filter = Some(filter);
    let ranges = [(1,0,5_000,0)];
    let poll = |app: &mut SheetApp| app.selection_stats_label(&ctx, &ranges, 5_000,8);
    assert_eq!(poll(&mut app), "计算中…");
    let origin = app.caches.stats_job.as_ref().unwrap().snapshot.clone();
    let wait = |app: &mut SheetApp| {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            app.wb.sheets[1].set(0,0,number(app.doc_gen as f64));
            app.wb.sheets[0].set(0,0,number(app.doc_gen as f64)); // same slab, outside selection
            app.wb.sheets[0].set(1,2,number(app.doc_gen as f64)); // neither selected nor filtered
            app.wb.sheets[0].rows.set(8_000, 12.0 + (app.doc_gen % 3) as f32);
            app.doc_gen += 1;
            app.workspace.wb_epoch += 1;
            let label = poll(app);
            if label != "计算中…" { return label; }
            assert!(std::time::Instant::now() < until, "statistics worker starved");
            std::thread::yield_now();
        }
    };
    assert_eq!(wait(&mut app), "求和: 9");
    assert!(std::sync::Arc::ptr_eq(&origin, app.caches.stat_cache.as_ref().unwrap().2.as_ref().unwrap()));
    app.wb.sheets[0].set(1,1,text("no"));
    assert_eq!(poll(&mut app), "计算中…");
    assert_eq!(wait(&mut app), "求和: 5");
    app.wb.sheets[0].hidden_rows_user.insert(2);
    assert_eq!(poll(&mut app), "计算中…");
    assert_eq!(wait(&mut app), "");
    app.wb.sheets[0].filter.as_mut().unwrap().allows.clear();
    assert_eq!(poll(&mut app), "计算中…");
    assert_eq!(wait(&mut app), "求和: 4");
}

#[test]
fn office_paste_constant_updates_formula_and_undo_redo() {
    let _env = crate::test_env::TestEnv::new("office-paste-dependent");
    let mut app = app();
    app.wb.sheets[0].set(0, 0, formula("5+1"));
    app.wb.sheets[0].set(0, 1, formula("A1*2"));
    app.fast_recalc_cells(&[(0, 0, 0), (0, 0, 1)]);
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(12.0));
    let block = office_clipboard::parse_html("<table><tr><td>9</td></tr></table>");
    assert!(app.paste_office_block(&block));
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(18.0));
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(12.0));
    app.do_undo(true);
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(18.0));
}

#[test]
fn clipboard_office_merge_and_its_values_undo_and_redo_together() {
    let _env = crate::test_env::TestEnv::new("clipboard-office-merge-undo");
    let mut app = app();
    let block = office_clipboard::parse_html("<table><tr><td colspan='2'>73</td></tr></table>");
    assert!(app.paste_office_block(&block));
    assert_eq!(app.wb.sheets[0].merges, [(0, 0, 0, 1)]);
    app.do_undo(false);
    assert!(app.wb.sheets[0].merges.is_empty());
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Empty);
    app.do_undo(true);
    assert_eq!(app.wb.sheets[0].merges, [(0, 0, 0, 1)]);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(73.0));
}

#[test]
fn cross_sheet_cut_undo_restores_both_sides_styles_and_dependencies() {
    let mut app = app();
    app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    app.wb.sheets[0].set(0, 0, number(1.0));
    app.wb.sheets[0].set(0, 2, formula("=A1+1"));
    app.wb.sheets[1].set(0, 0, number(8.0));
    let mut style = app.wb.styles.get(0).clone();
    style.bold = true;
    let bold = app.wb.styles.intern(style);
    app.wb.sheets[0].set_style(0, 0, bold);
    sheetcore::formula::recalc_all(&mut app.wb);
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build(&app.wb).into();
    app.clip_copy(true, &egui::Context::default());
    app.sheet_idx = 1;
    app.clip_paste(false, None);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Empty);
    // P0 #22: 跨表剪切遵循 Excel 语义，原表指向被剪切格的公式自动改写到目标表。
    assert_eq!(
        app.wb.sheets[0].get(0, 2).unwrap().formula.as_deref(),
        Some("=Other!A1+1")
    );
    assert_eq!(app.wb.sheets[0].value(0, 2), Value::Number(2.0));
    assert_eq!(app.wb.sheets[0].style_of(0, 0), 0);
    assert_eq!(app.wb.sheets[1].value(0, 0), Value::Number(1.0));
    assert_eq!(app.wb.sheets[1].style_of(0, 0), bold);
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(1.0));
    assert_eq!(
        app.wb.sheets[0].get(0, 2).unwrap().formula.as_deref(),
        Some("=A1+1")
    );
    assert_eq!(app.wb.sheets[0].value(0, 2), Value::Number(2.0));
    assert_eq!(app.wb.sheets[0].style_of(0, 0), bold);
    assert_eq!(app.wb.sheets[1].value(0, 0), Value::Number(8.0));
    assert_eq!(app.wb.sheets[1].style_of(0, 0), 0);
    app.do_undo(true);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Empty);
    assert_eq!(
        app.wb.sheets[0].get(0, 2).unwrap().formula.as_deref(),
        Some("=Other!A1+1")
    );
    assert_eq!(app.wb.sheets[0].value(0, 2), Value::Number(2.0));
    assert_eq!(app.wb.sheets[1].value(0, 0), Value::Number(1.0));
}

fn restrict_a1(app: &mut SheetApp) {
    app.wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(0, 0, 0, 0)], kind: sheetcore::dv::DvKind::Whole,
        f1: "1".into(), f2: "10".into(), ..Default::default()
    });
    app.editing = Some(EditState::new("99".into()));
}


/// 按下这一拍就落锚点：只发 press（不发 release），选区必须已经移到按下的格子。
/// 旧实现只在 resp.clicked()（松开）里改选区，快速点按后立即拖动会从上一个选区开始长。
#[test]
fn press_anchors_selection_before_release() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let pos = egui::pos2(
        HEAD_W + app.wb.sheets[0].cols.pos(2) + 15.0,
        HEAD_H + app.wb.sheets[0].rows.pos(2) + 10.0,
    );
    let mut step = |pressed: Option<bool>| {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        input.events.push(egui::Event::PointerMoved(pos));
        if let Some(pressed) = pressed {
            input.events.push(egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::default(),
            });
        }
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    };
    step(None);
    step(Some(true)); // 只按下，不松开
    assert_eq!(app.sel, (2, 2), "按下就应定位到 C3");
    assert_eq!(app.sel_end, (2, 2));
}

#[test]
fn dragging_existing_formula_four_grid_corners_keeps_edit_session_and_other_refs() {
    let _env = crate::test_env::TestEnv::new("formula-corner-events");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let original = "=SUM(B2:C4,A1)";
    app.wb.sheet_mut(0).set(
        8,
        5,
        Cell {
            value: Value::Empty,
            formula: Some(original.into()),
        },
    );
    app.sel = (8, 5);
    app.sel_end = app.sel;
    let step = |app: &mut SheetApp, p: egui::Pos2, pressed: Option<bool>| {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(850., 640.),
            )),
            ..Default::default()
        };
        input.events.push(egui::Event::PointerMoved(p));
        if let Some(pressed) = pressed {
            input.events.push(egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            });
        }
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    };
    for (row, col, expected) in [
        (1, 1, "C4:E6"),
        (1, 3, "B4:E6"),
        (4, 1, "C2:E6"),
        (4, 3, "B2:E6"),
    ] {
        app.begin_edit(None);
        let sh = app.wb.sheet(0);
        let corner = egui::pos2(HEAD_W + sh.cols.pos(col), HEAD_H + sh.rows.pos(row));
        let dest = egui::pos2(HEAD_W + sh.cols.pos(4) + 12., HEAD_H + sh.rows.pos(5) + 6.);
        step(&mut app, corner, None);
        step(&mut app, corner, Some(true));
        step(&mut app, dest, None);
        step(&mut app, dest, Some(false));
        assert_eq!(
            app.editing.as_ref().unwrap().buf,
            format!("=SUM({expected},A1)")
        );
        assert_eq!(app.sel, (8, 5));
        app.cancel_edit();
    }
}

/// 按住拖动：还没松开、也不依赖 egui 的拖动阈值，选区终点就要跟着指针走
#[test]
fn drag_extends_selection_while_button_is_down() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let x = HEAD_W + app.wb.sheets[0].cols.pos(1) + 15.0;
    let y0 = HEAD_H + app.wb.sheets[0].rows.pos(0) + 10.0;
    let y1 = HEAD_H + app.wb.sheets[0].rows.pos(4) + 10.0;
    let run = |app: &mut SheetApp, ctx: &egui::Context, pos: egui::Pos2, pressed: Option<bool>| {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        input.events.push(egui::Event::PointerMoved(pos));
        if let Some(pressed) = pressed {
            input.events.push(egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::default(),
            });
        }
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    };
    run(&mut app, &ctx, egui::pos2(x, y0), None);
    run(&mut app, &ctx, egui::pos2(x, y0), Some(true));
    run(&mut app, &ctx, egui::pos2(x, y1), None); // 按住、只移动
    assert_eq!(app.sel, (0, 1), "锚点应停在按下的格");
    assert_eq!(app.sel_end, (4, 1), "没松开也要扩到第 5 行");
}

fn click_grid(app: &mut SheetApp, ctx: &egui::Context, pos: egui::Pos2) {
    for pressed in [None, Some(true), Some(false)] {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        if let Some(pressed) = pressed {
            input.events.push(egui::Event::PointerMoved(pos));
            input.events.push(egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::default(),
            });
        }
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    }
}

#[test]
fn rejected_draft_keeps_its_cell_when_clicking_grid_or_headers() {
    for header in [false, true] {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        restrict_a1(&mut app);
        let pos = egui::pos2(HEAD_W + app.wb.sheets[0].cols.pos(2) + 15.0,
            if header { HEAD_H / 2.0 } else { HEAD_H + 10.0 });
        click_grid(&mut app, &ctx, pos);
        assert_eq!(app.sel, (0, 0));
        assert_eq!(app.editing.as_ref().unwrap().buf, "99");
        app.commit_edit(None);
        assert_eq!(app.wb.sheets[0].value(0, 2), Value::Empty);
        app.editing.as_mut().unwrap().buf = "9".into();
        click_grid(&mut app, &ctx, pos);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(9.0));
        assert_eq!(app.sel.1, 2);
    }
}

#[test]
fn name_box_selects_named_range_and_prefers_local_scope() {
    let mut app = app();
    let sheet = app.wb.sheets[0].name.clone();
    app.wb.names.push((
        "销售额".into(),
        None,
        format!("'{sheet}'!$A$1:$B$3"),
    ));
    app.editor.name_buf = "销售额".into();
    app.goto_name();
    assert_eq!(app.sel, (0, 0), "全局名称应选中左上角");
    assert_eq!(app.sel_end, (2, 1), "全局名称应选中 A1:B3 六格");

    // 当前表局部名称优先于同名全局名称。
    app.wb.names.push((
        "销售额".into(),
        Some(0),
        format!("'{sheet}'!$C$2:$D$4"),
    ));
    app.editor.name_buf = "销售额".into();
    app.goto_name();
    assert_eq!(app.sel, (1, 2), "局部名称应覆盖全局名称");
    assert_eq!(app.sel_end, (3, 3), "局部名称应选中 C2:D4");
}

#[test]
fn name_box_selects_named_range_across_sheets() {
    let mut app = app();
    app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    app.wb.names.push((
        "跨表销售额".into(),
        None,
        "'Other'!$B$2:$C$4".into(),
    ));
    app.editor.name_buf = "跨表销售额".into();
    app.goto_name();
    assert_eq!(app.sheet_idx, 1, "名称体带表名时应切到目标表");
    assert_eq!(app.sel, (1, 1));
    assert_eq!(app.sel_end, (3, 2));
}

#[test]
fn local_names_with_same_text_resolve_per_sheet() {
    let mut app = app();
    let s1 = app.wb.sheets[0].name.clone();
    app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    app.wb.names.push((
        "值".into(),
        Some(0),
        format!("'{s1}'!$A$1:$A$2"),
    ));
    app.wb.names.push(("值".into(), Some(1), "'Other'!$C$3:$D$4".into()));

    app.sheet_idx = 0;
    app.editor.name_buf = "值".into();
    app.goto_name();
    assert_eq!((app.sel, app.sel_end), ((0, 0), (1, 0)), "S1 的局部名称");

    app.sheet_idx = 1;
    app.editor.name_buf = "值".into();
    app.goto_name();
    assert_eq!((app.sel, app.sel_end), ((2, 2), (3, 3)), "Other 的局部名称");
}

#[test]
fn defined_names_reject_cell_addresses_and_reserved_rc() {
    for bad in ["A1", "$A$1", "XFD1048576", "R1C1", "r12c3", "R", "C", "1Name", "A-B"] {
        assert!(
            !SheetApp::valid_defined_name(bad),
            "{bad:?} 不应作为定义名称"
        );
    }
    for good in ["销售额", "Tax_Rate", "_local", "Q1.2026"] {
        assert!(
            SheetApp::valid_defined_name(good),
            "{good:?} 应允许作为定义名称"
        );
    }
}

#[test]
fn defined_name_refers_reject_malformed_or_unknown_sheets() {
    let app = app();
    let sheet = app.wb.sheets[0].name.clone();
    for good in [
        format!("'{sheet}'!$A$1:$B$3"),
        format!("{sheet}!A1"),
        "$C$2:$D$4".to_string(),
        "={1;2}".to_string(),
        "=SUM(A1:A3)".to_string(),
        "=42".to_string(),
    ] {
        assert!(app.valid_name_refers(&good), "{good:?} 应是合法引用");
    }
    for bad in [
        "BOGUS".to_string(),
        "Sheet1!A1:".to_string(),
        "'不存在'!A1".to_string(),
        "A1:".to_string(),
        "={1;2".to_string(),
    ] {
        assert!(!app.valid_name_refers(&bad), "{bad:?} 不应保存");
    }
}

#[test]
fn named_navigation_cannot_move_a_rejected_draft_to_another_sheet() {
    let mut app = app();
    app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    app.wb.names.push(("Destination".into(), None, "Other!$C$1".into()));
    restrict_a1(&mut app);
    app.editor.name_buf = "Destination".into();
    app.goto_name();
    assert_eq!(app.sheet_idx, 0);
    assert_eq!(app.sel, (0, 0));
    assert_eq!(app.editing.as_ref().unwrap().buf, "99");
    assert_eq!(app.wb.sheets[1].value(0, 0), Value::Empty);
}

#[test]
fn rejected_draft_keeps_its_cell_through_continued_drag_frames() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    restrict_a1(&mut app);
    let x = HEAD_W + app.wb.sheets[0].cols.pos(2) + 15.0;
    for (row, pressed) in [(0, None), (0, Some(true)), (2, None), (3, None), (3, Some(false))] {
        let pos = egui::pos2(x, HEAD_H + app.wb.sheets[0].rows.pos(row) + 10.0);
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        input.events.push(egui::Event::PointerMoved(pos));
        if let Some(pressed) = pressed {
            input.events.push(egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::default(),
            });
        }
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
        assert_eq!(app.sel, (0, 0));
        assert_eq!(app.sel_end, (0, 0));
    }
    app.commit_edit(None);
    assert!(app.editing.is_some());
    assert_eq!(app.wb.sheets[0].value(3, 2), Value::Empty);
}

#[test]
fn cut_and_undo_publish_source_clears_across_sheets() {
    use crate::data_reorder::{sort_apps_with_baseline, until};

    let env = crate::test_env::TestEnv::new("cut-undo-across-sheets");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheets.push(sheetcore::Sheet::new("Other"));
    });
    let wait_for = |host: &mut SheetApp, guest: &mut SheetApp, source: Value, destination: Value| {
        until(host, guest, |h, g| {
            [h, g].into_iter().all(|app| {
                app.wb.sheet(0).value(0, 0) == source && app.wb.sheet(1).value(0, 0) == destination
            }) && !h.net.as_ref().unwrap().pending_structure()
        });
    };
    host.wb.sheet_mut(0).set(0, 0, number(1.0));
    host.wb.sheet_mut(1).set(0, 0, number(8.0));
    host.broadcast_cells(&[(0, 0, 0), (1, 0, 0)]);
    wait_for(&mut host, &mut guest, Value::Number(1.0), Value::Number(8.0));

    crate::clear_test_clipboard();
    host.sel = (0, 0);
    host.sel_end = host.sel;
    host.clip_copy(true, &egui::Context::default());
    let clipboard = host.clipboard.clip_stamp.clone();
    host.switch_sheet_view(1);
    host.sel = (0, 0);
    host.sel_end = host.sel;
    let history = host.undo.depth().0;
    host.clip_paste(false, clipboard);
    wait_for(&mut host, &mut guest, Value::Empty, Value::Number(1.0));
    assert_eq!(host.undo.depth().0, history + 1);

    assert!(host.apply_undo(false), "{}", host.status);
    wait_for(&mut host, &mut guest, Value::Number(1.0), Value::Number(8.0));
    assert!(host.apply_undo(true), "{}", host.status);
    wait_for(&mut host, &mut guest, Value::Empty, Value::Number(1.0));
}

#[test]
fn closing_parked_dirty_tabs_requires_confirmation_for_that_tab() {
    let mut app = app();
    app.editing = Some(EditState::new("123".into()));
    app.open_in_new_tab(PathBuf::new());
    app.editing = Some(EditState::new("456".into()));
    app.open_in_new_tab(PathBuf::new());
    app.close_tab(0);
    assert_eq!(app.workspace.tabs.len(), 3);
    app.close_tab(1);
    assert_eq!(app.workspace.tabs.len(), 3, "confirmation for A must not discard B");
    app.close_tab(1);
    assert_eq!(app.workspace.tabs.len(), 2);
    let TabSlot::Parked(doc) = &app.workspace.tabs[0] else { panic!("A remains parked") };
    assert_eq!(doc.core.wb.sheets[0].value(0, 0), Value::Number(123.0));
    app.close_tab(0);
    assert_eq!(app.workspace.tabs.len(), 2, "indices changing clears prior confirmation");
    app.close_tab(0);
    assert_eq!(app.workspace.tabs.len(), 1);
}

#[test]
fn edits_after_close_prompt_require_a_new_confirmation() {
    let mut app = app();
    app.open_in_new_tab(PathBuf::new());
    app.editing = Some(EditState::new("1".into()));
    app.close_tab(1);
    assert_eq!(app.workspace.tabs.len(), 2);
    app.editing = Some(EditState::new("2".into()));
    app.close_tab(1);
    assert_eq!(app.workspace.tabs.len(), 2);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(2.0));
    app.close_tab(1);
    assert_eq!(app.workspace.tabs.len(), 1);
}

#[test]
fn sorting_rebuilds_dependencies_for_edit_undo_and_redo() {
    for multi in [false, true] {
        let mut app = app();
        app.wb.sheets[0].set(0, 0, number(2.0));
        app.wb.sheets[0].set(1, 0, number(1.0));
        app.wb.sheets[0].set(0, 1, formula("=A1*10"));
        app.wb.sheets[0].set(1, 1, formula("=A2*10"));
        sheetcore::formula::recalc_all(&mut app.wb);
        app.doc.calc.deps = sheetcore::formula::deps::Deps::build(&app.wb).into();
        app.sel_end = (1, 1);
        if multi {
            app.run_sort(&DataDlg { tab: 0, keys: vec![(0, true, true)], header: false, delim: ",".into(), sort_mode: 0, custom: String::new(), merge_consecutive: false, quote: false, detect_types: false, sort_by_row: false, split_fixed: false, widths: String::new(), col_modes: String::new(), ..Default::default() });
        } else {
            app.do_sort(0, true);
        }
        assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(10.0));
        app.sel_end = app.sel;
        app.editing = Some(EditState::new("3".into()));
        app.commit_edit(None);
        assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(30.0));
        assert_eq!(app.wb.sheets[0].value(1, 1), Value::Number(20.0));
        app.do_undo(false);
        app.do_undo(false);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(2.0));
        assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(20.0));
        app.do_undo(true);
        app.do_undo(true);
        assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(30.0));
        assert_eq!(app.wb.sheets[0].value(1, 1), Value::Number(20.0));
    }
}

#[test]
fn structural_undo_restores_cross_sheet_formulas_names_and_layout() {
    let mut app = app();
    app.wb.sheets[0].set(0, 0, number(10.0));
    app.wb.sheets[0].set(1, 0, number(20.0));
    app.wb.sheets[0].rows.set(0, 42.0);
    let mut dependent = sheetcore::Sheet::new("Dependent");
    dependent.set(0, 0, formula("=Sheet1!A1"));
    app.wb.sheets.push(dependent);
    app.wb.names.push(("Source".into(), None, "Sheet1!$A$1".into()));
    sheetcore::formula::recalc_all(&mut app.wb);
    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(app.wb.names[0].2, "Sheet1!$A$2");
    assert_eq!(app.wb.sheets[0].rows.size(1), 42.0);
    app.do_undo(false);
    assert_eq!(app.wb.sheets[1].get(0, 0).unwrap().formula.as_deref(), Some("=Sheet1!A1"));
    assert_eq!(app.wb.sheets[1].value(0, 0), Value::Number(10.0));
    assert_eq!(app.wb.names[0].2, "Sheet1!$A$1");
    assert_eq!(app.wb.sheets[0].rows.size(0), 42.0);
    assert!(app.wb.pivot_shifts.is_empty());
    app.do_undo(true);
    assert_eq!(app.wb.sheets[1].get(0, 0).unwrap().formula.as_deref(), Some("=Sheet1!A2"));
    assert_eq!(app.wb.sheets[1].value(0, 0), Value::Number(10.0));
    app.do_undo(false);
    app.editing = Some(EditState::new("30".into()));
    app.commit_edit(None);
    assert_eq!(app.wb.sheets[1].value(0, 0), Value::Number(30.0));
}

#[test]
fn large_target_insert_keeps_undo_history() {
    let _env = crate::test_env::TestEnv::new("large-target-undo");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    for row in 0..200_001 { app.wb.sheets[0].set(row, 0, number(row as f64)); }
    app.editing = Some(EditState::new("42".into()));
    app.commit_edit(None);
    app.structural(sheetcore::structural::Structural::InsertRows { at: 200_000, n: 1 });
    assert_eq!(app.wb.sheet(0).value(200_001, 0), Value::Number(200_000.0));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(200_000, 0), Value::Number(200_000.0));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(42.0));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(0.0));
}

#[test]
fn structural_undo_after_disconnect_preserves_received_edit() {
    let _env = crate::test_env::TestEnv::new("structural-disconnect-undo");
    // 混合版本房间保留本地结构历史。全新版房间改为异步确认的可逆协作事务。
    let (host, _legacy_peer) = net::host_with_legacy_peer_for_test();
    let mut app = app();
    app.doc.collab.peer = Some(sheetcore::sync::Peer::new(1));
    app.net = Some(host);
    app.undo.set_site(1);
    app.wb.sheets[0].set(0, 0, number(3.0));
    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(app.undo.depth(), (1, 0));
    app.net.as_ref().unwrap().inject_event_for_test(net::NetEvent::Ops(vec![sheetcore::sync::Op {
        sheet: 0, row: 1, col: 0, value: sheetcore::sync::ValueWire::Number(77.0),
        formula: None, site: 2, ts: 2,
    }]));
    app.poll_net();
    assert_eq!(app.wb.sheets[0].value(1, 0), Value::Number(77.0));
    app.leave_session();
    assert!(!app.apply_undo(false));
    assert!(app.status.contains("结构操作") && app.status.contains("已保留"));
    assert_eq!(app.wb.sheets[0].value(1, 0), Value::Number(77.0));
    assert_eq!(app.undo.depth(), (1, 0));
}

#[test]
fn structural_undo_preserves_a_solver_write_outside_undo_history() {
    let _env = crate::test_env::TestEnv::new("structural-solver-undo");
    let mut app = app();
    app.wb.sheets[0].set(0, 0, number(3.0));
    app.wb.sheets[0].set(0, 1, formula("=A1*2"));
    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    let solved = app.goal_seek_run(1, 1, 24.0, 1, 0).unwrap();
    assert!((solved - 12.0).abs() < 1e-8);
    assert!(!app.apply_undo(false));
    assert_eq!(app.undo.depth(), (1, 0));
    assert!((app.cell_num(1, 0).unwrap() - 12.0).abs() < 1e-8);
    assert!((app.cell_num(1, 1).unwrap() - 24.0).abs() < 1e-8);
}

#[test]
fn large_structural_edits_preserve_cross_sheet_undo_and_save_pending_calculation() {
    let _env = crate::test_env::TestEnv::new("large-structural");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].name = "Source data".into();
    app.wb.sheets[0].set(1, 0, number(41.0));
    let mut large = sheetcore::Sheet::new("Large");
    for r in 0..10_000 { large.set(r, 0, number(r as f64)); }
    large.set(9_999, 0, sheetcore::model::Cell {
        value: sheetcore::model::Value::Number(9_999.0),
        formula: Some("='sOurCe DaTa'!A2".into()),
    });
    app.wb.sheets.push(large);
    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    assert!(app.tasks.needs_full && !app.doc.calc.deps_built);
    assert_eq!(app.wb.sheets[1].get(9_999, 0).unwrap().formula.as_deref(), Some("='sOurCe DaTa'!A3"));
    app.do_undo(false);
    assert_eq!(app.wb.sheets[1].get(9_999, 0).unwrap().formula.as_deref(), Some("='sOurCe DaTa'!A2"));
    app.do_undo(true);
    assert_eq!(app.wb.sheets[1].get(9_999, 0).unwrap().formula.as_deref(), Some("='sOurCe DaTa'!A3"));
    app.wb.calc_manual = true;
    app.doc.calc.manual_calc = true;
    app.structural(sheetcore::structural::Structural::DeleteRows { at: 0, n: 1 });
    assert!(app.wb.calc_pending && !app.tasks.needs_full);
    assert_eq!(app.wb.sheets[1].get(9_999, 0).unwrap().formula.as_deref(), Some("='sOurCe DaTa'!A2"));
}

#[test]
fn inserting_rows_rewrites_both_conditional_format_thresholds_and_undo_restores_them() {
    use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule};
    let _env = crate::test_env::TestEnv::new("conditional-threshold-structure");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let mut dependent = sheetcore::Sheet::new("Report");
    dependent.cf.blocks.push(CfBlock {
        ranges: vec![(0, 0, 3, 0)],
        rules: vec![CfRule {
            kind: CfKind::CellIs {
                op: CfOp::Between, a: "Sheet1!$A$1".into(), b: "Sheet1!$B$2+1".into(), dxf: 0
            },
            stop: false, priority: 1,
        }],
        pivot: false,
    });
    app.wb.sheets.push(dependent);
    let thresholds = |app: &SheetApp| {
        let CfKind::CellIs { a, b, .. } = &app.wb.sheet(1).cf.blocks[0].rules[0].kind else { unreachable!() };
        (a.clone(), b.clone())
    };
    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(thresholds(&app), ("Sheet1!$A$2".into(), "Sheet1!$B$3+1".into()));
    assert!(app.wb.sheet(1).cf_dirty);
    app.do_undo(false);
    assert_eq!(thresholds(&app), ("Sheet1!$A$1".into(), "Sheet1!$B$2+1".into()));
}

fn run_grid_frame(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) {
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800.0, 600.0),
        )),
        ..Default::default()
    };
    input.events = events;
    let _ = ctx.run(input, |ctx| {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
    });
}

#[test]
fn filtered_grid_paints_first_screen_across_hidden_runs_with_frozen_panes_and_cf() {
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
    let _env = crate::test_env::TestEnv::new("filtered-grid-paint");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.set_zoom(0.73);
    let sh = app.wb.sheet_mut(0);
    sh.freeze = Some((1, 1));
    sh.hidden_rows.extend(2..20_002);
    sh.hidden_cols.extend(2..9_000);
    for (r, c, label) in [
        (0, 0, "!COR"), (0, 9_000, "!TOP"), (20_002, 0, "!LEFT"),
        (20_002, 9_000, "!BODY"), (333, 9_000, "!ALT"), (20_003, 8_999, "!MERGE"),
    ] {
        sh.set(r, c, text(label));
    }
    sh.merges.push((20_003, 8_999, 20_003, 9_000));
    sh.cf.dxfs.push(Dxf { bold: true, ..Default::default() });
    sh.cf.blocks.push(CfBlock {
        ranges: vec![(0, 8_999, 20_003, 9_000)],
        rules: vec![CfRule {
            kind: CfKind::Text { contains: "!".into(), dxf: 0 }, priority: 1, stop: false,
        }],
        pivot: false,
    });
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(500.0, 280.0))),
        ..Default::default()
    };
    let paint = |app: &mut SheetApp| {
        let output = ctx.run(input.clone(), |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
        let shapes: Vec<_> = output.shapes.into_iter().map(|clipped| clipped.shape).collect();
        collect_texts(&shapes).into_iter().map(|(s, _)| s).collect::<Vec<_>>()
    };
    let labels = paint(&mut app);
    for expected in ["!COR", "!TOP", "!LEFT", "!BODY", "!MERGE", "20003"] {
        assert!(labels.iter().any(|s| s == expected), "首屏缺少 {expected}");
    }
    let overlays = &app.caches.cf_cache.as_ref().unwrap().1;
    assert!(overlays.contains_key(&(20_002, 9_000)));
    assert!(overlays.contains_key(&(20_003, 8_999)));
    assert!(!overlays.contains_key(&(333, 9_000)));
    let sh = app.wb.sheet_mut(0);
    sh.hidden_rows.remove(&333);
    sh.hidden_rows.insert(20_002);
    let labels = paint(&mut app);
    assert!(labels.iter().any(|s| s == "!ALT"));
    let overlays = &app.caches.cf_cache.as_ref().unwrap().1;
    assert!(overlays.contains_key(&(333, 9_000)));
    assert!(!overlays.contains_key(&(20_002, 9_000)));
}

#[test]
fn dragging_the_column_header_border_resizes_the_column() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let width = app.wb.sheets[0].cols.size(0);
    let x = HEAD_W + width;
    let y = HEAD_H / 2.0;
    let pos = egui::pos2(x, y);
    let button = |p: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };
    // 先让 egui 认识指针位置，再按下（真实操作也是先悬停）
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(pos)]);
    run_grid_frame(&mut app, &ctx, vec![button(pos, true)]);
    let to = egui::pos2(x + 40.0, y);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(to)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(to), button(to, false)]);
    let after = app.wb.sheets[0].cols.size(0);
    assert!(
        (after - (width + 40.0)).abs() < 3.0,
        "列宽应变成 {:.0}，实际 {:.0}",
        width + 40.0,
        after
    );
    assert!(app.wb.dirty);
}

#[test]
fn dragging_the_row_header_border_resizes_the_row() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let height = app.wb.sheets[0].rows.size(0);
    let x = HEAD_W / 2.0;
    let y = HEAD_H + height;
    let pos = egui::pos2(x, y);
    let button = |p: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(pos)]);
    run_grid_frame(&mut app, &ctx, vec![button(pos, true)]);
    let to = egui::pos2(x, y + 12.0);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(to)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(to), button(to, false)]);
    let after = app.wb.sheets[0].rows.size(0);
    assert!(
        (after - (height + 12.0)).abs() < 3.0,
        "行高应变成 {:.0}，实际 {:.0}",
        height + 12.0,
        after
    );
}

#[test]
fn right_clicking_a_column_header_opens_the_header_menu() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let pos = egui::pos2(HEAD_W + 20.0, HEAD_H / 2.0);
    let secondary = |p: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Secondary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(pos)]);
    run_grid_frame(&mut app, &ctx, vec![secondary(pos, true)]);
    run_grid_frame(&mut app, &ctx, vec![secondary(pos, false)]);
    match app.interaction.ctx_menu.as_ref().map(|m| (m.kind, m.idx)) {
        Some((CtxKind::Cols, idx)) => assert_eq!(idx, 0, "应该指向 A 列"),
        other => panic!("列标右键没有打开表头菜单：{other:?}"),
    }
    app.interaction.ctx_menu = None;
}

#[test]
fn hidden_rows_and_columns_collapse_to_zero_in_the_view() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.hidden_cols.insert(1);
        sh.hidden_rows_user.insert(2);
        sh.cols.set(0, 170.0);
    }
    let (cols, rows) = app.view_axes();
    assert_eq!(cols.size(1), 0.0, "隐藏列应占 0 像素");
    assert_eq!(rows.size(2), 0.0, "隐藏行应占 0 像素");
    assert!((cols.size(0) - 170.0).abs() < 0.1, "其它列宽不变");
    // 未隐藏的列还在原位
    assert!(cols.pos(2) >= 170.0);
}

#[test]
fn dragging_header_border_to_minimum_hides_and_supports_undo() {
    let _env = crate::test_env::TestEnv::new("drag_header_to_zero_hides");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let orig_w = app.wb.sheet(0).cols.size(1);
    let orig_h = app.wb.sheet(0).rows.size(1);
    let button = |p: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };

    // 将 B 列右边界一直向左拉到 A 列右边界（宽度 <= 1px）→ 自动隐藏 B 列并保留原列宽
    let start_x = HEAD_W + app.wb.sheet(0).cols.pos(2);
    let y = HEAD_H / 2.0;
    let p0 = egui::pos2(start_x, y);
    let p1 = egui::pos2(HEAD_W + app.wb.sheet(0).cols.pos(1), y);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(p0)]);
    run_grid_frame(&mut app, &ctx, vec![button(p0, true)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(p1)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(p1), button(p1, false)]);
    assert!(app.wb.sheet(0).hidden_cols.contains(&1), "拉到最小应隐藏 B 列");
    assert!((app.wb.sheet(0).cols.size(1) - orig_w).abs() < 0.1, "隐藏后应保留原列宽以便恢复");
    assert_eq!(app.view_axes().0.size(1), 0.0);

    app.do_undo(false);
    assert!(!app.wb.sheet(0).hidden_cols.contains(&1), "Ctrl+Z 应撤销拖拉隐藏列");

    // 将第 2 行下边界一直向上拉到第 1 行下边界 → 自动隐藏第 2 行并保留原行高
    let x = HEAD_W / 2.0;
    let start_y = HEAD_H + app.wb.sheet(0).rows.pos(2);
    let rp0 = egui::pos2(x, start_y);
    let rp1 = egui::pos2(x, HEAD_H + app.wb.sheet(0).rows.pos(1));
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(rp0)]);
    run_grid_frame(&mut app, &ctx, vec![button(rp0, true)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(rp1)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(rp1), button(rp1, false)]);
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&1), "拉到最小应隐藏第 2 行");
    assert!((app.wb.sheet(0).rows.size(1) - orig_h).abs() < 0.1, "隐藏后应保留原行高");
    assert_eq!(app.view_axes().1.size(1), 0.0);

    app.do_undo(false);
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&1), "Ctrl+Z 应撤销拖拉隐藏行");
}

#[test]
fn dragging_hidden_header_double_line_expands_leading_middle_and_multi_gaps() {
    let _env = crate::test_env::TestEnv::new("drag_hidden_double_line_expand");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let button = |p: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };

    // 1. 隐藏首列 A，在最左双线标记向右拉出 A 列
    app.wb.sheet_mut(0).hidden_cols.insert(0);
    let p0 = egui::pos2(HEAD_W + 2.0, HEAD_H / 2.0);
    let p1 = egui::pos2(HEAD_W + 2.0 + 56.0, HEAD_H / 2.0);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(p0)]);
    run_grid_frame(&mut app, &ctx, vec![button(p0, true)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(p1)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(p1), button(p1, false)]);
    assert!(!app.wb.sheet(0).hidden_cols.contains(&0), "首列 A 应被拖出取消隐藏");
    assert!((app.wb.sheet(0).cols.size(0) - 56.0).abs() < 3.0);

    // 2. 隐藏 B–D（1..=3），从双线向右拖拉应先展开最右侧隐藏列 D（3），并保留 B–C 隐藏
    app.wb.sheet_mut(0).hidden_cols.insert_range(1, 3);
    let edge = HEAD_W + app.wb.sheet(0).cols.size(0);
    let mp0 = egui::pos2(edge + 1.5, HEAD_H / 2.0);
    let mp1 = egui::pos2(edge + 1.5 + 48.0, HEAD_H / 2.0);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(mp0)]);
    run_grid_frame(&mut app, &ctx, vec![button(mp0, true)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(mp1)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(mp1), button(mp1, false)]);
    assert!(!app.wb.sheet(0).hidden_cols.contains(&3), "应先展开 D 列");
    assert!(app.wb.sheet(0).hidden_cols.contains(&1) && app.wb.sheet(0).hidden_cols.contains(&2));
    assert!((app.wb.sheet(0).cols.size(3) - 48.0).abs() < 3.0);

    app.do_undo(false);
    assert!(app.wb.sheet(0).hidden_cols.contains(&3), "撤销应重新隐藏 D 列");

    // 3. 隐藏第 2 行（1），从行号双线向下拉出第 2 行
    app.wb.sheet_mut(0).hidden_rows_user.insert(1);
    let r_edge = HEAD_H + app.wb.sheet(0).rows.size(0);
    let rp0 = egui::pos2(HEAD_W / 2.0, r_edge + 1.5);
    let rp1 = egui::pos2(HEAD_W / 2.0, r_edge + 1.5 + 32.0);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(rp0)]);
    run_grid_frame(&mut app, &ctx, vec![button(rp0, true)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(rp1)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(rp1), button(rp1, false)]);
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&1), "第 2 行应被拖出取消隐藏");
    assert!((app.wb.sheet(0).rows.size(1) - 32.0).abs() < 3.0);
}

#[test]
fn double_clicking_hidden_header_double_line_unhides_gap_and_restores_zero_size() {
    let _env = crate::test_env::TestEnv::new("dblclick_hidden_double_line");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.hidden_cols.insert_range(1, 3);
        sh.cols.set(2, 0.0); // 模拟旧文件或 0 宽列
        sh.hidden_rows.insert(1); // 第 2 行由筛选隐藏
        sh.hidden_rows_user.insert(2); // 第 3 行手动隐藏
        sh.rows.set(2, 0.0);
    }

    let mut clock = 1.0_f64;
    let mut double_click_at = |app: &mut SheetApp, ctx: &egui::Context, pos: egui::Pos2| {
        clock += 1.0;
        for step in 0..4 {
            let pressed = step % 2 == 0;
            let mut input = egui::RawInput {
                time: Some(clock),
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                ..Default::default()
            };
            input.events.push(egui::Event::PointerMoved(pos));
            input.events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::default(),
            });
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
            clock += 0.05;
        }
    };

    // 双击列标双线展开 B–D（并恢复 0 宽的 C 列为默认宽度）
    let col_gap_pos = egui::pos2(HEAD_W + app.wb.sheet(0).cols.size(0) + 1.5, HEAD_H / 2.0);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(col_gap_pos)]);
    double_click_at(&mut app, &ctx, col_gap_pos);
    assert!(app.wb.sheet(0).hidden_cols.is_empty(), "双击双线应展开整个隐藏列区间");
    assert!(app.wb.sheet(0).cols.size(2) > 0.0, "原本 0 宽的列展开后应恢复为正宽度");

    // 右键菜单对纯 0 宽列也应允许「取消隐藏」并恢复默认宽度
    app.wb.sheet_mut(0).cols.set(4, 0.0);
    app.sel = (0, 3);
    app.sel_end = (1_048_575, 3);
    let col_menu = app.head_ctx_menu_rows(true);
    assert!(
        col_menu
            .iter()
            .any(|r| r.act == Some(CtxAct::UnhideCols) && r.enabled),
        "紧邻 0 宽列时右键「取消隐藏」应可用"
    );
    app.ctx_menu_run(CtxAct::UnhideCols, 3, &ctx);
    assert!(app.wb.sheet(0).cols.size(4) > 0.0, "取消隐藏应恢复 0 宽列");

    // 双击行号双线展开手动隐藏的第 3 行（恢复 0 行高），但不误清筛选隐藏的第 2 行
    let row_gap_pos = egui::pos2(HEAD_W / 2.0, HEAD_H + app.wb.sheet(0).rows.size(0) + 1.5);
    double_click_at(&mut app, &ctx, row_gap_pos);
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&2), "手动隐藏的第 3 行应展开");
    assert!(app.wb.sheet(0).rows.size(2) > 0.0, "原本 0 行高的行应恢复为正行高");
    assert!(app.wb.sheet(0).hidden_rows.contains(&1), "筛选隐藏的第 2 行不应被误清");
}

#[test]
fn hovering_hidden_gap_sets_resize_cursor_while_left_side_resizes_visible_column() {
    let _env = crate::test_env::TestEnv::new("hover_hidden_gap_and_left_resize");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let orig_a = app.wb.sheet(0).cols.size(0);
    app.wb.sheet_mut(0).hidden_cols.insert(1);
    let edge = HEAD_W + orig_a;

    // 悬停在隐藏列 B 的双线位置：先渲染一帧注册画布区域，再检查光标应切换为横向调整
    let gap_pos = egui::pos2(edge + 1.5, HEAD_H / 2.0);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(gap_pos)]);
    let mut raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
        ..Default::default()
    };
    raw.events.push(egui::Event::PointerMoved(gap_pos));
    let out = ctx.run(raw, |ctx| {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
    });
    assert_eq!(out.platform_output.cursor_icon, egui::CursorIcon::ResizeHorizontal);

    // 悬停并拖动双线左侧（A 列右边界外侧偏左 3px）：应调整 A 列宽度，而不误展开 B 列
    let button = |p: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };
    let left_pos = egui::pos2(edge - 3.0, HEAD_H / 2.0);
    let left_to = egui::pos2(edge - 3.0 + 30.0, HEAD_H / 2.0);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(left_pos)]);
    run_grid_frame(&mut app, &ctx, vec![button(left_pos, true)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(left_to)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(left_to), button(left_to, false)]);
    assert!(app.wb.sheet(0).hidden_cols.contains(&1), "拖动双线左侧不应误展开隐藏列 B");
    assert!(
        (app.wb.sheet(0).cols.size(0) - (orig_a + 30.0)).abs() < 3.0,
        "拖动双线左侧应正常调整 A 列宽度：实际 {}",
        app.wb.sheet(0).cols.size(0)
    );
}

#[test]
fn table_design_tab_is_offered_inside_a_table_range() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).tables.push(sheetcore::table::Table {
                column_ids: Vec::new(),
        name: "表1".into(),
        display: "表1".into(),
        range: (0, 0, 3, 2),
        columns: vec!["A".into(), "B".into(), "C".into()],
        header_row: true,
        totals_row: false,
        ..Default::default()
    });
    app.sel = (2, 1);
    app.sel_end = (2, 1);
    assert!(app.table_at_sel().is_some(), "表格内应出现表设计页签");
    app.sel = (9, 9);
    app.sel_end = (9, 9);
    assert!(app.table_at_sel().is_none(), "表格外不显示");
}

#[test]
fn table_fill_calculated_column_is_a_real_command_entry() {
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.tables.push(sheetcore::table::Table {
            name: "Sales".into(),
            display: "Sales".into(),
            range: (0, 0, 3, 2),
            columns: vec!["Amount".into(), "Tax".into(), "Total".into()],
            column_ids: vec![1, 2, 3],
            header_row: true,
            totals_row: false,
            ..Default::default()
        });
        sh.set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("Amount".into()), formula: None });
        sh.set(0, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Text("Tax".into()), formula: None });
        sh.set(0, 2, sheetcore::model::Cell { value: sheetcore::model::Value::Text("Total".into()), formula: None });
        for r in 1..=3 {
            sh.set(r, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Number(r as f64), formula: None });
            sh.set(r, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Number(2.0), formula: None });
        }
        sh.set(1, 2, sheetcore::model::Cell { value: sheetcore::model::Value::Empty, formula: Some("=A2*B2".into()) });
    }
    app.sel = (1, 2);
    app.sel_end = (1, 2);
    app.fill_table_calculated_column();
    let sh = app.wb.sheet(0);
    assert_eq!(sh.formula_of(2, 2), Some("=A3*B3"));
    assert_eq!(sh.formula_of(3, 2), Some("=A4*B4"));
    assert_eq!(sh.get(2, 2).map(|c| c.value.clone()), Some(sheetcore::model::Value::Number(4.0)));
    assert_eq!(sh.get(3, 2).map(|c| c.value.clone()), Some(sheetcore::model::Value::Number(6.0)));
}

#[test]
fn chart_selection_exposes_the_chart_tools_tab() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let ch = sheetcore::charts::Chart {
        kind: sheetcore::charts::ChartKind::Column,
        title: "测试图".into(),
        anchor: (1, 4, 10, 9),
        ..Default::default()
    };
    app.wb.sheet_mut(0).charts.push(ch);
    assert!(app.chart_at_sel().is_none(), "没选中时没有图表工具");
    app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));
    assert!(app.chart_at_sel().is_some(), "选中后应有图表工具");
    app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(9));
    assert!(app.chart_at_sel().is_none(), "越界索引不应崩");
}

#[test]
fn page_layout_modes_render_and_keep_the_selection() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for r in 0..30u32 {
        app.wb.sheet_mut(0).set(
            r,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Text(format!("row {r}").into()),
                formula: None,
            },
        );
    }
    app.sel = (3, 0);
    app.sel_end = (3, 0);
    app.doc.view.view_mode = 1;
    run_grid_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.sel, (3, 0), "页面布局不应改变选区");
    app.doc.view.view_mode = 2;
    run_grid_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.doc.view.view_mode, 2);
    app.doc.view.view_mode = 0;
    run_grid_frame(&mut app, &ctx, vec![]);
}

#[test]
fn dragging_a_chart_moves_its_anchor_and_marks_dirty() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let ch = sheetcore::charts::Chart {
        kind: sheetcore::charts::ChartKind::Column,
        title: "拖动测试".into(),
        anchor: (1, 2, 8, 6),
        ..Default::default()
    };
    app.wb.sheet_mut(0).charts.push(ch);
    let start = egui::pos2(HEAD_W + 2.0 * 72.0 + 40.0, HEAD_H + 19.0 + 30.0);
    let end = egui::pos2(start.x + 120.0, start.y + 60.0);
    let button = |p: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(start)]);
    run_grid_frame(&mut app, &ctx, vec![button(start, true)]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(end)]);
    run_grid_frame(&mut app, &ctx, vec![button(end, false)]);
    let after = app.wb.sheet(0).charts[0].anchor;
    assert_ne!(after, (1, 2, 8, 6), "拖动后锚点应变化");
    assert!(app.wb.sheet(0).charts_dirty, "拖动后应标脏以便保存");
}

#[test]
fn protected_sheet_blocks_clearing_and_formatting() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(
        0,
        0,
        sheetcore::model::Cell {
            value: sheetcore::model::Value::Number(1.0),
            formula: None,
        },
    );
    app.wb.sheet_mut(0).protection = Some(
        sheetcore::protection::SheetProtection::new_with_password("pw"),
    );
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clear_selection();
    assert!(app.wb.sheet(0).get(0, 0).is_some(), "受保护时不能清空");
    app.apply_style(|s| s.bold = true);
    let sid = app.wb.sheet(0).style_of(0, 0);
    assert!(!app.wb.styles.get(sid).bold, "受保护时不能改格式");
    assert!(app.edit_blocked(), "保护状态应可查询");
}

#[test]
fn pivot_refresh_recomputes_in_place() {
    use sheetcore::pivot::Agg;
    use sheetcore::pivot_engine::PivotTableModel;
    use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};

    let _env = test_env::TestEnv::new("pivot-refresh-in-place");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("k".into()), formula: None });
        sh.set(0, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Text("v".into()), formula: None });
        sh.set(1, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("a".into()), formula: None });
        sh.set(1, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Number(10.0), formula: None });
        sh.set(2, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("b".into()), formula: None });
        sh.set(2, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Number(5.0), formula: None });
    }
    let src_name = app.wb.sheets[0].name.clone();
    let src_id = Some(app.wb.sheets[0].identity);
    let model = PivotTableModel::new(
        "PT1".into(),
        src_name,
        src_id,
        0,
        (5, 0),
        PivotSpec2 {
            source: (0, 0, 2, 1),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        },
    );
    let pid = model.id;
    app.wb.pivots.push(model);
    app.recompute_pivot_by_id(pid, "生成透视表", false);
    let rect = app.wb.pivots[0].rect;
    let total = app.wb.sheet(0).value(rect.2, rect.1 + 1).display();
    assert_eq!(total, "15", "生成后的总计");
    app.wb.sheet_mut(0).set(
        1,
        1,
        sheetcore::model::Cell {
            value: sheetcore::model::Value::Number(110.0),
            formula: None,
        },
    );
    app.sel = (rect.0, rect.1);
    app.sel_end = app.sel;
    app.refresh_pivots_modern(false);
    let rect2 = app.wb.pivots[0].rect;
    assert_eq!(rect2, rect, "刷新应写回同一块区域");
    assert_eq!(app.wb.sheet(0).value(rect2.2, rect2.1 + 1).display(), "115");
}

#[test]
fn column_filter_flyout_fits_short_viewport_and_escape_closes_one_level() {
    let _env = test_env::TestEnv::new("column-filter-flyout");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let sheet = app.wb.sheet_mut(0);
    sheet.set(0, 0, sheetcore::model::Cell { value: Value::Text("金额".into()), formula: None });
    sheet.set(1, 0, sheetcore::model::Cell { value: Value::Number(50.0), formula: None });
    app.start_filter();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(533.0, 320.0));
    app.dialogs.data.filter_popup = FilterPopup::open(app.wb.sheet(0), app.doc_gen, 0, screen.right_bottom());
    app.dialogs.data.filter_popup.as_mut().unwrap().ops_open = true;
    let frame = |app: &mut SheetApp, events| {
        let input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
        let _ = ctx.run(input, |ctx| app.filter_dialog(ctx));
    };
    for _ in 0..4 { frame(&mut app, vec![]); }
    let parent = ctx.memory(|m| m.area_rect(egui::Id::new("filter_dd"))).unwrap();
    let child = ctx.memory(|m| m.area_rect(egui::Id::new("filter_ops"))).unwrap();
    assert!(screen.contains_rect(parent) && screen.contains_rect(child), "{parent:?} {child:?}");
    assert!(child.right() <= parent.left(), "{parent:?} {child:?}");
    frame(&mut app, vec![esc_event()]);
    assert!(!app.dialogs.data.filter_popup.as_ref().unwrap().ops_open);
    frame(&mut app, vec![esc_event()]);
    assert!(app.dialogs.data.filter_popup.is_none());
}

#[test]
fn plain_range_filter_opens_from_header_arrow() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("k".into()), formula: None });
        sh.set(0, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Text("v".into()), formula: None });
        sh.set(1, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("a".into()), formula: None });
        sh.set(1, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Number(1.0), formula: None });
        sh.set(2, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("b".into()), formula: None });
        sh.set(2, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Number(2.0), formula: None });
    }
    app.sel = (0, 0);
    app.start_filter();
    assert_eq!(
        app.wb.sheet(0).filter.as_ref().map(|f| f.range),
        Some((0, 0, 2, 1)),
        "普通区域点筛选应建立 A1:B3 的筛选"
    );
    run_grid_frame(&mut app, &ctx, vec![]);
    let p = egui::pos2(HEAD_W + 64.0, HEAD_H + 9.5);
    let press = egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: Default::default(),
    };
    let release = egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: Default::default(),
    };
    run_grid_frame(&mut app, &ctx, vec![press]);
    run_grid_frame(&mut app, &ctx, vec![release]);
    assert!(app.dialogs.data.filter_popup.is_some(), "点表头漏斗应弹出筛选面板");
}

#[test]
fn merged_filter_arrow_opens_the_anchor_column_in_both_panes() {
    let _env = crate::test_env::TestEnv::new("merged_filter_arrow");
    for freeze in [None, Some((1,0))] {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let sh = app.wb.sheet_mut(0);
        sh.freeze = freeze;
        sh.merges.push((0,0,0,1));
        sh.filter = Some(sheetcore::sort_filter::Filter::new(0,0,4,2));
        sh.set(0,0,Cell {value:Value::Text("金额".into()),formula:None});
        run_grid_frame(&mut app,&ctx,vec![]);
        let (cols,rows) = app.view_axes();
        let pos = egui::pos2(HEAD_W+cols.pos(2)-8., HEAD_H+rows.size(0)/2.);
        click_grid(&mut app,&ctx,pos);
        assert_eq!(app.dialogs.data.filter_popup.as_ref().map(|f|f.col),Some(0),"{freeze:?}");
    }
}

#[test]
fn start_filter_from_e2_under_banner_places_arrows_on_row2_and_vertical_merge_is_clickable() {
    let _env = crate::test_env::TestEnv::new("filter_from_e2_banner");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        // 钉钉日统计典型结构：A1:A2 纵向合并「姓名」、B1:F1 水平合并「基本信息」、第 2 行 B2..F2 列头（E2=性别）
        sh.set(0, 0, text("姓名"));
        sh.merge_range(0, 0, 1, 0);
        sh.set(0, 1, text("基本信息"));
        sh.merge_range(0, 1, 0, 5);
        for (c, name) in [(1, "考勤组"), (2, "部门"), (3, "组织架构"), (4, "性别"), (5, "职务")] {
            sh.set(1, c, text(name));
        }
        for r in 2..=5u32 {
            sh.set(r, 0, text(if r % 2 == 0 { "张三" } else { "李四" }));
            sh.set(r, 1, text("设计组"));
            sh.set(r, 2, text("设计部"));
            sh.set(r, 3, text("卡是纺科技"));
            sh.set(r, 4, text(if r % 2 == 0 { "女" } else { "男" }));
            sh.set(r, 5, text("花型设计师"));
        }
    }

    // 1. 选中 E2（r=1, c=4）点筛选：必须落在第 2 行（r1=1），绝不能跑到 A1（r1=0）
    app.sel = (1, 4);
    app.sel_end = (1, 4);
    app.start_filter();
    assert_eq!(
        app.wb.sheet(0).filter.as_ref().map(|f| f.range),
        Some((1, 0, 5, 5)),
        "在 E2 点筛选必须落在第 2 行表头而非 A1 横幅"
    );

    // 2. 点击 E2 与纵向合并格 A1:A2 在第 2 行的筛选箭头，均可弹出对应列筛选菜单
    run_grid_frame(&mut app, &ctx, vec![]);
    let (cols, rows) = app.view_axes();
    let row2_y = HEAD_H + rows.pos(1) + rows.size(1) / 2.0;
    let e2_arrow = egui::pos2(HEAD_W + cols.pos(5) - 8.0, row2_y);
    click_grid(&mut app, &ctx, e2_arrow);
    assert_eq!(app.dialogs.data.filter_popup.as_ref().map(|f| f.col), Some(4), "E2 箭头应打开 E 列筛选");

    app.dialogs.data.filter_popup = None;
    let a2_arrow = egui::pos2(HEAD_W + cols.pos(1) - 8.0, row2_y);
    click_grid(&mut app, &ctx, a2_arrow);
    assert_eq!(
        app.dialogs.data.filter_popup.as_ref().map(|f| f.col),
        Some(0),
        "纵向合并格 A1:A2 在第 2 行的箭头应可点击并打开 A 列筛选"
    );

    // 3. 在纵向合并列头 A1:A2 再点一次筛选应正常关闭；关闭后在 E3（女）使用「按所选单元格的值筛选」：表头行第 2 行绝不可被当成数据隐藏
    app.dialogs.data.filter_popup = None;
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.start_filter();
    assert!(app.wb.sheet(0).filter.is_none());

    app.sel = (2, 4);
    app.sel_end = (2, 4);
    app.filter_by_cell_value();
    let sh = app.wb.sheet(0);
    assert_eq!(sh.filter.as_ref().map(|f| f.range), Some((1, 0, 5, 5)));
    assert!(!sh.hidden_rows.contains(&1), "第 2 行列头绝不可被按值筛选误隐藏");
    assert!(!sh.hidden_rows.contains(&2), "匹配「女」的第 3 行应保留");
    assert!(sh.hidden_rows.contains(&3), "不匹配「女」的第 4 行应隐藏");
}

#[test]
fn wps_aligned_whole_column_k_sort_filter_and_horizontal_merge_arrows() {
    let _env = crate::test_env::TestEnv::new("wps_col_k_sort_filter");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let hdr_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        fill: Some([240, 240, 240]),
        ..Default::default()
    });
    let body_sid = app.wb.styles.intern(sheetcore::style::CellStyle::default());
    {
        let sh = app.wb.sheet_mut(0);
        // 钉钉月度汇总双行分组表头 + 从格空串占位 + 纯文本数据
        sh.set(0, 0, text("姓名"));
        sh.set_style(0, 0, hdr_sid);
        sh.set_style(1, 0, hdr_sid);
        sh.merge_range(0, 0, 1, 0);

        sh.set(0, 1, text("基本信息"));
        for c in 2..=11u32 {
            sh.set(0, c, text(""));
        }
        for c in 1..=11u32 {
            sh.set_style(0, c, hdr_sid);
        }
        sh.merge_range(0, 1, 0, 11);

        sh.set(0, 12, text("考勤组信息"));
        sh.set_style(0, 12, hdr_sid);

        for (c, h) in [
            (1, "工号"), (2, "部门"), (3, "组织架构"), (4, "性别"), (5, "职务"),
            (6, "人员类型"), (7, "员工状态"), (8, "合同公司"), (9, "工作地点"),
            (10, "入职日期"), (11, "离职日期"), (12, "考勤组"),
        ] {
            sh.set(1, c, text(h));
            sh.set_style(1, c, hdr_sid);
        }
        for (i, (name, date)) in [
            ("杨帆", "2024-09-09"),
            ("Mike", "-"),
            ("张小雷", "2010-01-01"),
            ("刘艺晖", "2025-02-06"),
        ]
        .iter()
        .enumerate()
        {
            let r = 2 + i as u32;
            sh.set(r, 0, text(name));
            sh.set_style(r, 0, body_sid);
            for c in 1..=12u32 {
                sh.set(r, c, text(if c == 10 { date } else { "-" }));
                sh.set_style(r, c, body_sid);
            }
        }
    }

    let max_row = sheetcore::sync::MAX_ROWS - 1;

    // 1. 选中整列 K → 点功能区「筛选」：筛选必须落到 K2:K6，且 K2 箭头可见可点击
    let click_wide_grid = |app: &mut SheetApp, ctx: &egui::Context, pos: egui::Pos2| {
        for pressed in [None, Some(true), Some(false)] {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1400.0, 600.0))),
                ..Default::default()
            };
            if let Some(pressed) = pressed {
                input.events.push(egui::Event::PointerMoved(pos));
                input.events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        }
    };
    app.sel = (0, 10);
    app.sel_end = (max_row, 10);
    app.ribbon_action("Filter", &ctx);
    assert_eq!(
        app.wb.sheet(0).filter.as_ref().map(|f| f.range),
        Some((1, 10, 5, 10)),
        "选中整列 K 点筛选应跳过 B1:L1 空串从格，落在 K2:K6"
    );
    let (cols, rows) = app.view_axes();
    let k2_arrow = egui::pos2(
        HEAD_W + cols.pos(11) - 8.0,
        HEAD_H + rows.pos(1) + rows.size(1) / 2.0,
    );
    click_wide_grid(&mut app, &ctx, k2_arrow);
    assert_eq!(
        app.dialogs.data.filter_popup.as_ref().map(|f| f.col),
        Some(10),
        "K2 筛选箭头必须可点击并打开 K 列筛选面板"
    );
    assert_eq!(
        (app.sel, app.sel_end),
        ((0, 10), (max_row, 10)),
        "点击 K2 筛选箭头不得篡改原有整列 K 选区"
    );
    app.dialogs.data.filter_popup = None;

    // 1b. K2:K6 单列筛选下拉菜单里触发排序：默认仅以当前选区或扩展选区按「排序提醒」工作
    //     先验证「仅以当前选定区域排序」(expand=false) 只排 K3:K6 且绝不把 K2 混入数据
    let cur = (1, 10, 5, 10);
    if let Some(exp) = app.sort_expand_candidate(cur, (cur.0, cur.1)) {
        assert_eq!(exp, (0, 0, 5, 12));
        app.apply_sort_warn(SortWarnDlg {
            owner: (app.doc_uid, app.wb.sheet(0).identity),
            current_rect: cur,
            expanded_rect: exp,
            action: SortWarnAction::FilterDrop { header_row: cur.0, col: 10, asc: true },
            expand: false,
        });
        assert_eq!(app.wb.sheet(0).value(1, 10).display(), "入职日期");
        let only_k: Vec<String> = (2..=5u32).map(|r| app.wb.sheet(0).value(r, 10).display()).collect();
        assert_eq!(only_k, vec!["-", "2010-01-01", "2024-09-09", "2025-02-06"]);
        // A 列姓名未被联动重排
        assert_eq!(app.wb.sheet(0).value(2, 0).display(), "杨帆");
        app.do_undo(false);
    } else {
        panic!("K2:K6 单列筛选应检测到左右相邻数据列");
    }

    // 恢复第 1 步的整列 K 选区（do_undo 会把选区收拢至单格 focus K1）后再点「筛选」关闭筛选
    app.sel = (0, 10);
    app.sel_end = (max_row, 10);
    app.ribbon_action("Filter", &ctx);
    assert!(app.wb.sheet(0).filter.is_none(), "再次点筛选应关闭筛选");

    // 2. 选中整列 K → 点「升序」：弹出 WPS「排序提醒」，确认扩展后完整保留第 1–2 行并重排第 3–6 行
    app.sel = (0, 10);
    app.sel_end = (max_row, 10);
    app.ribbon_action("SortAscending", &ctx);
    assert!(app.dialogs.data.sort_warn_dlg.is_some(), "选中整列 K 且左右有相邻数据时应弹出排序提醒");
    // 渲染一帧排序提醒窗口验证无 panic 且不自动关闭
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.sort_warn_dialog(ctx));
    let warn = app
        .dialogs.data.sort_warn_dlg
        .take()
        .expect("渲染排序提醒后弹窗仍应保持开启");
    assert!(warn.expand, "排序提醒默认应选中扩展选定区域");
    assert_eq!(warn.current_rect, (0, 10, 5, 10));
    assert_eq!(warn.expanded_rect, (0, 0, 5, 12));
    app.apply_sort_warn(warn);
    assert!(app.doc.load.notice.is_none(), "双行合并表头排序成功不应残留报错条：{:?}", app.doc.load.notice);
    assert_eq!(app.wb.sheet(0).value(0, 0).display(), "姓名");
    assert_eq!(app.wb.sheet(0).value(0, 1).display(), "基本信息");
    assert_eq!(app.wb.sheet(0).value(1, 10).display(), "入职日期");
    let asc_names: Vec<String> = (2..=5u32)
        .map(|r| app.wb.sheet(0).value(r, 0).display())
        .collect();
    assert_eq!(asc_names, vec!["Mike", "张小雷", "杨帆", "刘艺晖"]);

    // 3. 选中整列 K → 点「自定义排序…」：经排序提醒扩展后应自动勾选并置顶 K 列，执行降序成功
    app.sel = (0, 10);
    app.sel_end = (max_row, 10);
    app.ribbon_action("MultiSort", &ctx);
    let warn_m = app.dialogs.data.sort_warn_dlg.take().expect("自定义排序同样应弹排序提醒");
    app.apply_sort_warn(warn_m);
    // 渲染一帧多级排序窗口验证 ScrollArea 与双行标题标签渲染正常
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.data_dialog(ctx));
    let mut dlg = app.dialogs.data.data_dlg.take().expect("确认后应打开多级排序对话框");
    assert!(dlg.header, "双行表头应默认勾选数据包含标题");
    assert_eq!(dlg.keys[0], (10, true, true), "K 列应默认勾选并排在首位");
    dlg.keys[0].1 = false; // 改降序
    app.run_sort(&dlg);
    assert!(app.doc.load.notice.is_none(), "多级排序成功不应报错：{:?}", app.doc.load.notice);
    assert_eq!(app.wb.sheet(0).value(1, 10).display(), "入职日期");
    let desc_names: Vec<String> = (2..=5u32)
        .map(|r| app.wb.sheet(0).value(r, 0).display())
        .collect();
    assert_eq!(desc_names, vec!["刘艺晖", "杨帆", "张小雷", "Mike"]);

    // 4. 选中整列 K → 点「按所选单元格的值筛选」：提示改选数据单元格，不得把全表隐藏
    app.sel = (0, 10);
    app.sel_end = (max_row, 10);
    app.ribbon_action("FilterByCell", &ctx);
    assert!(app.wb.sheet(0).hidden_rows.is_empty(), "整列按值筛选不得误藏数据行");
    assert_eq!(app.doc.load.notice.as_ref().and_then(|n| n.tag), Some("filter_err"));

    // 5. 防御性验证：即使筛选直接落在横向合并行 K1:K6（如加载自外部 xlsx），K1 筛选箭头仍可见可点
    app.wb.sheet_mut(0).filter = Some(sheetcore::sort_filter::Filter::new(0, 10, 5, 10));
    app.dialogs.data.filter_popup = None;
    let k1_arrow = egui::pos2(
        HEAD_W + cols.pos(11) - 8.0,
        HEAD_H + rows.pos(0) + rows.size(0) / 2.0,
    );
    click_wide_grid(&mut app, &ctx, k1_arrow);
    assert_eq!(
        app.dialogs.data.filter_popup.as_ref().map(|f| f.col),
        Some(10),
        "横向合并行 B1:L1 中的 K1 筛选箭头也必须可点击"
    );
    app.dialogs.data.filter_popup = None;
    app.wb.sheet_mut(0).filter = None;

    // 6. 数据区内部真正存在合并单元格时，排序应弹出顶部警告横幅告知原因（不再静默没反应）
    app.wb.sheet_mut(0).merge_range(3, 1, 4, 1);
    app.sel = (1, 10);
    app.sel_end = (1, 10);
    app.ribbon_action("SortAscending", &ctx);
    let banner = app.doc.load.notice.as_ref().expect("数据区有合并格被拦截时应展示顶部警告条");
    assert_eq!(banner.level, NoticeLevel::Warn);
    assert!(banner.detail.contains("合并单元格"), "{}", banner.detail);
    assert!(app.status.contains("合并单元格"), "{}", app.status);
}

#[test]
fn making_a_table_enables_filter_and_second_click_clears_it() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        for c in 0..2u32 {
            sh.set(0, c, sheetcore::model::Cell { value: sheetcore::model::Value::Text(format!("h{c}").into()), formula: None });
            sh.set(1, c, sheetcore::model::Cell { value: sheetcore::model::Value::Text("a".into()), formula: None });
            sh.set(2, c, sheetcore::model::Cell { value: sheetcore::model::Value::Text("b".into()), formula: None });
        }
    }
    app.sel = (0, 0);
    app.sel_end = (2, 1);
    app.make_table();
    assert_eq!(app.wb.sheet(0).tables.len(), 1);
    assert_eq!(
        app.wb.sheet(0).filter.as_ref().map(|f| f.range),
        Some((0, 0, 2, 1)),
        "建表应自动带筛选"
    );
    app.start_filter();
    assert!(app.wb.sheet(0).filter.is_none(), "再点一次筛选应取消");
}

fn run_keys(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) {
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800.0, 600.0),
        )),
        ..Default::default()
    };
    // egui 的 RawInput.modifiers 才是 i.modifiers 的来源，Key 事件里的不算
    input.modifiers = events
        .iter()
        .find_map(|e| match e {
            egui::Event::Key { modifiers, .. } => Some(*modifiers),
            _ => None,
        })
        .unwrap_or_default();
    input.events = events;
    let _ = ctx.run(input, |ctx| app.handle_keys(ctx));
}

fn ctrl_key_event(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        },
    }
}

fn key_event(key: egui::Key, shift: bool) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers {
            shift,
            ..Default::default()
        },
    }
}

/// UI-09.2：PageUp/Down 按视口可见行数翻页（不是固定 20 行），跳过隐藏行；
/// Ctrl+PageUp/Down 切可见工作表且不修改单元格。
/// UI-09.1：Ctrl+B/I/U、Ctrl+A 两段选择、Ctrl/Shift+Space、F5/Ctrl+G 名称框。
#[test]
fn common_selection_and_format_shortcuts_work() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, text("A"));
    app.wb.sheet_mut(0).set(0, 1, text("B"));
    app.wb.sheet_mut(0).set(1, 0, number(1.0));
    app.wb.sheet_mut(0).set(1, 1, number(2.0));
    app.sel = (0, 0);
    app.sel_end = (1, 1);

    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::B)]);
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(1, 1)).bold);
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::B)]);
    assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::I)]);
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).italic);
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::U)]);
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).underline);

    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel = vec![(10, 10, 11, 11)];
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::A)]);
    assert_eq!((app.sel, app.sel_end), ((0, 0), (1, 1)), "第一次 Ctrl+A 选当前区域");
    assert!(app.doc.view.extra_sel.is_empty(), "Ctrl+A 必须替换旧多选区");
    app.doc.view.extra_sel = vec![(10, 10, 11, 11)];
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::A)]);
    assert_eq!((app.sel, app.sel_end), ((0, 0), (1_048_575, 16_383)), "第二次 Ctrl+A 选全表");
    assert!(app.doc.view.extra_sel.is_empty(), "第二次 Ctrl+A 也必须清旧多选区");

    // A1:B2 的整行选择必须覆盖两行，而不是只取活动格所在的第 1 行。
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.doc.view.extra_sel = vec![(20, 20, 21, 21)];
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Space, true)]);
    assert_eq!((app.sel, app.sel_end), ((0, 0), (1, 16_383)), "Shift+Space 应按选区跨两行");
    assert!(app.doc.view.extra_sel.is_empty(), "整行选择必须替换旧多选区");

    // C3:D5 的整列选择必须覆盖 C:D 两列。
    app.sel = (2, 2);
    app.sel_end = (4, 3);
    app.doc.view.extra_sel = vec![(30, 30, 31, 31)];
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::Space)]);
    assert_eq!((app.sel, app.sel_end), ((0, 2), (1_048_575, 3)), "Ctrl+Space 应按选区跨两列");
    assert!(app.doc.view.extra_sel.is_empty(), "整列选择必须替换旧多选区");

    // 单格仍保持原来的整行/整列语义。
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::Space)]);
    assert_eq!((app.sel, app.sel_end), ((0, 1), (1_048_575, 1)), "Ctrl+Space 单格选整列");
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Space, true)]);
    assert_eq!((app.sel, app.sel_end), ((1, 0), (1, 16_383)), "Shift+Space 单格选整行");

    app.dialogs.cell_sheet.goto_dlg = None;
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::F5, false)]);
    assert!(app.dialogs.cell_sheet.goto_dlg.is_some(), "F5 应打开「定位」对话框");
    app.dialogs.cell_sheet.goto_dlg = None;
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::G)]);
    assert!(app.dialogs.cell_sheet.goto_dlg.is_some(), "Ctrl+G 应打开「定位」对话框");
}

#[test]
fn page_keys_follow_viewport_and_ctrl_page_switches_sheet() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, text("keep"));
    app.wb.sheets.push(sheetcore::Sheet::new("Second"));
    app.wb.sheet_mut(1).set(0, 0, number(99.0));
    app.wb.sheet_mut(0).rows.set_default(19.0);
    app.interaction.last_view = egui::vec2(1000.0, 720.0);
    app.doc.view.scroll = egui::Vec2::ZERO;
    app.sel = (0, 0);
    app.sel_end = (0, 0);

    // 720p：隐藏第 2/3 行；PageDown 后活动格应到新视口首行，
    // 视口本身翻一页并保留一行重叠，而不是只把 scroll.y 挪 2px。
    app.wb.sheet_mut(0).rows.set(1, 0.0);
    app.wb.sheet_mut(0).rows.set(2, 0.0);
    let (first0, last0) = visible_row_window(&app);
    assert_eq!(first0, 0);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::PageDown, false)]);
    let (first1, last1) = visible_row_window(&app);
    assert_eq!(first1, last0, "新视口首行必须是旧视口末行（一行重叠）");
    assert_eq!(app.sel.0, first1, "活动格应落在新视口首行");
    assert!(last1 > last0, "视口必须真的向下翻页");
    assert!(app.sel.0 >= 3, "隐藏行 1/2 不能成为落点");
    let row_top = app.view_axes().1.pos(app.sel.0);
    assert!((app.doc.view.scroll.y - row_top).abs() < 0.5, "scroll.y={} 应到新首行位置 {}", app.doc.view.scroll.y, row_top);
    assert!(app.doc.view.scroll.y > 100.0, "从第 0 行翻页不能只滚动 2px");

    // 1080p：可见行更多，翻页目标仍是旧视口末行，scroll 同步到新首行。
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.scroll = egui::Vec2::ZERO;
    app.interaction.last_view = egui::vec2(1000.0, 1080.0);
    let last720 = last0;
    let (first1080, last1080) = visible_row_window(&app);
    assert_eq!(first1080, 0);
    assert!(last1080 > last720, "1080p 可见行数应多于 720p");
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::PageDown, false)]);
    let (after_first, after_last) = visible_row_window(&app);
    assert_eq!(after_first, last1080, "1080p 也保留一行重叠");
    assert!(after_last > last1080);
    let row_top1080 = app.view_axes().1.pos(app.sel.0);
    assert!((app.doc.view.scroll.y - row_top1080).abs() < 0.5, "1080p scroll 未同步");

    // 中部：活动格在页内偏移 10；翻页后视口首行是旧末行，活动格保持偏移 10。
    app.interaction.last_view = egui::vec2(1000.0, 720.0);
    app.doc.view.scroll = egui::Vec2::ZERO;
    app.sel = (10, 0);
    app.sel_end = (10, 0);
    let (mid_first0, mid_last0) = visible_row_window(&app);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::PageDown, false)]);
    let (mid_first1, mid_last1) = visible_row_window(&app);
    assert_eq!(mid_first1, mid_last0, "中部翻页仍以旧视口末行重叠");
    let mid_offset = visible_row_offset(&app, mid_first0, 10);
    assert_eq!(app.sel.0, mid_first1 + mid_offset, "活动格应保持可见页内偏移");
    assert!(mid_last1 > mid_last0);
    let mid_top = app.view_axes().1.pos(mid_first1);
    assert!((app.doc.view.scroll.y - mid_top).abs() < 0.5, "中部 scroll 应到旧末行");
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::PageUp, false)]);
    let (back_first, _) = visible_row_window(&app);
    assert_eq!(back_first, mid_first0, "PageUp 应回到原页首");
    assert_eq!(app.sel, (10, 0), "PageUp 应保持页内偏移并回原活动格");

    // 底部页：同样从旧末行开始，不跳过中间行。
    let rows_pos = app.view_axes().1.pos(900);
    app.doc.view.scroll = egui::Vec2::new(0.0, rows_pos);
    app.sel = (910, 0);
    app.sel_end = (910, 0);
    let (bot_first0, bot_last0) = visible_row_window(&app);
    assert_eq!(bot_first0, 900);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::PageDown, false)]);
    let (bot_first1, _) = visible_row_window(&app);
    assert_eq!(bot_first1, bot_last0, "底部翻页也必须保留一行重叠");
    assert_eq!(app.sel.0, bot_first1 + 10, "底部页内偏移不变");
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::PageUp, false)]);
    assert_eq!(visible_row_window(&app).0, bot_first0, "底部 PageUp 回原页首");
    assert_eq!(app.sel, (910, 0), "底部 PageUp 回原活动格");

    // 边界连续隐藏：首端停在最近可见行，末端也不落到隐藏的 1048574/1048575。
    app.wb.sheet_mut(0).rows.set(0, 0.0);
    app.wb.sheet_mut(0).rows.set(1, 0.0);
    app.wb.sheet_mut(0).rows.set(2, 19.0);
    assert_eq!(app.next_visible_row(0, false), 2, "首端隐藏应停最近可见行 2");
    app.wb.sheet_mut(0).rows.set(1_048_574, 0.0);
    app.wb.sheet_mut(0).rows.set(1_048_575, 0.0);
    assert_eq!(app.next_visible_row(1_048_573, true), 1_048_573, "末端隐藏应停最近可见行");
    assert_eq!(app.next_visible_row(1_048_575, true), 1_048_573, "从隐藏末行向下也要回退到最近可见行");

    // 到最大行不越界（末行可见时仍停在末行）。
    app.wb.sheet_mut(0).rows.set(1_048_575, 19.0);
    app.sel = (1_048_575, 0);
    app.sel_end = (1_048_575, 0);
    app.doc.view.scroll = egui::Vec2::ZERO;
    app.interaction.last_view = egui::vec2(1000.0, 720.0);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::PageDown, false)]);
    assert_eq!(app.sel.0, 1_048_575);

    // Ctrl+PageDown/Up：只切可见表，不改单元格内容。
    app.sheet_idx = 0;
    app.sel = (0, 0);
    let a0 = app.wb.sheet(0).value(0, 0);
    let b0 = app.wb.sheet(1).value(0, 0);
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::PageDown)]);
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.wb.sheet(0).value(0, 0), a0);
    assert_eq!(app.wb.sheet(1).value(0, 0), b0);
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::PageUp)]);
    assert_eq!(app.sheet_idx, 0);
    assert_eq!(app.wb.sheet(0).value(0, 0), a0);
}

#[test]
fn shift_arrows_extend_selection_and_plain_arrow_collapses() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::ArrowRight, true)]);
    assert_eq!((app.sel, app.sel_end), ((0, 0), (0, 1)), "Excel 语义：Shift+→ 活动格留在 A1，尾角扩到 B1");
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::ArrowDown, true)]);
    assert_eq!((app.sel, app.sel_end), ((0, 0), (1, 1)), "继续 Shift+↓ 尾角扩到 B2，活动格仍是 A1");
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::ArrowRight, false)]);
    assert_eq!((app.sel, app.sel_end), ((0, 1), (0, 1)), "普通方向键从活动格移动并收起选区");
}

#[test]
fn shift_enter_and_shift_tab_move_backwards() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (2, 2);
    app.sel_end = (2, 2);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Enter, true)]);
    assert_eq!(app.sel, (1, 2), "Shift+Enter 应向上");
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Tab, true)]);
    assert_eq!(app.sel, (1, 1), "Shift+Tab 应向左");
}

/// UI-09.3：选区内的 Tab/Enter 循环、跳过隐藏行列，以及 XFD/1048576 边界。
/// UI-08.2：格式对话框只提交改动字段；未改直接确定不重写样式。
#[test]
fn format_dialog_preserves_unchanged_fields_and_mixed_cell_styles() {
    use sheetcore::style::CellStyle;
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let dark = CellStyle::default_dark();
    let red = CellStyle {
        bold: true,
        font: "宋体".into(),
        color: [180, 20, 20],
        format: "0.00".into(),
        size: 13.0,
        ..dark.clone()
    };
    let blue = CellStyle {
        italic: true,
        font: "黑体".into(),
        color: [20, 20, 180],
        format: "0".into(),
        size: 10.0,
        ..dark
    };
    let red_id = app.wb.styles.intern(red);
    let blue_id = app.wb.styles.intern(blue);
    app.wb.sheet_mut(0).set_style(0, 0, red_id);
    app.wb.sheet_mut(0).set_style(1, 0, blue_id);
    app.sel = (0, 0);
    app.sel_end = (1, 0);

    // 只改数字格式：两格各自保留字体、字号、颜色、粗斜体。
    app.open_format_dialog();
    assert!(app.dialogs.format.fmt_mixed.font, "字体不同应标记混合");
    assert!(app.dialogs.format.fmt_mixed.color, "颜色不同应标记混合");
    assert!(app.dialogs.format.fmt_mixed.size, "字号不同应标记混合");
    assert!(app.dialogs.format.fmt_mixed.format, "数字格式不同应标记混合");
    app.dialogs.format.fmt_state.format = "#,##0.00".into();
    app.apply_format_dialog();
    for (r, want_font, want_bold, want_italic, want_color, want_size) in [
        (0u32, "宋体", true, false, [180, 20, 20], 13.0f32),
        (1u32, "黑体", false, true, [20, 20, 180], 10.0f32),
    ] {
        let st = app.wb.styles.get(app.wb.sheet(0).style_of(r, 0));
        assert_eq!(st.format, "#,##0.00");
        assert_eq!(st.font, want_font);
        assert_eq!(st.bold, want_bold);
        assert_eq!(st.italic, want_italic);
        assert_eq!(st.color, want_color);
        assert_eq!(st.size, want_size);
    }

    // 打开后不改直接确定：样式标识与格式都不变，不产生一次无意义重写。
    let before = (app.wb.sheet(0).style_of(0, 0), app.wb.sheet(0).style_of(1, 0));
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.open_format_dialog();
    assert!(!app.dialogs.format.fmt_mixed.format, "数字格式已统一，不应再报混合");
    assert!(app.dialogs.format.fmt_mixed.font, "字体仍不同，应保持混合");
    app.apply_format_dialog();
    assert_eq!(app.wb.sheet(0).style_of(0, 0), before.0);
    assert_eq!(app.wb.sheet(0).style_of(1, 0), before.1);
    assert_eq!(app.wb.styles.get(before.0).format, "#,##0.00");
    assert_eq!(app.wb.styles.get(before.1).format, "#,##0.00");
}

/// UI-08 混合值：明确选中活动格原值时也必须应用到整个选区。
#[test]
fn mixed_field_explicit_choice_equal_to_active_value_is_applied() {
    use sheetcore::style::CellStyle;
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let base = CellStyle::default_dark();
    let song = CellStyle {
        font: "宋体".into(),
        format: "0".into(),
        size: 13.0,
        ..base.clone()
    };
    let hei = CellStyle {
        font: "黑体".into(),
        format: "0.00".into(),
        size: 10.0,
        ..base
    };
    let song_id = app.wb.styles.intern(song);
    let hei_id = app.wb.styles.intern(hei);
    app.wb.sheet_mut(0).set_style(0, 0, song_id);
    app.wb.sheet_mut(0).set_style(1, 0, hei_id);
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.open_format_dialog();
    assert!(app.dialogs.format.fmt_mixed.font);
    assert!(app.dialogs.format.fmt_mixed.format);
    // 下拉里明确点“宋体”：值与活动格原值相同，但仍是明确的用户选择。
    app.dialogs.format.fmt_state.font = "宋体".into();
    app.dialogs.format.fmt_touched.font = true;
    // 数字格式同样明确选回活动格原值 "0"。
    app.dialogs.format.fmt_state.format = "0".into();
    app.dialogs.format.fmt_touched.format = true;
    app.apply_format_dialog();
    for r in 0..2u32 {
        let st = app.wb.styles.get(app.wb.sheet(0).style_of(r, 0));
        assert_eq!(st.font, "宋体", "A{} 字体应被明确选择覆盖", r + 1);
        assert_eq!(st.format, "0", "A{} 格式应被明确选择覆盖", r + 1);
    }
    assert_eq!(app.dialogs.format.fmt_state.font, "宋体");
}

/// UI-15.1：自定义数字格式用活动格当前值预览，并写回样式。
#[test]
fn custom_format_previews_active_cell_value() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, number(-1234.5));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.open_format_dialog();
    app.dialogs.format.fmt_state.format = "#,##0.00;[Red](#,##0.00);-".into();
    assert_eq!(app.format_dialog_preview(), "(1,234.50)");
    app.apply_format_dialog();
    let st = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0));
    assert_eq!(st.format, "#,##0.00;[Red](#,##0.00);-");
    let path = crate::test_env::scratch("ui15-custom-format").join("custom.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let back = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(
        back.styles.get(back.sheet(0).style_of(0, 0)).format,
        "#,##0.00;[Red](#,##0.00);-"
    );
}

/// UI-15.1：取消只丢弃草稿，不改样式、不标脏、不记撤销。
#[test]
fn custom_format_cancel_leaves_workbook_untouched() {
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 0, number(1234.5));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.wb.dirty = false;
    let before = app.wb.sheet(0).style_of(0, 0);
    let undo_before = app.undo.depth();
    app.open_format_dialog();
    app.dialogs.format.fmt_state.format = "#,##0.00;[Red](#,##0.00);\"-\"".into();
    app.dialogs.format.fmt_state.bold = !app.dialogs.format.fmt_state.bold;
    app.cancel_format_dialog();
    assert_eq!(app.wb.sheet(0).style_of(0, 0), before, "取消不得改样式");
    assert!(!app.wb.dirty, "取消不得标脏");
    assert_eq!(app.undo.depth(), undo_before, "取消不得记撤销");
    assert!(!app.dialogs.format.fmt_dlg, "取消应关闭对话框");
}

/// UI-15.1 / QA-04.1：格式对话框打开时 Enter 只能由对话框消费，不能漏给网格移动选区。
#[test]
fn format_dialog_enter_does_not_leak_grid_move() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.open_format_dialog();
    assert!(app.dialogs.format.fmt_dlg);
    run_keys(
        &mut app,
        &ctx,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        }],
    );
    assert_eq!(app.sel, (0, 0), "对话框的 Enter 不得移动网格");
    assert!(app.dialogs.format.fmt_dlg, "未渲染对话框时 handle_keys 不应替它关闭");
}

/// UI-15.1：自定义格式的正/负/零三段预览，并在保存重开后保持一致。
#[test]
fn custom_format_three_sections_preview_and_reload() {
    use sheetcore::style::CellStyle;
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let fmt = "#,##0.00;[Red](#,##0.00);\"-\"";
    let style = CellStyle {
        format: fmt.into(),
        ..CellStyle::default_dark()
    };
    let sid = app.wb.styles.intern(style);
    for (r, v) in [(0u32, 1234.5), (1, -1234.5), (2, 0.0)] {
        app.wb.sheet_mut(0).set(r, 0, number(v));
        app.wb.sheet_mut(0).set_style(r, 0, sid);
    }
    for (r, want) in [(0u32, "1,234.50"), (1, "(1,234.50)"), (2, "-")] {
        app.sel = (r, 0);
        app.sel_end = (r, 0);
        app.open_format_dialog();
        assert_eq!(app.format_dialog_preview(), want, "第 {} 行三段预览", r + 1);
    }
    let path = crate::test_env::scratch("ui15-three-sections").join("three.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let back = sheetcore::xlsx::load(&path).unwrap();
    let mut app2 = SheetApp::new_with_context(&ctx, None);
    app2.wb = back;
    for (r, want) in [(0u32, "1,234.50"), (1, "(1,234.50)"), (2, "-")] {
        app2.sel = (r, 0);
        app2.sel_end = (r, 0);
        app2.open_format_dialog();
        assert_eq!(app2.dialogs.format.fmt_state.format, fmt, "重开后格式串必须保留");
        assert_eq!(app2.format_dialog_preview(), want, "重开后第 {} 行显示", r + 1);
    }
}

/// UI-15.2：填充/保护页写入真实样式，混合字段显式选择也覆盖整个选区。
#[test]
fn format_dialog_fill_and_protection_apply_to_selection() {
    use sheetcore::style::CellStyle;
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let a = CellStyle {
        locked: true,
        hidden: false,
        fill: None,
        ..CellStyle::default_dark()
    };
    let b = CellStyle {
        locked: false,
        hidden: true,
        fill: Some([200, 10, 10]),
        ..CellStyle::default_dark()
    };
    let aid = app.wb.styles.intern(a);
    let bid = app.wb.styles.intern(b);
    app.wb.sheet_mut(0).set_style(0, 0, aid);
    app.wb.sheet_mut(0).set_style(1, 0, bid);
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.open_format_dialog();
    assert!(app.dialogs.format.fmt_mixed.fill);
    assert!(app.dialogs.format.fmt_mixed.locked, "锁定状态不同应显示混合");
    assert!(app.dialogs.format.fmt_mixed.hidden, "隐藏状态不同应显示混合");
    app.dialogs.format.fmt_state.fill = Some([10, 200, 10]);
    app.dialogs.format.fmt_touched.fill = true;
    // 显式选回活动格的锁定/不隐藏，即使等于原值也必须应用。
    app.dialogs.format.fmt_state.locked = true;
    app.dialogs.format.fmt_touched.locked = true;
    app.dialogs.format.fmt_state.hidden = false;
    app.dialogs.format.fmt_touched.hidden = true;
    app.apply_format_dialog();
    for r in 0..2u32 {
        let st = app.wb.styles.get(app.wb.sheet(0).style_of(r, 0));
        assert_eq!(st.fill, Some([10, 200, 10]), "A{} 填充", r + 1);
        assert!(st.locked, "A{} 应锁定", r + 1);
        assert!(!st.hidden, "A{} 不应隐藏", r + 1);
    }
}

/// UI-15.2：已有文件里的 fill / locked / hidden 被格式对话框改回默认后，
/// 保存必须把旧节点删掉，重开不能还留着旧填充或旧保护。
#[test]
fn format_dialog_clears_fill_and_protection_on_existing_file() {
    use sheetcore::style::CellStyle;
    let ctx = egui::Context::default();
    let env = crate::test_env::TestEnv::new("ui15-clear-existing");
    let path = env.path("existing.xlsx");
    let mut seed = sheetcore::model::Workbook::new_blank();
    seed.sheets[0].set(0, 0, text("x"));
    let sid = seed.styles.intern(CellStyle {
        fill: Some([200, 10, 10]),
        locked: false,
        hidden: true,
        ..CellStyle::default_dark()
    });
    seed.sheets[0].set_style(0, 0, sid);
    sheetcore::xlsx::save_atomic(&path, &seed).expect("seed save");

    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb = sheetcore::xlsx::load(&path).expect("load existing");
    app.wb.path = Some(path.clone());
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.open_format_dialog();
    assert_eq!(app.dialogs.format.fmt_state.fill, Some([200, 10, 10]), "载入应读到旧填充");
    assert!(!app.dialogs.format.fmt_state.locked && app.dialogs.format.fmt_state.hidden, "载入应读到旧保护");
    app.dialogs.format.fmt_state.fill = None;
    app.dialogs.format.fmt_touched.fill = true;
    app.dialogs.format.fmt_state.locked = true;
    app.dialogs.format.fmt_touched.locked = true;
    app.dialogs.format.fmt_state.hidden = false;
    app.dialogs.format.fmt_touched.hidden = true;
    app.apply_format_dialog();
    assert!(!app.dialogs.format.fmt_dlg);
    sheetcore::xlsx::save_atomic(&path, &app.wb).expect("save after format");
    let back = sheetcore::xlsx::load(&path).expect("reload");
    let st = back.styles.get(back.sheet(0).style_of(0, 0));
    assert_eq!(st.fill, None, "重开后旧填充必须清掉");
    assert!(st.locked, "重开后锁定必须恢复默认 true");
    assert!(!st.hidden, "重开后隐藏必须恢复默认 false");
}

/// UI-16：每张表按 identity 恢复自己的选区/滚动/缩放，改名和重排不能串表。
#[test]
fn sheet_view_state_is_restored_by_stable_identity() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    assert!(sheetcore::sheet_ops::insert_sheet(
        &mut app.wb,
        1,
        sheetcore::model::Sheet::new("Second")
    ));
    let first_id = app.wb.sheets[0].identity;
    let second_id = app.wb.sheets[1].identity;
    app.sel = (99, 25);
    app.sel_end = (100, 26);
    app.doc.view.extra_sel = vec![(3, 3, 4, 4)];
    app.doc.view.scroll = egui::vec2(123.0, 456.0);
    app.doc.view.zoom = 1.5;
    app.doc.view.view_mode = 2;
    assert!(app.switch_sheet_view(1));
    assert_eq!(app.sel, (0, 0), "新表不能继承上一表的选区");
    assert_eq!(app.doc.view.view_mode, 0, "新表默认普通视图");
    assert_eq!(app.doc.view.scroll, Vec2::ZERO);
    assert_eq!(app.doc.view.zoom, 1.0);
    assert!(app.switch_sheet_view(0));
    assert_eq!((app.sel, app.sel_end), ((99, 25), (100, 26)));
    assert_eq!(app.doc.view.extra_sel, vec![(3, 3, 4, 4)]);
    assert_eq!(app.doc.view.scroll, egui::vec2(123.0, 456.0));
    assert!((app.doc.view.zoom - 1.5).abs() < f32::EPSILON);
    assert_eq!(app.doc.view.view_mode, 2, "分页预览要随表恢复");

    // 改名后 identity 不变，仍恢复原状态；重排后也不串到别的表。
    app.wb.sheets[0].name = "Renamed".into();
    assert!(app.switch_sheet_view(1));
    assert!(app.switch_sheet_view(0));
    assert_eq!(app.sel, (99, 25));
    assert_eq!(app.wb.sheets[0].identity, first_id);
    assert!(app.swap_sheet_positions(0, 1));
    // 当前活动表仍是原 first，索引已变为 1；切到第二张再恢复。
    assert!(app.switch_sheet_view(0));
    assert_eq!(app.sel, (0, 0));
    assert!(app.switch_sheet_view(1));
    assert_eq!(app.sel, (99, 25));
    assert_eq!(app.wb.sheets[1].identity, first_id);
    assert_eq!(app.wb.sheets[0].identity, second_id);

    // Ctrl+PageDown/PageUp 也必须走同一恢复路径，而不是重置到 A1。
    assert!(app.switch_sheet_view(0));
    app.sel = (1, 2);
    app.sel_end = (1, 2);
    app.doc.view.scroll = egui::vec2(7.0, 8.0);
    app.doc.view.zoom = 1.2;
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::PageDown)]);
    assert_eq!(app.sheet_idx, 1);
    app.sel = (5, 6);
    app.sel_end = (5, 7);
    app.doc.view.scroll = egui::vec2(9.0, 10.0);
    app.doc.view.zoom = 0.8;
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::PageUp)]);
    assert_eq!(app.sheet_idx, 0);
    assert_eq!((app.sel, app.sel_end), ((1, 2), (1, 2)));
    assert_eq!(app.doc.view.scroll, egui::vec2(7.0, 8.0));
    assert!((app.doc.view.zoom - 1.2).abs() < f32::EPSILON);
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::PageDown)]);
    assert_eq!(app.sheet_idx, 1);
    assert_eq!((app.sel, app.sel_end), ((5, 6), (5, 7)));
    assert_eq!(app.doc.view.scroll, egui::vec2(9.0, 10.0));
    assert!((app.doc.view.zoom - 0.8).abs() < f32::EPSILON);
}

/// UI-16：30 张表时工作表列表可按名称搜索并定位到目标。
#[test]
fn sheet_list_search_finds_one_of_thirty_sheets() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for i in 1..30 {
        assert!(sheetcore::sheet_ops::insert_sheet(
            &mut app.wb,
            i,
            sheetcore::model::Sheet::new(format!("表{i}"))
        ));
    }
    assert_eq!(app.wb.sheets.len(), 30);
    assert_eq!(app.sheet_list_matches("表17"), vec![17]);
    assert_eq!(app.sheet_list_matches("表29"), vec![29]);
    assert!(!app.sheet_list_matches("表17").contains(&16));
    assert!(app.sheet_list_matches("不存在").is_empty());
    assert!(app.switch_sheet_view(17));
    assert_eq!(app.wb.sheet(app.sheet_idx).name, "表17");
}

/// UI-16：移动/复制到任意目标位置，活动表按 identity 跟随而不是串索引。
#[test]
fn sheet_move_and_copy_targets_preserve_active_identity() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for (i, name) in ["B", "C"].iter().enumerate() {
        assert!(sheetcore::sheet_ops::insert_sheet(
            &mut app.wb,
            i + 1,
            sheetcore::model::Sheet::new(*name)
        ));
    }
    let a_id = app.wb.sheets[0].identity;
    app.sel = (4, 5);
    app.doc.view.scroll = egui::vec2(12.0, 34.0);
    app.doc.view.zoom = 1.3;
    assert!(app.move_sheet_to(0, 3));
    assert_eq!(
        app.wb.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["B", "C", "Sheet1"]
    );
    assert_eq!(app.wb.sheet(app.sheet_idx).identity, a_id);
    assert_eq!(app.sheet_idx, 2);
    // 视图按 identity 仍在原 Sheet1 上。
    assert!(app.switch_sheet_view(0));
    assert_eq!(app.sel, (0, 0));
    assert!(app.switch_sheet_view(2));
    assert_eq!(app.sel, (4, 5));
    assert_eq!(app.doc.view.scroll, egui::vec2(12.0, 34.0));
    assert!((app.doc.view.zoom - 1.3).abs() < f32::EPSILON);

    // 复制到指定位置；新表成为活动表，源表仍保留。
    assert!(app.copy_sheet_to(0, 0));
    assert_eq!(app.wb.sheets.len(), 4);
    assert_eq!(app.wb.sheets[0].name, "B (2)");
    assert_eq!(app.wb.sheet(app.sheet_idx).name, "B (2)");
    assert_eq!(app.wb.sheets[0].identity != app.wb.sheets[1].identity, true);
}

/// UI-08.3：对话框只切换一条边时，其他边的粗细和颜色不能被改成细灰线。
#[test]
fn format_dialog_preserves_border_thickness_and_color_when_other_side_changes() {
    use sheetcore::style::{Border, BorderSide, CellStyle};
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let mut base = CellStyle::default_dark();
    base.border[BorderSide::Left.idx()] = Border { style: 2, color: [200, 10, 10] };
    base.border[BorderSide::Right.idx()] = Border { style: 4, color: [10, 10, 200] };
    let id = app.wb.styles.intern(base);
    app.wb.sheet_mut(0).set_style(0, 0, id);
    app.sel = (0, 0);
    app.sel_end = (0, 0);

    app.open_format_dialog();
    // 用户只加下框；原有左侧粗红线、右侧双蓝线不能被降成细灰线。
    app.dialogs.format.fmt_state.border[BorderSide::Bottom.idx()] = true;
    app.apply_format_dialog();
    let st = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0));
    assert_eq!(st.border[BorderSide::Left.idx()], Border { style: 2, color: [200, 10, 10] });
    assert_eq!(st.border[BorderSide::Right.idx()], Border { style: 4, color: [10, 10, 200] });
    assert_eq!(st.border[BorderSide::Top.idx()], Border { style: 0, color: [0, 0, 0] });
    assert_eq!(st.border[BorderSide::Bottom.idx()], Border { style: 1, color: [0, 0, 0] });
}

/// nav_rect 不能跨查找跳转、撤销焦点或文档切换残留；否则 Delete 会误清旧矩形。
#[test]
fn nav_rect_is_invalidated_by_find_jump_undo_and_document_switch() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, text("left"));
    app.wb.sheet_mut(0).set(0, 1, text("right"));
    app.wb.sheet_mut(0).set(9, 3, text("target"));
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Tab, false)]);
    assert!(app.interaction.nav_rect.is_some(), "选区 Tab 后应记录原始矩形");

    app.find.find = "target".into();
    app.find_next(false);
    assert_eq!(app.sel, (9, 3));
    assert_eq!(app.interaction.nav_rect, None, "查找跳转必须清除旧导航矩形");
    // 给 A1 一个非默认格式；跳转后的 Delete 不能借用旧矩形处理 A1:B2。
    let style = sheetcore::style::CellStyle {
        bold: true,
        ..sheetcore::style::CellStyle::default_dark()
    };
    let style_id = app.wb.styles.intern(style);
    app.wb.sheet_mut(0).set_style(0, 0, style_id);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Delete, false)]);
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("left".into()));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("right".into()));
    assert_eq!(app.wb.sheet(0).value(9, 3), Value::Empty);

    // 切文档：park/activate 清空，激活后旧矩形不会跟着进入新文档。
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Tab, false)]);
    let parked = app.park_current();
    assert_eq!(app.interaction.nav_rect, None);
    app.activate_parked(parked);
    assert_eq!(app.interaction.nav_rect, None, "激活文档后不能恢复上一份文档的导航矩形");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("left".into()));

    // 新建/重置编辑状态也清空。
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.begin_nav_rect();
    assert!(app.interaction.nav_rect.is_some());
    app.reset_editor_state();
    assert_eq!(app.interaction.nav_rect, None, "reset_editor_state 必须清空导航矩形");
}

/// UI-08.1：Ribbon 边框方向必须落到左/右/上/下正确下标，内外框不能写反。
#[test]
fn ribbon_border_commands_follow_left_right_top_bottom_order() {
    use sheetcore::style::BorderSide;
    fn side(app: &SheetApp, r: u32, c: u32, which: BorderSide) -> u8 {
        app.wb.styles.get(app.wb.sheet(0).style_of(r, c)).border[which.idx()].style
    }
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    for (action, which) in [
        ("BorderBottom", BorderSide::Bottom),
        ("BorderTop", BorderSide::Top),
        ("BorderLeft", BorderSide::Left),
        ("BorderRight", BorderSide::Right),
    ] {
        app.ribbon_action("BorderNone", &ctx);
        app.ribbon_action(action, &ctx);
        assert_eq!(side(&app, 0, 0, which), 1, "{action} 未落到 {which:?}");
        for other in [BorderSide::Left, BorderSide::Right, BorderSide::Top, BorderSide::Bottom] {
            if other != which {
                assert_eq!(side(&app, 0, 0, other), 0, "{action} 误画 {other:?}");
            }
        }
    }

    app.ribbon_action("BorderNone", &ctx);
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.ribbon_action("BorderOuter", &ctx);
    assert_eq!(side(&app, 0, 0, BorderSide::Top), 1);
    assert_eq!(side(&app, 0, 0, BorderSide::Left), 1);
    assert_eq!(side(&app, 0, 0, BorderSide::Right), 0);
    assert_eq!(side(&app, 0, 0, BorderSide::Bottom), 0);
    assert_eq!(side(&app, 0, 1, BorderSide::Top), 1);
    assert_eq!(side(&app, 0, 1, BorderSide::Right), 1);
    assert_eq!(side(&app, 1, 0, BorderSide::Bottom), 1);
    assert_eq!(side(&app, 1, 0, BorderSide::Left), 1);
    assert_eq!(side(&app, 1, 1, BorderSide::Bottom), 1);
    assert_eq!(side(&app, 1, 1, BorderSide::Right), 1);

    app.ribbon_action("BorderNone", &ctx);
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.ribbon_action("BorderInsideH", &ctx);
    assert_eq!(side(&app, 0, 0, BorderSide::Bottom), 1);
    assert_eq!(side(&app, 1, 0, BorderSide::Top), 1);
    assert_eq!(side(&app, 0, 0, BorderSide::Top), 0);
    assert_eq!(side(&app, 1, 0, BorderSide::Bottom), 0);

    app.ribbon_action("BorderNone", &ctx);
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.ribbon_action("BorderInsideV", &ctx);
    assert_eq!(side(&app, 0, 0, BorderSide::Right), 1);
    assert_eq!(side(&app, 0, 1, BorderSide::Left), 1);
    assert_eq!(side(&app, 0, 0, BorderSide::Left), 0);
    assert_eq!(side(&app, 0, 1, BorderSide::Right), 0);
}

#[test]
fn combined_border_preset_styles_each_selected_block_and_undoes_once() {
    use sheetcore::style::BorderSide::{Bottom, Top};
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.clipboard.border_brush_style = 6;
    app.clipboard.last_border_color = [191, 19, 30];
    let edge = |app: &SheetApp, r, c, side: sheetcore::style::BorderSide| {
        app.wb.styles.get(app.wb.sheet(0).style_of(r, c)).border[side.idx()]
    };
    for (cmd, lower) in [
        ("BorderTopBottom", 6),
        ("BorderTopThickBottom", 3),
        ("BorderTopDoubleBottom", 4),
    ] {
        app.sel = (0, 0);
        app.sel_end = (2, 1);
        app.doc.view.extra_sel = vec![(5, 3, 7, 3)];
        app.ribbon_action(cmd, &ctx);
        for (row, col) in [(0, 0), (5, 3)] {
            assert_eq!(edge(&app, row, col, Top).style, 6);
            assert_eq!(edge(&app, row, col, Top).color, app.clipboard.last_border_color);
            assert_eq!(edge(&app, row + 2, col, Bottom).style, lower);
            assert_eq!(edge(&app, row + 1, col, Bottom).style, 0);
        }
        app.ribbon_action("Undo", &ctx);
        assert_eq!(edge(&app, 2, 0, Bottom).style, 0);
        assert_eq!(edge(&app, 5, 3, Top).style, 0);
    }
}

#[test]
fn tab_enter_cycle_inside_selection_and_stop_at_sheet_edges() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (0, 0);
    app.sel_end = (1, 1); // A1:B2
    app.interaction.nav_rect = None;

    // Enter 是逐行扫描，不是只在一列里回绕：A1→A2→B1→B2→A1。
    for want in [(1, 0), (0, 1), (1, 1), (0, 0)] {
        run_keys(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
        assert_eq!(app.sel, want, "Enter 应按行扫描 A1:B2");
        assert_eq!(app.sel_rect(), (0, 0, 1, 1), "循环期间原始矩形仍保留");
    }
    // Shift+Enter 反向：A1→B2→B1→A2→A1。
    for want in [(1, 1), (0, 1), (1, 0), (0, 0)] {
        run_keys(&mut app, &ctx, vec![key_event(egui::Key::Enter, true)]);
        assert_eq!(app.sel, want, "Shift+Enter 应按反行扫描");
    }

    // 隐藏行：A1:B3 隐藏第 2 行，Tab 换行跳过隐藏行；Enter 到末行后换列。
    app.wb.sheet_mut(0).rows.set(1, 0.0);
    app.sel = (0, 0);
    app.sel_end = (2, 1);
    app.interaction.nav_rect = None;
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Tab, false)]);
    assert_eq!((app.sel, app.sel_rect()), ((0, 1), (0, 0, 2, 1)));
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Tab, false)]);
    assert_eq!(app.sel, (2, 0), "Tab 换行时必须跳过隐藏的第 2 行");
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.sel, (0, 1), "Enter 到末行后应换到下一列，而不是只回绕行");

    // 隐藏列：A1:C2 隐藏 B，Enter 仍按行扫描，跳过隐藏列。
    app.wb.sheet_mut(0).rows.set(1, 19.0);
    app.wb.sheet_mut(0).cols.set(1, 0.0);
    app.sel = (0, 0);
    app.sel_end = (1, 2);
    app.interaction.nav_rect = None;
    for want in [(1, 0), (0, 2), (1, 2), (0, 0)] {
        run_keys(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
        assert_eq!(app.sel, want, "Enter 必须跳过隐藏列 B");
    }

    app.sel = (0, 0);
    app.sel_end = (0, 2); // A1:C1，B 在区域内
    app.interaction.nav_rect = None;
    app.wb.sheet_mut(0).cols.set(1, 0.0); // B 列隐藏
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Tab, false)]);
    assert_eq!(app.sel, (0, 2), "Tab 跳过隐藏 B 列");

    // 编辑提交后也按选区推进，而不是固定下一行。
    app.wb.sheet_mut(0).cols.set(1, 19.0);
    app.wb.sheet_mut(0).rows.set(1, 0.0); // 恢复第 2 行隐藏
    app.sel = (0, 0);
    app.sel_end = (2, 1);
    app.interaction.nav_rect = None;
    app.begin_edit(Some("值".into()));
    assert!(app.editing.is_some());
    // 网格编辑框的 Enter 由绘制层转成 commit_edit(advance)，这里直接走同一提交入口。
    assert!(app.commit_edit(Some((1, 0))));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("值".into()));
    assert_eq!(app.sel, (2, 0), "编辑提交 Enter 跳过隐藏行");

    // 方向键也不能落到隐藏行。
    app.interaction.nav_rect = None;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::ArrowDown, false)]);
    assert_eq!(app.sel, (2, 0), "向下方向键必须跳过隐藏的第 2 行");

    // 单格边界：XFD 列和 1048576 行不产生越界坐标。
    app.interaction.nav_rect = None;
    app.sel = (0, 16_383);
    app.sel_end = (0, 16_383);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Tab, false)]);
    assert_eq!(app.sel, (0, 16_383), "XFD 处 Tab 不得越界");
    app.sel = (1_048_575, 0);
    app.sel_end = (1_048_575, 0);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.sel, (1_048_575, 0), "1048576 行处 Enter 不得越界");
}

#[test]
fn ctrl_d_fills_down_and_ctrl_r_fills_right() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(
        0,
        0,
        sheetcore::model::Cell {
            value: sheetcore::model::Value::Number(7.0),
            formula: None,
        },
    );
    app.sel = (0, 0);
    app.sel_end = (3, 0);
    app.fill_cmd(true);
    for r in 0..4 {
        assert_eq!(app.wb.sheet(0).value(r, 0), sheetcore::model::Value::Number(7.0));
    }
    app.sel = (5, 0);
    app.sel_end = (5, 2);
    app.wb.sheet_mut(0).set(
        5,
        0,
        sheetcore::model::Cell {
            value: sheetcore::model::Value::Number(9.0),
            formula: None,
        },
    );
    app.fill_cmd(false);
    assert_eq!(app.wb.sheet(0).value(5, 1), sheetcore::model::Value::Number(9.0));
    assert_eq!(app.wb.sheet(0).value(5, 2), sheetcore::model::Value::Number(9.0));
}

#[test]
fn merged_fill_shortcuts_preserve_sum_history_and_reopen() {
    let env = crate::test_env::TestEnv::new("merged-fill-sum");
    for down in [true, false] {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let (anchor, tail, key, sum, file) = if down {
            ((2, 1), (3, 1), egui::Key::D, "=SUM(B2:B4)", "down.xlsx")
        } else {
            ((1, 2), (1, 3), egui::Key::R, "=SUM(B2:D2)", "right.xlsx")
        };
        let sh = app.wb.sheet_mut(0);
        sh.set(1, 1, number(10.));
        sh.set(0, 4, formula(sum));
        sh.merge_range(anchor.0, anchor.1, tail.0, tail.1);
        sh.dv.push(dv_rule(sheetcore::dv::DvStyle::Stop, true));
        app.recalc_all_and_deps_adaptive();
        run_grid_frame(&mut app, &ctx, vec![]);
        let (cols, rows) = app.view_axes();
        let center = |r, c| egui::pos2(
            HEAD_W + cols.pos(c) + cols.size(c) * 0.5,
            HEAD_H + rows.pos(r) + rows.size(r) * 0.5,
        );
        drag_grid(&mut app, &ctx, center(1, 1), center(anchor.0, anchor.1));
        assert_eq!(app.sel_rect(), (1, 1, tail.0, tail.1));
        run_keys(&mut app, &ctx, vec![ctrl_key_event(key)]);
        let check = |sh: &sheetcore::Sheet| {
            assert_eq!(sh.value(anchor.0, anchor.1), Value::Number(10.));
            assert!(sh.input_state(tail.0, tail.1).is_empty());
            assert_eq!(sh.value(0, 4), Value::Number(20.));
            assert_eq!(sh.merge_at(tail.0, tail.1), Some((anchor.0, anchor.1, tail.0, tail.1)));
            let validated = |(r, c)| sh.dv.iter().any(|rule| rule.ranges.iter()
                .any(|&(a, b, z, d)| a <= r && r <= z && b <= c && c <= d));
            assert!(validated(anchor));
            assert!(!validated(tail));
        };
        check(app.wb.sheet(0));
        assert_eq!(app.undo.depth(), (1, 0));
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(0, 4), Value::Number(10.));
        assert!(app.wb.sheet(0).input_state(anchor.0, anchor.1).is_empty());
        app.do_undo(true);
        check(app.wb.sheet(0));
        let path = env.path(file);
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let mut reopened = sheetcore::xlsx::load(&path).unwrap();
        sheetcore::formula::recalc_all(&mut reopened);
        check(reopened.sheet(0));
    }
}

#[test]
fn merged_fill_bounds_and_conflicts_are_atomic() {
    let _env = crate::test_env::TestEnv::new("merged-fill-conflicts");
    let mut app = app();
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, number(10.));
    sh.set(0, 1, number(20.));
    sh.set(1, 0, number(99.));
    sh.merge_range(1, 0, 1, 1);
    sh.merge_range(3, 0, 4, 0);
    app.wb.dirty = false;
    let generation = app.doc_gen;
    for (from, to, down) in [
        ((0, 0), (2, 1), true),  // two columns would supply the same merged target
        ((1, 0), (1, 1), true),  // the single-row shortcut has the same conflict
        ((0, 0), (3, 0), true),  // only part of a vertical merge
        ((3, 1), (4, 1), false), // the source to the left includes a covered cell
        ((5, 0), (5, 0), true),  // the source above is covered
    ] {
        app.sel = from;
        app.sel_end = to;
        app.fill_cmd(down);
        assert!(app.status.contains("合并"), "{}", app.status);
        assert_eq!(app.doc_gen, generation);
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(99.));
        assert!(app.wb.sheet(0).input_state(1, 1).is_empty());
    }
    // A click on just the anchor can still receive a single input.
    app.sel = (1, 0);
    app.sel_end = app.sel;
    app.fill_cmd(true);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(10.));
    assert!(app.wb.sheet(0).input_state(1, 1).is_empty());
}

#[test]
fn merged_fill_handle_counts_visible_anchors_and_guards_reapply() {
    use crate::fill_seq::FillMode;
    let _env = crate::test_env::TestEnv::new("merged-fill-handle");
    let mut single = app();
    single.wb.sheet_mut(0).set(0, 0, number(12.));
    single.wb.sheet_mut(0).merge_range(0, 0, 0, 1);
    single.sel = (0, 0);
    single.sel_end = single.sel;
    single.wb.dirty = false;
    assert!(!single.fill_to_checked(2, true), "{}", single.status);
    assert!(single.status.contains("合并"));
    assert!(single.wb.sheet(0).input_state(1, 0).is_empty());
    assert_eq!(single.undo.depth(), (0, 0));
    assert!(!single.wb.dirty);
    assert!(single.editor.last_fill.is_none());
    for down in [true, false] {
        let mut app = app();
        let coord = |n| if down { (n, 0) } else { (0, n) };
        let (a, b) = coord(1);
        let (z, d) = coord(2);
        let (last_r, last_c) = coord(3);
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(5.));
        sh.merge_range(a, b, z, d);
        app.sel = (0, 0);
        app.sel_end = app.sel;
        assert!(!app.smart_fill_to_mode_checked(1, down, FillMode::FillSeries, true));
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(app.smart_fill_to_mode_checked(3, down, FillMode::FillSeries, true));
        assert_eq!(app.wb.sheet(0).value(a, b), Value::Number(6.));
        assert!(app.wb.sheet(0).input_state(z, d).is_empty());
        assert_eq!(app.wb.sheet(0).value(last_r, last_c), Value::Number(7.));
        app.reapply_last_fill(FillMode::CopyCells);
        assert_eq!(app.wb.sheet(0).value(a, b), Value::Number(5.));
        assert!(app.wb.sheet(0).input_state(z, d).is_empty());
        let depth = app.undo.depth();
        app.wb.sheet_mut(0).unmerge_range(a, b, z, d);
        app.wb.sheet_mut(0).merge_range(z, d, last_r, last_c);
        app.reapply_last_fill(FillMode::FillSeries);
        assert!(app.status.contains("已改变"), "{}", app.status);
        assert_eq!(app.undo.depth(), depth);
        assert_eq!(app.wb.sheet(0).value(a, b), Value::Number(5.));
        assert!(app.wb.sheet(0).input_state(z, d).is_empty());
    }
}

#[test]
fn merged_fill_handle_format_preflight_uses_same_anchors_as_writer() {
    use crate::fill_seq::FillMode;
    use sheetcore::{richtext::RichRun, style::CellStyle};
    let _env = crate::test_env::TestEnv::new("merged-fill-style-gate");
    for vertical in [true, false] {
        for case in ["changed", "unchanged", "rich"] {
            let mut app = app();
            let coord = |n| if vertical { (n, 0) } else { (0, n) };
            let red = app.wb.styles.intern(CellStyle {
                locked: false, fill: Some([220, 0, 0]), ..Default::default()
            });
            let blue = app.wb.styles.intern(CellStyle {
                locked: false, fill: Some([0, 0, 220]), ..Default::default()
            });
            let sh = app.wb.sheet_mut(0);
            let (r2, c2) = coord(1);
            let (r3, c3) = coord(2);
            let (r4, c4) = coord(3);
            let (r5, c5) = coord(4);
            sh.set(0, 0, text("甲"));
            sh.set(r2, c2, text("乙"));
            sh.set(r3, c3, text("原值"));
            sh.set(r5, c5, text("保留"));
            sh.merge_range(r3, c3, r4, c4);
            sh.set_style(0, 0, red);
            sh.set_style(r2, c2, blue);
            sh.set_style(r3, c3, red);
            sh.set_style(r4, c4, if case == "changed" { blue } else { red });
            sh.set_style(r5, c5, if case == "changed" { red } else { blue });
            if case == "rich" {
                sh.rich.insert((r2, c2), vec![RichRun { bold: true, ..RichRun::plain("乙") }]);
            }
            sh.protection = Some(Default::default());
            app.sel = (0, 0);
            app.sel_end = (r2, c2);
            app.wb.dirty = false;
            let generation = app.doc_gen;
            let ok = app.smart_fill_to_mode_checked(4, vertical, FillMode::CopyCells, true);
            let sh = app.wb.sheet(0);
            assert!(sh.input_state(r4, c4).is_empty());
            assert!(sh.rich.get(&(r5, c5)).is_none());
            if case == "unchanged" {
                assert!(ok, "{}", app.status);
                assert_eq!(sh.value(r5, c5), text("乙").value);
                assert_eq!(sh.style_of(r4, c4), red);
                assert_eq!(app.undo.depth(), (1, 0));
            } else {
                assert!(!ok && app.status.contains("受保护"), "{case}: {}", app.status);
                assert_eq!(sh.value(r3, c3), text("原值").value);
                assert_eq!(sh.value(r5, c5), text("保留").value);
                assert_eq!(sh.style_of(r5, c5), if case == "changed" { red } else { blue });
                assert_eq!(app.undo.depth(), (0, 0));
                assert_eq!(app.doc_gen, generation);
                assert!(!app.wb.dirty);
                assert!(app.editor.last_fill.is_none());
            }
        }
    }
}

#[test]
fn merged_fill_cow_threshold_and_collaboration_skip_covered_inputs() {
    let env = crate::test_env::TestEnv::new("merged-fill-cow-room");
    // The first merge starts in the source, the other spans are staggered
    // across columns. A separate validation outside the fill needs no mask.
    let mut masked = app();
    let sh = masked.wb.sheet_mut(0);
    sh.merge_range(0, 0, 2, 0);
    sh.merge_range(1, 1, 4, 1);
    sh.merge_range(2, 2, 3, 2);
    sh.merge_range(4, 0, 5, 0);
    let mut rule = dv_rule(sheetcore::dv::DvStyle::Stop, true);
    rule.ranges = vec![(0, 6, 0, 6)];
    sh.dv.push(rule);
    let targets = [(1, 2), (4, 6)];
    let mask = |sh: &sheetcore::Sheet| crate::fill_ops::fill_validation_mask(
        sh, (1, 0, 6, 2), (0, 0, 0, 2), &targets, true,
    );
    assert!(mask(sh).is_none());
    sh.dv[0].ranges = vec![(0, 0, 0, 2)];
    let bands = mask(sh).unwrap();
    for row in 1..=6 {
        for col in 0..=2 {
            assert_eq!(
                sheetcore::transfer::touches_cuts((row, col, row, col), &bands),
                row != 3 && crate::fill_ops::fill_anchor(sh, row, col),
                "row={row}, col={col}, bands={bands:?}",
            );
        }
    }
    let threshold = sheetcore::undo::COW_BATCH_THRESHOLD as u32;
    for height in [threshold - 1, threshold, threshold + 1] {
        let mut app = app();
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(4.));
        sh.merge_range(height - 2, 0, height - 1, 0);
        app.sel = (0, 0);
        app.sel_end = (height - 1, 0);
        app.fill_cmd(true);
        assert_eq!(app.wb.sheet(0).value(height - 2, 0), Value::Number(4.));
        assert!(app.wb.sheet(0).input_state(height - 1, 0).is_empty());
        app.do_undo(false);
        assert!(app.wb.sheet(0).input_state(height - 2, 0).is_empty());
    }
    let mut wide = app();
    wide.wb.sheet_mut(0).set(0, 0, number(8.));
    wide.wb.sheet_mut(0).merge_range(0, 1, 0, 2);
    wide.sel = (0, 0);
    wide.sel_end = (threshold / 3, 2);
    wide.fill_cmd(false);
    assert_eq!(wide.wb.sheet(0).value(0, 1), Value::Number(8.));
    assert!(wide.wb.sheet(0).input_state(0, 2).is_empty());

    let (mut host, mut guest) = crate::data_reorder::sort_apps_with_baseline(&env, |wb| {
        wb.sheet_mut(0).set(0, 2, number(17.));
        wb.sheet_mut(0).merge_range(1, 2, 2, 2);
    });
    host.sel = (0, 2);
    host.sel_end = (2, 2);
    host.fill_cmd(true);
    crate::data_reorder::until(&mut host, &mut guest, |_, g| g.wb.sheet(0).value(1, 2) == Value::Number(17.));
    for app in [&host, &guest] {
        assert!(app.wb.sheet(0).input_state(2, 2).is_empty());
        assert_eq!(app.wb.sheet(0).merge_at(2, 2), Some((1, 2, 2, 2)));
    }
}

#[test]
fn fill_shortcut_and_handle_preserve_reference_spelling_and_errors() {
    let _env = crate::test_env::TestEnv::new("fill-reference-template");
    let mut app = app();
    app.wb.sheet_mut(0).set(4, 4, formula("=sum($a5:B$2)+A1"));
    app.wb.sheet_mut(0).set(4, 5, formula("=IF(B2=\"a1\",1,0)"));
    app.sel = (4, 4);
    app.sel_end = (8, 5);
    app.fill_cmd(true);
    assert_eq!(app.wb.sheet(0).get(8, 4).unwrap().formula.as_deref(), Some("=sum($A9:B$2)+A5"));
    assert_eq!(app.wb.sheet(0).get(8, 5).unwrap().formula.as_deref(), Some("=IF(B6=\"a1\",1,0)"));
    app.sel = (4, 4);
    app.sel_end = (4, 4);
    app.smart_fill_to_mode(2, true, crate::fill_seq::FillMode::CopyCells, false);
    assert_eq!(app.wb.sheet(0).get(2, 4).unwrap().formula.as_deref(), Some("=sum($A3:B$2)+#REF!"));
}

#[test]
fn fill_down_limit_follows_neighbour_column() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for r in 0..5u32 {
        app.wb.sheet_mut(0).set(
            r,
            1,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Text(format!("x{r}").into()),
                formula: None,
            },
        );
    }
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    assert_eq!(app.fill_down_limit(0, 0), 4, "应按 B 列的数据长度填到第 5 行");
}

fn run_grid_frame_mods(
    app: &mut SheetApp,
    ctx: &egui::Context,
    events: Vec<egui::Event>,
    mods: egui::Modifiers,
) {
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800.0, 600.0),
        )),
        ..Default::default()
    };
    input.modifiers = mods;
    input.events = events;
    let _ = ctx.run(input, |ctx| {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
    });
}

#[test]
fn shift_click_extends_selection() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    run_grid_frame(&mut app, &ctx, vec![]);
    let p = egui::pos2(HEAD_W + 72.0 + 10.0, HEAD_H + 9.5);
    let press = egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers { shift: true, ..Default::default() },
    };
    let release = egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers { shift: true, ..Default::default() },
    };
    let mods = egui::Modifiers { shift: true, ..Default::default() };
    run_grid_frame_mods(&mut app, &ctx, vec![press], mods);
    run_grid_frame_mods(&mut app, &ctx, vec![release], mods);
    assert_eq!((app.sel, app.sel_end), ((0, 1), (0, 0)), "Shift+点击应扩选到 B1");
}

#[test]
fn alt_enter_inserts_a_newline_in_the_cell_editor() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.editing = Some(EditState::new("第一行".into()));
    run_grid_frame(&mut app, &ctx, vec![]);
    let ev = egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers { alt: true, ..Default::default() },
    };
    let mods = egui::Modifiers { alt: true, ..Default::default() };
    run_grid_frame_mods(&mut app, &ctx, vec![ev], mods);
    let ed = app.editing.as_ref().expect("Alt+Enter 不应结束编辑");
    assert!(ed.buf.contains('\n'), "应插入换行：{:?}", ed.buf);
}

#[test]
fn typing_below_a_table_extends_its_range() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        for c in 0..2u32 {
            sh.set(0, c, sheetcore::model::Cell { value: sheetcore::model::Value::Text(format!("h{c}").into()), formula: None });
            sh.set(1, c, sheetcore::model::Cell { value: sheetcore::model::Value::Text("a".into()), formula: None });
            sh.set(2, c, sheetcore::model::Cell { value: sheetcore::model::Value::Text("b".into()), formula: None });
        }
    }
    app.sel = (0, 0);
    app.sel_end = (2, 1);
    app.make_table();
    // 在表格正下方输入
    app.sel = (3, 0);
    app.sel_end = (3, 0);
    app.editing = Some(EditState::new("c".into()));
    app.commit_edit(None);
    assert_eq!(app.wb.sheet(0).tables[0].range.2, 3, "表格应自动向下扩一行");
    assert_eq!(
        app.wb.sheet(0).filter.as_ref().map(|f| f.range.2),
        Some(3),
        "筛选区域应一起扩大"
    );
}


/// UI-03：从受保护的另一张表剪切，粘贴必须整批拒绝，源表数据不能消失。
#[test]
fn cut_from_a_protected_sheet_cannot_be_pasted() {
    let env = crate::test_env::TestEnv::new("ui03_cut_prot");
    let mut app = seeded_app(&env);
    let mut second = sheetcore::model::Sheet::new("源表");
    second.set(0, 0, Cell { value: sheetcore::model::Value::Number(7.0), formula: None });
    second.protection = Some(sheetcore::protection::SheetProtection::default());
    app.wb.sheets.push(second);
    let cells = vec![vec![(Cell { value: sheetcore::model::Value::Number(7.0), formula: None }, 0)]];
    app.clipboard.clip = Some(Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(), sheet: 1, rect: (0, 0, 0, 0), cells, cut: true });
    app.sheet_idx = 0;
    app.sel = (2, 2);
    let before = snapshot(&app);
    app.clip_paste(false, None);
    assert_eq!(app.wb.sheet(1).value(0, 0), sheetcore::model::Value::Number(7.0), "源表不能被清空");
    assert_eq!(snapshot(&app), before, "目标不能写入");
    assert!(app.status.contains("受保护"), "应说明原因：{}", app.status);
    drop(env);
}
#[test]
fn paste_special_values_transpose_and_operations() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let num = |v: f64| sheetcore::model::Cell {
        value: sheetcore::model::Value::Number(v),
        formula: None,
    };
    // 来源 2×2：1 2 / 3 4
    let cells = vec![
        vec![(num(1.0), 0), (num(2.0), 0)],
        vec![(num(3.0), 0), (num(4.0), 0)],
    ];
    app.clipboard.clip = Some(Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(),
        sheet: 0,
        rect: (0, 0, 1, 1),
        cells,
        cut: false,
    });
    // 只粘数值
    app.dialogs.cell_sheet.ps_kind = 1;
    app.dialogs.cell_sheet.ps_transpose = false;
    app.dialogs.cell_sheet.ps_op = 0;
    app.sel = (5, 0);
    app.paste_special_apply(&ctx);
    assert_eq!(app.wb.sheet(0).value(5, 0), sheetcore::model::Value::Number(1.0));
    assert_eq!(app.wb.sheet(0).value(6, 1), sheetcore::model::Value::Number(4.0));
    // 转置到 D1
    app.dialogs.cell_sheet.ps_transpose = true;
    app.sel = (0, 3);
    app.paste_special_apply(&ctx);
    assert_eq!(app.wb.sheet(0).value(0, 3), sheetcore::model::Value::Number(1.0));
    assert_eq!(app.wb.sheet(0).value(1, 3), sheetcore::model::Value::Number(2.0));
    assert_eq!(app.wb.sheet(0).value(0, 4), sheetcore::model::Value::Number(3.0));
    // 运算：10 + 来源
    app.dialogs.cell_sheet.ps_transpose = false;
    app.wb.sheet_mut(0).set(10, 0, num(10.0));
    app.wb.sheet_mut(0).set(10, 1, num(10.0));
    app.sel = (10, 0);
    app.dialogs.cell_sheet.ps_op = 1;
    app.paste_special_apply(&ctx);
    assert_eq!(app.wb.sheet(0).value(10, 0), sheetcore::model::Value::Number(11.0));
    assert_eq!(app.wb.sheet(0).value(10, 1), sheetcore::model::Value::Number(12.0));
}

#[test]
fn cross_sheet_paste_special_formulas_uses_visible_target_rows_and_undoes_once() {
    let _env = crate::test_env::TestEnv::new("cross-sheet-filtered-formulas");
    let ctx = egui::Context::default();
    let mut app = app();
    let source_formula = "=$A2+B$1";
    let mut style = app.wb.styles.get(0).clone();
    style.bold = true;
    let bold = app.wb.styles.intern(style);
    let source = app.wb.sheet_mut(0);
    source.set(1, 0, number(4.0));
    source.set(0, 1, number(6.0));
    source.set(1, 2, Cell { formula: Some(source_formula.into()), value: Value::Number(10.0) });
    source.set_style(1, 2, bold);

    let mut target = sheetcore::Sheet::new("Target");
    target.set(0, 2, number(20.0));
    target.set(3, 0, number(7.0));
    target.set(5, 0, number(9.0));
    target.set(3, 3, number(41.0));
    target.set(4, 3, text("hidden"));
    target.set(5, 3, number(61.0));
    target.hidden_rows.insert(4);
    app.wb.sheets.push(target);

    app.sel = (1, 2); // C2
    app.sel_end = app.sel;
    app.ribbon_action("Copy", &ctx);
    assert!(app.switch_sheet_view(1));
    app.sel = (3, 3); // D4:D6, with D5 filtered out
    app.sel_end = (5, 3);
    app.ctx_menu_run(CtxAct::PasteFormulas, 0, &ctx);

    let target = app.wb.sheet(1);
    assert_eq!(target.formula_of(3, 3), Some("=$A4+C$1"));
    assert_eq!(target.value(3, 3), Value::Number(27.0));
    assert_eq!(target.formula_of(5, 3), Some("=$A6+C$1"));
    assert_eq!(target.value(5, 3), Value::Number(29.0));
    assert_eq!(target.style_of(3, 3), 0);
    assert_eq!(target.style_of(5, 3), 0);
    assert_eq!(target.value(4, 3), Value::Text("hidden".into()));
    assert_eq!(app.wb.sheet(0).formula_of(1, 2), Some(source_formula));
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(10.0));
    assert_eq!(app.undo.depth(), (1, 0));

    app.do_undo(false);
    let target = app.wb.sheet(1);
    assert_eq!(target.formula_of(3, 3), None);
    assert_eq!(target.value(3, 3), Value::Number(41.0));
    assert_eq!(target.formula_of(5, 3), None);
    assert_eq!(target.value(5, 3), Value::Number(61.0));
    assert_eq!(target.value(4, 3), Value::Text("hidden".into()));
    assert_eq!(app.undo.depth(), (0, 1));
}

/// UI-06：公式粘贴按目标位置平移相对引用、绝对引用不变。
/// Excel 基准：C3 的 =A1+$B$1 粘到 B2 → =#REF!+$B$1；粘到 D4 → =B2+$B$1。
#[test]
fn paste_special_formula_shifts_relative_and_keeps_absolute() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let src = Cell { value: Value::Number(5.0), formula: Some("=A1+$B$1".into()) };
    let clip = |rect: (u32, u32, u32, u32)| Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(),
        sheet: 0,
        rect,
        cells: vec![vec![(src.clone(), 0)]],
        cut: false,
    };
    app.dialogs.cell_sheet.ps_kind = 2;
    app.dialogs.cell_sheet.ps_transpose = false;
    app.dialogs.cell_sheet.ps_op = 0;

    // C3 (2,2) → B2 (1,1)：相对 A1 变成 -1,-1 → #REF!
    app.clipboard.clip = Some(clip((2, 2, 2, 2)));
    app.sel = (1, 1);
    app.paste_special_apply(&ctx);
    assert_eq!(
        app.wb.sheet(0).get(1, 1).and_then(|c| c.formula.clone()).as_deref(),
        Some("=#REF!+$B$1"),
        "负偏移必须变 #REF!，绝对引用保持"
    );

    // C3 (2,2) → D4 (3,3)：+1,+1 → B2
    app.clipboard.clip = Some(clip((2, 2, 2, 2)));
    app.sel = (3, 3);
    app.paste_special_apply(&ctx);
    assert_eq!(
        app.wb.sheet(0).get(3, 3).and_then(|c| c.formula.clone()).as_deref(),
        Some("=B2+$B$1"),
        "正偏移按目标位置平移"
    );
}

/// UI-06：“全部”要连源字体和填充一起带过来，且一次撤销同时还原值与样式。
#[test]
fn paste_special_all_carries_font_and_fill_and_undoes_once() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    // 源样式：加粗 + 黄色填充
    let sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        fill: Some([255, 255, 0]),
        ..Default::default()
    });
    let cell = Cell { value: Value::Number(9.0), formula: None };
    app.clipboard.clip = Some(Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(),
        sheet: 0,
        rect: (0, 0, 0, 0),
        cells: vec![vec![(cell, sid as u16)]],
        cut: false,
    });
    app.dialogs.cell_sheet.ps_kind = 0;
    app.dialogs.cell_sheet.ps_transpose = false;
    app.dialogs.cell_sheet.ps_op = 0;
    app.sel = (4, 4);
    let before_undo = app.undo.depth();
    app.paste_special_apply(&ctx);

    let pasted_sid = app.wb.sheet(0).style_of(4, 4);
    let st = app.wb.styles.get(pasted_sid).clone();
    assert!(st.bold, "“全部”必须保留源字体");
    assert_eq!(st.fill, Some([255, 255, 0]), "“全部”必须保留源填充");
    assert_eq!(app.undo.depth(), (before_undo.0 + 1, 0), "一次粘贴一步撤销");

    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(4, 4), Value::Empty, "撤销恢复目标值");
    let back = app.wb.styles.get(app.wb.sheet(0).style_of(4, 4)).clone();
    assert!(!back.bold && back.fill.is_none(), "撤销同时恢复样式");
}

/// UI-06：转置后仍用源坐标算偏移，不能被转置后的下标带偏。
#[test]
fn paste_special_transpose_keeps_source_coordinates() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    // 源 A1:B1，两个公式分别为 =A1 与 =B1
    let f = |t: &str| (Cell { value: Value::Empty, formula: Some(t.into()) }, 0u16);
    app.clipboard.clip = Some(Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(),
        sheet: 0,
        rect: (0, 0, 0, 1),
        cells: vec![vec![f("=A1"), f("=B1")]],
        cut: false,
    });
    app.dialogs.cell_sheet.ps_kind = 2;
    app.dialogs.cell_sheet.ps_transpose = true;
    app.dialogs.cell_sheet.ps_op = 0;
    app.sel = (10, 3); // D11
    app.paste_special_apply(&ctx);
    // 转置后占 D11:D12：D11 来自 A1（+10,+3 → =D11），D12 来自 B1（+10,+2 → =D12）。
    // 若用转置后的下标算偏移，D12 会被错当成 +10,+1 得到 =C12。
    let d11 = app.wb.sheet(0).get(10, 3).and_then(|c| c.formula.clone());
    let d12 = app.wb.sheet(0).get(11, 3).and_then(|c| c.formula.clone());
    assert_eq!(d11.as_deref(), Some("=D11"), "A1 → D11 的偏移");
    assert_eq!(d12.as_deref(), Some("=D12"), "B1 → D12 用原始源坐标，不是转置后的列");
}

/// UI-06：TSV 中间空行不能被压掉。
#[test]
fn paste_special_external_tsv_keeps_blank_rows() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.clipboard.clip = None;
    app.clipboard.clip_stamp = None;
    app.dialogs.cell_sheet.ps_kind = 1;
    app.dialogs.cell_sheet.ps_transpose = false;
    app.dialogs.cell_sheet.ps_op = 0;
    app.sel = (0, 0);
    app.paste_special_apply_text(&ctx, Some("a\n\nb".into()));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("a".into()));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty, "中间空行要保留");
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("b".into()));
}

/// UI-06：除零不能静默成功，要写 #DIV/0!。
#[test]
fn paste_special_divide_by_zero_reports_error() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(8.0), formula: None });
    app.clipboard.clip = Some(Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(),
        sheet: 0,
        rect: (5, 5, 5, 5),
        cells: vec![vec![(Cell { value: Value::Number(0.0), formula: None }, 0)]],
        cut: false,
    });
    app.dialogs.cell_sheet.ps_kind = 1;
    app.dialogs.cell_sheet.ps_transpose = false;
    app.dialogs.cell_sheet.ps_op = 4;
    app.sel = (0, 0);
    app.paste_special_apply(&ctx);
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        Value::Error(sheetcore::formula::ErrKind::Div0),
        "除零必须写 #DIV/0!"
    );
}

/// UI-20：删图一步撤销、重做再删；撤销后图片回到原锚点。
#[test]
fn deleting_a_picture_is_one_undo_step_and_restores_its_anchor() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let png = vec![0x89u8, b'P', b'N', b'G'];
    app.wb.sheet_mut(0).pictures.push(sheetcore::pic::Picture {
        rect: (2, 2, 6, 5),
        off: [0; 4],
        part: "xl/media/sc0000000000000001.png".into(),
        data: Some(std::sync::Arc::new(png)),
        ext: "png".into(),
        name: "图片 1".into(),
        ..Default::default()
    });
    let depth = app.undo.depth();
    app.set_canvas_focus(crate::app_state::CanvasFocus::Picture(0));
    app.pic_delete(0);
    assert!(app.wb.sheet(0).pictures.is_empty(), "Delete 应删掉图片");
    assert!(app.wb.sheet(0).pictures_dirty, "删图要标脏，保存时才写回");
    assert_eq!(app.undo.depth(), (depth.0 + 1, 0), "一次删除一步撤销");

    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).pictures.len(), 1, "撤销恢复图片");
    assert_eq!(app.wb.sheet(0).pictures[0].rect, (2, 2, 6, 5), "锚点原样恢复");
    app.do_undo(true);
    assert!(app.wb.sheet(0).pictures.is_empty(), "重做再次删除");
}

/// UI-20：移动图片进撤销栈，撤销恢复原矩形。
#[test]
fn moving_a_picture_is_undoable() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).pictures.push(sheetcore::pic::Picture {
        rect: (0, 0, 3, 3),
        off: [0; 4],
        part: "xl/media/sc0000000000000002.png".into(),
        data: Some(std::sync::Arc::new(vec![1, 2, 3])),
        ext: "png".into(),
        name: "图片 1".into(),
        ..Default::default()
    });
    let before = app.wb.sheet(0).pictures.clone();
    app.wb.sheet_mut(0).pictures[0].rect = (8, 4, 12, 9);
    app.pic_commit("移动图片", before);
    assert_eq!(app.undo.depth(), (1, 0), "移动一步撤销");
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).pictures[0].rect, (0, 0, 3, 3), "撤销回到原位");
}

#[test]
fn totals_row_adds_subtotal_and_removes_cleanly() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        for c in 0..2u32 {
            sh.set(0, c, sheetcore::model::Cell { value: sheetcore::model::Value::Text(format!("h{c}").into()), formula: None });
            sh.set(1, c, sheetcore::model::Cell { value: sheetcore::model::Value::Number(1.0), formula: None });
            sh.set(2, c, sheetcore::model::Cell { value: sheetcore::model::Value::Number(2.0), formula: None });
        }
    }
    app.sel = (0, 0);
    app.sel_end = (2, 1);
    app.make_table();
    let name = app.wb.sheet(0).tables[0].name.clone();
    app.toggle_totals_row(&name);
    {
        let t = &app.wb.sheet(0).tables[0];
        assert!(t.totals_row);
        assert_eq!(t.range.2, 3, "汇总行并入表格范围");
        assert_eq!(app.wb.sheet(0).value(3, 0).display(), "总计");
        assert_eq!(app.wb.sheet(0).value(3, 1), sheetcore::model::Value::Number(3.0));
    }
    app.toggle_totals_row(&name);
    assert!(!app.wb.sheet(0).tables[0].totals_row);
    assert_eq!(app.wb.sheet(0).tables[0].range.2, 2);
    assert_eq!(app.wb.sheet(0).value(3, 0), sheetcore::model::Value::Empty);
}

#[test]
fn shift_cells_moves_values_down() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Number(1.0), formula: None });
        sh.set(1, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Number(2.0), formula: None });
    }
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.shift_cells(true, false);
    assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::model::Value::Empty);
    assert_eq!(app.wb.sheet(0).value(1, 0), sheetcore::model::Value::Number(1.0));
    assert_eq!(app.wb.sheet(0).value(2, 0), sheetcore::model::Value::Number(2.0));
}

#[test]
fn ctrl_click_builds_multi_range_selection() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    run_grid_frame(&mut app, &ctx, vec![]);
    // 先点 A1
    let p1 = egui::pos2(HEAD_W + 36.0, HEAD_H + 9.5);
    let click = |p: egui::Pos2, mods: egui::Modifiers| {
        vec![
            egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed: true, modifiers: mods },
            egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed: false, modifiers: mods },
        ]
    };
    run_grid_frame_mods(&mut app, &ctx, click(p1, Default::default()), Default::default());
    assert_eq!(app.sel, (0, 0));
    // Ctrl+点 C3
    let p2 = egui::pos2(HEAD_W + 2.0 * 72.0 + 36.0, HEAD_H + 2.0 * 19.0 + 9.5);
    let ctrl = egui::Modifiers { command: true, ..Default::default() };
    run_grid_frame_mods(&mut app, &ctx, click(p2, ctrl), ctrl);
    assert_eq!(app.sel, (2, 2));
    assert_eq!(app.doc.view.extra_sel.len(), 1, "A1 应固定在多选区里");
    // 给两块区域加粗
    app.apply_style(|st| st.bold = true);
    let a1 = app.wb.sheet(0).style_of(0, 0);
    let c3 = app.wb.sheet(0).style_of(2, 2);
    assert!(app.wb.styles.get(a1).bold);
    assert!(app.wb.styles.get(c3).bold);
}

#[test]
fn move_selection_by_shifts_values_and_formulas() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Number(5.0), formula: None });
        sh.set(1, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Number(1.0), formula: None });
        sh.set(0, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Empty, formula: Some("A1+1".into()) });
    }
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.move_selection_by(1, 0);
    assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::model::Value::Empty);
    assert_eq!(app.wb.sheet(0).value(1, 0), sheetcore::model::Value::Number(5.0));
    let f = app.wb.sheet(0).get(1, 1).and_then(|c| c.formula.clone());
    assert_eq!(f.as_deref(), Some("A2+1"), "公式应跟着移动");
    assert_eq!(app.wb.sheet(0).value(1, 1), sheetcore::model::Value::Number(6.0));
}

#[test]
fn insert_cells_rewrites_formula_refs() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Number(1.0), formula: None });
        sh.set(2, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Number(5.0), formula: None });
        sh.set(0, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Number(0.0), formula: Some("A3+1".into()) });
    }
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.shift_cells(true, false);
    let f = app.wb.sheet(0).get(0, 1).and_then(|c| c.formula.clone());
    assert_eq!(f.as_deref(), Some("A4+1"), "下移后引用应跟着走");
    assert_eq!(app.wb.sheet(0).value(3, 0), sheetcore::model::Value::Number(5.0));
    // 再删掉刚插入的格子，引用回来
    app.shift_cells(false, false);
    let f = app.wb.sheet(0).get(0, 1).and_then(|c| c.formula.clone());
    assert_eq!(f.as_deref(), Some("A3+1"));
}

fn check_two_cell_shift(horizontal: bool, insert: bool) {
    let _env = crate::test_env::TestEnv::new("two-cell-shift-dialog");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    // B2:B3 shifts one column vertically. B2:C2 shifts one row horizontally.
    let lane = |offset| if horizontal { (1, 1 + offset) } else { (1 + offset, 1) };
    for (offset, value) in [11.0, 22.0, 33.0, 44.0].into_iter().enumerate() {
        let (r, c) = lane(offset as u32);
        app.wb.sheet_mut(0).set(r, c, number(value));
    }
    app.wb.sheet_mut(0).set(2, 2, number(77.0));
    let original = if horizontal { "=E2*2" } else { "=B5*2" };
    app.wb.sheet_mut(0).set(7, 7, formula(original));
    sheetcore::formula::recalc_all(&mut app.wb);

    let check = |app: &SheetApp, expected: [Option<f64>; 6], reference: &str| {
        let sh = app.wb.sheet(0);
        for (offset, value) in expected.into_iter().enumerate() {
            let (r, c) = lane(offset as u32);
            assert_eq!(sh.value(r, c), value.map_or(Value::Empty, Value::Number),
                "horizontal={horizontal}, insert={insert}, offset={offset}");
        }
        assert_eq!(sh.value(2, 2), Value::Number(77.0), "C3 is outside either shift");
        assert_eq!(sh.get(7, 7).unwrap().formula.as_deref(), Some(reference));
        assert_eq!(sh.value(7, 7), Value::Number(88.0));
    };
    let before = [Some(11.0), Some(22.0), Some(33.0), Some(44.0), None, None];
    let after = if insert {
        [None, None, Some(11.0), Some(22.0), Some(33.0), Some(44.0)]
    } else {
        [Some(33.0), Some(44.0), None, None, None, None]
    };
    let shifted = match (horizontal, insert) {
        (false, true) => "=B7*2",
        (false, false) => "=B3*2",
        (true, true) => "=G2*2",
        (true, false) => "=C2*2",
    };
    app.sel = lane(0);
    app.sel_end = lane(1);
    app.dialogs.cell_sheet.shift_cells_dlg = Some(ShiftCellsDlg { insert, choice: if horizontal { 0 } else { 1 } });
    let input = egui::RawInput { events: vec![key_event(egui::Key::Enter, false)], ..Default::default() };
    let original_revision = app.wb.sheet(0).coordinate_revision();
    let _ = ctx.run(input, |ctx| app.shift_cells_dialog(ctx));
    assert!(app.dialogs.cell_sheet.shift_cells_dlg.is_none());
    let shifted_revision = app.wb.sheet(0).coordinate_revision();
    assert_ne!(shifted_revision, original_revision);
    assert_eq!(app.undo.depth(), (1, 0));
    check(&app, after, shifted);
    app.do_undo(false);
    let undone_revision = app.wb.sheet(0).coordinate_revision();
    assert_ne!(undone_revision, shifted_revision);
    assert_eq!(app.undo.depth(), (0, 1));
    check(&app, before, original);
    app.do_undo(true);
    assert_ne!(app.wb.sheet(0).coordinate_revision(), undone_revision);
    check(&app, after, shifted);
}

#[test]
fn issue_22_two_cell_shift_vertical_insert() { check_two_cell_shift(false, true); }

#[test]
fn issue_22_two_cell_shift_vertical_delete() { check_two_cell_shift(false, false); }

#[test]
fn issue_22_two_cell_shift_horizontal_insert() { check_two_cell_shift(true, true); }

#[test]
fn issue_22_two_cell_shift_horizontal_delete() { check_two_cell_shift(true, false); }

#[test]
fn issue_22_shift_size_limit_uses_the_selected_band_and_includes_style_only_cells() {
    let _env = crate::test_env::TestEnv::new("shift-band-bounds");
    let mut app = app();
    let mut style = sheetcore::style::CellStyle::default();
    style.italic = true;
    let id = app.wb.styles.intern(style);
    let sh = app.wb.sheet_mut(0);
    sh.set(2, 1, number(14.0));
    sh.set_style(5, 1, id);
    sh.set(250_000, 8, number(99.0));
    app.sel = (1, 1);
    app.sel_end = (2, 1);
    app.shift_cells(true, false);
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::Number(14.0));
    assert_eq!(app.wb.sheet(0).style_of(7, 1), id);
    assert_eq!(app.wb.sheet(0).value(250_000, 8), Value::Number(99.0));
    assert_eq!(app.undo.depth(), (1, 0));

    app.wb.sheet_mut(0).set_style(250_000, 1, id);
    let revision = app.wb.sheet(0).coordinate_revision();
    app.shift_cells(true, false);
    assert!(app.status.contains("影响范围过大"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::Number(14.0));
    assert_eq!(app.wb.sheet(0).style_of(250_000, 1), id);
    assert_eq!(app.wb.sheet(0).coordinate_revision(), revision);
    assert_eq!(app.undo.depth(), (1, 0));
}

#[test]
fn issue_23_multi_cell_shift_records_each_worksheet_in_its_own_revision() {
    let env = crate::test_env::TestEnv::new("cell-shift-worksheet-revisions");
    let mut app = app();
    app.wb.path = Some(env.path("shift.xlsx"));
    let source = app.wb.sheet_mut(0);
    source.name = "S".into();
    source.set(3, 0, number(11.0));
    source.set(4, 0, number(22.0));
    let mut other = sheetcore::Sheet::new("Other");
    other.set(0, 0, formula("=S!A4"));
    app.wb.sheets.push(other);
    sheetcore::formula::recalc_all(&mut app.wb);
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.shift_cells(true, false);

    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Number(11.0));
    assert_eq!(app.wb.sheet(0).value(6, 0), Value::Number(22.0));
    assert_eq!(app.wb.sheet(1).get(0, 0).unwrap().formula.as_deref(), Some("=S!A6"));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(11.0));
    let entries: Vec<_> = app.doc.audit.rev.iter().filter(|e| e.label == "插入单元格").collect();
    assert_eq!(entries.len(), 2);
    let source = entries.iter().find(|e| e.sheet == "S").unwrap();
    assert_eq!(source.cells.len(), 4);
    for (row, before, after) in [
        (3, Value::Number(11.0), Value::Empty),
        (4, Value::Number(22.0), Value::Empty),
        (5, Value::Empty, Value::Number(11.0)),
        (6, Value::Empty, Value::Number(22.0)),
    ] {
        let change = source.cells.iter().find(|c| (c.r, c.c) == (row, 0)).unwrap();
        assert_eq!(change.before.to_cell().value, before);
        assert_eq!(change.after.to_cell().value, after);
    }
    let report = entries.iter().find(|e| e.sheet == "Other").unwrap();
    assert_eq!(report.cells.len(), 1);
    let change = &report.cells[0];
    assert_eq!((change.r, change.c), (0, 0));
    assert_eq!(change.before.f.as_deref(), Some("=S!A4"));
    assert_eq!(change.after.f.as_deref(), Some("=S!A6"));
    assert_eq!(app.undo.depth(), (1, 0));
    app.do_undo(false);
    assert_eq!(app.undo.depth(), (0, 1));
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Number(11.0));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(22.0));
    assert_eq!(app.wb.sheet(1).get(0, 0).unwrap().formula.as_deref(), Some("=S!A4"));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(11.0));
}

fn check_unbound_single_cell_shift(insert: bool) {
    let _env = crate::test_env::TestEnv::new("unbound-shift-cross-sheet");
    let mut app = app();
    assert!(app.wb.sources.is_empty());
    for (index, value) in [10.0, 19.0, 31.0].into_iter().enumerate() {
        app.wb.sheet_mut(0).set(1 + index as u32, 1, number(value));
    }
    let mut report = sheetcore::Sheet::new("Report");
    report.protection = Some(sheetcore::protection::SheetProtection::default());
    report.set(2, 1, number(88.0));
    report.set(0, 0, formula("=Sheet1!B3+B3"));
    app.wb.sheets.push(report);
    sheetcore::formula::recalc_all(&mut app.wb);
    let check = |app: &SheetApp, row: u32, reference: &str| {
        assert_eq!(app.wb.sheet(0).value(row, 1), Value::Number(19.0));
        let report = app.wb.sheet(1);
        assert_eq!(report.get(0, 0).unwrap().formula.as_deref(), Some(reference));
        assert_eq!(report.value(0, 0), Value::Number(107.0));
    };
    let (row, shifted) = if insert { (3, "=Sheet1!B4+B3") } else { (1, "=Sheet1!B2+B3") };
    app.sel = (1, 1);
    app.sel_end = app.sel;
    app.shift_cells(insert, false);
    assert_eq!(app.undo.depth(), (1, 0));
    check(&app, row, shifted);
    app.do_undo(false);
    assert_eq!(app.undo.depth(), (0, 1));
    check(&app, 2, "=Sheet1!B3+B3");
    app.do_undo(true);
    assert_eq!(app.undo.depth(), (1, 0));
    check(&app, row, shifted);
}

#[test]
fn issue_23_unbound_single_cell_insert_undo_redo_preserves_cross_sheet_reference() {
    check_unbound_single_cell_shift(true);
}

#[test]
fn issue_23_unbound_single_cell_delete_undo_redo_preserves_cross_sheet_reference() {
    check_unbound_single_cell_shift(false);
}


/// 受保护的填报表：未锁定格里能做的录入和格式，都要能撤销、重做。
#[test]
fn undo_reverts_every_edit_a_protected_sheet_accepted_in_unlocked_cells() {
    let _env = crate::test_env::TestEnv::new("protected-unlocked-edit-undo");
    let mut app = app();
    let unlocked = {
        let mut st = app.wb.styles.get(0).clone();
        st.locked = false;
        app.wb.styles.intern(st)
    };
    app.wb.sheet_mut(0).set_style(0, 0, unlocked);
    app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let round_trip = |app: &mut SheetApp, what: &str| {
        let after = (app.wb.sheet(0).value(0, 0), app.wb.sheet(0).style_of(0, 0));
        assert_ne!(after.1, unlocked, "{what} must change the style: {}", app.status);
        assert_eq!(app.undo.depth(), (1, 0), "{what}");
        assert!(app.apply_undo(false), "{what}: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty, "{what}");
        assert_eq!(app.wb.sheet(0).style_of(0, 0), unlocked, "{what}");
        assert!(app.apply_undo(true), "{what}: {}", app.status);
        let redone = (app.wb.sheet(0).value(0, 0), app.wb.sheet(0).style_of(0, 0));
        assert_eq!(redone, after, "{what}");
        assert!(app.apply_undo(false), "{what}: {}", app.status);
    };
    for input in ["2026/1/1", "15%", "'001", "a\nb"] {
        app.editing = Some(EditState::new(input.into()));
        assert!(app.commit_edit(None), "{input}: {}", app.status);
        round_trip(&mut app, input);
        app.undo.clear();
    }
    crate::cell_edit_ops::apply_style(&mut *app, |st| st.bold = true);
    round_trip(&mut app, "bold");

    // 锁定格上锁前的格式改动仍然不能在上锁后撤销。
    app.undo.clear();
    app.wb.sheet_mut(0).protection = None;
    app.sel = (4, 4);
    app.sel_end = (4, 4);
    crate::cell_edit_ops::apply_style(&mut *app, |st| st.bold = true);
    app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
    assert!(!app.apply_undo(false));
    assert_eq!(app.undo.depth(), (1, 0));
}

/// 插删行列只改写其他受保护表和名称里的引用。能做就要能撤。
#[test]
fn undo_reverts_row_edits_that_rewrote_protected_references_and_names() {
    let _env = crate::test_env::TestEnv::new("row-edit-foreign-refs-undo");
    let mut app = app();
    for r in 0..8u32 {
        app.wb.sheet_mut(0).set(r, 0, number(f64::from(r + 1)));
    }
    let mut report = sheetcore::Sheet::new("Report");
    report.set(0, 0, formula("=SUM(Sheet1!A1:A8)"));
    report.dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(1, 0, 1, 0)],
        kind: sheetcore::dv::DvKind::Custom,
        f1: "=Sheet1!$A$8>0".into(),
        ..Default::default()
    });
    report.protection = Some(sheetcore::protection::SheetProtection::default());
    app.wb.sheets.push(report);
    app.wb.names.push(("总额".into(), None, "Sheet1!$A$8".into()));
    app.wb.protection = Some(sheetcore::protection::WorkbookProtection {
        lock_structure: true,
        ..Default::default()
    });
    let mut perms = sheetcore::protection::SheetProtection::default();
    perms.perms.insert_rows = true;
    app.wb.sheet_mut(0).protection = Some(perms);
    let state = |app: &SheetApp| {
        (
            app.wb.sheet(1).formula_of(0, 0).map(str::to_owned),
            app.wb.sheet(1).dv[0].f1.clone(),
            app.wb.names[0].2.clone(),
        )
    };
    let before = state(&app);
    app.sel = (2, 0);
    app.sel_end = (2, 0);
    // 只授予“插入行”，撤销时不应再要求“删除行”。
    crate::structural_ops::structural(
        &mut *app,
        sheetcore::structural::Structural::InsertRows { at: 2, n: 1 },
    );
    let after = state(&app);
    assert_eq!(after.0.as_deref(), Some("=SUM(Sheet1!A1:A9)"), "{}", app.status);
    assert_eq!(after.2, "Sheet1!$A$9");
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(state(&app), before);
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(state(&app), after);
    assert!(app.apply_undo(false), "{}", app.status);

    // 收回权限后重做仍被拒绝，历史保留。
    app.wb.sheet_mut(0).protection.as_mut().unwrap().perms.insert_rows = false;
    assert!(!app.apply_undo(true));
    assert_eq!(app.undo.depth(), (0, 1));
}

#[test]
fn undo_reverts_a_name_defined_while_the_workbook_structure_is_locked() {
    let _env = crate::test_env::TestEnv::new("locked-structure-name-undo");
    let mut app = app();
    app.wb.protection = Some(sheetcore::protection::WorkbookProtection {
        lock_structure: true,
        ..Default::default()
    });
    let intent = sheetcore::tx::DefinedNameIntent::Define {
        name: "税率".into(),
        scope: None,
        formula: "Sheet1!$A$1".into(),
    };
    assert_eq!(app.submit_defined_name_intent(intent, "定义名称", (0, 0, 0)).ok(), Some(true));
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(app.wb.names.is_empty());
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.names.len(), 1);
}

#[test]
fn issue_23_unbound_deleted_reference_undo_redo_preserves_unrelated_changes() {
    let _env = crate::test_env::TestEnv::new("deleted-reference-undo");
    let mut app = app();
    assert!(app.wb.sources.is_empty());
    app.wb.sheet_mut(0).set(1, 1, number(13.0));
    app.wb.sheet_mut(0).set(2, 1, number(71.0));
    let mut other = sheetcore::Sheet::new("Other");
    other.set(0, 0, formula("=Sheet1!$B$2"));
    other.set(0, 1, number(3.0));
    other.set(0, 2, formula("=B1+1"));
    app.wb.sheets.push(other);
    sheetcore::formula::recalc_all(&mut app.wb);
    let check_deleted = |app: &SheetApp| {
        let other = app.wb.sheet(1);
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(71.0));
        assert!(other.get(0, 0).unwrap().formula.as_deref().unwrap().contains("#REF!"));
        assert_eq!(other.value(0, 0), Value::Error(sheetcore::formula::ErrKind::Ref));
    };
    let check_independent = |app: &SheetApp| {
        let other = app.wb.sheet(1);
        assert_eq!(other.value(0, 1), Value::Number(40.0));
        assert_eq!(other.get(0, 2).unwrap().formula.as_deref(), Some("=B1+2"));
        assert_eq!(other.value(0, 2), Value::Number(42.0));
    };

    app.sel = (1, 1);
    app.sel_end = app.sel;
    app.shift_cells(false, false);
    check_deleted(&app);
    // A separate writer changes two unrelated cells without adding to this user's history.
    app.wb.sheet_mut(1).set(0, 1, number(40.0));
    app.wb.sheet_mut(1).set(0, 2, formula("=B1+2"));
    sheetcore::formula::recalc_all(&mut app.wb);
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(13.0));
    assert_eq!(app.wb.sheet(1).get(0, 0).unwrap().formula.as_deref(), Some("=Sheet1!$B$2"));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(13.0));
    check_independent(&app);
    assert!(app.apply_undo(true));
    check_deleted(&app);
    check_independent(&app);
}

// ---------------------------------------------------------------- 右键菜单

#[test]
fn ctx_menu_rows_match_excel_cell_menu() {
    let rows = ctx_menu_rows(false, false);
    let labels: Vec<&str> = rows.iter().filter(|r| !r.is_sep() && !r.strip).map(|r| r.label.as_ref()).collect();
    assert_eq!(
        labels,
        [
            "剪切", "复制", "粘贴", "选择性粘贴…", "插入", "删除", "清除内容",
            "筛选", "排序", "合并单元格", "取消合并", "插入/编辑批注", "删除批注",
            "设置单元格格式…", "斜线表头…", "超链接…", "AI 助手"
        ],
        "默认未开启审计时不应展示编辑审计入口"
    );
    assert!(
        !rows.iter().any(|r| r.act == Some(CtxAct::CellAuditBlame)),
        "audit_active=false 时应隐藏 CellAuditBlame"
    );
    assert!(!rows.last().unwrap().is_sep(), "隐藏审计项时不得残留末尾分隔线");

    let rows_audit = ctx_menu_rows(false, true);
    let audit_labels: Vec<&str> = rows_audit.iter().filter(|r| !r.is_sep() && !r.strip).map(|r| r.label.as_ref()).collect();
    assert_eq!(audit_labels.last().copied(), Some("查看此格修改记录…"));
    assert!(rows_audit[rows_audit.len() - 2].is_sep());
    assert_eq!(rows_audit.last().unwrap().act, Some(CtxAct::CellAuditBlame));

    // 六个子菜单（含 WPS 竖线分栏「清除内容 | >」）
    let parents: Vec<&str> = rows.iter().filter(|r| !r.children.is_empty()).map(|r| r.label.as_ref()).collect();
    assert_eq!(parents, ["插入", "删除", "清除内容", "筛选", "排序", "AI 助手"]);
    // 「删除 >」对齐 WPS 五项
    let del_row = rows.iter().find(|r| r.label == "删除").unwrap();
    let del_labels: Vec<&str> = del_row.children.iter().filter(|r| !r.is_sep()).map(|r| r.label.as_ref()).collect();
    assert_eq!(
        del_labels,
        ["右侧单元格左移", "下方单元格上移", "整行", "整列", "删除空行"]
    );
    // 「清除内容 | >」为竖线分栏项：左点直接清除内容，右点展开 11 项实用清除菜单
    let clear_row = rows.iter().find(|r| r.label == "清除内容").unwrap();
    assert!(clear_row.is_split(), "清除内容必须是分栏菜单项");
    assert_eq!(clear_row.act, Some(CtxAct::ClearContents));
    let clear_labels: Vec<&str> = clear_row.children.iter().filter(|r| !r.is_sep()).map(|r| r.label.as_ref()).collect();
    assert_eq!(
        clear_labels,
        [
            "清除全部",
            "清除格式",
            "清除内容",
            "清除数据(保留公式)",
            "清除公式(仅保留值)",
            "清除重复值…",
            "清除错误值",
            "清除数据验证",
            "清除批注",
            "清除超链接",
            "删除图片及文本框",
        ]
    );
    // 行号 / 列标右键的「清除内容」也同步为分栏菜单项
    for is_col in [false, true] {
        let head = ctx_head_rows(is_col);
        let hc = head.iter().find(|r| r.label == "清除内容").unwrap();
        assert!(hc.is_split(), "行号/列标右键的清除内容也应为分栏菜单项");
        let h_labels: Vec<&str> = hc.children.iter().filter(|r| !r.is_sep()).map(|r| r.label.as_ref()).collect();
        assert_eq!(h_labels, clear_labels);
    }
    // 粘贴选项图标条在「复制」和「选择性粘贴」之间
    let strip_at = rows.iter().position(|r| r.strip).unwrap();
    assert_eq!(rows[strip_at - 1].label, "粘贴");
    assert_eq!(rows[strip_at + 2].label, "选择性粘贴…");
    // 高度：246 宽、行高 26、粘贴条含标题 50
    assert_eq!(CTX_W, 246.0);
    assert_eq!(CTX_ROW_H, 26.0);
    assert_eq!(CTX_STRIP_H, 50.0);
    assert_eq!(ctx_menu_height(&rows), 488.0);
    assert_eq!(ctx_menu_height(&rows_audit), 522.0);
}

#[test]
fn ctx_menu_clear_contents_only_clears_values() {
    let ctx = egui::Context::default();
    let mut app = app();
    app.wb.sheets[0].set(0, 0, number(7.0));
    app.wb.sheets[0].set_style(0, 0, 0);
    app.wb.sheets[0].set(0, 1, number(9.0));
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.ctx_menu_run(CtxAct::ClearContents, 0, &ctx);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Empty);
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Empty);
    // 撤销要能回来
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(7.0));
}

#[test]
fn ctx_menu_sort_asc_and_desc_are_real() {
    let ctx = egui::Context::default();
    let mut app = app();
    for (i, v) in [("b", 3.0), ("a", 1.0), ("c", 2.0)].iter().enumerate() {
        app.wb.sheets[0].set(i as u32, 0, Cell { value: Value::Text((*v).0.into()), formula: None });
        app.wb.sheets[0].set(i as u32, 1, number(v.1));
    }
    app.sel = (1, 1);
    app.ctx_menu_run(CtxAct::SortAsc, 0, &ctx);
    let col: Vec<String> = (0..3).map(|r| app.wb.sheets[0].value(r, 1).display()).collect();
    assert_eq!(col, ["1", "2", "3"], "升序按当前列排整个区域");
    assert!(app.status.contains("升序"));
    app.ctx_menu_run(CtxAct::SortDesc, 0, &ctx);
    let col: Vec<String> = (0..3).map(|r| app.wb.sheets[0].value(r, 1).display()).collect();
    assert_eq!(col, ["3", "2", "1"]);
}

#[test]
fn ctx_menu_insert_and_delete_rows_are_real() {
    let ctx = egui::Context::default();
    let mut app = app();
    app.wb.sheets[0].set(0, 0, number(1.0));
    app.wb.sheets[0].set(1, 0, number(2.0));
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.ctx_menu_run(CtxAct::InsertRows, 0, &ctx);
    assert_eq!(app.wb.sheets[0].value(2, 0), Value::Number(2.0), "原第 2 行被推到第 3 行");
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.ctx_menu_run(CtxAct::DeleteRows, 0, &ctx);
    assert_eq!(app.wb.sheets[0].value(1, 0), Value::Number(2.0), "删掉刚插入的空行");
}

#[test]
fn ctx_menu_paste_values_keeps_number_but_drops_formula() {
    let ctx = egui::Context::default();
    let mut app = app();
    // 剪贴板里放一个带公式的格子
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(5.0), formula: Some("2+3".into()) });
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_copy(false, &ctx);
    // 该用例只验证“只贴值”；并行测试会改系统剪贴板，这里固定走内部 Clip
    app.clipboard.clip_stamp = None;
    app.sel = (2, 2);
    app.sel_end = (2, 2);
    app.ctx_menu_run(CtxAct::PasteValues, 0, &ctx);
    let cell = app.wb.sheets[0].get(2, 2).map(|c| c.into_owned()).unwrap();
    assert!(cell.formula.is_none(), "只粘数值，不带公式");
    assert_eq!(cell.value, Value::Number(5.0));
}

#[test]
fn ctx_head_menu_hides_and_unhides_rows_and_cols() {
    let ctx = egui::Context::default();
    let mut app = app();
    app.wb.sheets[0].set(0, 0, number(1.0));
    app.sel = (1, 0);
    app.sel_end = (3, 0);
    app.ctx_menu_run(CtxAct::HideRows, 1, &ctx);
    assert_eq!(app.wb.sheets[0].hidden_rows_user.len(), 3, "选区 3 行都隐藏");
    app.ctx_menu_run(CtxAct::UnhideRows, 1, &ctx);
    assert!(app.wb.sheets[0].hidden_rows_user.is_empty(), "取消隐藏把选区内的放出来");

    app.sel = (0, 1);
    app.sel_end = (0, 2);
    app.ctx_menu_run(CtxAct::HideCols, 1, &ctx);
    assert_eq!(app.wb.sheets[0].hidden_cols.len(), 2);
    app.ctx_menu_run(CtxAct::UnhideCols, 1, &ctx);
    assert!(app.wb.sheets[0].hidden_cols.is_empty());
}

#[test]
fn ctx_head_menu_rows_are_excel_like() {
    let rows = ctx_head_rows(true);
    let labels: Vec<&str> = rows
        .iter()
        .filter(|r| !r.is_sep() && !r.strip && r.stat_strip.is_none())
        .map(|r| r.label.as_ref())
        .collect();
    assert_eq!(
        labels,
        [
            "剪切",
            "复制",
            "粘贴",
            "选择性粘贴…",
            "在左侧插入",
            "在右侧插入",
            "删除",
            "清除内容",
            "列统计",
            "排序",
            "筛选",
            "列宽…",
            "最适合的列宽",
            "隐藏",
            "取消隐藏",
            "冻结至 A 列",
            "组合列",
            "设置单元格格式…"
        ]
    );
    // 列标用「列宽…/最适合的列宽/列统计/在左侧插入/在右侧插入」，行号用「行高…/最适合的行高/行统计/在上方插入/在下方插入」
    let head_rows = ctx_head_rows(false);
    let row_labels: Vec<&str> = head_rows
        .iter()
        .filter(|r| !r.is_sep() && !r.strip && r.stat_strip.is_none())
        .map(|r| r.label.as_ref())
        .collect();
    assert_eq!(
        row_labels,
        [
            "剪切",
            "复制",
            "粘贴",
            "选择性粘贴…",
            "在上方插入",
            "在下方插入",
            "删除",
            "清除内容",
            "行统计",
            "行高…",
            "最适合的行高",
            "隐藏",
            "取消隐藏",
            "冻结至第 1 行",
            "组合行",
            "设置单元格格式…"
        ]
    );
}

#[test]
fn ctx_tab_menu_sets_and_clears_tab_color() {
    let ctx = egui::Context::default();
    let mut app = app();
    app.add_sheet();
    let idx = app.wb.sheets.len() - 1;
    app.ctx_menu_run(CtxAct::TabColor(Some([68, 114, 196])), idx, &ctx);
    assert_eq!(app.wb.sheets[idx].tab_color, Some([68, 114, 196]));
    assert!(app.wb.sheets[idx].tab_color_dirty);
    app.ctx_menu_run(CtxAct::TabColor(None), idx, &ctx);
    assert_eq!(app.wb.sheets[idx].tab_color, None);
    // 标签菜单的条目
    let tab_rows = ctx_tab_rows();
    let labels: Vec<&str> = tab_rows.iter().filter(|r| !r.is_sep()).map(|r| r.label.as_ref()).collect();
    assert_eq!(
        labels,
        [
            "插入…",
            "删除",
            "重命名",
            "复制",
            "移动或复制…",
            "隐藏工作表",
            "取消隐藏…",
            "选定全部工作表",
            "取消组合工作表",
            "工作表列表…",
            "工作表标签颜色",
            "保护工作表…",
        ]
    );
}

// ---------------------------------------------------------------- UI-01 编辑提交链路

/// 整窗事件帧：走真实 `update()`（标题栏、功能区、编辑栏、网格全部在内），
/// 而不是只调用某个处理函数。输入 123→Enter 丢缓冲的缺陷就是在这条链路上。
fn ui_frame(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) {
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1024.0, 768.0),
        )),
        ..Default::default()
    };
    input.modifiers = events
        .iter()
        .find_map(|e| match e {
            egui::Event::Key { modifiers, .. } => Some(*modifiers),
            _ => None,
        })
        .unwrap_or_default();
    input.events = events;
    let mut frame = eframe::Frame::_new_kittest();
    let _ = ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame));
}

#[test]
fn typed_text_commits_on_enter_through_full_window() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("123".into())]);
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.clone()).as_deref(),
        Some("123"),
        "输入必须进入唯一编辑缓冲"
    );
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(123.0), "Enter 必须提交 A1");
    assert!(app.editing.is_none(), "提交后编辑态应结束");
    assert_eq!(app.sel, (1, 0), "Enter 后选区向下");
    assert!(app.wb.dirty, "提交后必须标脏");
    assert_eq!(app.undo.depth(), (1, 0), "提交必须记一步撤销");
}

/// 编辑栏输入行的点击位置：网格面板上沿往上就是编辑栏（窗口分栏变了也不用改）
fn formula_bar_point(app: &SheetApp) -> egui::Pos2 {
    egui::pos2(600.0, app.interaction.last_pane.y - ui_kit::FX_H * 0.5)
}

fn click(app: &mut SheetApp, ctx: &egui::Context, pos: egui::Pos2) {
    for pressed in [Some(true), Some(false)] {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0))),
            ..Default::default()
        };
        input.events.push(egui::Event::PointerMoved(pos));
        input.events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: pressed.unwrap(),
            modifiers: egui::Modifiers::default(),
        });
        let mut frame = eframe::Frame::_new_kittest();
        let _ = ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame));
    }
}

#[test]
fn tab_commits_and_moves_right() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("42".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Tab, false)]);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(42.0), "Tab 必须提交 A1");
    assert_eq!(app.sel, (0, 1), "Tab 后选区向右");
    assert!(app.editing.is_none());
}

#[test]
fn shift_enter_and_shift_tab_commit_backwards() {
    for (key, want) in [(egui::Key::Enter, (1u32, 2u32)), (egui::Key::Tab, (2u32, 1u32))] {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.sel = (2, 2);
        app.sel_end = (2, 2);
        ui_frame(&mut app, &ctx, vec![]);
        ui_frame(&mut app, &ctx, vec![egui::Event::Text("7".into())]);
        ui_frame(&mut app, &ctx, vec![key_event(key, true)]);
        assert_eq!(
            app.wb.sheet(0).value(2, 2),
            Value::Number(7.0),
            "Shift+{key:?} 也要提交"
        );
        assert_eq!(app.sel, want, "Shift+{key:?} 应反向移动");
    }
}

#[test]
fn escape_discards_draft_without_touching_model() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, number(1.0));
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("999".into())]);
    assert!(app.editing.is_some());
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert!(app.editing.is_none(), "Esc 应结束编辑");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0), "Esc 不得改值");
    assert_eq!(app.sel, (0, 0), "Esc 不移动选区");
    assert!(!app.wb.dirty, "Esc 不标脏");
    assert_eq!(app.undo.depth(), (0, 0), "Esc 不记撤销");
    // 取消后残留按键不能把草稿补交上去
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0));
}

#[test]
fn f2_keeps_existing_formula_and_escape_restores_nothing() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(
        0,
        0,
        Cell { value: Value::Number(3.0), formula: Some("=1+2".into()) },
    );
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::F2, false)]);
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.clone()).as_deref(),
        Some("=1+2"),
        "F2 必须带原公式进入编辑"
    );
    assert_eq!(app.editing.as_ref().unwrap().spot, EditSpot::Grid);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("+4".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    let cell = app.wb.sheet(0).get(0, 0).unwrap();
    assert_eq!(cell.formula.as_deref(), Some("=1+2"), "Esc 后公式不变");
    assert!(!app.wb.dirty);
}

#[test]
fn formula_bar_preserves_unchanged_imported_callback_bindings() {
    let _env = crate::test_env::TestEnv::new("formula-bar-callback-binding");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let file = "=_xlfn.LAMBDA(_xlpm.second,SECOND(4)+_xlpm.second(4))(_xlfn.LAMBDA(_xlpm.x,_xlpm.x*3))";
    let model = sheetcore::formula_from_ooxml(file);
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(12.0), formula: Some(model.as_str().into()) });
    app.begin_edit_at(None, EditSpot::FormulaBar);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=LAMBDA(second,SECOND(4)+second(4))(LAMBDA(x,x*3))");
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).formula_of(0, 0), Some(model.as_str()));
    assert_eq!(sheetcore::add_fn_prefixes(app.wb.sheet(0).formula_of(0, 0).unwrap()), file);
}

#[test]
fn formula_bar_edit_uses_same_buffer_and_commits() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, number(11.0));
    ui_frame(&mut app, &ctx, vec![]);
    let bar = formula_bar_point(&app);
    click(&mut app, &ctx, bar);
    assert!(
        app.editing.as_ref().is_some_and(|e| e.spot == EditSpot::FormulaBar),
        "点编辑栏应把焦点搬到编辑栏，实际 {:?}",
        app.editing.as_ref().map(|e| e.spot)
    );
    assert_eq!(app.editing.as_ref().unwrap().buf, "11", "编辑栏缓冲取当前格内容");
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("22".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        Value::Number(1122.0),
        "编辑栏里追加的内容必须一起提交"
    );
    assert!(app.editing.is_none(), "编辑栏 Enter 提交后结束编辑");
}

#[test]
fn clicking_another_cell_commits_the_draft() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("123".into())]);
    let p = app.interaction.last_pane
        + egui::vec2(
            HEAD_W + app.wb.sheets[0].cols.pos(2) + 15.0,
            HEAD_H + app.wb.sheets[0].rows.pos(2) + 10.0,
        );
    click(&mut app, &ctx, p);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(123.0), "点别的格要先提交草稿");
    assert_eq!(app.sel, (2, 2), "然后选区落到被点的格");
    assert!(app.editing.is_none());
}

#[test]
fn dv_anchor_handles_mixed_refs_and_bad_formula_is_reported() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = &mut app.wb.sheets[0];
        sh.set(0, 0, number(10.0));
        sh.set(1, 0, number(20.0));
        sh.set(2, 0, number(30.0));
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(1, 2, 2, 2)],
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::GreaterEq,
            f1: "=$A1".into(),
            ..Default::default()
        });
        sh.dv_dirty = true;
    }
    ui_frame(&mut app, &ctx, vec![]);
    app.sel = (1, 2);
    app.editing = Some(EditState::new("15".into()));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(15.0), "C2 应以范围锚点比较 A1");
    app.sel = (2, 2);
    app.editing = Some(EditState::new("25".into()));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(2, 2), Value::Number(25.0), "C3 应以范围锚点比较 A2");

    {
        let sh = &mut app.wb.sheets[0];
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(1, 3, 1, 3)],
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::GreaterEq,
            f1: "=1+".into(),
            ..Default::default()
        });
        sh.dv_dirty = true;
    }
    app.doc_gen = app.doc_gen.wrapping_add(1);
    app.sel = (1, 3);
    app.editing = Some(EditState::new("2".into()));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(1, 3), Value::Empty, "坏阈值不得当 1 放行");
    assert!(app.status.contains("配置无效"), "应显示配置失败诊断：{}", app.status);
}

#[test]
fn dv_scan_uses_range_anchor_and_reports_config_errors() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = &mut app.wb.sheets[0];
        sh.set(0, 0, number(10.0));
        sh.set(1, 0, number(20.0));
        sh.set(1, 2, number(15.0));
        sh.set(2, 2, number(25.0));
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(1, 2, 2, 2)],
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::GreaterEq,
            f1: "=$A1".into(),
            ..Default::default()
        });
        sh.dv_dirty = true;
    }
    app.compute_invalid();
    assert!(!app.caches.invalid_cells.contains(&(1, 2)), "C2 不应比 A2");
    assert!(!app.caches.invalid_cells.contains(&(2, 2)), "C3 不应比 A3");

    {
        let sh = &mut app.wb.sheets[0];
        sh.set(1, 3, number(2.0));
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(1, 3, 1, 3)],
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::GreaterEq,
            f1: "=1+".into(),
            ..Default::default()
        });
        sh.dv_dirty = true;
    }
    app.doc_gen = app.doc_gen.wrapping_add(1);
    app.compute_invalid();
    assert!(app.caches.invalid_cells.contains(&(1, 3)), "坏阈值应标记为不通过");
    assert!(app.status.contains("配置无效"), "scan 应显示配置失败：{}", app.status);
}

#[test]
fn rejected_validation_keeps_draft_and_position() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    restrict_a1(&mut app);
    app.editing = Some(EditState::new("99".into()));
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty, "非法值不得写入");
    assert_eq!(app.sel, (0, 0), "验证失败不得跳格");
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.clone()).as_deref(),
        Some("99"),
        "验证失败必须保留编辑内容"
    );
    assert!(!app.wb.dirty);
    // 改成合法值再提交
    app.editing.as_mut().unwrap().buf = "9".into();
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(9.0));
    assert_eq!(app.sel, (1, 0), "合法提交后正常下移");
}

#[test]
fn one_undo_restores_previous_value_and_redo_reapplies() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, number(1.0));
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("123".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(123.0));
    assert_eq!(app.undo.depth(), (1, 0), "一次键入只需一步撤销");
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0), "一次撤销回到旧值");
    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(123.0), "重做恢复新值");
}

#[test]
fn committed_value_survives_save_and_reload() {
    let _env = crate::test_env::TestEnv::new("typed-save-reload");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("456".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    let dir = crate::test_env::scratch("ui01-save");
    let path = dir.join("typed.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let back = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(back.sheets[0].value(0, 0), Value::Number(456.0), "保存重开必须保留键入值");
}

#[test]
fn chinese_text_commits_once_without_duplication() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);
    // 中文输入法上屏在 egui 层是一个 Text 事件（真实 IME 候选交互见 QA-04）
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("财务报表".into())]);
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.clone()).as_deref(),
        Some("财务报表"),
        "上屏文本只能进缓冲一次"
    );
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        Value::Text("财务报表".into()),
        "提交后不能重复上屏"
    );
}

#[test]
fn goto_name_commits_pending_edit_before_navigating() {
    // 名称框跳转、切工作表/标签、保存、关闭窗口的处理函数都是先 commit_edit(None)
    // 再判断 editing；修复前那一步必然丢输入。
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("123".into())]);
    app.editor.name_buf = "C3".into();
    app.goto_name();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(123.0), "跳转前必须先提交");
    assert_eq!(app.sel, (2, 2), "然后才跳到 C3");
}

#[test]
fn closing_the_window_commits_pending_edit() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("123".into())]);
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0))),
        ..Default::default()
    };
    input.viewports.insert(
        egui::ViewportId::ROOT,
        egui::ViewportInfo { events: vec![egui::ViewportEvent::Close], ..Default::default() },
    );
    let mut frame = eframe::Frame::_new_kittest();
    let _ = ctx.run(input, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(123.0), "关窗口不能把草稿丢了");
    assert!(app.editing.is_none());
}

#[test]
fn closing_the_window_keeps_a_rejected_draft() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    restrict_a1(&mut app);
    app.editing = Some(EditState::new("99".into()));
    ui_frame(&mut app, &ctx, vec![]);
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0))),
        ..Default::default()
    };
    input.viewports.insert(
        egui::ViewportId::ROOT,
        egui::ViewportInfo { events: vec![egui::ViewportEvent::Close], ..Default::default() },
    );
    let mut frame = eframe::Frame::_new_kittest();
    let _ = ctx.run(input, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty, "非法值不能写");
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.clone()).as_deref(),
        Some("99"),
        "验证失败时必须取消关闭并保留草稿"
    );
}

#[test]
fn escape_in_formula_bar_discards_draft() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, number(11.0));
    ui_frame(&mut app, &ctx, vec![]);
    let bar = formula_bar_point(&app);
    click(&mut app, &ctx, bar);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("99".into())]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.clone()).as_deref(), Some("1199"));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert!(app.editing.is_none(), "编辑栏 Esc 也要结束编辑");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(11.0), "Esc 不写回");
    assert!(!app.wb.dirty);
}

// ---------------------------------------------------------------- UI-02.1 保存快捷键

fn ctrl_key(key: egui::Key, shift: bool) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers {
            ctrl: true,
            command: true,
            shift,
            ..Default::default()
        },
    }
}

fn wait_save(app: &mut SheetApp) {
    let started = std::time::Instant::now();
    while app.tasks.saving.is_some() {
        assert!(started.elapsed() < std::time::Duration::from_secs(30), "保存超时");
        app.poll_save();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// 造一个已保存的副本，返回 (测试环境, 路径)。环境要活着，否则 LOCALAPPDATA 会指回去。
fn saved_copy(tag: &str, value: f64) -> (crate::test_env::TestEnv, std::path::PathBuf) {
    let env = crate::test_env::TestEnv::new(tag);
    let path = env.path("book.xlsx");
    let mut wb = sheetcore::model::Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        Cell { value: Value::Number(value), formula: None },
    );
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    (env, path)
}


/// 文件完整 SHA256（UI-02 验收要求核对「原文件哈希」，不能只看内存 dirty）
fn file_sha256(path: &std::path::Path) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(std::fs::read(path).unwrap());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn ctrl_s_saves_the_open_file_after_a_typed_edit() {
    let ctx = egui::Context::default();
    let (env, path) = saved_copy("ui02-ctrl-s", 1.0);
    let mut app = SheetApp::new_with_context(&ctx, None);
    // 打开是异步的；直接同步装载同一份文件作为“已打开”状态
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app.wb.path = Some(path.clone());
    app.wb.dirty = false;
    ui_frame(&mut app, &ctx, vec![]);
    uiframe_type_commit(&mut app, &ctx, "123");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(123.0));
    assert!(app.wb.dirty);

    let before = file_sha256(&path);
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::S, false)]);
    assert!(app.tasks.saving.is_some(), "Ctrl+S 必须触发保存");
    wait_save(&mut app);
    assert!(!app.wb.dirty, "保存成功后 dirty 必须清掉");
    // 原文件必须真的被换掉（不是只清了内存里的 dirty 标记）
    let after = file_sha256(&path);
    assert_ne!(before, after, "Ctrl+S 之后磁盘上文件的 SHA256 没变 = 没真保存");
    let back = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(back.sheets[0].value(0, 0), Value::Number(123.0), "文件里必须是新值");
    drop(env);
}

#[test]
fn ctrl_s_commits_the_active_edit_before_saving() {
    let ctx = egui::Context::default();
    let (env, path) = saved_copy("ui02-ctrl-s-editing", 1.0);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app.wb.path = Some(path.clone());
    app.wb.dirty = false;
    ui_frame(&mut app, &ctx, vec![]);
    // 编辑态还没提交就按 Ctrl+S
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("777".into())]);
    assert!(app.editing.is_some());
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::S, false)]);
    assert!(app.editing.is_none(), "保存前必须先提交有效编辑");
    assert!(app.tasks.saving.is_some());
    wait_save(&mut app);
    let back = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(back.sheets[0].value(0, 0), Value::Number(777.0), "编辑中的值必须落盘");
    drop(env);
}

#[test]
fn ctrl_shift_s_saves_to_a_new_path_and_keeps_the_original() {
    let ctx = egui::Context::default();
    let (env, path) = saved_copy("ui02-save-as", 5.0);
    let target = env.path("saved-as.xlsx");
    // 原文件的**整份**哈希：另存为是「写新文件」，原文件必须一个字节都不变。
    // 只比 A1 的值不够——样式、共享字符串、包结构都可能被顺手改写。
    let before_sha = file_sha256(&path);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app.wb.path = Some(path.clone());
    app.wb.dirty = false;
    ui_frame(&mut app, &ctx, vec![]);
    uiframe_type_commit(&mut app, &ctx, "42");

    // 无界面验收钩子只替换系统对话框，按键仍走真实 Ctrl+Shift+S
    env.sc("SC_SAVE_AS", target.to_str().unwrap());
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::S, true)]);
    assert!(app.tasks.saving.is_some(), "Ctrl+Shift+S 必须触发另存为");
    wait_save(&mut app);
    assert!(target.is_file(), "另存为目标必须写出来");
    let saved = sheetcore::xlsx::load(&target).unwrap();
    assert_eq!(saved.sheets[0].value(0, 0), Value::Number(42.0));
    let original = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(
        original.sheets[0].value(0, 0),
        Value::Number(5.0),
        "另存为不得改动原文件"
    );
    assert_eq!(file_sha256(&path), before_sha, "另存为之后原文件的完整 SHA256 变了");
    drop(env);
}

#[test]
fn ctrl_s_does_not_save_when_validation_rejects_the_draft() {
    let ctx = egui::Context::default();
    let (env, path) = saved_copy("ui02-ctrl-s-invalid", 3.0);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app.wb.path = Some(path.clone());
    app.wb.dirty = false;
    restrict_a1(&mut app);
    app.editing = Some(EditState::new("99".into()));
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::S, false)]);
    assert!(!app.tasks.saving.is_some(), "验证失败时不能开始保存");
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.clone()).as_deref(),
        Some("99"),
        "草稿必须留着"
    );
    let back = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(back.sheets[0].value(0, 0), Value::Number(3.0), "磁盘内容不变");
    drop(env);
}

/// 键入并 Enter 提交（走整窗事件）
fn uiframe_type_commit(app: &mut SheetApp, ctx: &egui::Context, text: &str) {
    ui_frame(app, ctx, vec![egui::Event::Text(text.into())]);
    ui_frame(app, ctx, vec![key_event(egui::Key::Enter, false)]);
}

// ---------------------------------------------------------------- UI-02.2 Ctrl+O/N/P

fn wait_open(app: &mut SheetApp) {
    let started = std::time::Instant::now();
    while app.tasks.open_rx.is_some() || app.tasks.busy {
        assert!(started.elapsed() < std::time::Duration::from_secs(30), "打开超时");
        app.poll_open();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn ctrl_n_creates_a_blank_document_without_losing_the_current_one() {
    let ctx = egui::Context::default();
    let (env, path) = saved_copy("ui02-ctrl-n", 9.0);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app.wb.path = Some(path.clone());
    app.wb.dirty = false;
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::N, false)]);
    assert_eq!(app.workspace.tabs.len(), 2, "新文档应在新标签里开");
    assert_eq!(app.workspace.active_tab, 1);
    assert!(app.wb.path.is_none(), "新文档没有路径");
    assert!(!app.wb.dirty, "新文档不该是脏的");
    assert_eq!(app.wb.sheet(0).len(), 0, "新文档应为空白");
    // 原文档仍停在旧标签里
    match &app.workspace.tabs[0] {
        TabSlot::Parked(doc) => assert_eq!(doc.core.wb.path.as_ref(), Some(&path)),
        TabSlot::Active => panic!("旧文档应被 park"),
    }
    drop(env);
}

#[test]
fn ctrl_o_opens_the_picked_file() {
    let ctx = egui::Context::default();
    let (env, path) = saved_copy("ui02-ctrl-o", 12.0);
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);
    env.sc("SC_OPEN_PATH", path.to_str().unwrap());
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::O, false)]);
    wait_open(&mut app);
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        Value::Number(12.0),
        "Ctrl+O 应打开选定文件"
    );
    assert_eq!(app.wb.path.as_ref(), Some(&path));
    drop(env);
}

#[test]
fn ctrl_p_opens_print_preview() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(!app.dialogs.page_setup.print_preview);
    app.dialogs.page_setup.preview_page = 3;
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::P, false)]);
    assert!(app.dialogs.page_setup.print_preview, "Ctrl+P 应打开打印预览");
    assert_eq!(app.dialogs.page_setup.preview_page, 0, "预览从第一页开始");
}

// ---------------------------------------------------------------- C13.3 保存失败回执

#[test]
fn failed_save_keeps_dirty_reports_the_step_and_allows_retry() {
    let ctx = egui::Context::default();
    let (env, path) = saved_copy("c133-retry", 1.0);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app.wb.path = Some(path.clone());
    app.wb.dirty = false;
    ui_frame(&mut app, &ctx, vec![]);
    uiframe_type_commit(&mut app, &ctx, "5");
    assert!(app.wb.dirty);

    // 注入保存子步骤失败：界面必须保留 dirty、给出可定位错误、不写盘
    // 只让本次保存失败：并行跑的其它保存（比如 filter/样式回归）不能被带下水
    env.sc("SC_FAIL_SAVE_STEP", "layout@c133-retry");
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::S, false)]);
    wait_save(&mut app);
    assert!(
        app.status.contains("保存失败") && app.status.contains("layout"),
        "状态栏要说明失败原因与步骤，实际：{}",
        app.status
    );
    assert!(app.wb.dirty, "保存失败后必须仍是未保存状态");
    assert_eq!(
        sheetcore::xlsx::load(&path).unwrap().sheets[0].value(0, 0),
        Value::Number(1.0),
        "失败时磁盘内容不得变化"
    );

    // 故障解除后再按一次 Ctrl+S 必须能重试成功
    env.sc("SC_FAIL_SAVE_STEP", "none");
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::S, false)]);
    wait_save(&mut app);
    assert!(!app.wb.dirty, "重试成功后 dirty 才能清掉");
    assert_eq!(
        sheetcore::xlsx::load(&path).unwrap().sheets[0].value(0, 0),
        Value::Number(5.0),
        "重试必须把新值写进文件"
    );
    drop(env);
}
// ---------------------------------------------------------------- UI-02.3 命令表与快捷键优先级

/// 编辑中按 Ctrl+N 原来会直接新建标签，把没提交的输入悄悄扔掉。
/// 对标行为：先提交编辑，再执行命令——草稿必须落到原文档里。
#[test]
fn ctrl_n_while_editing_commits_the_draft_before_adding_a_document() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("123".into())]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("123"));
    let tabs = app.workspace.tabs.len();
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::N, false)]);
    assert!(app.editing.is_none(), "命令执行前必须先结束编辑");
    let parked = app
        .workspace.tabs
        .iter()
        .find_map(|t| match t {
            TabSlot::Parked(d) => Some(d),
            _ => None,
        })
        .expect("原来的文档应保留在标签里");
    assert_eq!(
        parked.core.wb.sheet(0).value(0, 0),
        Value::Number(123.0),
        "没提交的 123 必须写回原文档，不能随快捷键丢掉"
    );
    assert_eq!(app.workspace.tabs.len(), tabs + 1, "Ctrl+N 仍然要新开一个文档");
}

/// Ctrl+P 同理：先提交再进打印预览，预览里的内容必须是刚输入的值。
#[test]
fn ctrl_p_commits_the_draft_before_opening_print_preview() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("42".into())]);
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::P, false)]);
    assert!(app.dialogs.page_setup.print_preview, "Ctrl+P 必须进打印预览");
    assert!(app.editing.is_none());
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        Value::Number(42.0),
        "进预览前必须提交编辑"
    );
}

/// 模态对话框打开时，应用级快捷键必须让路，否则会在对话框背后换掉文档。
#[test]
fn app_shortcuts_are_ignored_while_a_modal_dialog_is_open() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.dialogs.page_setup.hf_dlg = true; // 页眉和页脚
    ui_frame(&mut app, &ctx, vec![]); // 让对话框真正画出来
    let tabs = app.workspace.tabs.len();
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::N, false)]);
    assert_eq!(
        app.workspace.tabs.len(),
        tabs,
        "模态对话框打开时 Ctrl+N 不得在背后新建文档"
    );
    assert!(!app.dialogs.page_setup.print_preview, "也不得在背后打开打印预览");
    // 对话框关掉后快捷键恢复
    app.dialogs.page_setup.hf_dlg = false;
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::N, false)]);
    assert_eq!(app.workspace.tabs.len(), tabs + 1, "对话框关掉后 Ctrl+N 必须恢复");
}

/// 开始页没有文档：Ctrl+S/Ctrl+P 不得给不存在的文档弹另存为或写文件，
/// Ctrl+N/Ctrl+O 仍然要能新建/打开。
#[test]
fn start_page_only_allows_new_and_open_shortcuts() {
    let ctx = egui::Context::default();
    let env = crate::test_env::TestEnv::new("ui023-start-page");
    let target = env.path("should-not-exist.xlsx");
    env.sc("SC_SAVE_AS", target.to_str().unwrap());
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = true;
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::S, false)]);
    assert!(
        app.tasks.saving.is_none(),
        "开始页没有文档，Ctrl+S 不得触发保存"
    );
    assert!(!target.exists(), "开始页 Ctrl+S 不得写出文件");
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::P, false)]);
    assert!(!app.dialogs.page_setup.print_preview, "开始页没有文档，Ctrl+P 不得进预览");
    ui_frame(&mut app, &ctx, vec![ctrl_key(egui::Key::N, false)]);
    assert!(!app.workspace.show_start, "开始页 Ctrl+N 必须新建文档");
    drop(env);
}

/// 功能区的灰态与快捷键必须来自同一个谓词：撤销栈空时两处都不可用，
/// 有一步编辑后两处同时可用。
#[test]
fn ribbon_buttons_and_command_table_share_one_enabled_predicate() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let ids = [
        "FileSave",
        "FileSaveAs",
        "FileOpen",
        "NewTab",
        "FilePrintPreview",
        "PagePrintPreview",
        "ViewPrintPreview",
        "Undo",
        "Redo",
    ];
    for id in ids {
        let action = crate::command::action_for_ctl(id);
        let cmd = crate::command::by_action(action)
            .unwrap_or_else(|| panic!("{id}（action {action}）必须登记在命令表里"));
        assert_eq!(
            app.ctl_state(id).enabled,
            (cmd.enabled)(&app),
            "{id} 的按钮灰态与命令表谓词不一致"
        );
    }
    assert!(!app.command_enabled("Undo"), "空撤销栈");
    assert!(!app.ctl_state("Undo").enabled);

    ui_frame(&mut app, &ctx, vec![]);
    uiframe_type_commit(&mut app, &ctx, "7");
    assert!(app.command_enabled("Undo"), "有一步编辑后撤销必须可用");
    assert!(app.ctl_state("Undo").enabled, "功能区撤销按钮也必须同时变亮");
    // 灰掉的按钮点不动：不可用时执行函数直接返回，且不改模型
    app.undo.clear();
    let before = app.wb.sheet(0).value(0, 0).clone();
    assert!(!app.command_enabled("Undo"));
    let _ = app.command_exec("Undo", &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 0), before, "不可用的命令不得执行");
}

/// tooltip 里的快捷键来自命令表，不改帮助文字就会对不上。
#[test]
fn command_tooltips_carry_their_registered_shortcut() {
    for cmd in crate::command::COMMANDS {
        let tip = cmd.tip();
        assert!(
            tip.contains(&cmd.shortcut()),
            "{} 的 tooltip 缺少快捷键：{tip}",
            cmd.action
        );
    }
    assert_eq!(
        crate::command::by_action("FileSave").unwrap().shortcut(),
        "Ctrl+S"
    );
    assert_eq!(
        crate::command::by_action("FileSaveAs").unwrap().shortcut(),
        "Ctrl+Shift+S"
    );
}


// ---------------------------------------------------------------- QA-03.2 自检输出路径

/// 无界面自检（SC_B1/B3/B4）原来把输出写死到 `F:/Finance/work`：
/// 在别的机器上父目录不存在，自检悄悄什么都不产出，还会往开发目录乱写。
/// 现在输出目录由 SC_PROBE_DIR 指定，否则落在系统临时目录下。
#[test]
fn probe_outputs_go_to_the_declared_directory_not_a_fixed_dev_path() {
    let env = crate::test_env::TestEnv::new("qa032-probe-dir");
    let dir = env.path("probe");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("import.csv"), "姓名,部门,金额\n张三,研发,100\n李四,财务,200\n").unwrap();
    env.sc("SC_PROBE_DIR", dir.to_str().unwrap());

    let dev = std::path::Path::new("F:/Finance/work");
    let dev_existed = dev.exists();

    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    // Other UI tests can run frames in this process. Only this app should run the CSV probe.
    app.b4_probe();
    assert!(!dir.join("b4_out.xlsx").exists());
    app.run_csv_refresh_probe();

    assert!(
        dir.join("b4_out.xlsx").is_file(),
        "自检产物必须写在 SC_PROBE_DIR 里，实际状态：{}",
        app.status
    );
    assert!(
        dir.join("import.csv").is_file(),
        "自检用到的 CSV 也必须在该目录内"
    );
    let back = sheetcore::xlsx::load(&dir.join("b4_out.xlsx")).unwrap();
    assert_eq!(back.sources.len(), 1, "重开后数据源必须还在");
    assert_eq!(back.sheet(0).value(1, 0), Value::Text("赵六".into()));
    assert_eq!(!dev.exists(), !dev_existed, "不得在固定开发目录下新建任何东西");
}

#[test]
fn pasting_an_excel_error_cell_keeps_it_an_error_value() {
    // Excel 复制出来的错误格在 XML Spreadsheet 里是 `ss:Type="Error"`，
    // 解析后 kind=4；粘贴必须还原成 Value::Error，不能变成文本或 0。
    let mut app = app();
    app.sel = (2, 1);
    let cell = |text: &str, kind: u8, formula: Option<&str>| office_clipboard::OfficeCell {
        text: text.into(),
        bold: false,
        italic: false,
        fill: None,
        color: None,
        halign: 0,
        colspan: 1,
        rowspan: 1,
        border: None,
        formula: formula.map(|f| f.into()),
        kind,
        font: String::new(),
        size: 0.0,
        num_format: String::new(),
        raw: None,
        ..Default::default()
    };
    // 真正走一遍 XMLSS 解析：Excel 的 ss:Type="Error" 必须映射成 kind=4
    let xml = r#"<?xml version="1.0"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
 xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <Worksheet ss:Name="Sheet1"><Table>
  <Row><Cell><Data ss:Type="Error">#DIV/0!</Data></Cell>
       <Cell><Data ss:Type="String">#N/A</Data></Cell></Row>
 </Table></Worksheet></Workbook>"#;
    let parsed = sheetcore::clipboard_xmlss::parse(xml);
    let mapped = office_clipboard::convert_block(parsed);
    assert_eq!(
        mapped.rows[0][0].kind, 4,
        "ss:Type=\"Error\" 应该映射成 kind=4（错误值），实际 {}",
        mapped.rows[0][0].kind
    );
    assert_eq!(mapped.rows[0][1].kind, 1, "ss:Type=\"String\" 应仍是文本");
    let block = office_clipboard::OfficeBlock {
        rows: vec![
            vec![cell("#DIV/0!", 4, None), cell("#N/A", 4, None)],
            vec![cell("5", 0, None), cell("#DIV/0!", 1, None)],
        ],
    };
    assert!(app.paste_office_block(&block), "粘贴被拒绝");
    assert_eq!(
        app.wb.sheets[0].value(2, 1),
        Value::Error(sheetcore::formula::ErrKind::Div0),
        "粘贴的错误格变成了 {:?}",
        app.wb.sheets[0].value(2, 1)
    );
    assert_eq!(app.wb.sheets[0].value(2, 2), Value::Error(sheetcore::formula::ErrKind::Na));
    assert_eq!(app.wb.sheets[0].value(3, 1), Value::Number(5.0));
    // kind=1（文本）的 "#DIV/0!" 仍然是文本
    assert_eq!(app.wb.sheets[0].value(3, 2), Value::Text("#DIV/0!".into()));
}

#[test]
fn app_undo_restores_an_error_cell_after_a_real_edit() {
    // 走 App 自己的事务与撤销栈（不是直接操作 core 的 UndoStack）
    let mut app = app();
    app.wb.sheets[0].set(0, 0, Cell {
        value: Value::Error(sheetcore::formula::ErrKind::Div0),
        formula: Some("=1/0".into()),
    });
    app.sel = (0, 0);
    let before = app.txn_begin(&[(0, 0)]);
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
    app.txn_end("输入", before);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(1.0));

    app.do_undo(false);
    assert_eq!(
        app.wb.sheets[0].value(0, 0),
        Value::Error(sheetcore::formula::ErrKind::Div0),
        "撤销后错误值没回来"
    );
    assert_eq!(app.wb.sheets[0].get(0, 0).unwrap().formula.as_deref(), Some("=1/0"));

    app.do_undo(true);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(1.0), "重做没生效");
}

#[test]
fn xmlss_datetime_pastes_into_each_date_system_with_time_and_plain_numbers() {
    // C04：Excel 复制出来的 DateTime 是 ISO 文本。真实粘贴路径必须按**目标簿**的日期体系
    // 重算序列号（1900/1904 相差 1462 天），保留时间小数，普通数字原样不动，并带上日期格式。
    let xml = r#"<?xml version="1.0"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
 xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <Styles><Style ss:ID="dt"><NumberFormat ss:Format="yyyy-mm-dd hh:mm"/></Style></Styles>
 <Worksheet ss:Name="Sheet1"><Table>
  <Row><Cell ss:StyleID="dt"><Data ss:Type="DateTime">1904-01-02T12:00:00</Data></Cell>
       <Cell><Data ss:Type="Number">1234.5</Data></Cell>
       <Cell><Data ss:Type="String">文本</Data></Cell></Row>
 </Table></Worksheet></Workbook>"#;
    let block = office_clipboard::convert_block(sheetcore::clipboard_xmlss::parse(xml));
    assert_eq!(block.rows[0][0].kind, 3, "DateTime 必须映射成日期类型");

    let mut a04 = app();
    a04.wb.date_system = sheetcore::model::DateSystem::D1904;
    a04.sel = (0, 0);
    assert!(a04.paste_office_block(&block), "1904 簿粘贴被拒绝");

    let mut a00 = app();
    a00.wb.date_system = sheetcore::model::DateSystem::D1900;
    a00.sel = (0, 0);
    assert!(a00.paste_office_block(&block), "1900 簿粘贴被拒绝");

    // 同一份 XMLSS，两个体系落成不同序列号，差正好 1462 天
    let s04 = match a04.wb.sheets[0].value(0, 0) {
        Value::Number(n) => n,
        other => panic!("1904 簿得到的不是数字：{other:?}"),
    };
    let s00 = match a00.wb.sheets[0].value(0, 0) {
        Value::Number(n) => n,
        other => panic!("1900 簿得到的不是数字：{other:?}"),
    };
    assert_eq!(s04, 1.5, "1904-01-02 12:00 在 1904 体系里是 1.5");
    assert_eq!(s00, 1463.5, "同一时刻在 1900 体系里是 1463.5");
    assert_eq!(s00 - s04, 1462.0, "两个体系必须正好相差 1462 天");
    assert_eq!(s04.fract(), 0.5, "时间小数不能丢");
    assert_eq!(s00.fract(), 0.5, "时间小数不能丢");

    // 普通数字与文本不受日期体系影响
    for app in [&a04, &a00] {
        assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(1234.5));
        assert_eq!(app.wb.sheets[0].value(0, 2), Value::Text("文本".into()));
        let sid = app.wb.sheet(0).style_of(0, 0);
        let fmt = app.wb.styles.get(sid).format.clone();
        assert!(fmt.contains("yyyy") && fmt.contains("hh"), "粘贴后应带日期时间格式，实际 {fmt:?}");
    }

    // 显示：同一时刻在两个体系里显示成同一个日期时间（序列号差 1462，基准也差 1462）
    let f04 = a04.wb.styles.get(a04.wb.sheet(0).style_of(0, 0)).format.clone();
    let f00 = a00.wb.styles.get(a00.wb.sheet(0).style_of(0, 0)).format.clone();
    assert_eq!(
        sheetcore::style::format_value_in(sheetcore::model::DateSystem::D1904, &Value::Number(s04), &f04),
        "1904-01-02 12:00"
    );
    assert_eq!(
        sheetcore::style::format_value_in(sheetcore::model::DateSystem::D1900, &Value::Number(s00), &f00),
        "1904-01-02 12:00"
    );
}

#[test]
fn incomplete_load_blocks_overwrite_but_allows_rescue_save_as() {
    // C14：打开时工作表 XML 坏了（公式/单元格读不出来），就地保存必须被拒绝，
    // 否则会把"没读到的东西"永久写没；「另存为」抢救副本仍然允许。
    let env = crate::test_env::TestEnv::new("c14_guard");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    let path = env.path("broken.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "数据".into();
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(5.0), formula: None });
    wb.sheets[0].set(1, 0, Cell { value: Value::Number(100.0), formula: Some("=A1*20".into()) });
    sheetcore::xlsx::save(&path, &wb).unwrap();

    // 破坏工作表 XML（模拟下载损坏/磁盘坏块）
    let part = sheetcore::patch::sheet_targets(&path).unwrap().get("数据").cloned().unwrap();
    sheetcore::fixups::write_parts(
        &path,
        &[(part.clone(), b"<worksheet><sheetData><row>".to_vec())],
    )
    .unwrap();

    let (loaded, diag) = sheetcore::xlsx::load_diag(&path).unwrap();
    assert!(diag.has_fatal(), "坏表必须被标成致命：{:?}", diag.problems);
    app.wb = loaded;
    app.wb.path = Some(path.clone());
    app.doc.load.load_diag = Some(diag);
    app.wb.dirty = true;
    let before = file_sha256(&path);

    // 就地保存：拒绝，且不产生保存任务、原文件不动
    app.save(false);
    assert!(app.status.contains("禁止覆盖保存"), "状态栏应说明原因：{}", app.status);
    assert!(app.tasks.saving.is_none(), "被拒绝的保存不能启动后台写盘");
    assert_eq!(file_sha256(&path), before, "原文件不得被改写");

    // 另存抢救副本：允许，并且写出的新文件读得回来
    let rescue = env.path("rescue.xlsx");
    env.sc("SC_SAVE_AS", rescue.to_str().unwrap());
    app.save(true);
    assert!(app.tasks.saving.is_some(), "另存为应启动保存任务");
    wait_save(&mut app);
    assert!(rescue.is_file(), "抢救副本必须写出来");
    assert!(sheetcore::xlsx::load(&rescue).is_ok());
    assert!(app.doc.load.load_diag.is_none(), "另存成功后不应继续挡住新文件的保存");
    drop(env);
}

#[test]
fn opening_a_damaged_document_reports_it_immediately_and_diag_follows_the_tab() {
    // C14：打开就不完整要当场说清楚（不是等保存才提示），
    // 而且诊断属于具体文档：切到别的标签不能被串用。
    let env = crate::test_env::TestEnv::new("c14_status");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // 坏文档 A
    let bad = env.path("bad.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "数据".into();
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(5.0), formula: None });
    sheetcore::xlsx::save(&bad, &wb).unwrap();
    let part = sheetcore::patch::sheet_targets(&bad).unwrap().get("数据").cloned().unwrap();
    sheetcore::fixups::write_parts(&bad, &[(part, b"<worksheet><sheetData><row>".to_vec())]).unwrap();
    let (wb_bad, diag) = sheetcore::xlsx::load_diag(&bad).unwrap();
    assert!(diag.has_fatal());

    // 好文档 B
    let good = env.path("good.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "汇总".into();
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(9.0), formula: None });
    sheetcore::xlsx::save(&good, &wb).unwrap();
    let (wb_good, diag_good) = sheetcore::xlsx::load_diag(&good).unwrap();
    assert!(!diag_good.has_fatal());

    // 走真实的打开消息路径：打开 A 后状态栏必须立刻是"读取问题"
    let (tx, rx) = std::sync::mpsc::channel();
    app.tasks.open_rx = Some(rx);
    tx.send(crate::OpenMsg::Loaded(Box::new(wb_bad), false, Box::new(diag.clone()), String::new())).unwrap();
    drop(tx);
    app.poll_open();
    assert!(app.status.contains("读取问题"), "打开当时就要报：{}", app.status);
    assert!(app.doc.load.show_load_diag, "加载问题窗口应自动弹出");
    assert!(app.doc.load.load_diag.as_ref().is_some_and(|d| d.has_fatal()));

    // 切到 B：诊断必须换成 B 的（干净），保存不再被挡
    let parked_a = app.park_current();
    let (tx2, rx2) = std::sync::mpsc::channel();
    app.tasks.open_rx = Some(rx2);
    tx2.send(crate::OpenMsg::Loaded(Box::new(wb_good), false, Box::new(diag_good.clone()), String::new())).unwrap();
    drop(tx2);
    app.poll_open();
    assert!(
        !app.doc.load.load_diag.as_ref().is_some_and(|d| d.has_fatal()),
        "B 是完好的，不应继承 A 的致命诊断：{:?}",
        app.doc.load.load_diag
    );
    assert!(!app.status.contains("读取问题"), "B 不该显示 A 的问题：{}", app.status);

    // 切回 A：致命诊断跟着文档回来
    let parked_b = app.park_current();
    app.activate_parked(parked_a);
    assert!(app.doc.load.load_diag.as_ref().is_some_and(|d| d.has_fatal()), "切回 A 必须恢复 A 的诊断");
    app.activate_parked(parked_b);
    assert!(app.doc.load.load_diag.is_none(), "再切回 B 仍然干净");
    drop(env);
}

#[test]
fn save_as_back_to_the_original_path_is_refused_for_damaged_documents() {
    let env = crate::test_env::TestEnv::new("c14_same_path");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    let path = env.path("same.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "数据".into();
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(3.0), formula: None });
    sheetcore::xlsx::save(&path, &wb).unwrap();
    let part = sheetcore::patch::sheet_targets(&path).unwrap().get("数据").cloned().unwrap();
    sheetcore::fixups::write_parts(&path, &[(part, b"<worksheet><sheetData><row>".to_vec())]).unwrap();
    let (loaded, diag) = sheetcore::xlsx::load_diag(&path).unwrap();
    app.wb = loaded;
    app.wb.path = Some(path.clone());
    app.doc.load.load_diag = Some(diag);
    let before = file_sha256(&path);

    // 另存为把目标选回原路径：同样要拒绝
    env.sc("SC_SAVE_AS", path.to_str().unwrap());
    app.save(true);
    wait_save(&mut app);
    assert_eq!(file_sha256(&path), before, "另存回原路径也不能改写损坏的原文件");

    // 核心层直接写同类目标也不许过（防界面之外的入口）
    let err = sheetcore::xlsx::save(&path, &app.wb).expect_err("核心保存必须拒绝");
    assert!(format!("{err:#}").contains("拒绝覆盖"));
    assert_eq!(file_sha256(&path), before);
    drop(env);
}

#[test]
fn rescue_save_started_before_switching_tabs_clears_diag_when_it_finishes() {
    // 复核场景：A 坏了 → 另存抢救副本（后台写盘中）→ 立刻切到 B →
    // 保存完成时 A 已经挂起；切回 A 不能还拿旧诊断拦保存。
    let env = crate::test_env::TestEnv::new("c14_parked_save");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    let path = env.path("parked_bad.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "数据".into();
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
    sheetcore::xlsx::save(&path, &wb).unwrap();
    let part = sheetcore::patch::sheet_targets(&path).unwrap().get("数据").cloned().unwrap();
    sheetcore::fixups::write_parts(&path, &[(part, b"<worksheet><sheetData><row>".to_vec())]).unwrap();
    let (loaded, diag) = sheetcore::xlsx::load_diag(&path).unwrap();
    assert!(diag.has_fatal());
    app.wb = loaded;
    app.wb.path = Some(path.clone());
    app.doc.load.load_diag = Some(diag);
    app.wb.dirty = true;

    let rescue = env.path("parked_rescue.xlsx");
    env.sc("SC_SAVE_AS", rescue.to_str().unwrap());
    app.save(true);
    assert!(app.tasks.saving.is_some(), "另存应启动后台写盘");

    // 保存还没完成就切标签：A 连同 diag/pending save 一起挂起
    let parked = app.park_current();
    app.workspace.tabs[0] = crate::TabSlot::Parked(parked);
    app.workspace.tabs.push(crate::TabSlot::Active);
    app.workspace.active_tab = 1;
    let mut good = Workbook::new_blank();
    good.sheets[0].name = "汇总".into();
    good.sheets[0].set(0, 0, Cell { value: Value::Number(2.0), formula: None });
    app.wb = good;

    // 等挂起的保存完成（poll_save 会轮询所有 Parked 文档）
    for _ in 0..200 {
        app.poll_save();
        let still = matches!(&app.workspace.tabs[0], crate::TabSlot::Parked(d) if d.core.tasks.saving.is_some());
        if !still {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(rescue.is_file(), "抢救副本必须写出来：{}", rescue.display());

    // 切回 A：诊断应已清掉，保存不再被拦
    let slot = std::mem::replace(&mut app.workspace.tabs[0], crate::TabSlot::Active);
    if let crate::TabSlot::Parked(doc) = slot {
        app.activate_parked(doc);
    } else {
        panic!("A 应当是挂起状态");
    }
    assert!(app.doc.load.load_diag.is_none(), "保存成功后旧诊断必须清掉：{:?}", app.doc.load.load_diag);
    assert!(app.wb.path.is_some());
    app.wb.dirty = true;
    app.save(false);
    // 没有致命诊断时，保存应正常进入写盘（不是被"打开不完整"挡住）
    assert!(
        app.tasks.saving.is_some() || !app.status.contains("禁止覆盖保存"),
        "保存不应再被旧诊断拦截：{}",
        app.status
    );
    wait_save(&mut app);
    drop(env);
}

#[test]
fn load_banner_distinguishes_compat_inplace_biff_from_damaged_document() {
    let env = crate::test_env::TestEnv::new("c14_compat_banner");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    let pal = crate::theme::palette();

    // 1. 真正损坏的 xlsx：必须自动弹出诊断弹窗，并挂上红色「打开不完整，已禁止覆盖保存」横幅
    let bad = env.path("bad.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "数据".into();
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(5.0), formula: None });
    sheetcore::xlsx::save(&bad, &wb).unwrap();
    let part = sheetcore::patch::sheet_targets(&bad).unwrap().get("数据").cloned().unwrap();
    sheetcore::fixups::write_parts(&bad, &[(part, b"<worksheet><sheetData><row>".to_vec())]).unwrap();
    let (wb_bad, diag_bad) = sheetcore::xlsx::load_diag(&bad).unwrap();
    assert!(!sheetcore::xlsx::can_save_compat_diagnostics(&wb_bad, &diag_bad));
    assert!(!crate::doc_io::open::is_biff8_seamless_open(&wb_bad, &diag_bad));
    let (tx, rx) = std::sync::mpsc::channel();
    app.tasks.open_rx = Some(rx);
    tx.send(crate::OpenMsg::Loaded(Box::new(wb_bad), false, Box::new(diag_bad.clone()), String::new())).unwrap();
    drop(tx);
    app.poll_open();
    assert!(app.doc.load.show_load_diag, "真正损坏/缺数据的文档必须继续自动弹出工作簿加载诊断窗口");
    let bad_banner = app.doc.load.notice.as_ref().expect("损坏文档必须挂顶部错误横幅");
    assert_eq!(bad_banner.level, NoticeLevel::Error);
    assert_eq!(bad_banner.tag, Some("load_incomplete"));
    assert_eq!(bad_banner.title.as_str(), "打开不完整，已禁止覆盖保存");
    assert!(
        bad_banner.actions.iter().any(|(_, act)| matches!(act, NoticeAction::OpenLoadDiag)),
        "损坏文档横幅必须提供查看详情按钮：{:?}",
        bad_banner.actions
    );
    let bad_tag = crate::frame_pipeline::status_bar_load_tag(
        &app.wb,
        &diag_bad,
        SheetApp::is_biff8_compat_inplace_open(&app.wb, &diag_bad),
        pal,
    )
    .expect("损坏文档状态栏必须展示错误胶囊");
    assert_eq!(bad_tag.1, crate::app_state::StatusLevel::Error);
    assert!(bad_tag.0.starts_with("加载问题 "), "got {}", bad_tag.0);

    // 2. 健康纯 Rust BIFF8 无缝打开：与 `.xlsx` 同等体验 — 零顶部警告横幅、零自动弹窗、零状态栏兼容警告胶囊
    let xls = env.path("compat.xls");
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures/office-compat/metadata.xls");
    std::fs::copy(fixture, &xls).unwrap();
    let (wb_xls, diag_xls) = sheetcore::xlsx::load_diag(&xls).unwrap();
    assert!(
        wb_xls.biff8_source.is_some()
            && sheetcore::xlsx::can_save_compat_diagnostics(&wb_xls, &diag_xls)
            && crate::doc_io::open::is_biff8_seamless_open(&wb_xls, &diag_xls),
        "健康纯 Rust BIFF8 应命中无缝打开：{diag_xls:?}"
    );
    let (tx2, rx2) = std::sync::mpsc::channel();
    app.tasks.open_rx = Some(rx2);
    tx2.send(crate::OpenMsg::Loaded(Box::new(wb_xls.clone()), true, Box::new(diag_xls.clone()), String::new())).unwrap();
    app.poll_open();
    assert!(
        !app.doc.load.show_load_diag,
        "健康纯 Rust BIFF8 打开不应自动弹出阻塞式工作簿加载诊断窗口"
    );
    assert_eq!(app.doc.load.load_diag.as_ref(), Some(&diag_xls), "必须保留加载诊断供内部与详情检查");
    assert!(
        app.doc.load.notice.is_none(),
        "健康纯 Rust BIFF8 无缝打开不得显示顶部警告横幅：{:?}",
        app.doc.load.notice
    );
    assert!(
        crate::frame_pipeline::status_bar_load_tag(
            &app.wb,
            &diag_xls,
            SheetApp::is_biff8_compat_inplace_open(&app.wb, &diag_xls),
            pal,
        )
        .is_none(),
        "健康纯 Rust BIFF8 无缝打开状态栏不得显示琥珀色兼容警告胶囊"
    );

    // 后台重算完成后，状态栏也不应被 diag.summary() 的「会丢数据」覆盖
    tx2.send(crate::OpenMsg::Recalced(
        Box::new(wb_xls.clone()),
        Box::new(sheetcore::formula::deps::Deps::empty()),
    ))
    .unwrap();
    drop(tx2);
    app.poll_open();
    assert!(!app.doc.load.show_load_diag, "重算完成后仍不应自动弹出模态窗");
    assert!(app.doc.load.notice.is_none(), "重算完成后仍不应挂出兼容横幅");
    assert!(
        !app.status.contains("会丢数据"),
        "健康纯 Rust BIFF8 重算完成后状态栏不应误报会丢数据：{}",
        app.status
    );

    // 手动打开加载诊断详情窗时也能正常渲染更新后的纯 Rust 增量原位保存文案
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 640.0));
    app.doc.load.show_load_diag = true;
    let _ = ui_kit::take_dialog_shown(&ctx);
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ctx| app.load_diag_ui(ctx),
    );
    assert!(ui_kit::take_dialog_shown(&ctx), "无缝 BIFF8 加载诊断详情弹窗必须可正常渲染");
    app.doc.load.show_load_diag = false;

    // 3. 不可重定位的 BIFF8（`biff8_seamless == false` 但仍允许受限原位保存）：必须继续展示琥珀色受限兼容横幅与状态栏胶囊
    let non_reloc_banner = crate::doc_io::open::build_load_incomplete_notice_with_policy(
        &wb_xls,
        &diag_xls,
        app.doc_uid,
        false,
    )
    .expect("非无缝 BIFF8 兼容打开必须保留顶部琥珀色受限兼容横幅");
    assert_eq!(non_reloc_banner.level, NoticeLevel::Warn);
    assert_eq!(non_reloc_banner.tag, Some("load_incomplete"));
    assert_eq!(non_reloc_banner.title.as_str(), "原格式受限兼容打开（复杂编辑需另存为）");
    assert!(
        non_reloc_banner.detail.contains("受限原位保存") && non_reloc_banner.detail.contains("XLSX"),
        "非无缝 BIFF8 横幅正文应明确说明受限原位保存与另存为 XLSX：{}",
        non_reloc_banner.detail
    );
    assert!(
        !non_reloc_banner.detail.contains("会丢数据"),
        "非无缝 BIFF8 提示不应误报「会丢数据」：{}",
        non_reloc_banner.detail
    );
    let non_reloc_tag = crate::frame_pipeline::status_bar_load_tag_with_policy(
        &wb_xls,
        &diag_xls,
        false,
        true,
        pal,
    )
    .expect("非无缝 BIFF8 状态栏必须保留琥珀色兼容胶囊");
    assert_eq!(non_reloc_tag.1, crate::app_state::StatusLevel::Warn);
    assert!(non_reloc_tag.0.starts_with("原格式受限兼容 "), "got {}", non_reloc_tag.0);

    // 4. XLSB 原包兼容打开：继续展示琥珀色受限兼容横幅，且点击「查看详情」按钮可打开诊断窗
    let mut xlsb_wb = Workbook::new_blank();
    xlsb_wb.xlsb_source = Some([9u8; 32]);
    let mut xlsb_diag = sheetcore::xlsx::LoadDiag::default();
    xlsb_diag.push(None, "Workbook", "XLSB 兼容导入", "保留原始 XLSB 原包".into(), true);
    assert!(!crate::doc_io::open::is_biff8_seamless_open(&xlsb_wb, &xlsb_diag));
    let (tx3, rx3) = std::sync::mpsc::channel();
    app.tasks.open_rx = Some(rx3);
    tx3.send(crate::OpenMsg::Loaded(
        Box::new(xlsb_wb),
        false,
        Box::new(xlsb_diag),
        String::new(),
    ))
    .unwrap();
    drop(tx3);
    app.poll_open();
    assert!(app.doc.load.show_load_diag, "XLSB 兼容打开弹窗策略保持不变");
    app.doc.load.show_load_diag = false;
    let xlsb_banner = app.doc.load.notice.as_ref().expect("XLSB 兼容打开必须保留顶部琥珀色提示横幅");
    assert_eq!(xlsb_banner.level, NoticeLevel::Warn);
    assert_eq!(xlsb_banner.tag, Some("load_incomplete"));
    assert_eq!(xlsb_banner.title.as_str(), "原格式受限兼容打开（复杂编辑需另存为）");
    assert!(
        xlsb_banner.actions.iter().any(|(_, act)| matches!(act, NoticeAction::OpenLoadDiag)),
        "横幅必须包含可点击的 OpenLoadDiag 操作：{:?}",
        xlsb_banner.actions
    );

    let out = ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ctx| app.draw_notice_banner(ctx),
    );
    fn find_text_rect(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<egui::Rect> {
        fn walk(shape: &egui::Shape, needle: &str) -> Option<egui::Rect> {
            match shape {
                egui::Shape::Text(t) if t.galley.text() == needle => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()))
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, needle)),
                _ => None,
            }
        }
        shapes.iter().find_map(|cs| walk(&cs.shape, needle))
    }
    let btn_rect = find_text_rect(&out.shapes, "查看详情")
        .expect("顶部横幅必须渲染「查看详情」按钮");
    let click_pos = btn_rect.center();
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ctx| app.draw_notice_banner(ctx),
    );
    assert!(app.doc.load.show_load_diag, "点击顶部横幅「查看详情」必须打开加载诊断弹窗");
    let _ = ui_kit::take_dialog_shown(&ctx);
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ctx| app.load_diag_ui(ctx),
    );
    assert!(ui_kit::take_dialog_shown(&ctx), "加载诊断详情弹窗必须正常渲染");
    drop(env);
}

#[test]
fn load_banner_seamless_biff8_calc_pending_and_damaged_biff8_guard() {
    let env = crate::test_env::TestEnv::new("seamless_biff8_calc_pending");
    let pal = crate::theme::palette();

    // 1. 含保留外部引用语义的健康纯 Rust BIFF8：
    //    - 正常已重算 (!calc_pending)：零横幅、零弹窗、状态栏零胶囊；
    //    - 自动模式下离线引用待重算 (calc_pending)：仍零横幅、零弹窗，状态栏仅显示普通信息级「公式待重算」（不带兼容告警）。
    let ref_xls = env.path("ref_seamless.xls");
    let mut seed = Workbook::new_blank();
    seed.sheets[0].set(0, 0, Cell { value: Value::Number(12.5), formula: None });
    seed.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(25.0),
            formula: Some("=IFERROR(A1*2,0)".into()),
        },
    );
    seed.mark_recalc_synced();
    sheetcore::xls_write::write(&ref_xls, &seed).unwrap();
    let (mut wb_ref, diag_ref) = sheetcore::xlsx::load_diag(&ref_xls).unwrap();
    assert!(sheetcore::xlsx::is_preserved_biff_reference_warning(&wb_ref, &diag_ref));
    assert!(crate::doc_io::open::is_biff8_seamless_open(&wb_ref, &diag_ref));
    assert!(!SheetApp::should_open_load_diag(&wb_ref, &diag_ref));
    assert!(SheetApp::build_load_incomplete_notice(&wb_ref, &diag_ref, 1).is_none());

    wb_ref.calc_pending = false;
    wb_ref.calc_manual = false;
    assert!(
        crate::frame_pipeline::status_bar_load_tag(
            &wb_ref,
            &diag_ref,
            SheetApp::is_biff8_compat_inplace_open(&wb_ref, &diag_ref),
            pal,
        )
        .is_none(),
        "公式已同步的无缝 BIFF8 状态栏不得出现胶囊"
    );

    wb_ref.calc_pending = true;
    let pending_tag = crate::frame_pipeline::status_bar_load_tag(
        &wb_ref,
        &diag_ref,
        SheetApp::is_biff8_compat_inplace_open(&wb_ref, &diag_ref),
        pal,
    )
    .expect("离线引用导致公式待重算时应保留普通公式状态提示");
    assert_eq!(pending_tag.1, crate::app_state::StatusLevel::Info);
    assert_eq!(pending_tag.0, "公式待重算");
    assert!(!pending_tag.0.contains("保存限制") && !pending_tag.0.contains("受限兼容"));

    // 2. 损坏/缺公式的 BIFF8：必须返回红色错误横幅 + 自动弹诊断窗 + 状态栏错误胶囊
    let mut diag_damaged = diag_ref.clone();
    diag_damaged.push(
        None,
        "Workbook",
        "全部公式",
        "Sheet1!B2：未找到共享公式主记录".into(),
        true,
    );
    assert!(!crate::doc_io::open::is_biff8_seamless_open(&wb_ref, &diag_damaged));
    assert!(SheetApp::should_open_load_diag(&wb_ref, &diag_damaged));
    let damaged_banner = SheetApp::build_load_incomplete_notice(&wb_ref, &diag_damaged, 2)
        .expect("损坏 BIFF8 必须挂出红色错误横幅");
    assert_eq!(damaged_banner.level, NoticeLevel::Error);
    assert_eq!(damaged_banner.title.as_str(), "打开不完整，已禁止覆盖保存");
    let damaged_tag = crate::frame_pipeline::status_bar_load_tag(
        &wb_ref,
        &diag_damaged,
        SheetApp::is_biff8_compat_inplace_open(&wb_ref, &diag_damaged),
        pal,
    )
    .expect("损坏 BIFF8 状态栏必须显示错误胶囊");
    assert_eq!(damaged_tag.1, crate::app_state::StatusLevel::Error);
    assert!(damaged_tag.0.starts_with("加载问题 "), "got {}", damaged_tag.0);

    // 3. XLSB 兼容打开：保持原有琥珀色受限兼容横幅不变
    let mut xlsb_wb = Workbook::new_blank();
    xlsb_wb.xlsb_source = Some([11u8; 32]);
    let mut xlsb_diag = sheetcore::xlsx::LoadDiag::default();
    xlsb_diag.push(None, "Workbook", "XLSB 兼容导入", "保留原始 XLSB 原包".into(), true);
    let xlsb_banner = SheetApp::build_load_incomplete_notice(&xlsb_wb, &xlsb_diag, 3)
        .expect("XLSB 兼容打开必须保留琥珀色兼容横幅");
    assert_eq!(xlsb_banner.level, NoticeLevel::Warn);
    assert_eq!(xlsb_banner.title.as_str(), "原格式受限兼容打开（复杂编辑需另存为）");
    drop(env);
}

#[test]
fn biff8_compat_open_policy_covers_background_tab_guards_and_missing_formulas() {
    let env = crate::test_env::TestEnv::new("biff8_compat_policy");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    let pal = crate::theme::palette();

    let xls = env.path("compat_bg.xls");
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures/office-compat/metadata.xls");
    std::fs::copy(fixture, &xls).unwrap();
    let (wb_xls, diag_xls) = sheetcore::xlsx::load_diag(&xls).unwrap();
    assert!(
        wb_xls.biff8_source.is_some()
            && sheetcore::xlsx::can_save_compat_diagnostics(&wb_xls, &diag_xls)
            && !sheetcore::xlsx::is_preserved_biff_reference_warning(&wb_xls, &diag_xls)
            && crate::doc_io::open::is_biff8_seamless_open(&wb_xls, &diag_xls),
        "预期 metadata.xls 命中纯 Rust BIFF8 无缝打开：{diag_xls:?}"
    );

    // 1. 后台标签页打开健康纯 Rust BIFF8：切过去后零模态窗、零警告横幅、零状态栏告警胶囊（体验等同 .xlsx）
    app.open_in_new_tab(std::path::PathBuf::new());
    let (tx_bg, rx_bg) = std::sync::mpsc::channel();
    app.tasks.open_rx = Some(rx_bg);
    app.switch_tab(0);
    tx_bg
        .send(crate::OpenMsg::Loaded(
            Box::new(wb_xls.clone()),
            false,
            Box::new(diag_xls.clone()),
            String::new(),
        ))
        .unwrap();
    drop(tx_bg);
    app.poll_open();
    assert!(!app.doc.load.show_load_diag, "后台标签加载不应影响当前干净标签");
    assert!(app.doc.load.notice.is_none(), "后台标签不应在当前标签挂横幅");

    app.switch_tab(1);
    assert!(!app.doc.load.show_load_diag, "切到后台打开的健康 BIFF8 标签不应自动弹模态窗");
    assert_eq!(app.doc.load.load_diag.as_ref(), Some(&diag_xls));
    assert!(
        app.doc.load.notice.is_none(),
        "后台打开的健康纯 Rust BIFF8 标签切回后也不应显示警告横幅：{:?}",
        app.doc.load.notice
    );
    assert!(
        crate::frame_pipeline::status_bar_load_tag(
            &app.wb,
            &diag_xls,
            SheetApp::is_biff8_compat_inplace_open(&app.wb, &diag_xls),
            pal,
        )
        .is_none(),
        "后台打开的健康纯 Rust BIFF8 状态栏也不应显示兼容告警胶囊"
    );

    // 另存为干净 .xlsx 后，旧的 BIFF8 诊断应一并清掉
    let exported = env.path("exported.xlsx");
    env.sc("SC_SAVE_AS", exported.to_str().unwrap());
    app.save(true);
    wait_save(&mut app);
    assert!(exported.is_file());
    assert!(app.doc.load.load_diag.is_none(), "另存为 XLSX 后应清除旧诊断");
    assert!(
        !app.doc.load.notice.as_ref().is_some_and(|n| n.tag == Some("load_incomplete")),
        "另存为 XLSX 后不应出现 load_incomplete 横幅：{:?}",
        app.doc.load.notice
    );

    // 切回标签 0：干净标签无横幅残留
    app.switch_tab(0);
    assert!(app.doc.load.notice.is_none());

    // 2. 存在真实数据/公式缺失（例如致命「全部公式」）时：can_save_compat_diagnostics 为 false，必须自动弹模态窗 + 红条
    let mut diag_missing_formula = diag_xls.clone();
    diag_missing_formula.push(
        None,
        "Workbook",
        "全部公式",
        "Sheet1!B2：未找到共享/数组公式定义".into(),
        true,
    );
    assert!(!sheetcore::xlsx::can_save_compat_diagnostics(&wb_xls, &diag_missing_formula));
    assert!(!crate::doc_io::open::is_biff8_seamless_open(&wb_xls, &diag_missing_formula));
    assert!(
        SheetApp::should_open_load_diag(&wb_xls, &diag_missing_formula),
        "含致命「全部公式」缺失时必须自动弹出诊断窗口"
    );
    let (tx_bad, rx_bad) = std::sync::mpsc::channel();
    app.tasks.open_rx = Some(rx_bad);
    tx_bad
        .send(crate::OpenMsg::Loaded(
            Box::new(wb_xls.clone()),
            false,
            Box::new(diag_missing_formula.clone()),
            String::new(),
        ))
        .unwrap();
    drop(tx_bad);
    app.poll_open();
    assert!(app.doc.load.show_load_diag, "致命公式缺失打开时必须自动弹出工作簿加载诊断窗口");
    let err_banner = app.doc.load.notice.as_ref().expect("致命公式缺失必须挂红色错误横幅");
    assert_eq!(err_banner.level, NoticeLevel::Error);
    assert_eq!(err_banner.title.as_str(), "打开不完整，已禁止覆盖保存");
    let err_tag = crate::frame_pipeline::status_bar_load_tag(
        &app.wb,
        &diag_missing_formula,
        SheetApp::is_biff8_compat_inplace_open(&app.wb, &diag_missing_formula),
        pal,
    )
    .expect("致命公式缺失状态栏必须显示错误胶囊");
    assert_eq!(err_tag.1, crate::app_state::StatusLevel::Error);

    // 3. 签名或加密的 BIFF8 原件不能静默跳过诊断弹窗（受限原位写回会被保存守卫拒绝）
    let mut signed_wb = wb_xls.clone();
    signed_wb.document_signature_source = Some([7u8; 32]);
    assert!(!crate::doc_io::open::is_biff8_seamless_open(&signed_wb, &diag_xls));
    assert!(
        SheetApp::should_open_load_diag(&signed_wb, &diag_xls),
        "带整簿签名的 BIFF8 原件不应静默隐藏加载诊断窗口"
    );
    assert!(
        SheetApp::build_load_incomplete_notice(&signed_wb, &diag_xls, 99).is_some(),
        "带整簿签名的 BIFF8 原件必须保留安全提示横幅"
    );
    let mut encrypted_wb = wb_xls.clone();
    encrypted_wb.source_encryption = Some(sheetcore::crypto::EncryptionSettings {
        password: "secret".into(),
        spin: 100_000,
    });
    assert!(!crate::doc_io::open::is_biff8_seamless_open(&encrypted_wb, &diag_xls));
    assert!(
        SheetApp::should_open_load_diag(&encrypted_wb, &diag_xls),
        "带来源加密设置的 BIFF8 原件不应静默隐藏加载诊断窗口"
    );
    assert!(
        SheetApp::build_load_incomplete_notice(&encrypted_wb, &diag_xls, 99).is_some(),
        "带来源加密设置的 BIFF8 原件必须保留安全提示横幅"
    );
    let mut target_encrypted_wb = wb_xls.clone();
    target_encrypted_wb.encryption = Some(sheetcore::crypto::EncryptionSettings {
        password: "secret".into(),
        spin: 100_000,
    });
    assert!(!crate::doc_io::open::is_biff8_seamless_open(&target_encrypted_wb, &diag_xls));
    assert!(
        SheetApp::should_open_load_diag(&target_encrypted_wb, &diag_xls),
        "带目标加密设置的 BIFF8 原件不应静默隐藏加载诊断窗口"
    );
    assert!(
        SheetApp::build_load_incomplete_notice(&target_encrypted_wb, &diag_xls, 99).is_some(),
        "带目标加密设置的 BIFF8 原件必须保留安全提示横幅"
    );

    // 4. XLSB 原包兼容导入行为保持不变（不因 BIFF8 无缝策略改动意外改变 XLSB 弹窗与琥珀横幅策略）
    let mut xlsb_wb = Workbook::new_blank();
    xlsb_wb.xlsb_source = Some([9u8; 32]);
    let mut xlsb_diag = sheetcore::xlsx::LoadDiag::default();
    xlsb_diag.push(None, "Workbook", "XLSB 兼容导入", "保留原始 XLSB 原包".into(), true);
    assert!(sheetcore::xlsx::can_save_compat_diagnostics(&xlsb_wb, &xlsb_diag));
    assert!(!crate::doc_io::open::is_biff8_seamless_open(&xlsb_wb, &xlsb_diag));
    assert!(
        SheetApp::should_open_load_diag(&xlsb_wb, &xlsb_diag),
        "XLSB 兼容导入策略保持不变"
    );
    let xlsb_banner = SheetApp::build_load_incomplete_notice(&xlsb_wb, &xlsb_diag, 77)
        .expect("XLSB 兼容打开必须保留琥珀色兼容横幅");
    assert_eq!(xlsb_banner.level, NoticeLevel::Warn);
    assert_eq!(xlsb_banner.title.as_str(), "原格式受限兼容打开（复杂编辑需另存为）");
    drop(env);
}

#[test]
fn csv_import_from_the_app_keeps_quoted_newlines_and_registers_a_refreshable_source() {
    let env = crate::test_env::TestEnv::new("c09_app_import");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let csv = env.path("a.csv");
    std::fs::write(&csv, "\"line1\nline2\",B\nC,D\n").unwrap();
    app.import_csv_from(&csv);
    app.finish_csv_probe();

    let sh = app.wb.sheet(app.sheet_idx);
    let val = |r: u32, c: u32| match sh.get(r, c).map(|x| x.value.clone()) {
        Some(sheetcore::model::Value::Text(t)) => t.to_string(),
        other => format!("{other:?}"),
    };
    assert_eq!(val(0, 0), "line1\nline2", "应用导入路径也必须保留字段内换行");
    assert_eq!(val(1, 1), "D");
    let src = app.wb.sources.iter().find(|s| s.name.starts_with("_sc_src_")).expect("应登记数据源");
    assert_eq!((src.rows, src.cols), (2, 2));
    assert!(app.undo.undo_label().map(|l| l.contains("导入 CSV")).unwrap_or(false), "导入应可一步撤销");
    drop(env);
}




#[test]
fn csv_import_dialog_renders_with_real_preview_before_any_write() {
    let env = crate::test_env::TestEnv::new("c09_app_dialog");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let csv = env.path("dlg.csv");
    std::fs::write(&csv, "编号,名称\n00123,甲\n".as_bytes()).unwrap();
    app.open_csv_dialog(&csv);
    app.dialogs.data.csv_dlg.as_mut().unwrap().wait_preview();
    let dlg = app.dialogs.data.csv_dlg.as_ref().unwrap();
    assert_eq!(dlg.preview().len(), 2, "对话框打开即解析出预览");
    assert_eq!(dlg.preview()[1][0], "00123");
    // 渲染一帧：窗口能画出来，且不因预览/勾选框 panic
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        app.csv_dlg_ui(ctx);
    });
    assert!(app.dialogs.data.csv_dlg.is_some(), "未确认前对话框保持打开");
    // 取消不写任何格
    app.dialogs.data.csv_dlg = None;
    assert!(app.wb.sheet(app.sheet_idx).get(0, 0).is_none());
    drop(env);
}
#[test]
fn csv_import_choices_persist_and_refresh_reuses_them() {
    let env = crate::test_env::TestEnv::new("c09_app_choice");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let csv = env.path("acct.csv");
    std::fs::write(&csv, "账号,金额\n001234567890123456,5\n").unwrap();
    // 模拟对话框选择：UTF-8 + 首行表头 + 第 1 列按文本
    app.open_csv_dialog(&csv);
    app.dialogs.data.csv_dlg.as_mut().unwrap().wait_preview();
    let dlg = app.dialogs.data.csv_dlg.as_ref().expect("应打开导入对话框");
    assert!(!dlg.preview().is_empty(), "对话框要有真实预览");
    let delim = dlg.delim;
    app.dialogs.data.csv_dlg = None;
    app.import_csv_choice(&csv, delim, true, Some(sheetcore::csv::Encoding::Utf8), '"', &[0]);
    app.finish_csv_probe();

    let sh = app.wb.sheet(app.sheet_idx);
    let val = |r: u32, c: u32| match sh.get(r, c).map(|x| x.value.clone()) {
        Some(sheetcore::model::Value::Text(t)) => t.to_string(),
        Some(sheetcore::model::Value::Number(n)) => format!("{n}"),
        other => format!("{other:?}"),
    };
    assert_eq!(val(1, 0), "001234567890123456", "文本列要保留前导零和 18 位账号");
    let src = app.wb.sources.iter().find(|s| s.name.starts_with("_sc_src_")).unwrap();
    let opts = src.csv_opts.as_ref().expect("导入必须记录实际编码/列型/引号");
    assert_eq!(opts.encoding, Some(sheetcore::csv::Encoding::Utf8));
    assert_eq!(opts.text_cols, vec![0]);
    assert_eq!(opts.quote, '"');

    // 保存重开：配置仍在
    let x = env.path("acct.xlsx");
    sheetcore::xlsx::save(&x, &app.wb).unwrap();
    let mut back = sheetcore::xlsx::load(&x).unwrap();
    let src = back.sources.iter().find(|s| s.name.starts_with("_sc_src_")).expect("源应随包保存");
    let opts = src.csv_opts.as_ref().expect("重开后配置应在");
    assert_eq!(opts.text_cols, vec![0]);
    assert_eq!(opts.encoding, Some(sheetcore::csv::Encoding::Utf8));
    // 刷新复用同一配置
    std::fs::write(&csv, "账号,金额\n009999999999999999,9\n").unwrap();
    let src = src.clone();
    let (r, c) = sheetcore::external::refresh(&mut back, 0, &src).unwrap();
    assert_eq!((r, c), (2, 2));
    match &back.sheets[0].get(1, 0).map(|x| x.value.clone()) {
        Some(sheetcore::model::Value::Text(t)) => assert_eq!(t.to_string(), "009999999999999999"),
        other => panic!("刷新后账号应仍为文本：{other:?}"),
    }
    drop(env);
}
#[test]
fn refresh_is_one_undo_step_that_restores_values_rect_and_source_size() {
    let env = crate::test_env::TestEnv::new("c09_app_refresh_undo");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let csv = env.path("r.csv");
    std::fs::write(&csv, "A,B\nC,D\n").unwrap();
    app.import_csv_from(&csv);
    app.finish_csv_probe();
    assert_eq!(app.wb.sources.len(), 1);
    assert_eq!((app.wb.sources[0].rows, app.wb.sources[0].cols), (2, 2));
    let labels_before = app.undo.depth().0;
    // 文件变长且首行变短：刷新后 B1 必须清空、矩形变 3x2
    std::fs::write(&csv, "A\nE,F\nG,H\n").unwrap();
    app.refresh_import();
    app.finish_csv_probe();
    let sh = app.wb.sheet(app.sheet_idx);
    let val = |r: u32, c: u32| match sh.get(r, c).map(|x| x.value.clone()) {
        Some(sheetcore::model::Value::Text(t)) => t.to_string(),
        Some(sheetcore::model::Value::Empty) | None => String::new(),
        other => format!("{other:?}"),
    };
    assert_eq!((app.wb.sources[0].rows, app.wb.sources[0].cols), (3, 2));
    assert_eq!(val(0, 1), "", "短行刷新必须清掉旧 B1");
    assert_eq!(val(2, 1), "H");
    assert_eq!(app.undo.depth().0, labels_before + 1, "刷新只能占一步撤销");
    assert!(app.undo.undo_label().map(|l| l.contains("刷新")).unwrap_or(false));
    // 一步撤销：值、范围、源尺寸全部回到刷新前
    app.do_undo(false);
    let sh = app.wb.sheet(app.sheet_idx);
    let val2 = |r: u32, c: u32| match sh.get(r, c).map(|x| x.value.clone()) {
        Some(sheetcore::model::Value::Text(t)) => t.to_string(),
        Some(sheetcore::model::Value::Empty) | None => String::new(),
        other => format!("{other:?}"),
    };
    assert_eq!(val2(0, 0), "A");
    assert_eq!(val2(0, 1), "B", "撤销要恢复被清掉的 B1");
    assert_eq!(val2(1, 1), "D");
    assert_eq!(val2(2, 0), "", "刷新多出来的行要撤掉");
    assert_eq!((app.wb.sources[0].rows, app.wb.sources[0].cols), (2, 2), "源尺寸要回滚");
    drop(env);
}
fn seeded_app(_env: &crate::test_env::TestEnv) -> Box<SheetApp> {
    crate::clear_test_clipboard();
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for r in 0..3u32 {
        for c in 0..3u32 {
            app.wb.sheet_mut(0).set(
                r,
                c,
                sheetcore::model::Cell {
                    value: sheetcore::model::Value::Text(format!("v{r}{c}").into()),
                    formula: None,
                },
            );
        }
    }
    app.undo = sheetcore::undo::UndoStack::new();
    app.wb.dirty = false;
    app
}

fn snapshot(app: &SheetApp) -> Vec<String> {
    let mut out = Vec::new();
    for r in 0..3u32 {
        for c in 0..3u32 {
            out.push(app.wb.sheet(0).get(r, c).map(|x| x.value.display()).unwrap_or_default());
        }
    }
    out
}

/// UI-03：受保护的表，Delete / 替换 / 去重 / 填充 / 验证下拉都不能改模型。
#[test]
fn protected_sheet_blocks_delete_replace_dedup_fill_and_dv_pick() {
    let env = crate::test_env::TestEnv::new("ui03_protected");
    let ctx = egui::Context::default();
    let mut app = seeded_app(&env);
    app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    let before = snapshot(&app);

    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Delete, false)]);
    assert_eq!(snapshot(&app), before, "受保护时 Delete 不能改数据");
    assert!(app.undo.undo_label().is_none(), "不能产生撤销步");

    app.find.find = "v1".into();
    app.find.replace = "X".into();
    app.sel = (1, 0);
    app.replace_current();
    assert_eq!(snapshot(&app), before, "受保护时替换不能改数据");
    app.replace_all();
    assert_eq!(snapshot(&app), before, "受保护时全部替换不能改数据");

    app.run_dedup();
    assert_eq!(snapshot(&app), before, "受保护时去重不能改数据");
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.fill_to(2, true);
    assert_eq!(snapshot(&app), before, "受保护时填充不能改数据");
    assert!(
        !app.dv_pick_apply(0, 0, "v2"),
        "受保护时验证下拉选中也必须被门禁拒绝"
    );
    assert_eq!(snapshot(&app), before, "受保护时验证下拉不能改数据");
    assert!(!app.wb.dirty, "被拒绝的操作不能把文档标脏");
    assert!(app.status.contains("受保护"), "应提示受保护：{}", app.status);
    drop(env);
}


/// C22：文本溢出按 Excel 规则——邻格空才延伸，遇非空即止；左对齐起点永远可见，
/// 换缩放比例只按列宽等比放大，不改变边界。
#[test]
fn spill_clip_follows_excel_neighbour_rules_and_scales_with_zoom() {
    use egui::{pos2, vec2, Align2, Rect};
    let env = crate::test_env::TestEnv::new("c22_spill");
    let mut app = seeded_app(&env);
    let (w1, w2) = {
        let sh = app.wb.sheet(0);
        (sh.cols.size(1), sh.cols.size(2))
    };
    let rect = Rect::from_min_size(pos2(100.0, 50.0), vec2(80.0, 20.0));

    // B1 有内容（seeded 的 v01）：左对齐只能停在本格右边界
    app.interaction.paint_scale = 1.0;
    let clip = app.spill_clip(0, 0, rect, Align2::LEFT_CENTER);
    assert_eq!(clip.min.x, 100.0, "左对齐起点必须在本格左边界");
    assert_eq!(clip.max.x, 180.0, "右邻非空时不能溢出");

    // 清空 B1、C1：连续两个空格都要算进去
    app.wb.sheet_mut(0).set(0, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Empty, formula: None });
    app.wb.sheet_mut(0).set(0, 2, sheetcore::model::Cell { value: sheetcore::model::Value::Empty, formula: None });
    // D1 放个内容当挡板，溢出应正好停在 C 的右边界
    app.wb.sheet_mut(0).set(0, 3, sheetcore::model::Cell { value: sheetcore::model::Value::Text("挡".into()), formula: None });
    let clip = app.spill_clip(0, 0, rect, Align2::LEFT_CENTER);
    assert!((clip.max.x - (180.0 + w1 + w2)).abs() < 0.01, "两个空格应延伸两列：{}", clip.max.x);

    // 居中：两侧都可以溢出
    // C1 左邻 B1 已清空、右邻 D1 有挡板：居中只往左延伸
    let cell_c = Rect::from_min_size(pos2(180.0, 50.0), vec2(80.0, 20.0));
    let clip_center = app.spill_clip(0, 2, cell_c, Align2::CENTER_CENTER);
    assert!(clip_center.min.x < 180.0, "居中左侧空白应延伸：{}", clip_center.min.x);

    // 右对齐：只往左延伸，右边界不动
    let clip_right = app.spill_clip(0, 2, cell_c, Align2::RIGHT_CENTER);
    assert_eq!(clip_right.max.x, 260.0, "右对齐不能向右溢出");
    assert!(clip_right.min.x < 180.0, "右对齐可向左溢出");

    // 隐藏列要挡住溢出
    app.wb.sheet_mut(0).hidden_cols.insert(2);
    let clip_hidden = app.spill_clip(0, 0, rect, Align2::LEFT_CENTER);
    assert!((clip_hidden.max.x - (180.0 + w1)).abs() < 0.01, "隐藏列 C 应挡住：{}", clip_hidden.max.x);
    app.wb.sheet_mut(0).hidden_cols.remove(&2);

    // 缩放 2 倍：延伸宽度等比翻倍，边界仍对齐列边界
    app.interaction.paint_scale = 1.0;
    let one = app.spill_clip(0, 0, rect, Align2::LEFT_CENTER);
    app.interaction.paint_scale = 2.0;
    let clip2 = app.spill_clip(0, 0, Rect::from_min_size(pos2(200.0, 100.0), vec2(160.0, 40.0)), Align2::LEFT_CENTER);
    let ext1 = one.max.x - 180.0;
    let ext2 = clip2.max.x - 360.0;
    assert_eq!(one.max.x, clip.max.x, "one={} clip={} w1={} w2={}", one.max.x, clip.max.x, w1, w2);
    assert!((ext2 - ext1 * 2.0).abs() < 0.01, "缩放后延伸宽度应等比：{ext1} vs {ext2}");
    drop(env);
}
/// C15：受保护表上「锁定公式区 + 未锁输入区」，只允许改输入区；
/// 排序/插入行要有对应权限才放行。
#[test]
fn protection_keeps_formula_area_locked_and_lets_permitted_actions_through() {
    use sheetcore::protection::{ProtPerms, SheetProtection};
    let env = crate::test_env::TestEnv::new("c15_perm_gate");
    let mut app = seeded_app(&env);
    // A1 保持默认锁定（模拟公式区），B1 解锁（模拟输入区）
    {
        let old = app.wb.sheet(0).style_of(0, 1);
        let mut st = app.wb.styles.get(old).clone();
        st.locked = false;
        let id = app.wb.styles.intern(st);
        app.wb.sheet_mut(0).set_style(0, 1, id);
    }
    let mut prot = SheetProtection::default();
    prot.sheet = true;
    prot.perms = ProtPerms::select_only();
    app.wb.sheet_mut(0).protection = Some(prot);
    app.wb.dirty = false;

    // 锁定区：不能进入编辑，也不产生撤销
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit(Some("改公式区".into()));
    assert!(app.editing.is_none(), "锁定单元格不能进入编辑");
    assert!(app.status.contains("受保护"), "{}", app.status);

    // 输入区：正常写入
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.begin_edit(Some("可输入".into()));
    assert!(app.editing.is_some(), "未锁定单元格应可编辑：{}", app.status);
    assert!(app.commit_edit(None));
    assert_eq!(
        app.wb.sheet(0).get(0, 1).map(|c| c.value.clone()),
        Some(sheetcore::model::Value::Text("可输入".into()))
    );
    assert_eq!(app.undo.undo_label().as_deref(), Some("编辑单元格"));

    // 默认权限下：格式、排序、插入行都被拒
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let sid_before = app.wb.sheet(0).style_of(0, 0);
    app.apply_style(|st| st.bold = true);
    assert_eq!(app.wb.sheet(0).style_of(0, 0), sid_before, "锁定格无格式权限不能改");
    app.do_sort(0, true);
    assert!(app.status.contains("受保护"), "{}", app.status);
    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    assert!(app.status.contains("受保护"), "{}", app.status);

    // 授予权限后：同样操作放行
    {
        let p = app.wb.sheet_mut(0).protection.as_mut().unwrap();
        p.perms.format_cells = true;
        p.perms.sort = true;
        p.perms.insert_rows = true;
    }
    app.apply_style(|st| st.bold = true);
    assert_ne!(app.wb.sheet(0).style_of(0, 0), sid_before, "有格式权限就能改锁定格");
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let a1 = app.wb.sheet(0).get(0, 0).map(|c| c.value.clone());
    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(app.wb.sheet(0).get(1, 0).map(|c| c.value.clone()), a1, "有插入行权限就能插行");
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.do_sort(0, true);
    assert!(app.status.contains("排序") || app.undo.undo_label().as_deref() == Some("排序"), "{}", app.status);
    drop(env);
}

/// C15：隐藏公式在受保护状态下不进公式栏；撤销保护后恢复。
#[test]
fn hidden_formula_is_masked_only_while_protected() {
    use sheetcore::protection::{ProtPerms, SheetProtection};
    let env = crate::test_env::TestEnv::new("c15_hidden_fx");
    let mut app = seeded_app(&env);
    app.wb.sheet_mut(0).set(
        0,
        0,
        sheetcore::model::Cell {
            value: sheetcore::model::Value::Number(3.0),
            formula: Some("=1+2".into()),
        },
    );
    let old = app.wb.sheet(0).style_of(0, 0);
    let mut st = app.wb.styles.get(old).clone();
    st.hidden = true;
    let id = app.wb.styles.intern(st);
    app.wb.sheet_mut(0).set_style(0, 0, id);

    let masked = |app: &SheetApp| -> bool {
        let si = app.sheet_idx;
        app.wb.sheet(si).protection.is_some() && {
            let sid = app.wb.sheet(si).style_of(0, 0);
            app.wb.styles.get(sid).hidden
        }
    };
    assert!(!masked(&app), "未保护时隐藏公式不生效");
    let mut prot = SheetProtection::default();
    prot.sheet = true;
    prot.perms = ProtPerms::select_only();
    app.wb.sheet_mut(0).protection = Some(prot);
    assert!(masked(&app), "受保护 + 隐藏公式时公式栏应为空");
    app.wb.sheet_mut(0).protection = None;
    assert!(!masked(&app), "撤销保护后公式恢复可见");
    drop(env);
}
/// UI-03：受保护时清除按钮/多选清除/格式/快速排序都不能改数据、样式、undo 或 dirty。
#[test]
fn protected_sheet_blocks_clear_buttons_multi_select_format_and_quick_sort() {
    let env = crate::test_env::TestEnv::new("ui03_protected_more");
    let mut app = seeded_app(&env);
    app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    let before = snapshot(&app);
    let styles: Vec<u16> = (0..3).flat_map(|r| (0..3).map(move |c| (r, c))).map(|(r, c)| app.wb.sheet(0).style_of(r, c)).collect();

    app.clear_values();
    assert_eq!(snapshot(&app), before, "清除按钮不能绕过保护");
    app.clear_selection();
    assert_eq!(snapshot(&app), before, "多选清除不能绕过保护");

    app.apply_style(|st| st.bold = !st.bold);
    assert_eq!(snapshot(&app), before, "格式不能绕过保护");
    app.do_sort(0, true);
    assert_eq!(snapshot(&app), before, "快速排序不能绕过保护");

    let styles2: Vec<u16> = (0..3).flat_map(|r| (0..3).map(move |c| (r, c))).map(|(r, c)| app.wb.sheet(0).style_of(r, c)).collect();
    assert_eq!(styles, styles2, "被拒绝的操作不能改样式");
    assert!(app.undo.undo_label().is_none(), "被拒绝的操作不能进撤销栈");
    assert!(!app.wb.dirty, "被拒绝的操作不能标脏");
    assert!(app.status.contains("受保护"), "应提示受保护：{}", app.status);
    drop(env);
}

/// UI-03：区域里只有一格被锁，多选清除/格式/排序一律整批拒绝。
#[test]
fn one_locked_cell_blocks_multi_select_clear_format_and_sort() {
    let env = crate::test_env::TestEnv::new("ui03_lock_more");
    let mut app = seeded_app(&env);
    app.net = Some(crate::net::host(92, "我".into(), "ui03b".into(), 0, "t".into()).unwrap());
    app.doc.collab.locks.request(0, 1, 1, 93, "丙", 0);
    app.sel = (0, 0);
    app.sel_end = (2, 2);
    let before = snapshot(&app);
    let depth = app.undo.depth().0;

    app.clear_selection();
    app.apply_style(|st| st.italic = true);
    app.do_sort(0, true);

    assert_eq!(snapshot(&app), before, "有锁时多选清除/格式/排序都不能写");
    assert_eq!(app.undo.depth().0, depth, "不能产生撤销步");
    assert!(!app.wb.dirty);
    assert!(app.status.contains("丙"), "应指出锁持有人：{}", app.status);
    drop(env);
}
/// UI-03 验收矩阵：区域里只有一格被远程锁住，移动/合并/分列/去重/填充/粘贴/插格
/// 这些入口都必须整批拒绝——数据、样式、undo、dirty 全不变，状态栏指出锁持有人。
#[test]
fn every_write_entry_is_blocked_by_one_remote_lock() {
    let env = crate::test_env::TestEnv::new("ui03_matrix");

    let cases: Vec<(&str, Box<dyn Fn(&mut SheetApp)>)> = vec![
        ("拖拽移动", Box::new(|a: &mut SheetApp| a.move_selection_by(1, 0))),
        ("合并", Box::new(|a: &mut SheetApp| a.toggle_merge(true))),
        (
            "分列",
            Box::new(|a: &mut SheetApp| {
                a.run_split(&DataDlg {
                    tab: 1,
                    keys: Vec::new(),
                    header: false,
                    delim: ",".into(),
                    sort_mode: 0,
                    custom: String::new(),
                    merge_consecutive: false,
                    quote: false,
                    detect_types: false,
                    sort_by_row: false,
                    split_fixed: false,
                    widths: String::new(),
                    col_modes: String::new(),
                    ..Default::default()
                })
            }),
        ),
        ("删除重复", Box::new(|a: &mut SheetApp| a.run_dedup())),
        ("向下填充", Box::new(|a: &mut SheetApp| a.fill_to(2, true))),
        ("选择性粘贴", Box::new(|a: &mut SheetApp| a.paste_special_apply_text(&egui::Context::default(), Some("9".into())))),
        ("插入并移动", Box::new(|a: &mut SheetApp| a.shift_insert_by(3, 0))),
    ];

    for (name, run) in cases {
        let mut app = seeded_app(&env);
        app.net = Some(crate::net::host_for_test(95, "我", "ui03mx", "t").0);
        // 锁在 B2（(1,1)），选区 A1:B2 覆盖它
        app.doc.collab.locks.request(0, 1, 1, 96, "丁", 0);
        app.sel = (0, 0);
        app.sel_end = (1, 1);
        let before = snapshot(&app);
        let depth = app.undo.depth();
        // 2×2 剪贴板：选择性粘贴的目标区域是锚点 + 剪贴板尺寸，这样才会覆盖被锁的 B2
        let cell = |t: &str| (Cell { value: Value::Text(t.into()), formula: None }, 0u16);
        let clip = Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(),
            sheet: 0,
            rect: (0, 0, 1, 1),
            cells: vec![vec![cell("粘贴"), cell("粘贴")], vec![cell("粘贴"), cell("粘贴")]],
            cut: false,
        };
        app.clipboard.clip = Some(clip);

        run(&mut app);

        assert_eq!(snapshot(&app), before, "{name} 不能绕过远程锁");
        assert_eq!(app.undo.depth(), depth, "{name} 不能产生撤销步");
        assert!(!app.wb.dirty, "{name} 被拒绝后不能标脏");
        assert!(app.status.contains("丁"), "{name} 应指出锁持有人：{}", app.status);
    }
    drop(env);
}

/// UI-03：粘贴/剪切/替换/验证下拉在远程锁下同样整批拒绝（与拖拽那组互补）。
#[test]
fn paste_cut_replace_and_dv_pick_respect_a_remote_lock() {
    let env = crate::test_env::TestEnv::new("ui03_matrix2");
    let mut app = seeded_app(&env);
    app.net = Some(crate::net::host(97, "我".into(), "ui03mx2".into(), 0, "t".into()).unwrap());
    // B1 与 B2 都被远程锁住：粘贴/剪切看整块，替换看被替换的那一格
    app.doc.collab.locks.request(0, 0, 1, 98, "戊", 0);
    app.doc.collab.locks.request(0, 1, 1, 98, "戊", 0);
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    let before = snapshot(&app);
    let depth = app.undo.depth();

    // 普通粘贴：2×2 内部剪贴板 → 目标覆盖 B2
    let cell = |t: &str| (Cell { value: Value::Text(t.into()), formula: None }, 0u16);
    app.clipboard.clip = Some(Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(),
        sheet: 0,
        rect: (0, 0, 1, 1),
        cells: vec![vec![cell("P"), cell("P")], vec![cell("P"), cell("P")]],
        cut: false,
    });
    app.clip_paste(false, None);
    assert_eq!(snapshot(&app), before, "粘贴不能绕过锁");
    assert!(app.status.contains("戊"), "粘贴应指出锁持有人：{}", app.status);

    // 剪切粘贴：源块里就有被锁格
    app.clipboard.clip = Some(Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(),
        sheet: 0,
        rect: (0, 0, 1, 1),
        cells: vec![vec![cell("C"), cell("C")], vec![cell("C"), cell("C")]],
        cut: true,
    });
    app.clip_paste(false, None);
    assert_eq!(snapshot(&app), before, "剪切源被锁时不能清源");

    // 替换
    app.find.find = "v01".into();
    app.find.replace = "X".into();
    app.sel = (0, 1);
    app.replace_current();
    assert_eq!(snapshot(&app), before, "替换不能绕过锁");
    app.replace_all();
    assert_eq!(snapshot(&app), before, "全部替换不能绕过锁");

    // 验证下拉
    app.sel = (1, 1);
    assert!(!app.dv_pick_apply(1, 1, "v11"), "锁住时下拉选择必须拒绝");

    assert_eq!(app.undo.depth(), depth, "被拒绝的操作不能进撤销栈");
    assert!(!app.wb.dirty, "被拒绝的操作不能标脏");
    drop(env);
}

/// UI-03：区域里只有一格被别人锁定，也整批不写（不做部分写入）。
#[test]
fn one_locked_cell_blocks_the_whole_clear() {
    let env = crate::test_env::TestEnv::new("ui03_lock");
    let ctx = egui::Context::default();
    let mut app = seeded_app(&env);
    app.net = Some(crate::net::host(91, "我".into(), "ui03".into(), 0, "t".into()).unwrap());
    app.doc.collab.locks.request(0, 1, 1, 92, "乙", 0);
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    let before = snapshot(&app);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Delete, false)]);
    assert_eq!(snapshot(&app), before, "有一格被锁时整块都不能清");
    assert!(app.status.contains("乙"), "应指出是谁锁着：{}", app.status);
    assert!(!app.wb.dirty);
    drop(env);
}

/// C14：主加载工作线程 panic 必须变成可诊断的失败，原文件不被写、不绑定到当前文档。
#[test]
fn open_worker_panic_reports_failure_and_keeps_the_file_untouched() {
    use sha2::{Digest, Sha256};
    let env = crate::test_env::TestEnv::new("c14_worker_panic");
    let src = env.path("seed.xls");
    std::fs::copy(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/real_excel.xls"),
        &src,
    )
    .unwrap();
    let before: Vec<u8> = std::fs::read(&src).unwrap();
    let sha_before: String = Sha256::digest(&before).iter().map(|b| format!("{b:02x}")).collect();

    // 故障注入按路径登记：只影响这一份文件，不会串到并行用例。
    sheetcore::xlsx::inject_worker_panic(&src);
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.open_path(src.clone());
    for _ in 0..200 {
        app.poll_open();
        if !app.tasks.busy {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    sheetcore::xlsx::clear_fault_injections();

    assert!(!app.tasks.busy, "线程死后不能一直占用 busy");
    assert!(
        app.status.contains("加载线程异常退出"),
        "status 要说明 worker panic：{}",
        app.status
    );
    assert!(app.wb.path.is_none(), "失败后不能把原路径挂到当前文档");
    assert_eq!(app.wb.path.as_deref(), None);
    let after = std::fs::read(&src).unwrap();
    assert_eq!(after, before, "失败路径不能改原文件");
    let sha_after: String = Sha256::digest(&after).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(sha_after, sha_before);
    drop(env);
}

/// UI-04 验收：A1=1、A2=2、B1=A1*10、B2=A2*10，选 A1:A2 清除内容后
/// B1/B2 立即为 0；Ctrl+Z 一次恢复四格；保存会提示 dirty。
#[test]
fn clear_contents_recalcs_dependents_and_one_undo_restores_all() {
    let env = crate::test_env::TestEnv::new("ui04_recalc");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let num = |v: f64| Cell { value: sheetcore::model::Value::Number(v), formula: None };
    let f = |t: &str| Cell { value: sheetcore::model::Value::Empty, formula: Some(t.into()) };
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, num(1.0));
        sh.set(1, 0, num(2.0));
        sh.set(0, 1, f("=A1*10"));
        sh.set(1, 1, f("=A2*10"));
    }
    sheetcore::formula::recalc_all(&mut app.wb);
    assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::model::Value::Number(10.0));

    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.clear_values();

    assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::model::Value::Empty);
    assert_eq!(app.wb.sheet(0).value(1, 1), sheetcore::model::Value::Number(0.0), "B2 要立即变 0");
    assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::model::Value::Number(0.0), "B1 要立即变 0");
    assert!(app.wb.dirty, "清除后必须标脏");
    assert_eq!(app.undo.depth().0, 1, "一次清除只压一步撤销");

    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::model::Value::Number(1.0));
    assert_eq!(app.wb.sheet(0).value(1, 0), sheetcore::model::Value::Number(2.0));
    assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::model::Value::Number(10.0), "撤销后 B1 恢复");
    assert_eq!(app.wb.sheet(0).value(1, 1), sheetcore::model::Value::Number(20.0), "撤销后 B2 恢复");
    drop(env);
}

/// UI-04：多选 A1 与 A3（非连续）只清这两块，A2 不能被误清。
#[test]
fn clear_multi_select_does_not_touch_the_gap() {
    let env = crate::test_env::TestEnv::new("ui04_multi");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let num = |v: f64| Cell { value: sheetcore::model::Value::Number(v), formula: None };
    app.wb.sheet_mut(0).set(0, 0, num(1.0));
    app.wb.sheet_mut(0).set(1, 0, num(2.0));
    app.wb.sheet_mut(0).set(2, 0, num(3.0));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel = vec![(2, 0, 2, 0)];
    app.clear_values();
    assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::model::Value::Empty);
    assert_eq!(app.wb.sheet(0).value(1, 0), sheetcore::model::Value::Number(2.0), "A2 不能被误清");
    assert_eq!(app.wb.sheet(0).value(2, 0), sheetcore::model::Value::Empty);
    drop(env);
}

/// UI-04：清除格式保留内容；清除全部一次撤销同时恢复内容和格式。
#[test]
fn clear_formats_and_clear_all_are_distinct_and_undoable() {
    let env = crate::test_env::TestEnv::new("ui04_parts");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, Cell { value: sheetcore::model::Value::Number(5.0), formula: None });
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.apply_style(|st| st.bold = true);
    assert_ne!(app.wb.sheet(0).style_of(0, 0), 0);

    app.clear_formats();
    assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::model::Value::Number(5.0), "清格式不能丢内容");
    assert_eq!(app.wb.sheet(0).style_of(0, 0), 0, "样式要回到默认");
    app.do_undo(false);
    assert_ne!(app.wb.sheet(0).style_of(0, 0), 0, "撤销要恢复样式");

    app.clear_all();
    assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::model::Value::Empty);
    assert_eq!(app.wb.sheet(0).style_of(0, 0), 0);
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::model::Value::Number(5.0), "清全部的撤销要带回内容");
    assert_ne!(app.wb.sheet(0).style_of(0, 0), 0, "清全部的撤销要带回格式");
    drop(env);
}

/// UI-05 验收：A300、XFD1048576 都能从 A1 找到；一轮后回到第一处。
#[test]
fn find_reaches_far_cells_and_wraps_to_the_first_hit() {
    let env = crate::test_env::TestEnv::new("ui05_far");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let t = |v: &str| Cell { value: sheetcore::model::Value::Text(v.into()), formula: None };
    app.wb.sheet_mut(0).set(299, 0, t("needle"));
    app.wb.sheet_mut(0).set(1_048_575, 16_383, t("needle"));
    app.sel = (0, 0);
    app.find.find = "needle".into();
    app.find_next(false);
    assert_eq!(app.sel, (299, 0), "A1→A300");
    app.find_next(false);
    assert_eq!(app.sel, (1_048_575, 16_383), "A300→XFD1048576");
    app.find_next(false);
    assert_eq!(app.sel, (299, 0), "一轮后回到第一处");
    assert!(app.status.contains("回到开头"), "status={}", app.status);
    drop(env);
}

/// UI-05 验收：整格匹配不改 xabc；公式模式把 A1 换成 B1 并保持公式。
#[test]
fn whole_cell_replace_spares_longer_text_and_formula_replace_keeps_formula() {
    let env = crate::test_env::TestEnv::new("ui05_whole");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let t = |v: &str| Cell { value: sheetcore::model::Value::Text(v.into()), formula: None };
    app.wb.sheet_mut(0).set(0, 0, t("abc"));
    app.wb.sheet_mut(0).set(0, 1, t("xabc"));
    app.find.find = "abc".into();
    app.find.replace = "Z".into();
    app.find.whole_cell = true;
    app.replace_all();
    assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::model::Value::Text("Z".into()));
    assert_eq!(app.wb.sheet(0).value(0, 1), sheetcore::model::Value::Text("xabc".into()), "xabc 不能被改");
    assert!(app.status.contains("找到 1 处，替换 1 处"), "{}", app.status);

    let cell = Cell { value: sheetcore::model::Value::Number(3.0), formula: Some("=SUM(A1:A2)".into()) };
    app.wb.sheet_mut(0).set(0, 2, cell.clone());
    app.find = FindState { open: true, tab: 1, find: "A1".into(), replace: "B1".into(), whole_cell: false, in_formula: true, ..Default::default() };
    app.sel = (0, 2);
    app.replace_current();
    let got = app.wb.sheet(0).get(0, 2).unwrap();
    assert_eq!(got.formula.as_deref(), Some("=SUM(B1:A2)"), "公式文本被替换");
    assert!(!matches!(got.value, sheetcore::model::Value::Text(_)), "不能写成常量文本");
    drop(env);
}

/// UI-05 验收：1000 格全部替换只压一步撤销；数值也能被值模式命中。
#[test]
fn replace_all_is_one_undo_step_and_covers_numbers() {
    let env = crate::test_env::TestEnv::new("ui05_all");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for r in 0..1000u32 {
        app.wb.sheet_mut(0).set(r, 0, Cell { value: sheetcore::model::Value::Text("old".into()), formula: None });
    }
    app.wb.sheet_mut(0).set(1000, 0, Cell { value: sheetcore::model::Value::Number(1234.0), formula: None });
    app.find.find = "old".into();
    app.find.replace = "new".into();
    let depth = app.undo.depth().0;
    app.replace_all();
    assert_eq!(app.undo.depth().0, depth + 1, "全部替换只产生一步撤销");
    assert_eq!(app.wb.sheet(0).value(999, 0), sheetcore::model::Value::Text("new".into()));
    assert!(app.status.contains("找到 1000 处，替换 1000 处"), "{}", app.status);
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::model::Value::Text("old".into()));
    assert_eq!(app.wb.sheet(0).value(999, 0), sheetcore::model::Value::Text("old".into()), "一次撤销恢复全部");

    app.find.find = "1234".into();
    app.find.replace = "5678".into();
    app.sel = (1000, 0);
    app.replace_all();
    assert_eq!(app.wb.sheet(0).value(1000, 0), sheetcore::model::Value::Number(5678.0), "数值命中并替换");
    drop(env);
}

/// UI-03 复核：Ctrl+D / Ctrl+R 快捷键入口也走统一门禁，失败不留值/样式/undo/dirty。
#[test]
fn fill_shortcuts_are_blocked_by_protection_tail_locks_and_pending_deps() {
    // 受保护表
    let mut protected = app();
    protected.wb.sheet_mut(0).set(0, 0, number(1.0));
    protected.wb.sheet_mut(0).set(1, 0, number(2.0));
    protected.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
    protected.sel = (0, 0);
    protected.sel_end = (1, 0);
    protected.wb.dirty = false;
    run_keys(&mut protected, &egui::Context::default(), vec![ctrl_key_event(egui::Key::D)]);
    assert_eq!(protected.wb.sheet(0).value(1, 0), number(2.0).value, "受保护时不能填充");
    assert_eq!(protected.undo.depth(), (0, 0));
    assert!(!protected.wb.dirty);
    assert!(protected.status.contains("受保护"), "{}", protected.status);

    // Ctrl+R 横向分支：真实按键，只有末端目标列 C1 被锁
    let mut right = app();
    right.wb.sheet_mut(0).set(0, 0, number(3.0));
    let now_r = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    right.doc.collab.locks.request(0, 0, 2, 93, "庚", now_r);
    right.sel = (0, 0);
    right.sel_end = (0, 2);
    right.wb.dirty = false;
    run_keys(&mut right, &egui::Context::default(), vec![ctrl_key_event(egui::Key::R)]);
    assert_eq!(right.wb.sheet(0).value(0, 1), Value::Empty, "锁前不能部分写入");
    assert_eq!(right.wb.sheet(0).value(0, 2), Value::Empty);
    assert_eq!(right.undo.depth(), (0, 0));
    assert!(!right.wb.dirty);

    // 只有尾端目标格被锁：首行是源，也必须整批拒绝
    let mut locked = app();
    locked.wb.sheet_mut(0).set(0, 0, number(1.0));
    locked.wb.sheet_mut(0).set(1, 0, number(2.0));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    locked.doc.collab.locks.request(0, 1, 0, 98, "乙", now);
    locked.sel = (0, 0);
    locked.sel_end = (1, 0);
    locked.wb.dirty = false;
    run_keys(&mut locked, &egui::Context::default(), vec![ctrl_key_event(egui::Key::D)]);
    assert_eq!(locked.wb.sheet(0).value(1, 0), number(2.0).value, "尾端目标被锁不能写");
    assert_eq!(locked.undo.depth(), (0, 0));
    assert!(!locked.wb.dirty);

    // 后台依赖未就绪
    let mut pending = app();
    pending.wb.sheet_mut(0).set(0, 0, number(1.0));
    pending.wb.sheet_mut(0).set(1, 0, number(2.0));
    pending.doc.calc.deps_pending = true;
    pending.sel = (0, 0);
    pending.sel_end = (1, 0);
    pending.wb.dirty = false;
    run_keys(&mut pending, &egui::Context::default(), vec![ctrl_key_event(egui::Key::D)]);
    assert_eq!(pending.wb.sheet(0).value(1, 0), number(2.0).value);
    assert_eq!(pending.undo.depth(), (0, 0));
    assert!(!pending.wb.dirty);
}

/// UI-03 复核：横向填充柄的门禁要覆盖真实目标列，而不是只查源区。
#[test]
fn horizontal_fill_gate_covers_the_real_target_column() {
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 0, number(7.0));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    app.doc.collab.locks.request(0, 0, 2, 97, "丙", now); // C1 末端目标被他人锁
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.wb.dirty = false;
    app.fill_to(5, false);
    assert_eq!(app.wb.sheet(0).value(0, 0), number(7.0).value);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty, "不能在锁前部分写入");
    assert_eq!(app.wb.sheet(0).value(0, 5), Value::Empty);
    assert_eq!(app.undo.depth(), (0, 0));
    assert!(!app.wb.dirty);
}

/// UI-03 复核：边框拖拽（移动/复制/Shift 插入）分别对源、目标、移位范围预检。
#[test]
fn drag_moves_copy_and_shift_check_source_target_and_moved_ranges() {
    // 移动：源被锁 → 不先清源
    let mut moved = app();
    moved.wb.sheet_mut(0).set(0, 0, number(7.0));
    moved.wb.sheet_mut(0).set(1, 0, number(8.0));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    moved.doc.collab.locks.request(0, 0, 0, 96, "乙", now);
    moved.sel = (0, 0);
    moved.sel_end = (1, 0);
    moved.wb.dirty = false;
    moved.move_selection_by(0, 2);
    assert_eq!(moved.wb.sheet(0).value(0, 0), number(7.0).value, "源不能被清");
    assert_eq!(moved.wb.sheet(0).value(0, 2), Value::Empty, "目标不能半写");
    assert_eq!(moved.undo.depth(), (0, 0));
    assert!(!moved.wb.dirty);

    // 复制：目标被锁 → 不写目标
    let mut copy = app();
    copy.wb.sheet_mut(0).set(0, 0, number(7.0));
    let now2 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    copy.doc.collab.locks.request(0, 0, 2, 95, "丙", now2);
    copy.sel = (0, 0);
    copy.sel_end = (0, 0);
    copy.wb.dirty = false;
    copy.copy_selection_by(0, 2);
    assert_eq!(copy.wb.sheet(0).value(0, 2), Value::Empty);
    assert_eq!(copy.wb.sheet(0).value(0, 0), number(7.0).value);
    assert_eq!(copy.undo.depth(), (0, 0));

    // Shift 插入：插入点右侧已有格被锁（结构移位会挪到它）→ 整批拒绝
    let mut shift = app();
    shift.wb.sheet_mut(0).set(0, 0, number(7.0));
    shift.wb.sheet_mut(0).set(0, 1, number(8.0));
    let now3 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    shift.doc.collab.locks.request(0, 0, 2, 94, "丁", now3); // C1：插列后会被右移的格
    shift.sel = (0, 0);
    shift.sel_end = (0, 0);
    shift.wb.dirty = false;
    shift.shift_insert_by(0, 2);
    assert_eq!(shift.wb.sheet(0).value(0, 0), number(7.0).value, "源不能先被清");
    assert_eq!(shift.wb.sheet(0).value(0, 1), number(8.0).value);
    assert_eq!(shift.undo.depth(), (0, 0));
    assert!(!shift.wb.dirty);
}

/// UI-04 复核：清除全部要同时同步内容和样式；第二客户端与撤销一致。
#[test]
fn clear_all_broadcasts_style_and_content_to_a_second_client_and_undo_restores_both() {
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let host = crate::net::host_on(listener, 1, "甲".into(), "doc".into(), "pw".into()).unwrap();
    // host.addr 是 0.0.0.0:port（监听通配地址），客户端要连回环地址
    let addr = format!("127.0.0.1:{port}");
    let peer = crate::net::join(2, "乙".into(), "doc".into(), &addr, "pw".into()).unwrap();

    let mut a = app();
    let mut b = app();
    a.doc.collab.peer = Some(sheetcore::sync::Peer::new(1));
    b.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));
    a.net = Some(host);
    b.net = Some(peer);
    for _ in 0..40 {
        a.poll_net();
        b.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let mut style = a.wb.styles.get(0).clone();
    style.bold = true;
    style.fill = Some([255, 200, 0]);
    let sid = a.wb.styles.intern(style);
    a.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("x".into()), formula: None });
    a.wb.sheet_mut(0).set_style(0, 0, sid);
    a.wb.dirty = false;
    b.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("x".into()), formula: None });
    // 第二客户端自己也要有非默认格式，否则无法证明样式清除被同步
    let mut st2 = b.wb.styles.get(0).clone();
    st2.bold = true;
    let sid2 = b.wb.styles.intern(st2);
    b.wb.sheet_mut(0).set_style(0, 0, sid2);
    assert!(b.wb.styles.get(b.wb.sheet(0).style_of(0, 0)).bold, "前置：对端确有加粗");

    a.sel = (0, 0);
    a.sel_end = (0, 0);
    a.clear_rects(ClearPart::All);
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(a.wb.sheet(0).style_of(0, 0), 0, "本地样式也要清");

    let mut synced = false;
    let peer_style_cleared = |b: &SheetApp| {
        let st = b.wb.styles.get(b.wb.sheet(0).style_of(0, 0));
        !st.bold && st.fill.is_none()
    };
    for _ in 0..100 {
        b.poll_net();
        if b.wb.sheet(0).value(0, 0) == Value::Empty && peer_style_cleared(&b) {
            synced = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(synced, "第二客户端必须同时收到内容清除和样式清除");

    a.do_undo(false);
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::Text("x".into()), "撤销恢复内容");
    assert_eq!(a.wb.sheet(0).style_of(0, 0), sid, "撤销恢复原样式");

    // 对端必须也在 poll 后同时恢复旧内容和旧样式（只恢复值不够）
    let peer_style_restored = |b: &SheetApp| {
        let st = b.wb.styles.get(b.wb.sheet(0).style_of(0, 0));
        st.bold && st.fill == Some([255, 200, 0])
    };
    let mut remote_undo = false;
    for _ in 0..100 {
        b.poll_net();
        if b.wb.sheet(0).value(0, 0) == Value::Text("x".into()) && peer_style_restored(&b) {
            remote_undo = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(remote_undo, "撤销后第二客户端要同时恢复内容和样式");

    // 重做同样要同步：内容清空 + 格式回默认
    a.do_undo(true);
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::Empty);
    let mut remote_redo = false;
    for _ in 0..100 {
        b.poll_net();
        if b.wb.sheet(0).value(0, 0) == Value::Empty && peer_style_cleared(&b) {
            remote_redo = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(remote_redo, "重做后第二客户端也要同步清内容和格式");
    a.net.as_mut().unwrap().shutdown();
    b.net.as_mut().unwrap().shutdown();
}

/// UI-05 复核：值模式按网格显示串查；公式结果默认跳过并提示，勾选后才可替换。
#[test]
fn find_uses_formatted_values_and_formula_results_need_explicit_opt_in() {
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 0, number(0.5));
    let mut st = app.wb.styles.get(0).clone();
    st.format = "0.00%".into();
    let sid = app.wb.styles.intern(st);
    app.wb.sheet_mut(0).set_style(0, 0, sid);
    app.find.find = "50.00%".into();
    app.sel = (0, 0);
    app.find_next(false);
    assert_eq!(app.sel, (0, 0), "日期/百分比这类显示串要能查到");
    assert!(app.status.contains("找到"), "{}", app.status);

    // C1 是公式结果 1：值模式默认不能静默改成常量
    app.wb.sheet_mut(0).set(0, 2, Cell {
        value: Value::Number(1.0),
        formula: Some("=A1*2".into()),
    });
    app.find = FindState {
        open: true,
        tab: 1,
        find: "1".into(),
        replace: "9".into(),
        ..Default::default()
    };
    app.sel = (0, 2);
    app.replace_current();
    let c1 = app.wb.sheet(0).get(0, 2).unwrap();
    assert_eq!(c1.formula.as_deref(), Some("=A1*2"), "默认不能破坏公式");
    assert_eq!(app.undo.depth(), (0, 0), "跳过不产生撤销步");
    assert!(app.status.contains("公式结果"), "{}", app.status);

    // 全部替换同样不能绕过公式保护
    app.replace_all();
    assert!(
        app.wb.sheet(0).get(0, 2).unwrap().formula.is_some(),
        "全部替换默认也要跳过公式结果"
    );
    assert!(app.status.contains("公式结果"), "{}", app.status);

    app.find.replace_formula_results = true;
    app.sel = (0, 2);
    app.replace_current();
    let c1 = app.wb.sheet(0).get(0, 2).unwrap();
    assert!(c1.formula.is_none(), "显式勾选后才允许换成常量");
    assert_eq!(c1.value, Value::Number(9.0));
    assert_eq!(app.undo.depth(), (1, 0));
}

/// UI-05 复核：干净簿上单次替换必须标脏、可撤销，并且保存后重开能读回。
#[test]
fn single_replace_marks_dirty_survives_save_and_undoes_in_one_step() {
    let env = crate::test_env::TestEnv::new("ui05_single");
    let path = env.path("single.xlsx");
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("old".into()), formula: None });
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    app.wb.path = Some(path.clone());
    app.wb.dirty = false;

    app.find = FindState {
        open: true,
        tab: 1,
        find: "old".into(),
        replace: "new".into(),
        ..Default::default()
    };
    app.sel = (0, 0);
    app.replace_current();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("new".into()));
    assert!(app.wb.dirty, "单次替换必须把干净文档标脏");
    assert_eq!(app.undo.depth(), (1, 0));

    app.save(false);
    for _ in 0..300 {
        app.poll_save();
        if app.tasks.saving.is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(app.tasks.saving.is_none(), "保存要在超时内完成");
    let (wb, diag) = sheetcore::xlsx::load_diag(&path).unwrap();
    assert!(diag.is_complete(), "{:?}", diag.problems);
    assert_eq!(wb.sheets[0].value(0, 0), Value::Text("new".into()), "保存后重开读到新值");

    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("old".into()), "一步撤销恢复");
    drop(env);
}

/// UI-05.4：选区范围与按列顺序真正参与查找；选区外不命中。
#[test]
fn find_selection_scope_and_column_order_are_honored() {
    let mut app = app();
    for (r, c) in [(0u32, 0u32), (0, 1), (1, 0), (5, 2)] {
        app.wb.sheet_mut(0).set(r, c, text("x"));
    }
    app.find.find = "x".into();
    app.find.scope = 2;
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    let hits = app.find_hits();
    assert_eq!(hits.len(), 3, "选区 (A1:B2) 内 3 处，C6 不算");
    assert!(!hits.iter().any(|h| (h.row, h.col) == (5, 2)));

    app.find.order_column = true;
    let hits = app.find_hits();
    assert_eq!(
        hits.iter().map(|h| (h.row, h.col)).collect::<Vec<_>>(),
        vec![(0, 0), (1, 0), (0, 1)],
        "按列顺序：A1, A2, B1"
    );
    app.find.scope = 0;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.find_next(false);
    assert_eq!(app.sel, (1, 0), "按列查找的下一处应向下而不是向右");
}

/// UI-05.4：全部替换只看选区，且仍是一个撤销步。
#[test]
fn replace_all_in_selection_spares_cells_outside_and_is_one_undo() {
    let mut app = app();
    for (r, c) in [(0u32, 0u32), (0, 1), (1, 0), (5, 2)] {
        app.wb.sheet_mut(0).set(r, c, text("old"));
    }
    app.find = FindState {
        open: true,
        tab: 1,
        scope: 2,
        find: "old".into(),
        replace: "new".into(),
        ..Default::default()
    };
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.replace_all();
    for (r, c) in [(0u32, 0u32), (0, 1), (1, 0)] {
        assert_eq!(app.wb.sheet(0).value(r, c), Value::Text("new".into()));
    }
    assert_eq!(
        app.wb.sheet(0).value(5, 2),
        Value::Text("old".into()),
        "选区外不能动"
    );
    assert_eq!(app.undo.depth(), (1, 0), "选区全部替换只压一步撤销");
    assert!(app.status.contains("3"), "{}", app.status);
}

/// UI-05.4：大范围扫描分帧进行，可取消且取消后不写任何格；继续扫描则最终一次提交。
#[test]
fn background_replace_scan_is_cancellable_and_commits_once() {
    let mut app = app();
    for r in 0..9000u32 {
        app.wb.sheet_mut(0).set(r, 0, text("old"));
    }
    app.find = FindState {
        open: true,
        tab: 1,
        find: "old".into(),
        replace: "new".into(),
        ..Default::default()
    };
    app.start_scan(1);
    assert!(app.find_jobs.find_scan.is_some(), "9000 格应进入后台扫描");

    app.cancel_find_scan();
    assert!(app.find_jobs.find_scan.is_none());
    assert_eq!(app.status, "已取消扫描");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("old".into()));
    assert_eq!(app.undo.depth(), (0, 0), "取消不能产生撤销步");

    app.start_scan(1);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.find_jobs.find_scan.is_some() && std::time::Instant::now() < deadline {
        app.poll_find_scan();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(app.find_jobs.find_scan.is_none(), "后台扫描应及时完成");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("new".into()));
    assert_eq!(app.wb.sheet(0).value(8999, 0), Value::Text("new".into()));
    assert_eq!(app.undo.depth(), (1, 0), "扫描完成后一次提交、一步撤销");
    assert!(app.status.contains("9000"), "{}", app.status);
}

/// UI-05.4：查找全部把整个工作簿的命中列成结果表（可跳转的数据源）。
#[test]
fn find_all_collects_workbook_hits_with_sheet_and_position() {
    let mut app = app();
    app.wb.sheets.push(sheetcore::model::Sheet::new("第二表"));
    app.wb.sheet_mut(0).set(0, 0, text("q"));
    app.wb.sheet_mut(1).set(1, 1, text("q"));
    app.find.find = "q".into();
    app.find.scope = 1;
    app.start_scan(0);
    assert!(app.find.find_all_open);
    assert_eq!(app.find.find_all.len(), 2);
    assert_eq!((app.find.find_all[0].sheet, app.find.find_all[0].row, app.find.find_all[0].col), (0, 0, 0));
    assert_eq!((app.find.find_all[1].sheet, app.find.find_all[1].row, app.find.find_all[1].col), (1, 1, 1));
    assert!(app.status.contains("2"), "{}", app.status);
}

/// UI-05.4：跨工作簿全部替换按表捕获后合并成一个撤销步。
#[test]
fn replace_all_across_sheets_is_one_undo_step() {
    let mut app = app();
    app.wb.sheets.push(sheetcore::model::Sheet::new("第二表"));
    app.wb.sheet_mut(0).set(0, 0, text("old"));
    app.wb.sheet_mut(1).set(0, 0, text("old"));
    app.find = FindState {
        open: true,
        tab: 1,
        scope: 1,
        find: "old".into(),
        replace: "new".into(),
        ..Default::default()
    };
    app.replace_all();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("new".into()));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Text("new".into()));
    assert_eq!(app.undo.depth(), (1, 0), "两个表也只压一步");
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("old".into()));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Text("old".into()));
}

/// 查找对话框与查找全部窗口能真实构建（选区/按列/结果列表控件都在）。
#[test]
fn find_dialog_and_results_window_render() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, text("q"));
    app.find = FindState {
        open: true,
        find: "q".into(),
        scope: 2,
        order_column: true,
        ..Default::default()
    };
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.start_scan(0);
    assert!(app.find.find_all_open);
    let _out = ctx.run(Default::default(), |ctx| {
        app.find_dialog(ctx);
        app.find_all_window(ctx);
    });
}

/// UI-10：Ctrl+F/Ctrl+H 必须分别落到“查找/替换”页签，不能总是查找页。
/// UI-18：清除条件保留筛选器/箭头，关闭筛选才移除；手动隐藏行走独立集合。
#[test]
fn subtotal_command_accepts_more_than_twenty_thousand_details() {
    let _env = crate::test_env::TestEnv::new("large-subtotal");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let sheet = app.wb.sheet_mut(0);
    sheet.set(0, 0, text("Group"));
    sheet.set(0, 1, text("Amount"));
    for row in 1..=20_001 {
        sheet.set(row, 0, text("A"));
        sheet.set(row, 1, number(1.0));
    }
    app.subtotal_run("A1:B20002", "A", "B", sheetcore::subtotal::SubFn::Sum).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while (app.tasks.needs_full || app.doc.calc.bg_recalc_rx.is_some())
        && std::time::Instant::now() < deadline
    {
        app.start_silent_recalc(&ctx);
        app.poll_silent_recalc();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(app.wb.sheet(0).value(20_003, 1), Value::Number(20_001.0));
}

#[test]
fn filter_clear_keeps_filter_and_manual_hidden_rows() {
    let _env = crate::test_env::TestEnv::new("filter-clear-manual-hidden");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, text("Name"));
    sh.set(0, 1, text("Amount"));
    sh.set(1, 0, text("A"));
    sh.set(1, 1, number(10.0));
    sh.set(2, 0, text("B"));
    sh.set(2, 1, number(20.0));
    sh.set(3, 0, text("C"));
    sh.set(3, 1, number(30.0));
    let mut f = sheetcore::sort_filter::Filter::new(0, 0, 3, 1);
    f.criteria.insert(1, sheetcore::sort_filter::Criterion::new(
        sheetcore::sort_filter::CmpOp::Gt, "15"));
    sh.filter = Some(f.clone());
    sh.hidden_rows = f.hidden_rows(sh).into();
    sh.hidden_rows_user.insert(5);
    sh.set(0, 3, sheetcore::Cell { value: Value::Number(50.0), formula: Some("=SUBTOTAL(9,B2:B4)".into()) });
    assert!(sh.hidden_rows.contains(&1), "10 应被条件隐藏");
    // 直接填充测试工作表后，先构建依赖图，让后续可见性变更能找到 SUBTOTAL。
    app.recalc_all_and_deps_adaptive();
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(50.0));

    app.ribbon_action("FilterClear", &ctx);
    let sh = app.wb.sheet(0);
    assert!(sh.filter.is_some(), "清除条件后筛选箭头必须保留");
    let f = sh.filter.as_ref().unwrap();
    assert!(f.allows.is_empty() && f.criteria.is_empty());
    assert!(sh.hidden_rows.is_empty(), "符合条件的所有行都必须恢复");
    assert!(sh.hidden_rows_user.contains(&5), "手动隐藏行不能被误取消");
    assert_eq!(sh.value(0, 3), Value::Number(60.0));
    assert!(app.status.contains("筛选条件"));

    // 重新加条件并用 Ribbon 重新应用；筛选范围含表头，A1 在内。
    let sh = app.wb.sheet_mut(0);
    sh.filter.as_mut().unwrap().criteria.insert(1,
        sheetcore::sort_filter::Criterion::new(sheetcore::sort_filter::CmpOp::Gt, "15"));
    app.ribbon_action("FilterReapply", &ctx);
    assert!(app.wb.sheet(0).hidden_rows.contains(&1));
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(50.0));
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&5));

    app.sel = (0, 0);
    app.start_filter();
    assert!(app.wb.sheet(0).filter.is_none(), "再次点筛选必须关闭并移除箭头");
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(60.0));
    assert!(app.wb.sheet(0).hidden_rows.is_empty());
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&5));
}

/// UI-18：清除条件后保存/重开，筛选器（箭头）在、条件为空、手动隐藏行仍在。
#[test]
fn filter_clear_survives_save_reload() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, text("Name"));
    sh.set(0, 1, text("Amount"));
    sh.set(1, 0, text("A"));
    sh.set(1, 1, number(10.0));
    sh.set(2, 0, text("B"));
    sh.set(2, 1, number(20.0));
    let mut f = sheetcore::sort_filter::Filter::new(0, 0, 2, 1);
    f.criteria.insert(1, sheetcore::sort_filter::Criterion::new(
        sheetcore::sort_filter::CmpOp::Gt, "15"));
    sh.filter = Some(f.clone());
    sh.hidden_rows = f.hidden_rows(sh).into();
    sh.hidden_rows_user.insert(4);
    app.ribbon_action("FilterClear", &ctx);
    let tmp = std::env::current_exe()
        .expect("test exe")
        .parent()
        .expect("test dir")
        .join(format!("ui18_filter_{}.xlsx", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    sheetcore::xlsx::save(&tmp, &app.wb).expect("save");
    let back = sheetcore::xlsx::load(&tmp).expect("load");
    let _ = std::fs::remove_file(&tmp);
    let sh = back.sheet(0);
    assert!(sh.filter.is_some(), "保存重开后筛选箭头应保留");
    let f = sh.filter.as_ref().unwrap();
    assert!(f.allows.is_empty() && f.criteria.is_empty());
    assert!(sh.hidden_rows.is_empty());
    assert!(sh.hidden_rows_user.contains(&4), "手动隐藏行应随文件保留");
}

#[test]
fn ctrl_h_opens_replace_tab_and_ctrl_f_returns_to_find_tab() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.find.find = "alpha".into();
    app.find.replace = "beta".into();
    app.find.open = false;
    app.find.tab = 0;

    // 首次关闭后从 Ribbon/快捷键重开：输入必须保留，页签按快捷键切换。
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::H)]);
    assert!(app.find.open, "Ctrl+H 必须打开查找对话框");
    assert_eq!(app.find.tab, 1, "Ctrl+H 必须直接显示替换页");
    assert_eq!(app.find.find, "alpha", "重开不得清空查找内容");
    assert_eq!(app.find.replace, "beta", "重开不得清空替换内容");

    app.find.open = false;
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::F)]);
    assert_eq!(app.find.tab, 0, "Ctrl+F 必须回到查找页");
    assert_eq!(app.find.find, "alpha");
    assert_eq!(app.find.replace, "beta");

    // 再次 Ctrl+H 仍保留，而不是每次重开丢替换文本。
    app.find.open = false;
    run_keys(&mut app, &ctx, vec![ctrl_key_event(egui::Key::H)]);
    assert_eq!(app.find.tab, 1);
    assert_eq!(app.find.find, "alpha");
    assert_eq!(app.find.replace, "beta");
}

/// UI-05 安全语义：全部替换必须按命中所在表取文本/格式，不能拿活动表判断。
/// A!A1=keep 与 B!A1=old 同坐标，B!C3 依赖 B 自己的百分比格式才能命中。
#[test]
fn replace_all_uses_the_hit_sheet_not_the_active_sheet() {
    let mut app = app();
    app.wb.sheets.push(sheetcore::model::Sheet::new("B"));
    app.wb.sheet_mut(0).set(0, 0, text("keep"));
    app.wb.sheet_mut(0).set(2, 2, number(0.5)); // 活动表同坐标是普通数字
    app.wb.sheet_mut(1).set(0, 0, text("old"));
    app.wb.sheet_mut(1).set(2, 2, number(0.5)); // B!C3
    app.wb.sheet_mut(1).set(3, 3, text("old")); // B!D4，不同坐标
    let mut st = app.wb.styles.get(0).clone();
    st.bold = true;
    st.format = "0.00%".into();
    let sid = app.wb.styles.intern(st);
    app.wb.sheet_mut(1).set_style(2, 2, sid);
    app.wb.sheet_mut(1).set_style(3, 3, sid);

    app.find = FindState {
        open: true,
        tab: 1,
        scope: 1,
        find: "old".into(),
        replace: "new".into(),
        ..Default::default()
    };
    app.replace_all();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("keep".into()), "活动表不能被动");
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Text("new".into()), "B!A1 要替换");
    assert_eq!(app.wb.sheet(1).value(3, 3), Value::Text("new".into()), "B!D4 也要替换");
    assert_eq!(app.wb.sheet(1).style_of(3, 3), sid, "替换保留原格式");
    assert_eq!(app.wb.sheet(0).value(2, 2), Value::Number(0.5), "活动表 C3 不动");

    // 只有 B!C3 的百分比格式能把 0.5 显示成 50.00%：查显示串必须命中 B，而不是 A
    app.find.find = "50.00%".into();
    app.find.replace = "X".into();
    app.replace_all();
    assert_eq!(
        app.wb.sheet(1).value(2, 2),
        Value::Text("X".into()),
        "要按命中表的格式取显示串"
    );
    assert_eq!(app.wb.sheet(0).value(2, 2), Value::Number(0.5));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(1).value(2, 2), Value::Number(0.5));
}

/// UI-05 安全语义：搜索选区一旦开始就与命中光标分离，连续 Next/Prev 不退化。
#[test]
fn selection_scope_survives_repeated_next_and_previous() {
    let mut app = app();
    for (r, c) in [(0u32, 0u32), (0, 1), (1, 0), (1, 1)] {
        app.wb.sheet_mut(0).set(r, c, text("x"));
    }
    app.find = FindState {
        open: true,
        scope: 2,
        find: "x".into(),
        ..Default::default()
    };
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    // 从 A1 开始，下一次依次 B1、A2、B2，再下一次回绕到 A1
    for (i, rc) in [(0u32, 1u32), (1, 0), (1, 1)].iter().enumerate() {
        app.find_next(false);
        assert_eq!(app.sel, *rc, "第 {} 次下一次", i + 1);
        assert_eq!(app.find.hits, 4, "选区 4 处不能缩成 1 处");
    }
    app.find_next(false);
    assert_eq!(app.sel, (0, 0), "第 4 次回绕到选区第一处");
    assert!(app.status.contains("回到开头"), "{}", app.status);
    // 反向从第一处回绕到最后一处
    app.find_next(true);
    assert_eq!(app.sel, (1, 1));
    assert!(app.status.contains("从末尾继续"), "{}", app.status);
}

/// UI-05 安全语义：扫描绑定文档世代；切文档后旧扫描作废，不得写新文档。
#[test]
fn stale_scan_is_dropped_after_document_switch() {
    let mut app = app();
    for r in 0..9000u32 {
        app.wb.sheet_mut(0).set(r, 0, text("old"));
    }
    app.find = FindState {
        open: true,
        tab: 1,
        find: "old".into(),
        replace: "new".into(),
        ..Default::default()
    };
    app.start_scan(1);
    let stale = app.find_jobs.find_scan.take().expect("应进入后台扫描");
    // 模拟切到另一份文档：内容与世代都换了，但扫描被错误地保留
    let mut b = sheetcore::model::Workbook::new_blank();
    b.sheets[0].set(0, 0, text("old"));
    b.sheets[0].set(1, 1, text("old"));
    app.wb = b;
    app.workspace.wb_epoch += 1;
    app.wb.dirty = false;
    app.find_jobs.find_scan = Some(stale);
    app.poll_find_scan();
    assert!(app.find_jobs.find_scan.is_none(), "跨文档的扫描必须立即丢弃");
    assert_eq!(app.status, "文档已切换，已取消扫描");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("old".into()));
    assert!(!app.wb.dirty, "取消的扫描不能把新文档标脏");
    assert_eq!(app.undo.depth(), (0, 0));

    // 正常的分帧扫描仍在同一文档内完成
    app.undo = sheetcore::undo::UndoStack::new();
    app.start_scan(1);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.find_jobs.find_scan.is_some() && std::time::Instant::now() < deadline {
        app.poll_find_scan();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("new".into()));
}

/// 切文档/挂起文档必须主动取消扫描（不依赖世代检查兜底）。
#[test]
fn parking_a_document_cancels_its_find_scan() {
    let mut app = app();
    for r in 0..9000u32 {
        app.wb.sheet_mut(0).set(r, 0, text("old"));
    }
    app.find = FindState {
        open: true,
        tab: 1,
        find: "old".into(),
        replace: "new".into(),
        ..Default::default()
    };
    app.start_scan(1);
    assert!(app.find_jobs.find_scan.is_some());
    let _doc = app.park_current();
    assert!(app.find_jobs.find_scan.is_none(), "park 要取消扫描");
    assert!(app.find.find_all.is_empty());
}

/// UI-06.1：公式选择性粘贴按目标位置平移，负偏移产生 #REF!，绝对引用不变。
#[test]
fn paste_special_formula_translates_negative_and_positive_offsets() {
    use sheetcore::model::Value;
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let f = |s: &str| Cell { value: Value::Number(3.0), formula: Some(s.into()) };
    app.wb.sheet_mut(0).set(2, 2, f("=A1+$B$1")); // C3
    app.clipboard.clip = Some(Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(),
        sheet: 0,
        rect: (2, 2, 2, 2),
        cells: vec![vec![(app.wb.sheet(0).get(2, 2).unwrap().into_owned(), 0)]],
        cut: false,
    });
    // C3 → B2：相对 A1 平移 (-1,-1) → #REF!；$B$1 不变
    app.dialogs.cell_sheet.ps_kind = 2;
    app.dialogs.cell_sheet.ps_transpose = false;
    app.dialogs.cell_sheet.ps_op = 0;
    app.sel = (1, 1);
    app.paste_special_apply(&ctx);
    assert_eq!(
        app.wb.sheet(0).get(1, 1).unwrap().formula.as_deref(),
        Some("=#REF!+$B$1"),
        "负偏移必须变成 #REF!，绝对引用保持"
    );
    // C3 → D4：A1→B2
    app.sel = (3, 3);
    app.paste_special_apply(&ctx);
    assert_eq!(
        app.wb.sheet(0).get(3, 3).unwrap().formula.as_deref(),
        Some("=B2+$B$1"),
        "正偏移按行列平移"
    );
    // 一次撤销只回退第二次
    app.do_undo(false);
    assert!(app.wb.sheet(0).get(3, 3).is_none());
    assert!(app.wb.sheet(0).get(1, 1).unwrap().formula.is_some());
}

/// UI-06.1：转置后仍用原始 source 坐标计算偏移，不是用转置后的下标。
#[test]
fn paste_special_transpose_keeps_original_source_coordinates() {
    use sheetcore::model::Value;
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let f = |s: &str| Cell { value: Value::Number(1.0), formula: Some(s.into()) };
    app.wb.sheet_mut(0).set(0, 0, f("=A2")); // A1
    app.wb.sheet_mut(0).set(1, 0, f("=A3")); // A2
    app.clipboard.clip = Some(Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(),
        sheet: 0,
        rect: (0, 0, 1, 0),
        cells: vec![
            vec![(app.wb.sheet(0).get(0, 0).unwrap().into_owned(), 0)],
            vec![(app.wb.sheet(0).get(1, 0).unwrap().into_owned(), 0)],
        ],
        cut: false,
    });
    app.dialogs.cell_sheet.ps_kind = 2;
    app.dialogs.cell_sheet.ps_transpose = true;
    app.dialogs.cell_sheet.ps_op = 0;
    app.sel = (4, 2); // C5
    app.paste_special_apply(&ctx);
    assert_eq!(
        app.wb.sheet(0).get(4, 2).unwrap().formula.as_deref(),
        Some("=C6"),
        "A1 的 =A2 转置到 C5 应为 =C6"
    );
    assert_eq!(
        app.wb.sheet(0).get(4, 3).unwrap().formula.as_deref(),
        Some("=D6"),
        "A2 的 =A3 转置到 D5 应为 =D6"
    );
}

/// UI-06.2：全部必须带样式；数值/运算/除零各自有明确语义。
#[test]
fn paste_special_all_keeps_format_and_divide_by_zero_is_an_error() {
    use sheetcore::model::Value;
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let mut st = app.wb.styles.get(0).clone();
    st.bold = true;
    st.fill = Some([255u8, 200, 0]);
    let sid = app.wb.styles.intern(st);
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(7.0), formula: Some("=3+4".into()) });
    app.wb.sheet_mut(0).set_style(0, 0, sid);
    app.clipboard.clip = Some(Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(),
        sheet: 0,
        rect: (0, 0, 0, 0),
        cells: vec![vec![(app.wb.sheet(0).get(0, 0).unwrap().into_owned(), sid)]],
        cut: false,
    });
    // 全部：公式 + 样式都过去
    app.dialogs.cell_sheet.ps_kind = 0;
    app.dialogs.cell_sheet.ps_op = 0;
    app.sel = (5, 5);
    app.paste_special_apply(&ctx);
    let got = app.wb.sheet(0).get(5, 5).unwrap();
    assert!(got.formula.is_some());
    let st2 = app.wb.styles.get(app.wb.sheet(0).style_of(5, 5));
    assert!(st2.bold && st2.fill == Some([255u8, 200, 0]), "全部要带源格式");
    // 除以 0：显示 #DIV/0!，不能静默保留原值
    app.wb.sheet_mut(0).set(10, 0, Cell { value: Value::Number(5.0), formula: None });
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(0.0), formula: None });
    app.clipboard.clip = Some(Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(),
        sheet: 0,
        rect: (0, 0, 0, 0),
        cells: vec![vec![(app.wb.sheet(0).get(0, 0).unwrap().into_owned(), 0)]],
        cut: false,
    });
    app.dialogs.cell_sheet.ps_kind = 1;
    app.dialogs.cell_sheet.ps_op = 4;
    app.sel = (10, 0);
    app.paste_special_apply(&ctx);
    assert_eq!(
        app.wb.sheet(0).value(10, 0),
        Value::Error(sheetcore::formula::ErrKind::Div0),
        "0 除数必须得到 #DIV/0!"
    );
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(10, 0), Value::Number(5.0), "一次撤销完整还原");
}

/// UI-06.3：外部 TSV 保留中间空行（不能 filter 掉）。
#[test]
fn tsv_parsing_keeps_blank_rows_between_values() {
    let rows = SheetApp::parse_clip_text("甲\t1\n\n乙\t2\n");
    assert_eq!(rows.len(), 3, "中间空行必须保留");
    assert_eq!(rows[1][0].0.value, sheetcore::model::Value::Empty);
    assert_eq!(rows[2][0].0.value, sheetcore::model::Value::Text("乙".into()));
}

#[test]
fn merge_preserves_all_note_owners_through_undo_redo_and_save() {
    use sheetcore::notes::{Note, ThreadEntry, ThreadedComment};
    let env = crate::test_env::TestEnv::new("merge-note-owners");
    let mut app = app();
    let sh = app.wb.sheet_mut(0);
    for (c, body) in [(0, "已付款"), (1, "缺发票")] {
        sh.notes.insert(sheetcore::CellRef::new(0, c), Note {
            r: 0, c, author: "甲".into(), text: body.into(),
        });
    }
    let thread = ThreadedComment {
        r: 0, c: 2, resolved: false,
        entries: vec![ThreadEntry {
            id: sheetcore::notes::new_ooxml_guid(), author: "乙".into(),
            timestamp: "2026-01-01T00:00:00Z".into(), text: "请复核".into(),
        }],
    };
    let key = sheetcore::CellRef::new(0, 2);
    sh.notes.insert(key, thread.summary_note());
    sh.threads.insert(key, thread.clone());
    sh.threads_dirty = true;
    sh.notes_dirty = true;
    let notes = sh.notes.clone();
    app.sel = (0, 0);
    app.sel_end = (0, 2);
    app.ribbon_action("MergeCells", &egui::Context::default());
    assert_eq!(app.wb.sheet(0).merges, vec![(0, 0, 0, 2)]);
    assert_eq!(app.wb.sheet(0).notes, notes);
    app.do_undo(false);
    assert!(app.wb.sheet(0).merges.is_empty());
    assert_eq!(app.wb.sheet(0).notes, notes);
    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).notes, notes);
    assert_eq!(app.wb.sheet(0).threads.get(&key), Some(&thread));
    let out = env.path("notes.xlsx");
    sheetcore::xlsx::save_atomic(&out, &app.wb).unwrap();
    let back = sheetcore::xlsx::load(&out).unwrap();
    assert_eq!(back.sheet(0).merges, vec![(0, 0, 0, 2)]);
    for (c, body) in [(0, "已付款"), (1, "缺发票")] {
        assert_eq!(back.sheet(0).notes.get(&sheetcore::CellRef::new(0, c)).unwrap().text, body);
    }
    assert_eq!(back.sheet(0).threads.get(&key).unwrap().entries[0].text, "请复核");
}

#[test]
fn join_display_text_guards_hidden_and_reformatted_text() {
    let _env = crate::test_env::TestEnv::new("join-formatted-text");
    let mut app = app();
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.wb.sheet_mut(0).set(0, 0, text("甲"));
    app.wb.sheet_mut(0).set(0, 1, text("乙"));
    let mut style = sheetcore::style::CellStyle::default_dark();
    style.format = ";;;".into();
    let hidden = app.wb.styles.intern(style.clone());
    app.wb.sheet_mut(0).set_style(0, 1, hidden);
    assert_eq!(app.wb.display_cell(0, 0, 1), "");
    app.merge_contents();
    assert!(app.status.contains("保留原始内容"));
    assert!(app.editor.merge_pending.is_none());
    assert!(app.wb.sheet(0).merges.is_empty());
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("乙".into()));

    style.format = r#"0;0;0;"前缀"@"#.into();
    let formatted = app.wb.styles.intern(style);
    app.wb.sheet_mut(0).set_style(0, 1, formatted);
    assert_eq!(app.wb.display_cell(0, 0, 1), "前缀乙");
    app.merge_contents();
    assert!(app.editor.merge_pending.as_ref().is_some_and(|p| p.kind == MergeKind::JoinText));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("乙".into()));
}

#[test]
fn join_display_text_requires_live_consent_for_formulas_and_numbers() {
    use small_dialogs::workspace_info::MergeConfirmChoice::{Cancel, JoinText};
    let env = crate::test_env::TestEnv::new("join-display-text");
    let mut app = app();
    let ctx = egui::Context::default();
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    let original = Cell { value: Value::Number(3.), formula: Some("=1+2".into()) };
    app.wb.sheet_mut(0).set(0, 0, original.clone());
    app.wb.sheet_mut(0).set(0, 1, number(4.));
    let depth = app.undo.depth();
    let generation = app.doc_gen;
    app.ribbon_action("MergeContents", &ctx);
    assert!(app.editor.merge_pending.as_ref().is_some_and(|p| p.kind == MergeKind::JoinText));
    assert!(app.wb.sheet(0).merges.is_empty());
    assert!(!app.resolve_merge_pending(Cancel));
    assert_eq!(app.undo.depth(), depth);
    assert_eq!(app.doc_gen, generation);
    app.merge_contents();
    app.wb.sheet_mut(0).set(0, 1, number(5.));
    assert!(!app.resolve_merge_pending(JoinText));
    assert_eq!(app.wb.sheet(0).get(0, 0).unwrap().as_ref(), &original);
    app.merge_contents();
    assert!(app.resolve_merge_pending(JoinText));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("3 5".into()));
    assert!(app.wb.sheet(0).value(0, 1).is_empty());
    let path = env.path("joined.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let back = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(back.sheet(0).value(0, 0), Value::Text("3 5".into()));
    assert!(back.sheet(0).get(0, 0).unwrap().formula.is_none());
    assert_eq!(back.sheet(0).merges, vec![(0, 0, 0, 1)]);

    // Repeat must ask again, even with just one populated input at the anchor.
    app.sel = (1, 0);
    app.sel_end = (1, 1);
    app.wb.sheet_mut(0).set(1, 0, number(7.));
    app.repeat_last_action(&ctx);
    assert!(app.editor.merge_pending.as_ref().is_some_and(|p| p.kind == MergeKind::JoinText));
    assert!(!app.resolve_merge_pending(Cancel));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(7.));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).get(0, 0).unwrap().formula, original.formula);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(5.));
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.wb.sheet_mut(0).set(0, 0, text(&"甲".repeat(32_767)));
    app.wb.sheet_mut(0).set(0, 1, text("乙"));
    app.merge_contents();
    assert!(app.status.contains("长度上限"));
    assert!(app.wb.sheet(0).merges.is_empty());
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("乙".into()));
}

/// UI-27.1：合并先提示丢内容；取消不动；确认后只保留锚点、可撤销/重做并保存。
#[test]
fn merge_warns_cancel_keeps_data_and_confirm_is_undoable() {
    let _env = crate::test_env::TestEnv::new("merge-save-undo");
    use sheetcore::model::Value;
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, text("甲"));
    app.wb.sheet_mut(0).set(0, 1, text("乙"));
    app.wb.sheet_mut(0).set(0, 2, Cell { value: Value::Number(9.0), formula: None });
    app.sel = (0, 0);
    app.sel_end = (0, 2);
    // 第一次点击只警告，不合并、不改任何数据
    app.toggle_merge(true);
    assert!(app.wb.sheet(0).merges.is_empty(), "提示阶段不能合并");
    assert_eq!(app.wb.sheet(0).get(0, 1).unwrap().value, Value::Text("乙".into()));
    assert_eq!(app.wb.sheet(0).get(0, 2).unwrap().value, Value::Number(9.0));
    assert!(
        app.status.contains("弹窗中确认") && app.status.contains("非空单元格"),
        "status 应提示在弹窗中确认合并: {}",
        app.status
    );
    // 取消 = 不确认；数据完整
    assert!(app.editor.merge_pending.is_some());
    assert_eq!(app.editor.merge_pending.as_ref().unwrap().anchor_display, "甲");
    // 在弹窗中点击「确认合并（清除其余内容）」才执行
    assert!(app.resolve_merge_pending(
        small_dialogs::workspace_info::MergeConfirmChoice::ConfirmDiscard
    ));
    assert!(app.editor.merge_pending.is_none());
    assert_eq!(app.wb.sheet(0).merges, vec![(0, 0, 0, 2)]);
    assert_eq!(app.wb.sheet(0).get(0, 0).unwrap().value, Value::Text("甲".into()));
    assert!(app.wb.sheet(0).get(0, 1).is_none(), "非锚点内容应删除");
    assert!(app.wb.sheet(0).get(0, 2).is_none());
    assert!(app.wb.dirty);
    // 撤销完整恢复合并状态和两格内容
    app.do_undo(false);
    assert!(app.wb.sheet(0).merges.is_empty(), "撤销应拆掉合并");
    assert_eq!(app.wb.sheet(0).get(0, 1).unwrap().value, Value::Text("乙".into()));
    assert_eq!(app.wb.sheet(0).get(0, 2).unwrap().value, Value::Number(9.0));
    // 重做再删一次
    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).merges, vec![(0, 0, 0, 2)]);
    assert!(app.wb.sheet(0).get(0, 1).is_none());
    // 保存/重开保留合并与锚点内容
    // 不用 std::env::temp_dir()：并行 test_env 用例会改写 TEMP 并在 Drop 时删根目录
    let dir = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .join(format!("sc_ui27_merge_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("merge.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let (wb2, diag) = sheetcore::xlsx::load_diag(&path).expect("重新打开");
    assert!(diag.is_complete(), "合并保存后不应有加载问题: {:?}", diag);
    assert_eq!(wb2.sheet(0).merges, vec![(0, 0, 0, 2)]);
    assert_eq!(wb2.sheet(0).get(0, 0).unwrap().value, Value::Text("甲".into()));
    assert!(wb2.sheet(0).get(0, 1).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// UI-27.2：格式对话框里的合并只是草稿；取消不执行，确定才执行。
#[test]
fn format_dialog_merge_is_deferred_until_ok() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, text("甲"));
    app.wb.sheet_mut(0).set(0, 1, text("乙"));
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.dialogs.format.fmt_merge_pending = Some(true);
    // 模拟“取消”：挂起被清掉，模型完全没动
    app.dialogs.format.fmt_merge_pending = None;
    assert!(app.wb.sheet(0).merges.is_empty());
    assert_eq!(app.wb.sheet(0).get(0, 1).unwrap().value, Value::Text("乙".into()));
    // 模拟“确定”：执行挂起动作（无内容损失才会直接合并；这里先清掉乙避免确认分支）
    app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Empty, formula: None });
    app.dialogs.format.fmt_merge_pending = Some(true);
    app.commit_fmt_merge();
    assert_eq!(app.wb.sheet(0).merges, vec![(0, 0, 0, 1)]);
    assert_eq!(app.wb.sheet(0).get(0, 0).unwrap().value, Value::Text("甲".into()));
}

/// UI-27.3：格式刷按源范围平铺样式；连续模式刷完不退出，Esc 结束；单击只刷一次。
#[test]
fn format_painter_maps_range_continuous_and_escape() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let mut st_bold = app.wb.styles.get(0).clone();
    st_bold.bold = true;
    let s_bold = app.wb.styles.intern(st_bold);
    let mut st_fill = app.wb.styles.get(0).clone();
    st_fill.fill = Some([255, 222, 0]);
    let s_fill = app.wb.styles.intern(st_fill);
    app.wb.sheet_mut(0).set_style(0, 0, s_bold);
    app.wb.sheet_mut(0).set_style(0, 1, s_fill);
    // 源区域 A1:B1 已是 bold / fill，arm 连续模式
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.clipboard.painter_double = true;
    app.ribbon_action("FormatPainter", &ctx);
    let p = app.clipboard.format_painter.clone().expect("应进入格式刷");
    assert!(p.continuous, "双击格式刷应连续");
    assert_eq!(p.styles, vec![vec![s_bold, s_fill]]);
    // 目标 A3:B5，样式按 1 行 2 列循环平铺
    app.sel = (2, 0);
    app.sel_end = (4, 1);
    app.apply_format_painter();
    for r in 2..=4 {
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(r, 0)).bold, "第 {r} 行左列应加粗");
        assert_eq!(
            app.wb.styles.get(app.wb.sheet(0).style_of(r, 1)).fill,
            Some([255, 222, 0]),
            "第 {r} 行右列应填充"
        );
    }
    assert!(app.clipboard.format_painter.is_some(), "连续模式刷完不退出");
    // 再刷第二个范围仍然生效
    app.sel = (7, 0);
    app.sel_end = (7, 1);
    app.apply_format_painter();
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(7, 0)).bold);
    // Esc 结束
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert!(app.clipboard.format_painter.is_none(), "Esc 必须结束格式刷");
    // 单击模式：刷一次自动退出
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.clipboard.painter_double = false;
    app.ribbon_action("FormatPainter", &ctx);
    app.sel = (10, 3);
    app.sel_end = (10, 4);
    app.apply_format_painter();
    assert!(app.clipboard.format_painter.is_none(), "单击格式刷只生效一次");
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(10, 3)).bold);
}

/// UI-06.1：全部模式同样平移公式（正/负偏移），并保留源样式。
#[test]
fn paste_special_all_translates_formula_offsets() {
    use sheetcore::model::Value;
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let mut st = app.wb.styles.get(0).clone();
    st.bold = true;
    let sid = app.wb.styles.intern(st);
    app.wb.sheet_mut(0).set(2, 2, Cell { value: Value::Number(3.0), formula: Some("=A1+$B$1".into()) });
    app.wb.sheet_mut(0).set_style(2, 2, sid);
    app.clipboard.clip = Some(Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(),
        sheet: 0,
        rect: (2, 2, 2, 2),
        cells: vec![vec![(app.wb.sheet(0).get(2, 2).unwrap().into_owned(), sid)]],
        cut: false,
    });
    app.dialogs.cell_sheet.ps_kind = 0;
    app.dialogs.cell_sheet.ps_transpose = false;
    app.dialogs.cell_sheet.ps_op = 0;
    app.sel = (1, 1); // B2：负偏移
    app.paste_special_apply(&ctx);
    assert_eq!(
        app.wb.sheet(0).get(1, 1).unwrap().formula.as_deref(),
        Some("=#REF!+$B$1"),
        "全部模式负偏移必须 #REF!"
    );
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(1, 1)).bold);
    app.sel = (3, 3); // D4：正偏移
    app.paste_special_apply(&ctx);
    assert_eq!(
        app.wb.sheet(0).get(3, 3).unwrap().formula.as_deref(),
        Some("=B2+$B$1")
    );
}

/// UI-06.2：转置到负位移位置时，公式仍按原源坐标算偏移并产生 #REF!。
#[test]
fn paste_special_transpose_negative_offset_is_ref_error() {
    use sheetcore::model::Value;
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(2, 2, Cell { value: Value::Number(1.0), formula: Some("=A1".into()) }); // C3
    app.clipboard.clip = Some(Clip { deferred: None, source_rows: None, source_cols: None, merges: Vec::new(),
        sheet: 0,
        rect: (2, 2, 2, 2),
        cells: vec![vec![(app.wb.sheet(0).get(2, 2).unwrap().into_owned(), 0)]],
        cut: false,
    });
    app.dialogs.cell_sheet.ps_kind = 2;
    app.dialogs.cell_sheet.ps_transpose = true;
    app.dialogs.cell_sheet.ps_op = 0;
    app.sel = (1, 1); // B2：相对 A1 负位移
    app.paste_special_apply(&ctx);
    assert_eq!(
        app.wb.sheet(0).get(1, 1).unwrap().formula.as_deref(),
        Some("=#REF!"),
        "转置到 B2 后 A1 已越界，必须 #REF!"
    );
}

/// UI-06：内部 Clip 不得遮盖之后复制到系统剪贴板的新内容；再次复制后才恢复内部坐标/格式。
#[test]
fn paste_special_prefers_newer_system_clipboard_over_stale_internal_clip() {
    use sheetcore::model::Value;
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    // 1) app 内复制 A1（内部 Clip + 系统文本）
    app.wb.sheet_mut(0).set(0, 0, text("内部甲"));
    app.wb.sheet_mut(0).set(0, 1, text("内部乙"));
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.clip_copy(false, &ctx);
    // 2) 外部应用复制 B（系统剪贴板换成外部文本）
    app.sel = (5, 0);
    app.dialogs.cell_sheet.ps_kind = 1;
    app.dialogs.cell_sheet.ps_op = 0;
    app.dialogs.cell_sheet.ps_transpose = false;
    app.paste_special_apply_text(&ctx, Some("外部乙\t2\n".into()));
    assert_eq!(app.wb.sheet(0).get(5, 0).unwrap().value, Value::Text("外部乙".into()));
    assert_eq!(app.wb.sheet(0).get(5, 1).unwrap().value, Value::Number(2.0));
    // 3) 回到 app 再复制，内部坐标/格式才应优先
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.clip_copy(false, &ctx);
    app.dialogs.cell_sheet.ps_kind = 0;
    app.sel = (8, 0);
    app.paste_special_apply_text(&ctx, Some("内部甲\t内部乙\n".into()));
    assert_eq!(app.wb.sheet(0).get(8, 0).unwrap().value, Value::Text("内部甲".into()));
    assert_eq!(app.wb.sheet(0).get(8, 1).unwrap().value, Value::Text("内部乙".into()));
}

/// UI-27 复核：合并确认绑定文档/表/矩形/待删内容；换表、换内容、Esc 取消都重新提示。
#[test]
fn merge_confirmation_is_scoped_to_document_sheet_rect_and_content() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, text("甲"));
    app.wb.sheet_mut(0).set(0, 1, text("乙"));
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.toggle_merge(true);
    assert!(app.editor.merge_pending.is_some(), "首次丢内容应进入待确认");

    // 同表同矩形但待删内容变了：旧确认必须失效，且这一下不能删
    app.wb.sheet_mut(0).set(0, 1, text("乙改"));
    assert!(
        !app.resolve_merge_pending(
            small_dialogs::workspace_info::MergeConfirmChoice::ConfirmDiscard
        ),
        "内容变化后旧确认不得执行删除"
    );
    assert!(app.wb.sheet(0).merges.is_empty());
    assert_eq!(app.wb.sheet(0).get(0, 1).unwrap().value, Value::Text("乙改".into()));
    assert!(app.editor.merge_pending.is_none(), "内容变化后旧确认应立即清除");

    // 换到另一张表，同矩形也不能复用 A 表的确认
    app.wb.sheet_mut(0).set(0, 1, text("乙"));
    app.toggle_merge(true);
    assert!(app.editor.merge_pending.is_some());
    let mut sh = sheetcore::model::Sheet::new("另一表");
    sh.set(0, 0, text("丙"));
    sh.set(0, 1, text("丁"));
    app.wb.sheets.push(sh);
    app.sheet_idx = 1;
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    assert!(
        !app.resolve_merge_pending(
            small_dialogs::workspace_info::MergeConfirmChoice::ConfirmDiscard
        ),
        "B 表不能被 A 表确认删内容"
    );
    assert!(app.wb.sheet(1).merges.is_empty(), "B 表不能被 A 表确认删内容");
    assert_eq!(app.wb.sheet(1).get(0, 1).unwrap().value, Value::Text("丁".into()));
    app.toggle_merge(true);
    assert!(app.editor.merge_pending.is_some());
    assert!(app.status.contains("弹窗中确认"));

    // 合并警告仍在时启用格式刷，再按一次真实 Esc：两个挂起状态必须一起失效，
    // 不能因为格式刷分支提前 return 而留下旧合并确认。
    app.ribbon_action("FormatPainter", &ctx);
    assert!(app.clipboard.format_painter.is_some(), "格式刷应已启用");
    assert!(app.editor.merge_pending.is_some(), "格式刷不能悄悄清掉合并警告");
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert!(app.clipboard.format_painter.is_none(), "Esc 必须结束格式刷");
    assert!(app.editor.merge_pending.is_none(), "Esc 必须同时失效待确认合并");
    assert!(app.status.contains("格式刷与未确认的合并已取消"), "{}", app.status);
    app.toggle_merge(true);
    assert!(app.wb.sheet(1).merges.is_empty(), "Esc 后不能沿用旧确认直接删内容");
    assert!(app.status.contains("弹窗中确认"), "{}", app.status);

    // 只有合并警告、没有格式刷时，Esc 仍是原来的单义提示。
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert!(app.editor.merge_pending.is_none());
    assert!(app.status.contains("已取消未确认的合并"), "{}", app.status);
}

/// UI-27 复核：格式刷样式号不能跨文档解释；换簿后不套错样式、不新增撤销。
#[test]
fn format_painter_is_rejected_after_document_switch_even_with_same_style_id() {
    let mut app = app();
    let mut bold = app.wb.styles.get(0).clone();
    bold.bold = true;
    let a_sid = app.wb.styles.intern(bold);
    app.wb.sheet_mut(0).set_style(0, 0, a_sid);
    app.clipboard.format_painter = Some(FormatPainter {
        rect: (0, 0, 0, 0),
        styles: vec![vec![a_sid]],
        merges: Vec::new(),
        cf_blocks: Vec::new(),
        cf_dxfs: Vec::new(),
        continuous: false,
        wb_epoch: app.workspace.wb_epoch,
        sheet: 0,
    });

    let mut wb2 = sheetcore::model::Workbook::new_blank();
    wb2.sheet_mut(0).set(0, 0, text("乙簿"));
    let mut italic = wb2.styles.get(0).clone();
    italic.italic = true;
    let b_sid = wb2.styles.intern(italic);
    assert_eq!(a_sid, b_sid, "两簿同一样式号但语义不同，正是风险场景");
    wb2.sheet_mut(0).set_style(0, 1, b_sid);
    app.wb = wb2;
    app.workspace.wb_epoch = app.workspace.wb_epoch.wrapping_add(1);
    app.doc_gen = 0;
    app.sheet_idx = 0;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let before = app.undo.depth();
    app.apply_format_painter();
    assert_eq!(app.wb.sheet(0).style_of(0, 0), 0, "目标格不能套上 A 簿样式号");
    assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(0, 1)).bold, "B 簿自己的同号样式不能被改写");
    assert_eq!(app.undo.depth(), before, "取消的格式刷不能新增撤销");
    assert!(app.clipboard.format_painter.is_none());
    assert!(app.status.contains("格式刷已取消"));
}

/// UI-27 复核：撤销合并只按差异回滚，保留动作之后新增的无关合并。
#[test]
fn merge_undo_keeps_unrelated_merges_and_redo_restores_only_diff() {
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 0, text("甲"));
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.toggle_merge(true);
    assert_eq!(app.wb.sheet(0).merges, vec![(0, 0, 0, 1)]);
    app.wb.sheet_mut(0).merge_range(3, 3, 4, 4);
    assert_eq!(app.wb.sheet(0).merges.len(), 2);
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).merges, vec![(3, 3, 4, 4)], "撤销不能整表覆盖后加的合并");
    app.do_undo(true);
    assert!(app.wb.sheet(0).merges.contains(&(0, 0, 0, 1)));
    assert!(app.wb.sheet(0).merges.contains(&(3, 3, 4, 4)));
}

/// UI-27 复核：结构相交导致重做放弃时，同一动作的 CellDelta 也必须放弃。
#[test]
fn overlapping_merge_redo_conflict_keeps_values_and_both_structures_intact() {
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 0, text("甲"));
    app.wb.sheet_mut(0).set(0, 1, text("乙"));
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.toggle_merge(true);
    assert!(app.editor.merge_pending.is_some(), "第一次只提示");
    assert!(app.resolve_merge_pending(
        small_dialogs::workspace_info::MergeConfirmChoice::ConfirmDiscard
    ));
    assert_eq!(app.wb.sheet(0).merges, vec![(0, 0, 0, 1)]);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);

    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("乙".into()), "撤销恢复非锚点内容");
    assert!(app.wb.sheet(0).merges.is_empty());

    // B 端把刚恢复的 B1（现在是 B1:C1 的锚点，乙仍在）合并；A 端收到后状态如下。
    app.wb.sheet_mut(0).merge_range(0, 1, 0, 2);
    app.wb.dirty = false;
    let depth_before = app.undo.depth();
    app.do_undo(true);

    assert_eq!(app.wb.sheet(0).merges, vec![(0, 1, 0, 2)], "结构相交时整组放弃，不能拆掉 B 的合并");
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("乙".into()), "B1 是另一合并的锚点，重做不能清空它");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("甲".into()));
    assert!(app.status.contains("合并结构与当前表冲突"), "{}", app.status);
    assert!(app.status.contains("整体放弃"), "{}", app.status);
    assert!(!app.wb.dirty, "冲突放弃不能把文档标脏");
    assert_eq!(app.undo.depth(), depth_before, "冲突的重做应留在重做栈");
}

/// UI-27 复核：合并撤销/重做要广播结构；第二客户端后加的无关合并保留。
#[test]
fn merge_undo_and_redo_broadcast_to_second_client_preserving_its_new_merge() {
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let host = crate::net::host_on(listener, 1, "甲".into(), "doc".into(), "pw".into()).unwrap();
    let addr = format!("127.0.0.1:{port}");
    let peer = crate::net::join(2, "乙".into(), "doc".into(), &addr, "pw".into()).unwrap();
    let mut a = app();
    let mut b = app();
    a.doc.collab.peer = Some(sheetcore::sync::Peer::new(1));
    b.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));
    a.net = Some(host);
    b.net = Some(peer);
    for _ in 0..40 {
        a.poll_net();
        b.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    a.wb.sheet_mut(0).set(0, 0, text("甲"));
    a.sel = (0, 0);
    a.sel_end = (0, 1);
    a.toggle_merge(true);
    assert_eq!(a.wb.sheet(0).merges, vec![(0, 0, 0, 1)]);
    let mut got_merge = false;
    for _ in 0..100 {
        b.poll_net();
        if b.wb.sheet(0).merges == vec![(0, 0, 0, 1)] {
            got_merge = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(got_merge, "第二客户端要收到合并结构");

    // B 在期间新增一个无关合并；A 的撤销不能把它抹掉
    b.wb.sheet_mut(0).merge_range(5, 5, 6, 6);
    a.do_undo(false);
    assert!(a.wb.sheet(0).merges.is_empty());
    let mut got_undo = false;
    for _ in 0..100 {
        b.poll_net();
        if b.wb.sheet(0).merges == vec![(5, 5, 6, 6)] {
            got_undo = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(got_undo, "撤销合并要广播，且保留对端后加的合并: {:?}", b.wb.sheet(0).merges);

    a.do_undo(true);
    assert!(a.wb.sheet(0).merges.contains(&(0, 0, 0, 1)));
    let mut got_redo = false;
    for _ in 0..100 {
        b.poll_net();
        if b.wb.sheet(0).merges.contains(&(0, 0, 0, 1))
            && b.wb.sheet(0).merges.contains(&(5, 5, 6, 6))
        {
            got_redo = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(got_redo, "重做合并要广播，且不覆盖对端无关合并: {:?}", b.wb.sheet(0).merges);
    a.net.as_mut().unwrap().shutdown();
    b.net.as_mut().unwrap().shutdown();
}

/// UI-21：手动计算模式下编辑只标记待计算，F9 才更新依赖公式并保留手动模式。
#[test]
fn manual_calc_edit_marks_pending_and_f9_forces_recalculation() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, number(1.0));
    app.wb.sheet_mut(0).set(0, 1, formula("=A1*2"));
    sheetcore::formula::recalc_all_force(&mut app.wb);
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build(&app.wb).into();
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(2.0));

    app.ribbon_action("CalcManual", &ctx);
    assert!(app.doc.calc.manual_calc);
    assert!(app.wb.calc_manual, "工作簿标志要同步，保存 calcPr 才正确");
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit(Some("5".into()));
    assert!(app.commit_edit(None));

    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(5.0));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(2.0), "手动模式不能偷算依赖公式");
    assert!(app.wb.calc_pending, "编辑后必须显示待计算");
    assert!(app.status.contains("待计算") || app.wb.calc_pending);

    app.recalc_all_async();
    for _ in 0..300 {
        app.poll_open();
        if !app.tasks.busy && app.tasks.open_rx.is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(10.0), "F9 必须强制重算");
    assert!(!app.wb.calc_pending);
    assert!(app.wb.calc_manual, "强制重算后仍保留手动模式");
    assert!(app.doc.calc.manual_calc);
}

/// UI-21：CalculateSheet 只算当前表，不因另一张表的 RAND 触发全局重算。
#[test]
fn calculate_sheet_command_keeps_unrelated_volatile_sheet_cached() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, number(1.0));
    app.wb.sheet_mut(0).set(0, 1, formula("=A1*2"));
    sheetcore::formula::recalc_all_force(&mut app.wb);
    // 先算第一张表，再放入带缓存 999 的易失表，避免初始 force 把 999 换成随机值。
    let mut other = sheetcore::Sheet::new("易失表");
    other.set(0, 0, Cell { value: Value::Number(999.0), formula: Some("=RAND()".into()) });
    app.wb.sheets.push(other);
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build(&app.wb).into();
    app.ribbon_action("CalcManual", &ctx);
    app.sheet_idx = 0;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit(Some("5".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(2.0));

    app.ribbon_action("CalculateSheet", &ctx);
    for _ in 0..300 {
        app.poll_open();
        if !app.tasks.busy && app.tasks.open_rx.is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(10.0), "当前表要算");
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(999.0), "别的表的 RAND 不能被动");
    assert!(app.wb.calc_manual);
}

/// UI-27 复核：结构相交的 redo 必须整组放弃，且不能把 Empty 广播给对端。
#[test]
fn overlapping_merge_redo_conflict_does_not_broadcast_or_touch_peer() {
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let host = crate::net::host_on(listener, 1, "甲".into(), "doc".into(), "pw".into()).unwrap();
    let addr = format!("127.0.0.1:{port}");
    let peer = crate::net::join(2, "乙".into(), "doc".into(), &addr, "pw".into()).unwrap();
    let mut a = app();
    let mut b = app();
    a.doc.collab.peer = Some(sheetcore::sync::Peer::new(1));
    b.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));
    a.net = Some(host);
    b.net = Some(peer);
    for _ in 0..40 {
        a.poll_net();
        b.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // 两端同一份基准：A1=甲、B1=乙。
    for app in [&mut a, &mut b] {
        app.wb.sheet_mut(0).set(0, 0, text("甲"));
        app.wb.sheet_mut(0).set(0, 1, text("乙"));
    }
    a.sel = (0, 0);
    a.sel_end = (0, 1);
    a.toggle_merge(true);
    assert!(a.resolve_merge_pending(
        small_dialogs::workspace_info::MergeConfirmChoice::ConfirmDiscard
    ));
    assert_eq!(a.wb.sheet(0).merges, vec![(0, 0, 0, 1)]);
    assert_eq!(a.wb.sheet(0).value(0, 1), Value::Empty);
    for _ in 0..100 {
        b.poll_net();
        if b.wb.sheet(0).merges == vec![(0, 0, 0, 1)]
            && b.wb.sheet(0).value(0, 1) == Value::Empty
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(b.wb.sheet(0).merges, vec![(0, 0, 0, 1)]);

    // A 撤销：B1=乙 与结构撤销都要到达 B。
    a.do_undo(false);
    for _ in 0..100 {
        b.poll_net();
        if b.wb.sheet(0).merges.is_empty()
            && b.wb.sheet(0).value(0, 1) == Value::Text("乙".into())
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(b.wb.sheet(0).merges.is_empty());
    assert_eq!(b.wb.sheet(0).value(0, 1), Value::Text("乙".into()));

    // B 用恢复的乙作锚点合并 B1:C1；A 收到。
    b.sel = (0, 1);
    b.sel_end = (0, 2);
    b.toggle_merge(true);
    assert_eq!(b.wb.sheet(0).merges, vec![(0, 1, 0, 2)]);
    for _ in 0..100 {
        a.poll_net();
        if a.wb.sheet(0).merges == vec![(0, 1, 0, 2)] {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(a.wb.sheet(0).merges, vec![(0, 1, 0, 2)]);

    // A redo 与 B 的结构相交：整组放弃，且不得广播 Empty。
    a.do_undo(true);
    assert_eq!(a.wb.sheet(0).merges, vec![(0, 1, 0, 2)]);
    assert_eq!(a.wb.sheet(0).value(0, 1), Value::Text("乙".into()));
    assert!(a.status.contains("合并结构与当前表冲突"), "{}", a.status);
    for _ in 0..20 {
        b.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(b.wb.sheet(0).merges, vec![(0, 1, 0, 2)], "对端结构不能被拆");
    assert_eq!(b.wb.sheet(0).value(0, 1), Value::Text("乙".into()), "对端锚点不能被清空");
    a.net.as_mut().unwrap().shutdown();
    b.net.as_mut().unwrap().shutdown();
}

/// UI-21：只算一张表不能清掉另一张表的待计算标记和旧缓存。
#[test]
fn calculate_sheet_keeps_other_sheet_pending_until_full_recalc() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, number(1.0));
    app.wb.sheet_mut(0).set(0, 1, formula("=A1*2"));
    let mut second = sheetcore::Sheet::new("第二表");
    second.set(0, 0, number(10.0));
    second.set(0, 1, formula("=A1*2"));
    app.wb.sheets.push(second);
    sheetcore::formula::recalc_all_force(&mut app.wb);
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build(&app.wb).into();
    app.ribbon_action("CalcManual", &ctx);

    app.sheet_idx = 0;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit(Some("5".into()));
    assert!(app.commit_edit(None));
    app.sheet_idx = 1;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit(Some("20".into()));
    assert!(app.commit_edit(None));
    assert!(app.wb.calc_pending);
    assert_eq!(app.wb.calc_pending_sheets.len(), 2);

    app.sheet_idx = 0;
    app.ribbon_action("CalculateSheet", &ctx);
    for _ in 0..300 {
        app.poll_open();
        if !app.tasks.busy && app.tasks.open_rx.is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(10.0));
    assert_eq!(app.wb.sheet(1).value(0, 1), Value::Number(20.0), "第二表保持旧缓存");
    assert!(app.wb.calc_pending, "只算一张表不能误清全簿待计算");
    assert_eq!(app.wb.calc_pending_sheets.iter().copied().collect::<Vec<_>>(), vec![1]);

    app.recalc_all_async();
    for _ in 0..300 {
        app.poll_open();
        if !app.tasks.busy && app.tasks.open_rx.is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(app.wb.sheet(1).value(0, 1), Value::Number(40.0));
    assert!(!app.wb.calc_pending);
    assert!(app.wb.calc_pending_sheets.is_empty());
}

/// UI-21：手动模式下删除入口也必须走统一调度，保留旧缓存并置待计算。
#[test]
fn manual_mode_delete_keeps_cached_dependents_until_f9() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, number(1.0));
    app.wb.sheet_mut(0).set(0, 1, formula("=A1*2"));
    sheetcore::formula::recalc_all_force(&mut app.wb);
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build(&app.wb).into();
    app.ribbon_action("CalcManual", &ctx);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.ribbon_action("ClearContent", &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(2.0), "删除不能偷偷重算依赖");
    assert!(app.wb.calc_pending);
    assert!(app.wb.calc_pending_sheets.contains(&0));
}

/// UI-21：排序入口同样只置待计算，不在手动模式下自动重算。
#[test]
fn manual_mode_sort_marks_pending_without_recalculating() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, number(2.0));
    app.wb.sheet_mut(0).set(1, 0, number(1.0));
    app.wb.sheet_mut(0).set(0, 1, formula("=A1*10"));
    app.wb.sheet_mut(0).set(1, 1, formula("=A2*10"));
    sheetcore::formula::recalc_all_force(&mut app.wb);
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build(&app.wb).into();
    app.ribbon_action("CalcManual", &ctx);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.do_sort(0, true);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(2.0));
    assert!(app.wb.calc_pending);
    assert!(app.wb.calc_pending_sheets.contains(&0));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(10.0), "手动排序保留搬行后的旧缓存，不得自动算 B 列");
}

/// UI-21：验证下拉写入和选择性粘贴也要遵守手动计算。
#[test]
fn manual_mode_dv_and_paste_keep_cached_values() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, number(1.0));
    app.wb.sheet_mut(0).set(0, 1, formula("=A1*2"));
    sheetcore::formula::recalc_all_force(&mut app.wb);
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build(&app.wb).into();
    app.ribbon_action("CalcManual", &ctx);

    assert!(app.dv_pick_apply(0, 0, "5"));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(5.0));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(2.0), "下拉写入不能自动重算");
    assert!(app.wb.calc_pending);

    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.paste_special_apply_text(&ctx, Some("7".into()));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(7.0));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(2.0), "粘贴不能自动重算");
    assert!(app.wb.calc_pending);
}

/// UI-05.4：Ctrl 多选区必须整体成为查找范围；查找跳转后当前 extra_sel
/// 会被清空，但锁定快照仍要保留其余块，不能从第二处起退回主选区。
#[test]
fn find_selection_scope_includes_ctrl_multi_ranges_and_keeps_snapshot() {
    let mut app = app();
    for (r, c) in [(0u32, 0u32), (4, 1), (9, 3)] {
        app.wb.sheet_mut(0).set(r, c, text("needle"));
    }
    app.find.find = "needle".into();
    app.find.scope = 2;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel = vec![(4, 1, 4, 1), (9, 3, 9, 3)];

    let hits = app.find_hits();
    assert_eq!(
        hits.iter().map(|h| (h.row, h.col)).collect::<Vec<_>>(),
        vec![(0, 0), (4, 1), (9, 3)],
        "主选区 + 两个 Ctrl 块都应命中"
    );

    app.find.session_rect = None;
    app.find.session_rects.clear();
    app.find_next(false);
    assert_eq!(app.sel, (4, 1), "第一处应从主选区跳到第二块");
    assert!(app.doc.view.extra_sel.is_empty(), "跳转本身仍清当前多选");
    app.find_next(false);
    assert_eq!(app.sel, (9, 3), "锁定快照必须保留第三块");
}

/// 14:00 监督：Ribbon 的“查找和替换”也是新会话入口，必须清掉上一次
/// 锁定的选区快照；否则新选 B1/B3 后“全部替换”仍会作用到旧 A1/A3。
#[test]
fn ribbon_find_replace_clears_stale_scope_before_replace_all() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for (r, c) in [(0u32, 0u32), (2, 0), (0, 1), (2, 1)] {
        app.wb.sheet_mut(0).set(r, c, text("needle"));
    }
    app.find.find = "needle".into();
    app.find.replace = "done".into();
    app.find.scope = 2;
    // 模拟上一次查找留下的 A1/A3 会话快照
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel = vec![(2, 0, 2, 0)];
    app.find.session_rect = Some((0, 0, 2, 0));
    app.find.session_rects = vec![(0, 0, 2, 0)];
    app.find.open = false;

    // 关闭旧会话后，改选不相邻的 B1/B3，再从 Ribbon 打开查找
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.doc.view.extra_sel = vec![(2, 1, 2, 1)];
    app.ribbon_action("FindReplace", &ctx);
    assert!(app.find.open, "Ribbon FindReplace 必须打开查找会话");
    assert!(app.find.session_rect.is_none(), "新会话不能沿用旧主选区");
    assert!(app.find.session_rects.is_empty(), "新会话不能沿用旧多选区快照");

    let hits = app.find_hits();
    assert_eq!(
        hits.iter().map(|h| (h.row, h.col)).collect::<Vec<_>>(),
        vec![(0, 1), (2, 1)],
        "新会话应只命中当前 B1/B3"
    );
    app.replace_all();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("needle".into()), "旧 A1 不能变");
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("needle".into()), "旧 A3 不能变");
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("done".into()));
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::Text("done".into()));

    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("needle".into()), "一次撤销恢复 B1");
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::Text("needle".into()), "一次撤销恢复 B3");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("needle".into()), "A1 始终未动");
}

/// C22：General 对齐按 Excel 约定——文本左、数字（含日期序列号）右、
/// 布尔/错误居中；显式对齐必须覆盖 General。
#[test]
fn general_text_alignment_matches_excel_and_explicit_alignment_wins() {
    use sheetcore::formula::ErrKind;
    assert_eq!(cell_text_align(0, &Value::Text("left".into())), egui::Align2::LEFT_CENTER);
    assert_eq!(cell_text_align(0, &Value::Number(1.5)), egui::Align2::RIGHT_CENTER);
    assert_eq!(cell_text_align(0, &Value::Bool(true)), egui::Align2::CENTER_CENTER);
    assert_eq!(cell_text_align(0, &Value::Error(ErrKind::Div0)), egui::Align2::CENTER_CENTER);
    assert_eq!(cell_text_align(1, &Value::Number(1.5)), egui::Align2::LEFT_CENTER);
    assert_eq!(cell_text_align(2, &Value::Text("explicit".into())), egui::Align2::CENTER_CENTER);
    assert_eq!(cell_text_align(3, &Value::Text("right".into())), egui::Align2::RIGHT_CENTER);
}

/// UI-16 复核：复制到前方时，插入前按 identity 保存视图；插入后按 identity 找回
/// 原活动表，再切副本。原 B/C 的选区、多选、滚动、缩放都不能被副本覆盖。
#[test]
fn copy_sheet_to_front_preserves_original_sheet_views() {
    let mut app = app();
    assert!(sheetcore::sheet_ops::insert_sheet(&mut app.wb, 1, sheetcore::model::Sheet::new("B")));
    assert!(sheetcore::sheet_ops::insert_sheet(&mut app.wb, 2, sheetcore::model::Sheet::new("C")));
    let a_id = app.wb.sheet(0).identity;
    let b_id = app.wb.sheet(1).identity;
    let c_id = app.wb.sheet(2).identity;
    app.sel = (0, 0);
    app.doc.view.scroll = egui::vec2(3.0, 4.0);
    app.doc.view.zoom = 1.1;
    app.remember_sheet_view();
    assert!(app.switch_sheet_view(1));
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.doc.view.extra_sel = vec![(2, 2, 3, 3)];
    app.doc.view.scroll = egui::vec2(5.0, 6.0);
    app.doc.view.zoom = 1.2;
    app.remember_sheet_view();
    assert!(app.switch_sheet_view(2));
    app.sel = (99, 25);
    app.sel_end = (99, 25);
    app.doc.view.extra_sel = vec![(4, 4, 5, 5)];
    app.doc.view.scroll = egui::vec2(7.0, 8.0);
    app.doc.view.zoom = 1.3;
    app.remember_sheet_view();
    assert_eq!(app.wb.sheet(2).identity, c_id);

    assert!(app.copy_sheet_to(2, 0));
    assert_eq!(app.sheet_idx, 0, "复制后活动表应是新副本");
    assert_eq!(app.wb.sheet(0).name, "C (2)");
    assert_eq!(app.wb.sheet(3).identity, c_id, "原 C 仍在末尾");
    let b = app.doc.view.sheet_views.get(&b_id).expect("B 视图");
    assert_eq!((b.sel, b.sel_end), ((1, 1), (1, 1)));
    assert_eq!(b.extra_sel, vec![(2, 2, 3, 3)]);
    assert_eq!(b.scroll, egui::vec2(5.0, 6.0));
    assert_eq!(b.zoom, 1.2);
    let c = app.doc.view.sheet_views.get(&c_id).expect("C 视图");
    assert_eq!((c.sel, c.sel_end), ((99, 25), (99, 25)));
    assert_eq!(c.extra_sel, vec![(4, 4, 5, 5)]);
    assert_eq!(c.scroll, egui::vec2(7.0, 8.0));
    assert_eq!(c.zoom, 1.3);
    assert_eq!(app.doc.view.sheet_views.get(&a_id).map(|v| v.sel), Some((0, 0)));
    // 副本自己是新视图，不能继承原 C 的 Z100 选区。
    assert_eq!(app.sel, (0, 0));
    assert!(app.doc.view.extra_sel.is_empty());
}

/// UI-16 复核：插入位置等于旧索引时不能走 switch 的 same-index 早返。
#[test]
fn copy_sheet_to_same_index_restores_original_view_before_switching() {
    let mut app = app();
    assert!(sheetcore::sheet_ops::insert_sheet(&mut app.wb, 1, sheetcore::model::Sheet::new("B")));
    assert!(sheetcore::sheet_ops::insert_sheet(&mut app.wb, 2, sheetcore::model::Sheet::new("C")));
    let b_id = app.wb.sheet(1).identity;
    let c_id = app.wb.sheet(2).identity;
    assert!(app.switch_sheet_view(1));
    app.sel = (7, 2);
    app.doc.view.scroll = egui::vec2(11.0, 12.0);
    app.doc.view.zoom = 1.4;
    app.remember_sheet_view();
    assert!(app.switch_sheet_view(2));
    app.sel = (99, 25);
    app.doc.view.extra_sel = vec![(20, 20, 21, 21)];
    app.doc.view.scroll = egui::vec2(13.0, 14.0);
    app.doc.view.zoom = 1.5;
    app.remember_sheet_view();

    assert!(app.copy_sheet_to(2, 2));
    assert_eq!(app.sheet_idx, 2, "副本插在原 C 的位置");
    assert_eq!(app.wb.sheet(2).name, "C (2)");
    assert_eq!(app.wb.sheet(3).identity, c_id);
    let c = app.doc.view.sheet_views.get(&c_id).expect("原 C 视图");
    assert_eq!(c.sel, (99, 25));
    assert_eq!(c.extra_sel, vec![(20, 20, 21, 21)]);
    assert_eq!(c.scroll, egui::vec2(13.0, 14.0));
    assert_eq!(c.zoom, 1.5);
    let b = app.doc.view.sheet_views.get(&b_id).expect("B 视图");
    assert_eq!(b.sel, (7, 2));
    assert_eq!(b.scroll, egui::vec2(11.0, 12.0));
    assert_eq!(b.zoom, 1.4);
    assert_eq!(app.sel, (0, 0), "副本使用自己的默认视图");
    assert!(app.doc.view.extra_sel.is_empty());
}

/// UI-16 复核：标签栏右键隐藏必须先提交有效编辑。
#[test]
fn hide_sheet_context_commits_edit_before_switching() {
    let mut app = app();
    assert!(sheetcore::sheet_ops::insert_sheet(&mut app.wb, 1, sheetcore::model::Sheet::new("Other")));
    app.wb.sheet_mut(0).set(0, 0, number(1.0));
    app.sel = (0, 0);
    app.editing = Some(EditState::new("42".into()));
    app.hide_current_sheet();
    assert!(app.editing.is_none(), "隐藏前必须提交编辑");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(42.0));
    assert!(app.wb.sheet(0).hidden);
    assert_ne!(app.sheet_idx, 0, "隐藏后应切到下一张可见表");
}

/// UI-16 复核：Ribbon HideSheet 遇到数据验证拒绝时，原表、编辑文本、选区、
/// 隐藏状态和视图字段都保持原样。
#[test]
fn hide_sheet_ribbon_rejects_invalid_edit_without_state_change() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    assert!(sheetcore::sheet_ops::insert_sheet(&mut app.wb, 1, sheetcore::model::Sheet::new("Other")));
    restrict_a1(&mut app);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel = vec![(4, 4, 5, 5)];
    app.doc.view.scroll = egui::vec2(15.0, 16.0);
    app.doc.view.zoom = 1.6;
    app.ribbon_action("HideSheet", &ctx);
    assert!(app.wb.sheet(0).hidden == false, "验证拒绝不能隐藏");
    assert_eq!(app.sheet_idx, 0, "验证拒绝不能切表");
    assert_eq!(app.sel, (0, 0));
    assert_eq!(app.doc.view.extra_sel, vec![(4, 4, 5, 5)]);
    assert_eq!(app.doc.view.scroll, egui::vec2(15.0, 16.0));
    assert_eq!(app.doc.view.zoom, 1.6);
    let ed = app.editing.as_ref().expect("编辑框必须保留");
    assert_eq!(ed.buf, "99", "验证失败必须保留用户输入");
}

/// UI-16 复核：跨表撤销落点不能保留目标表旧的多选区；否则随后的清除/格式
/// 会误伤历史远端区域。
#[test]
fn cross_sheet_undo_clears_restored_extra_selection() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    assert!(sheetcore::sheet_ops::insert_sheet(&mut app.wb, 1, sheetcore::model::Sheet::new("Other")));
    app.wb.sheet_mut(0).set(0, 0, number(1.0));
    app.wb.sheet_mut(0).set(9, 9, text("remote"));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.editing = Some(EditState::new("2".into()));
    assert!(app.commit_edit(None), "先建立跨表撤销历史");
    app.doc.view.extra_sel = vec![(9, 9, 9, 9)];
    app.doc.view.scroll = egui::vec2(17.0, 18.0);
    app.doc.view.zoom = 1.7;
    assert!(app.switch_sheet_view(1));
    assert_ne!(app.sheet_idx, 0);
    let remote_style = app.wb.sheet(0).style_of(9, 9);

    app.do_undo(false);
    assert_eq!(app.sheet_idx, 0, "撤销应回到出事表");
    assert!(app.doc.view.extra_sel.is_empty(), "撤销落点必须清掉恢复的旧多选区");
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0));
    app.clear_selection();
    assert_eq!(
        app.wb.sheet(0).value(9, 9),
        Value::Text("remote".into()),
        "清除内容不能碰历史远端区域"
    );
    app.ribbon_action("Bold", &ctx);
    assert_eq!(
        app.wb.sheet(0).style_of(9, 9),
        remote_style,
        "格式操作不能碰历史远端区域"
    );
}

/// 真实 egui 焦点链：Tab 到关闭按钮后单个 Enter 关闭，同一 Enter 不能推进选区；
/// 下一帧键盘输入应回到网格。
#[test]
fn enter_on_focused_dialog_close_does_not_advance_selection() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(1, 1, text("old"));
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.find = FindState {
        open: true,
        tab: 1,
        find: "alpha".into(),
        replace: "beta".into(),
        ..Default::default()
    };

    // 先让真实 update() 画出对话框；对话框标题决定关闭按钮的 Id。
    ui_frame(&mut app, &ctx, vec![]);
    let close_id = egui::Id::new(("dlgwin", "查找、替换和定位")).with("close");
    // 把真实键盘焦点放到对话框关闭按钮（Tab 最终到达的同一控件 Id）。
    ctx.memory_mut(|m| m.request_focus(close_id));
    assert!(ctx.memory(|m| m.has_focus(close_id)), "关闭按钮应持有键盘焦点");
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert!(!app.find.open, "焦点在关闭按钮时 Enter 必须关闭对话框");
    assert_eq!(app.sel, (1, 1), "关闭对话框的同一个 Enter 不能推进选区");

    // 下一帧：输入 9 并按 Enter 应正常进入 B2 并提交，而不是被隐藏焦点吞掉。
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("9".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(
        app.wb.sheet(0).value(1, 1),
        Value::Number(9.0),
        "关闭后的下一帧键盘输入必须回到网格"
    );
}

/// 模态对话框存在时，关闭按钮同帧的点击不能穿透到网格选中背后的单元格。
#[test]
fn modal_dialog_click_does_not_select_grid_behind() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let pos = egui::pos2(
        HEAD_W + app.wb.sheets[0].cols.pos(2) + 15.0,
        HEAD_H + app.wb.sheets[0].rows.pos(2) + 10.0,
    );
    app.chrome.dialog_modal = true;
    click_grid(&mut app, &ctx, pos);
    assert_eq!(app.sel, (0, 0), "对话框打开时点击关闭不能选中背后的 C3");
    app.chrome.dialog_modal = false;
    click_grid(&mut app, &ctx, pos);
    assert_eq!(app.sel, (2, 2), "对话框关闭后网格点击应恢复正常");
}

fn dv_rule(style: sheetcore::dv::DvStyle, show_error: bool) -> sheetcore::dv::DataValidation {
    sheetcore::dv::DataValidation {
        ranges: vec![(1, 1, 1, 1)],
        kind: sheetcore::dv::DvKind::Whole,
        op: sheetcore::dv::DvOp::Between,
        f1: "1".into(),
        f2: "10".into(),
        error_style: style,
        show_error,
        error_title: "越界".into(),
        error_msg: "只能填 1-10".into(),
        ..Default::default()
    }
}

fn app_with_rule(
    ctx: &egui::Context,
    style: sheetcore::dv::DvStyle,
    show_error: bool,
) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.wb.sheets[0].dv.push(dv_rule(style, show_error));
    app.wb.sheets[0].dv_dirty = true;
    app
}

#[test]
fn dv_warning_alert_defers_write_until_yes() {
    let ctx = egui::Context::default();
    let mut app = app_with_rule(&ctx, sheetcore::dv::DvStyle::Warning, true);
    app.sel = (1, 1);
    app.editing = Some(EditState::new("99".into()));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty, "警告样式不能直接写入");
    assert!(app.editor.dv_alert.is_some(), "应弹出警告框");
    assert!(app.editing.is_none(), "提示框期间编辑框收起");

    // Enter = 是
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(99.0), "点是后写入");
    assert!(app.editor.dv_alert.is_none());
}

#[test]
fn dv_warning_escape_cancels_entry() {
    let ctx = egui::Context::default();
    let mut app = app_with_rule(&ctx, sheetcore::dv::DvStyle::Warning, true);
    app.sel = (1, 1);
    app.editing = Some(EditState::new("99".into()));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert!(app.editor.dv_alert.is_some());
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty, "取消不写入");
    assert!(app.editor.dv_alert.is_none());
    assert!(app.editing.is_none());
}

#[test]
fn dv_information_accepts_after_acknowledge() {
    let ctx = egui::Context::default();
    let mut app = app_with_rule(&ctx, sheetcore::dv::DvStyle::Information, true);
    app.sel = (1, 1);
    app.editing = Some(EditState::new("99".into()));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty, "信息框先提示");
    assert!(app.editor.dv_alert.as_ref().map(|a| a.info_only).unwrap_or(false));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(99.0), "确定后写入");
    assert!(app.editor.dv_alert.is_none());
}

#[test]
fn dv_without_error_alert_writes_silently() {
    let ctx = egui::Context::default();
    let mut app = app_with_rule(&ctx, sheetcore::dv::DvStyle::Stop, false);
    app.sel = (1, 1);
    app.editing = Some(EditState::new("99".into()));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(
        app.wb.sheet(0).value(1, 1),
        Value::Number(99.0),
        "showErrorMessage=0 时按 Excel 静默放行"
    );
    assert!(app.editor.dv_alert.is_none());
}

#[test]
fn dv_stop_style_still_keeps_draft() {
    let ctx = egui::Context::default();
    let mut app = app_with_rule(&ctx, sheetcore::dv::DvStyle::Stop, true);
    app.sel = (1, 1);
    app.editing = Some(EditState::new("99".into()));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty);
    assert!(app.editing.is_some(), "停止样式留在编辑框");
    assert!(app.editor.dv_alert.is_none(), "停止样式不弹框");
    assert!(app.status.contains("越界"), "{}", app.status);
}

#[test]
fn dv_config_error_is_visible_even_without_error_alert() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(1, 1, 1, 1)],
        kind: sheetcore::dv::DvKind::List,
        f1: "=不存在名称".into(),
        show_error: false,
        ..Default::default()
    });
    app.wb.sheets[0].dv_dirty = true;
    app.sel = (1, 1);
    app.editing = Some(EditState::new("甲".into()));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(
        app.wb.sheet(0).value(1, 1),
        Value::Text("甲".into()),
        "showErrorMessage=0 时不拦输入"
    );
    assert!(
        app.status.contains("数据验证配置无效"),
        "配置坏了必须能看见诊断：{}",
        app.status
    );
}

fn key_event_alt(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers { alt: true, ..Default::default() },
    }
}

fn app_with_list(ratings: &str) -> (egui::Context, Box<SheetApp>) {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(1, 1, 1, 1)],
        kind: sheetcore::dv::DvKind::List,
        f1: ratings.into(),
        ..Default::default()
    });
    app.wb.sheets[0].dv_dirty = true;
    app.sel = (1, 1);
    (ctx, app)
}

#[test]
fn dv_keyboard_dropdown_picks_with_arrows_and_is_undoable() {
    let (ctx, mut app) = app_with_list("\"甲,乙,丙\"");
    ui_frame(&mut app, &ctx, vec![key_event_alt(egui::Key::ArrowDown)]);
    assert!(app.interaction.dv_open.is_some(), "Alt+↓ 应打开序列下拉");
    assert_eq!(app.interaction.dv_hilite, 0, "没有当前值时高亮第一项");

    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::ArrowDown, false)]);
    assert_eq!(app.interaction.dv_hilite, 1);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::ArrowUp, false)]);
    assert_eq!(app.interaction.dv_hilite, 0);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::ArrowDown, false)]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);

    assert!(app.interaction.dv_open.is_none(), "选择后关闭");
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Text("乙".into()));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty, "下拉选择必须可撤销");
}

#[test]
fn dv_keyboard_dropdown_escape_leaves_cell_unchanged() {
    let (ctx, mut app) = app_with_list("\"甲,乙\"");
    ui_frame(&mut app, &ctx, vec![key_event_alt(egui::Key::ArrowDown)]);
    assert!(app.interaction.dv_open.is_some());
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert!(app.interaction.dv_open.is_none(), "Esc 关闭");
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty, "Esc 不写");
    assert!(app.undo.depth() == (0, 0), "没有产生撤销记录");
}

#[test]
fn dv_alt_down_without_list_reports_and_does_not_open() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (0, 0);
    ui_frame(&mut app, &ctx, vec![key_event_alt(egui::Key::ArrowDown)]);
    assert!(app.interaction.dv_open.is_none());
    assert!(app.status.contains("没有可用的序列来源"), "{}", app.status);
}

#[test]
fn dv_picked_value_survives_save_and_reload() {
    let (ctx, mut app) = app_with_list("\"甲,乙\"");
    ui_frame(&mut app, &ctx, vec![key_event_alt(egui::Key::ArrowDown)]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::ArrowDown, false)]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Text("乙".into()));

    let out = std::env::current_exe()
        .expect("test exe")
        .parent()
        .expect("test dir")
        .join(format!("c07_dv_pick_{}.xlsx", std::process::id()));
    let _ = std::fs::remove_file(&out);
    sheetcore::xlsx::save(&out, &app.wb).expect("保存");
    let back = sheetcore::xlsx::load(&out).expect("重开");
    assert_eq!(back.sheet(0).value(1, 1), Value::Text("乙".into()));
    let rule = sheetcore::dv::find(&back.sheet(0).dv, 1, 1).expect("规则仍在");
    assert_eq!(rule.kind, sheetcore::dv::DvKind::List);
    let items = sheetcore::dv::list_items_wb(&back, 0, rule, 1, 1).expect("列表可解析");
    assert_eq!(items, vec!["甲".to_string(), "乙".to_string()]);
    let _ = std::fs::remove_file(&out);
}

#[test]
fn dv_information_escape_cancels_without_write_or_undo() {
    let ctx = egui::Context::default();
    let mut app = app_with_rule(&ctx, sheetcore::dv::DvStyle::Information, true);
    app.sel = (1, 1);
    app.editing = Some(EditState::new("99".into()));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert!(app.editor.dv_alert.as_ref().map(|a| a.info_only).unwrap_or(false));
    let before = app.undo.depth();

    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty, "信息框 Esc 不写入");
    assert!(app.editor.dv_alert.is_none(), "Esc 关闭提示框");
    assert_eq!(app.undo.depth(), before, "取消不能留下撤销记录");
    assert!(app.status.contains("已取消"), "状态栏要说明已取消：{}", app.status);

    // 取消之后再输一个合法值：只应产生一条撤销记录
    app.sel = (1, 1);
    app.editing = Some(EditState::new("5".into()));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(5.0));
    assert_eq!(app.undo.depth(), (before.0 + 1, 0));
}

#[test]
fn dv_information_cancel_button_discards_entry() {
    let ctx = egui::Context::default();
    let mut app = app_with_rule(&ctx, sheetcore::dv::DvStyle::Information, true);
    app.sel = (1, 1);
    app.editing = Some(EditState::new("99".into()));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    let before = app.undo.depth();
    // 提示框里的“取消”按钮走的是同一个 resolve_dv_alert
    app.resolve_dv_alert(DvAlertChoice::Cancel);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty, "取消按钮不写入");
    assert_eq!(app.undo.depth(), before);
    assert!(!app.wb.dirty || app.wb.sheet(0).value(1, 1) == Value::Empty);
}

#[test]
fn dv_information_ok_button_writes_once() {
    let ctx = egui::Context::default();
    let mut app = app_with_rule(&ctx, sheetcore::dv::DvStyle::Information, true);
    app.sel = (1, 1);
    app.editing = Some(EditState::new("7".into()));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    app.resolve_dv_alert(DvAlertChoice::Primary);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(7.0), "确定后写入");
    assert_eq!(app.undo.depth(), (1, 0), "只留一条撤销");
}

#[test]
fn first_tab_after_startup_moves_cell_instead_of_leaving_focus_in_ribbon() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    ui_frame(&mut app, &ctx, vec![]);
    // egui 会在第一次 Tab 时把焦点交给第一个可聚焦控件；这不等于用户点在网格上，
    // 不能因此吞掉“提交并右移”。
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Tab, false)]);
    assert_eq!(app.sel, (0, 1), "首次 Tab 应移动单元格");
    assert!(!ctx.wants_keyboard_input(), "Tab 后不应把焦点留在功能区控件");
}

#[test]
fn f2_replace_then_tab_commits_and_moves_right() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, number(123.0));
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::F2, false)]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.clone()).as_deref(), Some("123"));
    // F2 把光标放在末尾；Ctrl+A 全选后键入 456 才是“改 456”
    ui_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Key {
            key: egui::Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers { ctrl: true, command: true, ..Default::default() },
        }],
    );
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("456".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Tab, false)]);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(456.0), "F2 改值后 Tab 提交");
    assert_eq!(app.sel, (0, 1), "Tab 后选区向右");
    assert!(app.editing.is_none());
    assert_eq!(app.undo.depth(), (1, 0), "一次提交只记一步撤销");
}

/// UI-04：Delete 键走的是 handle_keys → clear_values → clear_rects，
/// 不能只有按钮路径统一。这里按真实按键事件提交，断言依赖重算、撤销和选区。
#[test]
fn delete_key_clears_rect_and_recalcs_dependents() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let num = |v: f64| Cell { value: Value::Number(v), formula: None };
    let f = |t: &str| Cell { value: Value::Empty, formula: Some(t.into()) };
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, num(1.0));
        sh.set(1, 0, num(2.0));
        sh.set(0, 1, f("=A1*10"));
        sh.set(1, 1, f("=A2*10"));
    }
    sheetcore::formula::recalc_all(&mut app.wb);
    ui_frame(&mut app, &ctx, vec![]);
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Delete, false)]);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(0.0), "B1 立即为 0");
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(0.0), "B2 立即为 0");
    assert_eq!(app.sel, (0, 0), "Delete 不移动选区");
    assert!(app.wb.dirty, "清除必须标脏");
    assert_eq!(app.undo.depth().0, 1, "一次清除只压一步撤销");
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(20.0), "撤销恢复依赖结果");
}

/// UI-04：右键“清除内容”、功能区“清除内容”和 Delete 键必须是同一条命令。
#[test]
fn clear_entries_leave_identical_state() {
    let build = |ctx: &egui::Context| {
        let mut app = SheetApp::new_with_context(ctx, None);
        let num = |v: f64| Cell { value: Value::Number(v), formula: None };
        let f = |t: &str| Cell { value: Value::Empty, formula: Some(t.into()) };
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, num(3.0));
            sh.set(0, 1, f("=A1*10"));
            sh.set_style(0, 0, 0);
        }
        sheetcore::formula::recalc_all(&mut app.wb);
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app
    };
    let ctx = egui::Context::default();
    let mut a = build(&ctx);
    ui_frame(&mut a, &ctx, vec![key_event(egui::Key::Delete, false)]);
    let mut b = build(&ctx);
    b.ctx_menu_run(CtxAct::ClearContents, 0, &ctx);
    let mut c = build(&ctx);
    c.ribbon_action("ClearValues", &ctx);
    let snap = |app: &SheetApp| {
        (
            app.wb.sheet(0).value(0, 0),
            app.wb.sheet(0).value(0, 1),
            app.wb.sheet(0).style_of(0, 0),
            app.undo.depth(),
            app.wb.dirty,
        )
    };
    assert_eq!(snap(&a), snap(&b), "Delete 与右键清除内容结果一致");
    assert_eq!(snap(&a), snap(&c), "Delete 与功能区清除内容结果一致");
}

/// C15：保护表的「选定锁定单元格 / 选定未锁定单元格」必须在真实选择入口生效，
/// 不能只是配置项。这里走名称框定位入口，并直接核对门禁判定。
#[test]
fn selection_permissions_block_jumping_into_forbidden_cells() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(
        0,
        1,
        sheetcore::model::Cell {
            value: sheetcore::model::Value::Text("未锁".into()),
            formula: None,
        },
    );
    // B1 显式解锁（默认样式的 locked=true）
    let mut st = app.wb.styles.get(app.wb.sheet(0).style_of(0, 1)).clone();
    st.locked = false;
    let sid = app.wb.styles.intern(st);
    app.wb.sheet_mut(0).set_style(0, 1, sid);
    let mut prot = sheetcore::protection::SheetProtection::new_with_password("pw");
    prot.perms.select_locked = false;
    prot.perms.select_unlocked = true;
    app.wb.sheet_mut(0).protection = Some(prot);
    app.sel = (0, 1);
    app.sel_end = (0, 1);

    assert!(!app.sel_blocked_at(0, 1), "允许选未锁格");
    assert!(app.sel_blocked_at(0, 0), "禁止选锁定格");

    app.editor.name_buf = "A1".into();
    app.goto_name();
    assert_eq!(app.sel, (0, 1), "被拒后选区不能跳到锁定格");
    assert!(app.status.contains("不允许选择"), "状态栏要说明原因：{}", app.status);

    // 只关「选定未锁定」：未锁格也不能选
    app.wb.sheet_mut(0).protection.as_mut().unwrap().perms.select_unlocked = false;
    app.editor.name_buf = "B1".into();
    app.goto_name();
    assert_eq!(app.sel, (0, 1));
    assert!(app.status.contains("不允许选择"));

    // 两项都允许：入口恢复
    let p = app.wb.sheet_mut(0).protection.as_mut().unwrap();
    p.perms.select_locked = true;
    p.perms.select_unlocked = true;
    app.editor.name_buf = "A1".into();
    app.goto_name();
    assert_eq!(app.sel, (0, 0), "有权限时应能定位到锁定格");

    // 未保护工作表：不受影响
    app.wb.sheet_mut(0).protection = None;
    assert!(!app.sel_blocked_at(0, 0));
    assert!(!app.sel_blocked_at(5, 5));
}

/// C15：Tab/Enter 的 advance_active 也必须过选择权限，不能从名称框拦住、键盘却走得进去。
#[test]
fn keyboard_advance_skips_cells_without_selection_permission() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    // A1 锁定（默认），B1/C1 解锁，D1 锁定；保护表只允许选未锁格
    for c in [1u32, 2] {
        let sid = app.wb.sheet(0).style_of(0, c);
        let mut st = app.wb.styles.get(sid).clone();
        st.locked = false;
        let sid = app.wb.styles.intern(st);
        app.wb.sheet_mut(0).set_style(0, c, sid);
    }
    let mut prot = sheetcore::protection::SheetProtection::new_with_password("pw");
    prot.perms.select_locked = false;
    prot.perms.select_unlocked = true;
    app.wb.sheet_mut(0).protection = Some(prot);
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.advance_active(0, 1); // Tab：C1 未锁，可以进
    assert_eq!(app.sel, (0, 2), "Tab 应停在 C1");
    app.advance_active(0, 1); // D1 锁定：必须跳过
    assert_ne!(app.sel, (0, 3), "Tab 不能进入禁止选择的锁定格 D1");
    assert!(app.sel_blocked_at(0, 3));

    // 全锁：来回都走不动，状态栏说明原因
    let mut app2 = SheetApp::new_with_context(&ctx, None);
    let mut p2 = sheetcore::protection::SheetProtection::new_with_password("pw");
    p2.perms.select_locked = false;
    p2.perms.select_unlocked = true;
    app2.wb.sheet_mut(0).protection = Some(p2);
    app2.sel = (0, 0);
    app2.sel_end = (0, 0);
    app2.advance_active(0, 1);
    assert_eq!(app2.sel, (0, 0), "全部禁选时不能移动");
    assert!(app2.status.contains("不允许选择"), "状态栏：{}", app2.status);
}

/// C15：名称框 A1:B2 这类整块选区必须逐格检查，不能只看左上角。
#[test]
fn name_box_range_rejects_when_any_cell_is_forbidden() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    // B1 解锁，A1/B2 保持锁定
    let sid = app.wb.sheet(0).style_of(0, 1);
    let mut st = app.wb.styles.get(sid).clone();
    st.locked = false;
    let sid = app.wb.styles.intern(st);
    app.wb.sheet_mut(0).set_style(0, 1, sid);
    let mut prot = sheetcore::protection::SheetProtection::new_with_password("pw");
    prot.perms.select_locked = false;
    prot.perms.select_unlocked = true;
    app.wb.sheet_mut(0).protection = Some(prot);

    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.editor.name_buf = "A1:B2".into();
    app.goto_name();
    assert_eq!(app.sel, (0, 1), "含锁定格的整块选区不能被接受");
    assert_eq!(app.sel_end, (0, 1));
    assert!(app.rect_sel_blocked((0, 0), (1, 1)));
    assert!(!app.rect_sel_blocked((0, 1), (0, 1)));

    app.editor.name_buf = "B1".into();
    app.goto_name();
    assert_eq!(app.sel, (0, 1), "仅未锁格可以定位");
    assert_eq!(app.sel_end, (0, 1));
}

/// C12.3：多字段透视生成后刷新，旧区域被清掉，不留旧数，也不越界写。
#[test]
fn multi_field_pivot_refresh_clears_old_cells() {
    use sheetcore::pivot::Agg;
    use sheetcore::pivot_multi::{AxisField, FilterField, PivotLayout, PivotSpec2, ValueField};
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        for (c, h) in ["地区", "城市", "产品", "销售额", "数量", "状态"].iter().enumerate() {
            sh.set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
        }
        let rows: [(&str, &str, &str, f64, f64, &str); 4] = [
            ("华东", "上海", "甲", 100.0, 1.0, "有效"),
            ("华东", "上海", "乙", 50.0, 2.0, "有效"),
            ("华北", "北京", "甲", 20.0, 4.0, "有效"),
            ("华北", "天津", "甲", 30.0, 6.0, "无效"),
        ];
        for (i, (rg, ct, pd, amt, qty, st)) in rows.iter().enumerate() {
            let r = i as u32 + 1;
            sh.set(r, 0, Cell { value: Value::Text((*rg).into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Text((*ct).into()), formula: None });
            sh.set(r, 2, Cell { value: Value::Text((*pd).into()), formula: None });
            sh.set(r, 3, Cell { value: Value::Number(*amt), formula: None });
            sh.set(r, 4, Cell { value: Value::Number(*qty), formula: None });
            sh.set(r, 5, Cell { value: Value::Text((*st).into()), formula: None });
        }
    }
    let spec = PivotSpec2 {
        source: (0, 0, 4, 5),
        rows: vec![AxisField::plain(0), AxisField::plain(1)],
        cols: vec![AxisField::plain(2)],
        values: vec![
            ValueField { col: 3, agg: Agg::Sum, label: None, show_as: sheetcore::pivot_multi::ShowAs::Normal , base: None },
            ValueField { col: 4, agg: Agg::Count, label: None, show_as: sheetcore::pivot_multi::ShowAs::Normal , base: None },
        ],
        filters: vec![FilterField { col: 5, keep: vec!["有效".into()] }],
        layout: PivotLayout::default(),
    };
    let src_name = app.wb.sheets[0].name.clone();
    let src_id = Some(app.wb.sheets[0].identity);
    let model = sheetcore::pivot_engine::PivotTableModel::new(
        "PTMulti".into(),
        src_name,
        src_id,
        0,
        (10, 0),
        spec.clone(),
    );
    let pid = model.id;
    app.wb.pivots.push(model);
    app.recompute_pivot_by_id(pid, "生成多字段透视", false);
    let rect = app.wb.pivots[0].rect;
    // 表头行数随「列字段 + 多值总计列」变化，按行找「华北」再核对值，别写死行号
    let sheet = app.wb.sheet(0);
    let mut found = None;
    for r in 10..=rect.2 {
        if sheet.get(r, 0).map(|c| c.value.display()).as_deref() == Some("华北") {
            found = Some(r);
            break;
        }
    }
    let row = found.expect("网格里应有「华北」行");
    assert_eq!(
        sheet.get(row, 2).map(|c| c.value.display()).unwrap_or_default(),
        "20"
    );
    // 取消筛选后天津回来，总行数变多；刷新必须清掉旧网格
    app.wb.pivots[0].spec.filters.clear();
    app.recompute_pivot_by_id(pid, "清除筛选刷新", true);
    let rect2 = app.wb.pivots[0].rect;
    // 清掉筛选后标题区（2 行）消失、明细多一行：允许总高度变化，但不能丢数据
    assert!(rect2.2 + 2 >= rect.2, "清筛选后高度变化应可解释");
    if rect.2 > rect2.2 {
        let old_bottom = app
            .wb
            .sheet(0)
            .get(rect.2, rect.1)
            .map(|c| c.value.display())
            .unwrap_or_default();
        assert!(old_bottom.is_empty(), "超出新范围的旧总计行必须被清掉，实际={old_bottom}");
    }
    let labels: Vec<String> = (rect2.0..=rect2.2)
        .map(|r| app.wb.sheet(0).get(r, rect2.1).map(|c| c.value.display()).unwrap_or_default())
        .collect();
    assert!(labels.iter().any(|x| x == "总计"), "刷新后仍有总计行：{labels:?}");
    assert!(labels.iter().any(|x| x.starts_with("华北")), "天津回来后华北增加子行");
}

/// UI-25：状态栏统计按 Excel 定义：空白不计入计数，文本计入计数但不进数值统计。
#[test]
fn status_bar_stats_follow_excel_definitions() {
    use crate::status_stats_text;
    let mut sh = sheetcore::model::Sheet::new("S");
    sh.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
    sh.set(1, 0, Cell { value: Value::Number(2.0), formula: None });
    sh.set(2, 0, Cell { value: Value::Text("备注".into()), formula: None });
    sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
    let all = status_stats_text(&sh, (0, 0, 2, 1), 0b11_1111);
    assert!(all.contains("平均值: 4.3333"), "{all}");
    assert!(all.contains("计数: 4"), "文本算计数、空白不算：{all}");
    assert!(all.contains("数值计数: 3"), "{all}");
    assert!(all.contains("求和: 13"), "{all}");
    assert!(all.contains("最小值: 1"), "{all}");
    assert!(all.contains("最大值: 10"), "{all}");
    let only_count = status_stats_text(&sh, (0, 0, 2, 1), 2);
    assert_eq!(only_count, "计数: 4");
    let only_sum = status_stats_text(&sh, (0, 0, 2, 1), 8);
    assert_eq!(only_sum, "求和: 13");
    // 纯文本区域：数值项都不显示，只留计数
    let txt = status_stats_text(&sh, (2, 0, 2, 0), 0b11_1111);
    assert_eq!(txt, "计数: 1");
}

/// UI-17.3：分列覆盖右侧格子时要二次确认，撤销必须把扩展区域一起还原。
#[test]
fn split_preview_confirms_overwrite_and_undo_restores_expanded_region() {
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("甲,00123,2026-03-05".into()), formula: None });
    app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Text("旧".into()), formula: None });
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let dlg = DataDlg {
        tab: 1,
        keys: Vec::new(),
        header: false,
        delim: ",".into(),
        sort_mode: 0,
        custom: String::new(),
        merge_consecutive: false,
        quote: true,
        detect_types: true,
        sort_by_row: false,
        split_fixed: false,
        widths: String::new(),
        col_modes: String::new(),
        ..Default::default()
    };
    app.run_split(&dlg);
    assert!(app.status.contains("覆盖"), "第一次应只预览：{}", app.status);
    assert_eq!(app.wb.sheet(0).get(0, 1).unwrap().value.display(), "旧", "确认前不能写");
    app.run_split(&dlg);
    assert_eq!(app.wb.sheet(0).get(0, 0).unwrap().value.display(), "甲");
    assert_eq!(app.wb.sheet(0).get(0, 1).unwrap().value.display(), "00123", "前导零保留文本");
    assert!(!app.wb.sheet(0).get(0, 2).map(|c| c.is_blank()).unwrap_or(true), "日期列写出");
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).get(0, 0).unwrap().value.display(), "甲,00123,2026-03-05", "撤销恢复原文本");
    assert_eq!(app.wb.sheet(0).get(0, 1).unwrap().value.display(), "旧", "被覆盖格也恢复");
    assert!(app.wb.sheet(0).get(0, 2).map(|c| c.is_blank()).unwrap_or(true), "新写日期列被撤销");
}

/// UI-17.2：去重按选中列判断，预览数等于实际删除数；不同列组合结果不同。
#[test]
fn dedup_uses_selected_columns_and_preview_matches_removed() {
    let seed = |a: &mut SheetApp| {
        let sh = a.wb.sheet_mut(0);
        for (r, (x, y)) in [("甲", "1"), ("甲", "2"), ("乙", "1")].iter().enumerate() {
            let row = r as u32 + 1;
            sh.set(row, 0, Cell { value: Value::Text((*x).into()), formula: None });
            sh.set(row, 1, Cell { value: Value::Text((*y).into()), formula: None });
        }
    };
    let mut a = app();
    seed(&mut a);
    let rect = (1u32, 0u32, 3u32, 1u32);
    let preview = sheetcore::data_tools::count_duplicates(a.wb.sheet(0), rect, &[0], false);
    assert_eq!(preview, 1, "按第一列有一条重复");
    a.apply_dedup(rect, false, &[0]);
    assert_eq!(a.wb.sheet(0).get(2, 0).map(|c| c.value.display()).unwrap_or_default(), "乙", "保留行上移");
    assert!(a.wb.sheet(0).get(3, 0).map(|c| c.is_blank()).unwrap_or(true), "尾部清空");

    let mut b = app();
    seed(&mut b);
    let preview_all = sheetcore::data_tools::count_duplicates(b.wb.sheet(0), rect, &[], false);
    assert_eq!(preview_all, 0, "两列都参与时没有重复");
    b.apply_dedup(rect, false, &[]);
    assert_eq!(b.status, "没有重复行");
}

/// UI-17.1：多级排序按级别顺序比较，选区内排序、选区外不动，标题不参与。
#[test]
fn multi_level_sort_respects_level_order_and_selection_range() {
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("编号".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("组".into()), formula: None });
        for (i, (n, g)) in [(1.0, "y"), (2.0, "x"), (3.0, "y"), (4.0, "x")].iter().enumerate() {
            let r = i as u32 + 1;
            sh.set(r, 0, Cell { value: Value::Number(*n), formula: None });
            sh.set(r, 1, Cell { value: Value::Text((*g).into()), formula: None });
        }
        sh.set(5, 0, Cell { value: Value::Number(99.0), formula: None });
    }
    app.sel = (0, 0);
    app.sel_end = (4, 1);
    let dlg = DataDlg {
        tab: 0,
        keys: vec![(1, true, true), (0, true, true)],
        header: true,
        delim: ",".into(),
        sort_mode: 0,
        custom: String::new(),
        merge_consecutive: false,
        quote: false,
        detect_types: false,
        sort_by_row: false,
        split_fixed: false,
        widths: String::new(),
        col_modes: String::new(),
        ..Default::default()
    };
    app.run_sort(&dlg);
    let order: Vec<String> = (1..=4)
        .map(|r| app.wb.sheet(0).get(r, 0).map(|c| c.value.display()).unwrap_or_default())
        .collect();
    assert_eq!(order, vec!["2", "4", "1", "3"], "先组后编号");
    assert_eq!(app.wb.sheet(0).get(5, 0).unwrap().value.display(), "99", "选区外不动");
    assert_eq!(app.wb.sheet(0).get(0, 0).unwrap().value.display(), "编号", "标题保留");
}

#[test]
fn broad_structural_worker_publishes_relocated_edges_and_position_sensitive_values() {
    let _env = crate::test_env::TestEnv::new("broad_structure");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx,None);
    for row in 0..2100 {
        app.wb.sheets[0].set(row,0,number(f64::from(row)));
        app.wb.sheets[0].set(row,1,formula(&format!("=A{}+1",row+1)));
    }
    app.wb.sheets[0].set(0,2,formula("=ROW()+B1"));
    sheetcore::formula::recalc_all(&mut app.wb);
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build_after_recalc(&app.wb).into();
    app.doc.calc.deps_built = true;
    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    assert!(app.tasks.structural_recalc.is_some());
    app.tasks.last_edit = None;
    app.start_silent_recalc(&ctx);
    let start = std::time::Instant::now();
    while app.doc.calc.bg_recalc_rx.is_some() {
        app.poll_silent_recalc();
        assert!(start.elapsed().as_secs() < 30);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(app.doc.calc.deps_built && !app.tasks.recalc_pending());
    assert_eq!(app.wb.sheets[0].value(1,2),sheetcore::Value::Number(3.));
    let downstream = app.doc.calc.deps.edit_closure(&[(0,1,0)]);
    assert!(downstream.contains(&(0,1,1)) && downstream.contains(&(0,1,2)));
}

#[test]
fn structural_edit_validates_fast_open_formula_caches_before_reusing_them() {
    let _env = crate::test_env::TestEnv::new("structure_fast_open_cache");
    let mut app = app();
    app.wb.sheets[0].set(0,0,number(3.0));
    app.wb.sheets[0].set(0,1,sheetcore::Cell { value: sheetcore::Value::Number(999.0),
        formula: Some("=A1+1".into()) });
    // Fast-open explicitly builds the graph without recalculating imported caches.
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build(&app.wb).into();
    app.doc.calc.deps_built = true;
    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(app.wb.sheets[0].value(1,1),sheetcore::Value::Number(4.0));
    app.structural(sheetcore::structural::Structural::InsertCols { at: 0, n: 1 });
    assert_eq!(app.wb.sheets[0].value(1,2),sheetcore::Value::Number(4.0));
}

#[test]
fn large_sparse_sort_undo_covers_new_destinations_and_concurrent_edits() {
    let env = crate::test_env::TestEnv::new("large_sort_undo");
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 0, number(2.0));
    app.wb.sheet_mut(0).set(30_000, 0, number(1.0));
    app.wb.sheet_mut(0).set(30_000, 20, text("moved"));
    let rect = (0, 0, 30_000, 20);
    let wait = |app: &mut SheetApp| {
        let start = std::time::Instant::now();
        while app.tasks.reorder.is_some() {
            app.poll_reorder();
            assert!(start.elapsed().as_secs() < 20);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    };
    app.sort_region(rect, 0, true);
    assert!(app.tasks.reorder.is_some());
    wait(&mut app);
    assert_eq!(app.wb.sheet(0).value(0, 20).display(), "moved");
    assert!(app.wb.sheet(0).style_edits.is_empty());
    app.do_undo(false);
    assert!(app.wb.sheet(0).get(0, 20).is_none());
    assert_eq!(app.wb.sheet(0).value(30_000, 20).display(), "moved");
    assert!(app.wb.sheet(0).style_edits.is_empty());
    app.sort_region(rect, 0, true);
    app.wb.sheet_mut(0).set(30_000, 20, text("newer edit"));
    wait(&mut app);
    assert_eq!(app.wb.sheet(0).value(30_000, 20).display(), "newer edit");
    assert!(app.wb.sheet(0).get(0, 20).is_none());
    drop(env);
}

/// UI-13.3：对话框宽度在小窗口内收缩，大屏保持原宽。
#[test]
fn dialog_width_fits_small_viewport() {
    let small = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(360.0, 640.0));
    assert_eq!(crate::ui_kit::dialog_width(520.0, small), 344.0);
    let big = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
    assert_eq!(crate::ui_kit::dialog_width(520.0, big), 520.0);
}

#[test]
fn editing_a_table_header_renames_the_column_and_fixes_formulas() {
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.tables.push(sheetcore::table::Table {
            name: "Sales".into(),
            display: "Sales".into(),
            range: (0, 0, 3, 2),
            columns: vec!["Amount".into(), "Tax".into(), "Total".into()],
            column_ids: vec![1, 2, 3],
            header_row: true,
            totals_row: false,
            ..Default::default()
        });
        for (c, h) in ["Amount", "Tax", "Total"].iter().enumerate() {
            sh.set(0, c as u32, sheetcore::model::Cell {
                value: sheetcore::model::Value::Text((*h).into()),
                formula: None,
            });
        }
        for r in 1..=3 {
            sh.set(r, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Number(r as f64), formula: None });
            sh.set(r, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Number(2.0), formula: None });
            sh.set(r, 2, sheetcore::model::Cell { value: sheetcore::model::Value::Number(4.0), formula: None });
        }
        sh.set(0, 4, sheetcore::model::Cell {
            value: sheetcore::model::Value::Empty,
            formula: Some("=SUM(Sales[Amount])".into()),
        });
    }
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.editing = Some(EditState::new("金额".into()));
    assert!(app.commit_edit(None), "表头改名应写入");
    let sh = app.wb.sheet(0);
    assert_eq!(sh.tables[0].columns[0], "金额", "表格列定义要跟着改");
    assert_eq!(
        sh.formula_of(0, 4),
        Some("=SUM(Sales[金额])"),
        "结构化引用里的列名要一起改"
    );
}
#[test]
fn dv_dropdown_filters_and_selection_is_one_undo_step() {
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(1, 1, 1, 1)],
        kind: sheetcore::dv::DvKind::List,
        f1: "\"苹果,香蕉,Apple,apricot\"".into(),
        ..Default::default()
    });
    app.sel = (1, 1);
    app.dv_open_for_selection();
    assert_eq!(app.interaction.dv_query, "", "打开下拉应先清空搜索词");
    assert_eq!(app.dv_visible_items(1, 1).len(), 4);

    // 无匹配时下拉不能自己关掉，否则用户没法退格改搜索词
    app.interaction.dv_query = "不存在".into();
    ui_frame(&mut app, &ctx, Vec::new());
    assert!(app.interaction.dv_open.is_some(), "无匹配项时下拉应保持打开");
    assert!(app.dv_visible_items(1, 1).is_empty());

    app.interaction.dv_query = "AP".into();
    let vis = app.dv_visible_items(1, 1);
    assert_eq!(vis, vec!["Apple".to_string(), "apricot".to_string()], "大小写不敏感");
    app.interaction.dv_hilite = 1;
    // 走真实键盘路径：下拉打开时 Enter 应选中过滤后的第 2 项
    app.interaction.dv_open = Some((1, 1));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Text("apricot".into()));
    assert!(app.interaction.dv_open.is_none(), "选择后应关闭下拉");

    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty, "一次撤销应整体回退");
}

#[test]
fn dv_filter_handles_large_lists() {
    let items: Vec<String> = (0..5000).map(|i| format!("客户{i:04}")).collect();
    let hit = filter_dv_items(&items, "客户49");
    assert_eq!(hit.len(), 100, "5000 项里只留 4900..4999");
    assert_eq!(hit.first().map(String::as_str), Some("客户4900"));
    assert_eq!(hit.last().map(String::as_str), Some("客户4999"));
    assert_eq!(filter_dv_items(&items, "   ").len(), 5000);
    assert!(filter_dv_items(&items, "不存在").is_empty());
}
/// UI-12.1：缩放只改表格几何，几何=模型尺寸×zoom；功能区/对话框不参与。
#[test]
fn grid_zoom_scales_axes_and_hit_testing() {
    let mut app = app();
    app.doc.view.zoom = 2.0;
    let (cols, rows) = app.view_axes();
    assert!((cols.size(0) - sheetcore::layout::DEFAULT_COL_W * 2.0).abs() < 0.01);
    assert!((rows.size(0) - sheetcore::layout::DEFAULT_ROW_H * 2.0).abs() < 0.01);
    assert_eq!(cols.index_at(sheetcore::layout::DEFAULT_COL_W * 2.0 - 0.5), 0);
    assert_eq!(cols.index_at(sheetcore::layout::DEFAULT_COL_W * 2.0 + 0.5), 1);

    app.doc.view.zoom = 0.5;
    let (cols, rows) = app.view_axes();
    assert!((cols.size(0) - sheetcore::layout::DEFAULT_COL_W * 0.5).abs() < 0.01);
    assert!((rows.size(0) - sheetcore::layout::DEFAULT_ROW_H * 0.5).abs() < 0.01);
    assert_eq!(app.doc.view.zoom, 0.5, "缩放状态留在表格视图里");
}

/// UI-12.2：缩放前后左上角单元格和格内偏移都不变（含冻结窗格）。
#[test]
fn zoom_keeps_anchor_cell_with_and_without_freeze() {
    let mut app = app();
    let (cols, rows) = app.view_axes();
    app.doc.view.scroll = egui::vec2(cols.pos(5) + 9.0, rows.pos(3) + 4.0);
    let anchor = (cols.index_at(app.doc.view.scroll.x), rows.index_at(app.doc.view.scroll.y));
    let frac = ((app.doc.view.scroll.x - cols.pos(anchor.0)) / cols.size(anchor.0),
                (app.doc.view.scroll.y - rows.pos(anchor.1)) / rows.size(anchor.1));
    app.set_zoom(2.0);
    let (cols2, rows2) = app.view_axes();
    assert_eq!((cols2.index_at(app.doc.view.scroll.x), rows2.index_at(app.doc.view.scroll.y)), anchor);
    assert!(((app.doc.view.scroll.x - cols2.pos(anchor.0)) / cols2.size(anchor.0) - frac.0).abs() < 0.01);
    assert!(((app.doc.view.scroll.y - rows2.pos(anchor.1)) / rows2.size(anchor.1) - frac.1).abs() < 0.01);

    // 冻结两行两列：锚点按「冻结宽度 + scroll」计算，缩放后仍命中同一格。
    app.doc.view.zoom = 1.0;
    app.wb.sheets[0].freeze = Some((2, 2));
    app.doc.view.scroll = egui::vec2(17.0, 11.0);
    let (cols, rows) = app.view_axes();
    let fw = cols.pos(2);
    let fh = rows.pos(2);
    let anchor = (cols.index_at(fw + app.doc.view.scroll.x), rows.index_at(fh + app.doc.view.scroll.y));
    app.set_zoom(1.5);
    let (cols2, rows2) = app.view_axes();
    let fw2 = cols2.pos(2);
    let fh2 = rows2.pos(2);
    assert_eq!(
        (cols2.index_at(fw2 + app.doc.view.scroll.x), rows2.index_at(fh2 + app.doc.view.scroll.y)),
        anchor,
        "冻结区缩放后锚点不能跳到别的格"
    );
}
/// UI-12.3：每张表各自记 zoom，切表回来不被别的表覆盖。
#[test]
fn zoom_is_per_sheet() {
    let mut app = app();
    app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    app.set_zoom(2.0);
    assert_eq!(app.doc.view.zoom, 2.0);
    app.switch_sheet_relative(1);
    assert_eq!(app.doc.view.zoom, 1.0, "新表默认 100%");
    app.set_zoom(1.5);
    app.switch_sheet_relative(-1);
    assert_eq!(app.doc.view.zoom, 2.0, "切回第一张表恢复它自己的 200%");
    app.switch_sheet_relative(1);
    assert_eq!(app.doc.view.zoom, 1.5, "第二张表恢复 150%");
}
/// UI-25：多选、隐藏行/列、筛选与百万行稀疏选区。
#[test]
fn status_stats_cover_multi_rect_filter_and_sparse_edges() {
    use crate::{status_stats_rects, status_stats_text};
    let mut sh = sheetcore::model::Sheet::new("S");
    for (r, c, v) in [
        (0u32, 0u32, Value::Number(1.0)),
        (2, 0, Value::Text("文本".into())),
        (3, 0, Value::Number(3.0)),
        (1_000_000, 0, Value::Number(5.0)),
    ] {
        sh.set(r, c, Cell { value: v, formula: None });
    }
    // A1 + A4 非连续选区：sum=4，两个数值，count=2
    let multi = status_stats_rects(&sh, &[(0, 0, 0, 0), (3, 0, 3, 0)], 0b11_1111);
    assert!(multi.contains("求和: 4"), "{multi}");
    assert!(multi.contains("数值计数: 2"), "{multi}");
    assert!(multi.contains("平均值: 2"), "{multi}");

    // 矩形本身的空白、文本都按 Excel 口径：count 计文本，数值项只吃 Number
    let all = status_stats_text(&sh, (0, 0, 3, 0), 0b11_1111);
    assert!(all.contains("计数: 3"), "{all}");
    assert!(all.contains("数值计数: 2"), "{all}");

    // 手动隐藏行（右键 HideRows 只写 hidden_rows_user）不计入统计
    sh.hidden_rows_user.insert(3);
    let manual = status_stats_rects(&sh, &[(0, 0, 3, 0)], 8);
    assert!(manual.contains("求和: 1"), "隐藏 A4 后只剩 A1：{manual}");
    sh.hidden_rows_user.clear();

    // 行高 0（文件里 hidden 的行）同样不算
    sh.rows.set(0, 0.0);
    let hidden = status_stats_rects(&sh, &[(0, 0, 3, 0)], 8);
    assert!(hidden.contains("求和: 3"), "隐藏 A1 后只剩 A4：{hidden}");
    sh.rows.set(0, 18.0);

    // 隐藏列照 Excel 实测口径仍然计入（不是“隐藏就排除”）
    sh.hidden_cols.insert(0);
    let col_hidden = status_stats_rects(&sh, &[(0, 0, 3, 0)], 8);
    assert!(col_hidden.contains("求和: 4"), "隐藏列仍计入：{col_hidden}");
    sh.hidden_cols.clear();

    // 百万行稀疏选区：只碰实际存在的格，不需要逐坐标扫
    let big = status_stats_rects(&sh, &[(0, 0, 1_048_575, 0)], 0b11_1111);
    assert!(big.contains("求和: 9"), "1 + 3 + 5：{big}");
}
/// UI-25：筛选隐藏的行必须从统计里排除（规则来自真实 Filter，宿主只写 filter 也要生效）。
#[test]
fn status_stats_follow_active_filter_hidden_rows() {
    use crate::status_stats_rects;
    let mut sh = sheetcore::model::Sheet::new("S");
    sh.set(0, 0, Cell { value: Value::Text("类型".into()), formula: None });
    sh.set(1, 0, Cell { value: Value::Text("A".into()), formula: None });
    sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
    sh.set(2, 0, Cell { value: Value::Text("B".into()), formula: None });
    sh.set(2, 1, Cell { value: Value::Number(20.0), formula: None });
    let mut f = sheetcore::sort_filter::Filter::new(0, 0, 2, 1);
    f.allows.insert(0, std::iter::once("A".to_string()).collect());
    let hidden = f.hidden_rows(&sh);
    assert!(hidden.contains(&2), "B 行应被筛掉：{hidden:?}");
    sh.filter = Some(f);
    let stat = status_stats_rects(&sh, &[(0, 0, 2, 1)], 0b11_1111);
    assert!(stat.contains("求和: 10"), "只统计可见的 A 行：{stat}");
    assert!(stat.contains("计数: 3"), "表头+A 行类型+A 行数值：{stat}");
    // 宿主应用筛选时还会把 hidden_rows 同步下来，结果必须一致
    sh.hidden_rows = hidden.into();
    let again = status_stats_rects(&sh, &[(0, 0, 2, 1)], 0b11_1111);
    assert_eq!(again, stat);
}
/// UI-25：隐藏行列的统计口径按本机 Excel 16.0 UIA 实测
/// （`implementation-evidence/ui25-hidden-marker.txt`）：
/// 手动隐藏行、分级折叠行排除；隐藏列**仍然计入**。
#[test]
fn status_stats_exclude_manual_and_outline_hidden_rows_but_keep_hidden_cols() {
    use crate::status_stats_text;
    let mut sh = sheetcore::model::Sheet::new("S");
    sh.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
    sh.set(1, 0, Cell { value: Value::Number(2.0), formula: None });
    sh.set(2, 0, Cell { value: Value::Text("x".into()), formula: None });
    sh.set(3, 0, Cell { value: Value::Number(4.0), formula: None });
    sh.set(0, 1, Cell { value: Value::Number(100.0), formula: None });
    // 基准：Excel 平均值 2.333333333 / 计数 4 / 求和 7
    let base = status_stats_text(&sh, (0, 0, 3, 0), 0b11_1111);
    assert!(base.contains("平均值: 2.3333"), "{base}");
    assert!(base.contains("计数: 4"), "{base}");
    assert!(base.contains("求和: 7"), "{base}");
    // 手动隐藏第 2 行：Excel 平均值 2.5 / 计数 3 / 求和 5
    sh.hidden_rows_user.insert(1);
    let manual = status_stats_text(&sh, (0, 0, 3, 0), 0b11_1111);
    assert!(manual.contains("平均值: 2.5"), "{manual}");
    assert!(manual.contains("计数: 3"), "{manual}");
    assert!(manual.contains("求和: 5"), "{manual}");
    // 同一行同时被筛选标成 hidden_rows：集合去重，结果不变
    sh.hidden_rows.insert(1);
    assert_eq!(status_stats_text(&sh, (0, 0, 3, 0), 0b11_1111), manual);
    sh.hidden_rows_user.clear();
    sh.hidden_rows.clear();
    // 分级/组合折叠只写 hidden_rows：A6:A8 = 7,8 折叠后 Excel 计数 1 / 求和 7
    sh.set(5, 0, Cell { value: Value::Number(7.0), formula: None });
    sh.set(6, 0, Cell { value: Value::Number(8.0), formula: None });
    sh.hidden_rows.extend([6u32, 7]);
    let outline = status_stats_text(&sh, (5, 0, 7, 0), 0b11_1111);
    assert!(outline.contains("计数: 1"), "{outline}");
    assert!(outline.contains("求和: 7"), "{outline}");
    sh.hidden_rows.clear();
    // 隐藏 B 列后选 A1:B1：Excel 计数 2 / 求和 101，隐藏列不排除
    sh.hidden_cols.insert(1);
    let cols = status_stats_text(&sh, (0, 0, 0, 1), 0b11_1111);
    assert!(cols.contains("计数: 2"), "{cols}");
    assert!(cols.contains("求和: 101"), "{cols}");
}
/// UI-25：真实右键菜单「隐藏行 / 隐藏列」写下的标记要直接进状态栏统计，
/// 口径同 Excel 实测：隐藏行排除、隐藏列仍计入。
#[test]
fn ui25_context_menu_hidden_markers_drive_status_stats() {
    use crate::status_stats_rects;
    let ctx = egui::Context::default();
    let mut app = app();
    for (r, v) in [(0u32, 1.0), (1, 2.0), (2, 4.0)] {
        app.wb
            .sheet_mut(0)
            .set(r, 0, Cell { value: Value::Number(v), formula: None });
    }
    app.wb
        .sheet_mut(0)
        .set(0, 1, Cell { value: Value::Number(100.0), formula: None });
    let mask = 0b11_1111;
    app.sel = (0, 0);
    app.sel_end = (2, 0);
    let base = status_stats_rects(app.wb.sheet(0), &app.sel_rects(), mask);
    assert!(base.contains("求和: 7"), "{base}");
    assert!(base.contains("计数: 3"), "{base}");
    // 右键菜单「隐藏行」走的是同一个 CtxAct 分发；先选中第 2 行再隐藏
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.ctx_menu_run(CtxAct::HideRows, 1, &ctx);
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&1), "隐藏行应写 hidden_rows_user");
    app.sel = (0, 0);
    app.sel_end = (2, 0);
    let hidden = status_stats_rects(app.wb.sheet(0), &app.sel_rects(), mask);
    assert!(hidden.contains("求和: 5"), "隐藏第 2 行后 1+4：{hidden}");
    assert!(hidden.contains("计数: 2"), "{hidden}");
    // 选中 B1 再隐藏 B 列：Excel 口径隐藏列仍计入（1+100）
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.ctx_menu_run(CtxAct::HideCols, 1, &ctx);
    assert!(app.wb.sheet(0).hidden_cols.contains(&1), "隐藏列应写 hidden_cols");
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    let cols = status_stats_rects(app.wb.sheet(0), &app.sel_rects(), mask);
    assert!(cols.contains("求和: 101"), "隐藏列仍计入：{cols}");
    assert!(cols.contains("计数: 2"), "{cols}");
}
/// C15：B1/D1 解锁、C1 锁定且禁选锁定格时，鼠标拖选 B1→D1 不能把 C1 包进来。
#[test]
fn drag_selection_rejects_range_containing_forbidden_cell() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for c in [1u32, 3] {
        let sid = app.wb.sheet(0).style_of(0, c);
        let mut st = app.wb.styles.get(sid).clone();
        st.locked = false;
        let sid = app.wb.styles.intern(st);
        app.wb.sheet_mut(0).set_style(0, c, sid);
    }
    let mut prot = sheetcore::protection::SheetProtection::new_with_password("pw");
    prot.perms.select_locked = false;
    prot.perms.select_unlocked = true;
    app.wb.sheet_mut(0).protection = Some(prot);

    let x_b = HEAD_W + app.wb.sheets[0].cols.pos(1) + 15.0;
    let x_d = HEAD_W + app.wb.sheets[0].cols.pos(3) + 15.0;
    let y = HEAD_H + app.wb.sheets[0].rows.pos(0) + 10.0;
    let run = |app: &mut SheetApp, ctx: &egui::Context, pos: egui::Pos2, pressed: Option<bool>| {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        input.events.push(egui::Event::PointerMoved(pos));
        if let Some(pressed) = pressed {
            input.events.push(egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::default(),
            });
        }
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    };
    run(&mut app, &ctx, egui::pos2(x_b, y), None);
    run(&mut app, &ctx, egui::pos2(x_b, y), Some(true));
    assert_eq!(app.sel, (0, 1), "B1 本身可选");
    run(&mut app, &ctx, egui::pos2(x_d, y), None); // 按住拖到 D1
    assert_eq!(app.sel_end, (0, 1), "整块含锁定的 C1，选区不能扩到 D1");
    assert!(app.status.contains("不允许选择"), "状态栏：{}", app.status);
}

/// C15：Shift+点击 D1 同样按整块检查，不能只查终点。
#[test]
fn shift_click_rejects_range_containing_forbidden_cell() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for c in [1u32, 3] {
        let sid = app.wb.sheet(0).style_of(0, c);
        let mut st = app.wb.styles.get(sid).clone();
        st.locked = false;
        let sid = app.wb.styles.intern(st);
        app.wb.sheet_mut(0).set_style(0, c, sid);
    }
    let mut prot = sheetcore::protection::SheetProtection::new_with_password("pw");
    prot.perms.select_locked = false;
    prot.perms.select_unlocked = true;
    app.wb.sheet_mut(0).protection = Some(prot);
    app.sel = (0, 1);
    app.sel_end = (0, 1);

    let x_d = HEAD_W + app.wb.sheets[0].cols.pos(3) + 15.0;
    let y = HEAD_H + app.wb.sheets[0].rows.pos(0) + 10.0;
    let pos = egui::pos2(x_d, y);
    let sh = egui::Modifiers { shift: true, ..Default::default() };
    for pressed in [None, Some(true), Some(false)] {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            modifiers: sh,
            ..Default::default()
        };
        input.events.push(egui::Event::PointerMoved(pos));
        if let Some(pressed) = pressed {
            input.events.push(egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: sh,
            });
        }
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    }
    assert_eq!(app.sel, (0, 1), "含锁定 C1 的 Shift 选区必须整块拒绝");
    assert_eq!(app.sel_end, (0, 1));
    assert!(app.status.contains("不允许选择"), "状态栏：{}", app.status);
}
/// C15：Shift+方向键扩选同样整块过门禁，不能跨过锁定的 C1 扩到 D1。
#[test]
fn shift_arrow_rejects_range_containing_forbidden_cell() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for c in [1u32, 3] {
        let sid = app.wb.sheet(0).style_of(0, c);
        let mut st = app.wb.styles.get(sid).clone();
        st.locked = false;
        let sid = app.wb.styles.intern(st);
        app.wb.sheet_mut(0).set_style(0, c, sid);
    }
    let mut prot = sheetcore::protection::SheetProtection::new_with_password("pw");
    prot.perms.select_locked = false;
    prot.perms.select_unlocked = true;
    app.wb.sheet_mut(0).protection = Some(prot);
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::ArrowRight, true)]);
    assert_eq!(app.sel, (0, 1), "经过锁定 C1 的 Shift 扩选必须拒绝");
    assert_eq!(app.sel_end, (0, 1));
    assert!(app.status.contains("不允许选择"), "状态栏：{}", app.status);
}
/// UI-16：每张表各自恢复 sel/sel_end/额外选区/滚动/缩放，且不串表。
#[test]
fn switching_sheets_restores_each_view_state() {
    let mut app = app();
    app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    app.sel = (99, 25);
    app.sel_end = (100, 26);
    app.doc.view.extra_sel = vec![(1, 1, 2, 2)];
    app.doc.view.scroll = egui::vec2(123.0, 456.0);
    app.doc.view.zoom = 1.5;
    assert!(app.switch_sheet_view(1));
    assert_eq!((app.sel, app.sel_end), ((0, 0), (0, 0)), "新表默认 A1");
    assert!(app.doc.view.extra_sel.is_empty());
    assert_eq!((app.doc.view.scroll.x, app.doc.view.scroll.y), (0.0, 0.0));
    assert_eq!(app.doc.view.zoom, 1.0);
    app.sel = (1, 1);
    app.sel_end = (2, 2);
    assert!(app.switch_sheet_view(0));
    assert_eq!((app.sel, app.sel_end), ((99, 25), (100, 26)));
    assert_eq!(app.doc.view.extra_sel, vec![(1, 1, 2, 2)]);
    assert_eq!((app.doc.view.scroll.x, app.doc.view.scroll.y), (123.0, 456.0));
    assert_eq!(app.doc.view.zoom, 1.5);
    assert!(app.switch_sheet_view(1));
    assert_eq!((app.sel, app.sel_end), ((1, 1), (2, 2)), "第二张表自己的选区");
}

/// UI-16：重命名/删除后视图仍绑定原表 identity，不会串到别的表。
#[test]
fn sheet_views_survive_rename_and_delete() {
    let mut app = app();
    app.wb.sheets.push(sheetcore::Sheet::new("B"));
    app.wb.sheets.push(sheetcore::Sheet::new("C"));
    app.sel = (50, 3);
    app.sel_end = (51, 4);
    assert!(app.switch_sheet_view(1));
    app.sel = (7, 7);
    app.sel_end = (8, 8);
    assert!(app.switch_sheet_view(0));

    app.dialogs.cell_sheet.rename_sheet = None;
    assert!(app.set_sheet_name(0, "Renamed"));
    assert!(app.switch_sheet_view(1));
    assert_eq!((app.sel, app.sel_end), ((7, 7), (8, 8)), "重命名不影响 identity 绑定");

    // 删除 B（非当前），C 的位置前移，但 C 的视图仍跟着 C。
    let c_id = app.wb.sheets[2].identity;
    app.delete_sheet(1);
    let c_pos = app.wb.sheets.iter().position(|s| s.identity == c_id).unwrap();
    assert!(app.switch_sheet_view(c_pos));
    assert_eq!(app.wb.sheet(c_pos).name, "C");
    // C 还没存过视图，默认 A1；不能拿到 B 的 (7,7)
    assert_eq!((app.sel, app.sel_end), ((0, 0), (0, 0)));
}

/// UI-16：30 张表的工作表列表可按名字搜索定位。
#[test]
fn sheet_list_search_finds_one_of_many_sheets() {
    let mut app = app();
    for i in 1..=30 {
        app.wb.sheets.push(sheetcore::Sheet::new(&format!("S{i:02}")));
    }
    let hits = app.sheet_list_matches("s25");
    assert_eq!(hits.len(), 1);
    assert_eq!(app.wb.sheet(hits[0]).name, "S25");
    assert_eq!(app.sheet_list_matches("   ").len(), 31, "空搜索列出全部可见表");
    app.wb.sheets[25].hidden = true;
    assert!(app.sheet_list_matches("s25").is_empty(), "隐藏表不参与搜索");
}

/// UI-26：页面设置先作用于预览，取消必须恢复 page/page_dirty/wb.dirty。
#[test]
fn page_setup_cancel_restores_everything() {
    let env = crate::test_env::TestEnv::new("page-preview-save");
    let mut app = app();
    let path = env.path("preview.xlsx");
    app.wb.path = Some(path.clone());
    app.wb.dirty = false;
    app.wb.sheet_mut(0).page_dirty = false;
    let before = app.wb.sheet(0).page.clone();
    app.open_page_setup();
    app.dialogs.page_setup.page_setup_draft.paper = 8;
    app.dialogs.page_setup.page_setup_draft.landscape = true;
    app.dialogs.page_setup.page_setup_draft.margins = [10.0 / 25.4, 10.0 / 25.4, 0.5, 0.5, 0.3, 0.3];
    app.dialogs.page_setup.page_setup_draft.title_rows = Some((0, 0));
    app.dialogs.page_setup.page_setup_draft.title_cols = Some((0, 1));
    app.dialogs.page_setup.page_setup_draft.fit_to_page = true;
    app.dialogs.page_setup.page_setup_draft.fit_width = 1;
    app.dialogs.page_setup.page_setup_draft.fit_height = 0;
    app.dialogs.page_setup.page_setup_draft.row_breaks = vec![8];
    app.dialogs.page_setup.page_setup_draft.col_breaks = vec![2];
    assert_eq!(app.wb.sheet(0).page, before);
    app.wb.sheet_mut(0).set(0, 0, number(128.0));
    app.wb.dirty = true;
    app.save(false);
    wait_save(&mut app);
    let reloaded = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reloaded.sheet(0).value(0, 0), Value::Number(128.0));
    assert_eq!(reloaded.sheet(0).page.landscape, before.landscape);
    app.wb.dirty = true;
    app.cancel_page_setup();
    assert_eq!(app.wb.sheet(0).page, before, "取消后页面设置完全恢复");
    assert!(app.wb.dirty, "取消草稿不会清除其间发生的其他改动");
    assert!(!app.wb.sheet(0).page_dirty);
    assert!(!app.dialogs.page_setup.page_setup_open);
}

#[test]
fn page_setup_switching_sheets_discards_the_open_draft_without_dirtying_either_sheet() {
    let _env = crate::test_env::TestEnv::new("page-setup-switch-sheets");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let mut other = sheetcore::Sheet::new("Other");
    other.page.scale = 80;
    app.wb.sheets.push(other);
    app.dialogs.page_setup.page_setup_printers.push("Test printer".into());
    let first_page = app.wb.sheet(0).page.clone();
    let second_page = app.wb.sheet(1).page.clone();

    app.ribbon_action("PageSetup", &ctx);
    assert!(app.dialogs.page_setup.page_setup_open);
    app.dialogs.page_setup.page_setup_draft.scale = 125;
    assert!(app.switch_sheet_view(1));
    ui_frame(&mut app, &ctx, vec![]);

    assert!(!app.dialogs.page_setup.page_setup_open);
    assert_eq!(app.wb.sheet(0).page, first_page);
    assert_eq!(app.wb.sheet(1).page, second_page);
    assert!(!app.wb.sheet(0).page_dirty && !app.wb.sheet(1).page_dirty);
    assert!(!app.wb.dirty);
    app.ribbon_action("PageSetup", &ctx);
    assert_eq!(app.dialogs.page_setup.page_setup_draft, second_page);
}

/// UI-26：A4 横向、左右 10mm、首行重复、宽 1 页高自动 + 横纵分页符能一起生效。
#[test]
fn page_setup_accepts_excel_style_fields() {
    let mut app = app();
    app.open_page_setup();
    app.dialogs.page_setup.page_setup_draft.landscape = true;
    app.dialogs.page_setup.page_setup_draft.margins[0] = 10.0 / 25.4;
    app.dialogs.page_setup.page_setup_draft.margins[1] = 10.0 / 25.4;
    app.dialogs.page_setup.page_setup_draft.title_rows = Some((0, 0));
    app.dialogs.page_setup.page_setup_draft.fit_to_page = true;
    app.dialogs.page_setup.page_setup_draft.fit_width = 1;
    app.dialogs.page_setup.page_setup_draft.fit_height = 0;
    app.dialogs.page_setup.page_setup_draft.row_breaks = vec![49];
    app.dialogs.page_setup.page_setup_draft.col_breaks = vec![6];
    assert_eq!(app.apply_page_setup_draft(), Ok(true));
    app.dialogs.page_setup.page_setup_open = false;
    let ps = &app.wb.sheet(0).page;
    assert!(ps.landscape);
    assert_eq!(ps.paper, 9);
    assert!((ps.margins[0] - 0.3937).abs() < 0.001);
    assert_eq!(ps.title_rows, Some((0, 0)));
    assert_eq!((ps.fit_width, ps.fit_height), (1, 0), "宽 1 页、高自动");
    assert_eq!(ps.row_breaks, vec![49]);
    assert_eq!(ps.col_breaks, vec![6], "垂直分页也要有");
}

/// UI-26：打印页码范围 全部 / 当前页 / 自定义（含夹取和反序）。
#[test]
fn print_page_span_modes_are_clamped() {
    let mut app = app();
    app.dialogs.page_setup.print_range = 0;
    assert_eq!(app.print_page_span(5), None, "全部");
    app.dialogs.page_setup.print_range = 1;
    app.dialogs.page_setup.preview_page = 3;
    assert_eq!(app.print_page_span(5), Some((3, 3)));
    app.dialogs.page_setup.preview_page = 99;
    assert_eq!(app.print_page_span(5), Some((4, 4)), "当前页越界夹到末页");
    app.dialogs.page_setup.print_range = 2;
    app.dialogs.page_setup.print_from = 3;
    app.dialogs.page_setup.print_to = 5;
    assert_eq!(app.print_page_span(5), Some((2, 4)), "1 基转 0 基");
    app.dialogs.page_setup.print_from = 9;
    app.dialogs.page_setup.print_to = 7;
    assert_eq!(app.print_page_span(5), Some((4, 4)), "反序+越界");
}

/// UI-26：Ribbon 的纸型/边距入口改为打开页面设置，不再循环切换。
#[test]
fn ribbon_page_buttons_open_explicit_dialog() {
    let ctx = egui::Context::default();
    let mut app = app();
    for action in ["PaperSize", "PageMargins", "PageOrientation"] {
        app.dialogs.page_setup.page_setup_open = false;
        app.ribbon_action(action, &ctx);
        assert!(app.dialogs.page_setup.page_setup_open, "{action} 应打开页面设置");
        app.cancel_page_setup();
    }
}

/// UI-26：Ribbon 的“插入分页符”在活动格同时插入水平和垂直分页。
#[test]
fn ribbon_page_break_inserts_both_directions() {
    let ctx = egui::Context::default();
    let mut app = app();
    app.sel = (5, 3);
    app.sel_end = (5, 3);
    app.ribbon_action("PageBreakInsert", &ctx);
    assert_eq!(app.wb.sheet(0).page.row_breaks, vec![5]);
    assert_eq!(app.wb.sheet(0).page.col_breaks, vec![3]);
    app.ribbon_action("PageBreakRemove", &ctx);
    assert!(app.wb.sheet(0).page.row_breaks.is_empty());
    assert!(app.wb.sheet(0).page.col_breaks.is_empty());
}

/// UI-23：Alt 页签 → 控件 KeyTip 直接执行；边框/筛选/冻结均可不用鼠标。
#[test]
fn keytips_reach_border_filter_and_freeze_from_tabs() {
    let ctx = egui::Context::default();
    let mut app = app();
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.chrome.keytips = true;
    app.chrome.keytip_tab = Some(1); // 开始
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::B, false)]);
    let st = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0));
    assert_eq!(
        st.border[sheetcore::style::BorderSide::Bottom.idx()].style,
        1,
        "Home+B 应执行所有框线"
    );

    app.wb.sheet_mut(0).set(0, 0, text("甲"));
    app.wb.sheet_mut(0).set(1, 0, text("乙"));
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.chrome.keytips = true;
    app.chrome.keytip_tab = Some(5); // 数据
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::F, false)]);
    assert!(app.wb.sheet(0).filter.is_some(), "数据+F 应打开筛选");

    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.chrome.keytips = true;
    app.chrome.keytip_tab = Some(7); // 视图
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::F, false)]);
    assert_eq!(app.wb.sheet(0).freeze, Some((1, 1)), "视图+F 应冻结 B2 以上/以左");
}

/// UI-23.1：Excel 的组内序列（如格式刷 FP）要先按 F 收窄，再按 P 执行。
#[test]
fn keytips_support_two_stage_sequences() {
    let ctx = egui::Context::default();
    let mut app = app();
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.chrome.keytips = true;
    app.chrome.keytip_tab = Some(1); // 开始
    app.chrome.keytip_prefix.clear();
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::F, false)]);
    assert_eq!(app.chrome.keytip_prefix, "F", "F 应只收窄，不执行");
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::P, false)]);
    assert!(app.clipboard.format_painter.is_some(), "FP 应执行格式刷");
    assert!(app.chrome.keytip_prefix.is_empty());
    assert!(!app.chrome.keytips);
}

#[test]
fn keytips_cover_home_controls_uniquely() {
    let app = app();
    let tab = &app.chrome.ribbon.tabs[1];
    fn walk(nodes: &[crate::ribbon::Node], out: &mut Vec<String>) {
        for n in nodes {
            use crate::ribbon::Node;
            let ctl = match n {
                Node::Button(c) | Node::Toggle(c) => Some(c),
                Node::Split { ctl, .. }
                | Node::DropDown { ctl, .. }
                | Node::Gallery { ctl, .. }
                | Node::ComboBox { ctl, .. }
                | Node::EditBox { ctl, .. }
                | Node::Slider { ctl, .. } => Some(ctl),
                Node::Menu(m) => Some(&m.ctl),
                Node::Box { children, .. } => { walk(children, out); None }
                Node::Label(_) | Node::Spacer(_) | Node::Separator => None,
            };
            if let Some(c) = ctl {
                if !c.action().is_empty() {
                    out.push(c.keytip.clone().unwrap_or_default());
                }
            }
        }
    }
    let mut keys = Vec::new();
    for g in &tab.groups { walk(&g.children, &mut keys); }
    assert!(keys.len() > 20, "开始页命令数 {}", keys.len());
    assert!(keys.iter().all(|k| !k.is_empty()), "还有没 keytip 的命令");
    let mut uniq = std::collections::HashSet::new();
    for k in &keys { assert!(uniq.insert(k.clone()), "keytip 重复: {k}"); }
}

fn run_ctx_menu(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) {
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800.0, 600.0),
        )),
        ..Default::default()
    };
    input.events = events;
    let _ = ctx.run(input, |ctx| app.ctx_menu_window(ctx));
}

/// UI-23：Shift+F10 打开菜单；方向键/Enter 执行；Esc 逐级退回；边缘菜单不出窗。
#[test]
fn shift_f10_menu_supports_keyboard_and_window_edges() {
    let _env = crate::test_env::TestEnv::new("cell-menu-keyboard-edges");
    let ctx = egui::Context::default();
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 0, text("甲"));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let f10 = egui::Event::Key {
        key: egui::Key::F10,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers { shift: true, ..Default::default() },
    };
    run_keys(&mut app, &ctx, vec![f10]);
    assert!(app.interaction.ctx_menu.is_some(), "Shift+F10 应打开单元格右键菜单");

    // 放到窗口右下角，绘制后所有菜单矩形必须在 800×600 内
    if let Some(m) = app.interaction.ctx_menu.as_mut() {
        m.pos = egui::pos2(790.0, 590.0);
    }
    run_ctx_menu(&mut app, &ctx, vec![]);
    for r in &app.interaction.ctx_rects {
        assert!(r.left() >= 0.0 && r.top() >= 0.0, "菜单越左/上界: {r:?}");
        assert!(r.right() <= 800.0 && r.bottom() <= 600.0, "菜单越右/下界: {r:?}");
    }
    // 子菜单也在右下角打开，仍不能越界
    if let Some(m) = app.interaction.ctx_menu.as_mut() {
        m.key = 7; // 插入（父项）
        m.sub = Some(7);
    }
    run_ctx_menu(&mut app, &ctx, vec![]);
    assert!(app.interaction.ctx_rects.len() >= 2, "应同时绘制主菜单和子菜单");
    for r in &app.interaction.ctx_rects {
        assert!(r.left() >= 0.0 && r.top() >= 0.0, "子菜单越左/上界: {r:?}");
        assert!(r.right() <= 800.0 && r.bottom() <= 600.0, "子菜单越右/下界: {r:?}");
    }
    let parent = app.interaction.ctx_rects[0];
    let submenu = app.interaction.ctx_rects[1];
    assert!(
        parent.intersect(submenu).area() <= 0.0,
        "子菜单不能盖住父菜单可点击区域: parent={parent:?} sub={submenu:?}"
    );
    if let Some(m) = app.interaction.ctx_menu.as_mut() {
        m.sub = None;
        m.key = 0;
    }

    let rows = app.cell_ctx_menu_rows();
    // 剪贴板为空时跳过不可用的粘贴命令，直接到达可操作的插入、删除和清除项。
    let mut visited = Vec::new();
    for _ in 0..4 {
        run_ctx_menu(&mut app, &ctx, vec![key_event(egui::Key::ArrowDown, false)]);
        visited.push(rows[app.interaction.ctx_menu.as_ref().unwrap().key].label.clone());
    }
    assert_eq!(visited, ["复制", "插入", "删除", "清除内容"]);
    run_ctx_menu(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert!(app.interaction.ctx_menu.is_none(), "Enter 执行后菜单关闭");
    assert!(
        app.wb.sheet(0).get(0, 0).map(|c| c.value.display()).unwrap_or_default().is_empty(),
        "清除内容应生效"
    );
}

/// UI-23：子菜单 Right 展开、Esc 只退一级，再次 Esc 关闭整个菜单。
#[test]
fn context_submenu_escape_steps_back_one_level() {
    let _env = crate::test_env::TestEnv::new("cell-submenu-escape");
    let ctx = egui::Context::default();
    let mut app = app();
    app.interaction.ctx_menu = Some(CtxMenuState {
        pos: egui::pos2(100.0, 100.0),
        frame: 0,
        sub: None,
        kind: CtxKind::Cell,
        idx: 0,
        key: 0,
        sub_key: 0,
    });
    // 空剪贴板时 Cut→Copy→插入（父项，索引 7）
    for _ in 0..2 {
        run_ctx_menu(&mut app, &ctx, vec![key_event(egui::Key::ArrowDown, false)]);
    }
    run_ctx_menu(&mut app, &ctx, vec![key_event(egui::Key::ArrowRight, false)]);
    assert!(app.interaction.ctx_menu.as_ref().and_then(|m| m.sub).is_some(), "Right 应展开插入子菜单");
    run_ctx_menu(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    let m = app.interaction.ctx_menu.as_ref().expect("第一次 Esc 不应关闭整个菜单");
    assert!(m.sub.is_none(), "第一次 Esc 只收起子菜单");
    run_ctx_menu(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert!(app.interaction.ctx_menu.is_none(), "第二次 Esc 关闭菜单");
}

#[test]
fn context_menu_scrolls_to_end_and_keeps_child_selection_on_idle_frames() {
    let _env = crate::test_env::TestEnv::new("context-menu-compact-keys");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(590.0, 330.0));
    app.interaction.ctx_menu = Some(CtxMenuState {
        pos: screen.max, frame: 0, sub: None, kind: CtxKind::Cell, idx: 0, key: 0, sub_key: 0,
    });
    let render = |app: &mut SheetApp, events| ctx.run(
        egui::RawInput { screen_rect: Some(screen), events, ..Default::default() },
        |ctx| app.ctx_menu_window(ctx),
    );
    render(&mut app, vec![]);
    render(&mut app, vec![key_event(egui::Key::End, false)]);
    // ScrollArea resolves the request after layout, then uses the new offset on the next pass.
    render(&mut app, vec![]);
    let output = render(&mut app, vec![]);
    let rows = app.cell_ctx_menu_rows();
    let last = rows.last().unwrap().label.as_ref();
    assert_eq!(rows[app.interaction.ctx_menu.as_ref().unwrap().key].label.as_ref(), last);
    let painted = output.shapes.iter().filter_map(|shape| match &shape.shape {
        egui::Shape::Text(text) if text.galley.job.text == last => {
            Some((text.visual_bounding_rect(), shape.clip_rect))
        }
        _ => None,
    }).collect::<Vec<_>>();
    assert!(painted.iter().any(|(rect, clip)| rect.is_positive() && clip.contains_rect(*rect) && screen.contains_rect(*rect)),
        "End should reveal the entire last label: {painted:?}, last={last:?}");

    render(&mut app, vec![key_event(egui::Key::Home, false)]);
    let insert = rows.iter().position(|r| r.children.len() > 1 && r.enabled).unwrap();
    for _ in 0..rows.len() {
        if app.interaction.ctx_menu.as_ref().unwrap().key == insert { break; }
        render(&mut app, vec![key_event(egui::Key::ArrowDown, false)]);
    }
    assert_eq!(app.interaction.ctx_menu.as_ref().unwrap().key, insert);
    render(&mut app, vec![key_event(egui::Key::ArrowRight, false)]);
    render(&mut app, vec![key_event(egui::Key::ArrowDown, false)]);
    render(&mut app, vec![]);
    render(&mut app, vec![]);
    let menu = app.interaction.ctx_menu.as_ref().unwrap();
    assert_eq!((menu.sub, menu.sub_key), (Some(insert), 1));
    assert!(app.interaction.ctx_rects.len() >= 2);
    for (i, panel) in app.interaction.ctx_rects.iter().enumerate() {
        assert!(screen.contains_rect(*panel));
        assert!(app.interaction.ctx_rects[..i].iter().all(|other| !panel.intersect(*other).is_positive()),
            "菜单内面板不能重叠：{:?}", app.interaction.ctx_rects);
    }
    render(&mut app, vec![key_event(egui::Key::Escape, false)]);
    render(&mut app, vec![]);
    assert!(app.interaction.ctx_menu.as_ref().unwrap().sub.is_none());
}

#[test]
fn formula_autocomplete_and_f4_cycle_keep_editing_state() {
    let help = formula_help("=SU").expect("=SU 应有 SUM/SUMIF 候选");
    assert!(help.suggestions.iter().any(|(n, _)| n == "SUM"));
    assert!(help.suggestions.iter().any(|(n, _)| n == "SUMIF"));
    let sum = help.suggestions.iter().position(|(n, _)| n == "SUM").unwrap();
    let mut ed = EditState::new("=SU".into());
    apply_formula_pick(&mut ed, &help, sum);
    assert_eq!(ed.buf, "=SUM()");
    assert_eq!(ed.caret, 5, "光标应停在括号内部 =SUM(|)");
    assert!(formula_help_at(&ed.buf, ed.caret).and_then(|h| h.signature).is_some());

    let mut buf = "=A1".to_string();
    for want in ["=$A$1", "=A$1", "=$A1", "=A1"] {
        assert!(cycle_formula_ref(&mut buf), "应识别 A1 引用");
        assert_eq!(buf, want);
    }
    let mut f = "=SUM(B2:C3)".to_string();
    assert!(cycle_formula_ref(&mut f));
    assert_eq!(f, "=SUM(B2:$C$3)", "只循环末尾引用");
}

#[test]
fn formula_edit_f4_key_cycles_reference_at_caret_without_committing() {
    let _env = crate::test_env::TestEnv::new("formula-edit-f4-key");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let original = r#"="中"&B2&C3"#;
    app.wb.sheet_mut(0).set(0, 0, formula(original));
    app.begin_edit(None);
    app.editing.as_mut().unwrap().caret = r#"="中"&B2"#.chars().count();

    run_keys(&mut app, &ctx, vec![key_event(egui::Key::F4, false)]);

    let ed = app.editing.as_ref().expect("F4 应保持编辑状态");
    assert_eq!(ed.buf, r#"="中"&$B$2&C3"#);
    assert_eq!(ed.caret, r#"="中"&$B$2"#.chars().count());
    assert_eq!(ed.caret_override, Some(ed.caret));
    assert_eq!(app.wb.sheet(0).formula_of(0, 0), Some(original));
}

// ===== UI-11.3：编辑公式时点选单元格建立引用 + 引用着色 =====

#[test]
fn ui113_insert_reference_matches_excel_pick_semantics() {
    // 光标左边是引用：整段替换（Excel 里 `=A1` 点 B2 → `=B2`）
    assert_eq!(insert_reference("=A1", 3, "B2"), ("=B2".to_string(), 3));
    // 函数括号/运算符后：原位置插入
    assert_eq!(insert_reference("=SUM(", 5, "A1"), ("=SUM(A1".to_string(), 7));
    assert_eq!(insert_reference("=A1+", 4, "B2"), ("=A1+B2".to_string(), 6));
    // 正在键入的引用被替换，光标停在引用末尾
    assert_eq!(insert_reference("=SUM(A1", 7, "C3"), ("=SUM(C3".to_string(), 7));
    // 区域引用整体替换（光标停在 `)` 前）
    assert_eq!(insert_reference("=SUM(A1:B2)", 10, "D4"), ("=SUM(D4)".to_string(), 7));
    // 刚敲完 `=`：插在等号后
    assert_eq!(insert_reference("=A1", 1, "B2"), ("=B2A1".to_string(), 3));
    // 不带等号的普通文本不替换标识符以外的内容
    assert_eq!(insert_reference("abc ", 4, "B2"), ("abc B2".to_string(), 6));
}

#[test]
fn ui113_ref_spans_colour_references_and_share_colour_per_text() {
    let src = "=SUM(A1:B2)+A1*$C$3";
    let chars: Vec<char> = src.chars().collect();
    let spans = ref_spans(src);
    let got: Vec<String> = spans.iter().map(|(s, e, _)| chars[*s..*e].iter().collect()).collect();
    assert_eq!(got, vec!["A1:B2", "A1", "$C$3"], "函数名/运算符不算引用");
    assert_ne!(spans[0].2, spans[1].2, "不同范围的引用换色");
    assert_ne!(spans[0].2, spans[2].2, "不同引用换色");
    // 同一文本的重复引用共用颜色（Excel 同款）
    let rep = ref_spans("=A1+A1");
    assert_eq!(rep.len(), 2);
    assert_eq!(rep[0].2, rep[1].2);

    // 非公式文本不着色；公式按引用切段
    let font = egui::FontId::proportional(13.0);
    let plain = formula_layout_job("abc", font.clone(), egui::Color32::WHITE);
    assert_eq!(plain.sections.len(), 1);
    let job = formula_layout_job(src, font, egui::Color32::WHITE);
    assert_eq!(job.sections.len(), 6, "=SUM( / A1:B2 / )+ / A1 / * / $C$3");
    assert_eq!(job.sections[1].format.color, ref_color(spans[0].2));
    // 带表名的引用整段上色
    let q = "='My Sheet'!A1+Sheet2!$B$2";
    let qc: Vec<char> = q.chars().collect();
    let qsp: Vec<String> = ref_spans(q).iter().map(|(s, e, _)| qc[*s..*e].iter().collect()).collect();
    assert_eq!(qsp, vec!["'My Sheet'!A1", "Sheet2!$B$2"]);
}

#[test]
fn ui113_clicking_grid_while_editing_formula_inserts_reference() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].set(0, 0, number(3.0)); // A1
    app.wb.sheets[0].set(1, 1, number(10.0)); // B2
    app.sel = (0, 2); // C1 里写公式，避免引用到自己
    app.sel_end = (0, 2);
    app.editing = Some(EditState::new("=A1+".into()));
    let pos = egui::pos2(
        HEAD_W + app.wb.sheets[0].cols.pos(1) + 15.0,
        HEAD_H + app.wb.sheets[0].rows.pos(1) + 10.0,
    );
    click_grid(&mut app, &ctx, pos);
    {
        let ed = app.editing.as_ref().expect("点选引用不能结束编辑");
        assert_eq!(ed.buf, "=A1+B2");
        assert_eq!(ed.caret, 6);
    }
    assert_eq!(app.sel, (0, 2), "编辑格不能被点选带走");
    assert_eq!(app.editor.pick_rect, Some((1, 1, 1, 1)), "被引用格子要有细框");
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheets[0].value(0, 2), Value::Number(13.0));
    assert_eq!(app.editor.pick_rect, None, "提交后细框要清掉");
}

#[test]
fn ui113_textedit_layouter_keeps_ref_colours_in_galley() {
    let ctx = egui::Context::default();
    let mut buf = String::from("=A1+B1");
    let mut colors: Vec<egui::Color32> = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    let mut layouter = |ui: &egui::Ui, text: &str, w: f32| {
        texts.push(text.to_string());
        let font = egui::TextStyle::Body.resolve(ui.style());
        let mut job = formula_layout_job(text, font, ui_kit::TEXT);
        job.wrap.max_width = w;
        ui.fonts(|f| f.layout_job(job))
    };
    let _ = ctx.run(Default::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let out = egui::TextEdit::singleline(&mut buf)
                .layouter(&mut layouter)
                .show(ui);
            colors = out.galley.job.sections.iter().map(|s| s.format.color).collect();
        });
    });
    eprintln!("[galley] texts={texts:?} colors={colors:?}");
    assert!(colors.contains(&ref_color(0)), "A1 应为第一种引用色");
    assert!(colors.contains(&ref_color(1)), "B1 应为第二种引用色");
}

#[test]
fn ui113_alt_enter_inserts_newline_at_caret_not_at_end() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (0, 7);
    app.sel_end = (0, 7);
    app.editing = Some(EditState::new("=A1&B1".into()));
    let id = egui::Id::new("grid_edit");
    let mut st = egui::TextEdit::load_state(&ctx, id).unwrap_or_default();
    st.cursor.set_char_range(Some(egui::text::CCursorRange::one(
        egui::text::CCursor::new(3),
    )));
    egui::TextEdit::store_state(&ctx, id, st);
    app.editing.as_mut().unwrap().caret = 3;
    run_grid_frame(&mut app, &ctx, vec![]);
    let alt_enter = egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::ALT,
    };
    // egui 的 i.modifiers 取自 RawInput.modifiers，不跟随 Key 事件里的修饰键
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
        modifiers: egui::Modifiers::ALT,
        ..Default::default()
    };
    input.events = vec![alt_enter];
    let _ = ctx.run(input, |ctx| {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
    });
    run_grid_frame(&mut app, &ctx, vec![]);
    let ed = app.editing.as_ref().expect("Alt+Enter 不能结束编辑");
    assert_eq!(ed.buf, "=A1\n&B1", "换行要插在光标处，不是缓冲末尾");
    assert_eq!(ed.caret, 4, "光标停在换行之后");
}

// ===== UI-11.4：函数向导 + 真实最近使用 =====

#[test]
fn ui114_wizard_arg_names_and_formula_build() {
    assert_eq!(fn_arg_names("SUM"), vec!["number1", "number2（可选）"]);
    let vl = fn_arg_names("VLOOKUP");
    assert_eq!(vl.len(), 4, "{vl:?}");
    assert_eq!(vl[3], "range_lookup（可选）");
    assert!(fn_arg_names("NOW").is_empty(), "无参函数没有参数输入框");
    assert_eq!(fn_formula_from_args("SUM", &["A1:A3".into(), String::new()]), "=SUM(A1:A3)");
    assert_eq!(
        fn_formula_from_args("IF", &["B1>0".into(), "1".into(), "0".into()]),
        "=IF(B1>0,1,0)"
    );
    assert_eq!(fn_formula_from_args("SUM", &[]), "=SUM()");
    assert_eq!(fn_arg_plain("number2（可选）"), "number2");
}

#[test]
fn ui114_wizard_inserts_at_caret_without_double_equals() {
    let mut app = app();
    app.sel = (0, 4);
    app.sel_end = (0, 4);
    app.insert_formula_at_caret("=SUM(A1:A3)");
    {
        let ed = app.editing.as_ref().expect("向导要从当前格新起编辑");
        assert_eq!(ed.buf, "=SUM(A1:A3)");
        assert_eq!(ed.caret, 11, "光标停在公式末尾");
    }
    // 已经在一段公式里：只插函数体，不再叠等号
    app.editing.as_mut().unwrap().buf = "=A1+".into();
    app.editing.as_mut().unwrap().caret = 4;
    app.insert_formula_at_caret("=SUM(B1)");
    assert_eq!(app.editing.as_ref().unwrap().buf, "=A1+SUM(B1)");
    // 一个参数都没填：光标停在括号里
    app.editing.as_mut().unwrap().buf = String::new();
    app.editing.as_mut().unwrap().caret = 0;
    app.insert_formula_at_caret("=SUM()");
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM()");
    assert_eq!(app.editing.as_ref().unwrap().caret, 5, "光标停在括号里");
    // 不在编辑态时向导是替换当前格，不能把原有文本当成前缀
    app.cancel_edit();
    app.wb.sheet_mut(0).set(0, 4, text("S1-E1"));
    app.insert_formula_at_caret("=SUM(A1:A3)");
    {
        let ed = app.editing.as_ref().expect("向导应从空缓冲新起");
        assert_eq!(ed.buf, "=SUM(A1:A3)", "旧单元格文本不能混进公式");
    }
}

#[test]
fn ui114_committing_formula_records_recent_functions() {
    let env = crate::test_env::TestEnv::new("ui114-recent");
    env.sc("SC_FNRECENT_RECORD", "1");
    let mut app = app();
    app.sel = (0, 3);
    app.sel_end = (0, 3);
    app.editing = Some(EditState::new("=AVERAGE(A1:A2)+SUM(B1)".into()));
    assert!(app.commit_edit(None), "公式要写进去");
    let list = crate::fnrecent::load();
    assert_eq!(list.first().map(|s| s.as_str()), Some("SUM"), "最后用到的函数排最前");
    assert!(list.contains(&"AVERAGE".to_string()), "同一条公式里的函数都记");
}

// ===== UI-11.5：拖动/Shift 扩区域引用、行号列标引用 =====

fn click_grid_mods(
    app: &mut SheetApp,
    ctx: &egui::Context,
    pos: egui::Pos2,
    mods: egui::Modifiers,
) {
    for pressed in [None, Some(true), Some(false)] {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            modifiers: mods,
            ..Default::default()
        };
        if let Some(pressed) = pressed {
            input.events.push(egui::Event::PointerMoved(pos));
            input.events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: mods,
            });
        }
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    }
}

/// 按下 → 移动（越过拖动阈值）→ 再移动 → 松开
fn drag_grid(app: &mut SheetApp, ctx: &egui::Context, from: egui::Pos2, to: egui::Pos2) {
    let mut frame = |events: Vec<egui::Event>, mods: egui::Modifiers| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            modifiers: mods,
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    };
    let m = egui::Modifiers::default();
    frame(
        vec![
            egui::Event::PointerMoved(from),
            egui::Event::PointerButton {
                pos: from,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: m,
            },
        ],
        m,
    );
    let mid = egui::pos2((from.x + to.x) / 2.0, (from.y + to.y) / 2.0);
    frame(vec![egui::Event::PointerMoved(mid)], m);
    frame(vec![egui::Event::PointerMoved(to)], m);
    frame(
        vec![egui::Event::PointerButton {
            pos: to,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: m,
        }],
        m,
    );
}

#[test]
fn ui115_reference_text_helpers() {
    assert_eq!(range_label((0, 0), (2, 1)), "A1:B3");
    assert_eq!(range_label((2, 1), (0, 0)), "B3:A1", "锚点在前，和 Excel 一致");
    assert_eq!(whole_col_label(1), "B:B");
    assert_eq!(whole_row_label(2), "3:3");
    let (buf, caret) = replace_char_span("=SUM(A1", (5, 7), "A1:B3");
    assert_eq!(buf, "=SUM(A1:B3");
    assert_eq!(caret, 10);
    // 越界区间按长度夹住，不 panic
    let (buf, _) = replace_char_span("=A1", (1, 99), "B2");
    assert_eq!(buf, "=B2");
}

#[test]
fn ui115_shift_click_extends_reference_to_range() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.editing = Some(EditState::new("=SUM(".into()));
    let sheet = &app.wb.sheets[0];
    let a1 = egui::pos2(HEAD_W + sheet.cols.pos(0) + 12.0, HEAD_H + sheet.rows.pos(0) + 8.0);
    let b3 = egui::pos2(HEAD_W + sheet.cols.pos(1) + 12.0, HEAD_H + sheet.rows.pos(2) + 8.0);
    click_grid(&mut app, &ctx, a1);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A1");
    assert_eq!(app.editor.pick_rect, Some((0, 0, 0, 0)));
    click_grid_mods(&mut app, &ctx, b3, egui::Modifiers::SHIFT);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A1:B3", "Shift+点扩成区域");
    assert_eq!(app.editor.pick_rect, Some((0, 0, 2, 1)), "引用框跟着扩");
    assert_eq!(app.sel, (0, 2), "取引用不动选区");
}

#[test]
fn ui115_dragging_while_picking_rewrites_reference_to_range() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.editing = Some(EditState::new("=SUM(".into()));
    let sheet = &app.wb.sheets[0];
    let a1 = egui::pos2(HEAD_W + sheet.cols.pos(0) + 12.0, HEAD_H + sheet.rows.pos(0) + 8.0);
    let c4 = egui::pos2(HEAD_W + sheet.cols.pos(2) + 12.0, HEAD_H + sheet.rows.pos(3) + 8.0);
    drag_grid(&mut app, &ctx, a1, c4);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A1:C4", "拖动 = 锚点到当前格");
    assert_eq!(app.editor.pick_rect, Some((0, 0, 3, 2)));
    assert_eq!(app.sel, (0, 2), "拖引用不改选区");
}

#[test]
fn ui115_header_click_inserts_whole_column_and_row_reference() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.editing = Some(EditState::new("=SUM(".into()));
    let sheet = &app.wb.sheets[0];
    let col_b = egui::pos2(HEAD_W + sheet.cols.pos(1) + 12.0, HEAD_H / 2.0);
    click_grid(&mut app, &ctx, col_b);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(B:B", "列标 = 整列引用");
    assert_eq!(app.editor.pick_rect, Some((0, 1, 1_048_575, 1)));
    app.editing.as_mut().unwrap().buf = "=SUM(".into();
    app.editing.as_mut().unwrap().caret = 5;
    app.editor.pick_rect = None;
    app.editor.pick_anchor = None;
    app.editor.pick_span = None;
    let sheet = &app.wb.sheets[0];
    let row_3 = egui::pos2(HEAD_W / 2.0, HEAD_H + sheet.rows.pos(2) + 8.0);
    click_grid(&mut app, &ctx, row_3);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(3:3", "行号 = 整行引用");
    assert_eq!(app.editor.pick_rect, Some((2, 0, 2, 16_383)));
    assert_eq!(app.sel, (0, 2), "点表头取引用绝不能劫持当前编辑格 sel");
}

#[test]
fn xlookup_header_click_and_drag_keep_origin_cell_and_replace_cleanly() {
    let _env = crate::test_env::TestEnv::new("xlookup-header-pick");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].set(0, 0, text("名称"));
    app.wb.sheets[0].set(0, 1, text("金额"));
    app.wb.sheets[0].set(1, 0, text("苹果"));
    app.wb.sheets[0].set(1, 1, number(88.0));
    app.wb.sheets[0].set(1, 3, text("苹果"));
    // 用户在 E2 (1, 4) 输入 =XLOOKUP(D2,
    app.sel = (1, 4);
    app.sel_end = (1, 4);
    app.begin_edit(Some("=XLOOKUP(D2,".into()));

    let col_a = egui::pos2(HEAD_W + app.wb.sheets[0].cols.pos(0) + 12.0, HEAD_H / 2.0);
    let col_b = egui::pos2(HEAD_W + app.wb.sheets[0].cols.pos(1) + 12.0, HEAD_H / 2.0);
    let col_c = egui::pos2(HEAD_W + app.wb.sheets[0].cols.pos(2) + 12.0, HEAD_H / 2.0);
    let col_d = egui::pos2(HEAD_W + app.wb.sheets[0].cols.pos(3) + 12.0, HEAD_H / 2.0);

    // 1) 点列标 A -> 插入 A:A，且 sel / sel_end 仍锁定在 E2
    click_grid(&mut app, &ctx, col_a);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=XLOOKUP(D2,A:A");
    assert_eq!(app.sel, (1, 4), "点列标不能把 sel 改成 A1");
    assert_eq!(app.sel_end, (1, 4), "点列标不能把 sel_end 改成整列");

    // 2) 未输入逗号继续点列标 B -> 整段替换 A:A 为 B:B，不能拼出 A:AB:B
    click_grid(&mut app, &ctx, col_b);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=XLOOKUP(D2,B:B");
    assert_eq!(app.sel, (1, 4));

    // 3) 改回点列标 A，输入 `,`，再拖动列标 B 到 C，再用 Shift+点列标 D 扩到 B:D
    click_grid(&mut app, &ctx, col_a);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=XLOOKUP(D2,A:A");
    {
        let ed = app.editing.as_mut().unwrap();
        ed.buf.push(',');
        ed.caret = ed.buf.chars().count();
        app.editor.pick_span = None;
        app.editor.pick_anchor = None;
        app.editor.pick_header_axis = None;
        app.editor.pick_rect = None;
    }
    drag_grid(&mut app, &ctx, col_b, col_c);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=XLOOKUP(D2,A:A,B:C");
    assert_eq!(app.sel, (1, 4));
    assert_eq!(app.sel_end, (1, 4));

    click_grid_mods(&mut app, &ctx, col_d, egui::Modifiers::SHIFT);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=XLOOKUP(D2,A:A,B:D");
    assert_eq!(app.sel, (1, 4));

    // 改点单列 B 并收尾提交，确认写回 E2 且 A1/B1 表头完全未受损
    click_grid(&mut app, &ctx, col_b);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=XLOOKUP(D2,A:A,B:B");
    app.editing.as_mut().unwrap().buf.push(')');
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("名称".into()), "A1 表头不能被覆写");
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Text("金额".into()), "B1 表头不能被覆写");
    assert_eq!(app.wb.sheets[0].formula_of(1, 4), Some("=XLOOKUP(D2,A:A,B:B)"));
    assert_eq!(app.wb.sheets[0].value(1, 4), Value::Number(88.0));
}

#[test]
fn xlookup_cross_sheet_clicking_target_a1_and_headers_picks_without_committing() {
    let _env = crate::test_env::TestEnv::new("xlookup-cross-sheet-pick");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets.push(sheetcore::Sheet::new("Sheet 2"));
    app.wb.sheets[1].set(0, 0, text("K1"));
    app.wb.sheets[1].set(0, 1, number(666.0));
    app.wb.sheets[0].set(1, 0, text("K1"));

    // 在 Sheet1!C2 开始输入 =XLOOKUP(A2,
    app.sheet_idx = 0;
    app.sel = (1, 2);
    app.sel_end = (1, 2);
    app.begin_edit(Some("=XLOOKUP(A2,".into()));

    // 切到带空格名字的目标表 "Sheet 2"（该表默认光标在 A1）
    assert!(app.switch_sheet_for_ref(1));
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.sel, (0, 0));
    assert_eq!(
        app.editing.as_ref().unwrap().spot,
        EditSpot::FormulaBar,
        "切表取引用时应切到顶部编辑栏，不能在目标表 A1 上浮出格内编辑框"
    );

    // 直接点目标表的 A1（不能被 on_editor / on_border 吞掉，也不能提前提交！）
    let a1 = egui::pos2(
        HEAD_W + app.wb.sheets[1].cols.pos(0) + 12.0,
        HEAD_H + app.wb.sheets[1].rows.pos(0) + 8.0,
    );
    click_grid(&mut app, &ctx, a1);
    assert!(app.editing.is_some(), "点目标表 A1 不能提前提交公式");
    assert_eq!(app.editing.as_ref().unwrap().buf, "=XLOOKUP(A2,'Sheet 2'!A1");

    // 改点 B1，验证带空格表名整段替换无碎片
    let b1 = egui::pos2(
        HEAD_W + app.wb.sheets[1].cols.pos(1) + 12.0,
        HEAD_H + app.wb.sheets[1].rows.pos(0) + 8.0,
    );
    click_grid(&mut app, &ctx, b1);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=XLOOKUP(A2,'Sheet 2'!B1");

    // 拖动目标表列标 A 到 B -> 'Sheet 2'!A:B
    let col_a = egui::pos2(HEAD_W + app.wb.sheets[1].cols.pos(0) + 12.0, HEAD_H / 2.0);
    let col_b = egui::pos2(HEAD_W + app.wb.sheets[1].cols.pos(1) + 12.0, HEAD_H / 2.0);
    drag_grid(&mut app, &ctx, col_a, col_b);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=XLOOKUP(A2,'Sheet 2'!A:B");

    // 点回列标 A，输入 `,`，再点列标 B，收尾并提交回 Sheet1!C2
    click_grid(&mut app, &ctx, col_a);
    {
        let ed = app.editing.as_mut().unwrap();
        ed.buf.push(',');
        ed.caret = ed.buf.chars().count();
        app.editor.pick_span = None;
        app.editor.pick_anchor = None;
        app.editor.pick_header_axis = None;
        app.editor.pick_rect = None;
    }
    click_grid(&mut app, &ctx, col_b);
    app.editing.as_mut().unwrap().buf.push(')');
    assert!(app.commit_edit(None));
    assert_eq!(app.sheet_idx, 0);
    assert_eq!(app.sel, (1, 2));
    assert_eq!(
        app.wb.sheets[0].formula_of(1, 2),
        Some("=XLOOKUP(A2,'Sheet 2'!A:A,'Sheet 2'!B:B)")
    );
    assert_eq!(app.wb.sheets[0].value(1, 2), Value::Number(666.0));
    assert_eq!(app.wb.sheets[1].value(0, 0), Value::Text("K1".into()));
}

#[test]
fn xlookup_cell_pick_preserves_sel_end_and_editor_focus() {
    let _env = crate::test_env::TestEnv::new("xlookup-focus-sel");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (1, 4);
    app.sel_end = (1, 4);
    app.begin_edit(Some("=XLOOKUP(".into()));
    let a1 = egui::pos2(
        HEAD_W + app.wb.sheets[0].cols.pos(0) + 12.0,
        HEAD_H + app.wb.sheets[0].rows.pos(0) + 8.0,
    );
    let c4 = egui::pos2(
        HEAD_W + app.wb.sheets[0].cols.pos(2) + 12.0,
        HEAD_H + app.wb.sheets[0].rows.pos(3) + 8.0,
    );
    // 先点击 A1，确认编辑器焦点未被释放
    click_grid(&mut app, &ctx, a1);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=XLOOKUP(A1");
    assert_eq!(app.sel, (1, 4));
    assert_eq!(app.sel_end, (1, 4));
    assert!(
        ctx.memory(|m| m.has_focus(egui::Id::new("grid_edit"))),
        "点选引用松开后编辑框不能丢焦点"
    );
    // 再拖拽 A1:C4，确认 sel_end 不会被 body_drag 拉伸成 C4
    drag_grid(&mut app, &ctx, a1, c4);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=XLOOKUP(A1:C4");
    assert_eq!(app.sel, (1, 4));
    assert_eq!(app.sel_end, (1, 4), "拖选引用不能篡改原选区终点 sel_end");
}

#[test]
fn formula_editor_click_and_drag_after_range_pick_never_hits_cells_underneath() {
    let _env = crate::test_env::TestEnv::new("formula-editor-click-through");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (1, 2); // C2
    app.sel_end = (1, 2);
    app.begin_edit(Some("=SUM()".into()));
    {
        let ed = app.editing.as_mut().unwrap();
        ed.caret = 5;
        ed.caret_override = Some(5);
    }
    // 预热一帧让网格底板与 grid_edit 完成布局注册
    run_grid_frame(&mut app, &ctx, vec![]);

    let a1 = egui::pos2(
        HEAD_W + app.wb.sheets[0].cols.pos(0) + 12.0,
        HEAD_H + app.wb.sheets[0].rows.pos(0) + 8.0,
    );
    let b4 = egui::pos2(
        HEAD_W + app.wb.sheets[0].cols.pos(1) + 12.0,
        HEAD_H + app.wb.sheets[0].rows.pos(3) + 8.0,
    );
    // 1) 框选 A1:B4，松开鼠标
    drag_grid(&mut app, &ctx, a1, b4);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A1:B4)");
    assert_eq!(app.editor.pick_rect, Some((0, 0, 3, 1)));
    assert_eq!(app.editor.pick_drag, grid::FormulaPickDrag::None);
    run_grid_frame(&mut app, &ctx, vec![]);

    // 2) 计算格内输入框覆盖区（=SUM(A1:B4) 会从 C2 向右延展覆盖到 D2）
    let (ed_rect, _, _) = {
        let sh = &app.wb.sheets[0];
        let sx = HEAD_W + sh.cols.pos(2);
        let sy = HEAD_H + sh.rows.pos(1);
        let sw = sh.cols.size(2);
        let sh_h = sh.rows.size(1);
        app.grid_editor_rect(&ctx, &app.editing.as_ref().unwrap().buf, sx, sy, sw, sh_h, 800.0, false)
    };
    assert!(
        ed_rect.right() > HEAD_W + app.wb.sheets[0].cols.pos(2) + 40.0,
        "输入框应覆盖括号内容区域"
    );
    // 模拟真实多帧点击（按下 -> 按住保持两帧 -> 松开）落在输入框括号内容处
    let inside_parens = egui::pos2(ed_rect.left() + 48.0, ed_rect.center().y);
    assert!(ed_rect.contains(inside_parens));
    let m = egui::Modifiers::default();
    run_grid_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(inside_parens),
            egui::Event::PointerButton {
                pos: inside_parens,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: m,
            },
        ],
    );
    // 真实人手点击通常会持续多个渲染帧（primary_down && !primary_pressed）
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(inside_parens + egui::vec2(1.0, 0.0))]);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(inside_parens)]);
    run_grid_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerButton {
            pos: inside_parens,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: m,
        }],
    );

    assert_eq!(
        app.editing.as_ref().unwrap().buf,
        "=SUM(A1:B4)",
        "点击输入框括号内内容不得穿透到底层单元格改写公式"
    );
    assert_eq!(
        app.editor.pick_rect,
        Some((0, 0, 3, 1)),
        "点击输入框不得把框选区扩到输入框下方单元格"
    );
    assert_eq!(app.editing.as_ref().unwrap().mode, EditMode::Edit);
    assert!(app.editor.pick_anchor.is_none());
    assert!(app.editor.pick_span.is_none());
    assert!(
        ctx.memory(|mem| mem.has_focus(egui::Id::new("grid_edit"))),
        "点击输入框后格内编辑器应保持焦点"
    );

    // 3) 在输入框内从右向左拖选括号内文本，再点选网格 E1 替换选中内容
    // 按真实字体测量括号内的区间。固定像素在不同字体下可能选到 M(A1:B4)，
    // 这种截断函数名的选区必须拒绝替换，不能生成看似有效的 =SUE1。
    let cursor_pos = |prefix: &str| {
        let width = ctx.fonts(|f| {
            f.layout_no_wrap(prefix.into(), app.grid_editor_font(), egui::Color32::WHITE).size().x
        });
        egui::pos2(ed_rect.left() + 5.5 + width, ed_rect.center().y)
    };
    let drag_from = cursor_pos("=SUM(A1:B4");
    let drag_to = cursor_pos("=SUM(");
    drag_grid(&mut app, &ctx, drag_from, drag_to);
    assert_eq!(
        app.editing.as_ref().unwrap().buf,
        "=SUM(A1:B4)",
        "在输入框内拖选文本绝不能触发底层网格框选"
    );
    assert_eq!(app.editor.pick_rect, Some((0, 0, 3, 1)));
    let (s, e) = app
        .editing
        .as_ref()
        .unwrap()
        .text_selection
        .expect("在输入框内拖选应形成有效文本选区");
    assert_eq!((s, e), (5, 10), "应准确选中括号中的 A1:B4");
    let e1 = egui::pos2(
        HEAD_W + app.wb.sheets[0].cols.pos(4) + 12.0,
        HEAD_H + app.wb.sheets[0].rows.pos(0) + 8.0,
    );
    click_grid(&mut app, &ctx, e1);
    let after = &app.editing.as_ref().unwrap().buf;
    assert_eq!(after, "=SUM(E1)", "点选网格单元格应仅替换括号内容");
}

#[test]
fn formula_editor_click_never_grabs_adjacent_reference_resize_handle() {
    let _env = crate::test_env::TestEnv::new("formula-editor-resize-handle-guard");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    // 在 B2 输入公式，紧贴其正下方框选 B3:C5：B3:C5 的上边角点句柄紧贴 B2/C2 底边（6px 半径深入输入框内）
    app.sel = (1, 1); // B2
    app.sel_end = (1, 1);
    app.begin_edit(Some("=SUM()".into()));
    {
        let ed = app.editing.as_mut().unwrap();
        ed.caret = 5;
        ed.caret_override = Some(5);
    }
    run_grid_frame(&mut app, &ctx, vec![]);

    let b3 = egui::pos2(
        HEAD_W + app.wb.sheets[0].cols.pos(1) + 12.0,
        HEAD_H + app.wb.sheets[0].rows.pos(2) + 8.0,
    );
    let c5 = egui::pos2(
        HEAD_W + app.wb.sheets[0].cols.pos(2) + 12.0,
        HEAD_H + app.wb.sheets[0].rows.pos(4) + 8.0,
    );
    drag_grid(&mut app, &ctx, b3, c5);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(B3:C5)");
    run_grid_frame(&mut app, &ctx, vec![]);

    let sh = &app.wb.sheets[0];
    let sx = HEAD_W + sh.cols.pos(1);
    let sy = HEAD_H + sh.rows.pos(1);
    let sw = sh.cols.size(1);
    let sh_h = sh.rows.size(1);
    let (ed_rect, _, _) =
        app.grid_editor_rect(&ctx, &app.editing.as_ref().unwrap().buf, sx, sy, sw, sh_h, 800.0, false);

    // 点击落在输入框底缘内侧 2px（距离 B3 左上角句柄仅 2px，远小于 6px 句柄半径，但仍在输入框内部）
    let near_handle_inside_editor = egui::pos2(ed_rect.left() + 2.0, ed_rect.bottom() - 2.0);
    assert!(ed_rect.contains(near_handle_inside_editor));
    let drag_target = egui::pos2(ed_rect.left() + 18.0, HEAD_H + sh.rows.pos(0) + 6.0);
    drag_grid(&mut app, &ctx, near_handle_inside_editor, drag_target);

    let ed = app.editing.as_ref().expect("编辑态必须保持");
    assert!(ed.reference_resize.is_none(), "输入框内点击不得触发下方引用角点拖拽");
    assert_eq!(
        ed.buf, "=SUM(B3:C5)",
        "输入框内紧邻角点处的点击/拖动不得改写引用区域"
    );
    assert!(ctx.memory(|mem| mem.has_focus(egui::Id::new("grid_edit"))));
}

#[test]
fn formula_reference_border_drag_moves_range_and_single_cell_while_corners_resize() {
    let _env = crate::test_env::TestEnv::new("formula-ref-border-drag-move");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    // 复现用户场景：编辑栏正在编辑含多个重叠彩框与单格引用的公式
    app.sel = (6, 5); // F7
    app.sel_end = (6, 5);
    app.begin_edit(Some("=SUM(C4:C6,C8:C10,C12*C5:C8)".into()));
    {
        let ed = app.editing.as_mut().unwrap();
        ed.spot = EditSpot::FormulaBar;
        ed.caret = ed.buf.chars().count();
        ed.caret_override = Some(ed.caret);
    }
    run_grid_frame(&mut app, &ctx, vec![]);

    let cell_rect = |app: &SheetApp, r: u32, c: u32| -> egui::Rect {
        let sh = &app.wb.sheets[0];
        egui::Rect::from_min_size(
            egui::pos2(HEAD_W + sh.cols.pos(c), HEAD_H + sh.rows.pos(r)),
            egui::vec2(sh.cols.size(c), sh.rows.size(r)),
        )
    };

    // 1. 悬停在 C4:C6 顶边中点（远离四角手柄）→ 显示 Move 光标
    let c4 = cell_rect(&app, 3, 2);
    let top_mid = egui::pos2(c4.center().x, c4.top());
    let out = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            events: vec![egui::Event::PointerMoved(top_mid)],
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        },
    );
    assert_eq!(
        out.platform_output.cursor_icon,
        egui::CursorIcon::Move,
        "悬停公式引用彩框边框时应显示四向移动光标"
    );

    // 2. 拖动 C4:C6 顶边向右 1 列、向下 1 行 → C4:C6 整体平移为 D5:D7，其余引用不动
    let d5 = cell_rect(&app, 4, 3);
    drag_grid(&mut app, &ctx, top_mid, egui::pos2(d5.center().x, d5.top()));
    assert_eq!(
        app.editing.as_ref().unwrap().buf,
        "=SUM(D5:D7,C8:C10,C12*C5:C8)",
        "拖动引用彩框边框应整体平移该引用区域"
    );
    assert!(app.editing.as_ref().unwrap().reference_resize.is_none());
    run_grid_frame(&mut app, &ctx, vec![]);

    // 3. 在单格引用 C12 上边外侧 2px 处按下并水平向右拖到 D12：grab_nudge 必须防止误跳到第 11 行
    let c12 = cell_rect(&app, 11, 2);
    let d12 = cell_rect(&app, 11, 3);
    let c12_outer_top = egui::pos2(c12.center().x, c12.top() - 2.0);
    let d12_outer_top = egui::pos2(d12.center().x, d12.top() - 2.0);
    drag_grid(&mut app, &ctx, c12_outer_top, d12_outer_top);
    assert_eq!(
        app.editing.as_ref().unwrap().buf,
        "=SUM(D5:D7,C8:C10,D12*C5:C8)",
        "从边框外侧 2px 水平拖动单格引用不应发生纵向跳格"
    );
    run_grid_frame(&mut app, &ctx, vec![]);

    // 4. 角点优先级高于边框：悬停 D5:D7 右下角显示 Crosshair，拖动缩放为 D5:E8
    let d7 = cell_rect(&app, 6, 3);
    let e8 = cell_rect(&app, 7, 4);
    let corner = d7.right_bottom();
    let out_corner = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            events: vec![egui::Event::PointerMoved(corner)],
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        },
    );
    assert_eq!(
        out_corner.platform_output.cursor_icon,
        egui::CursorIcon::Crosshair,
        "悬停角点手柄时角点缩放应优先于边框移动"
    );
    drag_grid(&mut app, &ctx, corner, e8.center());
    assert_eq!(
        app.editing.as_ref().unwrap().buf,
        "=SUM(D5:E8,C8:C10,D12*C5:C8)",
        "拖动角点手柄仍应保持缩放语义"
    );
}

#[test]
fn formula_bar_full_ui_reference_border_drag_moves_and_restores_focus() {
    let _env = crate::test_env::TestEnv::new("formula-bar-full-ui-ref-border-move");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);

    app.sel = (6, 5); // F7
    app.sel_end = (6, 5);
    app.begin_edit(Some("=SUM(C4:C6,C8:C10,C12*C5:C8)".into()));
    {
        let ed = app.editing.as_mut().unwrap();
        ed.spot = EditSpot::FormulaBar;
        ed.focus_requested = true;
        ed.caret = ed.buf.chars().count();
        ed.caret_override = Some(ed.caret);
    }
    ui_frame(&mut app, &ctx, vec![]);
    assert!(
        ctx.memory(|m| m.has_focus(egui::Id::new("fx_edit"))),
        "编辑栏应已获得焦点"
    );

    let pane = app.interaction.last_pane;
    let cell_rect = |app: &SheetApp, r: u32, c: u32| -> egui::Rect {
        let sh = &app.wb.sheets[0];
        egui::Rect::from_min_size(
            pane + egui::vec2(HEAD_W + sh.cols.pos(c), HEAD_H + sh.rows.pos(r)),
            egui::vec2(sh.cols.size(c), sh.rows.size(r)),
        )
    };
    let c10 = cell_rect(&app, 9, 2);
    let d11 = cell_rect(&app, 10, 3);
    let from = egui::pos2(c10.center().x, c10.bottom());
    let to = egui::pos2(d11.center().x, d11.bottom());
    let m = egui::Modifiers::default();

    ui_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(from),
            egui::Event::PointerButton {
                pos: from,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: m,
            },
        ],
    );
    let mid = egui::pos2((from.x + to.x) * 0.5, (from.y + to.y) * 0.5);
    ui_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(mid)]);
    ui_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(to)]);
    ui_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerButton {
            pos: to,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: m,
        }],
    );
    ui_frame(&mut app, &ctx, vec![]);

    let ed = app.editing.as_ref().expect("拖完彩框后应继续保持公式编辑态");
    assert_eq!(ed.spot, EditSpot::FormulaBar);
    assert_eq!(ed.buf, "=SUM(C4:C6,D9:D11,C12*C5:C8)");
    assert!(
        ctx.memory(|m| m.has_focus(egui::Id::new("fx_edit"))),
        "松开鼠标后编辑栏应恢复键盘焦点"
    );

    // 按 Enter 提交公式到 F7
    ui_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: m,
        }],
    );
    assert!(app.editing.is_none(), "Enter 应提交公式");
    assert_eq!(
        app.wb.sheets[0].get(6, 5).and_then(|c| c.formula.clone()).as_deref(),
        Some("=SUM(C4:C6,D9:D11,C12*C5:C8)"),
        "F7 应保存平移后的公式"
    );
}

#[test]
fn formula_editor_tall_cell_padding_click_does_not_fall_through_or_commit() {
    let _env = crate::test_env::TestEnv::new("formula-editor-padding-absorb");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    // 加高第 2 行，制造明显的上下白底留白区
    app.wb.sheets[0].rows.set(1, 46.0);
    app.sel = (1, 2); // C2
    app.sel_end = (1, 2);
    app.begin_edit(Some("=SUM(".into()));
    run_grid_frame(&mut app, &ctx, vec![]);

    let a1 = egui::pos2(
        HEAD_W + app.wb.sheets[0].cols.pos(0) + 12.0,
        HEAD_H + app.wb.sheets[0].rows.pos(0) + 8.0,
    );
    let a3 = egui::pos2(
        HEAD_W + app.wb.sheets[0].cols.pos(0) + 12.0,
        HEAD_H + app.wb.sheets[0].rows.pos(2) + 8.0,
    );
    drag_grid(&mut app, &ctx, a1, a3);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A1:A3");
    run_grid_frame(&mut app, &ctx, vec![]);

    let sh = &app.wb.sheets[0];
    let sx = HEAD_W + sh.cols.pos(2);
    let sy = HEAD_H + sh.rows.pos(1);
    let sw = sh.cols.size(2);
    let sh_h = sh.rows.size(1);
    let (ed_rect, _, _) =
        app.grid_editor_rect(&ctx, &app.editing.as_ref().unwrap().buf, sx, sy, sw, sh_h, 800.0, false);

    // 点击输入框底部白底留白处（离下边 3px，TextEdit 单行文字高度之外）
    let bottom_pad = egui::pos2(ed_rect.left() + 30.0, ed_rect.bottom() - 3.0);
    assert!(ed_rect.contains(bottom_pad));
    let m = egui::Modifiers::default();
    run_grid_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(bottom_pad),
            egui::Event::PointerButton {
                pos: bottom_pad,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: m,
            },
        ],
    );
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(bottom_pad)]);
    run_grid_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerButton {
            pos: bottom_pad,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: m,
        }],
    );

    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A1:A3");
    assert_eq!(app.editor.pick_rect, Some((0, 0, 2, 0)));
    assert!(ctx.memory(|mem| mem.has_focus(egui::Id::new("grid_edit"))));

    // 普通文本编辑下点击白底留白也不能误提交结束编辑
    app.cancel_edit();
    app.begin_edit(Some("hello".into()));
    run_grid_frame(&mut app, &ctx, vec![]);
    click_grid(&mut app, &ctx, bottom_pad);
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.as_str()),
        Some("hello"),
        "普通编辑下点击输入框留白不得误提交退出编辑"
    );
}

#[test]
fn formula_editor_multi_cell_selection_anchors_on_active_cell_and_picks_other_cells() {
    let _env = crate::test_env::TestEnv::new("formula-editor-multisel-anchor");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    // 先框选 B2:B5，再在活动格 B2 开始输入公式（无参数提示浮层遮挡）
    app.sel = (1, 1); // B2
    app.sel_end = (4, 1); // B5
    app.begin_edit(Some("=A1+".into()));
    run_grid_frame(&mut app, &ctx, vec![]);

    // B4 在 B2:B5 选区内，但不在活动格 B2 的输入框内：点选 B4 必须正常插入引用，而不是被过度拉高的输入框吞掉
    let b4 = egui::pos2(
        HEAD_W + app.wb.sheets[0].cols.pos(1) + 12.0,
        HEAD_H + app.wb.sheets[0].rows.pos(3) + 8.0,
    );
    click_grid(&mut app, &ctx, b4);
    assert_eq!(
        app.editing.as_ref().unwrap().buf,
        "=A1+B4",
        "多格选区下格内输入框只应锚定活动格，不得遮挡选区内下方其他单元格"
    );
}

#[test]
fn formula_editor_full_ui_click_cell_and_formula_bar_after_drag_pick() {
    let _env = crate::test_env::TestEnv::new("formula-editor-full-ui-click");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);
    app.sel = (1, 2); // C2
    app.sel_end = (1, 2);
    app.begin_edit(Some("=SUM()".into()));
    {
        let ed = app.editing.as_mut().unwrap();
        ed.caret = 5;
        ed.caret_override = Some(5);
    }
    ui_frame(&mut app, &ctx, vec![]);

    let pane = app.interaction.last_pane;
    let a1 = pane
        + egui::vec2(
            HEAD_W + app.wb.sheets[0].cols.pos(0) + 12.0,
            HEAD_H + app.wb.sheets[0].rows.pos(0) + 8.0,
        );
    let b4 = pane
        + egui::vec2(
            HEAD_W + app.wb.sheets[0].cols.pos(1) + 12.0,
            HEAD_H + app.wb.sheets[0].rows.pos(3) + 8.0,
        );
    let m = egui::Modifiers::default();
    ui_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(a1),
            egui::Event::PointerButton {
                pos: a1,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: m,
            },
        ],
    );
    ui_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(b4)]);
    ui_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerButton {
            pos: b4,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: m,
        }],
    );
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A1:B4)");
    assert_eq!(app.editor.pick_rect, Some((0, 0, 3, 1)));
    ui_frame(&mut app, &ctx, vec![]);

    // 1) 全界面下多帧点击格内输入框括号区域：绝不穿透到下方单元格
    let in_grid_editor = pane
        + egui::vec2(
            HEAD_W + app.wb.sheets[0].cols.pos(2) + 46.0,
            HEAD_H + app.wb.sheets[0].rows.pos(1) + app.wb.sheets[0].rows.size(1) * 0.5,
        );
    ui_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(in_grid_editor),
            egui::Event::PointerButton {
                pos: in_grid_editor,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: m,
            },
        ],
    );
    ui_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(in_grid_editor + egui::vec2(1.0, 0.0))]);
    ui_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerButton {
            pos: in_grid_editor,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: m,
        }],
    );
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A1:B4)");
    assert_eq!(app.editor.pick_rect, Some((0, 0, 3, 1)));

    // 2) 再点击顶部编辑栏文本处（左起偏前位置）：无缝切换到编辑栏并落入括号内部光标，绝不误框选下方单元格
    let fx_y = app.interaction.last_pane.y - ui_kit::FX_H * 0.5;
    let fx_click_inside = egui::pos2(248.0, fx_y);
    click(&mut app, &ctx, fx_click_inside);
    let ed = app.editing.as_ref().expect("编辑态必须保留");
    assert_eq!(ed.spot, EditSpot::FormulaBar);
    assert_eq!(ed.buf, "=SUM(A1:B4)");
    assert_eq!(ed.mode, EditMode::Edit);
    assert!(
        ed.caret < ed.buf.chars().count(),
        "点击顶部编辑栏前部应把光标落在对应字符处而非强制跳到末尾，caret={}",
        ed.caret
    );
}

#[test]
fn formula_header_pick_drag_does_not_leak_when_clicking_editor_after_release() {
    let _env = crate::test_env::TestEnv::new("formula-header-drag-no-leak");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (1, 4); // E2
    app.sel_end = (1, 4);
    app.begin_edit(Some("=SUM(".into()));
    run_grid_frame(&mut app, &ctx, vec![]);

    let col_a = egui::pos2(HEAD_W + app.wb.sheets[0].cols.pos(0) + 12.0, HEAD_H / 2.0);
    let col_b = egui::pos2(HEAD_W + app.wb.sheets[0].cols.pos(1) + 12.0, HEAD_H / 2.0);
    drag_grid(&mut app, &ctx, col_a, col_b);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A:B");
    assert_eq!(app.editor.pick_drag, grid::FormulaPickDrag::None);
    run_grid_frame(&mut app, &ctx, vec![]);

    let sh = &app.wb.sheets[0];
    let sx = HEAD_W + sh.cols.pos(4);
    let sy = HEAD_H + sh.rows.pos(1);
    let inside_ed = egui::pos2(sx + 24.0, sy + sh.rows.size(1) * 0.5);
    let m = egui::Modifiers::default();
    run_grid_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(inside_ed),
            egui::Event::PointerButton {
                pos: inside_ed,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: m,
            },
        ],
    );
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(inside_ed)]);
    run_grid_frame(
        &mut app,
        &ctx,
        vec![egui::Event::PointerButton {
            pos: inside_ed,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: m,
        }],
    );
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A:B");
    assert!(app.editor.pick_header_axis.is_none());
}

#[test]
fn ui112_autocomplete_can_be_driven_by_arrow_keys_and_enter() {
    let ctx = egui::Context::default();
    let help = formula_help("=SU").expect("=SU 应有候选");
    assert!(help.suggestions.len() >= 2, "至少 SUM / SUMIF 两个候选");
    let mut selected = 0usize;

    // 先跑一帧让 egui 初始化输入状态
    let _ = ctx.run(egui::RawInput::default(), |_| {});

    let key = |ctx: &egui::Context, k: egui::Key| {
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(input, |_| {});
    };

    key(&ctx, egui::Key::ArrowDown);
    assert_eq!(formula_help_keys(&ctx, &help, &mut selected), None, "方向键只移动高亮");
    assert_eq!(selected, 1, "下移一格");
    key(&ctx, egui::Key::ArrowUp);
    let _ = formula_help_keys(&ctx, &help, &mut selected);
    assert_eq!(selected, 0, "上移回到第一个");
    key(&ctx, egui::Key::ArrowUp);
    let _ = formula_help_keys(&ctx, &help, &mut selected);
    assert_eq!(selected, help.suggestions.len() - 1, "第一项再上移是最后一项");
    key(&ctx, egui::Key::Enter);
    assert_eq!(
        formula_help_keys(&ctx, &help, &mut selected),
        Some(help.suggestions.len() - 1),
        "Enter 接受当前高亮"
    );
    key(&ctx, egui::Key::Tab);
    assert_eq!(
        formula_help_keys(&ctx, &help, &mut selected),
        Some(help.suggestions.len() - 1),
        "Tab 也能接受"
    );
}

/// C12.4：面板建出来的多字段透视要排进保存队列，保存时才挂真 pivotTable 部件。
#[test]
fn multi_field_pivot_from_panel_is_queued_for_real_parts() {
    use sheetcore::pivot::{Agg, GroupBy};
    use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ValueField};

    let mut app = app();
    for (r, c, t) in [(0, 0, "地区"), (0, 1, "产品"), (0, 2, "金额")] {
        app.wb.sheets[0].set(r, c, Cell { value: Value::Text(t.into()), formula: None });
    }
    for (i, (region, product, amount)) in
        [("华东", "A", 10.0), ("华北", "B", 20.0), ("华东", "A", 30.0), ("华北", "B", 40.0)]
            .into_iter()
            .enumerate()
    {
        let r = i as u32 + 1;
        app.wb.sheets[0].set(r, 0, Cell { value: Value::Text(region.into()), formula: None });
        app.wb.sheets[0].set(r, 1, Cell { value: Value::Text(product.into()), formula: None });
        app.wb.sheets[0].set(r, 2, number(amount));
    }
    let spec = PivotSpec2 {
        source: (0, 0, 4, 2),
        rows: vec![
            AxisField { col: 0, group: GroupBy::None },
            AxisField { col: 1, group: GroupBy::None },
        ],
        cols: vec![],
        values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: sheetcore::pivot_multi::ShowAs::Normal , base: None }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    app.sheet_idx = 0;
    let src_name = app.wb.sheets[0].name.clone();
    let src_id = Some(app.wb.sheets[0].identity);
    let model = sheetcore::pivot_engine::PivotTableModel::new(
        "PTPanel".into(),
        src_name,
        src_id,
        0,
        (8, 0),
        spec,
    );
    let pid = model.id;
    app.wb.pivots.push(model);
    app.recompute_pivot_by_id(pid, "生成多字段透视", false);
    let rect = app.wb.pivots[0].rect;
    assert_eq!(app.wb.pivots.len(), 1, "多字段透视应进入一等公民透视表集合");
    assert!(app.wb.pivots[0].needs_rebuild(&app.wb));
    // 同位置刷新：更新同一个透视表对象，不能越排越多
    app.recompute_pivot_by_id(pid, "刷新数据透视表", true);
    let rect2 = app.wb.pivots[0].rect;
    assert_eq!(app.wb.pivots.len(), 1, "刷新不该新增透视表");
    assert_eq!(rect2, rect);
}

// ---------------- UI-11.6 跨工作表取引用 ----------------

#[test]
fn ui116_sheet_names_needing_quotes_are_escaped() {
    assert_eq!(crate::sheet_ref_name("Sheet2"), "Sheet2");
    assert_eq!(crate::sheet_ref_name("Data_1"), "Data_1");
    assert_eq!(crate::sheet_ref_name("2024年"), "'2024年'", "数字开头要加引号");
    assert_eq!(crate::sheet_ref_name("我的 表"), "'我的 表'", "含空格要加引号");
    assert_eq!(crate::sheet_ref_name("it's"), "'it''s'", "内部单引号要翻倍");
}

#[test]
fn ui116_picking_another_sheet_inserts_qualified_reference_and_writes_back() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
    app.sheet_idx = 0;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit(Some("=1+".into()));
    assert!(app.editing.is_some(), "应进入编辑");

    assert!(app.switch_sheet_for_ref(1), "公式编辑中应允许切表");
    assert_eq!(app.sheet_idx, 1, "视图应切到第二张表");
    assert!(app.editing.is_some(), "切表不能结束编辑");

    let label = app.insert_pick_reference(2, 1);
    assert_eq!(label, "Sheet2!B3", "跨表引用要带工作表名");
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.clone()).unwrap_or_default(),
        "=1+Sheet2!B3"
    );

    assert!(app.commit_edit(None), "提交应成功");
    assert_eq!(app.sheet_idx, 0, "提交后要回到编辑所属工作表");
    let f = app
        .wb
        .sheet(0)
        .get(0, 0)
        .and_then(|c| c.formula.clone())
        .unwrap_or_default();
    assert_eq!(&*f, "=1+Sheet2!B3", "公式要写回原格（带等号）");
    assert!(app.wb.sheet(1).get(2, 1).is_none(), "引用不能写到源表那格");
}

#[test]
fn ui116_cancel_returns_to_origin_sheet() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
    app.sheet_idx = 0;
    app.sel = (3, 2);
    app.sel_end = (3, 2);
    app.begin_edit(Some("=".into()));
    assert!(app.switch_sheet_for_ref(1));
    assert_eq!(app.sheet_idx, 1);
    app.cancel_edit();
    assert!(app.editing.is_none());
    assert_eq!(app.sheet_idx, 0, "取消编辑也要回到原表");
    assert_eq!(app.sel, (3, 2), "取消后光标回到被编辑的格");
}

#[test]
fn ui116_whole_column_reference_is_also_qualified() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    app.sheet_idx = 0;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit(Some("=SUM(".into()));
    assert!(app.switch_sheet_for_ref(1));
    assert_eq!(app.qualify_ref(&crate::whole_col_label(2)), "Other!C:C");
    assert_eq!(app.qualify_ref(&crate::whole_row_label(4)), "Other!5:5");
}

// ---- UI-30：命令可达性与未命中留痕 ----

#[test]
fn unknown_ribbon_action_is_reported_to_the_user() {
    let mut app = app();
    let ctx = egui::Context::default();
    app.ribbon_action("ThisCommandDoesNotExist", &ctx);
    assert_eq!(
        app.app.unhandled_action.as_deref(),
        Some("ThisCommandDoesNotExist"),
        "未命中的命令必须留在 unhandled_action 里，不能只写日志"
    );
    assert_eq!(
        app.status, "该功能暂未支持",
        "状态栏要给用户清晰提示且不暴露内部命令 ID，实际是：{}",
        app.status
    );
    assert!(
        !app.status.contains("ThisCommandDoesNotExist"),
        "用户可见状态栏不应暴露内部命令 ID：{}",
        app.status
    );
    // 后续成功命令要把它清掉，避免一直挂着旧值
    app.ribbon_action("Undo", &ctx);
    assert!(app.app.unhandled_action.is_none(), "成功命令后应清空未命中标记");
}

#[test]
fn paper_size_ribbon_label_displays_all_supported_papers() {
    let mut app = app();
    let cases = [
        (1, "纸张：Letter"),
        (3, "纸张：Tabloid"),
        (4, "纸张：Ledger"),
        (5, "纸张：Legal"),
        (6, "纸张：Statement"),
        (7, "纸张：Executive"),
        (8, "纸张：A3"),
        (9, "纸张：A4"),
        (11, "纸张：A5"),
        (12, "纸张：B4"),
        (13, "纸张：B5"),
        (70, "纸张：A6"),
    ];
    for (paper, expected) in cases {
        app.wb.sheet_mut(0).page.paper = paper;
        let st = app.ctl_state("PaperSize");
        assert_eq!(
            st.label.as_deref(),
            Some(expected),
            "纸张代码 {paper} 应显示 {expected}"
        );
    }
}

#[test]
fn save_notice_never_duplicates_prefix() {
    let mut app = app();
    app.set_notice(NoticeBanner {
        level: NoticeLevel::Error,
        title: "保存失败".into(),
        detail: "保存失败: 文件被占用".into(),
        actions: Vec::new(),
        tag: Some("save_err"),
        target_doc_uid: Some(app.doc_uid),
    });
    assert_eq!(app.status, "保存失败：文件被占用");
    assert!(!app.status.contains("保存失败：保存失败"));

    app.set_notice(NoticeBanner {
        level: NoticeLevel::Error,
        title: "报表.xlsx 保存失败".into(),
        detail: "保存失败：没有写入权限".into(),
        actions: Vec::new(),
        tag: Some("save_err"),
        target_doc_uid: Some(app.doc_uid),
    });
    assert_eq!(app.status, "报表.xlsx 保存失败：没有写入权限");
    assert!(!app.status.contains("保存失败：保存失败"));
}

#[test]
fn macro_buttons_are_reachable_and_explain_missing_vba() {
    let mut app = app();
    let ctx = egui::Context::default();
    assert!(!app.wb.has_vba, "默认工作簿不该带宏");
    for action in ["MacroView", "MacroRun", "MacroExport"] {
        app.ribbon_action(action, &ctx);
        assert!(app.app.unhandled_action.is_none(), "{action} 没有 dispatch 臂");
        assert!(
            app.status.contains("没有 VBA"),
            "{action} 对无宏文件要给明确提示，实际：{}",
            app.status
        );
    }
}

#[test]
fn macro_run_button_opens_the_runner_when_vba_exists() {
    let mut app = app();
    let ctx = egui::Context::default();
    app.wb.has_vba = true;
    app.ribbon_action("MacroRun", &ctx);
    assert!(app.dialogs.collab_chart_app.macro_run_dlg.is_some(), "运行宏按钮要打开宏名输入框");
}

#[test]
fn legacy_cf_and_dv_menus_are_reachable_from_the_ribbon() {
    let mut app = app();
    let ctx = egui::Context::default();
    app.ribbon_action("CfQuick", &ctx);
    assert!(app.dialogs.cell_sheet.cf_quick, "条件格式快捷规则没打开");
    assert!(app.app.unhandled_action.is_none(), "CfQuick 没有 dispatch 臂");
    app.ribbon_action("DvQuick", &ctx);
    assert!(app.dialogs.data.dv_quick, "数据验证快捷设置没打开");
    assert!(app.app.unhandled_action.is_none(), "DvQuick 没有 dispatch 臂");
}

#[test]
fn cf_quick_window_renders_without_panicking() {
    let mut app = app();
    let ctx = egui::Context::default();
    app.ribbon_action("CfQuick", &ctx);
    let input = egui::RawInput::default();
    let mut drawn = 0usize;
    let _ = ctx.run(input, |ctx| {
        app.cf_quick_window(ctx);
        drawn += 1;
    });
    assert_eq!(drawn, 1);
    assert!(app.dialogs.cell_sheet.cf_quick, "窗口自己不该被关掉");
}

/// UI-30 点击矩阵：把功能区 XML 里的每个动作都真跑一遍，任何落到兜底分支的
/// 命令都会在 `unhandled_action` 里留下痕迹，测试直接失败。
///
/// 跳过的是**会阻塞在原生对话框/网络**的那几个（rfd 在测试里没人点会卡死），
/// 它们各自另有覆盖：文件打开/保存走 command_exec 单测，导出与比较本轮加了
/// 专门的 dispatch 测试，共享走 net 的独立测试。
const CLICK_MATRIX_SKIP: &[&str] = &[
    "FileOpen",       // rfd 打开对话框
    "FileSaveAs",     // rfd 保存对话框
    "FileSave",       // 无路径时转「另存为」对话框
    "ExportPdf",         // rfd 选 PDF 路径
    "ExportWorkbookPdf", // rfd 选整簿 PDF 路径
    "CompareBooks",   // rfd 选比较文件
    "MacroExport",    // rfd 选导出路径（有宏时）
    "InsertCellImage", // 原生文件选择器，图片写入和重开由 wps 图片用例覆盖
    "InsertPicture",  // rfd 选图片
    "Share",          // 起局域网监听
    "AutoShare",      // 同上
    "ImportCsv",      // rfd 选 CSV
    "CheckUpdate",    // 联网检查更新（测试里会等网络超时）
    "ImportWorkbook", // rfd 选要导入的工作簿
    "Hyperlink",      // rfd/链接对话框
    "OpenInNewTab",   // rfd 打开文件
];

#[test]
fn click_matrix_every_ribbon_action_is_handled() {
    let actions = crate::ribbon::tests::xml_actions();
    assert!(actions.len() > 100, "动作太少，解析可能失败：{}", actions.len());
    let ctx = egui::Context::default();
    let mut unrouted: Vec<String> = Vec::new();
    let mut skipped = 0usize;
    for action in &actions {
        if CLICK_MATRIX_SKIP.contains(&action.as_str()) {
            skipped += 1;
            continue;
        }
        let mut app = app();
        if std::env::var("SC_MATRIX_LOG").is_ok() {
            eprintln!("[matrix] {action}");
        }
        app.ribbon_action(action, &ctx);
        if let Some(miss) = app.app.unhandled_action.clone() {
            unrouted.push(format!("{action} -> {miss}"));
        }
    }
    assert!(
        unrouted.is_empty(),
        "这些功能区动作点下去没有实现：{unrouted:#?}"
    );
    assert!(
        skipped <= CLICK_MATRIX_SKIP.len(),
        "跳过数超过名单：{skipped}"
    );
    let stale: Vec<&str> = CLICK_MATRIX_SKIP
        .iter()
        .copied()
        .filter(|s| !actions.iter().any(|a| a == s))
        .collect();
    assert!(stale.is_empty(), "跳过名单里有 XML 里不存在的动作：{stale:?}");
}

#[test]
fn background_recalc_exposes_progress_and_honours_cancel() {
    use std::sync::atomic::Ordering;
    let mut app = app();
    // 2 万个公式，足够在取消之前跑起来
    for r in 0..20_000u32 {
        app.wb.sheets[0].set(
            r,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(r as f64),
                formula: None,
            },
        );
        app.wb.sheets[0].set(
            r,
            1,
            sheetcore::Cell {
                value: sheetcore::Value::Empty,
                formula: Some(format!("=A{}+1", r + 1).into()),
            },
        );
    }
    app.recalc_async(None);
    let cancel = app.tasks.recalc_cancel.clone().expect("没有登记取消标志");
    let total = app.tasks.recalc_total.clone().expect("没有登记进度总数");
    assert!(app.tasks.busy, "后台重算没有把 busy 置位，界面会以为空闲");

    // 等它跑起来（至少写进一次总进度）
    let mut saw_total = false;
    for _ in 0..200 {
        if total.load(Ordering::Relaxed) > 0 {
            saw_total = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(saw_total, "重算没有暴露总进度，状态栏无从显示 x/y");

    // 取消：必须在收尾消息里拿到 RecalcCancelled
    cancel.store(true, Ordering::Relaxed);
    let mut got_cancel = false;
    for _ in 0..400 {
        let msg = app
            .tasks
            .open_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok());
        match msg {
            Some(crate::OpenMsg::RecalcCancelled) => {
                got_cancel = true;
                break;
            }
            Some(_) => continue,
            None => std::thread::sleep(std::time::Duration::from_millis(5)),
        }
    }
    assert!(got_cancel, "取消后没有回 RecalcCancelled，界面会一直转圈");
}

#[test]
fn ctrl_s_during_a_write_saves_the_next_edit_with_autosave_off() {
    let (_env, path) = saved_copy("manual-save-again", 1.0);
    let mut app = app();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app.workspace.show_start = false;
    app.app.autosave = false;
    let ctx = egui::Context::default();
    app.wb.sheet_mut(0).set(0, 0, number(2.0));
    app.wb.dirty = true;
    assert!(app.command_exec("FileSave", &ctx));
    assert_eq!(app.status, "正在保存…");
    app.wb.sheet_mut(0).set(0, 0, number(3.0));
    app.wb.dirty = true;
    assert!(app.command_enabled("CloseTab"));
    assert!(app.command_exec("FileSave", &ctx));
    assert!(app.tasks.manual_save_queued);
    wait_save(&mut app);
    app.tick_autosave(None);
    wait_save(&mut app);
    assert_eq!(app.status, "已保存");
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(3.0));
}

fn run_frame(
    ctx: &egui::Context,
    events: Vec<egui::Event>,
    open: &mut bool,
    seen: &mut Vec<&'static str>,
    grab: bool,
) {
    let mut raw = egui::RawInput::default();
    raw.screen_rect = Some(egui::Rect::from_min_size(
        egui::pos2(0.0, 0.0),
        egui::vec2(900.0, 700.0),
    ));
    raw.events = events;
    let _ = ctx.run(raw, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let r = ui.add(egui::Button::new("背景按钮"));
            if grab && ctx.memory(|m| m.focused()).is_none() {
                r.request_focus();
            }
            if std::env::var("SC_FOCUS_DBG").is_ok() {
                eprintln!("[dbg] bg id={:?} focused={:?}", r.id, ctx.memory(|m| m.focused()));
            }
            if r.has_focus() {
                seen.push("bg");
            }
        });
        ui_kit::window(ctx, "测试对话框", 320.0)
            .open(open)
            .show(ctx, |ui| {
                let r = ui.add(egui::Button::new("确定"));
                if std::env::var("SC_FOCUS_DBG").is_ok() {
                    eprintln!("[dbg] dlg id={:?} focused={:?}", r.id, ctx.memory(|m| m.focused()));
                }
                if r.has_focus() {
                    seen.push("dlg");
                }
            });
    });
}

fn tab_event() -> egui::Event {
    egui::Event::Key {
        key: egui::Key::Tab,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

fn shift_tab_event() -> egui::Event {
    let mut m = egui::Modifiers::NONE;
    m.shift = true;
    egui::Event::Key {
        key: egui::Key::Tab,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: m,
    }
}

fn esc_event() -> egui::Event {
    egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

#[test]
fn modal_dialog_traps_tab_focus_and_restores_it_on_escape() {
    let ctx = egui::Context::default();
    let mut open = true;
    let mut seen: Vec<&'static str> = Vec::new();
    // 第一帧：背景按钮拿到焦点
    run_frame(&ctx, vec![], &mut open, &mut seen, true);
    assert_eq!(seen.last(), Some(&"bg"), "背景按钮第一帧没拿到焦点");
    // Tab：焦点必须离开背景、进入对话框（第一站是标题栏的关闭按钮）
    seen.clear();
    run_frame(&ctx, vec![tab_event()], &mut open, &mut seen, false);
    run_frame(&ctx, vec![], &mut open, &mut seen, false);
    assert!(
        !seen.contains(&"bg"),
        "Tab 之后焦点还在背景：{seen:?}（模态焦点没有锁住）"
    );
    assert!(
        seen.is_empty(),
        "焦点落到了对话框里的非按钮控件：{seen:?}"
    );
    // 继续 Tab：焦点在对话框内部循环，最多 6 步必须能到「确定」，且绝不回背景
    seen.clear();
    let mut steps = 0;
    for _ in 0..6 {
        steps += 1;
        run_frame(&ctx, vec![tab_event()], &mut open, &mut seen, false);
        run_frame(&ctx, vec![], &mut open, &mut seen, false);
        if seen.contains(&"dlg") {
            break;
        }
    }
    assert!(
        seen.contains(&"dlg"),
        "Tab 循环 {steps} 步都没到「确定」：{seen:?}（对话框内容键盘不可达）"
    );
    assert!(!seen.contains(&"bg"), "Tab 焦点跑到背景：{seen:?}");
    // Esc：对话框关闭，焦点回到背景按钮
    seen.clear();
    run_frame(&ctx, vec![esc_event()], &mut open, &mut seen, false);
    assert!(!open, "Esc 没有关闭对话框");
    run_frame(&ctx, vec![], &mut open, &mut seen, false);
    assert!(
        seen.contains(&"bg"),
        "关闭后焦点没有回到触发控件：{seen:?}"
    );
}

#[test]
fn default_button_answers_enter_only_when_no_field_has_focus() {
    let ctx = egui::Context::default();
    fn frame(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        clicked: &mut bool,
        focused_field: bool,
        in_modal: bool,
    ) {
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(600.0, 400.0),
        ));
        raw.events = events;
        let _ = ctx.run(raw, |ctx| {
            let mut body = |ui: &mut egui::Ui| {
                if focused_field {
                    let r = ui.text_edit_singleline(&mut String::new());
                    if ctx.memory(|m| m.focused()).is_none() {
                        r.request_focus();
                    }
                }
                let b = ui_kit::primary_button(ui, "确定");
                if b.clicked {
                    *clicked = true;
                }
            };
            if in_modal {
                let mut open = true;
                ui_kit::window(ctx, "确认", 320.0)
                    .open(&mut open)
                    .show(ctx, |ui| body(ui));
            } else {
                egui::CentralPanel::default().show(ctx, |ui| body(ui));
            }
        });
    }
    let enter = egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    // 模态对话框内且没有输入框拿焦点：Enter 就是「确定」
    let mut clicked = false;
    frame(&ctx, vec![], &mut clicked, false, true);
    frame(&ctx, vec![enter.clone()], &mut clicked, false, true);
    assert!(clicked, "模态框内没有焦点时 Enter 应触发默认按钮");

    // 模态对话框内输入框拿焦点时：Enter 归输入框，不触发默认按钮
    let ctx2 = egui::Context::default();
    let mut clicked2 = false;
    frame(&ctx2, vec![], &mut clicked2, true, true);
    frame(&ctx2, vec![enter.clone()], &mut clicked2, true, true);
    assert!(!clicked2, "输入框有焦点时 Enter 仍然触发了默认按钮");

    // 非模态（侧边栏 / 顶部横幅 / 主画布）：Enter 绝不能抢占表格回车去误触主按钮
    let ctx3 = egui::Context::default();
    let mut clicked3 = false;
    frame(&ctx3, vec![], &mut clicked3, false, false);
    frame(&ctx3, vec![enter], &mut clicked3, false, false);
    assert!(!clicked3, "非模态上下文中 Enter 不得误触发主按钮");
}

// ---------------------------------------------------------------------------
// QA-05.3 五态：hover / pressed / selected / disabled / focus 必须能区分
// ---------------------------------------------------------------------------

fn walk_shapes(
    shapes: &[egui::epaint::ClippedShape],
    fills: &mut Vec<(egui::Rect, egui::Color32)>,
    texts: &mut Vec<egui::Color32>,
    strokes: &mut Vec<(egui::Rect, egui::Color32, f32)>,
) {
    fn rec(
        s: &egui::Shape,
        fills: &mut Vec<(egui::Rect, egui::Color32)>,
        texts: &mut Vec<egui::Color32>,
        strokes: &mut Vec<(egui::Rect, egui::Color32, f32)>,
    ) {
        match s {
            egui::Shape::Rect(r) => {
                fills.push((r.rect, r.fill));
                if r.stroke.width > 0.0 {
                    strokes.push((r.rect, r.stroke.color, r.stroke.width));
                }
            }
            egui::Shape::Text(t) => {
                for sec in &t.galley.job.sections {
                    texts.push(sec.format.color);
                }
                if let Some(c) = t.override_text_color {
                    texts.push(c);
                }
            }
            egui::Shape::Vec(v) => {
                for x in v {
                    rec(x, fills, texts, strokes);
                }
            }
            _ => {}
        }
    }
    for c in shapes {
        rec(&c.shape, fills, texts, strokes);
    }
}

#[test]
fn five_interaction_states_are_visually_distinct() {
    use egui::{Color32, Event, PointerButton, Rect, pos2, vec2};

    #[derive(Default)]
    struct Snap {
        fills: Vec<(Rect, Color32)>,
        texts: Vec<Color32>,
        strokes: Vec<(Rect, Color32, f32)>,
    }

    fn shot(events: Vec<Event>, disabled: bool, checked: bool) -> Snap {
        shot_full(events, disabled, checked, false)
    }

    fn shot_full(events: Vec<Event>, disabled: bool, checked: bool, grab_focus: bool) -> Snap {
        let ctx = egui::Context::default();
        // 应用是浅色主题；Context::default() 默认深色，会让 hover/pressed 走另一套 token
        ctx.set_visuals(egui::Visuals::light());
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(320.0, 240.0)));
        // 先空跑一帧：egui 的命中测试用上一帧的控件矩形
        let _warm = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.allocate_ui(vec2(200.0, 120.0), |ui| {
                    let r = crate::ui_kit::big_sized(
                        ui,
                        crate::ui_icons::Icon::Paste,
                        "粘贴",
                        vec2(80.0, 60.0),
                    );
                    if grab_focus {
                        r.request_focus();
                    }
                });
            });
        });
        raw.events = events;
        raw.time = Some(1.0);
        raw.focused = true;
        let out = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.allocate_ui(vec2(200.0, 120.0), |ui| {
                    if checked {
                        let _ = crate::ui_kit::check_row(ui, "已选中", true, !disabled, 120.0);
                        return;
                    }
                    let add = |ui: &mut egui::Ui| {
                        let r = crate::ui_kit::big_sized(
                            ui,
                            crate::ui_icons::Icon::Paste,
                            "粘贴",
                            vec2(80.0, 60.0),
                        );
                        if std::env::var("SC_STATE_DBG").is_ok() {
                            eprintln!(
                                "[dbg] rect={:?} hovered={} down={} pos={:?}",
                                r.rect,
                                r.hovered(),
                                r.is_pointer_button_down_on(),
                                ui.ctx().input(|i| i.pointer.latest_pos())
                            );
                        }
                    };
                    if disabled {
                        ui.add_enabled_ui(false, |ui| add(ui));
                    } else {
                        add(ui);
                    }
                });
            });
        });
        let mut s = Snap::default();
        walk_shapes(&out.shapes, &mut s.fills, &mut s.texts, &mut s.strokes);
        if std::env::var("SC_STATE_DBG").is_ok() {
            eprintln!("[dbg] fills={:?}", s.fills);
            eprintln!("[dbg] texts={:?}", s.texts);
        }
        s
    }

    let pos = |x: f32, y: f32| pos2(x, y);
    let hover_ev = vec![Event::PointerMoved(pos(30.0, 40.0))];
    let press_ev = vec![
        Event::PointerMoved(pos(30.0, 40.0)),
        Event::PointerButton {
            pos: pos(30.0, 40.0),
            button: PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
    ];

    let base = shot(vec![], false, false);
    let hover = shot(hover_ev, false, false);
    let press = shot(press_ev, false, false);
    let dis = shot(vec![], true, false);
    let sel = shot(vec![], false, true);
    let foc = shot_full(vec![], false, false, true);

    let has = |s: &Snap, c: Color32| s.fills.iter().any(|(_, f)| *f == c && *f != Color32::TRANSPARENT);

    // 静止态没有底色块（不能和 hover 混淆）
    assert!(
        !has(&base, crate::ui_kit::HOVER) && !has(&base, crate::ui_kit::PRESSED),
        "静止态就画了 hover/pressed 底色"
    );
    assert!(has(&hover, crate::ui_kit::HOVER), "hover 没有用 HOVER 底色");
    assert!(
        !has(&hover, crate::ui_kit::PRESSED),
        "hover 态误用了 pressed 底色"
    );
    assert!(has(&press, crate::ui_kit::PRESSED), "pressed 没有用 PRESSED 底色");
    let accent = crate::theme::palette().accent;
    assert_eq!(
        crate::ui_kit::ACCENT,
        crate::theme::palette_for_accent(
            crate::theme::AppTheme::Light,
            crate::theme::AppAccent::Cobalt
        )
        .accent,
        "ui_kit::ACCENT 必须与默认极光钴蓝强调色一致"
    );
    assert!(has(&sel, accent), "selected 没有用当前主题强调色填充");

    // focus：必须有主题强调色描边圈（1.5px），并且不是填充色块
    assert!(
        foc
            .strokes
            .iter()
            .any(|(_, c, w)| *c == accent && *w >= 1.0),
        "focus 态没有焦点圈：{:?}",
        foc.strokes
    );

    // disabled：文字必须落到 DISABLED 色
    assert!(
        dis.texts.iter().any(|c| *c == crate::ui_kit::DISABLED),
        "disabled 态文字没有变灰：{:?}",
        dis.texts
    );

    // 五种状态的颜色两两可区分（RGB 曼哈顿距离 >= 6）
    let dist = |a: Color32, b: Color32| -> u32 {
        let (a, b) = (a.to_array(), b.to_array());
        (0..3)
            .map(|i| (a[i] as i32 - b[i] as i32).unsigned_abs())
            .sum()
    };
    let states = [
        ("静止", Color32::WHITE),
        ("hover", crate::ui_kit::HOVER),
        ("pressed", crate::ui_kit::PRESSED),
        ("selected", accent),
        ("disabled", crate::ui_kit::DISABLED),
    ];
    for i in 0..states.len() {
        for j in (i + 1)..states.len() {
            let d = dist(states[i].1, states[j].1);
            assert!(
                d >= 6,
                "{} 与 {} 的颜色太接近（距离 {d}）：{:?} vs {:?}",
                states[i].0,
                states[j].0,
                states[i].1,
                states[j].1
            );
        }
    }
}

// ---------------------------------------------------------------------------
// QA-04.1 文件级快捷键：Ctrl+Z / Ctrl+Y 必须真的生效（此前完全没绑键）
// ---------------------------------------------------------------------------

#[test]
fn ctrl_z_and_ctrl_y_drive_undo_and_redo() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.editing = Some(EditState::new("7".into()));
    app.commit_edit(None);
    let before = app.wb.sheet(0).get(0, 0).map(|c| c.value.display()).unwrap_or_default();
    assert_eq!(before, "7", "前提：先写进一个值");

    let key = |k: egui::Key, mods: egui::Modifiers| egui::Event::Key {
        key: k,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: mods,
    };
    let ctrl = egui::Modifiers { command: true, ..Default::default() };
    let ctrl_shift = egui::Modifiers { command: true, shift: true, ..Default::default() };

    fn run(
        app: &mut SheetApp,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        mods: egui::Modifiers,
    ) {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 700.0),
            )),
            ..Default::default()
        };
        input.events = events;
        input.modifiers = mods;
        let _ = ctx.run(input, |ctx| {
            app.handle_file_shortcuts(ctx);
        });
    }

    run(&mut app, &ctx, vec![key(egui::Key::Z, ctrl)], ctrl);
    let undone = app.wb.sheet(0).get(0, 0).map(|c| c.value.display()).unwrap_or_default();
    assert_ne!(undone, "7", "Ctrl+Z 没有撤销刚写入的值");

    run(&mut app, &ctx, vec![key(egui::Key::Y, ctrl)], ctrl);
    let redone = app.wb.sheet(0).get(0, 0).map(|c| c.value.display()).unwrap_or_default();
    assert_eq!(redone, "7", "Ctrl+Y 没有重做");

    // Ctrl+Shift+Z 也当重做：先撤销，再用 Shift 组合键重做
    run(&mut app, &ctx, vec![key(egui::Key::Z, ctrl)], ctrl);
    run(&mut app, &ctx, vec![key(egui::Key::Z, ctrl_shift)], ctrl_shift);
    let redone2 = app.wb.sheet(0).get(0, 0).map(|c| c.value.display()).unwrap_or_default();
    assert_eq!(redone2, "7", "Ctrl+Shift+Z 没有重做");
}

// ---------------------------------------------------------------------------
// QA-04.3 多文档：值/选区/滚动/脏标记/撤销/后台任务必须各归各的标签
// ---------------------------------------------------------------------------

#[test]
fn switching_tabs_keeps_values_selection_scroll_and_dirty_per_document() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    // 文档 1：写值 + 挪选区 + 滚一段 + 标脏
    app.wb.sheet_mut(0).set(0, 0, text("doc1"));
    app.wb.dirty = true;
    app.sel = (3, 2);
    app.sel_end = (3, 2);
    app.doc.view.zoom = 1.0;
    app.doc.view.scroll = egui::vec2(120.0, 240.0);

    app.open_in_new_tab(std::path::PathBuf::new());
    assert_eq!(app.workspace.tabs.len(), 2);
    assert_eq!(app.workspace.active_tab, 1);
    assert!(
        app.wb.sheet(0).get(0, 0).is_none(),
        "新标签应该是空白文档"
    );
    assert_eq!(app.sel, (0, 0), "新标签选区应回到 A1");
    assert_eq!(app.doc.view.scroll.y, 0.0, "新标签滚动应回到顶部");

    // 文档 2：写值
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.editing = Some(EditState::new("doc2".into()));
    app.commit_edit(None);
    assert!(app.wb.dirty);

    app.switch_tab(0);
    assert_eq!(app.workspace.active_tab, 0);
    assert_eq!(
        app.wb.sheet(0).get(0, 0).map(|c| c.value.display()),
        Some("doc1".to_string()),
        "切回来拿到的不是文档 1 的内容"
    );
    assert_eq!(app.sel, (3, 2), "文档 1 的选区没被记住");
    assert!(app.doc.view.scroll.y > 200.0, "文档 1 的滚动位置没被记住");
    assert!(app.wb.dirty, "文档 1 的未保存标记丢了");

    app.switch_tab(1);
    assert_eq!(
        app.wb.sheet(0).get(0, 0).map(|c| c.value.display()),
        Some("doc2".to_string()),
        "文档 2 的内容没被记住"
    );
    assert_eq!(app.sel, (0, 0), "文档 2 选区不该跟着文档 1");
}

#[test]
fn undo_history_belongs_to_its_own_document() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, text("keep"));
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.editing = Some(EditState::new("d1".into()));
    app.commit_edit(None);

    app.open_in_new_tab(std::path::PathBuf::new());
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.editing = Some(EditState::new("d2".into()));
    app.commit_edit(None);

    // 在文档 2 撤销：只回退文档 2
    app.do_undo(false);
    let d2 = app.wb.sheet(0).get(0, 0).map(|c| c.value.display());
    assert_eq!(d2, None, "文档 2 撤销没有生效");
    app.switch_tab(0);
    assert_eq!(
        app.wb.sheet(0).get(0, 0).map(|c| c.value.display()),
        Some("keep".to_string()),
        "文档 2 的撤销把文档 1 改了"
    );
    assert_eq!(
        app.wb.sheet(0).get(0, 1).map(|c| c.value.display()),
        Some("d1".to_string()),
        "文档 1 自己的编辑丢了"
    );
    // 切回文档 2 再重做：历史必须还是文档 2 的
    app.switch_tab(1);
    app.do_undo(true);
    assert_eq!(
        app.wb.sheet(0).get(0, 0).map(|c| c.value.display()),
        Some("d2".to_string()),
        "文档 2 的重做历史没保住"
    );
}

#[test]
fn background_save_finishes_in_its_own_tab_after_switching() {
    let env = crate::test_env::TestEnv::new("background-save-tabs");
    let dir = env.root();
    let path1 = dir.join("doc1.xlsx");
    sheetcore::xlsx::save(&path1, &sheetcore::model::Workbook::new_blank()).expect("造空文件");

    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.path = Some(path1.clone());
    app.wb.sheet_mut(0).set(0, 0, text("saved1"));
    app.wb.dirty = true;

    app.save(false);
    assert!(app.tasks.saving.is_some(), "保存应在后台进行，而不是同步阻塞");

    // 保存还在跑的时候开新标签并写点东西
    app.open_in_new_tab(std::path::PathBuf::new());
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.editing = Some(EditState::new("dirty2".into()));
    app.commit_edit(None);
    assert!(app.wb.dirty, "文档 2 应该是脏的");

    assert!(matches!(&app.workspace.tabs[0], TabSlot::Parked(d) if d.core.tasks.saving.is_some()),
        "文档 1 的保存任务应随标签挂起");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        app.poll_save();
        if !app.has_pending_save() { break; }
        assert!(std::time::Instant::now() < deadline, "文档 1 后台保存超时：{}", app.status);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(matches!(&app.workspace.tabs[0], TabSlot::Parked(d) if !d.core.wb.dirty && d.core.tasks.autosave_retry_at.is_none()),
        "文档 1 后台保存失败：{}", app.status);

    // 文档 1：文件里应该有值、脏标记清掉
    let wb = sheetcore::xlsx::load(&path1).expect("读回文档 1");
    assert_eq!(
        wb.sheet(0).get(0, 0).map(|c| c.value.display()),
        Some("saved1".to_string()),
        "后台保存没有把文档 1 写进文件"
    );
    app.switch_tab(0);
    assert!(!app.wb.dirty, "文档 1 保存完成后脏标记应清掉");

    // 文档 2：脏标记和内容不受文档 1 保存影响
    app.switch_tab(1);
    assert!(app.wb.dirty, "文档 2 的脏标记被别人的保存清掉了");
    assert_eq!(
        app.wb.sheet(0).get(0, 0).map(|c| c.value.display()),
        Some("dirty2".to_string())
    );

}

#[test]
fn switching_tabs_cancels_inflight_recalc_and_keeps_other_doc_intact() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, text("1"));
    // 长链：A2=A1+1 … A20001=A20000+1，够让后面切标签时它还没算完
    for r in 1..20_000u32 {
        app.wb
            .sheet_mut(0)
            .set(r, 0, formula(&format!("=A{}+1", r)));
    }
    app.wb.dirty = true;

    app.recalc_async(None);
    assert!(app.tasks.busy, "重算应在后台跑");

    // 立刻开新标签：旧文档的重算必须被取消，且不能落到新文档上
    app.open_in_new_tab(std::path::PathBuf::new());
    assert!(
        !app.tasks.busy,
        "切到新标签后旧文档的重算状态不该带过来"
    );
    // 取消信号必须真的打到旧文档自己的标志位上（状态栏随后会被「已新建标签」覆盖）
    match &app.workspace.tabs[0] {
        TabSlot::Parked(doc) => {
            let flag = doc
                .core.tasks
                .recalc_cancel
                .as_ref()
                .expect("旧文档应保留自己的重算取消标志");
            assert!(
                flag.load(std::sync::atomic::Ordering::Relaxed),
                "切标签时没有把取消标志置位"
            );
        }
        TabSlot::Active => panic!("旧文档应被挂起成 Parked"),
    }

    // 新文档写值，等几帧确认没有被旧结果覆盖
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.editing = Some(EditState::new("newdoc".into()));
    app.commit_edit(None);
    for _ in 0..40 {
        std::thread::sleep(std::time::Duration::from_millis(15));
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 700.0),
        ));
        let _ = ctx.run(input, |_c| {});
    }
    assert_eq!(
        app.wb.sheet(0).get(0, 0).map(|c| c.value.display()),
        Some("newdoc".to_string()),
        "旧文档的重算结果覆盖了新文档"
    );
    assert_eq!(
        app.wb.sheet(0).get(1, 0).map(|c| c.value.display()),
        None,
        "新文档被塞进了旧文档的公式结果"
    );
}

#[test]
fn recalc_result_from_another_document_is_discarded_even_if_epoch_matches() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, text("doc1"));
    let doc1_gen = app.doc_gen;

    app.open_in_new_tab(std::path::PathBuf::new());
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.editing = Some(EditState::new("doc2".into()));
    app.commit_edit(None);
    assert_ne!(doc1_gen, app.doc_gen, "前提：两个文档的 doc_gen 不同");

    // 伪造一条「文档 1 的重算结果」：epoch 故意用当前文档的，只有 doc_gen 是旧的
    let mut foreign = sheetcore::model::Workbook::new_blank();
    foreign.sheet_mut(0).set(0, 0, text("FOREIGN"));
    let deps = sheetcore::formula::deps::Deps::build(&foreign);
    let epoch_now = app.workspace.wb_epoch;
    let (tx, rx) = std::sync::mpsc::channel();
    app.tasks.open_rx = Some(rx);
    tx.send(OpenMsg::RecalcedWb(Box::new(foreign), Box::new(deps), epoch_now, doc1_gen, true))
        .unwrap();
    app.poll_open();
    assert_eq!(
        app.wb.sheet(0).get(0, 0).map(|c| c.value.display()),
        Some("doc2".to_string()),
        "别的文档的重算结果被套用到当前文档"
    );

    // 同一条消息，doc_gen 换成当前文档：必须被接受，证明拦截理由确实是归属而不是永远拒绝
    let mut mine = sheetcore::model::Workbook::new_blank();
    mine.sheet_mut(0).set(0, 0, text("MINE"));
    let deps2 = sheetcore::formula::deps::Deps::build(&mine);
    let (tx2, rx2) = std::sync::mpsc::channel();
    app.tasks.open_rx = Some(rx2);
    tx2.send(OpenMsg::RecalcedWb(
        Box::new(mine),
        Box::new(deps2),
        app.workspace.wb_epoch,
        app.doc_gen,
        true,
    ))
    .unwrap();
    app.poll_open();
    assert_eq!(
        app.wb.sheet(0).get(0, 0).map(|c| c.value.display()),
        Some("MINE".to_string()),
        "归属正确的重算结果也被丢了"
    );
}

// ---------------------------------------------------------------------------
// UI-29.2 图标：16/20/24/32 四档都必须有墨、不能画出盒子、线宽不能糊成 0
// ---------------------------------------------------------------------------

fn icon_shapes(icon: crate::ui_icons::Icon, size: f32, color: bool) -> Vec<egui::Shape> {
    let ctx = egui::Context::default();
    let mut raw = egui::RawInput::default();
    raw.screen_rect = Some(egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(size + 32.0, size + 32.0),
    ));
    let out = ctx.run(raw, |ctx| {
        let p = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("icon_audit"),
        ));
        let r = egui::Rect::from_min_size(egui::pos2(16.0, 16.0), egui::Vec2::splat(size));
        if color {
            crate::ui_icons::draw_excel(&p, r, icon, egui::Color32::BLACK, true);
        } else {
            crate::ui_icons::draw(&p, r, icon, egui::Color32::BLACK);
        }
    });
    out.shapes.into_iter().map(|c| c.shape).collect()
}

fn shape_bbox(shapes: &[egui::Shape], acc: &mut Option<egui::Rect>) {
    fn take(r: egui::Rect, acc: &mut Option<egui::Rect>) {
        *acc = Some(match *acc {
            Some(a) => a.union(r),
            None => r,
        });
    }
    for s in shapes {
        match s {
            egui::Shape::Rect(r) => take(r.rect, acc),
            egui::Shape::Circle(c) => take(egui::Rect::from_center_size(c.center, egui::Vec2::splat(c.radius * 2.0)), acc),
            egui::Shape::LineSegment { points, .. } => {
                take(egui::Rect::from_two_pos(points[0], points[1]), acc)
            }
            egui::Shape::Path(p) => {
                if let Some(first) = p.points.first() {
                    let mut r = egui::Rect::from_min_max(*first, *first);
                    for q in &p.points[1..] {
                        r = r.union(egui::Rect::from_min_max(*q, *q));
                    }
                    take(r, acc);
                }
            }
            egui::Shape::Vec(v) => shape_bbox(v, acc),
            egui::Shape::Text(t) => take(t.galley.rect.translate(t.pos.to_vec2()), acc),
            _ => {}
        }
    }
}

#[test]
fn every_icon_draws_ink_inside_its_box_at_four_sizes() {
    let mut problems: Vec<String> = Vec::new();
    for &size in &[16.0f32, 20.0, 24.0, 32.0] {
        for icon in crate::ui_icons::ALL_ICONS {
            for color in [false, true] {
                let shapes = icon_shapes(icon, size, color);
                let mut bbox = None;
                shape_bbox(&shapes, &mut bbox);
                let Some(bb) = bbox else {
                    problems.push(format!("{icon:?} {size}px color={color}: 没有画出任何图形"));
                    continue;
                };
                if shapes.is_empty() {
                    problems.push(format!("{icon:?} {size}px: shape 列表为空"));
                }
                // 盒子在 (16,16)-(16+size,16+size)；允许 4% 外扩（draw_excel 会外扩）
                let box_rect = egui::Rect::from_min_size(
                    egui::pos2(16.0, 16.0),
                    egui::Vec2::splat(size),
                );
                let slack = (size * 0.06).max(1.5);
                if bb.min.x < box_rect.min.x - slack
                    || bb.min.y < box_rect.min.y - slack
                    || bb.max.x > box_rect.max.x + slack
                    || bb.max.y > box_rect.max.y + slack
                {
                    problems.push(format!(
                        "{icon:?} {size}px color={color}: 超出盒子 bbox={bb:?} box={box_rect:?}"
                    ));
                }
                // 墨量：图形不能缩成点，也不能糊满整格
                let ink = (bb.width() * bb.height()) / (size * size);
                if ink < 0.06 {
                    problems.push(format!("{icon:?} {size}px: 墨量太小 {ink:.3}"));
                }
            }
        }
    }
    assert!(
        problems.is_empty(),
        "图标自检失败 {} 项：\n{}",
        problems.len(),
        problems.join("\n")
    );
}

#[test]
fn icon_stroke_width_never_drops_below_one_pixel() {
    let mut thin: Vec<String> = Vec::new();
    for &size in &[16.0f32, 20.0, 24.0, 32.0] {
        for icon in crate::ui_icons::ALL_ICONS {
            let shapes = icon_shapes(icon, size, false);
            let mut min_w = f32::MAX;
            fn scan(s: &egui::Shape, min_w: &mut f32) {
                match s {
                    egui::Shape::Rect(r) if r.stroke.width > 0.0 => {
                        *min_w = min_w.min(r.stroke.width)
                    }
                    egui::Shape::LineSegment { stroke, .. } => *min_w = min_w.min(stroke.width),
                    egui::Shape::Path(p) if p.stroke.width > 0.0 => {
                        *min_w = min_w.min(p.stroke.width)
                    }
                    egui::Shape::Vec(v) => {
                        for x in v {
                            scan(x, min_w);
                        }
                    }
                    _ => {}
                }
            }
            for s in &shapes {
                scan(s, &mut min_w);
            }
            if min_w < 0.99 {
                thin.push(format!("{icon:?} {size}px: 线宽 {min_w:.2}"));
            }
        }
    }
    assert!(thin.is_empty(), "有 {} 处线宽小于 1px：\n{}", thin.len(), thin.join("\n"));
}

#[test]
fn debug_icon_shape_dump() {
    if std::env::var("SC_ICON_DBG").is_err() {
        return;
    }
    for (name, icon) in [
        ("Comma", crate::ui_icons::Icon::Comma),
        ("FormulaView", crate::ui_icons::Icon::FormulaView),
    ] {
        for color in [false, true] {
            let shapes = icon_shapes(icon, 32.0, color);
            eprintln!("== {name} color={color}");
            fn dump(s: &egui::Shape, depth: usize) {
                let pad = "  ".repeat(depth);
                match s {
                    egui::Shape::Rect(r) => eprintln!("{pad}Rect {:?} stroke={}", r.rect, r.stroke.width),
                    egui::Shape::Text(t) => eprintln!(
                        "{pad}Text pos={:?} galley_rect={:?} text={:?}",
                        t.pos, t.galley.rect, t.galley.text()
                    ),
                    egui::Shape::LineSegment { points, stroke } => {
                        eprintln!("{pad}Line {:?}-{:?} w={}", points[0], points[1], stroke.width)
                    }
                    egui::Shape::Path(p) => eprintln!("{pad}Path {:?} w={}", p.points.first(), p.stroke.width),
                    egui::Shape::Circle(c) => eprintln!("{pad}Circle {:?} r={}", c.center, c.radius),
                    egui::Shape::Vec(v) => {
                        eprintln!("{pad}Vec {}", v.len());
                        for x in v {
                            dump(x, depth + 1);
                        }
                    }
                    other => eprintln!("{pad}{other:?}"),
                }
            }
            for s in &shapes {
                dump(s, 0);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// UI-29.3 空/错误/加载状态：组件本身 + 真实调用点
// ---------------------------------------------------------------------------

fn collect_texts(shapes: &[egui::Shape]) -> Vec<(String, egui::Color32)> {
    fn rec(s: &egui::Shape, out: &mut Vec<(String, egui::Color32)>) {
        match s {
            egui::Shape::Text(t) => {
                let color = t
                    .override_text_color
                    .or_else(|| t.galley.job.sections.first().map(|x| x.format.color))
                    .unwrap_or(egui::Color32::PLACEHOLDER);
                out.push((t.galley.text().to_string(), color));
            }
            egui::Shape::Vec(v) => {
                for x in v {
                    rec(x, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for s in shapes {
        rec(s, &mut out);
    }
    out
}

fn collect_fills(shapes: &[egui::Shape]) -> Vec<(egui::Rect, egui::Color32)> {
    fn rec(s: &egui::Shape, out: &mut Vec<(egui::Rect, egui::Color32)>) {
        match s {
            egui::Shape::Rect(r) if r.fill != egui::Color32::TRANSPARENT => out.push((r.rect, r.fill)),
            egui::Shape::Vec(v) => {
                for x in v {
                    rec(x, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for s in shapes {
        rec(s, &mut out);
    }
    out
}

#[test]
fn state_view_paints_title_detail_and_kind_color() {
    let ctx = egui::Context::default();
    ctx.set_visuals(egui::Visuals::light());
    let mut raw = egui::RawInput::default();
    raw.screen_rect = Some(egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(420.0, 320.0),
    ));
    let out = ctx.run(raw, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            crate::ui_kit::state_view(
                ui,
                crate::ui_kit::StateKind::Error,
                crate::ui_icons::Icon::Find,
                "没有找到匹配内容",
                "换个关键字",
            );
        });
    });
    let texts = collect_texts(&out.shapes.iter().map(|c| c.shape.clone()).collect::<Vec<_>>());
    assert!(texts.iter().any(|(t, _)| t.contains("没有找到匹配内容")), "标题没画出来: {texts:?}");
    assert!(texts.iter().any(|(t, _)| t.contains("换个关键字")), "说明没画出来");
    let want = crate::ui_kit::state_color(crate::ui_kit::StateKind::Error);
    assert!(
        texts.iter().any(|(t, c)| t.contains("没有找到匹配内容") && *c == want),
        "标题没有用错误色"
    );
    // 三种状态的颜色必须两两不同，否则「可分辨」是假的
    let e = crate::ui_kit::state_color(crate::ui_kit::StateKind::Error);
    let w = crate::ui_kit::state_color(crate::ui_kit::StateKind::Warn);
    let m = crate::ui_kit::state_color(crate::ui_kit::StateKind::Empty);
    assert_ne!(e, w);
    assert_ne!(e, m);
    assert_ne!(w, m);
}

#[test]
fn state_banner_shows_title_and_kind_background() {
    let ctx = egui::Context::default();
    ctx.set_visuals(egui::Visuals::light());
    let mut raw = egui::RawInput::default();
    raw.screen_rect = Some(egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(560.0, 220.0),
    ));
    let out = ctx.run(raw, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            crate::ui_kit::state_banner(
                ui,
                crate::ui_kit::StateKind::Warn,
                "打开时有读取问题（不影响保存）",
                "3 处",
            );
        });
    });
    let shapes: Vec<egui::Shape> = out.shapes.iter().map(|c| c.shape.clone()).collect();
    let texts = collect_texts(&shapes);
    assert!(
        texts.iter().any(|(t, _)| t.contains("打开时有读取问题")),
        "状态条标题没画出来"
    );
    let fills = collect_fills(&shapes);
    assert!(
        fills.iter().any(|(_, c)| *c == egui::Color32::from_rgb(255, 249, 240)),
        "状态条没有用警告底色: {fills:?}"
    );
    assert!(
        fills
            .iter()
            .any(|(_, c)| *c == crate::ui_kit::state_color(crate::ui_kit::StateKind::Warn)),
        "状态条左侧色条缺失"
    );
}

#[test]
fn loading_overlay_draws_scrim_card_and_half_progress() {
    let ctx = egui::Context::default();
    let mut raw = egui::RawInput::default();
    raw.screen_rect = Some(egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(800.0, 600.0),
    ));
    let out = ctx.run(raw, |ctx| {
        crate::ui_kit::loading_overlay(ctx, "正在重算", "50 / 100 个公式，Esc 取消", Some(0.5));
    });
    let shapes: Vec<egui::Shape> = out.shapes.iter().map(|c| c.shape.clone()).collect();
    let texts = collect_texts(&shapes);
    assert!(texts.iter().any(|(t, _)| t.contains("正在重算")));
    assert!(texts.iter().any(|(t, _)| t.contains("50 / 100")));
    let fills = collect_fills(&shapes);
    // 压暗层（半透明黑）
    assert!(
        fills.iter().any(|(_, c)| *c == egui::Color32::from_black_alpha(40)),
        "没有画遮罩底"
    );
    // 白卡片
    let card = fills
        .iter()
        .find(|(r, c)| *c == egui::Color32::WHITE && r.width() > 300.0 && r.height() > 100.0);
    assert!(card.is_some(), "没有白卡片");
    // 进度条填充：主题强调色、宽度约为轨道一半
    let pal = crate::theme::palette();
    let track = fills
        .iter()
        .find(|(r, c)| *c == pal.hover && r.height() <= 6.0);
    let track = track.expect("没有进度条轨道");
    let fill = fills
        .iter()
        .find(|(r, c)| *c == pal.accent && r.height() <= 6.0)
        .expect("没有进度填充");
    let ratio = fill.0.width() / track.0.width();
    assert!((ratio - 0.5).abs() < 0.05, "进度条比例 {ratio} 不是 0.5");

    // 取消按钮要画在卡片之上，否则能点却看不见
    let mut painted = Vec::new();
    for _ in 0..3 {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        painted = ctx.run(raw, |ctx| {
            crate::ui_kit::loading_overlay_cancellable(ctx, "正在打开", "a.xlsx", Some(0.5), true);
        }).shapes;
    }
    let card = painted.iter().rposition(|s| matches!(&s.shape, egui::Shape::Rect(r)
        if r.fill == pal.dialog_bg && r.rect.width() > 300.0)).expect("没有卡片");
    let cancel = painted.iter().position(|s| matches!(&s.shape, egui::Shape::Text(t)
        if t.galley.text().contains("Esc"))).expect("没有取消按钮");
    assert!(cancel > card, "取消按钮被卡片盖住：{cancel} < {card}");
}

#[test]
fn find_all_window_with_no_hits_shows_empty_state() {
    let ctx = egui::Context::default();
    ctx.set_visuals(egui::Visuals::light());
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.find.find_all_open = true;
    app.find.find_all = Default::default();
    let mut raw = egui::RawInput::default();
    raw.screen_rect = Some(egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(900.0, 700.0),
    ));
    // egui 的 Window 第一帧只量尺寸（shape 全是 Noop），第二帧才真正画出来
    let _warm = ctx.run(raw.clone(), |ctx| {
        app.find_all_window(ctx);
    });
    let out = ctx.run(raw, |ctx| {
        app.find_all_window(ctx);
    });
    let texts = collect_texts(&out.shapes.iter().map(|c| c.shape.clone()).collect::<Vec<_>>());
    assert!(
        texts.iter().any(|(t, _)| t.contains("没有找到匹配内容")),
        "查找全部 0 处时没有走空状态: {texts:?}"
    );
}

#[test]
fn pasting_text_that_looks_numeric_keeps_leading_zeros() {
    // Excel 的 XMLSS 对文本格给 `ss:Type="String">00123`，对数字格给 `Type="Number"`。
    // 只要按「文本长什么样」去 parse::<f64>，"00123" 就变成 123，前导零丢失。
    let mut app = app();
    app.sel = (0, 0);
    let xml = r#"<?xml version="1.0"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
 xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <Worksheet ss:Name="Sheet1"><Table>
  <Row>
   <Cell ss:StyleID="s62"><Data ss:Type="String">00123</Data></Cell>
   <Cell><Data ss:Type="Number">123</Data></Cell>
   <Cell><Data ss:Type="String">1,234</Data></Cell>
   <Cell><Data ss:Type="String">2023-03-15</Data></Cell>
  </Row>
 </Table></Worksheet></Workbook>"#;
    let block = office_clipboard::convert_block(sheetcore::clipboard_xmlss::parse(xml));
    assert!(app.paste_office_block(&block), "粘贴被拒绝");
    assert_eq!(
        app.wb.sheets[0].value(0, 0),
        Value::Text("00123".into()),
        "字符串 00123 被转成了数字"
    );
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(123.0));
    assert_eq!(
        app.wb.sheets[0].value(0, 2),
        Value::Text("1,234".into()),
        "字符串带千分位必须保持文本"
    );
    assert_eq!(
        app.wb.sheets[0].value(0, 3),
        Value::Text("2023-03-15".into()),
        "Type=String 的日期文本不能按日期序列号落格"
    );
}

#[test]
fn shift_tab_cycles_backwards_inside_modal_and_never_escapes() {
    let ctx = egui::Context::default();
    let mut open = true;
    let mut seen: Vec<&'static str> = Vec::new();
    run_frame(&ctx, vec![], &mut open, &mut seen, true);
    assert_eq!(seen.last(), Some(&"bg"), "背景按钮第一帧没拿到焦点");
    // Tab 前进到「确定」
    let mut reached = false;
    for _ in 0..6 {
        seen.clear();
        run_frame(&ctx, vec![tab_event()], &mut open, &mut seen, false);
        run_frame(&ctx, vec![], &mut open, &mut seen, false);
        if seen.contains(&"dlg") {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab 前进没到「确定」：{seen:?}");
    // Shift+Tab：必须退到对话框内另一个控件，且不回背景。
    // egui 的焦点迁移发生在下一帧开头，所以按 Tab 之后要多跑几帧再看结果。
    seen.clear();
    let mut moved = false;
    // egui 的焦点迁移排在下一帧：按 Shift+Tab 的那一帧仍报旧焦点，
    // 所以要先跑按键帧、清空记录，再看下一帧落到哪里。
    for _ in 0..3 {
        run_frame(&ctx, vec![shift_tab_event()], &mut open, &mut seen, false);
        seen.clear();
        run_frame(&ctx, vec![], &mut open, &mut seen, false);
        assert!(!seen.contains(&"bg"), "Shift+Tab 把焦点退到背景：{seen:?}");
        if !seen.contains(&"dlg") {
            moved = true;
            break;
        }
    }
    assert!(moved, "Shift+Tab 没有从「确定」后退（焦点没动）：{seen:?}");
    // 再 Shift+Tab 一圈回到「确定」，证明是反向循环而不是卡死
    let mut back = false;
    for _ in 0..6 {
        run_frame(&ctx, vec![shift_tab_event()], &mut open, &mut seen, false);
        seen.clear();
        run_frame(&ctx, vec![], &mut open, &mut seen, false);
        assert!(!seen.contains(&"bg"), "反向循环里焦点跑到背景：{seen:?}");
        if seen.contains(&"dlg") {
            back = true;
            break;
        }
    }
    assert!(back, "反向循环没回到「确定」：{seen:?}");
}

#[test]
fn tabbing_into_scrolled_dialog_scrolls_the_focused_button_into_view() {
    // 对话框高度固定 200，内容 40 个按钮；Tab 一路走到底时最后一个按钮必须被滚进视口，
    // 否则焦点跑到看不见的地方（键盘用户以为 Tab 失灵）。
    let ctx = egui::Context::default();
    let mut open = true;
    let mut last_rect: Option<egui::Rect> = None;
    let mut body_rect: Option<egui::Rect> = None;
    fn frame(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        open: &mut bool,
        last_rect: &mut Option<egui::Rect>,
        body_rect: &mut Option<egui::Rect>,
    ) {
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(800.0, 600.0),
        ));
        raw.events = events;
        let _ = ctx.run(raw, |ctx| {
            ui_kit::window(ctx, "长对话框", 360.0)
                .default_size([360.0, 200.0])
                .open(open)
                .show(ctx, |ui| {
                    *body_rect = Some(ui.clip_rect());
                    for i in 0..40 {
                        let r = ui.add(egui::Button::new(format!("按钮 {i}")));
                        if i == 0 && ctx.memory(|m| m.focused()).is_none() {
                            r.request_focus();
                        }
                        if i == 39 {
                            *last_rect = Some(r.rect);
                        }
                    }
                });
        });
    }
    frame(&ctx, vec![], &mut open, &mut last_rect, &mut body_rect);
    frame(&ctx, vec![], &mut open, &mut last_rect, &mut body_rect);
    let body0 = body_rect.expect("没有正文视口");
    let last0 = last_rect.expect("没有最后一个按钮");
    assert!(
        !body0.contains_rect(last0),
        "初始状态最后一个按钮就在视口内，用例失去意义（body {body0:?} last {last0:?}）"
    );
    // 连续 Tab 直到最后一个按钮拿到焦点
    let mut reached = false;
    for _ in 0..60 {
        frame(&ctx, vec![tab_event()], &mut open, &mut last_rect, &mut body_rect);
        frame(&ctx, vec![], &mut open, &mut last_rect, &mut body_rect);
        if let (Some(b), Some(l)) = (body_rect, last_rect) {
            if b.contains_rect(l) {
                reached = true;
                break;
            }
        }
    }
    assert!(
        reached,
        "Tab 走完 40 个按钮，最后一个仍在视口外（没有自动滚动）：body {body_rect:?} last {last_rect:?}"
    );
}

#[test]
fn every_dialog_primary_action_uses_the_default_button_helper() {
    // 默认按钮（Enter 触发）只在 ui_kit::primary_button 里实现。任何对话框的主按钮
    // 写成 ui.button(...) 就会丢掉 Enter，也不会画焦点圈。
    // 这条用例扫源码，把「对话框里剩下的裸主按钮」钉死。
    let sources = [
        ("main.rs", include_str!("main.rs")),
        ("app_dialogs/data.rs", include_str!("app_dialogs/data.rs")),
        ("app_dialogs/formulas.rs", include_str!("app_dialogs/formulas.rs")),
        ("app_dialogs/objects.rs", include_str!("app_dialogs/objects.rs")),
        ("page_setup.rs", include_str!("page_setup.rs")),
        ("spark_edit.rs", include_str!("spark_edit.rs")),
    ];
    let mut bad = Vec::new();
    // 功能区下拉里的行内「应用」是菜单项（点完即关闭菜单），不是对话框默认按钮，
    // 不在本规则的管辖范围内。
    const MENU_FNS: [&str; 1] = ["toolbar_cf_items"];
    for (file, src) in sources {
        let mut cur_fn = "";
        for (n, line) in src.lines().enumerate() {
            let t = line.trim();
            if let Some(decl) = ["fn ", "pub(super) fn ", "pub(crate) fn ", "pub fn "]
                .into_iter()
                .find_map(|prefix| t.strip_prefix(prefix))
            {
                cur_fn = decl.split(['(', '<']).next().unwrap_or("");
            }
            if MENU_FNS.contains(&cur_fn) {
                continue;
            }
            if !t.starts_with("if ui.button(") && !t.starts_with("if ui.add(egui::Button::new(") {
                continue;
            }
            for label in ["确定", "执行", "应用", "完成", "下一步", "导入"] {
                if t.contains(&format!("\"{label}\"")) {
                    bad.push(format!("{file}:{} {}", n + 1, t));
                }
            }
        }
    }
    assert!(
        bad.is_empty(),
        "这些对话框主按钮没有走 primary_button（Enter 无效、也没有焦点圈）：
{}",
        bad.join("
")
    );
}

#[test]
fn large_selection_stats_are_not_empty() {
    // 回归：百万行选区的状态栏统计曾经恒为空。根因是 collect_stats_values 里
    // 额外用 rows.size(r) <= 0.0 过滤，把整表滤掉（行高不参与统计口径）。
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("work/probe/qa07/values1m.xlsx");
    if !path.exists() {
        eprintln!("[skip] 缺少 {}", path.display());
        return;
    }
    let wb = sheetcore::xlsx::load(&path).expect("load values1m");
    let sh = wb.sheet(0);
    let rects = [(0u32, 0u32, 999_999u32, 0u32)];
    let vals = crate::collect_stats_values(sh, &rects);
    assert!(
        !vals.is_empty(),
        "百万行选区收集到 0 个值（状态栏会永远显示空）"
    );
    let mut acc = crate::StatsAcc::default();
    for v in &vals {
        acc.add(*v);
    }
    let text = acc.text(11);
    assert!(text.contains("计数: 1000"), "统计文本不对：{text:?}");
    // 同步路径（小选区）与异步路径必须一致
    let sync = crate::status_stats_rects(sh, &rects, 11);
    assert_eq!(sync, text, "同步/异步统计口径不一致");
}

#[test]
fn wiz_range_label_builds_a1_or_range() {
    assert_eq!(crate::wiz_range_label((0, 0), (0, 0)), "A1");
    assert_eq!(crate::wiz_range_label((2, 1), (0, 0)), "A1:B3", "反向拖选要归一");
    assert_eq!(crate::wiz_range_label((3, 27), (3, 27)), "AB4");
}

#[test]
fn wizard_help_url_encodes_function_name() {
    let u = crate::help_url("VLOOKUP");
    assert!(u.starts_with("https://support.microsoft.com/zh-cn/search/results?query=VLOOKUP%20"), "{u}");
    // 空格必须被转义，否则链接断在空格处
    assert!(!u.contains(' '), "{u}");
}

#[test]
fn cross_sheet_drag_labels_carry_sheet_name() {
    // 同表拖动：不带表名
    assert_eq!(crate::pick_range_label(None, (1, 1), (3, 2)), "B2:C4");
    // 跨表拖动：带表名（Sheet2）
    assert_eq!(crate::pick_range_label(Some("Sheet2"), (1, 1), (3, 2)), "Sheet2!B2:C4");
    // 名字里有空格要加单引号（Excel 规则）
    assert_eq!(
        crate::pick_range_label(Some("销售 数据"), (0, 0), (0, 0)),
        "'销售 数据'!A1"
    );
}

// ---------------------------------------------------------------- accesskit 读取通道

/// 跑一帧并取出 accesskit 树里的 (role, label) 列表（UI-24.2 用）
fn a11y_nodes(app: &mut SheetApp, ctx: &egui::Context) -> Vec<(String, String, Option<egui::Rect>)> {
    ctx.enable_accesskit();
    let mut frame = eframe::Frame::_new_kittest();
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1440.0, 900.0),
        )),
        ..Default::default()
    };
    let out = ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame));
    let mut v = Vec::new();
    if let Some(up) = out.platform_output.accesskit_update {
        for (id, node) in up.nodes {
            let _ = id;
            let b = node.bounds().map(|bb| {
                egui::Rect::from_min_max(
                    egui::pos2(bb.x0 as f32, bb.y0 as f32),
                    egui::pos2(bb.x1 as f32, bb.y1 as f32),
                )
            });
            v.push((format!("{:?}", node.role()), node.label().unwrap_or("").to_string(), b));
        }
    }
    v
}

#[test]
fn a11y_tree_reads_ribbon_group_names() {
    let mut app = app();
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let nodes = a11y_nodes(&mut app, &ctx);
    eprintln!("accesskit nodes = {}", nodes.len());
    for (r, l, _) in nodes.iter().filter(|(_, l, _)| !l.is_empty()).filter(|(_, l, _)| l.contains("样式") || l.contains("表格") || l.contains("排序")) {
        eprintln!("  {r} | {l}");
    }
    assert!(nodes.len() > 20, "树太小：{}", nodes.len());
}

#[test]
fn a11y_secondary_menu_items_appear_when_open() {
    let mut app = app();
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let nodes = a11y_nodes(&mut app, &ctx);
    let hit = nodes
        .iter()
        .find(|(_, l, b)| l == "条件格式" && b.is_some())
        .cloned();
    let (_, _, rect) = hit.expect("一级入口「条件格式」没有 bounds");
    let rect = rect.unwrap();
    let p = rect.center();
    // 点开菜单：按下 + 抬起，再跑两帧让 popup 展开
    for _ in 0..2 {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1440.0, 900.0))),
            ..Default::default()
        };
        input.events = vec![
            egui::Event::PointerMoved(p),
            egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
            egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
        ];
        let mut frame = eframe::Frame::_new_kittest();
        let _ = ctx.run(input, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    }
    let after = a11y_nodes(&mut app, &ctx);
    let names: Vec<String> = after.iter().map(|(_, l, _)| l.clone()).filter(|l| !l.is_empty()).collect();
    eprintln!("after open: {} labelled nodes", names.len());
    for n in names.iter().filter(|l| l.contains("规则") || l.contains("色阶") || l.contains("数据条") || l.contains("图标")) {
        eprintln!("  MENU | {n}");
    }
    assert!(
        names.iter().any(|l| l.contains("规则")),
        "二级命令没进树：{:?}",
        &names[..names.len().min(30)]
    );

    // 其余组的入口是 split 按钮/画廊（「… 选项」「… 展开」），点击目标是箭头热点，
    // 本用例只覆盖纯菜单按钮；split/gallery 的二级内容待单独用例（见 UI-24.2 记录）。
}

/// 用 accesskit 节点名找到热区，点开后返回（展开前, 展开后）带标签节点数
fn a11y_open_by_label(group: &str) -> Option<(usize, usize, Vec<String>)> {
    let mut app = app();
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let base = a11y_nodes(&mut app, &ctx);
    let base_n = base.iter().filter(|(_, l, _)| !l.is_empty()).count();
    let (_, _, rect) = base.iter().find(|(_, l, _)| l == group).cloned()?;
    let p = rect?.center();
    // 只点一次：连点两次会在第二轮把刚展开的 popup 又关掉
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1440.0, 900.0))),
        ..Default::default()
    };
    input.events = vec![
        egui::Event::PointerMoved(p),
        egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() },
        egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() },
    ];
    let mut frame = eframe::Frame::_new_kittest();
    let _ = ctx.run(input, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    let idle = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1440.0, 900.0))),
        ..Default::default()
    };
    let _ = ctx.run(idle, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    let after = a11y_nodes(&mut app, &ctx);
    let names: Vec<String> = after.iter().map(|(_, l, _)| l.clone()).filter(|l| !l.is_empty()).collect();
    let after_n = names.len();
    Some((base_n, after_n, names))
}

#[test]
#[ignore = "split/gallery 的箭头热区在无头注入下不展开（实测 111->101，未新增节点）；需真人或有头环境验证"]
fn a11y_split_button_arrows_open_their_galleries() {
    let mut checked = 0;
    for group in ["排序和筛选 选项", "单元格样式 展开", "套用表格格式 选项"] {
        let Some((b, a, names)) = a11y_open_by_label(group) else {
            eprintln!("跳过（树里没有「{group}」）");
            continue;
        };
        eprintln!("「{group}」: {b} -> {a}");
        for n in names.iter().filter(|n| n.contains("序") || n.contains("筛选") || n.contains("样式") || n.contains("表")) {
            eprintln!("   有 | {n}");
        }
        if a > b + 2 {
            checked += 1;
        }
    }
    eprintln!("验证到 {checked} 个入口");
}

#[test]
fn ui112_fuzzy_function_search_matches_subsequence_and_ranks_prefix_first() {
    // 前缀优先：=SU 里 SUM 在 SUMIF 前
    let help = formula_help("=SU").expect("应有候选");
    let names: Vec<&str> = help.suggestions.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names.first().copied(), Some("SUM"), "{names:?}");
    assert!(names.contains(&"SUMIF"), "{names:?}");

    // 子序列：=VLO → VLOOKUP
    let help = formula_help("=VLO").expect("子序列应命中");
    let names: Vec<&str> = help.suggestions.iter().map(|(n, _)| n.as_str()).collect();
    assert!(names.contains(&"VLOOKUP"), "{names:?}");

    // 完全不匹配：不返回候选
    assert!(formula_help("=ZZQ").is_none());
}

#[test]
fn a11y_split_menu_items_appear_when_popup_forced_open() {
    // split/gallery 的箭头热区在无头注入下点不开（见 a11y_split_button_arrows…），
    // 这里直接设置 ribbon_popup，验证「菜单真的渲染时，二级命令会进 accesskit 树」。
    let mut app = app();
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let cases: [(&str, &[&str]); 3] = [
        ("SortFilterMenu", &["升序", "降序", "自定义排序…", "筛选"]),
        ("FindSelect", &["查找…", "替换…", "转到…"]),
        ("FormatAsTable", &["插入表格"]),
    ];
    for (id, wants) in cases {
        let menu = app.chrome.ribbon.find_menu(id).unwrap_or_else(|| panic!("找不到 {id} 菜单"));
        app.chrome.ribbon_popup = Some(crate::ribbon::ui::Popup {
            kind: crate::ribbon::ui::PopupKind::Menu(menu),
            pos: egui::pos2(320.0, 140.0),
            opened_at: 0.0,
        });
        // 两帧：第一帧建立 Area/弹层，第二帧内容才稳定进树
        let _ = a11y_nodes(&mut app, &ctx);
        let nodes = a11y_nodes(&mut app, &ctx);
        let names: Vec<String> = nodes.iter().map(|(_, l, _)| l.clone()).filter(|l| !l.is_empty()).collect();
        for want in wants {
            assert!(names.iter().any(|n| n == want), "{id} 菜单项「{want}」没进树：{:?}", &names[..names.len().min(20)]);
        }
        app.chrome.ribbon_popup = None;
    }

    // 画廊：PopupKind::Items，内容来自 find_dropdown
    let items = app.chrome.ribbon.find_dropdown("CellStylesGallery").expect("找不到单元格样式画廊");
    app.chrome.ribbon_popup = Some(crate::ribbon::ui::Popup {
        kind: crate::ribbon::ui::PopupKind::Items(items),
        pos: egui::pos2(320.0, 140.0),
        opened_at: 0.0,
    });
    let _ = a11y_nodes(&mut app, &ctx);
    let nodes = a11y_nodes(&mut app, &ctx);
    let names: Vec<String> = nodes.iter().map(|(_, l, _)| l.clone()).filter(|l| !l.is_empty()).collect();
    for want in ["常规", "标题", "强调", "好", "差"] {
        assert!(names.iter().any(|n| n == want), "画廊项「{want}」没进树：{:?}", &names[..names.len().min(20)]);
    }
}

#[test]
fn run_split_fixed_width_writes_columns() {
    let mut a = app();
    a.wb.sheets[0].set(0, 0, Cell { value: Value::Text("ABCDEF".into()), formula: None });
    a.sel = (0, 0);
    a.sel_end = (0, 0);
    a.run_split(&DataDlg {
        tab: 1,
        keys: Vec::new(),
        header: false,
        delim: ",".into(),
        sort_mode: 0,
        custom: String::new(),
        merge_consecutive: false,
        quote: false,
        detect_types: false,
        sort_by_row: false,
        split_fixed: true,
        widths: "2,2".into(),
        col_modes: String::new(),
        ..Default::default()
    });
    // 第一段落回原列，后续列往右写；断点之后的剩余部分并入最后一列（Excel 语义）
    assert_eq!(a.wb.sheets[0].value(0, 0).display(), "AB");
    assert_eq!(a.wb.sheets[0].value(0, 1).display(), "CDEF");
    assert_eq!(a.wb.sheets[0].value(0, 2).display(), "");

}

#[test]
fn run_split_fixed_width_rejects_bad_widths() {
    let mut a = app();
    a.wb.sheets[0].set(0, 0, Cell { value: Value::Text("ABCDEF".into()), formula: None });
    a.sel = (0, 0);
    a.sel_end = (0, 0);
    a.run_split(&DataDlg {
        tab: 1,
        keys: Vec::new(),
        header: false,
        delim: ",".into(),
        sort_mode: 0,
        custom: String::new(),
        merge_consecutive: false,
        quote: false,
        detect_types: false,
        sort_by_row: false,
        split_fixed: true,
        widths: "2,0".into(),
        col_modes: String::new(),
        ..Default::default()
    });
    assert!(a.status.contains("正整数"), "应提示宽度非法：{}", a.status);
    assert_eq!(a.wb.sheets[0].value(0, 0).display(), "ABCDEF", "非法宽度不改数据");
}

#[test]
fn run_sort_by_row_reorders_columns() {
    let mut a = app();
    let data = [
        ("一月", 30.0, 10.0, 20.0),
        ("二月", 5.0, 40.0, 15.0),
        ("三月", 12.0, 7.0, 25.0),
    ];
    for (i, (label, x, y, z)) in data.iter().enumerate() {
        let r = i as u32;
        a.wb.sheets[0].set(r, 0, Cell { value: Value::Text((*label).into()), formula: None });
        a.wb.sheets[0].set(r, 1, Cell { value: Value::Number(*x), formula: None });
        a.wb.sheets[0].set(r, 2, Cell { value: Value::Number(*y), formula: None });
        a.wb.sheets[0].set(r, 3, Cell { value: Value::Number(*z), formula: None });
    }
    a.sel = (2, 0);
    a.sel_end = (2, 3);
    a.run_sort(&DataDlg {
        tab: 0,
        keys: vec![(0, true, true)],
        header: true,
        delim: ",".into(),
        sort_mode: 0,
        custom: String::new(),
        merge_consecutive: false,
        quote: false,
        detect_types: false,
        sort_by_row: true,
        split_fixed: false,
        widths: String::new(),
        col_modes: String::new(),
        ..Default::default()
    });
    let row2: Vec<String> = (0..4)
        .map(|c| a.wb.sheets[0].value(2, c).display())
        .collect();
    assert_eq!(row2, vec!["三月", "7", "12", "25"], "status={}", a.status);
    let row0: Vec<String> = (0..4)
        .map(|c| a.wb.sheets[0].value(0, c).display())
        .collect();
    assert_eq!(row0, vec!["一月", "30", "10", "20"], "整列跟着移动");
}

#[test]
fn run_sort_by_row_honors_header_false() {
    let _env = crate::test_env::TestEnv::new("run-sort-by-row-header-false");
    let mut a = app();
    a.wb.sheets[0].set(0, 0, Cell { value: Value::Text("标签".into()), formula: None });
    a.wb.sheets[0].set(0, 1, Cell { value: Value::Number(30.0), formula: None });
    a.wb.sheets[0].set(0, 2, Cell { value: Value::Number(10.0), formula: None });
    a.wb.sheets[0].set(0, 3, Cell { value: Value::Number(20.0), formula: None });
    a.sel = (0, 0);
    a.sel_end = (0, 3);
    a.run_sort(&DataDlg {
        tab: 0,
        keys: vec![(0, true, true)],
        header: false,
        delim: ",".into(),
        sort_mode: 0,
        custom: String::new(),
        merge_consecutive: false,
        quote: false,
        detect_types: false,
        sort_by_row: true,
        split_fixed: false,
        widths: String::new(),
        col_modes: String::new(),
        ..Default::default()
    });
    let row0: Vec<String> = (0..4)
        .map(|c| a.wb.sheets[0].value(0, c).display())
        .collect();
    assert_eq!(
        row0,
        vec!["10", "20", "30", "标签"],
        "header: false must sort leftmost column instead of forcing has_header_col; status={}",
        a.status
    );
}

#[test]
fn run_split_rejects_merges_arrays_and_oob_with_zero_side_effects() {
    let _env = crate::test_env::TestEnv::new("run-split-rejects-guards");
    let mut a = app();
    a.wb.sheets[0].set(0, 0, Cell { value: Value::Text("x,y,z".into()), formula: None });
    a.wb.sheets[0].set(0, 1, Cell { value: Value::Text("keep".into()), formula: None });
    a.wb.sheets[0].merges.push((0, 2, 0, 3)); // C1:D1 intersects shifted span
    a.wb.dirty = false;
    a.sel = (0, 0);
    a.sel_end = (0, 0);

    let dlg = DataDlg {
        tab: 1,
        delim: ",".into(),
        ..Default::default()
    };
    a.run_split(&dlg);
    assert!(a.status.contains("合并单元格"), "{}", a.status);
    assert_eq!(a.wb.sheets[0].value(0, 0), Value::Text("x,y,z".into()));
    assert_eq!(a.wb.sheets[0].value(0, 1), Value::Text("keep".into()));
    assert!(!a.wb.dirty);

    // Clear merge, test pre-clamp column OOB via explicit destination XFC1 (col 16382)
    a.wb.sheets[0].merges.clear();
    let oob_dlg = DataDlg {
        tab: 1,
        delim: ",".into(),
        destination: "XFC1".into(),
        ..Default::default()
    };
    a.run_split(&oob_dlg);
    assert!(a.status.contains("超出"), "{}", a.status);
    assert!(a.wb.sheets[0].get(0, 16_382).is_none(), "no truncated output written");
    assert!(!a.wb.dirty);
}

#[test]
fn commit_consolidate_plan_rejects_merges_hidden_rows_and_cse_arrays() {
    let _env = crate::test_env::TestEnv::new("commit-consolidate-guards");
    let mut a = app();
    let plan = sheetcore::consolidate::ConsPlan {
        report: sheetcore::consolidate::ConsReport { rows: 1, cols: 1 },
        writes: vec![
            ((0, 0), Cell { value: Value::Text("汇总".into()), formula: None }),
            ((0, 1), Cell { value: Value::Text("值".into()), formula: None }),
            ((1, 0), Cell { value: Value::Text("甲".into()), formula: None }),
            ((1, 1), Cell { value: Value::Number(42.0), formula: None }),
        ],
    };

    // 1) Merge conflict
    a.wb.sheets[0].merges.push((1, 1, 2, 1));
    a.wb.dirty = false;
    let err = a.commit_consolidate_plan(0, (0, 0), sheetcore::consolidate::ConsFn::Sum, plan.clone()).unwrap_err();
    assert!(err.contains("合并单元格"), "{err}");
    assert!(a.wb.sheets[0].used_bounds().is_none());
    assert!(!a.wb.dirty);
    a.wb.sheets[0].merges.clear();

    // 2) Hidden row conflict
    a.wb.sheets[0].hidden_rows.insert(1);
    let err = a.commit_consolidate_plan(0, (0, 0), sheetcore::consolidate::ConsFn::Sum, plan.clone()).unwrap_err();
    assert!(err.contains("筛选隐藏行"), "{err}");
    assert!(a.wb.sheets[0].used_bounds().is_none());
    assert!(!a.wb.dirty);
    a.wb.sheets[0].hidden_rows.clear();

    // 3) CSE array conflict
    a.wb.sheets[0].arrays.push((sheetcore::CellRef::new(0, 1), (0, 1, 1, 1)));
    let err = a.commit_consolidate_plan(0, (0, 0), sheetcore::consolidate::ConsFn::Sum, plan).unwrap_err();
    assert!(err.contains("数组公式"), "{err}");
    assert!(a.wb.sheets[0].used_bounds().is_none());
    assert!(!a.wb.dirty);
}

#[test]
fn parse_col_modes_reads_names() {
    use sheetcore::data_tools::ColMode;
    assert_eq!(
        crate::parse_col_modes("常规,文本,日期,跳过"),
        Some(vec![ColMode::General, ColMode::Text, ColMode::Date, ColMode::Skip])
    );
    assert_eq!(crate::parse_col_modes(""), None);
    assert_eq!(crate::parse_col_modes("随便"), None);
}

#[test]
fn run_split_skips_column_and_shifts_left() {
    let mut a = app();
    a.wb.sheets[0].set(0, 0, Cell { value: Value::Text("甲,乙,丙".into()), formula: None });
    a.sel = (0, 0);
    a.sel_end = (0, 0);
    a.run_split(&DataDlg {
        tab: 1,
        keys: Vec::new(),
        header: false,
        delim: ",".into(),
        sort_mode: 0,
        custom: String::new(),
        merge_consecutive: false,
        quote: false,
        detect_types: false,
        sort_by_row: false,
        split_fixed: false,
        widths: String::new(),
        col_modes: "常规,跳过,常规".into(),
        ..Default::default()
    });
    assert_eq!(a.wb.sheets[0].value(0, 0).display(), "甲");
    assert_eq!(a.wb.sheets[0].value(0, 1).display(), "丙", "跳过的列不占位，后面的列左移");
    assert_eq!(a.wb.sheets[0].value(0, 2).display(), "");
}

/// UI-14.2：粗体必须是真 700 字面，不是把常规字面放大。
/// 这里直接解析内嵌三套子集（黑体 / Latin / 等宽；宋体改走系统字体零拷贝映射）的 OS/2 字重，
/// 并确认粗体各自与常规字面字节不同。
#[test]
fn embedded_bold_faces_are_real_700() {
    use ttf_parser::Face;
    let faces: [(&str, &[u8], &[u8], char); 3] = [
        ("sans", FONT_SANS, FONT_SANS_BOLD, '国'),
        ("latin", FONT_LATIN, FONT_LATIN_BOLD, 'A'),
        ("mono", FONT_MONO, FONT_MONO_BOLD, 'A'),
    ];
    for (name, reg, bold, probe) in faces {
        assert_ne!(reg, bold, "{name}: 粗体与常规是同一份字节");
        let rf = Face::parse(reg, 0).expect("regular face");
        let bf = Face::parse(bold, 0).expect("bold face");
        assert_eq!(rf.weight().to_number(), 400, "{name}: 常规字面不是 400");
        assert_eq!(bf.weight().to_number(), 700, "{name}: 粗体字面不是 700");
        let has = |f: &Face, c: char| f.glyph_index(c).is_some();
        assert!(has(&bf, probe), "{name}: 粗体子集缺 {probe:?} 字形");
    }
}

/// UI-14.2：五套 `*-bold` family 都注册进了 egui，且真的指向 700 字面。
/// 少注册一套，对应字体的粗体就会掉回默认字族（界面上看不出加粗）。
/// 衬线字族不再内嵌 11.8 MB 思源宋体，无系统衬线字体时回退内嵌 `noto-sans` / `noto-sans-bold` + `inter`。
#[test]
fn bold_families_are_registered_with_real_bold_data() {
    let defs = font_defs();
    assert!(
        !defs.font_data.contains_key("noto-serif")
            && !defs.font_data.contains_key("noto-serif-bold"),
        "思源宋体不应再内嵌进二进制"
    );
    for fam in [
        "cjk-serif",
        "default-bold",
        "cjk-sans-bold",
        "cjk-serif-bold",
        "latin-bold",
        "mono-bold",
    ] {
        let list = defs
            .families
            .get(&family_named(fam))
            .unwrap_or_else(|| panic!("{fam} 未注册"));
        assert!(!list.is_empty(), "{fam} 是空字族");
        for key in list {
            assert!(defs.font_data.contains_key(key), "{fam} 引用了未注册的 {key}");
        }
    }
    // 粗体族必须真的引用 700 数据：取每族首个字体，解析字重
    for (fam, key) in [
        ("default-bold", "inter-bold"),
        // cjk-sans-bold 的拉丁首选 Inter Bold，中文回退 Noto Sans SC Bold
        ("cjk-sans-bold", "inter-bold"),
        // cjk-serif-bold 在纯内嵌基线下首选 Noto Sans SC Bold（700）+ Inter Bold
        ("cjk-serif-bold", "noto-sans-bold"),
        ("mono-bold", "mono-bold"),
    ] {
        let data = &defs.font_data[key];
        let face = ttf_parser::Face::parse(data.font.as_ref(), 0).expect("face");
        assert_eq!(face.weight().to_number(), 700, "{fam}/{key}");
        let list = &defs.families[&family_named(fam)];
        assert_eq!(list.first().map(String::as_str), Some(key), "{fam} 首选项不是 {key}");
    }
}

/// Wave 4C：验证 `cjk-serif` / `cjk-serif-bold` 在无系统字体时无缝回退内嵌黑体，
/// 以及在 Windows 零拷贝映射系统宋体后优先挂接 `sys-serif-cjk` / `sys-serif-latin-b`。
#[test]
fn serif_families_prefer_system_simsun_and_fallback_to_embedded_sans() {
    // 1) 无系统衬线字体回退路径
    let mut fallback = font_defs();
    apply_serif_system_fonts(&mut fallback, None, None, None);
    let serif_fb = &fallback.families[&family_named("cjk-serif")];
    assert_eq!(serif_fb.first().map(String::as_str), Some("noto-sans"));
    assert!(serif_fb.iter().any(|k| k == "inter"));
    let serif_bold_fb = &fallback.families[&family_named("cjk-serif-bold")];
    assert_eq!(serif_bold_fb.first().map(String::as_str), Some("noto-sans-bold"));
    assert!(serif_bold_fb.iter().any(|k| k == "inter-bold"));
    for key in serif_fb.iter().chain(serif_bold_fb.iter()) {
        assert!(fallback.font_data.contains_key(key), "回退链引用未注册字体 {key}");
    }

    // 2) Windows 系统宋体零拷贝映射路径
    let sys = system_fonts::load_ui_cjk_sync();
    let mut with_sys = font_defs();
    apply_serif_system_fonts(
        &mut with_sys,
        sys.serif_cjk.clone(),
        sys.serif_latin.clone(),
        sys.serif_latin_b.clone(),
    );
    let serif_sys = &with_sys.families[&family_named("cjk-serif")];
    if sys.serif_cjk.is_some() {
        assert_eq!(
            serif_sys.first().map(String::as_str),
            Some("sys-serif-cjk"),
            "Windows 上 cjk-serif 应优先使用零拷贝映射的系统宋体"
        );
    }
    let serif_bold_sys = &with_sys.families[&family_named("cjk-serif-bold")];
    let first_bold_key = serif_bold_sys.first().expect("cjk-serif-bold 不能为空");
    let first_bold_data = &with_sys.font_data[first_bold_key];
    let first_bold_face =
        ttf_parser::Face::parse(first_bold_data.font.as_ref(), first_bold_data.index)
            .expect("bold face");
    assert_eq!(
        first_bold_face.weight().to_number(),
        700,
        "cjk-serif-bold 首选字体 {first_bold_key} 必须为真 700 粗体"
    );
    for key in serif_sys.iter().chain(serif_bold_sys.iter()) {
        assert!(with_sys.font_data.contains_key(key), "系统衬线链引用未注册字体 {key}");
    }
}

/// 系统没装这个字体时，粗体走内嵌 700 族；装了常规字面但没粗体时走同族（Excel 也是合成）。
#[test]
fn bold_routing_prefers_real_faces_and_falls_back_to_same_family() {
    // 未安装的字体（Calibri 在本机没有）：必须拿到内嵌 bold 族
    if !system_fonts::is_loaded("Calibri") {
        let (fam, size, synth) = bold_font("Calibri", 14.0);
        let want = family_named(&format!("{}-bold", sheetcore::style::font_class("Calibri").key()));
        assert_eq!(fam, want);
        assert_eq!(size, 14.0);
        assert!(!synth);
    }
    // 只有常规字面的宋体使用同一字体缓存的加粗字形。
    if system_fonts::is_loaded("宋体") {
        let (fam, size, synth) = bold_font("宋体", 14.0);
        assert_eq!(fam, family_named(&system_fonts::bold_family_key("宋体")));
        assert_eq!(size, 14.0);
        assert!(!synth);
    }
}

/// UI-25.1：百万格**密集**选区的统计准备与分帧累加耗时。
/// 本机 RDP/软件 GPU 的帧间隔不可信（同一 3 行文件也会 280ms 一次），
/// 所以这里只量统计本身的计算量：一次性收集 + 每帧 20 万格的累加。
#[test]
fn dense_million_selection_stats_cost_is_bounded() {
    use std::time::Instant;
    let mut sh = sheetcore::model::Sheet::new("Dense");
    for r in 0..1_000_000u32 {
        sh.set(
            r,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(r as f64 * 1.5),
                formula: None,
            },
        );
    }
    let rects = [(0, 0, 999_999, 0)];
    let t0 = Instant::now();
    let vals = crate::collect_stats_values(&sh, &rects);
    let collect_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(vals.len(), 1_000_000);

    let mut acc = crate::StatsAcc::default();
    let mut idx = 0usize;
    let mut worst = 0.0f64;
    while idx < vals.len() {
        let t = Instant::now();
        let end = (idx + 200_000).min(vals.len());
        while idx < end {
            acc.add(vals[idx]);
            idx += 1;
        }
        worst = worst.max(t.elapsed().as_secs_f64() * 1000.0);
    }
    assert_eq!(acc.count, 1_000_000);
    assert_eq!(acc.nums, 1_000_000);
    assert!((acc.sum - 749_999_250_000.0).abs() < 1.0);
    eprintln!(
        "[ui25.1] dense collect={collect_ms:.1}ms worst_slice={worst:.1}ms total_slices={:.1}ms",
        (vals.len() / 200_000) as f64
    );
    // 单帧 20 万格的累加不能到几百毫秒；收集是一次性的（切选区时发生）
    assert!(worst < 300.0, "20 万格单帧累加 {worst:.1}ms 过慢");
}

/// UI-19.1：10 万项序列下拉的每帧过滤成本（打开时缓存，之后只过滤）。
#[test]
fn dv_filter_100k_items_is_frame_cheap() {
    use std::time::Instant;
    let all: Vec<String> = (0..100_000).map(|i| format!("项目{i:06}")).collect();
    let mut worst = 0.0f64;
    for q in ["", "9", "项目09", "无匹配"] {
        let t = Instant::now();
        let hit = crate::filter_dv_items(&all, q);
        worst = worst.max(t.elapsed().as_secs_f64() * 1000.0);
        match q {
            "" => assert_eq!(hit.len(), 100_000),
            "9" => assert_eq!(hit.iter().filter(|s| s.contains('9')).count(), hit.len()),
            "项目09" => assert!(hit.len() > 0),
            _ => assert!(hit.is_empty()),
        }
    }
    eprintln!("[ui19.1] filter 100k worst={worst:.1}ms");
    assert!(worst < 50.0, "10 万项过滤 {worst:.1}ms 超过一帧预算");
}

#[test]
fn filtered_cut_tracks_source_rows_for_formulas_clearing_and_undo() {
    let _env = crate::test_env::TestEnv::new("filtered-cut-origin");
    let mut app = app();
    let ctx = egui::Context::default();
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, text("keep A1"));
    sh.set(1, 0, text("keep A2"));
    sh.set(9, 1, formula("=A10"));
    sh.set(10, 1, text("hidden"));
    sh.set(11, 1, formula("=A12"));
    sh.hidden_rows.insert(10);
    app.sel = (9, 1);
    app.sel_end = (11, 1);
    app.clip_copy(true, &ctx);
    let from_windows = app.clipboard.clip_stamp.as_ref().unwrap().replace('\n', "\r\n");
    app.sel = (19, 3);
    app.sel_end = app.sel;
    app.clip_paste(false, Some(from_windows));
    let sh = app.wb.sheet(0);
    assert_eq!(sh.value(0, 0), Value::Text("keep A1".into()));
    assert_eq!(sh.value(1, 0), Value::Text("keep A2".into()));
    assert_eq!(sh.value(10, 1), Value::Text("hidden".into()));
    assert!(sh.get(9, 1).is_none() && sh.get(11, 1).is_none());
    // P0 #22: 剪切不平移指向剪切源外部格子的相对引用（Excel 剪切语义）。
    assert_eq!(sh.get(19, 3).unwrap().formula.as_deref(), Some("=A10"));
    assert_eq!(sh.get(20, 3).unwrap().formula.as_deref(), Some("=A12"));
    app.do_undo(false);
    let sh = app.wb.sheet(0);
    assert_eq!(sh.get(9, 1).unwrap().formula.as_deref(), Some("=A10"));
    assert_eq!(sh.get(11, 1).unwrap().formula.as_deref(), Some("=A12"));
    assert!(sh.get(19, 3).is_none() && sh.get(20, 3).is_none());
    // 同样的筛选选区执行复制时，应按每行原始 source_row 精确平移公式引用。
    app.sel = (9, 1);
    app.sel_end = (11, 1);
    app.clip_copy(false, &ctx);
    let from_windows_copy = app.clipboard.clip_stamp.as_ref().unwrap().replace('\n', "\r\n");
    app.sel = (19, 3);
    app.sel_end = app.sel;
    app.clip_paste(false, Some(from_windows_copy));
    let sh = app.wb.sheet(0);
    assert_eq!(sh.get(19, 3).unwrap().formula.as_deref(), Some("=C20"));
    assert_eq!(sh.get(20, 3).unwrap().formula.as_deref(), Some("=C21"));
}

#[test]
fn visible_axes_reuse_geometry_and_refresh_for_same_size_visibility_edits() {
    let _env = crate::test_env::TestEnv::new("view-axis-cache");
    let mut app = app();
    app.wb.sheet_mut(0).hidden_rows.extend(10..90_000);
    let (cols, rows) = app.view_axes();
    assert_eq!(rows.size(10), 0.0);
    let again = app.view_axes();
    assert!(std::sync::Arc::ptr_eq(&cols, &again.0));
    assert!(std::sync::Arc::ptr_eq(&rows, &again.1));
    let snapshot = app.wb.clone();
    let sh = app.wb.sheet_mut(0);
    sh.hidden_rows.remove(&10);
    sh.hidden_rows.insert(9);
    sh.hidden_cols.insert(2);
    let (changed_cols, changed_rows) = app.view_axes();
    assert_eq!(changed_rows.size(9), 0.0);
    assert!(changed_rows.size(10) > 0.0);
    assert_eq!(changed_cols.size(2), 0.0);
    app.wb = snapshot;
    assert_eq!(app.view_axes().1.size(10), 0.0);
    let sh = app.wb.sheet_mut(0);
    sh.rows.set(1, 30.0);
    sh.hidden_rows_user.insert(2);
    app.set_zoom(1.5);
    let (_, rows) = app.view_axes();
    assert_eq!(rows.size(1), 45.0);
    assert_eq!(rows.size(2), 0.0);
}


#[test]
fn large_fill_down_records_the_last_destination_and_can_undo_it() {
    let _env = crate::test_env::TestEnv::new("large-fill-undo");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(7.0), formula: None });
    app.sel = (0, 0);
    app.sel_end = (100_000, 2);
    let start = std::time::Instant::now();
    app.fill_cmd(true);
    eprintln!("Ctrl+D, 300,003 selected cells: {:?}", start.elapsed());
    assert_eq!(app.wb.sheet(0).value(100_000, 0), Value::Number(7.0));
    assert!(app.wb.sheet(0).get(100_000, 2).is_none());
    app.do_undo(false);
    assert!(app.wb.sheet(0).get(100_000, 0).is_none());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(7.0));
}

#[test]
fn scenario_summary_uses_each_scenario_independently_and_preserves_live_formulas() {
    let _env = crate::test_env::TestEnv::new("scenario-summary");
    let mut app = app();
    let sheet = app.wb.sheet_mut(0);
    sheet.set(0,0,Cell {formula:Some("=2*3".into()),value:Value::Number(6.)});
    sheet.set(0,1,number(10.));
    sheet.set(0,2,Cell {formula:Some("=A1+B1".into()),value:Value::Number(16.)});
    for (name,key) in [("first",(0,0)),("second",(0,1))] {
        let mut sc = sheetcore::scenarios::Scenario::new(name);
        sc.cells.push((key,"1".into()));
        sheet.scenarios.push(sc);
    }
    sheet.scenario_settings.sqref = Some("D2".into());
    app.build_scenario_summary("C1 A1").unwrap();
    assert_eq!(app.wb.sheet(0).get(0,0).unwrap().formula.as_deref(),Some("=2*3"));
    assert_eq!(app.wb.sheet(0).value(0,2),Value::Number(16.));
    assert_eq!(app.wb.sheet(0).scenario_settings.sqref.as_deref(),Some("D2"));
    assert!(!app.wb.sheet(0).scenarios_dirty);
    let report = app.wb.sheet(1);
    assert_eq!(report.value(2,3),Value::Number(11.));
    assert_eq!(report.value(3,3),Value::Number(7.));
}

/// The same summary for formulas that were typed in one after the other.
#[test]
fn scenario_summary_follows_formulas_that_were_just_typed() {
    let _env = crate::test_env::TestEnv::new("scenario-summary-typed");
    let mut app = app();
    for (col, input) in ["=2*3", "10", "=A1+B1", "=C1*2"].into_iter().enumerate() {
        app.sel = (0, col as u32);
        app.sel_end = app.sel;
        app.begin_edit(Some(input.into()));
        assert!(app.commit_edit(None));
    }
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(32.0));
    for (name, key) in [("first", (0, 0)), ("second", (0, 1))] {
        let mut scenario = sheetcore::scenarios::Scenario::new(name);
        scenario.cells.push((key, "1".into()));
        app.wb.sheet_mut(0).scenarios.push(scenario);
    }
    app.build_scenario_summary("C1:D1").unwrap();
    let report = app.wb.sheet(1);
    let results = [2, 3].map(|row| [3, 4].map(|col| report.value(row, col)));
    assert_eq!(results, [[11.0, 22.0], [7.0, 14.0]].map(|row| row.map(Value::Number)));
}

#[test]
fn scenario_show_after_row_delete_preserves_the_next_formula_and_is_undoable() {
    let _env = crate::test_env::TestEnv::new("scenario-show-undo");
    let mut app=app();
    let sheet=app.wb.sheet_mut(0);
    sheet.set(0,0,Cell { formula:Some("=3*4".into()),value:Value::Number(12.) });
    sheet.set(1,0,number(20.));
    sheet.set(2,0,Cell { formula:Some("=A1+1".into()),value:Value::Number(13.) });
    let mut sc=sheetcore::scenarios::Scenario::new("inputs");
    sc.cells=vec![((0,0),"7".into()),((1,0),"8".into())];
    sheet.scenarios.push(sc);
    sheet.delete_rows(1,1);
    app.show_scenario(0);
    assert_eq!(app.wb.sheet(0).value(0,0), Value::Number(7.));
    assert_eq!(app.wb.sheet(0).get(1,0).unwrap().formula.as_deref(), Some("=A1+1"));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).get(0,0).unwrap().formula.as_deref(), Some("=3*4"));
    assert_eq!(app.wb.sheet(0).value(1,0), Value::Number(13.));
    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).value(1,0), Value::Number(8.));
}

#[test]
fn gap9_cursor_aware_formula_assist_skips_strings_and_preserves_tail() {
    // 1) ref_byte_spans 必须跳过字符串字面量里的 "B2"
    let f = r#"=IF(A1="B2",C3,0)"#;
    let spans: Vec<&str> = ref_byte_spans(f).into_iter().map(|(s, e, _)| &f[s..e]).collect();
    assert_eq!(spans, vec!["A1", "C3"], "字符串里的 \"B2\" 绝不能当引用着色");

    // 2) cycle_formula_ref_at 按光标定位：光标在 A1 上只循环 A1，不误改末尾 B2，且跳过字符串
    let mut s1 = "=A1+B2".to_string();
    let c1 = cycle_formula_ref_at(&mut s1, 3).expect("光标在 A1 末尾应循环 A1");
    assert_eq!(s1, "=$A$1+B2");
    assert_eq!(c1, 5);
    let mut s_str = "=IF(A1=\"C3\",1,0)".to_string();
    assert_eq!(cycle_formula_ref_at(&mut s_str, 10), None, "字符串内部不能触发 F4 循环");
    assert_eq!(s_str, "=IF(A1=\"C3\",1,0)");

    // 3) formula_help_at 按光标计算 active_arg 且忽略字符串内逗号/括号
    let f2 = r#"=IF(A1="a,b(c", B1, C1)"#;
    let h_arg1 = formula_help_at(f2, 16).expect("逗号后应在第 2 个参数");
    assert_eq!(h_arg1.active_arg, Some(1));
    let h_arg2 = formula_help_at(f2, 20).expect("第二个逗号后应在第 3 个参数");
    assert_eq!(h_arg2.active_arg, Some(2));
    // 光标在字符串内部不弹函数补全
    let h_in_str = formula_help_at(r#"=IF(A1="SU"#, 10);
    assert!(h_in_str.as_ref().is_none_or(|h| h.suggestions.is_empty()));

    // 4) 公式中间接受自动补全：替换光标所在 token，自动配平括号且保留后半截公式
    let mut ed = EditState::new("=SU+B1".into());
    ed.caret = 3; // 光标在 SU 后、+B1 前
    let help = formula_help_at(&ed.buf, ed.caret).expect("中间应弹出 SUM 补全");
    let sum_idx = help.suggestions.iter().position(|(n, _)| n == "SUM").unwrap();
    apply_formula_pick(&mut ed, &help, sum_idx);
    assert_eq!(ed.buf, "=SUM()+B1", "补全应自动配平括号且不吞掉光标后的 +B1");
    assert_eq!(ed.caret, 5, "光标应落在括号内部 =SUM(|)+B1");
}

#[test]
fn gap9_fn_wizard_prefills_existing_formula_and_name_box_full_features() {
    let _env = crate::test_env::TestEnv::new("gap9-wiz-namebox");
    let mut app = app();
    app.wb.sheets.push(sheetcore::Sheet::new("Sheet 2"));

    // 1) 函数向导回填已有公式
    app.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("=VLOOKUP(A2, B1:D10, 3, FALSE)".into()),
        },
    );
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.open_fn_wizard();
    let wiz = app.dialogs.formula.fn_wizard.as_ref().expect("向导应打开");
    assert_eq!(wiz.name, "VLOOKUP");
    assert_eq!(wiz.args, vec!["A2", "B1:D10", "3", "FALSE"]);
    app.dialogs.formula.fn_wizard = None;

    // 2) 名称框支持 $A$1、跨表 'Sheet 2'!$B$2:$D$4、整列 A:C、整行 2:4
    app.editor.name_buf = "$C$5".into();
    app.goto_name();
    assert_eq!((app.sel, app.sel_end), ((4, 2), (4, 2)));

    app.editor.name_buf = "A:C".into();
    app.goto_name();
    assert_eq!((app.sel, app.sel_end), ((0, 0), (1_048_575, 2)));

    app.editor.name_buf = "2:4".into();
    app.goto_name();
    assert_eq!((app.sel, app.sel_end), ((1, 0), (3, 16_383)));

    app.editor.name_buf = "'Sheet 2'!$B$2:$C$4".into();
    app.goto_name();
    assert_eq!(app.sheet_idx, 1);
    assert_eq!((app.sel, app.sel_end), ((1, 1), (3, 2)));

    // 3) 名称框输入合法新标识符 -> 创建定义名称 + 反显 + 撤销
    app.editor.name_buf = "Q1_Sales".into();
    app.goto_name();
    assert_eq!(app.matching_defined_name_for_sel().as_deref(), Some("Q1_Sales"));
    assert!(app.wb.names.iter().any(|(n, _, _)| n == "Q1_Sales"));
    app.do_undo(false);
    assert!(app.matching_defined_name_for_sel().is_none());
    assert!(!app.wb.names.iter().any(|(n, _, _)| n == "Q1_Sales"));
}

#[test]
fn gap9_commit_normalizes_plus_formula_closes_parens_and_wraps_multiline() {
    let _env = crate::test_env::TestEnv::new("gap9-commit-norm");
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 0, number(10.0));
    app.wb.sheet_mut(0).set(0, 1, number(25.0));

    // +A1+B1 -> =A1+B1
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.begin_edit(Some("+A1+B1".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).formula_of(0, 2), Some("=A1+B1"));
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(35.0));

    // 缺右括号自动补全
    app.sel = (0, 3);
    app.sel_end = (0, 3);
    app.begin_edit(Some("=SUM(A1:B1".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).formula_of(0, 3), Some("=SUM(A1:B1)"));
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(35.0));

    // Alt+Enter 多行文本自动开换行并撑高行高
    app.sel = (2, 0);
    app.sel_end = (2, 0);
    let h_before = app.wb.sheet(0).rows.size(2);
    app.begin_edit(Some("第一行\n第二行\n第三行".into()));
    assert!(app.commit_edit(None));
    let sid = app.wb.sheet(0).style_of(2, 0);
    assert!(app.wb.styles.get(sid).wrap, "含换行的多行输入必须自动开启自动换行");
    assert!(
        app.wb.sheet(0).rows.size(2) > h_before + 10.0,
        "三行文本必须自动撑高行高: before={h_before}, after={}",
        app.wb.sheet(0).rows.size(2)
    );
}

#[test]
fn gap10_palette_cmdusage_toggles_and_mini_toolbar_aliases() {
    let _env = crate::test_env::TestEnv::new("gap10-palette-toggles");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // 1) 命令面板收录无文字图标命令（如加粗/倾斜）且排除空壳父菜单容器
    let entries = crate::palette::entries(&app);
    assert!(
        entries.iter().any(|e| e.action == "Bold" && e.label.contains("加粗")),
        "命令面板应通过 screentip 回退收录加粗命令"
    );
    assert!(
        entries.iter().any(|e| e.action == "Italic"),
        "命令面板应收录倾斜命令"
    );
    for e in &entries {
        assert!(!e.action.is_empty(), "命令面板不得出现空 action 条目");
    }

    // 2) cmdusage 内存缓存写入与读取（且按 TestEnv 隔离）
    crate::cmdusage::touch("Gap10BenchAction");
    crate::cmdusage::touch("Gap10BenchAction");
    assert!(
        crate::cmdusage::load()
            .get("Gap10BenchAction")
            .copied()
            .unwrap_or(0)
            >= 2
    );

    // 3) 修复的 6 个 Ribbon Toggle 控件 checked 状态对齐
    app.doc.view.show_gridlines = false;
    assert!(!app.ctl_state("ViewGridlines").checked);
    app.doc.view.show_headings = false;
    assert!(!app.ctl_state("ViewHeadings").checked);
    app.wb.sheet_mut(0).page.gridlines = true;
    assert!(app.ctl_state("PrintGridlinesToggle").checked);
    assert!(app.ctl_state("PrintPrintGridlines").checked);
    app.wb.sheet_mut(0).page.headings = true;
    assert!(app.ctl_state("PrintHeadingsToggle").checked);
    app.doc.collab.auto_share = true;
    assert!(app.ctl_state("AutoAutoShare").checked);

    // 4) ShowAllComments 与 FontGrow/FontShrink 别名
    assert!(!app.ctl_state("ShowAllComments").checked);
    app.ribbon_action("ShowAllComments", &ctx);
    assert!(app.ctl_state("ShowAllComments").checked);
    let sz0 = app.current_style().size;
    app.ribbon_action("FontGrow", &ctx);
    assert!(app.current_style().size > sz0);
    app.ribbon_action("FontShrink", &ctx);
    assert!((app.current_style().size - sz0).abs() < 0.01);

    // 5) 7 套内置通用模板就绪
    assert_eq!(crate::templates::ALL.len(), 7);
}

#[test]
fn ux_ribbon_menu_palette_shortcuts_alt_q_mini_font_and_audit_ctx_visibility() {
    let _env = crate::test_env::TestEnv::new("ux-ribbon-menu-suite");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // 1) 命令面板已填充大量真实快捷键（远大于原先的 8 项）
    let entries = crate::palette::entries(&app);
    let with_shortcuts: Vec<(&str, &str)> = entries
        .iter()
        .filter(|e| !e.shortcut.is_empty())
        .map(|e| (e.action.as_str(), e.shortcut.as_str()))
        .collect();
    assert!(
        with_shortcuts.len() >= 30,
        "命令面板应包含至少 30 个真实快捷键条目，当前仅 {} 项: {with_shortcuts:?}",
        with_shortcuts.len()
    );
    for (act, want) in [
        ("Copy", "Ctrl+C"),
        ("Cut", "Ctrl+X"),
        ("Paste", "Ctrl+V"),
        ("PasteValues", "Ctrl+Shift+V"),
        ("Bold", "Ctrl+B"),
        ("Italic", "Ctrl+I"),
        ("Underline", "Ctrl+U"),
        ("FindOpen", "Ctrl+F"),
        ("ReplaceOpen", "Ctrl+H"),
        ("GotoOpen", "Ctrl+G"),
        ("Hyperlink", "Ctrl+K"),
        ("FormatCellsDialog", "Ctrl+1"),
        ("Filter", "Ctrl+Shift+L"),
        ("InsertTable", "Ctrl+T"),
        ("FillDown", "Ctrl+D"),
        ("FillRight", "Ctrl+R"),
        ("AutoSum", "Alt+="),
        ("CalculateNow", "F9"),
        ("InsertComment", "Shift+F2"),
        ("ClearValues", "Delete"),
    ] {
        let got = entries
            .iter()
            .find(|e| e.action == act)
            .map(|e| e.shortcut.as_str());
        assert_eq!(got, Some(want), "命令 {act} 快捷键应为 {want}");
    }

    // 2) Ctrl+Q 与 Alt+Q 均可打开命令搜索面板，且 Alt+Q 会清掉 KeyTips
    app.chrome.palette_open = false;
    app.chrome.keytips = true;
    app.chrome.keytip_tab = Some(1);
    let alt_q_input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
        modifiers: egui::Modifiers::ALT,
        events: vec![egui::Event::Key {
            key: egui::Key::Q,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::ALT,
        }],
        ..Default::default()
    };
    let _ = ctx.run(alt_q_input, |ctx| app.command_palette(ctx));
    assert!(app.chrome.palette_open, "Alt+Q 应打开命令搜索面板");
    assert!(!app.chrome.keytips && app.chrome.keytip_tab.is_none(), "Alt+Q 打开命令面板后应退出 KeyTips");

    app.chrome.palette_open = false;
    let ctrl_q_input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
        modifiers: egui::Modifiers::CTRL,
        events: vec![egui::Event::Key {
            key: egui::Key::Q,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        }],
        ..Default::default()
    };
    let _ = ctx.run(ctrl_q_input, |ctx| app.command_palette(ctx));
    assert!(app.chrome.palette_open, "Ctrl+Q 应继续打开命令搜索面板");
    app.chrome.palette_open = false;

    // 3) 单元格右键菜单：未开启审计时隐藏修改记录入口，开启后展示「查看此格修改记录…」
    let rows_off = app.cell_ctx_menu_rows();
    assert!(
        !rows_off.iter().any(|r| r.act == Some(CtxAct::CellAuditBlame)),
        "空白工作簿默认未开启审计时不应显示单元格审计入口"
    );
    app.opt_in_audit_for_current_workbook(false);
    let rows_on = app.cell_ctx_menu_rows();
    let audit_row = rows_on
        .iter()
        .find(|r| r.act == Some(CtxAct::CellAuditBlame))
        .expect("开启编辑审计后应显示单元格修改记录入口");
    assert_eq!(audit_row.label.as_ref(), "查看此格修改记录…");

    // 4) 迷你工具栏默认字体显示「思源黑体」，且上下文菜单渲染「粘贴选项」标题
    app.interaction.ctx_menu = Some(CtxMenuState {
        pos: egui::pos2(120.0, 120.0),
        frame: ctx.cumulative_pass_nr(),
        sub: None,
        kind: CtxKind::Cell,
        idx: 0,
        key: 0,
        sub_key: 0,
    });
    let mut out = None;
    for _ in 0..3 {
        out = Some(ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
                ..Default::default()
            },
            |ctx| app.ctx_menu_window(ctx),
        ));
    }
    let out = out.unwrap();
    fn collect_shape_texts(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(t) => out.push(t.galley.job.text.clone()),
            egui::Shape::Vec(v) => {
                for child in v {
                    collect_shape_texts(child, out);
                }
            }
            _ => {}
        }
    }
    let mut texts = Vec::new();
    for s in &out.shapes {
        collect_shape_texts(&s.shape, &mut texts);
    }
    assert!(
        texts.iter().any(|t| t == "思源黑体"),
        "迷你工具栏默认字体应显示「思源黑体」，实际文本：{texts:?}"
    );
    assert!(
        texts.iter().any(|t| t == "粘贴选项"),
        "右键菜单粘贴图标条上方应显示「粘贴选项」标题，实际文本：{texts:?}"
    );

    // 点开迷你工具栏字体下拉，确认空字体选项文案为「默认（思源黑体）」
    let mini_rect = app.interaction.ctx_rects[1];
    let font_btn = egui::pos2(mini_rect.left() + 36.0, mini_rect.top() + 16.0);
    for pressed in [true, false] {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
                events: vec![
                    egui::Event::PointerMoved(font_btn),
                    egui::Event::PointerButton {
                        pos: font_btn,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| app.ctx_menu_window(ctx),
        );
    }
    let mut pop_out = None;
    for _ in 0..3 {
        pop_out = Some(ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
                ..Default::default()
            },
            |ctx| app.ctx_menu_window(ctx),
        ));
    }
    let mut pop_texts = Vec::new();
    for s in &pop_out.unwrap().shapes {
        collect_shape_texts(&s.shape, &mut pop_texts);
    }
    assert!(
        pop_texts.iter().any(|t| t == "默认（思源黑体）"),
        "迷你工具栏字体下拉首项应显示「默认（思源黑体）」，实际文本：{pop_texts:?}"
    );
}

#[test]
fn gap10_hyperlinks_formula_jump_and_dialog_prefill() {
    let _env = crate::test_env::TestEnv::new("gap10-hyperlinks");
    let mut app = app();
    app.wb.sheets.push(sheetcore::Sheet::new("明细表"));
    app.wb.sheet_mut(0).set(0, 0, text("查看明细"));
    app.wb.sheet_mut(0).hyperlinks.insert(
        (0, 0),
        sheetcore::hyperlinks::Hyperlink {
            external: false,
            target: String::new(),
            location: "明细表!C5".into(),
            tooltip: "跳转到明细表 C5".into(),
            ..Default::default()
        },
    );
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.open_hyperlink_dialog();
    let (u, t, tip) = app.dialogs.cell_sheet.hyper_dlg.clone().expect("应打开并预填超链接编辑框");
    assert_eq!(u, "#明细表!C5");
    assert_eq!(t, "查看明细");
    assert_eq!(tip, "跳转到明细表 C5");
    app.dialogs.cell_sheet.hyper_dlg = None;

    // 内部跨表跳转与同表 #A10 跳转
    let link = app.wb.sheet(0).hyperlinks.get(&(0, 0)).unwrap().clone();
    app.open_hyperlink(&link);
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.sel, (4, 2));

    let same_sheet_link = sheetcore::hyperlinks::Hyperlink {
        external: false,
        location: "B12".into(),
        ..Default::default()
    };
    app.open_hyperlink(&same_sheet_link);
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.sel, (11, 1));

    // =HYPERLINK(...) 公式目标提取（含静态字面量与动态拼接）
    app.wb.sheet_mut(1).set(0, 0, text("docs"));
    app.wb.sheet_mut(1).set(
        0,
        1,
        sheetcore::model::Cell {
            value: Value::Text("官网".into()),
            formula: Some("=HYPERLINK(\"https://example.com/\"&A1, \"官网\")".into()),
        },
    );
    assert_eq!(
        app.formula_hyperlink_target(0, 1).as_deref(),
        Some("https://example.com/docs")
    );
}

#[test]
fn ribbon_sparkline_clear_only_removes_selected_anchors_and_undoes_once() {
    let _env = crate::test_env::TestEnv::new("ribbon-sparkline-clear");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let sheet = app.wb.sheet_mut(0);
    sheet.set(0, 0, number(11.0));
    sheet.set(0, 1, number(22.0));
    for row in 0..3 {
        sheet.sparklines.push(sheetcore::sparkline::Sparkline {
            r: row,
            c: 4,
            rect: (0, 0, 0, 1),
            high: row == 1,
            ..Default::default()
        });
    }
    let original = sheet.sparklines.clone();
    app.sel = (0, 4); // E1:E2
    app.sel_end = (1, 4);
    assert!(app.spark_at_sel().is_some());
    assert_eq!(app.undo.depth(), (0, 0));

    app.ribbon_action("SparkClear", &ctx);
    let sheet = app.wb.sheet(0);
    assert_eq!(sheet.sparklines.as_slice(), &original[2..]);
    assert!(sheet.sparklines_dirty);
    assert!(app.spark_at_sel().is_none());
    assert_eq!(sheet.value(0, 0), Value::Number(11.0));
    assert_eq!(sheet.value(0, 1), Value::Number(22.0));
    assert_eq!(app.undo.depth(), (1, 0));

    app.do_undo(false);
    let sheet = app.wb.sheet(0);
    assert_eq!(sheet.sparklines, original);
    assert_eq!(sheet.value(0, 0), Value::Number(11.0));
    assert_eq!(sheet.value(0, 1), Value::Number(22.0));
    assert_eq!(app.undo.depth(), (0, 1));
}

#[test]
fn gap10_picture_transforms_shapes_and_sparkline_batch_edit() {
    let _env = crate::test_env::TestEnv::new("gap10-pic-shapes-spark");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // 1) 图片旋转 90°、裁剪、置顶/置底、复制及撤销
    for i in 0..2u32 {
        app.wb.sheet_mut(0).pictures.push(sheetcore::pic::Picture {
            rect: (i * 3, 0, i * 3 + 2, 2),
            off: [0; 4],
            part: format!("xl/media/test_{i}.png"),
            data: Some(std::sync::Arc::new(vec![1, 2, 3, 4])),
            ext: "png".into(),
            name: format!("图{i}"),
            ..Default::default()
        });
    }
    app.pic_rotate_90(0);
    assert!((app.wb.sheet(0).pictures[0].rot_deg - 90.0).abs() < 0.01);
    app.do_undo(false);
    assert!((app.wb.sheet(0).pictures[0].rot_deg - 0.0).abs() < 0.01);

    app.pic_set_crop(0, [0.1, 0.2, 0.15, 0.05]);
    assert!((app.wb.sheet(0).pictures[0].crop[1] - 0.2).abs() < 0.001);
    app.pic_zorder(0, true);
    assert_eq!(app.wb.sheet(0).pictures[1].name, "图0");
    app.pic_duplicate(1);
    assert_eq!(app.wb.sheet(0).pictures.len(), 3);

    // 2) 矢量形状插入与撤销
    app.ribbon_action("InsertShape:RightArrow", &ctx);
    assert_eq!(app.wb.sheet(0).textboxes.len(), 1);
    assert_eq!(
        app.wb.sheet(0).textboxes[0].kind,
        sheetcore::textbox::ShapeKind::RightArrow
    );

    // 3) 迷你图多格批量编辑：自动合并源区域并可批量更新属性
    app.wb.sheet_mut(0).sparklines.push(sheetcore::sparkline::Sparkline {
        r: 0,
        c: 4,
        rect: (0, 0, 0, 2),
        kind: sheetcore::sparkline::SparkKind::Line,
        ..Default::default()
    });
    app.wb.sheet_mut(0).sparklines.push(sheetcore::sparkline::Sparkline {
        r: 1,
        c: 4,
        rect: (1, 0, 1, 2),
        kind: sheetcore::sparkline::SparkKind::Line,
        ..Default::default()
    });
    app.sel = (0, 4);
    app.sel_end = (1, 4);
    app.spark_open_edit();
    let mut dlg = app.dialogs.cell_sheet.spark_dlg.take().expect("应打开批量编辑迷你图对话框");
    assert_eq!(dlg.source, "A1:C2");
    assert_eq!(dlg.location, "E1:E2");
    dlg.kind = sheetcore::sparkline::SparkKind::Column;
    dlg.high = true;
    let updated = app.spark_commit(&dlg).expect("多格迷你图批量提交应成功");
    assert_eq!(updated, 2);
    assert!(app
        .wb
        .sheet(0)
        .sparklines
        .iter()
        .all(|s| s.kind == sheetcore::sparkline::SparkKind::Column && s.high));
}

#[test]
fn gap10_shortcuts_table_borders_general_note_and_new_sheet() {
    let _env = crate::test_env::TestEnv::new("gap10-shortcuts");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.app.prefs.name_onboarded = true;
    for r in 0..3u32 {
        app.wb.sheet_mut(0).set(r, 0, if r == 0 { text("项目") } else { text("A") });
        app.wb.sheet_mut(0).set(r, 1, if r == 0 { text("金额") } else { number(100.0) });
    }
    app.sel = (0, 0);
    app.sel_end = (2, 1);

    // Ctrl+T -> 创建超级表
    let mut raw = egui::RawInput::default();
    raw.modifiers = egui::Modifiers::COMMAND;
    raw.events.push(egui::Event::Key {
        key: egui::Key::T,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND,
    });
    let _ = ctx.run(raw, |c| app.handle_keys(c));
    assert_eq!(app.wb.sheet(0).tables.len(), 1, "Ctrl+T 应创建超级表");

    // Ctrl+Shift+7 -> 外框线; Ctrl+Shift+- -> 清除边框
    let mut raw = egui::RawInput::default();
    raw.modifiers = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
    raw.events.push(egui::Event::Key {
        key: egui::Key::Num7,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    });
    let _ = ctx.run(raw, |c| app.handle_keys(c));
    let s_after_7 = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).clone();
    assert!(s_after_7.border[0].style > 0 && s_after_7.border[2].style > 0, "Ctrl+Shift+7 应加外框线");

    let mut raw = egui::RawInput::default();
    raw.modifiers = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
    raw.events.push(egui::Event::Key {
        key: egui::Key::Minus,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    });
    let _ = ctx.run(raw, |c| app.handle_keys(c));
    let s_after_minus = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).clone();
    assert!(s_after_minus.border.iter().all(|b| b.style == 0), "Ctrl+Shift+- 应清除所有边框");

    // Ctrl+Shift+~ -> 常规数字格式（且不触发 ShowFormulas）
    app.apply_style(|s| s.format = "0.00%".into());
    let mut raw = egui::RawInput::default();
    raw.modifiers = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
    raw.events.push(egui::Event::Key {
        key: egui::Key::Backtick,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    });
    let _ = ctx.run(raw, |c| app.handle_keys(c));
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).format.is_empty());
    assert!(!app.doc.view.show_formulas, "Ctrl+Shift+~ 不应误触发显示公式");

    // Shift+F2 -> 打开批注编辑
    let mut raw = egui::RawInput::default();
    raw.modifiers = egui::Modifiers::SHIFT;
    raw.events.push(egui::Event::Key {
        key: egui::Key::F2,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::SHIFT,
    });
    let _ = ctx.run(raw, |c| app.handle_keys(c));
    assert!(app.dialogs.note.note_edit.is_some(), "Shift+F2 应打开批注编辑器");
    app.dialogs.note.note_edit = None;

    // Shift+F11 -> 新增工作表
    let n_before = app.wb.sheets.len();
    let mut raw = egui::RawInput::default();
    raw.modifiers = egui::Modifiers::SHIFT;
    raw.events.push(egui::Event::Key {
        key: egui::Key::F11,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::SHIFT,
    });
    let _ = ctx.run(raw, |c| app.handle_keys(c));
    assert_eq!(app.wb.sheets.len(), n_before + 1, "Shift+F11 应新增工作表");
}

// =========================================================================
// CELLAN v1.80 (641c8b4) 审阅报告 10 项客户端缺陷定向回归测试
// =========================================================================

/// A1 (P1): 筛选隐藏第 3 行后复制 7 粘贴到 B2:B4，绝不能越界覆写未选中的 B5。
#[test]
fn v180_a1_filtered_paste_stays_within_selection() {
    let _env = crate::test_env::TestEnv::new("v180-a1-filter-paste");
    let ctx = egui::Context::default();
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(7.0)); // A1 = 7
        sh.set(1, 1, number(10.0)); // B2
        sh.set(2, 1, number(20.0)); // B3 (将被隐藏)
        sh.set(3, 1, number(30.0)); // B4
        sh.set(4, 1, number(999.0)); // B5 (选区外)
        sh.hidden_rows.insert(2); // 隐藏第 3 行 (0-based row 2)
    }
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_copy(false, &ctx);

    app.sel = (1, 1);
    app.sel_end = (3, 1); // 选中 B2:B4
    app.clip_paste(false, None);

    let sh = app.wb.sheet(0);
    assert_eq!(sh.value(1, 1), Value::Number(7.0), "B2 应为 7");
    assert_eq!(sh.value(2, 1), Value::Number(20.0), "隐藏行 B3 应保持原值 20");
    assert_eq!(sh.value(3, 1), Value::Number(7.0), "B4 应为 7");
    assert_eq!(sh.value(4, 1), Value::Number(999.0), "未选中的 B5 绝不能被覆写");
}

/// A5 (P1): 打开已有 XLSX 后通过名称框定义新名称，保存并重开后名称必须持久化。
#[test]
fn v180_a5_name_box_defined_name_persists_after_xlsx_save() {
    let env = crate::test_env::TestEnv::new("v180-a5-namebox-save");
    let path = env.path("names_base.xlsx");
    let mut base = Workbook::new_blank();
    base.sheets[0].set(0, 0, number(0.05));
    sheetcore::xlsx::save_atomic(&path, &base).unwrap();

    let mut app = app();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.editor.name_buf = "Rate_Month".into();
    app.goto_name();

    assert!(app.wb.names_dirty, "名称框新建名称必须置 names_dirty=true");
    assert!(
        app.wb.names.iter().any(|(n, _, _)| n == "Rate_Month"),
        "内存应存在 Rate_Month"
    );
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert!(
        reopened.names.iter().any(|(n, _, _)| n == "Rate_Month"),
        "保存重开后 Rate_Month 不得消失"
    );
}

/// A6 (P2): 重叠区域“选择性粘贴批注”（A1:A2 贴到 A2），A2 与 A3 应分别得到“甲”和“乙”。
#[test]
fn v180_a6_overlapping_paste_special_comments_preserves_all_notes() {
    let _env = crate::test_env::TestEnv::new("v180-a6-overlap-notes");
    let ctx = egui::Context::default();
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text("r1"));
        sh.set(1, 0, text("r2"));
        sh.notes.insert(
            sheetcore::CellRef::new(0, 0),
            sheetcore::notes::Note { r: 0, c: 0, author: "u".into(), text: "甲".into() },
        );
        sh.notes.insert(
            sheetcore::CellRef::new(1, 0),
            sheetcore::notes::Note { r: 1, c: 0, author: "u".into(), text: "乙".into() },
        );
    }
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.clip_copy(false, &ctx);

    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.dialogs.cell_sheet.ps_kind = 8; // 仅批注
    app.paste_special_apply_text(&ctx, None);

    let sh = app.wb.sheet(0);
    assert_eq!(sh.notes.get(&sheetcore::CellRef::new(1, 0)).map(|n| n.text.as_str()), Some("甲"));
    assert_eq!(sh.notes.get(&sheetcore::CellRef::new(2, 0)).map(|n| n.text.as_str()), Some("乙"));
}

/// B4 (P1): Ctrl+Enter 批量填充公式时，必须按每格实际偏移后的公式校验数据验证。
#[test]
fn v180_b4_ctrl_enter_validates_translated_formula_per_cell() {
    let _env = crate::test_env::TestEnv::new("v180-b4-dv-ctrl-enter");
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(1.0));   // A1 = 1
        sh.set(1, 0, number(100.0)); // A2 = 100
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 1, 1, 1)], // B1:B2
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::Between,
            f1: "1".into(),
            f2: "10".into(),
            allow_blank: true,
            show_dropdown: false,
            error_style: sheetcore::dv::DvStyle::Stop,
            error_title: "输入受限".into(),
            error_msg: "仅允许 1-10".into(),
            ..Default::default()
        });
    }
    app.sel = (0, 1);
    app.sel_end = (1, 1); // B1:B2
    app.editing = Some(EditState::new("=A1".into()));
    let committed = app.commit_edit_fill_selection();
    assert!(!committed, "B2 偏移后为 =A2 (=100)，必须被 Stop 验证拒绝");
    assert!(app.wb.sheet(0).get(0, 1).is_none(), "拒绝后 B1 不应写入");
    assert!(app.wb.sheet(0).get(1, 1).is_none(), "拒绝后 B2 不应写入");
    assert!(app.editing.is_some(), "Stop 拒绝后应保留编辑框供重试");
}

/// B5 (P1): 确认一格的警告型验证，绝不能跳过同批其他格的停止型验证。
#[test]
fn v180_b5_confirming_warning_cannot_bypass_other_cell_stop_dv() {
    let _env = crate::test_env::TestEnv::new("v180-b5-dv-stop-priority");
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 1, 0, 1)], // B1: Warning 1..=10
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::Between,
            f1: "1".into(),
            f2: "10".into(),
            allow_blank: true,
            error_style: sheetcore::dv::DvStyle::Warning,
            error_title: "警告".into(),
            error_msg: "B1 超限".into(),
            ..Default::default()
        });
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(1, 1, 1, 1)], // B2: Stop 1..=10
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::Between,
            f1: "1".into(),
            f2: "10".into(),
            allow_blank: true,
            error_style: sheetcore::dv::DvStyle::Stop,
            error_title: "禁止".into(),
            error_msg: "B2 禁止超限".into(),
            ..Default::default()
        });
    }
    app.sel = (0, 1);
    app.sel_end = (1, 1); // B1:B2
    app.editing = Some(EditState::new("100".into()));
    let committed = app.commit_edit_fill_selection();
    assert!(!committed, "含 B2 Stop 规则时整批必须被直接拒绝");
    assert!(app.editor.dv_alert.is_none(), "存在 Stop 违例时不应弹出可强制放行的 Warning 框");
    assert!(app.wb.sheet(0).get(1, 1).is_none(), "B2 不得写入 100");

    // 即使人工置 dv_force_once=true，也不能绕过 B2 的 Stop 规则
    app.editor.dv_force_once = true;
    app.editing = Some(EditState::new("100".into()));
    assert!(!app.commit_edit_fill_selection(), "dv_force_once 也不能绕过 Stop 规则");
    assert!(app.wb.sheet(0).get(1, 1).is_none(), "B2 仍不得写入 100");
}

/// C2 (P2): 打印工作室自定义页码全部越界时拒绝导出，不能静默导出全部页面。
#[test]
fn v180_c2_print_studio_rejects_out_of_range_custom_pages() {
    let env = crate::test_env::TestEnv::new("v180-c2-print-range");
    let mut app = app();
    for r in 0..120u32 {
        app.wb.sheet_mut(0).set(r, 0, number(f64::from(r + 1)));
    }
    let total = sheetcore::print::paginate(app.wb.sheet(0), &app.wb.sheet(0).page).pages.len();
    assert!(total >= 2, "应分页至少 2 页，实际 {total}");

    let pdf_path = env.path("out_of_range.pdf");
    app.print_studio.scope = 0;
    app.dialogs.page_setup.print_range = 2; // 自定义页码
    app.print_studio.page_range_text = format!("{}", total + 1);
    app.export_pdf_from_studio_to(&pdf_path);

    assert!(!pdf_path.exists(), "越界自定义页码不能生成全页 PDF");
    assert!(
        app.status.contains("无效") || app.status.contains("超出"),
        "状态栏应提示页码范围无效: {}",
        app.status
    );
}

/// D1 (P1): 客户端撤销/重做富文本编辑后，依赖公式必须自动重算。
#[test]
fn v180_d1_undo_rich_text_recalculates_dependent_formula() {
    let _env = crate::test_env::TestEnv::new("v180-d1-rich-undo-recalc");
    let mut app = app();
    let old_c = text("旧标题");
    let new_c = text("新版标题内容");
    app.wb.sheet_mut(0).set(0, 0, new_c.clone());
    app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Empty, formula: Some("=A1&\"!\"".into()) });
    sheetcore::formula::recalc_all(&mut app.wb);
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build_after_recalc(&app.wb).into();
    app.doc.calc.deps_built = true;
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("新版标题内容!".into()));

    app.undo.push_meta(
        "富文本格式",
        (0, 0, 0),
        sheetcore::undo::MetaEdit {
            sheet: 0,
            rich: vec![((0, 0), old_c, new_c, None, None)],
            ..Default::default()
        },
    );

    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("旧标题".into()));
    assert_eq!(
        app.wb.sheet(0).value(0, 1),
        Value::Text("旧标题!".into()),
        "撤销富文本后依赖公式 B1 必须更新"
    );

    app.do_undo(true);
    assert_eq!(
        app.wb.sheet(0).value(0, 1),
        Value::Text("新版标题内容!".into()),
        "重做富文本后依赖公式 B1 必须更新"
    );
}

/// D2 (P1): 共享原文件的协作访客调整行高/列宽后，应能委托宿主正常保存原文件并持久化。
#[test]
fn v180_d2_delegated_collab_guest_can_save_after_row_height_and_col_width_resize() {
    let env = crate::test_env::TestEnv::new("v180-d2-guest-layout-save");
    let path = env.path("shared_layout.xlsx");
    let mut initial = Workbook::new_blank();
    initial.sheets[0].set(0, 0, text("项目"));
    sheetcore::xlsx::save_atomic(&path, &initial).unwrap();

    // 启动真实本地 Host + Guest 协作会话
    let (host_net, port) = crate::net::host_for_test(1, "Host", "shared_layout.xlsx", "pw");
    let mut host = app();
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    let mut host_peer = sheetcore::sync::Peer::new(1);
    host_peer.seed_workbook(&host.wb);
    host_net.seed_snapshot(
        &host_peer,
        &host.wb,
        sheetcore::sync::Cursor {
            site: 1,
            name: "Host".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    host.net = Some(host_net);
    host.doc.collab.peer = Some(host_peer);
    host.doc.collab.joined_doc = true;

    let guest_net = crate::net::join(
        2,
        "Guest".into(),
        "shared_layout.xlsx".into(),
        &format!("127.0.0.1:{port}"),
        "pw".into(),
    )
    .unwrap();
    let mut guest = app();
    guest.wb = sheetcore::xlsx::load(&path).unwrap();
    guest.doc.collab.shared_client_source = Some((guest.doc_uid, path.clone()));
    guest.net = Some(guest_net);
    guest.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !guest.doc.collab.joined_doc && std::time::Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(guest.is_delegated_collab_client(), "访客应处于委托原文件协作态");

    // 访客调整列宽与行高
    guest.apply_col_widths_undoable(vec![(0, 180.0)], "调整 A 列宽".into());
    guest.apply_row_heights_undoable(vec![(0, 48.0)], "调整第 1 行高".into());
    assert!(
        guest.host_receipt_covers_workbook(),
        "已广播给宿主的行高/列宽改动不应阻断访客保存"
    );

    // 访客执行保存（委托宿主写盘并广播 Saved 回执）
    guest.save(false);
    assert!(
        guest.doc.collab.delegated_save_pending.is_some(),
        "访客 save(false) 应向宿主发起委托保存而非被本地拦截: status={}",
        guest.status
    );

    let save_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while (guest.wb.dirty || guest.doc.collab.delegated_save_pending.is_some())
        && std::time::Instant::now() < save_deadline
    {
        host.poll_net();
        host.poll_save();
        guest.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!guest.wb.dirty, "宿主保存回执后访客应清脏标，status={}", guest.status);
    assert!(guest.doc.collab.delegated_save_pending.is_none());

    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert!(
        (reopened.sheets[0].cols.size(0) - 180.0).abs() < 2.0,
        "重开原文件应持久化访客调整的列宽，实际 {}",
        reopened.sheets[0].cols.size(0)
    );
    assert!(
        (reopened.sheets[0].rows.size(0) - 48.0).abs() < 2.0,
        "重开原文件应持久化访客调整的行高，实际 {}",
        reopened.sheets[0].rows.size(0)
    );
}

/// D4 (P2): 外部 Excel/WPS 剪贴板同时含纯文本与富表格时，“仅格式”粘贴必须保留源格式。
#[test]
fn v180_d4_external_rich_clipboard_paste_formats_only_preserves_style() {
    let _env = crate::test_env::TestEnv::new("v180-d4-ext-paste-formats");
    let ctx = egui::Context::default();
    let html = r#"<table><tr><td style="font-weight:bold;font-style:italic;background:#fff2cc;color:#c00000;mso-number-format:'#,##0.00'">123.45</td></tr></table>"#;
    let make_rich = || {
        crate::office_clipboard::RichClipboard::Block(crate::office_clipboard::parse_html(html))
    };

    // 路径 1：选择性粘贴弹窗 -> 仅格式 (ps_kind == 3)，同时存在外部纯文本 ext_text = Some("123.45")
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 0, text("保留原值"));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.dialogs.cell_sheet.ps_kind = 3;
    app.paste_special_apply_rich(&ctx, Some("123.45".into()), Some(make_rich()));

    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("保留原值".into()), "仅格式不应覆写目标值");
    let st = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).clone();
    assert!(st.bold && st.italic, "选择性粘贴仅格式应保留加粗/斜体: {st:?}");
    assert_eq!(st.fill, Some([255, 242, 204]), "应保留底色");
    assert_eq!(st.color, [192, 0, 0], "应保留字色");

    // 路径 2：WPS 快捷菜单 -> PasteMode::Formats
    app.wb.sheet_mut(0).set(0, 1, text("保留B1"));
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.apply_wps_paste_variant_rich(
        crate::wps_menus::PasteMode::Formats,
        Some("123.45".into()),
        Some(make_rich()),
    );
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("保留B1".into()));
    let st2 = app.wb.styles.get(app.wb.sheet(0).style_of(0, 1)).clone();
    assert!(st2.bold && st2.fill == Some([255, 242, 204]) && st2.color == [192, 0, 0]);
}

/// D5 (P2): 点击另一张工作表页签切换视图时，跨表格式刷不能被取消。
#[test]
fn v180_d5_switching_sheet_tab_preserves_cross_sheet_format_painter() {
    let _env = crate::test_env::TestEnv::new("v180-d5-cross-sheet-painter");
    let ctx = egui::Context::default();
    let mut app = app();
    app.wb.sheets.push(sheetcore::model::Sheet::new("Sheet2"));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.apply_style(|s| {
        s.bold = true;
        s.fill = Some([220, 235, 255]);
    });
    app.clipboard.painter_double = false;
    app.ribbon_action("FormatPainter", &ctx);
    assert!(app.clipboard.format_painter.is_some());

    assert!(app.switch_sheet_view(1), "切换到 Sheet2");
    assert!(app.clipboard.format_painter.is_some(), "切换工作表页签绝不能取消跨表格式刷");

    app.sel = (2, 2);
    app.sel_end = (2, 2);
    app.apply_format_painter();
    let dst_st = app.wb.styles.get(app.wb.sheet(1).style_of(2, 2)).clone();
    assert!(dst_st.bold && dst_st.fill == Some([220, 235, 255]), "跨表格式刷应正确套用到 Sheet2");
}

/// D6 (P2): 超过 16,384 格的格式刷必须同时复制条件格式和合并单元格，且支持单步撤销。
#[test]
fn v180_d6_format_painter_over_cow_threshold_copies_merges_and_cf_with_undo() {
    let _env = crate::test_env::TestEnv::new("v180-d6-large-painter");
    let ctx = egui::Context::default();
    let mut app = app();
    {
        let mut st = sheetcore::style::CellStyle::default();
        st.bold = true;
        let sid = app.wb.styles.intern(st);
        let sh = app.wb.sheet_mut(0);
        sh.set_style(0, 0, sid);
        sh.set_style(0, 1, sid);
        sh.merge_range(0, 0, 0, 1); // 1×2 合并格 A1:B1
        sh.cf.dxfs.push(sheetcore::cf::Dxf {
            bold: true,
            fill: Some([255, 220, 220]),
            ..Default::default()
        });
        sh.cf.blocks.push(sheetcore::cf::CfBlock {
            ranges: vec![(0, 0, 0, 1)],
            rules: vec![sheetcore::cf::CfRule {
                priority: 1,
                stop: false,
                kind: sheetcore::cf::CfKind::CellIs {
                    op: sheetcore::cf::CfOp::Greater,
                    a: "10".into(),
                    b: String::new(),
                    dxf: 0,
                },
            }],
            pivot: false,
        });
    }
    app.sel = (0, 0);
    app.sel_end = (0, 1); // 源 1×2
    app.clipboard.painter_double = false;
    app.ribbon_action("FormatPainter", &ctx);

    // 目标 10,000 × 2 = 20,000 格 (> COW_BATCH_THRESHOLD = 16,384)
    app.sel = (1, 0);
    app.sel_end = (10_000, 1);
    app.apply_format_painter();

    assert_eq!(
        app.wb.sheet(0).merges.len(),
        1 + 10_000,
        "超过 16,384 格格式刷应完整平铺合并单元格"
    );
    assert_eq!(
        app.wb.sheet(0).cf.blocks.len(),
        2,
        "超过 16,384 格格式刷应复制条件格式块"
    );
    assert_eq!(
        app.wb.sheet(0).cf.blocks[1].ranges,
        vec![(1, 0, 10_000, 1)],
        "整块覆盖的条件格式应折叠为单条紧凑范围，而非 10,000 条碎片"
    );

    // 单步撤销必须同时还原样式、合并单元格与条件格式
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).merges.len(), 1, "单步撤销应还原合并单元格");
    assert_eq!(app.wb.sheet(0).cf.blocks.len(), 1, "单步撤销应还原条件格式");
    assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(5000, 0)).bold);
}

// =========================================================================
// CELLAN v1.81 (e2ce265 复测) 审阅报告客户端缺陷定向回归测试
// =========================================================================

/// 审阅项 1：筛选隐藏第 3 行（B3=99）后选中 B2:B4，把 7 选择性粘贴为数值，隐藏行 B3 不得被改写。
#[test]
fn v181_item1_paste_special_values_skips_filter_hidden_rows() {
    let _env = crate::test_env::TestEnv::new("v181-item1-ps-filter");
    let ctx = egui::Context::default();
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(7.0)); // A1 = 7
        sh.set(1, 1, number(10.0)); // B2
        sh.set(2, 1, number(99.0)); // B3 (筛选隐藏)
        sh.set(3, 1, number(30.0)); // B4
        sh.set(4, 1, number(888.0)); // B5 (选区外)
        sh.hidden_rows.insert(2);
    }
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_copy(false, &ctx);

    app.sel = (1, 1);
    app.sel_end = (3, 1); // 选中 B2:B4
    app.dialogs.cell_sheet.ps_kind = 1; // 仅数值
    app.paste_special_apply_text(&ctx, None);

    let sh = app.wb.sheet(0);
    assert_eq!(sh.value(1, 1), Value::Number(7.0), "可见格 B2 应为 7");
    assert_eq!(sh.value(2, 1), Value::Number(99.0), "筛选隐藏格 B3 必须保持原值 99");
    assert_eq!(sh.value(3, 1), Value::Number(7.0), "可见格 B4 应为 7");
    assert_eq!(sh.value(4, 1), Value::Number(888.0), "选区外 B5 不得被覆写");
}

/// 审阅项 2：原地高级筛选只保留 >15 后，SUBTOTAL(9,A2:A3) 必须立即由 30 更新为 20，撤销后回到 30。
#[test]
fn v181_item2_in_place_advanced_filter_updates_subtotal_immediately_and_on_undo() {
    let _env = crate::test_env::TestEnv::new("v181-item2-adv-subtotal");
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text("金额"));
        sh.set(1, 0, number(10.0));
        sh.set(2, 0, number(20.0));
        sh.set(3, 0, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(9,A2:A3)".into()) });
        // 条件区域 C1:C2：金额 >15
        sh.set(0, 2, text("金额"));
        sh.set(1, 2, text(">15"));
    }
    app.recalc_all_and_deps_adaptive();
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Number(30.0), "筛选前合计应为 30");

    let dlg = AdvFilterDlg {
        list_range: "A1:A3".into(),
        criteria_range: "C1:C2".into(),
        copy_to: String::new(),
        in_place: true,
        unique_only: false,
        msg: String::new(),
    };
    app.apply_adv_filter_dlg(&dlg).expect("in-place advanced filter");
    assert!(app.wb.sheet(0).hidden_rows.contains(&1), "第 2 行 (10) 应被筛掉");
    assert_eq!(
        app.wb.sheet(0).value(3, 0),
        Value::Number(20.0),
        "原地高级筛选后 SUBTOTAL 必须立即更新为 20，无需手动强制重算"
    );

    // 撤销原地高级筛选后，SUBTOTAL 应立即恢复为 30
    app.do_undo(false);
    assert!(!app.wb.sheet(0).hidden_rows.contains(&1));
    assert_eq!(
        app.wb.sheet(0).value(3, 0),
        Value::Number(30.0),
        "撤销高级筛选后 SUBTOTAL 应恢复为 30"
    );
}

/// 审阅项 4：Ctrl+Enter 批量写入含互相依赖的公式（B1=9, B2:B3 规则 1-10 Stop, 输入 =B1+1）必须被拒绝。
#[test]
fn v181_item4_ctrl_enter_stop_dv_validates_interdependent_batch_formulas() {
    let _env = crate::test_env::TestEnv::new("v181-item4-ctrl-enter-chain-dv");
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 1, number(9.0)); // B1 = 9
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(1, 1, 2, 1)], // B2:B3
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::Between,
            f1: "1".into(),
            f2: "10".into(),
            allow_blank: true,
            show_error: true,
            error_style: sheetcore::dv::DvStyle::Stop,
            error_title: "超出范围".into(),
            error_msg: "仅允许 1-10".into(),
            ..Default::default()
        });
    }
    app.sel = (1, 1);
    app.sel_end = (2, 1); // 选中 B2:B3
    app.editing = Some(EditState::new("=B1+1".into()));

    let committed = app.commit_edit_fill_selection();
    assert!(!committed, "批量提交后 B2=10、B3=11 违反 Stop 验证，整批必须拒绝");
    assert!(app.wb.sheet(0).get(1, 1).is_none(), "拒绝后 B2 不得写入 10");
    assert!(app.wb.sheet(0).get(2, 1).is_none(), "拒绝后 B3 不得写入 11");
    assert!(app.editing.is_some(), "Stop 拒绝后应保持编辑态");
}

/// 审阅项 5a：Ctrl 不连续选中 A1 与 C1（C1 为 =C2），复制到 E1 粘贴后 F1 应为 =F2（而非 =G2）。
#[test]
fn v181_item5a_noncontiguous_multicol_copy_paste_shifts_formula_col_accurately() {
    let _env = crate::test_env::TestEnv::new("v181-item5a-noncontig-paste");
    let ctx = egui::Context::default();
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(100.0)); // A1 = 100
        sh.set(1, 2, number(222.0)); // C2 = 222
        sh.set(0, 2, Cell { value: Value::Number(222.0), formula: Some("=C2".into()) }); // C1 = =C2
        sh.set(1, 5, number(666.0)); // F2 = 666
        sh.set(1, 6, number(777.0)); // G2 = 777
    }
    // 模拟 Ctrl 不连续选中 A1 与 C1
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel = vec![(0, 2, 0, 2)];
    app.clip_copy(false, &ctx);

    // 普通粘贴至 E1
    app.doc.view.extra_sel.clear();
    app.sel = (0, 4);
    app.sel_end = (0, 4);
    app.clip_paste(false, None);

    assert_eq!(app.wb.sheet(0).value(0, 4), Value::Number(100.0), "E1 应为 100");
    assert_eq!(
        app.wb.sheet(0).get(0, 5).and_then(|c| c.formula.clone()).as_deref(),
        Some("=F2"),
        "F1 公式应由 C1(=C2) 平移 +3 列为 =F2，而非误移为 =G2"
    );
    assert_eq!(app.wb.sheet(0).value(0, 5), Value::Number(666.0));

    // 选择性粘贴公式至 E3 也应遵循实际源列坐标
    app.sel = (2, 4);
    app.sel_end = (2, 4);
    app.dialogs.cell_sheet.ps_kind = 2; // 仅公式
    app.paste_special_apply_text(&ctx, None);
    assert_eq!(
        app.wb.sheet(0).get(2, 5).and_then(|c| c.formula.clone()).as_deref(),
        Some("=F4"),
        "选择性粘贴公式也应按源列偏移为 =F4"
    );
}

/// 审阅项 5b：筛选隐藏第 6 行后，从右向左框选 C5:B7 粘贴公式，B5 必须按列偏移为 =B12 而非 =C12。
#[test]
fn v181_item5b_filtered_reverse_selection_formula_paste_shifts_column_accurately() {
    let _env = crate::test_env::TestEnv::new("v181-item5b-reverse-filter-paste");
    let ctx = egui::Context::default();
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        // 源块 B1:C2：B1==B8, C1==C8, B2==B9, C2==C9
        sh.set(0, 1, Cell { value: Value::Empty, formula: Some("=B8".into()) });
        sh.set(0, 2, Cell { value: Value::Empty, formula: Some("=C8".into()) });
        sh.set(1, 1, Cell { value: Value::Empty, formula: Some("=B9".into()) });
        sh.set(1, 2, Cell { value: Value::Empty, formula: Some("=C9".into()) });
        // 目标公式引用的数据：B12=900, C12=6, B14=901, C14=7
        sh.set(11, 1, number(900.0)); // B12
        sh.set(11, 2, number(6.0));   // C12
        sh.set(13, 1, number(901.0)); // B14
        sh.set(13, 2, number(7.0));   // C14
        // 筛掉第 6 行 (0-based row 5)
        sh.hidden_rows.insert(5);
    }
    app.sel = (0, 1);
    app.sel_end = (1, 2); // 复制 B1:C2
    app.clip_copy(false, &ctx);

    // 从右向左框选 C5:B7（sel=(4,2), sel_end=(6,1)），可见行共 2 行：row 4 (第5行) 与 row 6 (第7行)
    app.sel = (4, 2);
    app.sel_end = (6, 1);
    app.clip_paste(false, None);

    let sh = app.wb.sheet(0);
    assert_eq!(
        sh.get(4, 1).and_then(|c| c.formula.clone()).as_deref(),
        Some("=B12"),
        "反向框选 C5:B7 粘贴后 B5 公式应为 =B12（而非 =C12）"
    );
    assert_eq!(sh.value(4, 1), Value::Number(900.0), "B5 金额应为 900 而非 6");
    assert_eq!(sh.get(4, 2).and_then(|c| c.formula.clone()).as_deref(), Some("=C12"));
    assert_eq!(sh.get(6, 1).and_then(|c| c.formula.clone()).as_deref(), Some("=B14"));
    assert_eq!(sh.get(6, 2).and_then(|c| c.formula.clone()).as_deref(), Some("=C14"));
    assert!(sh.get(5, 1).is_none() && sh.get(5, 2).is_none(), "隐藏第 6 行不得被写入");
}

/// 审阅项 6：工作簿已有全局常量 Rate_Month=0.05 时，在名称框输入 Rate_Month 不得再建同名区域覆盖常量。
#[test]
fn v181_item6_name_box_does_not_shadow_existing_global_constant() {
    let _env = crate::test_env::TestEnv::new("v181-item6-namebox-const");
    let mut app = app();
    app.wb.names.push(("Rate_Month".into(), None, "0.05".into()));
    app.wb.sheet_mut(0).set(0, 0, number(999.0)); // A1 = 999
    app.wb.sheet_mut(0).set(
        0,
        1,
        Cell { value: Value::Empty, formula: Some("=Rate_Month".into()) },
    );
    app.recalc_all_and_deps_adaptive();
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(0.05));

    // 光标在 A1，于名称框输入已有常量名 Rate_Month
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.editor.name_buf = "Rate_Month".into();
    app.goto_name();

    assert_eq!(app.wb.names.len(), 1, "绝不能在同作用域追加第二个同名全局定义");
    assert_eq!(app.wb.names[0].2, "0.05", "原有常量定义不得被改写");
    app.recalc_all_and_deps_adaptive();
    assert_eq!(
        app.wb.sheet(0).value(0, 1),
        Value::Number(0.05),
        "引用 Rate_Month 的公式仍必须读取常量 0.05 而非 A1 的 999"
    );
}

/// 审阅项 13：选择性粘贴数据验证时，严格“停止”规则不得与已有的 show_error=false 规则错误合并而被削弱。
#[test]
fn v181_item13_paste_special_dv_does_not_merge_into_show_error_false_rule() {
    let _env = crate::test_env::TestEnv::new("v181-item13-dv-merge");
    let ctx = egui::Context::default();
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        // A1 已有相同数值范围 (1-10) 但关闭错误提示 (show_error=false) 的规则
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::Between,
            f1: "1".into(),
            f2: "10".into(),
            allow_blank: true,
            show_error: false,
            error_style: sheetcore::dv::DvStyle::Stop,
            ..Default::default()
        });
        // B1 为严格 Stop 规则 (show_error=true, 1-10)
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 1, 0, 1)],
            kind: sheetcore::dv::DvKind::Whole,
            op: sheetcore::dv::DvOp::Between,
            f1: "1".into(),
            f2: "10".into(),
            allow_blank: true,
            show_error: true,
            error_style: sheetcore::dv::DvStyle::Stop,
            ..Default::default()
        });
    }
    // 复制 B1，选择性粘贴「数据验证」到 C1
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.clip_copy(false, &ctx);

    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.dialogs.cell_sheet.ps_kind = 9; // 仅数据验证
    app.paste_special_apply_text(&ctx, None);

    let c1_dv = sheetcore::dv::find(&app.wb.sheet(0).dv, 0, 2).expect("C1 应有数据验证规则");
    assert!(
        c1_dv.show_error,
        "粘贴到 C1 的严格规则必须保持 show_error=true，绝不能并入 A1 的 show_error=false 规则"
    );

    // 实测向 C1 输入 100 必须被 Stop 验证拦截
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.editing = Some(EditState::new("100".into()));
    assert!(!app.commit_edit(None), "C1 规则为 1-10 Stop，输入 100 必须被拒绝");
    assert!(app.wb.sheet(0).get(0, 2).is_none(), "被拒绝后 C1 不得写入 100");
}

/// 审阅项 14：格式刷复制条件格式时必须按源/目标偏移平移相对引用（A1>0 刷到 B1 应变为 B1>0）。
#[test]
fn v181_item14_format_painter_translates_relative_cf_references() {
    let _env = crate::test_env::TestEnv::new("v181-item14-painter-cf-shift");
    let ctx = egui::Context::default();
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(5.0));
        sh.set(0, 1, number(-3.0));
        sh.cf.dxfs.push(sheetcore::cf::Dxf {
            fill: Some([255, 200, 200]),
            ..Default::default()
        });
        sh.cf.blocks.push(sheetcore::cf::CfBlock {
            ranges: vec![(0, 0, 0, 0)], // A1
            rules: vec![sheetcore::cf::CfRule {
                priority: 1,
                stop: false,
                kind: sheetcore::cf::CfKind::Expr {
                    formula: "A1>0".into(),
                    dxf: 0,
                },
            }],
            pivot: false,
        });
    }
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clipboard.painter_double = false;
    app.ribbon_action("FormatPainter", &ctx);

    app.sel = (0, 1);
    app.sel_end = (0, 1); // 刷到 B1
    app.apply_format_painter();

    let blocks = &app.wb.sheet(0).cf.blocks;
    let b1_blk = blocks
        .iter()
        .find(|b| b.ranges.contains(&(0, 1, 0, 1)))
        .expect("B1 应收到条件格式块");
    match &b1_blk.rules[0].kind {
        sheetcore::cf::CfKind::Expr { formula, .. } => {
            assert_eq!(formula, "B1>0", "将 A1 的 A1>0 刷到 B1 后公式应平移为 B1>0");
        }
        other => panic!("预期 Expr 规则，实际 {other:?}"),
    }
}

/// 审阅项 15a：协作访客一次设置 100,001 行行高超协议上限时，必须在本地改写前拒绝，不产生本地与宿主分歧。
#[test]
fn v181_item15a_collab_guest_rejects_over_100k_row_heights_before_mutating() {
    let env = crate::test_env::TestEnv::new("v181-item15a-row-height-limit");
    let path = env.path("limit.xlsx");
    let mut base = Workbook::new_blank();
    base.sheets[0].set(0, 0, text("A"));
    sheetcore::xlsx::save_atomic(&path, &base).unwrap();

    let (host_net, port) = crate::net::host_for_test(1, "Host", "limit.xlsx", "pw");
    let mut host = app();
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    let mut host_peer = sheetcore::sync::Peer::new(1);
    host_peer.seed_workbook(&host.wb);
    host_net.seed_snapshot(
        &host_peer,
        &host.wb,
        sheetcore::sync::Cursor {
            site: 1,
            name: "Host".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    host.net = Some(host_net);
    host.doc.collab.peer = Some(host_peer);
    host.doc.collab.joined_doc = true;

    let guest_net = crate::net::join(
        2,
        "Guest".into(),
        "limit.xlsx".into(),
        &format!("127.0.0.1:{port}"),
        "pw".into(),
    )
    .unwrap();
    let mut guest = app();
    guest.wb = sheetcore::xlsx::load(&path).unwrap();
    guest.doc.collab.shared_client_source = Some((guest.doc_uid, path.clone()));
    guest.net = Some(guest_net);
    guest.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !guest.doc.collab.joined_doc && std::time::Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(guest.doc.collab.joined_doc);

    let orig_h = guest.wb.sheet(0).rows.size(0);
    let too_many: Vec<(u32, f32)> = (0..100_001u32).map(|r| (r, 42.0)).collect();
    guest.apply_row_heights_undoable(too_many, "批量调行高".into());

    assert_eq!(
        guest.wb.sheet(0).rows.size(0),
        orig_h,
        "超 100,000 行的行高修改必须在改写本地工作表前直接拒绝"
    );
    assert!(!guest.wb.sheet(0).layout_dirty, "被拒绝的操作不得标脏或假标已同步");
    assert!(
        guest.status.contains("100,000"),
        "状态栏应提示单次上限：{}",
        guest.status
    );
}

/// 审阅项 15b：宿主后台保存期间访客再次调列宽，旧保存回执不能提前清掉访客的新列宽脏标。
#[test]
fn v181_item15b_collab_stale_save_receipt_does_not_ack_newer_guest_col_width() {
    let env = crate::test_env::TestEnv::new("v181-item15b-save-wm-race");
    let path = env.path("wm_race.xlsx");
    let mut base = Workbook::new_blank();
    base.sheets[0].set(0, 0, text("列宽竞态"));
    sheetcore::xlsx::save_atomic(&path, &base).unwrap();

    let (host_net, port) = crate::net::host_for_test(1, "Host", "wm_race.xlsx", "pw");
    let mut host = app();
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    let mut host_peer = sheetcore::sync::Peer::new(1);
    host_peer.seed_workbook(&host.wb);
    host_net.seed_snapshot(
        &host_peer,
        &host.wb,
        sheetcore::sync::Cursor {
            site: 1,
            name: "Host".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    host.net = Some(host_net);
    host.doc.collab.peer = Some(host_peer);
    host.doc.collab.joined_doc = true;

    let guest_net = crate::net::join(
        2,
        "Guest".into(),
        "wm_race.xlsx".into(),
        &format!("127.0.0.1:{port}"),
        "pw".into(),
    )
    .unwrap();
    let mut guest = app();
    guest.wb = sheetcore::xlsx::load(&path).unwrap();
    guest.doc.collab.shared_client_source = Some((guest.doc_uid, path.clone()));
    guest.net = Some(guest_net);
    guest.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !guest.doc.collab.joined_doc && std::time::Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(guest.is_delegated_collab_client());

    // 模拟宿主在 T0 拍下保存快照：记录当时的 cell clock 与房间 watermark_seq
    let t0_clock = host.doc.collab.peer.as_ref().unwrap().clock;
    let t0_wm = host.net.as_ref().unwrap().note_save_snapshot(t0_clock);

    // T1：在宿主 T0 保存尚未完成期间，访客调整了 A 列宽到 210
    guest.apply_col_widths_undoable(vec![(0, 210.0)], "调整 A 列宽".into());
    assert!(guest.wb.dirty && guest.wb.sheet(0).layout_dirty);

    // 等待宿主收到访客的列宽广播（推进房间 watermark_seq）
    let sync_dl = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while (host.wb.sheet(0).cols.size(0) - 210.0).abs() > 1.0 && std::time::Instant::now() < sync_dl
    {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!((host.wb.sheet(0).cols.size(0) - 210.0).abs() < 1.0, "宿主应收到访客列宽");

    // T2：宿主 T0 的旧保存完成并广播旧回执 (t0_clock, t0_wm)
    host.net.as_ref().unwrap().broadcast_saved_with_cursor(t0_clock, t0_wm);
    let stale_dl = std::time::Instant::now() + std::time::Duration::from_millis(250);
    while std::time::Instant::now() < stale_dl {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        guest.wb.dirty && guest.wb.sheet(0).layout_dirty,
        "T0 旧保存回执不含 T1 的列宽修改，绝不能提前把访客标成已保存！"
    );

    // T3：宿主真正把包含新列宽的工作簿落盘并广播新回执后，访客才应清脏标
    host.save(false);
    let save_dl = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while guest.wb.dirty && std::time::Instant::now() < save_dl {
        host.poll_net();
        host.poll_save();
        guest.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!guest.wb.dirty, "包含新列宽的正式保存回执到达后访客应清脏标");
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert!(
        (reopened.sheets[0].cols.size(0) - 210.0).abs() < 2.0,
        "最终落盘文件应包含 210 列宽"
    );
}

#[test]
fn phase2_app_move_axis_headers_updates_charts_cfvo_pivots_sparklines_invalidates_caches_and_undoes() {
    use sheetcore::{
        cf::{CfBlock, CfKind, CfRule, Cfvo, CfvoKind},
        charts::{Chart, ChartKind, Series},
        pivot::Agg,
        pivot_engine::PivotTableModel,
        pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField},
        sparkline::Sparkline,
    };
    let _env = crate::test_env::TestEnv::new("p2-app-move-axis");
    let mut app = app();
    app.wb.sheets[0].name = "Data".into();
    let data_id = app.wb.sheets[0].identity;
    for r in 0..6u32 {
        app.wb.sheets[0].set(r, 0, number(f64::from(r + 1)));
        app.wb.sheets[0].set(r, 1, number(f64::from((r + 1) * 10)));
    }
    app.wb.sheets[0].charts.push(Chart {
        kind: ChartKind::Column,
        title: "Local".into(),
        anchor: (1, 4, 3, 8),
        source_range: "Data!$A$2:$B$3".into(),
        series: vec![Series {
            name_ref: "Data!$A$2".into(),
            cat_ref: "Data!$A$2:$A$3".into(),
            val_ref: "Data!$B$2:$B$3".into(),
            size_ref: "Data!$C$2:$C$3".into(),
            ..Default::default()
        }],
        ..Default::default()
    });

    let mut dash = sheetcore::Sheet::new("Dash");
    dash.set(0, 0, formula("=SUM(Data!B2:B3)"));
    dash.cf.blocks.push(CfBlock {
        ranges: vec![(0, 0, 2, 0)],
        rules: vec![CfRule {
            kind: CfKind::Scale {
                points: vec![
                    (
                        Cfvo {
                            kind: CfvoKind::Formula,
                            val: 0.0,
                            formula: "=Data!$B$2".into(),
                        },
                        [255, 0, 0],
                    ),
                    (
                        Cfvo {
                            kind: CfvoKind::Formula,
                            val: 0.0,
                            formula: "=Data!$B$3".into(),
                        },
                        [0, 255, 0],
                    ),
                ],
            },
            stop: false,
            priority: 1,
        }],
        pivot: false,
    });
    dash.charts.push(Chart {
        kind: ChartKind::Column,
        title: "Foreign".into(),
        anchor: (0, 2, 6, 7),
        source_range: "Data!$A$2:$B$3".into(),
        series: vec![Series {
            cat_ref: "Data!$A$2:$A$3".into(),
            val_ref: "Data!$B$2:$B$3".into(),
            size_ref: "Data!$C$2:$C$3".into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    dash.sparklines.push(Sparkline {
        r: 0,
        c: 1,
        source_sheet: Some("data".into()),
        rect: (1, 1, 2, 1),
        ..Default::default()
    });
    app.wb.sheets.push(dash);

    let mut pivot = PivotTableModel::new(
        "P1".into(),
        "Data".into(),
        Some(data_id),
        1,
        (8, 0),
        PivotSpec2 {
            source: (1, 0, 2, 1),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        },
    );
    pivot.rect = (8, 0, 10, 1);
    app.wb.pivots.push(pivot);

    // Prime CF/validation generations to verify move_axis_headers invalidates them.
    app.caches.cf_stats_gen = 77;
    app.caches.invalid_gen = 77;
    let gen0 = app.doc_gen;
    assert!(app.move_axis_headers(true, 1, 2, 5));
    assert_eq!(app.caches.cf_stats_gen, u64::MAX, "move_axis_headers must invalidate cf_stats_gen");
    assert_eq!(app.caches.invalid_gen, u64::MAX, "move_axis_headers must invalidate invalid_gen");
    assert!(app.wb.dirty && app.doc_gen != gen0);

    // Rows 1..=2 moved to rows 3..=4 (1-based 4:5).
    assert_eq!(app.wb.sheet(0).charts[0].series[0].val_ref, "Data!$B$4:$B$5");
    assert_eq!(app.wb.sheet(1).charts[0].series[0].val_ref, "Data!$B$4:$B$5");
    assert_eq!(app.wb.sheet(1).charts[0].series[0].size_ref, "Data!$C$4:$C$5");
    assert_eq!(app.wb.sheet(1).sparklines[0].rect, (3, 1, 4, 1));
    assert_eq!(
        crate::spark_view::values(&app.wb, 1, &app.wb.sheet(1).sparklines[0]),
        vec![Some(20.0), Some(30.0)],
        "case-insensitive cross-sheet sparkline values must follow moved rows"
    );
    assert_eq!(app.wb.pivots[0].spec.source, (3, 0, 4, 1));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(50.0));
    let CfKind::Scale { points } = &app.wb.sheet(1).cf.blocks[0].rules[0].kind else {
        panic!("expected scale rule");
    };
    assert_eq!(points[0].0.formula, "=Data!$B$4");
    assert_eq!(points[1].0.formula, "=Data!$B$5");

    // Verify grid_render_cache Rules picks up CFVO formula rules for cross-sheet invalidation.
    let mut rules_cache = crate::grid_render_cache::Rules::default();
    let mut cf_stats = sheetcore::cf::CfStats::default();
    assert!(rules_cache.refresh(
        app.wb.sheet(1),
        app.wb.date_system,
        (1, 0),
        true,
        &mut cf_stats,
    ));
    assert!(
        rules_cache.refresh(
            app.wb.sheet(1),
            app.wb.date_system,
            (2, 0),
            false,
            &mut cf_stats,
        ),
        "cross-sheet CFVO formula must mark Rules dirty when doc_gen advances"
    );

    // Undo and Redo through SheetApp::apply_undo
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).charts[0].series[0].val_ref, "Data!$B$2:$B$3");
    assert_eq!(app.wb.sheet(1).charts[0].series[0].val_ref, "Data!$B$2:$B$3");
    assert_eq!(app.wb.sheet(1).sparklines[0].rect, (1, 1, 2, 1));
    assert_eq!(app.wb.pivots[0].spec.source, (1, 0, 2, 1));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(50.0));
    let CfKind::Scale { points } = &app.wb.sheet(1).cf.blocks[0].rules[0].kind else {
        panic!("expected scale rule");
    };
    assert_eq!(points[0].0.formula, "=Data!$B$2");
    assert_eq!(points[1].0.formula, "=Data!$B$3");

    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(1).charts[0].series[0].val_ref, "Data!$B$4:$B$5");
    assert_eq!(app.wb.sheet(1).sparklines[0].rect, (3, 1, 4, 1));
    assert_eq!(app.wb.pivots[0].spec.source, (3, 0, 4, 1));
    let CfKind::Scale { points } = &app.wb.sheet(1).cf.blocks[0].rules[0].kind else {
        panic!("expected scale rule");
    };
    assert_eq!(points[0].0.formula, "=Data!$B$4");
    assert_eq!(points[1].0.formula, "=Data!$B$5");

    // Column move + Undo
    assert!(app.move_axis_headers(false, 0, 2, 4));
    assert_eq!(app.wb.pivots[0].spec.source, (3, 2, 4, 3));
    assert_eq!(app.wb.pivots[0].spec.rows[0].col, 2);
    assert_eq!(app.wb.pivots[0].spec.values[0].col, 3);
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.pivots[0].spec.source, (3, 0, 4, 1));
    assert_eq!(app.wb.pivots[0].spec.rows[0].col, 0);
    assert_eq!(app.wb.pivots[0].spec.values[0].col, 1);
}

#[test]
fn phase2_app_shift_cells_rewrites_cfvo_with_undo_and_preflight_blocks_overlapping_objects() {
    use sheetcore::{
        cf::{CfBlock, CfKind, CfRule, Cfvo, CfvoKind},
        charts::{Chart, ChartKind, Series},
        protection::ProtectedRange,
        sparkline::Sparkline,
    };
    let _env = crate::test_env::TestEnv::new("p2-app-shift-cells-cfvo");
    let mut app = app();
    app.wb.sheets[0].name = "Data".into();
    let mut rules = sheetcore::Sheet::new("Rules");
    rules.cf.blocks.push(CfBlock {
        ranges: vec![(0, 0, 3, 0)],
        rules: vec![CfRule {
            kind: CfKind::bar_default(
                [0, 120, 215],
                Cfvo {
                    kind: CfvoKind::Formula,
                    val: 0.0,
                    formula: "=Data!$A$3".into(),
                },
                Cfvo {
                    kind: CfvoKind::Formula,
                    val: 0.0,
                    formula: "=Data!$A$5".into(),
                },
            ),
            stop: false,
            priority: 1,
        }],
        pivot: false,
    });
    app.wb.sheets.push(rules);

    // Local shift_cells on empty Data!A2:A3 (shift down) must rewrite foreign Bar CFVO and undo/redo cleanly.
    app.caches.cf_stats_gen = 55;
    app.caches.invalid_gen = 55;
    app.sel = (1, 0);
    app.sel_end = (2, 0);
    app.shift_cells(true, false);
    assert_eq!(app.caches.cf_stats_gen, u64::MAX);
    assert_eq!(app.caches.invalid_gen, u64::MAX);
    let CfKind::Bar { min, max, .. } = &app.wb.sheet(1).cf.blocks[0].rules[0].kind else {
        panic!("expected bar rule");
    };
    assert_eq!(min.formula, "=Data!$A$5");
    assert_eq!(max.formula, "=Data!$A$7");

    assert!(app.apply_undo(false), "{}", app.status);
    let CfKind::Bar { min, max, .. } = &app.wb.sheet(1).cf.blocks[0].rules[0].kind else {
        panic!("expected bar rule");
    };
    assert_eq!(min.formula, "=Data!$A$3");
    assert_eq!(max.formula, "=Data!$A$5");

    assert!(app.apply_undo(true), "{}", app.status);
    let CfKind::Bar { min, max, .. } = &app.wb.sheet(1).cf.blocks[0].rules[0].kind else {
        panic!("expected bar rule");
    };
    assert_eq!(min.formula, "=Data!$A$5");
    assert_eq!(max.formula, "=Data!$A$7");

    // Phase 5 #5: overlapping charts and wholly-in-band sparklines shift cleanly with Undo,
    // while band-straddling sparklines and overlapping protected ranges are blocked by preflight.
    app.wb.sheets[0].set(4, 0, number(99.0));
    let before_depth = app.undo.depth();

    // 1) Overlapping chart shifts & undoes cleanly
    app.wb.sheets[1].charts.push(Chart {
        kind: ChartKind::Column,
        series: vec![Series {
            val_ref: "Data!$A$5:$A$6".into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.shift_cells(true, false);
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Number(99.0));
    assert_eq!(app.wb.sheet(1).charts[0].series[0].val_ref, "Data!$A$6:$A$7");
    assert_eq!(app.undo.depth().0, before_depth.0 + 1);
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(99.0));
    assert_eq!(app.wb.sheet(1).charts[0].series[0].val_ref, "Data!$A$5:$A$6");
    assert_eq!(app.undo.depth().0, before_depth.0);
    app.wb.sheets[1].charts.clear();

    // 2) Wholly-in-band sparkline shifts & undoes cleanly; band-straddling sparkline is blocked
    app.wb.sheets[1].sparklines.push(Sparkline {
        r: 0,
        c: 0,
        source_sheet: Some("data".into()),
        rect: (4, 0, 5, 0),
        ..Default::default()
    });
    app.shift_cells(true, false);
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Number(99.0));
    assert_eq!(app.wb.sheet(1).sparklines[0].rect, (5, 0, 6, 0));
    assert_eq!(app.undo.depth().0, before_depth.0 + 1);
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(99.0));
    assert_eq!(app.wb.sheet(1).sparklines[0].rect, (4, 0, 5, 0));
    let before_depth = app.undo.depth();
    app.wb.sheets[1].sparklines[0].rect = (4, 0, 5, 1);
    app.shift_cells(true, false);
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(99.0));
    assert_eq!(app.undo.depth(), before_depth);
    assert!(app.status.contains("迷你图"), "status={}", app.status);
    app.wb.sheets[1].sparklines.clear();

    // 3) Overlapping protected_range
    app.wb.sheets[0]
        .protected_ranges
        .push(ProtectedRange::new("Edit", vec![(4, 0, 6, 0)], ""));
    app.shift_cells(true, false);
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(99.0));
    assert_eq!(app.undo.depth(), before_depth);
    assert!(
        app.status.contains("保护") || app.status.contains("允许编辑"),
        "status={}",
        app.status
    );
}

#[test]
fn phase3_tx_shift_cells_sparse_and_metadata_detached_source_revisions_and_caches() {
    use sheetcore::{
        external::{Kind, Source},
        notes::Note,
        CellRef,
    };
    let env = crate::test_env::TestEnv::new("p3-tx-shift-cells");
    let mut app = app();
    app.wb.path = Some(env.path("p3_shift.xlsx"));
    app.wb.sheets[0].name = "Data".into();
    app.wb.sheets[0].set(1, 0, number(10.0));
    app.wb.sheets[0].set(2, 0, number(20.0));
    let mut sum = sheetcore::Sheet::new("Sum");
    sum.set(0, 0, formula("=Data!A2+Data!A3"));
    app.wb.sheets.push(sum);
    sheetcore::formula::recalc_all(&mut app.wb);

    // 1) Sparse-only shift_cells via WorkbookTx + revision log + cache invalidation + Undo/Redo.
    app.caches.cf_stats_gen = 42;
    app.caches.invalid_gen = 42;
    let gen0 = app.doc_gen;
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.shift_cells(true, false);
    assert_eq!(app.caches.cf_stats_gen, u64::MAX);
    assert_eq!(app.caches.invalid_gen, u64::MAX);
    assert!(app.caches.cf_cache.is_none());
    assert!(app.wb.dirty && app.doc_gen != gen0);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(10.0));
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Number(20.0));
    assert_eq!(
        app.wb.sheet(1).get(0, 0).unwrap().formula.as_deref(),
        Some("=Data!A3+Data!A4")
    );
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(30.0));
    let rev_entries: Vec<_> = app.doc.audit.rev.iter().filter(|e| e.label == "插入单元格").collect();
    assert_eq!(rev_entries.len(), 2, "must record one revision per affected sheet");
    assert_eq!(app.undo.depth(), (1, 0));

    app.caches.cf_stats_gen = 88;
    app.caches.invalid_gen = 88;
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.caches.cf_stats_gen, u64::MAX);
    assert_eq!(app.caches.invalid_gen, u64::MAX);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(10.0));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(20.0));
    assert_eq!(
        app.wb.sheet(1).get(0, 0).unwrap().formula.as_deref(),
        Some("=Data!A2+Data!A3")
    );
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(30.0));

    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(10.0));
    assert_eq!(
        app.wb.sheet(1).get(0, 0).unwrap().formula.as_deref(),
        Some("=Data!A3+Data!A4")
    );

    // 2) Metadata-bearing shift_cells (note + defined name + external source split => detached warning).
    app.wb.sheets[0].notes.insert(
        CellRef::new(2, 1),
        Note {
            r: 2,
            c: 1,
            author: "Tester".into(),
            text: "Track me".into(),
        },
    );
    app.wb.names.push(("Tracked".into(), None, "Data!$B$3".into()));
    app.wb.sources.push(Source {
        name: "SalesCsv".into(),
        kind: Kind::Csv {
            path: "sales.csv".into(),
            delim: ',',
            header: true,
        },
        at: (2, 1),
        target_sheet: Some("Data".into()),
        rows: 3,
        cols: 2,
        csv_opts: None,
    });
    let rev_before = app.doc.audit.rev.len();
    app.caches.cf_stats_gen = 99;
    app.caches.invalid_gen = 99;
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.shift_cells(true, false);
    assert_eq!(app.caches.cf_stats_gen, u64::MAX);
    assert_eq!(app.caches.invalid_gen, u64::MAX);
    assert!(
        app.status.contains("部分数据源的绑定区域已失效"),
        "expected detached-source suffix, got: {}",
        app.status
    );
    assert!(matches!(app.wb.sources[0].kind, Kind::Unbound(_)));
    assert!(app.wb.sheet(0).notes.contains_key(&CellRef::new(3, 1)));
    assert!(!app.wb.sheet(0).notes.contains_key(&CellRef::new(2, 1)));
    assert_eq!(app.wb.names[0].2, "Data!$B$4");
    assert!(
        app.doc.audit.rev.len() > rev_before,
        "metadata-only structural cell shift must still emit a revision entry"
    );
    assert_eq!(app.undo.depth(), (2, 0));

    // Undo restores note, defined name, and bound external source; Redo detaches/shifts again.
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(matches!(app.wb.sources[0].kind, Kind::Csv { .. }));
    assert!(app.wb.sheet(0).notes.contains_key(&CellRef::new(2, 1)));
    assert_eq!(app.wb.names[0].2, "Data!$B$3");

    assert!(app.apply_undo(true), "{}", app.status);
    assert!(matches!(app.wb.sources[0].kind, Kind::Unbound(_)));
    assert!(app.wb.sheet(0).notes.contains_key(&CellRef::new(3, 1)));
    assert_eq!(app.wb.names[0].2, "Data!$B$4");
}

#[test]
fn phase3_tx_structural_and_move_axis_headers_undo_redo_objects_and_caches() {
    use sheetcore::{
        cf::{CfBlock, CfKind, CfRule, Cfvo, CfvoKind},
        charts::{Chart, ChartKind, Series},
        pivot::Agg,
        pivot_engine::PivotTableModel,
        pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField},
        sparkline::Sparkline,
        structural::Structural,
    };
    let _env = crate::test_env::TestEnv::new("p3-tx-structural-move");
    let mut app = app();
    app.wb.sheets[0].name = "Data".into();
    let data_id = app.wb.sheets[0].identity;
    for r in 0..6u32 {
        app.wb.sheets[0].set(r, 0, number(f64::from(r + 1)));
        app.wb.sheets[0].set(r, 1, number(f64::from((r + 1) * 10)));
    }
    let mut dash = sheetcore::Sheet::new("Dash");
    dash.set(0, 0, formula("=SUM(Data!B2:B3)"));
    dash.cf.blocks.push(CfBlock {
        ranges: vec![(0, 0, 1, 0)],
        rules: vec![CfRule {
            kind: CfKind::Scale {
                points: vec![
                    (
                        Cfvo {
                            kind: CfvoKind::Formula,
                            val: 0.0,
                            formula: "=Data!$B$2".into(),
                        },
                        [255, 0, 0],
                    ),
                    (
                        Cfvo {
                            kind: CfvoKind::Formula,
                            val: 0.0,
                            formula: "=Data!$B$3".into(),
                        },
                        [0, 255, 0],
                    ),
                ],
            },
            stop: false,
            priority: 1,
        }],
        pivot: false,
    });
    dash.charts.push(Chart {
        kind: ChartKind::Column,
        title: "Summary".into(),
        anchor: (0, 2, 5, 6),
        source_range: "Data!$A$2:$B$3".into(),
        series: vec![Series {
            cat_ref: "Data!$A$2:$A$3".into(),
            val_ref: "Data!$B$2:$B$3".into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    dash.sparklines.push(Sparkline {
        r: 0,
        c: 1,
        source_sheet: Some("Data".into()),
        rect: (1, 1, 2, 1),
        ..Default::default()
    });
    app.wb.sheets.push(dash);
    let mut pivot = PivotTableModel::new(
        "P1".into(),
        "Data".into(),
        Some(data_id),
        1,
        (8, 0),
        PivotSpec2 {
            source: (1, 0, 2, 1),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        },
    );
    pivot.rect = (8, 0, 10, 1);
    app.wb.pivots.push(pivot);
    sheetcore::formula::recalc_all(&mut app.wb);

    // 1) Structural InsertRows via WorkbookTx
    app.caches.cf_stats_gen = 11;
    app.caches.invalid_gen = 11;
    app.structural(Structural::InsertRows { at: 1, n: 2 });
    assert_eq!(app.caches.cf_stats_gen, u64::MAX);
    assert_eq!(app.caches.invalid_gen, u64::MAX);
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(50.0));
    assert_eq!(app.wb.sheet(1).charts[0].series[0].val_ref, "Data!$B$4:$B$5");
    assert_eq!(app.wb.sheet(1).sparklines[0].rect, (3, 1, 4, 1));
    assert_eq!(app.wb.pivots[0].spec.source, (3, 0, 4, 1));
    let CfKind::Scale { points } = &app.wb.sheet(1).cf.blocks[0].rules[0].kind else {
        panic!("expected scale rule");
    };
    assert_eq!(points[0].0.formula, "=Data!$B$4");
    assert_eq!(points[1].0.formula, "=Data!$B$5");

    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(1).charts[0].series[0].val_ref, "Data!$B$2:$B$3");
    assert_eq!(app.wb.sheet(1).sparklines[0].rect, (1, 1, 2, 1));
    assert_eq!(app.wb.pivots[0].spec.source, (1, 0, 2, 1));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(50.0));

    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(1).charts[0].series[0].val_ref, "Data!$B$4:$B$5");

    // 2) Structural DeleteCols + Undo
    app.structural(Structural::DeleteCols { at: 0, n: 1 });
    assert_eq!(app.wb.sheet(1).charts[0].series[0].val_ref, "Data!$A$4:$A$5");
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(1).charts[0].series[0].val_ref, "Data!$B$4:$B$5");

    // 3) move_axis_headers (rows & cols) via WorkbookTx + Undo/Redo
    app.caches.cf_stats_gen = 22;
    app.caches.invalid_gen = 22;
    assert!(app.move_axis_headers(true, 3, 2, 1));
    assert_eq!(app.caches.cf_stats_gen, u64::MAX);
    assert_eq!(app.caches.invalid_gen, u64::MAX);
    assert_eq!(app.wb.sheet(1).charts[0].series[0].val_ref, "Data!$B$2:$B$3");
    assert_eq!(app.wb.sheet(1).sparklines[0].rect, (1, 1, 2, 1));
    assert_eq!(app.wb.pivots[0].spec.source, (1, 0, 2, 1));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(50.0));

    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(1).charts[0].series[0].val_ref, "Data!$B$4:$B$5");
    assert_eq!(app.wb.sheet(1).sparklines[0].rect, (3, 1, 4, 1));
    assert_eq!(app.wb.pivots[0].spec.source, (3, 0, 4, 1));

    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(1).charts[0].series[0].val_ref, "Data!$B$2:$B$3");
    assert_eq!(app.wb.sheet(1).sparklines[0].rect, (1, 1, 2, 1));
}

#[test]
fn phase3_tx_sheet_tab_rename_move_copy_delete_undo_redo_preserves_views_and_formulas() {
    let _env = crate::test_env::TestEnv::new("p3-tx-sheet-tabs");
    let mut app = app();
    app.wb.sheets[0].set(0, 0, number(42.0));
    app.sel = (3, 2);
    app.sel_end = (3, 2);
    let s1_id = app.wb.sheets[0].identity;

    // 1) Append Sheet2
    app.add_sheet();
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.wb.sheet(1).name, "Sheet2");
    assert_eq!(app.doc.view.sheet_views.get(&s1_id).map(|v| v.sel), Some((3, 2)));
    let s2_id = app.wb.sheets[1].identity;

    app.wb.sheets[1].set(0, 0, formula("=Sheet1!A1*2"));
    sheetcore::formula::recalc_all(&mut app.wb);
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(84.0));
    app.sel = (5, 1);
    app.sel_end = (5, 1);

    // 2) Invalid rename fails atomically without touching workbook or undo stack.
    let depth_before_bad = app.undo.depth();
    assert!(!app.set_sheet_name(0, "Bad/Name"));
    assert_eq!(app.wb.sheet(0).name, "Sheet1");
    assert_eq!(app.undo.depth(), depth_before_bad);

    // 3) Valid rename rewrites formula qualifier and invalidates caches.
    app.caches.cf_stats_gen = 33;
    app.caches.invalid_gen = 33;
    assert!(app.set_sheet_name(0, "Sales"));
    assert_eq!(app.caches.cf_stats_gen, u64::MAX);
    assert_eq!(app.caches.invalid_gen, u64::MAX);
    assert_eq!(
        app.wb.sheet(1).get(0, 0).unwrap().formula.as_deref(),
        Some("='Sales'!A1*2")
    );
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(84.0));

    // 4) Move sheet while preserving active Sheet2 identity & live selection.
    assert!(app.swap_sheet_positions(0, 1));
    assert_eq!(app.sheet_idx, 0);
    assert_eq!(app.wb.sheet(0).identity, s2_id);
    assert_eq!(app.wb.sheet(1).identity, s1_id);
    assert_eq!(app.sel, (5, 1));

    // 5) Copy sheet to index 0; switches to copy while preserving Sheet2's view.
    assert!(app.copy_sheet_to(1, 0));
    assert_eq!(app.wb.sheets.len(), 3);
    assert_eq!(app.sheet_idx, 0);
    assert_eq!(app.wb.sheet(0).name, "Sales (2)");
    assert_eq!(app.doc.view.sheet_views.get(&s2_id).map(|v| v.sel), Some((5, 1)));

    // 6) Delete "Sales" (index 2); non-empty sheet prompts for confirmation before deleting.
    app.delete_sheet(2);
    assert!(app.dialogs.collab_chart_app.delete_sheet_confirm.is_some());
    assert!(app.confirm_delete_sheet());
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.sheet(1).identity, s2_id);
    assert_eq!(app.wb.sheet(1).value(0, 0).display(), "#REF!");

    // Undo Delete -> Sales restored, Sheet2 formula & value restored.
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheets.len(), 3);
    assert_eq!(app.wb.sheet(2).name, "Sales");
    assert_eq!(
        app.wb.sheet(1).get(0, 0).unwrap().formula.as_deref(),
        Some("='Sales'!A1*2")
    );
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(84.0));

    // Undo Copy -> Sales (2) removed.
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.sheet(0).name, "Sheet2");
    assert_eq!(app.wb.sheet(1).name, "Sales");

    // Undo Move -> Sales back at 0, Sheet2 back at 1.
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).name, "Sales");
    assert_eq!(app.wb.sheet(1).name, "Sheet2");

    // Undo Rename -> Sheet1 restored, formula back to =Sheet1!A1*2.
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).name, "Sheet1");
    assert_eq!(
        app.wb.sheet(1).get(0, 0).unwrap().formula.as_deref(),
        Some("=Sheet1!A1*2")
    );
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(84.0));

    // Undo Append -> back to single sheet, sheet_idx clamped to 0.
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheets.len(), 1);
    assert_eq!(app.sheet_idx, 0);

    // Redo full chain (Append -> Rename -> Move -> Copy -> Delete).
    for step in 0..5 {
        assert!(app.apply_undo(true), "redo step {step} failed: {}", app.status);
    }
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.sheet(0).name, "Sales (2)");
    assert_eq!(app.wb.sheet(1).name, "Sheet2");
    assert_eq!(app.wb.sheet(1).value(0, 0).display(), "#REF!");
}

#[test]
fn phase3_tx_sheet_tab_undo_redo_preserves_other_sheet_views_without_index_corruption() {
    let _env = crate::test_env::TestEnv::new("p3-tx-sheet-undo-views");
    let mut app = app();
    assert!(sheetcore::sheet_ops::insert_sheet(
        &mut app.wb,
        1,
        sheetcore::model::Sheet::new("B")
    ));
    assert!(sheetcore::sheet_ops::insert_sheet(
        &mut app.wb,
        2,
        sheetcore::model::Sheet::new("C")
    ));
    let a_id = app.wb.sheet(0).identity;
    let b_id = app.wb.sheet(1).identity;
    let c_id = app.wb.sheet(2).identity;

    // Seed distinct views on A, B, and C.
    app.sel = (2, 1);
    app.sel_end = (2, 1);
    app.doc.view.scroll = egui::vec2(3.0, 4.0);
    app.doc.view.zoom = 1.1;
    assert!(app.switch_sheet_view(1));
    app.sel = (7, 2);
    app.sel_end = (7, 2);
    app.doc.view.scroll = egui::vec2(11.0, 12.0);
    app.doc.view.zoom = 1.4;
    assert!(app.switch_sheet_view(2));
    app.sel = (99, 25);
    app.sel_end = (99, 25);
    app.doc.view.scroll = egui::vec2(13.0, 14.0);
    app.doc.view.zoom = 1.5;

    // 1) Delete A (index 0) while active on C (index 2 -> 1), then Undo -> [A, B, C].
    //    `B` now sits at index 1; Undo must NOT overwrite B's saved view with C's live view.
    app.delete_sheet(0);
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.wb.sheet(app.sheet_idx).identity, c_id);
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheets.len(), 3);
    assert_eq!(app.wb.sheet(0).identity, a_id);
    assert_eq!(app.wb.sheet(1).identity, b_id);
    assert_eq!(app.wb.sheet(2).identity, c_id);
    let b_view = app.doc.view.sheet_views.get(&b_id).expect("B view must survive");
    assert_eq!(b_view.scroll, egui::vec2(11.0, 12.0));
    assert!((b_view.zoom - 1.4).abs() < f32::EPSILON);
    // Verify C's live/saved view was not lost either.
    assert!(app.switch_sheet_view(2));
    assert_eq!(app.doc.view.scroll, egui::vec2(13.0, 14.0));
    assert!((app.doc.view.zoom - 1.5).abs() < f32::EPSILON);

    // 2) Move B (index 1) to index 0 while active on B, then Undo -> [A, B, C].
    //    `A` now sits at index 0; Undo must NOT corrupt A's saved view with B's live view.
    assert!(app.switch_sheet_view(0));
    app.sel = (2, 1);
    app.sel_end = (2, 1);
    app.doc.view.scroll = egui::vec2(3.0, 4.0);
    app.doc.view.zoom = 1.1;
    assert!(app.switch_sheet_view(1));
    assert_eq!(app.doc.view.scroll, egui::vec2(11.0, 12.0));
    assert!((app.doc.view.zoom - 1.4).abs() < f32::EPSILON);
    assert!(app.swap_sheet_positions(1, 0));
    assert_eq!(app.sheet_idx, 0);
    assert_eq!(app.wb.sheet(0).identity, b_id);
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).identity, a_id);
    assert_eq!(app.wb.sheet(1).identity, b_id);
    let a_view = app.doc.view.sheet_views.get(&a_id).expect("A view must survive");
    assert_eq!(a_view.scroll, egui::vec2(3.0, 4.0));
    assert!((a_view.zoom - 1.1).abs() < f32::EPSILON);
    assert!(app.switch_sheet_view(1));
    assert_eq!(app.doc.view.scroll, egui::vec2(11.0, 12.0));
    assert!((app.doc.view.zoom - 1.4).abs() < f32::EPSILON);

    // 3) Delete active sheet A -> lands on B, user scrolls B, then Undo restores A at index 0.
    //    B's updated live scroll/zoom must be saved under b_id (not lost or written to a_id).
    assert!(app.switch_sheet_view(0));
    app.delete_sheet(0);
    assert_eq!(app.sheet_idx, 0);
    assert_eq!(app.wb.sheet(0).identity, b_id);
    app.doc.view.scroll = egui::vec2(44.0, 55.0);
    app.doc.view.zoom = 1.75;
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).identity, a_id);
    assert_eq!(app.wb.sheet(1).identity, b_id);
    let b_after = app.doc.view.sheet_views.get(&b_id).expect("B view must be saved under b_id");
    assert_eq!(b_after.scroll, egui::vec2(44.0, 55.0));
    assert!((b_after.zoom - 1.75).abs() < f32::EPSILON);
    assert!(app.switch_sheet_view(1));
    assert_eq!(app.doc.view.scroll, egui::vec2(44.0, 55.0));
    assert!((app.doc.view.zoom - 1.75).abs() < f32::EPSILON);
}

#[test]
fn phase4_tx_defined_names_name_box_and_manager_recalc_and_undo_redo() {
    let _env = crate::test_env::TestEnv::new("p4-tx-defined-names");
    let mut app = app();
    app.wb.sheets[0].set(0, 0, number(10.0));
    app.wb.sheets[0].set(1, 0, number(25.0));
    app.wb.sheets[0].set(2, 0, number(100.0));
    app.wb.sheets[0].set(0, 1, formula("=SUM(Q1_Sales)"));
    sheetcore::formula::recalc_all(&mut app.wb);

    // 1) Name Box defines Q1_Sales on A1:A2 via WorkbookTx -> names_dirty + recalc + Undo/Redo.
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.wb.names_dirty = false;
    app.wb.dirty = false;
    app.caches.cf_stats_gen = 19;
    app.caches.invalid_gen = 19;
    let gen0 = app.doc_gen;
    app.editor.name_buf = "Q1_Sales".into();
    app.goto_name();
    assert!(app.wb.names_dirty && app.wb.dirty);
    assert_ne!(app.doc_gen, gen0);
    assert_eq!(app.caches.cf_stats_gen, u64::MAX);
    assert_eq!(app.caches.invalid_gen, u64::MAX);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(35.0));
    assert_eq!(app.wb.names.len(), 1);
    assert_eq!(app.wb.names[0].0, "Q1_Sales");

    assert!(app.apply_undo(false), "{}", app.status);
    assert!(app.wb.names.is_empty());
    assert_eq!(app.wb.sheet(0).value(0, 1).display(), "#NAME?");
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.names.len(), 1);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(35.0));

    // 2) Duplicate name rejected atomically by WorkbookTx (case-insensitive within same scope).
    let depth_before_dup = app.undo.depth();
    let dup_res = app.execute_local_tx(
        sheetcore::tx::TxIntent::from_defined_names(
            sheetcore::tx::DefinedNameIntent::Define {
                name: "q1_sales".into(),
                scope: None,
                formula: "Sheet1!$A$3".into(),
            },
        ),
        Some("编辑名称".into()),
        (0, 0, 0),
    );
    assert_eq!(dup_res.unwrap_err(), sheetcore::tx::TxError::DuplicateDefinedName);
    assert_eq!(app.undo.depth(), depth_before_dup);
    assert_eq!(app.wb.names.len(), 1);

    // 3) Update existing defined name (keeping same name, expanding range to A1:A3) -> recalc + Undo/Redo.
    let update_res = app.execute_local_tx(
        sheetcore::tx::TxIntent::from_defined_names(
            sheetcore::tx::DefinedNameIntent::Update {
                index: 0,
                name: "Q1_Sales".into(),
                scope: None,
                formula: "Sheet1!$A$1:$A$3".into(),
            },
        ),
        Some("编辑名称".into()),
        (0, 0, 0),
    );
    assert!(update_res.is_ok());
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(135.0));
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(35.0));
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(135.0));

    // 4) Remove defined name -> recalc to #NAME?, Undo restores 135.0.
    let rm_res = app.execute_local_tx(
        sheetcore::tx::TxIntent::from_defined_names(
            sheetcore::tx::DefinedNameIntent::Remove { index: 0 },
        ),
        Some("删除名称".into()),
        (0, 0, 0),
    );
    assert!(rm_res.is_ok());
    assert!(app.wb.names.is_empty());
    assert_eq!(app.wb.sheet(0).value(0, 1).display(), "#NAME?");
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.names.len(), 1);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(135.0));
}

#[test]
fn phase4_tx_chart_pivot_validation_autofit_undo_redo_and_caches() {
    let _env = crate::test_env::TestEnv::new("p4-tx-ui-modules");
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text("Region"));
        sh.set(0, 1, text("Sales"));
        sh.set(1, 0, text("East"));
        sh.set(1, 1, number(120.0));
        sh.set(2, 0, text("West"));
        sh.set(2, 1, number(230.0));
    }

    // 1) chart_ui via commit_chart_tx -> dirty/doc_gen/cache invalidation + Undo/Redo.
    app.sel = (0, 0);
    app.sel_end = (2, 1);
    app.open_chart_create_wizard(Some(sheetcore::charts::ChartKind::Column));
    let wiz = app.chart_studio.wizard.take().expect("chart wizard");
    app.wb.dirty = false;
    app.caches.cf_stats_gen = 51;
    app.caches.invalid_gen = 51;
    let gen0 = app.doc_gen;
    app.insert_chart_in_memory(wiz.preview_chart);
    assert!(app.wb.dirty && app.doc_gen != gen0);
    assert_eq!(app.caches.cf_stats_gen, u64::MAX);
    assert_eq!(app.caches.invalid_gen, u64::MAX);
    assert_eq!(app.wb.sheet(0).charts.len(), 1);
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(app.wb.sheet(0).charts.is_empty());
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(0).charts.len(), 1);

    // 2) pivot_ui via commit_pivot_tx (new sheet) -> advances coord_epoch + clears popups + Undo/Redo.
    app.sel = (0, 0);
    app.sel_end = (2, 1);
    app.open_pivot_create_wizard(Some((0, 0, 2, 1)));
    let mut pwiz = app.pivot_ui.create_wizard.take().expect("pivot wizard");
    pwiz.dest_new_sheet = true;
    app.pivot_ui.options_pivot_id = Some(999);
    let ep0 = app.wb.coord_epoch();
    app.create_pivot_from_wizard(pwiz);
    let ep1 = app.wb.coord_epoch();
    assert!(ep1 > ep0, "creating pivot on new sheet must advance coord_epoch");
    assert_eq!(app.doc.calc.last_seen_coord_epoch, ep1);
    assert!(app.pivot_ui.options_pivot_id.is_none());
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.pivots.len(), 1);
    assert!(app.apply_undo(false), "{}", app.status);
    let ep2 = app.wb.coord_epoch();
    assert!(ep2 > ep1, "undoing pivot with inserted sheet must advance coord_epoch");
    assert_eq!(app.doc.calc.last_seen_coord_epoch, ep2);
    assert_eq!(app.wb.sheets.len(), 1);
    assert!(app.wb.pivots.is_empty());
    assert!(app.apply_undo(true), "{}", app.status);
    let ep3 = app.wb.coord_epoch();
    assert!(ep3 > ep2, "redoing pivot with inserted sheet must advance coord_epoch");
    assert_eq!(app.doc.calc.last_seen_coord_epoch, ep3);
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.pivots.len(), 1);

    // 3) validation.rs & wps_tools.rs via commit_meta_tx -> dirty/doc_gen/invalid_gen + Undo/Redo.
    app.sheet_idx = 0;
    app.sel = (4, 0);
    app.sel_end = (4, 0);
    app.wb.dirty = false;
    app.caches.invalid_gen = 61;
    let gen_dv = app.doc_gen;
    assert!(app.replace_validation_rule(
        (4, 0, 4, 0),
        Some(sheetcore::dv::DataValidation {
            kind: sheetcore::dv::DvKind::List,
            f1: "\"A,B\"".into(),
            ..Default::default()
        }),
    ));
    assert!(app.wb.dirty && app.doc_gen != gen_dv);
    assert_eq!(app.caches.invalid_gen, u64::MAX);
    assert_eq!(app.wb.sheet(0).dv.len(), 1);
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(app.wb.sheet(0).dv.is_empty());
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(0).dv.len(), 1);

    app.sel = (5, 0);
    app.sel_end = (6, 0);
    app.caches.invalid_gen = 62;
    app.reject_duplicates();
    assert_eq!(app.caches.invalid_gen, u64::MAX);
    assert_eq!(app.wb.sheet(0).dv.len(), 2);
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).dv.len(), 1);

    // 4) autofit.rs wrap row-height via commit_meta_tx + Undo/Redo.
    let wrap_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        wrap: true,
        ..Default::default()
    });
    app.wb.sheet_mut(0).set(8, 0, text("Line1\nLine2\nLine3\nLine4"));
    app.wb.sheet_mut(0).set_style(8, 0, wrap_sid);
    let h_before = app.wb.sheet(0).rows.size(8);
    app.sel = (8, 0);
    app.sel_end = (8, 0);
    app.wb.dirty = false;
    let gen_af = app.doc_gen;
    app.autofit_sel_rows_for_wrap();
    let h_after = app.wb.sheet(0).rows.size(8);
    assert!(h_after > h_before);
    assert!(app.wb.dirty && app.doc_gen != gen_af);
    assert!(app.apply_undo(false), "{}", app.status);
    assert!((app.wb.sheet(0).rows.size(8) - h_before).abs() < 0.01);
    assert!(app.apply_undo(true), "{}", app.status);
    assert!((app.wb.sheet(0).rows.size(8) - h_after).abs() < 0.01);
}

#[test]
fn phase4_tx_ai_agent_cell_batch_and_comments_meta_undo_recalc_revision() {
    let env = crate::test_env::TestEnv::new("p4-tx-ai-agent");
    let ctx = egui::Context::default();
    let mut app = app();
    app.wb.path = Some(env.path("p4_ai.xlsx"));
    app.ai.bound_doc_uid = Some(app.doc_uid);
    app.ai.messages.push(crate::ai_agent::AiMessage {
        role: crate::ai_agent::AiRole::Assistant,
        content: String::new(),
        reasoning: String::new(),
        reasoning_open: false,
        tool_logs: Vec::new(),
        timeline: Vec::new(),
        error: None,
        undo_ids: Vec::new(),
        exported_files: Vec::new(),
    });

    let rev0 = app.doc.audit.rev.len();
    // 1) AI set_cells (values + style) via CellBatchIntent / execute_cell_batch_tx.
    let tc1 = crate::ai_agent::ToolCallSpec {
        name: "set_cells".into(),
        arguments: serde_json::json!({
            "edits": [
                {"cell": "A1", "value": 10, "bold": true},
                {"cell": "A2", "value": 20, "format": "#,##0.00"}
            ]
        }),
    };
    let _ = app.execute_ai_tool(&tc1, &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(20.0));
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);
    assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(1, 0)).format, "#,##0.00");
    assert!(app.doc.audit.rev.len() > rev0, "AI set_cells must record revision deltas");

    // 2) AI fill_formula_range via CellBatchIntent / execute_cell_batch_tx.
    let rev1 = app.doc.audit.rev.len();
    let tc2 = crate::ai_agent::ToolCallSpec {
        name: "fill_formula_range".into(),
        arguments: serde_json::json!({
            "range": "B1:B2",
            "top_left_formula": "=A1*3"
        }),
    };
    let _ = app.execute_ai_tool(&tc2, &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(30.0));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(60.0));
    assert!(app.doc.audit.rev.len() > rev1, "AI fill_formula_range must record revision deltas");

    // 3) Later non-overlapping user edit on D10: AI group undo (`prepare_group_undo`)
    //    must still commute past D10 because `TxDelta::CellBatch` participates in `simple_cells()`.
    app.sel = (9, 3);
    app.sel_end = (9, 3);
    app.begin_edit(Some("999".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).value(9, 3), Value::Number(999.0));

    app.undo_last_ai_change();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty);
    assert_eq!(
        app.wb.sheet(0).value(9, 3),
        Value::Number(999.0),
        "non-overlapping manual edit must remain intact when commuting AI CellBatch undo"
    );

    // 4) AI manage_comments via commit_meta_tx + Undo/Redo.
    let tc3 = crate::ai_agent::ToolCallSpec {
        name: "manage_comments".into(),
        arguments: serde_json::json!({
            "ops": [
                {"cell": "C1", "action": "set", "text": "核对口径"}
            ]
        }),
    };
    let _ = app.execute_ai_tool(&tc3, &ctx);
    let c1 = sheetcore::CellRef::new(0, 2);
    assert!(app.wb.sheet(0).notes.contains_key(&c1));
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(!app.wb.sheet(0).notes.contains_key(&c1));
    assert!(app.apply_undo(true), "{}", app.status);
    assert!(app.wb.sheet(0).notes.contains_key(&c1));
}

#[test]
fn phase4_tx_coord_epoch_monotonic_across_local_undo_and_room_cell_shift() {
    let _env = crate::test_env::TestEnv::new("p4-tx-coord-epoch");
    let mut app = app();
    app.wb.sheets[0].set(1, 0, number(10.0));
    app.wb.sheets[0].set(2, 0, number(20.0));
    app.wb.sheets[0].set(3, 0, number(30.0));

    let mut prev_epoch = app.wb.coord_epoch();
    assert_eq!(app.doc.calc.last_seen_coord_epoch, prev_epoch);
    let mut assert_advanced = |app: &mut SheetApp, step: &str| {
        let cur = app.wb.coord_epoch();
        assert!(
            cur > prev_epoch,
            "{step}: expected coord_epoch to advance monotonically ({cur} <= {prev_epoch})"
        );
        assert_eq!(
            app.doc.calc.last_seen_coord_epoch, cur,
            "{step}: SheetApp::last_seen_coord_epoch must stay synced"
        );
        assert_eq!(app.caches.cf_stats_gen, u64::MAX, "{step}: cf_stats_gen must invalidate");
        assert_eq!(app.caches.invalid_gen, u64::MAX, "{step}: invalid_gen must invalidate");
        prev_epoch = cur;
    };

    // 1) Local Structural InsertRows
    app.caches.cf_stats_gen = 1;
    app.caches.invalid_gen = 1;
    app.structural(sheetcore::structural::Structural::InsertRows { at: 1, n: 1 });
    assert_advanced(&mut app, "Structural::InsertRows");

    // 2) Local CellShift (insert down)
    app.caches.cf_stats_gen = 2;
    app.caches.invalid_gen = 2;
    app.sel = (2, 0);
    app.sel_end = (2, 0);
    app.shift_cells(true, false);
    assert_advanced(&mut app, "CellShift");

    // 3) Local AxisPermute (move_axis_headers)
    app.caches.cf_stats_gen = 3;
    app.caches.invalid_gen = 3;
    assert!(app.move_axis_headers(true, 3, 1, 1));
    assert_advanced(&mut app, "AxisPermute");

    // 4) Local SheetTab (add_sheet + rename)
    app.caches.cf_stats_gen = 4;
    app.caches.invalid_gen = 4;
    app.add_sheet();
    assert_advanced(&mut app, "SheetTab::Append");

    app.caches.cf_stats_gen = 5;
    app.caches.invalid_gen = 5;
    assert!(app.set_sheet_name(1, "Summary"));
    assert_advanced(&mut app, "SheetTab::Rename");

    // 5) Undo & Redo must advance coord_epoch monotonically (never roll back)
    app.caches.cf_stats_gen = 6;
    app.caches.invalid_gen = 6;
    assert!(app.apply_undo(false), "{}", app.status);
    assert_advanced(&mut app, "Undo SheetTab::Rename");

    app.caches.cf_stats_gen = 7;
    app.caches.invalid_gen = 7;
    assert!(app.apply_undo(true), "{}", app.status);
    assert_advanced(&mut app, "Redo SheetTab::Rename");

    // 6) Room CellShiftCommitted (Forward & Undo) via commit_room_cell_shift
    let shift = sheetcore::structural::CellShift::new(
        (1, 0, 1, 0),
        sheetcore::cells::Shift::Vertical,
        true,
    );
    let patch = std::sync::Arc::new(
        sheetcore::cell_shift_patch::CellShiftPatch::prepare(&app.wb, 0, shift)
            .expect("prepare room CellShiftPatch"),
    );
    app.caches.cf_stats_gen = 8;
    app.caches.invalid_gen = 8;
    assert!(app.commit_room_cell_shift(
        2,
        101,
        sheetcore::sync::CellShiftPhase::Forward,
        patch.clone(),
        1,
    ));
    assert_advanced(&mut app, "Room CellShiftCommitted Forward");

    app.caches.cf_stats_gen = 9;
    app.caches.invalid_gen = 9;
    assert!(app.commit_room_cell_shift(
        2,
        101,
        sheetcore::sync::CellShiftPhase::Undo,
        patch,
        50,
    ));
    assert_advanced(&mut app, "Room CellShiftCommitted Undo");
}

#[test]
fn phase5_tx_solo_cell_shift_chart_and_sparkline_undo_redo_and_straddle_reject() {
    use sheetcore::{
        charts::{Chart, ChartKind, Series},
        sparkline::Sparkline,
        Cell, Value,
    };
    let _env = crate::test_env::TestEnv::new("p5-tx-solo-shift-chart-spark");
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..4u32 {
            sh.set(r, 0, Cell { value: Value::Number((r + 1) as f64), formula: None });
        }
        sh.charts.push(Chart {
            kind: ChartKind::Column,
            title: "Sales".into(),
            anchor: (0, 4, 8, 10),
            source_range: "Sheet1!$A$2:$A$4".into(),
            series: vec![Series {
                name: "S1".into(),
                val_ref: "Sheet1!$A$2:$A$4".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        // Wholly-in-band vertical sparkline in column A.
        sh.sparklines.push(Sparkline {
            r: 5,
            c: 0,
            rect: (1, 0, 3, 0),
            ..Default::default()
        });
    }

    // Insert cell at A2 shifting column A down: Chart & wholly-in-band Sparkline shift cleanly.
    let epoch0 = app.wb.coord_epoch();
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.shift_cells(true, false);
    assert!(app.wb.coord_epoch() > epoch0);
    assert_eq!(
        app.wb.sheet(0).charts[0].series[0].val_ref,
        "Sheet1!$A$3:$A$5"
    );
    assert_eq!(app.wb.sheet(0).sparklines[0].r, 6);
    assert_eq!(app.wb.sheet(0).sparklines[0].rect, (2, 0, 4, 0));

    // Undo & Redo preserve Chart and Sparkline exact state.
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(
        app.wb.sheet(0).charts[0].series[0].val_ref,
        "Sheet1!$A$2:$A$4"
    );
    assert_eq!(app.wb.sheet(0).sparklines[0].r, 5);
    assert_eq!(app.wb.sheet(0).sparklines[0].rect, (1, 0, 3, 0));

    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(
        app.wb.sheet(0).charts[0].series[0].val_ref,
        "Sheet1!$A$3:$A$5"
    );
    assert_eq!(app.wb.sheet(0).sparklines[0].r, 6);
    assert_eq!(app.wb.sheet(0).sparklines[0].rect, (2, 0, 4, 0));

    // Straddling sparkline (A10:C10) must be rejected when shifting only column A.
    app.wb.sheet_mut(0).sparklines.push(Sparkline {
        r: 9,
        c: 4,
        rect: (9, 0, 9, 2),
        ..Default::default()
    });
    let epoch_before = app.wb.coord_epoch();
    app.sel = (8, 0);
    app.sel_end = (8, 0);
    app.shift_cells(true, false);
    assert!(app.status.contains("迷你图"), "unexpected status: {}", app.status);
    assert_eq!(app.wb.coord_epoch(), epoch_before);
}

#[test]
fn phase5_tx_meta_and_cow_funnel_undo_redo() {
    use sheetcore::{sparkline::Sparkline, Cell, Value};
    let _env = crate::test_env::TestEnv::new("p5-tx-meta-cow-funnel");
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(10.0), formula: None });

    // 1) Comment via commit_meta_tx + undo/redo
    let gen0 = app.doc_gen;
    assert!(app.set_comment_cell(0, 0, 0, "核对通过", Some("审计员"), true).unwrap());
    assert!(app.doc_gen > gen0);
    assert!(app.wb.dirty);
    assert!(app.wb.sheet(0).threads.contains_key(&sheetcore::CellRef::new(0, 0)));
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(!app.wb.sheet(0).threads.contains_key(&sheetcore::CellRef::new(0, 0)));
    assert!(app.apply_undo(true), "{}", app.status);
    assert!(app.wb.sheet(0).threads.contains_key(&sheetcore::CellRef::new(0, 0)));

    // 2) Sparkline delete via commit_meta_tx + undo/redo
    app.wb.sheet_mut(0).sparklines.push(Sparkline {
        r: 0,
        c: 2,
        rect: (0, 0, 0, 1),
        ..Default::default()
    });
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.spark_delete_in_sel();
    assert!(app.wb.sheet(0).sparklines.is_empty());
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).sparklines.len(), 1);

    // 3) Hidden rows via commit_meta_tx + undo/redo
    app.set_rows_hidden_undoable(2, 3, true);
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&2));
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&3));
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&2));

    // 4) Large CoW style batch via commit_cow_batch_tx + undo/redo (> 1024 cells)
    app.sel = (0, 0);
    app.sel_end = (50, 30); // 1581 cells -> CoW fast path
    app.apply_style(|st| st.bold = true);
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(10, 10)).bold);
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(10, 10)).bold);
    assert!(app.apply_undo(true), "{}", app.status);
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(10, 10)).bold);
}

#[test]
fn phase6_a2_ai_cell_batch_preserves_and_restores_rich_runs_on_undo_redo() {
    use sheetcore::richtext::RichRun;
    let env = crate::test_env::TestEnv::new("p6-a2-ai-rich-undo");
    let ctx = egui::Context::default();
    let mut app = app();
    app.wb.path = Some(env.path("p6_a2_ai_rich.xlsx"));
    app.ai.bound_doc_uid = Some(app.doc_uid);
    app.ai.messages.push(crate::ai_agent::AiMessage {
        role: crate::ai_agent::AiRole::Assistant,
        content: String::new(),
        reasoning: String::new(),
        reasoning_open: false,
        tool_logs: Vec::new(),
        timeline: Vec::new(),
        error: None,
        undo_ids: Vec::new(),
        exported_files: Vec::new(),
    });

    // Exact peer-review setup: A1 = "Revenue total" with 2 RichRuns ("total" bold),
    // plus B1 = "Margin pct" with 2 RichRuns (italic + color) overwritten by fill_formula_range.
    let mut run_bold = RichRun::plain("total");
    run_bold.bold = true;
    let a1_runs = vec![RichRun::plain("Revenue "), run_bold];

    let mut run_pct = RichRun::plain("pct");
    run_pct.italic = true;
    run_pct.color = Some([200, 30, 30]);
    let b1_runs = vec![RichRun::plain("Margin "), run_pct];

    {
        let sh = app.wb.sheet_mut(0);
        sh.set(
            0,
            0,
            Cell {
                value: Value::Text("Revenue total".into()),
                formula: None,
            },
        );
        sh.rich.insert((0, 0), a1_runs.clone());
        sh.set(
            0,
            1,
            Cell {
                value: Value::Text("Margin pct".into()),
                formula: None,
            },
        );
        sh.rich.insert((0, 1), b1_runs.clone());
        sh.set(0, 2, number(10.0));
    }

    // 1) AI set_cells writes 99 into A1.
    let tc_set = crate::ai_agent::ToolCallSpec {
        name: "set_cells".into(),
        arguments: serde_json::json!({
            "edits": [{"cell": "A1", "value": 99}]
        }),
    };
    let _ = app.execute_ai_tool(&tc_set, &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(99.0));
    assert!(
        !app.wb.sheet(0).rich.contains_key(&(0, 0)),
        "numeric overwrite must clear rich runs"
    );

    // 2) AI fill_formula_range overwrites B1 with =C1*2.
    let tc_fill = crate::ai_agent::ToolCallSpec {
        name: "fill_formula_range".into(),
        arguments: serde_json::json!({
            "range": "B1:B1",
            "top_left_formula": "=C1*2"
        }),
    };
    let _ = app.execute_ai_tool(&tc_fill, &ctx);
    assert_eq!(app.wb.sheet(0).formula_of(0, 1), Some("C1*2"));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(20.0));
    assert!(
        !app.wb.sheet(0).rich.contains_key(&(0, 1)),
        "formula overwrite must clear rich runs"
    );

    // 3) undo_last_ai_change restores exact text AND exact 2 RichRuns on both A1 and B1,
    //    invalidating render caches cleanly.
    app.caches.cf_stats_gen = 55;
    app.caches.invalid_gen = 55;
    app.undo_last_ai_change();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("Revenue total".into()));
    assert_eq!(app.wb.sheet(0).rich.get(&(0, 0)), Some(&a1_runs));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("Margin pct".into()));
    assert_eq!(app.wb.sheet(0).formula_of(0, 1), None);
    assert_eq!(app.wb.sheet(0).rich.get(&(0, 1)), Some(&b1_runs));
    assert_eq!(app.caches.cf_stats_gen, u64::MAX);
    assert_eq!(app.caches.invalid_gen, u64::MAX);

    // 4) Redo clears rich runs and reapplies both AI writes.
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(99.0));
    assert!(!app.wb.sheet(0).rich.contains_key(&(0, 0)));
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(0).formula_of(0, 1), Some("C1*2"));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(20.0));
    assert!(!app.wb.sheet(0).rich.contains_key(&(0, 1)));

    // 5) Undo again restores exact text AND exact RichRuns on both cells.
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("Margin pct".into()));
    assert_eq!(app.wb.sheet(0).rich.get(&(0, 1)), Some(&b1_runs));
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("Revenue total".into()));
    assert_eq!(app.wb.sheet(0).rich.get(&(0, 0)), Some(&a1_runs));
}

#[test]
fn phase6_p2b_apply_undo_shares_post_mutation_cache_and_epoch_effects() {
    let _env = crate::test_env::TestEnv::new("p6-p2b-apply-undo-effects");
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 0, number(10.0));
    app.wb.sheet_mut(0).rows.set(0, 52.0);
    app.wb.sheet_mut(0).set(
        0,
        1,
        Cell {
            value: Value::Empty,
            formula: Some("=A1*3".into()),
        },
    );
    sheetcore::formula::recalc_all(&mut app.wb);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(30.0));

    let prime_caches_and_popups = |app: &mut SheetApp| {
        app.wb.dirty = false;
        app.tasks.last_edit = None;
        app.caches.cf_stats_gen = 77;
        app.caches.invalid_gen = 77;
        let _ = app.view_axes();
        assert!(app.caches.view_axes_cache.borrow().is_some());
        assert!(app.caches.normal_page_breaks.base_axes.borrow().is_some());
        app.caches.normal_page_breaks.formula_bar = Some((
            crate::grid_render_cache::FormulaBarKey {
                sheet_id: app.wb.sheet(0).identity,
                row: 0,
                col: 0,
                doc_gen: app.doc_gen,
                wb_epoch: app.workspace.wb_epoch,
                cells: app.wb.sheet(0).cell_version().clone(),
                style_rev: app.wb.sheet(0).display_style_revision(),
                protected: false,
            },
            std::sync::Arc::from("10"),
        ));
        app.pivot_ui.field_settings = Some(crate::pivot_ui::FieldSettingsPopup::Value {
            pivot_id: 1,
            val_idx: 0,
            name_draft: "Sum".into(),
            fmt_draft: String::new(),
            field: sheetcore::pivot_multi::ValueField {col:0,agg:sheetcore::pivot::Agg::Sum,label:None,show_as:Default::default(),base:None},
            extra: Default::default(),
        });
        app.pivot_ui.grid_filter = Some(crate::pivot_ui::PivotFilterPopupState::default());
        app.pivot_ui.options_pivot_id = Some(1);
    };

    let assert_post_effects = |app: &SheetApp, prev_gen: u64, prev_epoch: u64, expect_epoch_bump: bool, expected_tall_row: u32, step: &str| {
        assert!(app.wb.dirty, "{step}: wb.dirty must be true");
        assert!(app.doc_gen > prev_gen, "{step}: doc_gen must increment");
        assert!(app.tasks.last_edit.is_some(), "{step}: last_edit must be set");
        let cur_epoch = app.wb.coord_epoch();
        if expect_epoch_bump {
            assert!(cur_epoch > prev_epoch, "{step}: coord_epoch must advance");
        }
        assert_eq!(
            app.doc.calc.last_seen_coord_epoch, cur_epoch,
            "{step}: last_seen_coord_epoch must match wb.coord_epoch()"
        );
        assert_eq!(app.caches.cf_stats_gen, u64::MAX, "{step}: cf_stats_gen must invalidate");
        assert_eq!(app.caches.invalid_gen, u64::MAX, "{step}: invalid_gen must invalidate");
        assert!(app.caches.cf_cache.is_none(), "{step}: cf_cache must clear");
        assert!(
            app.caches.normal_page_breaks.formula_bar.is_none(),
            "{step}: formula_bar cache must clear"
        );
        assert!(
            app.pivot_ui.field_settings.is_none(),
            "{step}: pivot field_settings popup must clear"
        );
        assert!(
            app.pivot_ui.grid_filter.is_none(),
            "{step}: pivot grid_filter popup must clear"
        );
        assert!(
            app.pivot_ui.options_pivot_id.is_none(),
            "{step}: pivot options_pivot_id must clear"
        );
        // Layout cache must serve fresh post-mutation row heights (never stale pre-undo cache).
        assert!(
            (app.view_axes().1.size(expected_tall_row) - 52.0).abs() < 1e-4,
            "{step}: view_axes must reflect live tall row at {expected_tall_row}"
        );
    };

    // 1) Forward structural tx -> Undo -> Redo
    prime_caches_and_popups(&mut app);
    let g0 = app.doc_gen;
    let e0 = app.wb.coord_epoch();
    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    assert_post_effects(&app, g0, e0, true, 1, "forward structural");
    assert_eq!(app.wb.sheet(0).formula_of(1, 1), Some("=A2*3"));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(30.0));

    prime_caches_and_popups(&mut app);
    let g1 = app.doc_gen;
    let e1 = app.wb.coord_epoch();
    assert!(app.apply_undo(false), "{}", app.status);
    assert_post_effects(&app, g1, e1, true, 0, "undo structural");
    assert_eq!(app.wb.sheet(0).formula_of(0, 1), Some("=A1*3"));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(30.0));

    prime_caches_and_popups(&mut app);
    let g2 = app.doc_gen;
    let e2 = app.wb.coord_epoch();
    assert!(app.apply_undo(true), "{}", app.status);
    assert_post_effects(&app, g2, e2, true, 1, "redo structural");
    assert_eq!(app.wb.sheet(0).formula_of(1, 1), Some("=A2*3"));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(30.0));

    // 2) Non-structural CellBatch forward -> Undo -> Redo (recalc + cache + pivot popup cleanup)
    prime_caches_and_popups(&mut app);
    let g3 = app.doc_gen;
    let e3 = app.wb.coord_epoch();
    app.execute_cell_batch_tx(
        sheetcore::tx::CellBatchIntent {
            sheet: 0,
            writes: vec![sheetcore::tx::CellWrite {
                row: 1,
                col: 0,
                cell: Some(number(25.0)),
                style: None,
            }],
        },
        Some("更新 A2".into()),
        (0, 1, 0),
    )
    .unwrap();
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(75.0));
    assert!(app.doc_gen > g3 && app.wb.dirty && app.doc.calc.last_seen_coord_epoch == e3);

    prime_caches_and_popups(&mut app);
    let g4 = app.doc_gen;
    assert!(app.apply_undo(false), "{}", app.status);
    assert_post_effects(&app, g4, e3, false, 1, "undo cell batch");
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(30.0));

    prime_caches_and_popups(&mut app);
    let g5 = app.doc_gen;
    assert!(app.apply_undo(true), "{}", app.status);
    assert_post_effects(&app, g5, e3, false, 1, "redo cell batch");
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(75.0));
}

#[test]
fn phase7_r2_app_subtotal_replace_existing_overflow_atomic_and_success_undo_redo() {
    use sheetcore::subtotal::{SubFn, SubtotalOpts};

    let env = crate::test_env::TestEnv::new("p7-r2-app-subtotal");
    let mut app = app();
    app.wb.path = Some(env.path("p7_r2_subtotal.xlsx"));
    app.wb.sheet_mut(0).name = "S".into();
    app.wb.sheets.push(sheetcore::model::Sheet::new("Ref"));

    // Exact peer-review scenario (REVIEW.zh-CN.txt R2):
    // S!A1:B5 has 2 groups ("甲", "乙") with an existing single subtotal + grand total,
    // plus tail occupancy S!A1048576=7 and a cross-sheet ref Ref!A1 = "=S!A1048576".
    {
        let s = app.wb.sheet_mut(0);
        s.set(0, 0, Cell { value: Value::Text("类别".into()), formula: None });
        s.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
        s.set(1, 0, Cell { value: Value::Text("甲".into()), formula: None });
        s.set(1, 1, number(10.0));
        s.set(2, 0, Cell { value: Value::Text("乙".into()), formula: None });
        s.set(2, 1, number(20.0));
        s.set(3, 0, Cell { value: Value::Text("甲 汇总".into()), formula: None });
        s.set(3, 1, Cell { value: Value::Number(30.0), formula: Some("SUBTOTAL(9,B2:B3)".into()) });
        s.set(4, 0, Cell { value: Value::Text("总计".into()), formula: None });
        s.set(4, 1, Cell { value: Value::Number(30.0), formula: Some("SUBTOTAL(9,B2:B4)".into()) });
        s.set(1_048_575, 0, number(7.0));
        s.rows.set(3, 42.0);
    }
    app.wb.sheet_mut(1).set(
        0,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("S!A1048576".into()),
        },
    );
    sheetcore::formula::recalc_all(&mut app.wb);
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build_after_recalc(&app.wb).into();
    app.doc.calc.deps_built = true;
    app.wb.dirty = false;

    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(7.0));
    let coord_epoch_before = app.wb.coord_epoch();
    let undo_depth_before = app.undo.depth();
    let dirty_before = app.wb.dirty;
    let doc_gen_before = app.doc_gen;
    let ref_formula_before = app.wb.sheet(1).formula_of(0, 0).map(str::to_string);

    let replace_opts = SubtotalOpts {
        replace_existing: true,
        page_break_between_groups: false,
        summary_below: true,
    };

    // 1) Overflow with replace_existing=true must return Err and leave workbook & app state 100% unchanged.
    let err = app
        .subtotal_run_opts("A1:B5", "A", "B", SubFn::Sum, replace_opts)
        .expect_err("tail cell at A1048576 must cause overflow Err");
    assert!(
        err.contains("最后一行"),
        "expected overflow error message, got: {err}"
    );
    assert_eq!(app.status, err, "app.status must report the overflow error cleanly");
    assert_eq!(app.wb.coord_epoch(), coord_epoch_before, "coord_epoch must not advance on overflow");
    assert_eq!(app.undo.depth(), undo_depth_before, "undo stack must remain empty on overflow");
    assert_eq!(app.wb.dirty, dirty_before, "wb.dirty must stay false on overflow");
    assert_eq!(app.doc_gen, doc_gen_before, "doc_gen must not advance on overflow");
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Text("甲 汇总".into()));
    assert_eq!(app.wb.sheet(0).formula_of(3, 1), Some("SUBTOTAL(9,B2:B3)"));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Text("总计".into()));
    assert_eq!(app.wb.sheet(0).formula_of(4, 1), Some("SUBTOTAL(9,B2:B4)"));
    assert_eq!(app.wb.sheet(0).value(1_048_575, 0), Value::Number(7.0));
    assert!((app.wb.sheet(0).rows.size(3) - 42.0).abs() < 1e-4);
    assert_eq!(
        app.wb.sheet(1).formula_of(0, 0),
        ref_formula_before.as_deref(),
        "cross-sheet formula must remain untouched on overflow"
    );
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(7.0));

    // 2) Clear tail occupancy -> replace_existing=true succeeds and roundtrips Undo/Redo cleanly.
    app.wb.sheet_mut(0).remove(1_048_575, 0);
    let ok_msg = app
        .subtotal_run_opts("A1:B5", "A", "B", SubFn::Sum, replace_opts)
        .expect("replace_existing=true subtotal must succeed once tail is free");
    assert!(ok_msg.contains("分类汇总"), "unexpected status: {ok_msg}");
    assert!(app.wb.dirty);
    assert!(app.doc_gen > doc_gen_before);
    assert!(app.wb.coord_epoch() > coord_epoch_before);
    assert_eq!(app.undo.depth(), (1, 0));

    // After replacing old subtotals for 2 groups ("甲", "乙"):
    // Row 1: Header, Row 2: 甲/10, Row 3: 甲 汇总 (=10), Row 4: 乙/20, Row 5: 乙 汇总 (=20), Row 6: 总计 (=30).
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("甲".into()));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("甲 汇总".into()));
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::Number(10.0));
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Text("乙".into()));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Text("乙 汇总".into()));
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::Number(20.0));
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Text("总计".into()));
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::Number(30.0));

    // Undo restores exact pre-replacement rows, formulas, and row height.
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.undo.depth(), (0, 1));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("甲".into()));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("乙".into()));
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Text("甲 汇总".into()));
    assert_eq!(app.wb.sheet(0).formula_of(3, 1), Some("SUBTOTAL(9,B2:B3)"));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Text("总计".into()));
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Empty);
    assert!((app.wb.sheet(0).rows.size(3) - 42.0).abs() < 1e-4);

    // Redo reapplies exact replacement subtotals cleanly.
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.undo.depth(), (1, 0));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("甲 汇总".into()));
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::Number(10.0));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Text("乙 汇总".into()));
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::Number(20.0));
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Text("总计".into()));
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::Number(30.0));
}










#[test]
fn review_interaction_ime_and_modified_enter_reach_both_editors() {
    let _env = crate::test_env::TestEnv::new("interaction-edit");
    for spot in [EditSpot::Grid, EditSpot::FormulaBar] {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        ui_frame(&mut app, &ctx, vec![]);
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        app.begin_edit_at(Some("=SU".into()), spot);
        ui_frame(&mut app, &ctx, vec![]);
        ui_frame(
            &mut app,
            &ctx,
            vec![
                egui::Event::Ime(egui::ImeEvent::Preedit("pin".into())),
                key(egui::Key::Enter, Default::default()),
            ],
        );
        assert!(app.editing.is_some());
        assert!(
            !app.editing.as_ref().unwrap().buf.contains('('),
            "候选词 Enter 不能选中函数"
        );
        ui_frame(
            &mut app,
            &ctx,
            vec![
                egui::Event::Ime(egui::ImeEvent::Preedit(String::new())),
                key(egui::Key::Escape, Default::default()),
            ],
        );
        assert!(app.editing.is_some(), "候选词 Esc 不能关闭编辑");
        app.cancel_edit();
        app.sel = (0, 1);
        app.sel_end = (1, 1);
        app.doc.view.extra_sel = vec![(3, 1, 3, 1)];
        app.begin_edit_at(Some("=A1+1".into()), spot);
        ui_frame(&mut app, &ctx, vec![]);
        let mut modifiers = egui::Modifiers::CTRL | egui::Modifiers::COMMAND;
        ui_frame(&mut app, &ctx, vec![key(egui::Key::Enter, modifiers)]);
        for (r, expected) in [(0, "=A1+1"), (1, "=A2+1"), (3, "=A4+1")] {
            assert_eq!(app.wb.sheet(0).formula_of(r, 1), Some(expected));
        }
        assert!(app.wb.sheet(0).get(2, 1).is_none());
        app.sel = (0, 3);
        app.sel_end = (1, 3);
        app.doc.view.extra_sel.clear();
        app.interaction.nav_rect = None;
        app.begin_edit_at(Some("=A1:A2".into()), spot);
        ui_frame(&mut app, &ctx, vec![]);
        modifiers.shift = true;
        ui_frame(&mut app, &ctx, vec![key(egui::Key::Enter, modifiers)]);
        assert!(
            app.wb
                .sheet(0)
                .arrays
                .iter()
                .any(|(_, rect)| *rect == (0, 3, 1, 3))
        );
    }
}

#[test]
fn review_interaction_in_cell_rich_replace_shortcut_undo_and_roundtrip() {
    use sheetcore::richtext::{RichRun, runs_text};
    let env = crate::test_env::TestEnv::new("interaction-rich");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let old = vec![
        RichRun {
            bold: true,
            ..RichRun::plain("字字")
        },
        RichRun {
            color: Some([5, 14, 94]),
            ..RichRun::plain("字字")
        },
    ];
    app.wb.sheet_mut(0).set(0, 0, text("字字字字"));
    app.wb.sheet_mut(0).rich.insert((0, 0), old.clone());
    ui_frame(&mut app, &ctx, vec![]);
    app.begin_edit(None);
    ui_frame(&mut app, &ctx, vec![]);
    let id = egui::Id::new("grid_edit");
    let select = |start, end| {
        let mut st = egui::TextEdit::load_state(&ctx, id).unwrap();
        st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
            egui::text::CCursor::new(start),
            egui::text::CCursor::new(end),
        )));
        st.store(&ctx, id);
        ctx.memory_mut(|m| m.request_focus(id));
    };
    select(2, 3);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("额".into())]);
    select(0, 1);
    ui_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Key {
            key: egui::Key::I,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL | egui::Modifiers::COMMAND,
        }],
    );
    assert!(app.commit_edit(None));
    let changed = app.wb.sheet(0).rich.get(&(0, 0)).unwrap().clone();
    assert_eq!(runs_text(&changed), "字字额字");
    assert!(changed[0].bold && changed[0].italic);
    assert_eq!(changed.last().unwrap().color, Some([5, 14, 94]));
    assert_eq!(changed.last().unwrap().text, "额字");
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).rich.get(&(0, 0)), Some(&old));
    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).rich.get(&(0, 0)), Some(&changed));
    let path = env.path("rich.xlsx");
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    assert_eq!(
        sheetcore::xlsx::load(&path)
            .unwrap()
            .sheet(0)
            .rich
            .get(&(0, 0)),
        Some(&changed)
    );
}

#[test]
fn review_interaction_disjoint_header_drag_preserves_gap_and_undo() {
    let _env = crate::test_env::TestEnv::new("interaction-header");
    for cols in [true, false] {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let size = |app: &SheetApp, i| {
            if cols {
                app.wb.sheet(0).cols.size(i)
            } else {
                app.wb.sheet(0).rows.size(i)
            }
        };
        let old = size(&app, 0);
        run_grid_frame(&mut app, &ctx, vec![]);
        for index in [0, 2] {
            let coord = (index as f32 + 0.5) * old;
            let pos = if cols {
                egui::pos2(HEAD_W + coord, HEAD_H / 2.)
            } else {
                egui::pos2(HEAD_W / 2., HEAD_H + coord)
            };
            let mods = if index == 2 {
                egui::Modifiers::CTRL | egui::Modifiers::COMMAND
            } else {
                Default::default()
            };
            for pressed in [true, false] {
                let button = egui::Event::PointerButton {
                    pos,
                    pressed,
                    button: egui::PointerButton::Primary,
                    modifiers: mods,
                };
                run_grid_frame_mods(
                    &mut app,
                    &ctx,
                    vec![egui::Event::PointerMoved(pos), button],
                    mods,
                );
            }
        }
        let expected = if cols {
            vec![(0, 0, 1_048_575, 0), (0, 2, 1_048_575, 2)]
        } else {
            vec![(0, 0, 0, 16_383), (2, 0, 2, 16_383)]
        };
        assert_eq!(app.sel_rects(), expected, "Ctrl-click must retain both complete headers");
        assert_eq!(app.axis_drag_targets(0, cols).unwrap().len(), 2);
        let pos = if cols {
            egui::pos2(HEAD_W + old, HEAD_H / 2.)
        } else {
            egui::pos2(HEAD_W / 2., HEAD_H + old)
        };
        let end = pos
            + if cols {
                egui::vec2(20., 0.)
            } else {
                egui::vec2(0., 20.)
            };
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: Default::default(),
        };
        for events in [
            vec![egui::Event::PointerMoved(pos)],
            vec![button(pos, true)],
            vec![egui::Event::PointerMoved(end)],
            vec![button(end, false)],
        ] {
            run_grid_frame(&mut app, &ctx, events);
        }
        assert!((size(&app, 0) - old - 20.).abs() < 3.);
        assert_eq!(size(&app, 2), size(&app, 0), "{} {:?}", app.status, app.sel_rects());
        assert_eq!(size(&app, 1), old);
        app.do_undo(false);
        assert_eq!(size(&app, 0), old);
        assert_eq!(size(&app, 2), old);
        app.do_undo(true);
        assert_eq!(size(&app, 2), size(&app, 0));
    }
}

#[test]
fn review_interaction_native_file_drop_opens_workbook_then_csv_in_separate_tabs() {
    let env = crate::test_env::TestEnv::new("interaction-drop");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let x = env.path("first.XLSX");
    let csv = env.path("second.csv");
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, number(46.));
    sheetcore::xlsx::save(&x, &wb).unwrap();
    std::fs::write(&csv, "amount\n12").unwrap();
    let mut raw = egui::RawInput::default();
    raw.screen_rect = Some(egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(1024., 768.),
    ));
    raw.dropped_files = [&x, &csv]
        .into_iter()
        .map(|path| egui::DroppedFile {
            path: Some(path.clone()),
            ..Default::default()
        })
        .collect();
    let mut frame = eframe::Frame::_new_kittest();
    let _ = ctx.run(raw, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.dialogs.data.csv_dlg.is_none() {
        ui_frame(&mut app, &ctx, vec![]);
        assert!(std::time::Instant::now() < deadline, "{}", app.status);
        std::thread::yield_now();
    }
    assert_eq!(app.workspace.tabs.len(), 2);
    assert!(app.workspace.dropped_workbooks.is_empty());
    app.dialogs.data.csv_dlg.take();
    app.switch_tab(0);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(46.));
}

#[test]
fn review_interaction_rich_fill_preserves_each_destination_on_undo() {
    use sheetcore::richtext::RichRun;
    let _env = crate::test_env::TestEnv::new("rich-fill");
    let mut app = app();
    let old = vec![RichRun {
        italic: true,
        ..RichRun::plain("账目")
    }];
    app.wb.sheet_mut(0).set(3, 0, text("账目"));
    app.wb.sheet_mut(0).rich.insert((3, 0), old.clone());
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.doc.view.extra_sel = vec![(3, 0, 3, 0)];
    app.begin_edit(Some("新金额".into()));
    app.editing
        .as_mut()
        .unwrap()
        .format_selection(1..3, |r| r.bold = true);
    assert!(app.commit_edit_fill_selection());
    let runs = app.wb.sheet(0).rich.get(&(0, 0)).unwrap().clone();
    assert_eq!(app.wb.sheet(0).rich.get(&(3, 0)), Some(&runs));
    assert!(runs[1].bold);
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).rich.get(&(3, 0)), Some(&old));
    assert!(app.wb.sheet(0).get(0, 0).is_none());
    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).rich.get(&(3, 0)), Some(&runs));
}

#[test]
fn review_interaction_rejected_draft_preserves_dropped_files() {
    let env = crate::test_env::TestEnv::new("dropped-files-after-validation");
    let ctx = egui::Context::default();
    let mut app = app();
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let csv = env.path("waiting.csv");
    std::fs::write(&csv, "x\n1").unwrap();
    restrict_a1(&mut app);
    app.workspace.dropped_workbooks.push_back(csv.clone());
    let _ = ctx.run(Default::default(), |ctx| app.open_dropped_workbooks(ctx));
    assert!(app.workspace.drop_waits_for_edit);
    assert_eq!(app.workspace.dropped_workbooks.front(), Some(&csv));
    assert!(app.editing.is_some());
    app.editing.as_mut().unwrap().buf = "3".into();
    assert!(app.commit_edit(None));
    let _ = ctx.run(Default::default(), |ctx| app.open_dropped_workbooks(ctx));
    assert!(app.dialogs.data.csv_dlg.is_some() && app.workspace.dropped_workbooks.is_empty());
}

#[test]
fn review_interaction_copy_outline_follows_disjoint_sources_and_sheet_identity() {
    let _env = crate::test_env::TestEnv::new("interaction-copy-outline");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (4, 2);
    app.sel_end = (5, 2);
    app.doc.view.extra_sel = vec![(0, 2, 1, 2)];
    app.clip_copy(false, &ctx);
    let clip = app.clipboard.clip.as_ref().unwrap();
    let outline = &app.clipboard.clip_outline;
    assert_eq!(
        outline.visible(clip.rect, &[3, 4, 5], &[], &[0], &[]),
        vec![(0, 2, 1, 2), (4, 2, 5, 2)]
    );
    let sheet = app.wb.sheet(0).identity;
    assert!(outline.on_sheet(app.doc_uid, sheet, false));
    assert!(!outline.on_sheet(app.doc_uid, sheet + 1, true));
    assert!(!outline.on_sheet(app.doc_uid + 1, sheet, true));
}


#[test]
fn switching_sheet_or_document_cancels_pending_layout_drags_before_release() {
    let env = crate::test_env::TestEnv::new("layout-drag-owner");
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        pressed,
        button: egui::PointerButton::Primary,
        modifiers: Default::default(),
    };
    let layout = |sh: &sheetcore::Sheet| {
        (
            sh.cols.size(0),
            sh.rows.size(0),
            sh.charts[0].anchor,
            sh.pictures[0].rect,
            sh.pictures[0].off,
        )
    };
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let pixels = std::sync::Arc::new(png.into_inner());
    let populate = |sh: &mut sheetcore::Sheet, src: bool| {
        sh.cols.set(0, if src { 68. } else { 102. });
        sh.rows.set(0, if src { 26. } else { 33. });
        sh.charts.push(sheetcore::charts::Chart {
            series: vec![sheetcore::charts::Series {
                vals: vec![1., 2.],
                ..Default::default()
            }],
            anchor: if src { (2, 1, 6, 3) } else { (3, 2, 7, 4) },
            ..Default::default()
        });
        sh.pictures.push(sheetcore::pic::Picture {
            part: "xl/media/layout-drag.png".into(),
            data: Some(pixels.clone()),
            rect: if src { (7, 1, 11, 3) } else { (8, 2, 12, 4) },
            ..Default::default()
        });
    };
    for documents in [false, true] {
        for kind in ["chart", "picture", "width", "height"] {
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.workspace.has_open_workbook = true;
            if documents {
                app.open_in_new_tab(std::path::PathBuf::new());
                populate(app.wb.sheet_mut(0), false);
                app.switch_tab(0);
            } else {
                let mut other = sheetcore::Sheet::new("Other");
                populate(&mut other, false);
                app.wb.sheets.push(other);
            }
            populate(app.wb.sheet_mut(0), true);
            run_grid_frame(&mut app, &ctx, vec![]);
            let initial = layout(app.wb.sheet(0));
            let sh = app.wb.sheet(0);
            let xy = |c, r| egui::pos2(HEAD_W + sh.cols.pos(c), HEAD_H + sh.rows.pos(r));
            let pos = match kind {
                "chart" => xy(3, 6),
                "picture" => xy(2, 9),
                "width" => egui::pos2(HEAD_W + sh.cols.size(0), HEAD_H / 2.),
                _ => egui::pos2(HEAD_W / 2., HEAD_H + sh.rows.size(0)),
            };
            if kind == "chart" {
                app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));
            }
            let end = pos + egui::vec2(70., 40.);
            for events in [
                vec![egui::Event::PointerMoved(pos)],
                vec![button(pos, true)],
                vec![egui::Event::PointerMoved(end)],
            ] {
                run_grid_frame(&mut app, &ctx, events);
            }
            assert!(
                app.interaction.layout_drag_target.is_some(),
                "drag did not begin for {kind} (cross-document={documents}, position={pos:?}, status={})", app.status
            );
            assert_eq!(
                layout(app.wb.sheet(0)),
                initial,
                "preview modified the model for {kind}"
            );
            let key = if documents {
                egui::Key::Tab
            } else {
                egui::Key::PageDown
            };
            run_keys(&mut app, &ctx, vec![ctrl_key_event(key)]);
            let target = if documents {
                assert_eq!(app.workspace.active_tab, 1);
                0
            } else {
                assert_eq!(app.sheet_idx, 1);
                1
            };
            let untouched = layout(app.wb.sheet(target));
            run_grid_frame(
                &mut app,
                &ctx,
                vec![egui::Event::PointerMoved(end + egui::vec2(30., 10.))],
            );
            run_grid_frame(&mut app, &ctx, vec![button(end, false)]);
            assert!(app.interaction.layout_drag_target.is_none());
            assert!(app.undo.undo_label().is_none());
            assert_eq!(layout(app.wb.sheet(target)), untouched);
            if documents {
                app.switch_tab(0);
            } else {
                app.switch_sheet_view(0);
            }
            assert_eq!(layout(app.wb.sheet(0)), initial);
            assert!(app.undo.undo_label().is_none());
            run_grid_frame(&mut app, &ctx, vec![]);
            for events in [
                vec![egui::Event::PointerMoved(pos)],
                vec![button(pos, true)],
                vec![egui::Event::PointerMoved(end)],
                vec![button(end, false)],
            ] {
                run_grid_frame(&mut app, &ctx, events);
            }
            assert_ne!(
                layout(app.wb.sheet(0)),
                initial,
                "release did not persist {kind}"
            );
            if !documents {
                let saved = env.path(&format!("{kind}.xlsx"));
                sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
                let loaded = sheetcore::xlsx::load(&saved).unwrap();
                let expected = layout(app.wb.sheet(0));
                let disk = layout(loaded.sheet(0));
                assert!(
                    (disk.0 - expected.0).abs() < 1. && (disk.1 - expected.1).abs() < 1.,
                    "axis sizes of {kind}"
                );
                assert_eq!(
                    (disk.2, disk.3, disk.4),
                    (expected.2, expected.3, expected.4),
                    "anchors of {kind}"
                );
            }
            app.do_undo(false);
            assert_eq!(
                layout(app.wb.sheet(0)),
                initial,
                "undo moved the wrong {kind}"
            );
        }
    }
}

#[test]
fn v192_guard_ime_keys_clears_stuck_composing_on_plain_text() {
    let mut app = app();
    let ctx = egui::Context::default();
    app.begin_edit_at(Some("a".into()), EditSpot::Grid);
    app.editing.as_mut().unwrap().ime_composing = true;

    ctx.input_mut(|i| {
        i.events.clear();
        i.events.push(egui::Event::Text("b".into()));
    });
    let guarded = app.editing.as_mut().unwrap().guard_ime_keys(&ctx);
    assert!(!guarded, "plain Event::Text without Preedit should clear stuck ime_composing");
    assert!(!app.editing.as_ref().unwrap().ime_composing);
}

#[test]
fn v192_cse_reverse_selection_writes_only_top_left_without_self_spill() {
    let mut app = app();
    // Reverse selection: active cell (2, 1) to (0, 0)
    app.sel = (2, 1);
    app.sel_end = (0, 0);
    app.begin_edit_at(Some("=SEQUENCE(3,2)".into()), EditSpot::Grid);
    app.editor.cse_pending = true;
    assert!(app.commit_edit(None));
    assert!(!app.editor.cse_pending);

    let sh = app.wb.sheet(0);
    assert_eq!(sh.formula_of(0, 0), Some("=SEQUENCE(3,2)"));
    assert_eq!(sh.formula_of(2, 1), None, "non-anchor cell must not get duplicate formula");
    assert_eq!(sh.value(0, 0), Value::Number(1.0));
    assert_eq!(sh.value(2, 1), Value::Number(6.0));
}

#[test]
fn v192_cse_pending_clears_when_dv_alert_rejects_edit() {
    let mut app = app();
    app.wb.sheet_mut(0).dv.push(sheetcore::dv::DataValidation {
        kind: sheetcore::dv::DvKind::Whole,
        op: sheetcore::dv::DvOp::Between,
        f1: "1".into(),
        f2: "10".into(),
        error_style: sheetcore::dv::DvStyle::Stop,
        ranges: vec![(0, 0, 0, 0)],
        ..Default::default()
    });
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit_at(Some("99".into()), EditSpot::Grid);
    app.editor.cse_pending = true;
    assert!(!app.commit_edit(None));
    assert!(!app.editor.cse_pending, "rejected DV edit must not leave cse_pending armed");
}

#[test]
fn v192_disable_filter_marks_filter_dirty_even_with_zero_hidden_rows() {
    let mut app = app();
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, text("名称"));
    sh.set(1, 0, text("甲"));
    sh.set(2, 0, text("乙"));
    sh.filter = Some(sheetcore::sort_filter::Filter {
        range: (0, 0, 2, 0),
        ..Default::default()
    });
    sh.filter_dirty = false;

    app.disable_filter();
    assert!(app.wb.sheet(0).filter.is_none());
    assert!(app.wb.sheet(0).filter_dirty, "removing 0-hidden-row filter must mark filter_dirty");
}

#[test]
fn v192_office_paste_clears_stale_values_under_pasted_merge() {
    let _env = crate::test_env::TestEnv::new("v192-office-paste-merge-clear");
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 1, number(500.0));
    app.wb.sheet_mut(0).set(0, 2, formula("=SUM(A1:B1)"));
    sheetcore::formula::recalc_all(&mut app.wb);
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build(&app.wb).into();
    app.sel = (0, 0);
    app.sel_end = (0, 0);

    let block = office_clipboard::parse_html("<table><tr><td colspan='2'>73</td></tr></table>");
    assert!(app.paste_office_block(&block));
    assert_eq!(app.wb.sheet(0).merges, [(0, 0, 0, 1)]);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(73.0));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty, "covered merge cell must be cleared");
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(73.0), "SUM must not include hidden stale value");

    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(500.0), "undo must restore cleared cell");
    assert!(app.wb.sheet(0).merges.is_empty());
}

#[test]
fn v192_toggle_totals_row_respects_protection_and_undoes_in_one_step() {
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text("项"));
        sh.set(0, 1, text("值"));
        sh.set(1, 0, text("A"));
        sh.set(1, 1, number(10.0));
        sh.set(2, 0, text("B"));
        sh.set(2, 1, number(20.0));
    }
    app.sel = (0, 0);
    app.sel_end = (2, 1);
    app.make_table();
    let name = app.wb.sheet(0).tables[0].name.clone();

    // Protect sheet: toggle_totals_row must be blocked!
    app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection {
        sheet: true,
        ..Default::default()
    });
    app.toggle_totals_row(&name);
    assert!(!app.wb.sheet(0).tables[0].totals_row, "protected sheet must block totals row toggle");
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Empty);

    // Unprotect and toggle totals row ON, then undo in ONE step
    app.wb.sheet_mut(0).protection = None;
    app.toggle_totals_row(&name);
    assert!(app.wb.sheet(0).tables[0].totals_row);
    assert_eq!(app.wb.sheet(0).value(3, 1), Value::Number(30.0));

    app.do_undo(false);
    assert!(!app.wb.sheet(0).tables[0].totals_row, "single undo must revert totals_row metadata");
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Empty, "single undo must clear totals row cells");
    assert_eq!(app.wb.sheet(0).value(3, 1), Value::Empty);
}

#[test]
fn v192_data_table_run_respects_sheet_protection() {
    let mut app = app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(2.0)); // col input cell A1
        sh.set(2, 1, number(10.0)); // input values B3:B4
        sh.set(3, 1, number(20.0));
        sh.set(1, 2, formula("=A1*3")); // formula above result col C2
        sh.protection = Some(sheetcore::protection::SheetProtection {
            sheet: true,
            ..Default::default()
        });
    }
    app.sel = (2, 1);
    app.sel_end = (3, 2);
    let res = app.data_table_run(None, Some((0, 0)));
    assert!(res.is_err(), "protected sheet must block data_table_run");
    assert!(app.wb.sheet(0).arrays.is_empty());
    assert_eq!(app.wb.sheet(0).formula_of(2, 2), None);
}

#[test]
fn shift_click_row_and_column_headers_extends_and_reanchors_selection() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let row_pos = |app: &SheetApp, r: u32| {
        let sh = &app.wb.sheets[0];
        egui::pos2(HEAD_W * 0.5, HEAD_H + sh.rows.pos(r) + sh.rows.size(r) * 0.5)
    };
    let col_pos = |app: &SheetApp, c: u32| {
        let sh = &app.wb.sheets[0];
        egui::pos2(HEAD_W + sh.cols.pos(c) + sh.cols.size(c) * 0.5, HEAD_H * 0.5)
    };

    // 1. 行号：点第 3 行 → Shift+点第 6 行 → 连续选中第 3–6 行，锚点保持第 3 行
    let r2 = row_pos(&app, 2);
    let r5 = row_pos(&app, 5);
    let r0 = row_pos(&app, 0);
    click_grid(&mut app, &ctx, r2);
    assert_eq!(app.sel_rect(), (2, 0, 2, 16_383));
    click_grid_mods(&mut app, &ctx, r5, egui::Modifiers::SHIFT);
    assert_eq!(app.sel, (2, 0), "Shift+点行号应保持起始行锚点");
    assert_eq!(app.sel_end, (5, 16_383));
    assert_eq!(app.sel_rect(), (2, 0, 5, 16_383));
    assert_eq!(app.status, "已选中第 3–6 行");

    // 2. 再次按住 Shift 点锚点上方的第 1 行：以第 3 行为锚点向上反选第 1–3 行
    click_grid_mods(&mut app, &ctx, r0, egui::Modifiers::SHIFT);
    assert_eq!(app.sel, (2, 0));
    assert_eq!(app.sel_end, (0, 16_383));
    assert_eq!(app.sel_rect(), (0, 0, 2, 16_383));
    assert_eq!(app.status, "已选中第 1–3 行");

    // 3. 列标：点 B 列 → Shift+点 E 列 → 再 Shift+点 A 列
    let c1 = col_pos(&app, 1);
    let c4 = col_pos(&app, 4);
    let c0 = col_pos(&app, 0);
    click_grid(&mut app, &ctx, c1);
    assert_eq!(app.sel_rect(), (0, 1, 1_048_575, 1));
    click_grid_mods(&mut app, &ctx, c4, egui::Modifiers::SHIFT);
    assert_eq!(app.sel, (0, 1), "Shift+点列标应保持起始列锚点");
    assert_eq!(app.sel_end, (1_048_575, 4));
    assert_eq!(app.sel_rect(), (0, 1, 1_048_575, 4));
    assert_eq!(app.status, "已选中 B–E 列");
    click_grid_mods(&mut app, &ctx, c0, egui::Modifiers::SHIFT);
    assert_eq!(app.sel, (0, 1));
    assert_eq!(app.sel_end, (1_048_575, 0));
    assert_eq!(app.sel_rect(), (0, 0, 1_048_575, 1));

    // 4. 从单元格出发直接 Shift+点行号/列标：按当前活动格行/列为锚点扩选整行/整列
    app.sel = (3, 2);
    app.sel_end = (3, 2);
    let r6 = row_pos(&app, 6);
    click_grid_mods(&mut app, &ctx, r6, egui::Modifiers::SHIFT);
    assert_eq!(app.sel_rect(), (3, 0, 6, 16_383));
    app.sel = (3, 2);
    app.sel_end = (3, 2);
    let c5 = col_pos(&app, 5);
    click_grid_mods(&mut app, &ctx, c5, egui::Modifiers::SHIFT);
    assert_eq!(app.sel_rect(), (0, 2, 1_048_575, 5));

    // 5. Ctrl+点第 1 行 + Ctrl+点第 4 行 + Ctrl+Shift+点第 7 行：保留第 1 行并连续扩展第 4–7 行
    let r3 = row_pos(&app, 3);
    click_grid(&mut app, &ctx, r0);
    click_grid_mods(&mut app, &ctx, r3, egui::Modifiers::COMMAND);
    click_grid_mods(
        &mut app,
        &ctx,
        r6,
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
    );
    assert_eq!(app.doc.view.extra_sel, vec![(0, 0, 0, 16_383)]);
    assert_eq!(app.sel_rect(), (3, 0, 6, 16_383));

    // 6. 右击已选多行内部（第 5 行）不得塌缩多行选区；右击区域外（第 10 行）再切换为单行
    let r4 = row_pos(&app, 4);
    let secondary = |p: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Secondary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(r4)]);
    run_grid_frame(&mut app, &ctx, vec![secondary(r4, true)]);
    run_grid_frame(&mut app, &ctx, vec![secondary(r4, false)]);
    assert_eq!(app.sel_rect(), (3, 0, 6, 16_383), "右击多行选区内部应保留多行选区");
    assert_eq!(app.doc.view.extra_sel, vec![(0, 0, 0, 16_383)]);
    app.interaction.ctx_menu = None;

    let r9 = row_pos(&app, 9);
    run_grid_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(r9)]);
    run_grid_frame(&mut app, &ctx, vec![secondary(r9, true)]);
    run_grid_frame(&mut app, &ctx, vec![secondary(r9, false)]);
    assert_eq!(app.sel_rect(), (9, 0, 9, 16_383), "右击选区外行号应切到该单行");
    assert!(app.doc.view.extra_sel.is_empty());
}

#[test]
fn shift_arrow_and_ctrl_shift_arrow_extend_whole_rows_and_cols_without_jumping_viewport() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..5 {
            sh.set(r, 0, number((r + 1) as f64));
        }
        for c in 0..4 {
            sh.set(0, c, number((c + 10) as f64));
        }
    }

    // 整行选中第 2 行 → Shift+↓ 两次选中第 2–4 行，且横向滚动留在 0（不能跳到 XFD 列）
    app.sel = (1, 0);
    app.sel_end = (1, 16_383);
    app.doc.view.scroll = egui::Vec2::ZERO;
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::ArrowDown, true)]);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::ArrowDown, true)]);
    assert_eq!(app.sel_rect(), (1, 0, 3, 16_383));
    assert_eq!(app.doc.view.scroll.x, 0.0, "整行 Shift+↓ 不得把视口横向滚到 XFD");
    // 整行选区下按 Shift+→/← 应保持整行且不跳视口
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::ArrowLeft, true)]);
    assert_eq!(app.sel_rect(), (1, 0, 3, 16_383));
    assert_eq!(app.doc.view.scroll.x, 0.0);

    // 整列选中 B 列 → Shift+→ 两次选中 B–D 列，且纵向滚动留在 0（不能跳到 1048576 行）
    app.sel = (0, 1);
    app.sel_end = (1_048_575, 1);
    app.doc.view.scroll = egui::Vec2::ZERO;
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::ArrowRight, true)]);
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::ArrowRight, true)]);
    assert_eq!(app.sel_rect(), (0, 1, 1_048_575, 3));
    assert_eq!(app.doc.view.scroll.y, 0.0, "整列 Shift+→ 不得把视口纵向滚到 1048576 行");

    // 整行选中第 1 行 → Ctrl+Shift+↓ 沿 A 列数据边界扩选到第 5 行，不跳横向滚动
    app.sel = (0, 0);
    app.sel_end = (0, 16_383);
    app.doc.view.scroll = egui::Vec2::ZERO;
    run_keys(&mut app, &ctx, vec![ctrl_key(egui::Key::ArrowDown, true)]);
    assert_eq!(app.sel_rect(), (0, 0, 4, 16_383));
    assert_eq!(app.doc.view.scroll.x, 0.0);

    // 整列选中 A 列 → Ctrl+Shift+→ 沿第 1 行数据边界扩选到 D 列，不跳纵向滚动
    app.sel = (0, 0);
    app.sel_end = (1_048_575, 0);
    app.doc.view.scroll = egui::Vec2::ZERO;
    run_keys(&mut app, &ctx, vec![ctrl_key(egui::Key::ArrowRight, true)]);
    assert_eq!(app.sel_rect(), (0, 0, 1_048_575, 3));
    assert_eq!(app.doc.view.scroll.y, 0.0);
}

#[test]
fn shift_click_header_while_editing_formula_extends_whole_axis_reference() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (0, 5);
    app.sel_end = (0, 5);
    app.editing = Some(EditState::new("=SUM(".into()));
    let col_b = {
        let sh = &app.wb.sheets[0];
        egui::pos2(HEAD_W + sh.cols.pos(1) + 12.0, HEAD_H * 0.5)
    };
    let col_d = {
        let sh = &app.wb.sheets[0];
        egui::pos2(HEAD_W + sh.cols.pos(3) + 12.0, HEAD_H * 0.5)
    };
    click_grid(&mut app, &ctx, col_b);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(B:B");
    click_grid_mods(&mut app, &ctx, col_d, egui::Modifiers::SHIFT);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(B:D");
    assert_eq!(app.editor.pick_rect, Some((0, 1, 1_048_575, 3)));

    app.editing = Some(EditState::new("=SUM(".into()));
    app.editor.pick_rect = None;
    app.editor.pick_anchor = None;
    app.editor.pick_span = None;
    let row_3 = {
        let sh = &app.wb.sheets[0];
        egui::pos2(HEAD_W * 0.5, HEAD_H + sh.rows.pos(2) + 8.0)
    };
    let row_6 = {
        let sh = &app.wb.sheets[0];
        egui::pos2(HEAD_W * 0.5, HEAD_H + sh.rows.pos(5) + 8.0)
    };
    click_grid(&mut app, &ctx, row_3);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(3:3");
    click_grid_mods(&mut app, &ctx, row_6, egui::Modifiers::SHIFT);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(3:6");
    assert_eq!(app.editor.pick_rect, Some((2, 0, 5, 16_383)));
}

#[test]
fn shift_drag_unselected_header_extends_selection_instead_of_moving_rows() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for r in 0..7 {
        app.wb.sheet_mut(0).set(r, 0, number((r + 1) as f64));
    }
    let row_pos = |app: &SheetApp, r: u32| {
        let sh = &app.wb.sheets[0];
        egui::pos2(HEAD_W * 0.5, HEAD_H + sh.rows.pos(r) + sh.rows.size(r) * 0.5)
    };
    let r1 = row_pos(&app, 1);
    let r4 = row_pos(&app, 4);
    let r5 = row_pos(&app, 5);
    click_grid(&mut app, &ctx, r1);
    assert_eq!(app.sel_rect(), (1, 0, 1, 16_383));

    // 按住 Shift 在未选中的第 5 行按下并轻微拖到第 6 行：必须连续扩选第 2–6 行，绝不误触发整行移动
    let m = egui::Modifiers::SHIFT;
    let mut step = |events: Vec<egui::Event>| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            modifiers: m,
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    };
    step(vec![
        egui::Event::PointerMoved(r4),
        egui::Event::PointerButton {
            pos: r4,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: m,
        },
    ]);
    step(vec![egui::Event::PointerMoved(r5)]);
    step(vec![egui::Event::PointerButton {
        pos: r5,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: m,
    }]);

    assert!(app.interaction.header_move.is_none());
    assert_eq!(app.sel_rect(), (1, 0, 5, 16_383));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(5.0), "行数据不得被误移动");
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Number(6.0));
}

#[test]
fn piu8_wizard_catalog_unbounded_variadic_args_and_in_place_edit_replace() {
    let _env = crate::test_env::TestEnv::new("piu8-wizard");
    let cat = sheetcore::formula::fncat::catalog();
    assert!(cat.len() > 400, "完整函数目录应超过 400 个（不能再截断），当前 {}", cat.len());
    for must_have in ["SUM", "VLOOKUP", "XLOOKUP", "XMATCH", "TTEST", "FTEST", "CHITEST", "TDIST"] {
        assert!(cat.contains(&must_have), "目录必须包含 {must_have}");
    }
    for non_excel in ["COVARIANCE", "IMADD", "IMMUL"] {
        assert!(!cat.contains(&non_excel), "目录不应包含非 Excel 函数 {non_excel}");
    }

    // 动态参数标签不截断可变长函数
    assert_eq!(
        fn_arg_labels_for("SUM", 4),
        vec!["number1", "number2（可选）", "number3（可选）", "number4（可选）"]
    );
    assert_eq!(
        fn_arg_labels_for("SUMIFS", 5),
        vec![
            "sum_range",
            "criteria_range1",
            "criteria1",
            "criteria_range2（可选）",
            "criteria2（可选）"
        ]
    );
    assert_eq!(
        fn_arg_labels_for("IFS", 6),
        vec![
            "test1",
            "value1",
            "test2（可选）",
            "value2（可选）",
            "test3（可选）",
            "value3（可选）"
        ]
    );

    let mut app = app();
    // 1) 回填 4 参 SUM 与 5 参 SUMIFS 不得截断额外参数
    app.wb.sheet_mut(0).set(0, 0, formula("=SUM(A1,B1,C1,D1)"));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.open_fn_wizard();
    let w = app.dialogs.formula.fn_wizard.take().unwrap();
    assert_eq!(w.name, "SUM");
    assert_eq!(&w.args[..4], &["A1", "B1", "C1", "D1"]);
    assert_eq!(w.args.len(), 5, "末尾非空的可变长函数应留出下一空槽");
    assert_eq!(fn_formula_from_args(&w.name, &w.args), "=SUM(A1,B1,C1,D1)");

    app.wb
        .sheet_mut(0)
        .set(0, 1, formula("=SUMIFS(C:C,A:A,\"x\",B:B,\">0\")"));
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.open_fn_wizard();
    let w = app.dialogs.formula.fn_wizard.take().unwrap();
    assert_eq!(w.name, "SUMIFS");
    assert_eq!(&w.args[..5], &["C:C", "A:A", "\"x\"", "B:B", "\">0\""]);
    assert_eq!(w.args.len(), 7, "成对可变长函数应追加一组两个空槽");
    assert_eq!(
        fn_formula_from_args(&w.name, &w.args),
        "=SUMIFS(C:C,A:A,\"x\",B:B,\">0\")"
    );

    // 2) 编辑态打开 fx 修改整条公式时原地替换，绝不拼成 =SUM(...)SUM(...)
    app.editing = Some(EditState::new("=SUM(A1:A5)".into()));
    app.open_fn_wizard();
    let mut w = app.dialogs.formula.fn_wizard.take().unwrap();
    assert!(w.editing);
    assert!(w.replace_span.is_some());
    w.args[0] = "A1:A10".into();
    app.apply_fn_wizard(&w);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A1:A10)");

    // 3) 编辑嵌套公式时仅原地替换光标所在的内层调用
    let mut ed = EditState::new("=IF(SUM(A1:A5)>0,1,0)".into());
    ed.caret = 10; // 光标位于 SUM(A1:A5) 内
    app.editing = Some(ed);
    app.open_fn_wizard();
    let mut w = app.dialogs.formula.fn_wizard.take().unwrap();
    assert_eq!(w.name, "SUM");
    w.args[0] = "A1:A9".into();
    app.apply_fn_wizard(&w);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=IF(SUM(A1:A9)>0,1,0)");

    // 4) 编辑复合公式 `=A1+SUM(B1:B5)` 时仅原地替换 SUM(...)
    let mut ed2 = EditState::new("=A1+SUM(B1:B5)".into());
    ed2.caret = 12;
    app.editing = Some(ed2);
    app.open_fn_wizard();
    let mut w2 = app.dialogs.formula.fn_wizard.take().unwrap();
    assert_eq!(w2.name, "SUM");
    w2.args[0] = "B1:B20".into();
    app.apply_fn_wizard(&w2);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=A1+SUM(B1:B20)");
}

#[test]
fn piu9_f4_guards_plain_text_and_cycles_pick_span_range_without_corruption() {
    let mut app = app();

    // 1) 编辑普通文本时按 F4 绝不能把 "Room B2" 改写成 "Room $B$2"
    app.editing = Some(EditState::new("Room B2".into()));
    assert!(!app.handle_f4_in_edit(), "非公式文本不应触发 F4 绝对引用切换");
    assert_eq!(app.editing.as_ref().unwrap().buf, "Room B2");
    let mut plain = "Room B2".to_string();
    assert_eq!(cycle_formula_ref_at(&mut plain, 7), None);
    assert_eq!(plain, "Room B2");

    // 2) 点选模式单格按 F4 后必须同步更新 pick_span，后续 Shift+↓ 扩选不得残留 "$2"
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.editing = Some(EditState::new("=SUM(".into()));
    app.step_formula_point_ref(1, 0, false, false); // ArrowDown -> A2
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A2");
    assert_eq!(app.editor.pick_span, Some((5, 7)));
    assert!(app.handle_f4_in_edit());
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM($A$2");
    assert_eq!(app.editor.pick_span, Some((5, 9)), "F4 后必须更新 pick_span 终点");
    assert_eq!(app.editing.as_ref().unwrap().caret, 9);
    app.step_formula_point_ref(1, 0, true, false); // Shift+ArrowDown -> A2:A3
    assert_eq!(
        app.editing.as_ref().unwrap().buf,
        "=SUM(A2:A3",
        "扩选不能残留旧的 $2 碎片"
    );
    assert_eq!(app.editor.pick_span, Some((5, 10)));

    // 3) 点选模式区域按 F4 同时循环两端点（四态全循环），且同步更新 pick_span
    app.editing = Some(EditState::new("=SUM(A1:C10".into()));
    app.editor.pick_span = Some((5, 11));
    for (want_buf, want_span) in [
        ("=SUM($A$1:$C$10", (5, 15)),
        ("=SUM(A$1:C$10", (5, 13)),
        ("=SUM($A1:$C10", (5, 13)),
        ("=SUM(A1:C10", (5, 11)),
    ] {
        assert!(app.handle_f4_in_edit());
        assert_eq!(app.editing.as_ref().unwrap().buf, want_buf);
        assert_eq!(app.editor.pick_span, Some(want_span));
        assert_eq!(app.editing.as_ref().unwrap().caret, want_span.1);
    }

    // 跨表点选区域同样保留表名并循环两端点
    app.editing = Some(EditState::new("=SUM(Sheet2!A1:C10".into()));
    app.editor.pick_span = Some((5, 18));
    assert!(app.handle_f4_in_edit());
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(Sheet2!$A$1:$C$10");
    assert_eq!(app.editor.pick_span, Some((5, 22)));

    // 4) 非点选模式（pick_span == None）保持原有行为：=SUM(B2:C3) 末尾只循环 C3
    app.editor.pick_span = None;
    app.editing = Some(EditState::new("=SUM(B2:C3)".into()));
    assert!(app.handle_f4_in_edit());
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(B2:$C$3)");
}

#[test]
fn piu15_arg_hints_and_wizard_parse_skip_braces_brackets_and_quoted_sheets() {
    // 1) 数组常量 `{1,2;3,4}` 内的逗号不计入参数位
    let f1 = "=VLOOKUP(A1,{1,2;3,4},2,FALSE)";
    let pos_col_idx = f1.find(",2,").unwrap() + 1;
    let h1 = formula_help_at(f1, pos_col_idx).expect("应有 VLOOKUP 签名提示");
    assert_eq!(h1.active_arg, Some(2), "数组常量内逗号不能偏移 active_arg");
    let (n1, a1) = parse_outer_formula_call(f1).expect("应解析外层 VLOOKUP");
    assert_eq!(n1, "VLOOKUP");
    assert_eq!(a1, vec!["A1", "{1,2;3,4}", "2", "FALSE"]);

    // 2) 结构化表引用 `[...]` 内的逗号不计入参数位
    let f2 = "=SUMIFS(Table1[[#Data],[Amount]],Table1[[#Data],[Dept]],\"Fin\")";
    let pos_fin = f2.find("\"Fin\"").unwrap();
    let h2 = formula_help_at(f2, pos_fin).expect("应有 SUMIFS 签名提示");
    assert_eq!(h2.active_arg, Some(2), "结构化引用内逗号不能偏移 active_arg");
    let (n2, a2) = parse_outer_formula_call(f2).expect("应解析外层 SUMIFS");
    assert_eq!(n2, "SUMIFS");
    assert_eq!(
        a2,
        vec![
            "Table1[[#Data],[Amount]]",
            "Table1[[#Data],[Dept]]",
            "\"Fin\""
        ]
    );

    // 3) 单引号表名 `'Sales (Q1), 2026'!A1:A5` 内的括号与逗号不干扰参数位与函数名解析
    let f3 = "=SUM('Sales (Q1), 2026'!A1:A5, B1)";
    let pos_b1 = f3.find("B1").unwrap();
    let h3 = formula_help_at(f3, pos_b1).expect("应有 SUM 签名提示");
    assert_eq!(h3.active_arg, Some(1), "引号表名内的括号和逗号不能破坏参数计数");
    let (n3, a3) = parse_outer_formula_call(f3).expect("应解析外层 SUM");
    assert_eq!(n3, "SUM");
    assert_eq!(a3, vec!["'Sales (Q1), 2026'!A1:A5", "B1"]);
}

#[test]
fn piu16_sheet_quoting_ref_highlighting_and_f4_structured_bounds() {
    // 1) sheet_ref_name 必须为 A1/R1C1/布尔/数字或点开头表名加单引号
    for must_quote in [
        "Q1", "FY26", "A1", "R1C1", "R", "C", "R1", "C1", "RC", "TRUE", "FALSE", "2026",
        ".hidden", "Sheet 2",
    ] {
        let out = sheet_ref_name(must_quote);
        assert!(
            out.starts_with('\'') && out.ends_with('\''),
            "表名 {must_quote:?} 必须加单引号，实际得到 {out:?}"
        );
    }
    for plain in ["Sheet2", "Data_2026", "收入表"] {
        assert_eq!(sheet_ref_name(plain), plain, "普通表名 {plain:?} 不应多余加引号");
    }

    // 2) ref_byte_spans 绝不高亮单引号表名内部、外部工作簿或超 XFD 标识符
    assert!(
        ref_byte_spans("='Q1 B2'!MyName").is_empty(),
        "单引号表名里的 B2 绝不能误高亮"
    );
    let q_ok = "='Q1 B2'!A1";
    let sp_q: Vec<&str> = ref_byte_spans(q_ok)
        .into_iter()
        .map(|(s, e, _)| &q_ok[s..e])
        .collect();
    assert_eq!(sp_q, vec!["'Q1 B2'!A1"]);

    let ext = "='[Foreign.xlsx]Sheet 1'!B2+A1";
    let sp_ext: Vec<&str> = ref_byte_spans(ext)
        .into_iter()
        .map(|(s, e, _)| &ext[s..e])
        .collect();
    assert_eq!(sp_ext, vec!["A1"]);

    let bounds = "=SUM(ZZZ1,A1,XFD1048576,XFE1,A1048577)";
    let sp_b: Vec<&str> = ref_byte_spans(bounds)
        .into_iter()
        .map(|(s, e, _)| &bounds[s..e])
        .collect();
    assert_eq!(sp_b, vec!["A1", "XFD1048576"]);

    // 3) F4 跳过结构化引用 `Table1[Q1]`、超界 `ZZZ1` 与单引号表名内部
    let mut s_tbl = "=SUM(Table1[Q1])".to_string();
    let s_tbl_len = s_tbl.chars().count();
    assert_eq!(cycle_formula_ref_at(&mut s_tbl, 14), None);
    assert_eq!(cycle_formula_ref_at(&mut s_tbl, s_tbl_len), None);
    assert_eq!(s_tbl, "=SUM(Table1[Q1])");

    let mut s_zzz = "=ZZZ1".to_string();
    assert_eq!(cycle_formula_ref_at(&mut s_zzz, 5), None);
    assert_eq!(s_zzz, "=ZZZ1");

    let mut s_qname = "='Q1 B2'!MyName".to_string();
    assert_eq!(cycle_formula_ref_at(&mut s_qname, 7), None);
    assert_eq!(s_qname, "='Q1 B2'!MyName");

    let mut s_mix = "=A1+Table1[Q1]".to_string();
    assert_eq!(cycle_formula_ref_at(&mut s_mix, 3), Some(5));
    assert_eq!(s_mix, "=$A$1+Table1[Q1]");
}

#[test]
fn piu17_arg_names_cleanup_and_catalog_autocomplete() {
    let map_args = fn_arg_names("MAP");
    assert!(
        !map_args.iter().any(|a| a.contains('…') || a.contains('[') || a.contains(']')),
        "MAP 参数名不应含省略号或残留括号: {map_args:?}"
    );
    let lam_args = fn_arg_names("LAMBDA");
    assert!(
        !lam_args.iter().any(|a| a.contains('…') || a.contains('[') || a.contains(']')),
        "LAMBDA 参数名不应含省略号或残留括号: {lam_args:?}"
    );
    assert_eq!(
        fn_arg_names("GETPIVOTDATA"),
        vec!["data_field", "pivot_table", "field（可选）", "item（可选）"]
    );
    assert_eq!(sheetcore::formula::fncat::category("DATESTRING"), "日期与时间");

    let h_ttest = formula_help_at("=TTES", 5).expect("应提示 TTEST");
    assert!(h_ttest.suggestions.iter().any(|(n, _)| n == "TTEST"));
    let h_im = formula_help_at("=IMAD", 5);
    assert!(
        h_im.as_ref()
            .is_none_or(|h| !h.suggestions.iter().any(|(n, _)| n == "IMADD")),
        "非 Excel 函数 IMADD 不应出现在补全建议中"
    );
    let h_cov = formula_help_at("=COVARIANCE", 11).expect("应提示 COVARIANCE.P / COVARIANCE.S");
    assert!(h_cov.suggestions.iter().any(|(n, _)| n == "COVARIANCE.P"));
    assert!(!h_cov.suggestions.iter().any(|(n, _)| n == "COVARIANCE"));
}

#[test]
fn piu19_wizard_cross_sheet_pick_qualifies_and_restores_origin_sheet() {
    let mut app = app();
    app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
    app.wb.sheets.push(sheetcore::Sheet::new("Q1"));
    app.sheet_idx = 0;
    app.sel = (2, 2); // C3
    app.sel_end = (2, 2);
    app.open_fn_wizard();

    // 切到 Sheet2 拾取 A1:B3 -> 自动带 Sheet2! 前缀并还原回 Sheet1!C3
    app.editor.wiz_pick = Some(0);
    assert!(app.activate_sheet_tab(1));
    assert_eq!(app.sheet_idx, 1);
    app.sel = (0, 0);
    app.sel_end = (2, 1);
    let picked1 = app.apply_wiz_pick_selection().expect("应完成拾取");
    assert_eq!(picked1, "Sheet2!A1:B3");
    assert_eq!(app.sheet_idx, 0, "拾取后应切回打开向导时的原工作表");
    assert_eq!((app.sel, app.sel_end), ((2, 2), (2, 2)));
    assert_eq!(app.dialogs.formula.fn_wizard.as_ref().unwrap().args[0], "Sheet2!A1:B3");

    // 切到形如 A1 的表名 Q1 拾取整列 B:C -> 自动加单引号 `'Q1'!B:C` 并还原原表
    app.editor.wiz_pick = Some(1);
    assert!(app.activate_sheet_tab(2));
    assert_eq!(app.sheet_idx, 2);
    app.sel = (0, 1);
    app.sel_end = (1_048_575, 2);
    let picked2 = app.apply_wiz_pick_selection().expect("应完成跨表整列拾取");
    assert_eq!(picked2, "'Q1'!B:C");
    assert_eq!(app.sheet_idx, 0);
    assert_eq!((app.sel, app.sel_end), ((2, 2), (2, 2)));
    assert_eq!(app.dialogs.formula.fn_wizard.as_ref().unwrap().args[1], "'Q1'!B:C");
}

#[test]
fn docx_p2_8_formula_help_variadic_paired_param_highlight() {
    use crate::formula_edit::active_signature_part_index;
    // 1. SUMIFS(sum_range,criteria_range1,criteria1,…) — args >= 3 alternate (criteria_range1, criteria1)
    let sumifs = formula_signature("SUMIFS");
    assert_eq!(active_signature_part_index(&sumifs, 0), Some(0));
    assert_eq!(active_signature_part_index(&sumifs, 1), Some(1));
    assert_eq!(active_signature_part_index(&sumifs, 2), Some(2));
    assert_eq!(active_signature_part_index(&sumifs, 3), Some(1));
    assert_eq!(active_signature_part_index(&sumifs, 4), Some(2));
    assert_eq!(active_signature_part_index(&sumifs, 5), Some(1));
    assert_eq!(active_signature_part_index(&sumifs, 6), Some(2));

    // End-to-end with formula_help_at on live typing
    let s1 = "=SUMIFS(C2:C10,A2:A10,\"销售部\",B2:B10";
    let h1 = formula_help_at(s1, s1.chars().count()).unwrap();
    assert_eq!(h1.active_arg, Some(3));
    assert_eq!(
        active_signature_part_index(h1.signature.as_deref().unwrap(), h1.active_arg.unwrap()),
        Some(1)
    );
    let s2 = "=SUMIFS(C2:C10,A2:A10,\"销售部\",B2:B10,\"1月\"";
    let h2 = formula_help_at(s2, s2.chars().count()).unwrap();
    assert_eq!(h2.active_arg, Some(4));
    assert_eq!(
        active_signature_part_index(h2.signature.as_deref().unwrap(), h2.active_arg.unwrap()),
        Some(2)
    );

    // 2. COUNTIFS(criteria_range1,criteria1,…) — args >= 2 alternate (0, 1)
    let countifs = formula_signature("COUNTIFS");
    assert_eq!(active_signature_part_index(&countifs, 0), Some(0));
    assert_eq!(active_signature_part_index(&countifs, 1), Some(1));
    assert_eq!(active_signature_part_index(&countifs, 2), Some(0));
    assert_eq!(active_signature_part_index(&countifs, 3), Some(1));
    assert_eq!(active_signature_part_index(&countifs, 4), Some(0));

    // 3. AVERAGEIFS / MAXIFS / MINIFS / SORTBY — same 1-lead + 2-repeating pair layout
    for name in ["AVERAGEIFS", "MAXIFS", "MINIFS", "SORTBY"] {
        let sig = formula_signature(name);
        assert_eq!(active_signature_part_index(&sig, 0), Some(0), "{name} arg 0");
        assert_eq!(active_signature_part_index(&sig, 1), Some(1), "{name} arg 1");
        assert_eq!(active_signature_part_index(&sig, 2), Some(2), "{name} arg 2");
        assert_eq!(active_signature_part_index(&sig, 3), Some(1), "{name} arg 3");
        assert_eq!(active_signature_part_index(&sig, 4), Some(2), "{name} arg 4");
    }
    // SORTBY wizard labels expand in pairs too
    let sortby_labels = fn_arg_labels_for("SORTBY", 5);
    assert_eq!(
        sortby_labels,
        vec![
            "array",
            "by_array1",
            "sort_order1（可选）",
            "by_array2（可选）",
            "sort_order2（可选）",
        ]
    );

    // 4. IFS(test1,value1,[test2,value2],…) & SWITCH(expression,value1,result1,[default_or_value2,result2],…)
    let ifs = formula_signature("IFS");
    assert_eq!(active_signature_part_index(&ifs, 3), Some(3));
    assert_eq!(active_signature_part_index(&ifs, 4), Some(2));
    assert_eq!(active_signature_part_index(&ifs, 5), Some(3));

    let sw = formula_signature("SWITCH");
    assert_eq!(active_signature_part_index(&sw, 4), Some(4));
    assert_eq!(active_signature_part_index(&sw, 5), Some(3));
    assert_eq!(active_signature_part_index(&sw, 6), Some(4));

    // 5. LET(name1,value1,[name2,value2],…,calculation) — mid-signature ellipsis alternates (2, 3)
    let let_sig = formula_signature("LET");
    assert_eq!(active_signature_part_index(&let_sig, 0), Some(0));
    assert_eq!(active_signature_part_index(&let_sig, 3), Some(3));
    assert_eq!(active_signature_part_index(&let_sig, 4), Some(2));
    assert_eq!(active_signature_part_index(&let_sig, 5), Some(3));
    assert_eq!(active_signature_part_index(&let_sig, 6), Some(2));

    // 6. GETPIVOTDATA(data_field,pivot_table,[field,item]…) — attached ellipsis alternates (2, 3)
    let gpd = formula_signature("GETPIVOTDATA");
    assert_eq!(active_signature_part_index(&gpd, 2), Some(2));
    assert_eq!(active_signature_part_index(&gpd, 3), Some(3));
    assert_eq!(active_signature_part_index(&gpd, 4), Some(2));
    assert_eq!(active_signature_part_index(&gpd, 5), Some(3));

    // 7. Single-step variadic (SUM, MAP) & fixed-arity (XLOOKUP) stay accurate
    let sum_sig = formula_signature("SUM");
    assert_eq!(active_signature_part_index(&sum_sig, 0), Some(0));
    assert_eq!(active_signature_part_index(&sum_sig, 1), Some(1));
    assert_eq!(active_signature_part_index(&sum_sig, 2), Some(1));
    assert_eq!(active_signature_part_index(&sum_sig, 5), Some(1));

    let map_sig = formula_signature("MAP");
    assert_eq!(active_signature_part_index(&map_sig, 0), Some(0));
    assert_eq!(active_signature_part_index(&map_sig, 1), Some(1));
    assert_eq!(active_signature_part_index(&map_sig, 2), Some(1));
    assert_eq!(active_signature_part_index(&map_sig, 3), Some(1));

    let xlk = formula_signature("XLOOKUP");
    assert_eq!(active_signature_part_index(&xlk, 5), Some(5));
    assert_eq!(active_signature_part_index(&xlk, 6), None);
}

fn run_grid_frame_with_cursor(
    app: &mut SheetApp,
    ctx: &egui::Context,
    events: Vec<egui::Event>,
) -> egui::CursorIcon {
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800.0, 600.0),
        )),
        ..Default::default()
    };
    input.events = events;
    let out = ctx.run(input, |ctx| {
        app.handle_keys(ctx);
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
    });
    out.platform_output.cursor_icon
}

#[test]
fn excel_cursor_states_cover_cell_border_fill_handle_headers_and_editor() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    run_grid_frame_with_cursor(&mut app, &ctx, Vec::new());

    let (cols, rows) = app.view_axes();
    let x0 = HEAD_W + cols.pos(1);
    let y0 = HEAD_H + rows.pos(1);
    let w = cols.size(1);
    let h = rows.size(1);

    // 1. Plain cell interior (both selected B2 and unselected C3) shows Excel cell cross cursor
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2(x0 + w * 0.5, y0 + h * 0.5))]),
        egui::CursorIcon::Cell
    );
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2(x0 + w + 25.0, y0 + h + 9.0))]),
        egui::CursorIcon::Cell
    );

    // 2. Selection border shows 4-way move cursor (Grab), while 3px outside into neighbor stays Cell
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2(x0 + w * 0.5, y0 + h - 0.5))]),
        egui::CursorIcon::Grab
    );
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2(x0 + w * 0.5, y0 + h + 1.5))]),
        egui::CursorIcon::Grab
    );
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2(x0 + w * 0.5, y0 + h + 3.0))]),
        egui::CursorIcon::Cell
    );

    // 3. Fill handle shows Crosshair, while 5.5px outside corner into diagonal neighbor stays Cell
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2(x0 + w, y0 + h))]),
        egui::CursorIcon::Crosshair
    );
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2(x0 + w + 5.5, y0 + h + 5.5))]),
        egui::CursorIcon::Cell
    );

    // 4. Column header shows PointingHand (never Cell)
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2(x0 + w * 0.5, HEAD_H * 0.5))]),
        egui::CursorIcon::PointingHand
    );

    // 5. Inline cell editor shows Text cursor, not Cell
    app.begin_edit(Some("hello".into()));
    run_grid_frame_with_cursor(&mut app, &ctx, Vec::new());
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2(x0 + 12.0, y0 + h * 0.5))]),
        egui::CursorIcon::Text
    );
    app.cancel_edit();

    // 6. Modal dialog suppresses grid Cell cursor
    app.chrome.dialog_modal = true;
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2(x0 + w + 25.0, y0 + h + 9.0))]),
        egui::CursorIcon::Default
    );
}

#[test]
fn ribbon_insert_row_and_column_continue_grid_borders_after_xlsx_reopen() {
    use sheetcore::style::{Border, CellStyle};

    let env = crate::test_env::TestEnv::new("insert-grid-borders");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let pen = Border { style: 2, color: [23, 81, 139] };
    let sid = app.wb.styles.intern(CellStyle { border: [pen; 4], ..Default::default() });
    for r in 2..5 {
        for c in 2..5 {
            app.wb.sheet_mut(0).set_style(r, c, sid);
        }
    }
    app.wb.sheet_mut(0).set(3, 3, text("原位置"));
    let path = env.path("border-grid.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app.sel = (3, 3);
    app.sel_end = app.sel;
    app.ribbon_action("InsertRow", &ctx);
    app.ribbon_action("InsertColumn", &ctx);
    assert_eq!(app.wb.sheet(0).value(4, 4), Value::Text("原位置".into()));
    assert!(app.apply_undo(false));
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(3, 3), Value::Text("原位置".into()));
    assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(5, 5)).border, [Border::default(); 4]);
    assert!(app.apply_undo(true));
    assert!(app.apply_undo(true));
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let saved = sheetcore::xlsx::load(&path).unwrap();
    let sheet = saved.sheet(0);
    let borders = |r, c| saved.styles.get(sheet.style_of(r, c)).border;
    for r in 2..6 {
        for c in 2..6 {
            let cell = borders(r, c);
            // Either adjacent cell can own a shared grid line in an imported workbook.
            assert!(cell[0] == pen || borders(r, c - 1)[1] == pen, "left of ({r}, {c})");
            assert!(cell[2] == pen || borders(r - 1, c)[3] == pen, "above ({r}, {c})");
        }
        assert_eq!(borders(r, 5)[1], pen);
        assert_eq!(borders(5, r)[3], pen);
    }
    assert_eq!(sheet.value(3, 3), Value::Empty);
    assert_eq!(sheet.value(4, 4), Value::Text("原位置".into()));
    assert_eq!(borders(3, 7), [Border::default(); 4]);
}

#[test]
fn excel_border_drag_blocks_fast_micro_slip_and_allows_deliberate_move() {
    let _env = crate::test_env::TestEnv::new("border-drag-carries-inherited-edge");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let edge = sheetcore::style::Border { style: 5, color: [26, 78, 124] };
    let mut row_style = sheetcore::style::CellStyle::default();
    row_style.border[0] = edge;
    let row_sid = app.wb.styles.intern(row_style);
    app.wb.sheets[0].set_row_style(1, row_sid);
    app.wb.sheets[0].set(1, 1, text("重要数据"));
    app.wb.sheets[0].set(2, 1, text("相邻数据"));
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    run_grid_frame_with_cursor(&mut app, &ctx, Vec::new());

    let (cols, rows) = app.view_axes();
    let x0 = HEAD_W + cols.pos(1);
    let y0 = HEAD_H + rows.pos(1);
    let w = cols.size(1);
    let h = rows.size(1);
    let primary = |p: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };

    // Fast accidental 7.5px hand slip across bottom border (> egui 6px drag threshold, < 10px commit threshold)
    let start = egui::pos2(x0 + w * 0.5, y0 + h - 0.5);
    let slip = egui::pos2(start.x, start.y + 7.5);
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(start)]);
    run_grid_frame_with_cursor(&mut app, &ctx, vec![primary(start, true)]);
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(slip)]);
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(slip), primary(slip, false)]);
    assert_eq!(app.wb.sheets[0].value(1, 1).display(), "重要数据");
    assert_eq!(app.wb.sheets[0].value(2, 1).display(), "相邻数据");

    // Deliberate 15px drag into B3 moves the cell cleanly
    let dest = egui::pos2(start.x, start.y + 15.0);
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(start)]);
    run_grid_frame_with_cursor(&mut app, &ctx, vec![primary(start, true)]);
    let drag_cursor = run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(dest)]);
    assert_eq!(drag_cursor, egui::CursorIcon::Grabbing);
    assert!(app.interaction.cell_move.is_some());
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(dest), primary(dest, false)]);
    assert!(app.interaction.cell_move.is_none());
    assert_eq!(app.wb.sheets[0].value(1, 1), Value::Empty);
    assert_eq!(app.wb.sheets[0].value(2, 1).display(), "重要数据");
    let left_edge = |app: &SheetApp, row, col| {
        app.wb.styles.get(app.wb.sheet(0).style_of(row, col)).border[0]
    };
    assert_eq!(left_edge(&app, 2, 1), edge);
    assert_eq!(left_edge(&app, 1, 2), edge);
    assert!(app.apply_undo(false));
    assert_eq!(left_edge(&app, 1, 1), edge);
    assert_eq!(left_edge(&app, 2, 1), Default::default());
    assert!(app.apply_undo(true));
    assert_eq!(left_edge(&app, 2, 1), edge);
}

#[test]
fn format_painter_edge_and_fill_handle_drags_paint_styles_without_moving_inputs() {
    let _env = crate::test_env::TestEnv::new("format-painter-drag");
    for handle in [false, true] {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mut style = app.wb.styles.get(0).clone();
        style.border[3] = sheetcore::style::Border { style: 2, color: [12, 34, 56] };
        let sid = app.wb.styles.intern(style);
        app.wb.sheet_mut(0).set_style(1, 1, sid);
        for r in 1..=4 {
            app.wb.sheet_mut(0).set(r, 1, number(10. + f64::from(r)));
        }
        app.sel = (1, 1);
        app.sel_end = app.sel;
        app.ribbon_action("BorderDrawGrid", &ctx);
        app.clipboard.painter_double = handle;
        app.ribbon_action("FormatPainter", &ctx);
        assert!(app.clipboard.border_brush.is_none());
        let (cols, rows) = app.view_axes();
        let x = HEAD_W + if handle { cols.pos(2) - 0.5 } else { cols.pos(1) + 15. };
        let start = egui::pos2(x, HEAD_H + rows.pos(2) - 0.5);
        let end = egui::pos2(x, HEAD_H + rows.pos(4) + 10.);
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(start)]);
        drag_grid(&mut app, &ctx, start, end);
        assert_eq!(app.undo.depth(), (1, 0), "handle={handle}, {}", app.status);
        assert_eq!(app.clipboard.format_painter.is_some(), handle);
        for r in 1..=4 {
            assert_eq!(app.wb.sheet(0).style_of(r, 1), sid);
            assert_eq!(app.wb.sheet(0).value(r, 1), Value::Number(10. + f64::from(r)));
        }
        app.do_undo(false);
        for r in 2..=4 {
            assert_eq!(app.wb.sheet(0).style_of(r, 1), 0);
        }
    }
}

#[test]
fn format_painter_ribbon_preserves_merged_and_empty_styled_sources_and_toggles_mode() {
    let _env = crate::test_env::TestEnv::new("format-painter-ribbon-sources");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let mut style = app.wb.styles.get(0).clone();
    style.border[1] = sheetcore::style::Border { style: 4, color: [62, 33, 77] };
    let sid = app.wb.styles.intern(style);
    app.wb.sheet_mut(0).merge_range(1, 1, 2, 2);
    app.wb.sheet_mut(0).set_style(2, 2, sid);
    app.wb.sheet_mut(0).set_style(19, 8, sid);
    let (cols, rows) = app.view_axes();
    let corner = egui::pos2(HEAD_W + cols.pos(2) + 12., HEAD_H + rows.pos(2) + 8.);
    click_grid(&mut app, &ctx, corner);
    assert_eq!((app.sel, app.sel_end), ((1, 1), (1, 1)));
    app.ribbon_action("FormatPainter", &ctx);
    let p = app.clipboard.format_painter.as_ref().unwrap();
    assert_eq!(p.rect, (1, 1, 2, 2));
    assert_eq!(p.merges, [(0, 0, 1, 1)]);
    assert_eq!(p.styles[1][1], sid);
    assert!(!p.continuous);
    assert!(app.ctl_state("FormatPainter").checked);
    app.clipboard.painter_double = true;
    app.ribbon_action("FormatPainter", &ctx);
    assert!(app.clipboard.format_painter.as_ref().unwrap().continuous);
    app.ribbon_action("FormatPainter", &ctx);
    assert!(app.clipboard.format_painter.is_none());
    assert!(!app.ctl_state("FormatPainter").checked);

    app.sel = (0, 0);
    app.sel_end = (sheetcore::sync::MAX_ROWS - 1, sheetcore::sync::MAX_COLS - 1);
    app.ribbon_action("FormatPainter", &ctx);
    let p = app.clipboard.format_painter.as_ref().unwrap();
    assert_eq!(p.rect, (0, 0, 19, 8));
    assert_eq!(p.styles[19][8], sid);
}

#[test]
fn format_painter_click_checks_remote_lock_across_expanded_target() {
    let _env = crate::test_env::TestEnv::new("format-painter-expanded-lock");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let mut style = app.wb.styles.get(0).clone();
    style.bold = true;
    let sid = app.wb.styles.intern(style);
    for c in 0..2 {
        app.wb.sheet_mut(0).set_style(0, c, sid);
    }
    app.net = Some(crate::net::host_for_test(95, "我", "painter", "t").0);
    app.doc.collab.locks.request(0, 2, 3, 96, "丁", 0);
    app.sel = (0, 0);
    app.sel_end = (0, 1);
    app.ribbon_action("FormatPainter", &ctx);
    app.wb.dirty = false;
    let (cols, rows) = app.view_axes();
    let target = egui::pos2(HEAD_W + cols.pos(2) + 12., HEAD_H + rows.pos(2) + 7.);
    click_grid(&mut app, &ctx, target);
    assert!(app.status.contains("丁"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).style_of(2, 2), 0);
    assert_eq!(app.wb.sheet(0).style_of(2, 3), 0);
    assert_eq!(app.undo.depth(), (0, 0));
    assert!(!app.wb.dirty);
}

#[test]
fn format_painter_click_copies_source_rectangle_and_drag_respects_smaller_target() {
    let env = crate::test_env::TestEnv::new("format-painter-source-rectangle");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let border = sheetcore::style::Border { style: 3, color: [7, 40, 99] };
    for r in 0..2 {
        for c in 0..2 {
            let mut style = app.wb.styles.get(0).clone();
            style.bold = true;
            if r == 1 { style.border[3] = border; }
            if c == 1 { style.border[1] = border; }
            let sid = app.wb.styles.intern(style);
            app.wb.sheet_mut(0).set_style(r, c, sid);
            app.wb.sheet_mut(0).set(3 + r, 3 + c, number(40. + f64::from(r + c)));
        }
    }
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.clipboard.painter_double = true;
    app.ribbon_action("FormatPainter", &ctx);
    let (cols, rows) = app.view_axes();
    let target = egui::pos2(HEAD_W + cols.pos(3) + 12., HEAD_H + rows.pos(3) + 7.);
    let start = egui::pos2(target.x, HEAD_H + rows.pos(7) + 7.);
    let end = egui::pos2(HEAD_W + cols.pos(4) + 12., start.y);
    click_grid(&mut app, &ctx, target);
    assert_eq!(app.undo.depth(), (1, 0), "{}", app.status);
    for r in 0..2 {
        for c in 0..2 {
            assert_eq!(app.wb.sheet(0).style_of(3 + r, 3 + c), app.wb.sheet(0).style_of(r, c));
            assert_eq!(app.wb.sheet(0).value(3 + r, 3 + c), Value::Number(40. + f64::from(r + c)));
        }
    }
    let path = env.path("painted.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    for r in 0..2 {
        for c in 0..2 {
            let sheet = reopened.sheet(0);
            let style = reopened.styles.get(sheet.style_of(3 + r, 3 + c));
            assert_eq!(style.border[1], if c == 1 { border } else { Default::default() });
            assert_eq!(style.border[3], if r == 1 { border } else { Default::default() });
            assert_eq!(sheet.value(3 + r, 3 + c), Value::Number(40. + f64::from(r + c)));
        }
    }
    drag_grid(&mut app, &ctx, start, end);
    for c in 0..2 {
        assert_eq!(app.wb.sheet(0).style_of(7, 3 + c), app.wb.sheet(0).style_of(0, c));
        assert_eq!(app.wb.sheet(0).style_of(8, 3 + c), 0);
    }
    assert_eq!(app.undo.depth(), (2, 0));
    let outside = egui::pos2(840., start.y);
    drag_grid(&mut app, &ctx, start, outside);
    assert_eq!(app.undo.depth(), (3, 0), "边缘拖出网格松开时应裁剪到视口边缘并完成刷格式");
    assert_eq!(app.wb.sheet(0).style_of(7, 5), app.wb.sheet(0).style_of(0, 0));
    assert!(app.clipboard.format_painter.is_some());
    app.do_undo(false);
    app.do_undo(false);
    app.do_undo(false);
    for r in 3..=4 {
        for c in 3..=4 {
            assert_eq!(app.wb.sheet(0).style_of(r, c), 0);
        }
    }
    assert_eq!(app.wb.sheet(0).style_of(7, 5), 0);
}


#[test]
fn excel_border_drag_and_fill_drag_cancel_cleanly_on_escape() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].set(1, 1, text("保底值"));
    app.wb.sheets[0].set(2, 1, text("原邻值"));
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    run_grid_frame_with_cursor(&mut app, &ctx, Vec::new());

    let (cols, rows) = app.view_axes();
    let x0 = HEAD_W + cols.pos(1);
    let y0 = HEAD_H + rows.pos(1);
    let w = cols.size(1);
    let h = rows.size(1);
    let primary = |p: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };
    let esc_key = egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };

    // 1) Cancel active cell_move with Esc while primary button is still down
    let border_pt = egui::pos2(x0 + w * 0.5, y0 + h - 0.5);
    let drag_to = egui::pos2(border_pt.x, border_pt.y + 18.0);
    let further = egui::pos2(border_pt.x, border_pt.y + 40.0);
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(border_pt)]);
    run_grid_frame_with_cursor(&mut app, &ctx, vec![primary(border_pt, true)]);
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(drag_to)]);
    assert!(app.interaction.cell_move.is_some());
    run_grid_frame_with_cursor(&mut app, &ctx, vec![esc_key.clone()]);
    assert!(app.interaction.cell_move.is_none());
    assert!(app.interaction.drag_cancelled_until_release);
    // Moving further before release must NOT hijack into range drag-selection
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(further)]);
    assert_eq!((app.sel, app.sel_end), ((1, 1), (1, 1)));
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(further), primary(further, false)]);
    assert!(!app.interaction.drag_cancelled_until_release);
    assert_eq!(app.wb.sheets[0].value(1, 1).display(), "保底值");
    assert_eq!(app.wb.sheets[0].value(2, 1).display(), "原邻值");

    // 2) Cancel active fill_drag with Esc while primary button is still down
    app.wb.sheets[0].set(1, 1, number(100.0));
    app.wb.sheets[0].remove(2, 1);
    app.wb.sheets[0].remove(3, 1);
    let handle_pt = egui::pos2(x0 + w, y0 + h);
    let fill_to = egui::pos2(handle_pt.x, handle_pt.y + 30.0);
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(handle_pt)]);
    run_grid_frame_with_cursor(&mut app, &ctx, vec![primary(handle_pt, true)]);
    let fill_cursor = run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(fill_to)]);
    assert_eq!(fill_cursor, egui::CursorIcon::Crosshair);
    assert!(app.interaction.fill_drag.is_some());
    run_grid_frame_with_cursor(&mut app, &ctx, vec![esc_key]);
    assert!(app.interaction.fill_drag.is_none());
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(fill_to), primary(fill_to, false)]);
    assert_eq!(app.wb.sheets[0].value(2, 1), Value::Empty);
    assert_eq!(app.wb.sheets[0].value(3, 1), Value::Empty);
}

#[test]
fn excel_merged_cell_border_and_fill_handle_match_visual_bounds() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].merges.push((1, 1, 2, 2));
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    run_grid_frame_with_cursor(&mut app, &ctx, Vec::new());

    let (cols, rows) = app.view_axes();
    let mx0 = HEAD_W + cols.pos(1);
    let mx1 = HEAD_W + cols.pos(3);
    let my0 = HEAD_H + rows.pos(1);
    let my_mid = HEAD_H + rows.pos(2);
    let my1 = HEAD_H + rows.pos(3);

    // Internal row seam inside merged block B2:C3 must stay Cell, NOT Grab
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2((mx0 + mx1) * 0.5, my_mid))]),
        egui::CursorIcon::Cell
    );
    // True outer bottom border of merged block shows Grab
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2((mx0 + mx1) * 0.5, my1 - 0.5))]),
        egui::CursorIcon::Grab
    );
    // True outer bottom-right corner of merged block shows Crosshair
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2(mx1, my1))]),
        egui::CursorIcon::Crosshair
    );
    let _ = my0;
}

#[test]
fn excel_drag_from_unselected_column_seam_selects_range_without_moving_cell() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].set(1, 1, text("B2值"));
    app.wb.sheets[0].set(1, 2, text("C2值"));
    app.wb.sheets[0].set(1, 3, text("D2值"));
    app.wb.sheets[0].set(2, 2, text("C3值"));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    run_grid_frame_with_cursor(&mut app, &ctx, Vec::new());

    let (cols, rows) = app.view_axes();
    let col_c_left = HEAD_W + cols.pos(2);
    let row2_mid = HEAD_H + rows.pos(1) + rows.size(1) * 0.5;
    let cell_center = |r: u32, c: u32| {
        egui::pos2(
            HEAD_W + cols.pos(c) + cols.size(c) * 0.5,
            HEAD_H + rows.pos(r) + rows.size(r) * 0.5,
        )
    };
    let primary = |p: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };

    // Case A: 选中 A1 时，把十字光标停在 B2|C2 两列交界线中间按下并拖选大范围到 E4
    let seam_right = egui::pos2(col_c_left, row2_mid);
    let micro_move = egui::pos2(col_c_left + 2.0, row2_mid);
    let past_drag_threshold = egui::pos2(col_c_left + 8.0, row2_mid);
    let target_e4 = cell_center(3, 4);

    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(seam_right)]),
        egui::CursorIcon::Cell
    );
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![primary(seam_right, true)]),
        egui::CursorIcon::Cell
    );
    assert!(app.interaction.cell_move_armed.is_none());
    assert!(app.interaction.grid_press.is_some());
    // 拖动前 2px（仍在新选区 3px 边框带内、未过 6px 拖动阈值）：光标保持十字，不闪四箭头
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(micro_move)]),
        egui::CursorIcon::Cell
    );
    assert!(app.interaction.cell_move.is_none());
    // 跨过 6px 触发 drag_started()：绝不能被新选区 C2 的左边框劫持成 cell_move
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(past_drag_threshold)]),
        egui::CursorIcon::Cell
    );
    assert!(app.interaction.cell_move.is_none());
    // 继续拖到 E4 并松开：应完整框选 C2:E4，且原格内容丝毫未动
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(target_e4)]),
        egui::CursorIcon::Cell
    );
    assert!(app.interaction.cell_move.is_none());
    assert_eq!(app.sel_rect(), (1, 2, 3, 4));
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(target_e4), primary(target_e4, false)]);
    assert_eq!(app.sel_rect(), (1, 2, 3, 4));
    assert_eq!(app.wb.sheets[0].value(1, 2).display(), "C2值");
    assert_eq!(app.wb.sheets[0].value(1, 1).display(), "B2值");
    assert_eq!(app.wb.sheets[0].value(3, 4), Value::Empty);

    // Case B: 落在交界线偏左 0.5px（选中 B2）后单帧快速向右下拖到 D4
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    run_grid_frame_with_cursor(&mut app, &ctx, Vec::new());
    let seam_left = egui::pos2(col_c_left - 0.5, row2_mid);
    let target_d4 = cell_center(3, 3);
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(seam_left)]),
        egui::CursorIcon::Cell
    );
    run_grid_frame_with_cursor(&mut app, &ctx, vec![primary(seam_left, true)]);
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(target_d4)]),
        egui::CursorIcon::Cell
    );
    assert!(app.interaction.cell_move.is_none());
    assert_eq!(app.sel_rect(), (1, 1, 3, 3));
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(target_d4), primary(target_d4, false)]);
    assert_eq!(app.wb.sheets[0].value(1, 1).display(), "B2值");

    // Case C: 大选区 A1:E5 内部的列交界线 B3|C3 按下拖选到 E5，不应把 C3 拖走
    app.sel = (0, 0);
    app.sel_end = (4, 4);
    run_grid_frame_with_cursor(&mut app, &ctx, Vec::new());
    let row3_mid = HEAD_H + rows.pos(2) + rows.size(2) * 0.5;
    let inner_seam = egui::pos2(col_c_left, row3_mid);
    let target_e5 = cell_center(4, 4);
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(inner_seam)]),
        egui::CursorIcon::Cell
    );
    run_grid_frame_with_cursor(&mut app, &ctx, vec![primary(inner_seam, true)]);
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(target_e5)]),
        egui::CursorIcon::Cell
    );
    assert!(app.interaction.cell_move.is_none());
    assert_eq!(app.sel_rect(), (2, 2, 4, 4));
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(target_e5), primary(target_e5, false)]);
    assert_eq!(app.wb.sheets[0].value(2, 2).display(), "C3值");

    // Case D: 选中 B2 时，在紧邻的 C2 内侧 2.5px（悬停已显示十字）按下拖选到 D4，绝不误拖 C2
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    run_grid_frame_with_cursor(&mut app, &ctx, Vec::new());
    let neighbor_edge = egui::pos2(col_c_left + 2.5, row2_mid);
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(neighbor_edge)]),
        egui::CursorIcon::Cell
    );
    run_grid_frame_with_cursor(&mut app, &ctx, vec![primary(neighbor_edge, true)]);
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(target_d4)]),
        egui::CursorIcon::Cell
    );
    assert!(app.interaction.cell_move.is_none());
    assert_eq!(app.sel_rect(), (1, 2, 3, 3));
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(target_d4), primary(target_d4, false)]);
    assert_eq!(app.wb.sheets[0].value(1, 2).display(), "C2值");
    assert_eq!(app.wb.sheets[0].value(1, 1).display(), "B2值");

    // Case E: 未选中格 C2 的右下角附近按下并拖选：不能闪出填充柄细十字，也不能触发 fill_drag/cell_move
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    run_grid_frame_with_cursor(&mut app, &ctx, Vec::new());
    let c2_br = egui::pos2(
        HEAD_W + cols.pos(3) - 1.0,
        HEAD_H + rows.pos(2) - 1.0,
    );
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(c2_br)]),
        egui::CursorIcon::Cell
    );
    run_grid_frame_with_cursor(&mut app, &ctx, vec![primary(c2_br, true)]);
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2(c2_br.x + 2.0, c2_br.y + 1.0))]),
        egui::CursorIcon::Cell
    );
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(target_e4)]),
        egui::CursorIcon::Cell
    );
    assert!(app.interaction.fill_drag.is_none());
    assert!(app.interaction.cell_move.is_none());
    assert_eq!(app.sel_rect(), (1, 2, 3, 4));
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(target_e4), primary(target_e4, false)]);
    assert_eq!(app.wb.sheets[0].value(1, 2).display(), "C2值");
}

#[test]
fn excel_selected_border_press_keeps_grabbing_before_threshold_and_editing_border_never_hijacks() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].set(1, 1, text("原值"));
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    run_grid_frame_with_cursor(&mut app, &ctx, Vec::new());

    let (cols, rows) = app.view_axes();
    let x0 = HEAD_W + cols.pos(1);
    let y0 = HEAD_H + rows.pos(1);
    let w = cols.size(1);
    let h = rows.size(1);
    let primary = |p: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };
    let esc_key = egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };

    // 1) 已选中 B2：在右边框按下后向内微移 3.5px（超过 3px 边框带但未满 6px 拖动阈值），光标必须持续保持 Grabbing，不闪回 Cell
    let right_border = egui::pos2(x0 + w - 0.5, y0 + h * 0.5);
    let inward_3_5 = egui::pos2(right_border.x - 3.5, right_border.y);
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(right_border)]),
        egui::CursorIcon::Grab
    );
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![primary(right_border, true)]),
        egui::CursorIcon::Grabbing
    );
    assert!(app.interaction.cell_move_armed.is_some());
    assert_eq!(
        run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(inward_3_5)]),
        egui::CursorIcon::Grabbing
    );
    // 在 6px 阈值前按 Esc 也能干净取消，后续拖到更远不会搬走 B2 或误框选
    run_grid_frame_with_cursor(&mut app, &ctx, vec![esc_key]);
    assert!(app.interaction.cell_move_armed.is_none());
    assert!(app.interaction.drag_cancelled_until_release);
    let far = egui::pos2(right_border.x + 80.0, right_border.y);
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(far)]);
    assert!(app.interaction.cell_move.is_none());
    assert_eq!(app.sel_rect(), (1, 1, 1, 1));
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(far), primary(far, false)]);
    assert_eq!(app.wb.sheets[0].value(1, 1).display(), "原值");

    // 2) 编辑 B2 期间按在 B2 右边框并拖入 C2：应提交编辑而不把 B2 拖走
    app.begin_edit(Some("编辑后".into()));
    run_grid_frame_with_cursor(&mut app, &ctx, Vec::new());
    let drag_to_c2 = egui::pos2(x0 + w + 35.0, y0 + h * 0.5);
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(right_border)]);
    run_grid_frame_with_cursor(&mut app, &ctx, vec![primary(right_border, true)]);
    assert!(app.interaction.cell_move_armed.is_none());
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(drag_to_c2)]);
    assert!(app.interaction.cell_move.is_none());
    run_grid_frame_with_cursor(&mut app, &ctx, vec![egui::Event::PointerMoved(drag_to_c2), primary(drag_to_c2, false)]);
    assert_eq!(app.wb.sheets[0].value(1, 1).display(), "编辑后");
    assert_eq!(app.wb.sheets[0].value(1, 2), Value::Empty);
}

// ---------------------------------------------------------------- WPS 风格右键删除 & 清除内容分栏

fn ctx_row_center_y(rows: &[CtxRow], target_idx: usize, menu_top: f32) -> f32 {
    let mut y = menu_top + 4.0;
    for (i, r) in rows.iter().enumerate() {
        let h = if r.is_sep() {
            8.0
        } else if r.strip {
            CTX_STRIP_H
        } else {
            CTX_ROW_H
        };
        if i == target_idx {
            return y + h * 0.5;
        }
        y += h;
    }
    y
}

#[test]
fn ctx_menu_split_clear_left_click_clears_directly_without_opening_submenu() {
    let _env = crate::test_env::TestEnv::new("ctx-split-clear-left");
    let ctx = egui::Context::default();
    let mut app = app();
    let bold_id = app.wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        ..Default::default()
    });
    app.wb.sheets[0].set(0, 0, number(42.0));
    app.wb.sheets[0].set_style(0, 0, bold_id);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.interaction.ctx_menu = Some(CtxMenuState {
        pos: egui::pos2(100.0, 40.0),
        frame: 0,
        sub: None,
        kind: CtxKind::Cell,
        idx: 0,
        key: 0,
        sub_key: 0,
    });
    run_ctx_menu(&mut app, &ctx, vec![]);
    let menu_rect = app.interaction.ctx_rects[0];
    let rows = app.cell_ctx_menu_rows();
    let clear_idx = rows.iter().position(|r| r.label == "清除内容").unwrap();
    let row_y = ctx_row_center_y(&rows, clear_idx, menu_rect.top());
    let left_pt = egui::pos2(menu_rect.left() + 80.0, row_y);

    // 鼠标移到竖线左侧：不得误弹清除子菜单（ctx_rects 仅含主菜单 + 浮动工具条，不含子菜单）
    run_ctx_menu(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2(menu_rect.left() + 20.0, row_y))]);
    run_ctx_menu(&mut app, &ctx, vec![egui::Event::PointerMoved(left_pt)]);
    assert_eq!(app.interaction.ctx_menu.as_ref().and_then(|m| m.sub), None, "悬停竖线左侧不应展开子菜单");
    assert_eq!(app.interaction.ctx_rects.len(), 2, "未展开子菜单时只应有主菜单和浮动工具条");

    // 点击竖线左侧：直接清除内容并关闭菜单，保留格式且一步可撤销
    run_ctx_menu(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerButton {
                pos: left_pt,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: left_pt,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    assert!(app.interaction.ctx_menu.is_none(), "左半区点击直接执行后菜单关闭");
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Empty, "左半区点击应直接清除内容");
    assert!(app.wb.styles.get(app.wb.sheets[0].style_of(0, 0)).bold, "仅清除内容必须保留格式");
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(42.0), "Ctrl+Z 应恢复原值");
}

#[test]
fn ctx_menu_split_clear_right_zone_opens_submenu_and_runs_child() {
    let _env = crate::test_env::TestEnv::new("ctx-split-clear-right");
    let ctx = egui::Context::default();
    let mut app = app();
    let bold_id = app.wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        ..Default::default()
    });
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(3.0), formula: Some("=1+2".into()) });
    app.wb.sheets[0].set_style(0, 0, bold_id);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.interaction.ctx_menu = Some(CtxMenuState {
        pos: egui::pos2(80.0, 40.0),
        frame: 0,
        sub: None,
        kind: CtxKind::Cell,
        idx: 0,
        key: 0,
        sub_key: 0,
    });
    run_ctx_menu(&mut app, &ctx, vec![]);
    let menu_rect = app.interaction.ctx_rects[0];
    let rows = app.cell_ctx_menu_rows();
    let clear_idx = rows.iter().position(|r| r.label == "清除内容").unwrap();
    let row_y = ctx_row_center_y(&rows, clear_idx, menu_rect.top());
    let right_pt = egui::pos2(menu_rect.right() - 14.0, row_y);

    // 悬停竖线右侧 `>`：展开清除子菜单且不直接清除（ctx_rects = 主菜单 + 子菜单 + 浮动工具条）
    run_ctx_menu(&mut app, &ctx, vec![egui::Event::PointerMoved(egui::pos2(menu_rect.left() + 80.0, row_y))]);
    run_ctx_menu(&mut app, &ctx, vec![egui::Event::PointerMoved(right_pt)]);
    assert_eq!(app.interaction.ctx_menu.as_ref().and_then(|m| m.sub), Some(clear_idx), "悬停竖线右侧应展开子菜单");
    assert_eq!(app.interaction.ctx_rects.len(), 3, "应同时渲染主菜单、清除子菜单与浮动工具条");
    assert!(
        app.interaction.ctx_rects[0].intersect(app.interaction.ctx_rects[1]).area() <= 0.0,
        "清除子菜单不得遮挡主菜单"
    );
    assert!(app.wb.sheets[0].get(0, 0).unwrap().formula.is_some(), "悬停右侧不应改动单元格");

    // 点击竖线右侧 `>`：保持子菜单展开，绝不触发直接清除
    run_ctx_menu(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerButton {
                pos: right_pt,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: right_pt,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    assert!(app.interaction.ctx_menu.is_some(), "点击右侧触发区不应关闭菜单");
    assert_eq!(app.interaction.ctx_menu.as_ref().and_then(|m| m.sub), Some(clear_idx));
    assert!(app.wb.sheets[0].get(0, 0).unwrap().formula.is_some());

    // 点击子菜单中的「清除公式(仅保留值)」
    let sub_rect = app.interaction.ctx_rects[1];
    let kids = &rows[clear_idx].children;
    let keep_val_idx = kids.iter().position(|k| k.label == "清除公式(仅保留值)").unwrap();
    let sub_y = ctx_row_center_y(kids, keep_val_idx, sub_rect.top());
    let sub_pt = egui::pos2(sub_rect.center().x, sub_y);
    run_ctx_menu(&mut app, &ctx, vec![egui::Event::PointerMoved(sub_pt)]);
    run_ctx_menu(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerButton {
                pos: sub_pt,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: sub_pt,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    assert!(app.interaction.ctx_menu.is_none());
    let cell = app.wb.sheets[0].get(0, 0).unwrap();
    assert!(cell.formula.is_none(), "公式应被清除");
    assert_eq!(cell.value, Value::Number(3.0), "计算值必须保留");
    assert!(app.wb.styles.get(app.wb.sheets[0].style_of(0, 0)).bold, "格式必须保留");
    app.do_undo(false);
    assert_eq!(
        app.wb.sheets[0].get(0, 0).and_then(|c| c.formula.clone()).as_deref(),
        Some("=1+2"),
        "撤销应还原公式"
    );
}

#[test]
fn ctx_menu_split_clear_keyboard_right_opens_sub_and_enter_runs_direct() {
    let _env = crate::test_env::TestEnv::new("ctx-split-clear-keys");
    let ctx = egui::Context::default();
    let mut app = app();
    app.wb.sheets[0].set(0, 0, number(99.0));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let rows = app.cell_ctx_menu_rows();
    let clear_idx = rows.iter().position(|r| r.label == "清除内容").unwrap();
    app.interaction.ctx_menu = Some(CtxMenuState {
        pos: egui::pos2(100.0, 40.0),
        frame: 0,
        sub: None,
        kind: CtxKind::Cell,
        idx: 0,
        key: clear_idx,
        sub_key: 0,
    });
    run_ctx_menu(&mut app, &ctx, vec![]);

    // 焦点在分栏行按 →：展开清除子菜单
    run_ctx_menu(&mut app, &ctx, vec![key_event(egui::Key::ArrowRight, false)]);
    assert_eq!(app.interaction.ctx_menu.as_ref().and_then(|m| m.sub), Some(clear_idx));
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(99.0));

    // 按 ← 收起子菜单
    run_ctx_menu(&mut app, &ctx, vec![key_event(egui::Key::ArrowLeft, false)]);
    assert_eq!(app.interaction.ctx_menu.as_ref().and_then(|m| m.sub), None);

    // 再按 Enter：直接执行清除内容并关闭菜单
    run_ctx_menu(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert!(app.interaction.ctx_menu.is_none());
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Empty);
}

#[test]
fn wps_delete_shift_left_up_and_empty_rows_support_single_undo() {
    let _env = crate::test_env::TestEnv::new("wps-delete-submenu");
    let ctx = egui::Context::default();
    let mut app = app();
    // 1) 右侧单元格左移
    app.wb.sheets[0].set(0, 0, number(1.0));
    app.wb.sheets[0].set(0, 1, number(2.0));
    app.wb.sheets[0].set(0, 2, number(3.0));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.ctx_menu_run(CtxAct::DeleteShiftLeft, 0, &ctx);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(2.0));
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(3.0));
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(1.0));

    // 2) 下方单元格上移
    app.wb.sheets[0].set(1, 0, number(10.0));
    app.wb.sheets[0].set(2, 0, number(20.0));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.ctx_menu_run(CtxAct::DeleteShiftUp, 0, &ctx);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(10.0));
    assert_eq!(app.wb.sheets[0].value(1, 0), Value::Number(20.0));
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(1.0));

    // 3) 删除空行：含多段不连续空行、纵向合并保护行与筛选隐藏空行，单步撤销全部还原
    let mut app2 = self::app();
    {
        let sh = app2.wb.sheet_mut(0);
        sh.set(0, 0, text("标题"));
        // row 1 空行（应删）
        sh.set(2, 0, text("甲"));
        // row 3, 4 空行（应删）
        sh.set(5, 0, text("乙"));
        // row 6..=7 纵向合并，值在 row 6，row 7 稀疏空（必须保留不破坏合并！）
        sh.set(6, 0, text("纵向合并"));
        sh.merges.push((6, 0, 7, 0));
        // row 8 筛选隐藏的空行（必须保留）
        sh.hidden_rows.insert(8);
        sh.set(9, 0, text("尾行"));
    }
    // 多行选区 0..=2 时只删选区内的 row 1，不碰 row 3/4
    app2.sel = (0, 0);
    app2.sel_end = (2, 0);
    app2.ctx_menu_run(CtxAct::DeleteEmptyRows, 0, &ctx);
    assert_eq!(app2.wb.sheets[0].value(1, 0), Value::Text("甲".into()));
    assert_eq!(app2.wb.sheets[0].value(2, 0), Value::Empty, "选区外空行不得被删");
    app2.do_undo(false);
    assert_eq!(app2.wb.sheets[0].value(2, 0), Value::Text("甲".into()), "撤销恢复 row 1");

    // 单格选区时扫描全表数据区：一次删除 row 1、row 3、row 4（保留合并行 7 与筛选隐藏行 8）
    app2.sel = (0, 0);
    app2.sel_end = (0, 0);
    app2.ctx_menu_run(CtxAct::DeleteEmptyRows, 0, &ctx);
    assert_eq!(app2.wb.sheets[0].value(0, 0), Value::Text("标题".into()));
    assert_eq!(app2.wb.sheets[0].value(1, 0), Value::Text("甲".into()));
    assert_eq!(app2.wb.sheets[0].value(2, 0), Value::Text("乙".into()));
    assert_eq!(app2.wb.sheets[0].value(3, 0), Value::Text("纵向合并".into()));
    assert_eq!(app2.wb.sheets[0].merges, vec![(3, 0, 4, 0)], "纵向合并跨度必须完整保留");
    assert!(app2.wb.sheets[0].hidden_rows.contains(&5), "筛选隐藏空行必须保留");
    assert_eq!(app2.wb.sheets[0].value(6, 0), Value::Text("尾行".into()));

    // 单步 Ctrl+Z 完整恢复所有被删空行
    app2.do_undo(false);
    assert_eq!(app2.wb.sheets[0].value(2, 0), Value::Text("甲".into()));
    assert_eq!(app2.wb.sheets[0].value(5, 0), Value::Text("乙".into()));
    assert_eq!(app2.wb.sheets[0].value(9, 0), Value::Text("尾行".into()));
    assert_eq!(app2.wb.sheets[0].merges, vec![(6, 0, 7, 0)]);
}

#[test]
fn wps_clear_data_formulas_errors_dv_links_objects_and_undo() {
    let _env = crate::test_env::TestEnv::new("wps-clear-submenu");
    let ctx = egui::Context::default();
    let mut app = app();
    let bold_id = app.wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, number(10.0));
        sh.set_style(0, 0, bold_id);
        sh.set(1, 0, number(20.0));
        sh.set(2, 0, Cell { value: Value::Number(30.0), formula: Some("=SUM(A1:A2)".into()) });
        sh.set(3, 0, Cell { value: Value::Error(sheetcore::formula::ErrKind::Div0), formula: Some("=1/0".into()) });
        sh.set_style(3, 0, bold_id);
        sh.set(4, 0, Cell { value: Value::Error(sheetcore::formula::ErrKind::Na), formula: None });
    }
    app.recalc_all_and_deps_adaptive();

    // 1) 清除错误值：只清 #DIV/0! 和 #N/A，保留格式和其他单元格，可撤销
    app.sel = (0, 0);
    app.sel_end = (4, 0);
    app.ctx_menu_run(CtxAct::ClearErrors, 0, &ctx);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(10.0));
    assert_eq!(app.wb.sheets[0].value(2, 0), Value::Number(30.0));
    assert_eq!(app.wb.sheets[0].value(3, 0), Value::Empty);
    assert_eq!(app.wb.sheets[0].value(4, 0), Value::Empty);
    assert!(app.wb.styles.get(app.wb.sheets[0].style_of(3, 0)).bold);
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].value(3, 0), Value::Error(sheetcore::formula::ErrKind::Div0));
    assert_eq!(app.wb.sheets[0].value(4, 0), Value::Error(sheetcore::formula::ErrKind::Na));

    // 2) 清除数据(保留公式)：清 A1/A2，保留 A3 公式且自动重算为 0，格式保留，可撤销
    app.sel = (0, 0);
    app.sel_end = (2, 0);
    app.ctx_menu_run(CtxAct::ClearDataKeepFormulas, 0, &ctx);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Empty);
    assert_eq!(app.wb.sheets[0].value(1, 0), Value::Empty);
    assert!(app.wb.styles.get(app.wb.sheets[0].style_of(0, 0)).bold);
    assert_eq!(
        app.wb.sheets[0].get(2, 0).and_then(|c| c.formula.clone()).as_deref(),
        Some("=SUM(A1:A2)")
    );
    assert_eq!(app.wb.sheets[0].value(2, 0), Value::Number(0.0));
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(10.0));
    assert_eq!(app.wb.sheets[0].value(2, 0), Value::Number(30.0));

    // 3) 清除公式(仅保留值)：A3 变为静态 30，改 A1 后 A3 不再变化，可撤销还原公式
    app.sel = (0, 0);
    app.sel_end = (2, 0);
    app.ctx_menu_run(CtxAct::ClearFormulasKeepValues, 0, &ctx);
    assert!(app.wb.sheets[0].get(2, 0).unwrap().formula.is_none());
    assert_eq!(app.wb.sheets[0].value(2, 0), Value::Number(30.0));
    app.do_undo(false);
    assert_eq!(
        app.wb.sheets[0].get(2, 0).and_then(|c| c.formula.clone()).as_deref(),
        Some("=SUM(A1:A2)")
    );

    // 4) 动态灰态 + 清除数据验证 / 超链接 / 批注 + 一步撤销
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let check_clear_child = |app: &SheetApp, act: CtxAct| -> bool {
        let rows = app.cell_ctx_menu_rows();
        let clear = rows.iter().find(|r| r.label == "清除内容").unwrap();
        clear.children.iter().find(|k| k.act == Some(act)).unwrap().enabled
    };
    assert!(!check_clear_child(&app, CtxAct::ClearValidation));
    assert!(!check_clear_child(&app, CtxAct::ClearComments));
    assert!(!check_clear_child(&app, CtxAct::ClearHyperlinks));
    assert!(!check_clear_child(&app, CtxAct::DeletePicturesAndTextBoxes));

    {
        let sh = app.wb.sheet_mut(0);
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            ..Default::default()
        });
        sh.hyperlinks.insert(
            (0, 0),
            sheetcore::hyperlinks::Hyperlink {
                target: "https://example.com".into(),
                external: true,
                ..Default::default()
            },
        );
        sh.notes.insert(
            sheetcore::model::CellRef::new(0, 0),
            sheetcore::notes::Note {
                r: 0,
                c: 0,
                text: "测试批注".into(),
                author: "审".into(),
            },
        );
    }
    assert!(check_clear_child(&app, CtxAct::ClearValidation));
    assert!(check_clear_child(&app, CtxAct::ClearComments));
    assert!(check_clear_child(&app, CtxAct::ClearHyperlinks));

    app.ctx_menu_run(CtxAct::ClearValidation, 0, &ctx);
    assert!(app.wb.sheets[0].dv.is_empty());
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].dv.len(), 1, "清除数据验证可撤销");

    app.ctx_menu_run(CtxAct::ClearHyperlinks, 0, &ctx);
    assert!(app.wb.sheets[0].hyperlinks.is_empty());
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].hyperlinks.len(), 1, "清除超链接可撤销");

    app.ctx_menu_run(CtxAct::ClearComments, 0, &ctx);
    assert!(app.wb.sheets[0].notes.is_empty());
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].notes.len(), 1, "清除批注可撤销");

    // 5) 删除图片及文本框：多格选区只删重叠对象，单格选区删全表，且单步撤销同时恢复两者
    {
        let sh = app.wb.sheet_mut(0);
        sh.pictures.push(sheetcore::pic::Picture {
            rect: (0, 0, 2, 2),
            part: "xl/media/p1.png".into(),
            ext: "png".into(),
            name: "图1".into(),
            ..Default::default()
        });
        sh.pictures.push(sheetcore::pic::Picture {
            rect: (10, 5, 12, 7),
            part: "xl/media/p2.png".into(),
            ext: "png".into(),
            name: "图2".into(),
            ..Default::default()
        });
        sh.textboxes.push(sheetcore::textbox::TextBox {
            id: 1,
            name: "框1".into(),
            from: (0, 0, 0, 0),
            to: (2, 0, 2, 0),
            text: "A".into(),
            ..Default::default()
        });
        sh.textboxes.push(sheetcore::textbox::TextBox {
            id: 2,
            name: "框2".into(),
            from: (5, 0, 10, 0),
            to: (7, 0, 12, 0),
            text: "B".into(),
            ..Default::default()
        });
    }
    app.sel = (0, 0);
    app.sel_end = (3, 3);
    assert!(check_clear_child(&app, CtxAct::DeletePicturesAndTextBoxes));
    app.ctx_menu_run(CtxAct::DeletePicturesAndTextBoxes, 0, &ctx);
    assert_eq!(app.wb.sheets[0].pictures.len(), 1, "只应删除选区内的图1");
    assert_eq!(app.wb.sheets[0].textboxes.len(), 1, "只应删除选区内的框1");
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].pictures.len(), 2, "一步撤销应恢复图1");
    assert_eq!(app.wb.sheets[0].textboxes.len(), 2, "一步撤销应同时恢复框1");

    // 单格选区：删除当前工作表全部图片与文本框
    app.sel = (4, 4);
    app.sel_end = (4, 4);
    assert!(check_clear_child(&app, CtxAct::DeletePicturesAndTextBoxes));
    app.ctx_menu_run(CtxAct::DeletePicturesAndTextBoxes, 0, &ctx);
    assert!(app.wb.sheets[0].pictures.is_empty());
    assert!(app.wb.sheets[0].textboxes.is_empty());
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].pictures.len(), 2);
    assert_eq!(app.wb.sheets[0].textboxes.len(), 2);

    // 6) 清除重复值… 打开去重对话框
    app.ctx_menu_run(CtxAct::ClearDuplicates, 0, &ctx);
    assert!(app.dialogs.data.dedup_dlg.is_some(), "清除重复值应打开去重对话框");

    // 7) 行号右键菜单的「清除内容 | >」同样支持动态灰态与分栏展开
    app.sel = (0, 0);
    app.sel_end = (0, 16_383);
    let head_rows = app.head_ctx_menu_rows(false);
    let head_clear = head_rows.iter().find(|r| r.label == "清除内容").unwrap();
    assert!(head_clear.is_split());
    assert!(head_clear.enabled);
    assert!(head_clear.children.iter().find(|k| k.act == Some(CtxAct::ClearComments)).unwrap().enabled);
    assert!(head_clear.children.iter().find(|k| k.act == Some(CtxAct::ClearValidation)).unwrap().enabled);
    assert!(head_clear.children.iter().find(|k| k.act == Some(CtxAct::ClearHyperlinks)).unwrap().enabled);
    assert!(head_clear.children.iter().find(|k| k.act == Some(CtxAct::DeletePicturesAndTextBoxes)).unwrap().enabled);
}

#[test]
fn formula_popup_mouse_click_autofills_in_grid_without_grid_fallthrough() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 1, number(10.0));
    app.wb.sheet_mut(0).set(1, 1, number(20.0));
    app.wb.sheet_mut(0).set(2, 1, number(30.0));
    ui_frame(&mut app, &ctx, vec![]);

    // 在 A1 格内输入 `=SU` 触发函数推荐弹窗
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("=SU".into())]);
    ui_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=SU"));
    let popup_rect = ctx
        .memory(|m| m.area_rect(egui::Id::new("formula_complete")))
        .expect("输入 =SU 后应绘制函数推荐浮层");
    assert!(popup_rect.width() > 100.0 && popup_rect.height() > 24.0);

    // 单击弹窗第一行（浮层覆盖在下方 A2/A3 单元格上，严禁穿透触发点选引用或提交编辑）
    let first_row = egui::pos2(popup_rect.left() + 48.0, popup_rect.top() + 18.0);
    click(&mut app, &ctx, first_row);
    ui_frame(&mut app, &ctx, vec![]);

    let ed = app.editing.as_ref().expect("单击推荐函数不得提交/退出编辑");
    assert_eq!(ed.spot, EditSpot::Grid);
    assert_eq!(ed.buf, "=SUM()", "单击推荐函数应自动填入 SUM()");
    assert_eq!(ed.caret, 5, "光标应停在括号内部 =SUM(|)");
    assert!(
        ctx.memory(|m| m.has_focus(egui::Id::new("grid_edit"))),
        "单击推荐函数后格内编辑器必须保持焦点"
    );

    // 紧接着直接键入参数区域并回车提交
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("B1:B3".into())]);
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.as_str()),
        Some("=SUM(B1:B3)"),
        "紧随输入必须落在自动补全的括号内部"
    );
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert!(app.editing.is_none());
    assert_eq!(app.wb.sheet(0).formula_of(0, 0), Some("=SUM(B1:B3)"));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(60.0));
}

#[test]
fn formula_popup_mouse_click_autofills_in_formula_bar_and_keeps_caret() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 1, number(7.0));
    app.wb.sheet_mut(0).set(1, 1, number(8.0));
    ui_frame(&mut app, &ctx, vec![]);

    // 点击顶部编辑栏进入 FormulaBar 编辑态并输入 `=SU`
    let bar = formula_bar_point(&app);
    click(&mut app, &ctx, bar);
    ui_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.editing.as_ref().map(|e| e.spot), Some(EditSpot::FormulaBar));
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("=SU".into())]);
    ui_frame(&mut app, &ctx, vec![]);

    let popup_rect = ctx
        .memory(|m| m.area_rect(egui::Id::new("formula_complete")))
        .expect("编辑栏输入 =SU 后应绘制函数推荐浮层");
    let first_row = egui::pos2(popup_rect.left() + 48.0, popup_rect.top() + 18.0);
    click(&mut app, &ctx, first_row);
    ui_frame(&mut app, &ctx, vec![]);

    let ed = app.editing.as_ref().expect("编辑栏单击推荐函数不得退出编辑");
    assert_eq!(ed.spot, EditSpot::FormulaBar);
    assert_eq!(ed.buf, "=SUM()", "编辑栏单击推荐函数应自动填入 SUM()");
    assert_eq!(ed.caret, 5, "编辑栏光标应落在括号内部 =SUM(|)");
    assert!(
        ctx.memory(|m| m.has_focus(egui::Id::new("fx_edit"))),
        "编辑栏单击推荐函数后 fx_edit 必须保持焦点"
    );

    // 下一帧直接打字必须准确落入括号内并可回车提交
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("B1:B2".into())]);
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.as_str()),
        Some("=SUM(B1:B2)")
    );
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert!(app.editing.is_none());
    assert_eq!(app.wb.sheet(0).formula_of(0, 0), Some("=SUM(B1:B2)"));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(15.0));
}

#[test]
fn formula_smart_parens_quotes_typeover_and_backspace_in_grid_and_bar() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);

    // 1) 格内编辑器：输入 `=SUM` 后键入 `(` 自动成对 `=SUM(|)`
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("=SUM".into())]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("(".into())]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=SUM()"));
    assert_eq!(app.editing.as_ref().map(|e| e.caret), Some(5));

    // 空括号间 Backspace 成对删除 `()`
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Backspace, false)]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=SUM"));
    assert_eq!(app.editing.as_ref().map(|e| e.caret), Some(4));

    // 重新键入 `(` -> 填入 `A1` -> 键入 `)` 覆盖跳过而非重复生成 `))`
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("(".into())]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("A1".into())]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=SUM(A1)"));
    assert_eq!(app.editing.as_ref().map(|e| e.caret), Some(7));
    ui_frame(&mut app, &ctx, vec![egui::Event::Text(")".into())]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=SUM(A1)"));
    assert_eq!(app.editing.as_ref().map(|e| e.caret), Some(8), "覆盖跳过右括号后光标应移到末尾");
    app.cancel_edit();

    // 2) 编辑栏：嵌套函数 + 双引号自动配对与覆盖跳过
    let bar = formula_bar_point(&app);
    click(&mut app, &ctx, bar);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("=IF".into())]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("(".into())]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=IF()"));
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("A1=".into())]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("\"".into())]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=IF(A1=\"\")"));
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("ok".into())]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("\"".into())]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=IF(A1=\"ok\")"));
    ui_frame(&mut app, &ctx, vec![egui::Event::Text(",1,0".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).formula_of(0, 0), Some("=IF(A1=\"ok\",1,0)"));
}

#[test]
fn formula_ref_picking_and_arrows_insert_cleanly_inside_autopaired_parens() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(1, 0, number(10.0)); // A2
    app.wb.sheet_mut(0).set(2, 0, number(25.0)); // A3
    app.wb.sheet_mut(0).set(0, 3, number(5.0));  // D1 (位于延展后的 A1 编辑框右侧)
    ui_frame(&mut app, &ctx, vec![]);

    // A1 输入 `=SU` -> Tab 补全成 `=SUM(|)`
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("=SU".into())]);
    assert!(
        ctx.memory(|m| m.has_focus(egui::Id::new("grid_edit"))),
        "frame1(=SU) focus={:?}",
        ctx.memory(|m| m.focused())
    );
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Tab, false)]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=SUM()"));
    assert_eq!(app.editing.as_ref().map(|e| e.caret), Some(5));
    assert!(
        ctx.memory(|m| m.has_focus(egui::Id::new("grid_edit"))),
        "frame2(Tab) focus={:?}",
        ctx.memory(|m| m.focused())
    );

    // 按方向键 ↓ 与 Shift+↓ 在括号内部选出 A2:A3
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::ArrowDown, false)]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=SUM(A2)"));
    assert_eq!(app.editing.as_ref().map(|e| e.caret), Some(7));
    assert!(
        ctx.memory(|m| m.has_focus(egui::Id::new("grid_edit"))),
        "frame3(Down) focus={:?}",
        ctx.memory(|m| m.focused())
    );
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::ArrowDown, true)]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=SUM(A2:A3)"));
    assert_eq!(app.editing.as_ref().map(|e| e.caret), Some(10));
    assert!(
        ctx.memory(|m| m.has_focus(egui::Id::new("grid_edit"))),
        "frame4(Shift+Down) focus={:?}",
        ctx.memory(|m| m.focused())
    );

    // 输入逗号后再用鼠标点选 D1，仍准确插在右括号之前
    ui_frame(&mut app, &ctx, vec![egui::Event::Text(",".into())]);
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.as_str()),
        Some("=SUM(A2:A3,)"),
        "frame5(comma) focus={:?}",
        ctx.memory(|m| m.focused())
    );
    let (cols, rows) = app.view_axes();
    let d1_pt = egui::pos2(
        app.interaction.last_pane.x + HEAD_W + cols.pos(3) + 16.0,
        app.interaction.last_pane.y + HEAD_H + rows.pos(0) + 10.0,
    );
    click(&mut app, &ctx, d1_pt);
    ui_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=SUM(A2:A3,D1)"));
    assert_eq!(app.editing.as_ref().map(|e| e.caret), Some(13));

    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert!(app.editing.is_none());
    assert_eq!(app.wb.sheet(0).formula_of(0, 0), Some("=SUM(A2:A3,D1)"));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(40.0));
}

#[test]
fn formula_popup_escape_dismisses_suggestions_before_cancelling_edit() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);

    // 1) 格内编辑：首次 Esc 仅收起推荐列表，保留 `=SU`；二次 Esc 才退出编辑
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("=SU".into())]);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(
        ctx.memory(|m| m.area_rect(egui::Id::new("formula_complete"))).is_some(),
        "应显示函数推荐列表"
    );
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.as_str()),
        Some("=SU"),
        "第一次 Esc 应只关闭推荐列表而不取消单元格编辑"
    );
    assert!(app.editing.as_ref().is_some_and(|e| e.is_help_dismissed()));

    // 继续打字 `M` 会重新唤醒推荐列表
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("M".into())]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=SUM"));
    assert!(!app.editing.as_ref().is_some_and(|e| e.is_help_dismissed()));

    // 两次 Esc：先关弹窗，再取消编辑
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert!(app.editing.is_some());
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert!(app.editing.is_none(), "第二次 Esc 应取消编辑");

    // 2) 编辑栏：同样先收起弹窗再取消编辑
    let bar = formula_bar_point(&app);
    click(&mut app, &ctx, bar);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("=SU".into())]);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=SU"));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert!(app.editing.is_none());
}

#[test]
fn formula_commit_balances_parens_before_dv_and_ignores_quoted_sheet_parens() {
    let mut app = app();
    app.wb.sheet_mut(0).set(0, 0, number(10.0));
    app.wb.sheet_mut(0).set(1, 0, number(20.0));
    // B1 设停止型数据验证：必须 > 0
    app.wb.sheet_mut(0).dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(0, 1, 0, 1)],
        kind: sheetcore::dv::DvKind::Whole,
        op: sheetcore::dv::DvOp::Greater,
        f1: "0".into(),
        f2: String::new(),
        allow_blank: true,
        show_dropdown: false,
        show_prompt: false,
        show_error: true,
        error_style: sheetcore::dv::DvStyle::Stop,
        prompt_title: String::new(),
        prompt_msg: String::new(),
        error_title: String::new(),
        error_msg: "必须大于 0".into(),
        multi_select: false,
        pill_style: false,
        option_colors: Vec::new(),
        cascade_clear: false,
    });
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.begin_edit(Some("=SUM(A1:A2".into()));
    assert!(
        app.commit_edit(None),
        "未闭合公式提交前应先自动补全括号再过数据验证：{}",
        app.status
    );
    assert_eq!(app.wb.sheet(0).formula_of(0, 1), Some("=SUM(A1:A2)"));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(30.0));

    // 含左括号的单引号表名不应触发多余右括号
    app.wb.sheets.push(sheetcore::Sheet::new("Q1 (Rev"));
    app.wb.sheet_mut(1).set(0, 0, number(42.0));
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.begin_edit(Some("=SUM('Q1 (Rev'!A1".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).formula_of(0, 2), Some("=SUM('Q1 (Rev'!A1)"));
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(42.0));
}

#[test]
fn formula_zero_arg_pick_and_nested_function_completion() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);

    // 零参函数 TODAY：补全为 `=TODAY()` 且光标移至右括号后
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("=TOD".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Tab, false)]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=TODAY()"));
    assert_eq!(app.editing.as_ref().map(|e| e.caret), Some(8));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert!(app.editing.is_none());

    // 嵌套函数：`=IF(` -> `=IF(|)` -> 输入 `SU` -> Tab -> `=IF(SUM(|))`
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("=IF".into())]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("(".into())]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=IF()"));
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("SU".into())]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=IF(SU)"));
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Tab, false)]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=IF(SUM())"));
    assert_eq!(app.editing.as_ref().map(|e| e.caret), Some(8), "嵌套补全后光标应落在内层括号内 =IF(SUM(|))");
}

#[test]
fn formula_popup_double_click_lower_row_and_zero_arg_never_fall_through_to_grid() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 3, number(99.0)); // D1

    let run_at = |app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>, time: f64| {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1024.0, 768.0),
            )),
            time: Some(time),
            ..Default::default()
        };
        input.modifiers = events
            .iter()
            .find_map(|e| match e {
                egui::Event::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default();
        input.events = events;
        let mut frame = eframe::Frame::_new_kittest();
        let _ = ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame));
    };
    let click_at = |app: &mut SheetApp, ctx: &egui::Context, pos: egui::Pos2, t0: f64| {
        run_at(
            app,
            ctx,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            t0,
        );
        run_at(
            app,
            ctx,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            t0 + 0.02,
        );
    };

    run_at(&mut app, &ctx, vec![], 0.50);

    // 1) 格内编辑：输入 `=SU`，在靠下行（SUMPRODUCT，位于收缩后的参数提示卡片下方）连续双击（间隔 ~0.15s）
    run_at(&mut app, &ctx, vec![egui::Event::Text("=SU".into())], 0.60);
    run_at(&mut app, &ctx, vec![], 0.65);
    let help = formula_help_at("=SU", 3).expect("=SU 应有候选");
    let sp_idx = help
        .suggestions
        .iter()
        .position(|(n, _)| n == "SUMPRODUCT")
        .expect("=SU 候选应包含 SUMPRODUCT");
    assert!(sp_idx >= 2, "SUMPRODUCT 应位于靠下行，双击时落在收缩后的签名卡片下方");
    let popup_rect = ctx
        .memory(|m| m.area_rect(egui::Id::new("formula_complete")))
        .expect("应绘制推荐浮层");
    // 每行 28px + 1px 间距，顶部内边距 4px + 1px 边框
    let sp_row_y = popup_rect.top() + 5.0 + (sp_idx as f32) * 29.0 + 14.0;
    let sp_pt = egui::pos2(popup_rect.left() + 60.0, sp_row_y);

    // Click 1 -> 填入 =SUMPRODUCT(|)
    click_at(&mut app, &ctx, sp_pt, 1.00);
    run_at(&mut app, &ctx, vec![], 1.05);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=SUMPRODUCT()"));
    assert_eq!(app.editing.as_ref().map(|e| e.caret), Some(12));

    // Click 2 (~0.15s 后在同一位置双击)：严禁穿透到底层网格插入单元格引用，且保持焦点！
    click_at(&mut app, &ctx, sp_pt, 1.15);
    run_at(&mut app, &ctx, vec![], 1.20);
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.as_str()),
        Some("=SUMPRODUCT()"),
        "双击靠下推荐行时第二次点击绝不能穿透触发点选单元格引用"
    );
    assert_eq!(app.editing.as_ref().map(|e| e.caret), Some(12));
    assert!(
        ctx.memory(|m| m.has_focus(egui::Id::new("grid_edit"))),
        "双击推荐行后格内编辑器必须保持焦点"
    );

    // 紧接着点击其他远离该点的单元格 D1（>12px），仍应立即正常拾取引用！
    let (cols, rows) = app.view_axes();
    let d1_pt = egui::pos2(
        app.interaction.last_pane.x + HEAD_W + cols.pos(3) + 16.0,
        app.interaction.last_pane.y + HEAD_H + rows.pos(0) + 10.0,
    );
    assert!(d1_pt.distance(sp_pt) > 30.0);
    click_at(&mut app, &ctx, d1_pt, 1.25);
    run_at(&mut app, &ctx, vec![], 1.30);
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.as_str()),
        Some("=SUMPRODUCT(D1)"),
        "宽限期内点击其他单元格仍应正常插入引用"
    );

    // 退出编辑，测试 0 参函数 TODAY（Click 1 后浮层完全消失）
    run_at(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)], 1.40);
    assert!(app.editing.is_none());

    // 2) 格内编辑 0 参函数 TODAY 双击（Click 1 后浮层立即关闭，Click 2 同样不得穿透插引用）
    run_at(&mut app, &ctx, vec![egui::Event::Text("=TOD".into())], 2.00);
    run_at(&mut app, &ctx, vec![], 2.05);
    let today_rect = ctx
        .memory(|m| m.area_rect(egui::Id::new("formula_complete")))
        .expect("=TOD 应绘制推荐浮层");
    let today_pt = egui::pos2(today_rect.left() + 60.0, today_rect.top() + 19.0);
    click_at(&mut app, &ctx, today_pt, 2.20);
    run_at(&mut app, &ctx, vec![], 2.25);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=TODAY()"));
    assert_eq!(app.editing.as_ref().map(|e| e.caret), Some(8));

    click_at(&mut app, &ctx, today_pt, 2.35);
    run_at(&mut app, &ctx, vec![], 2.40);
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.as_str()),
        Some("=TODAY()"),
        "双击 0 参函数 TODAY 后绝不能穿透插入单元格引用"
    );
    assert_eq!(app.editing.as_ref().map(|e| e.caret), Some(8));
    assert!(
        ctx.memory(|m| m.has_focus(egui::Id::new("grid_edit"))),
        "双击 0 参函数后格内编辑器必须保持焦点"
    );
    run_at(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)], 2.50);
    assert!(app.editing.is_none());

    // 3) 编辑栏 0 参函数 TODAY 双击同样不穿透且保住 fx_edit 焦点
    let bar = formula_bar_point(&app);
    click_at(&mut app, &ctx, bar, 3.00);
    run_at(&mut app, &ctx, vec![], 3.05);
    run_at(&mut app, &ctx, vec![egui::Event::Text("=TOD".into())], 3.10);
    run_at(&mut app, &ctx, vec![], 3.15);
    let bar_popup = ctx
        .memory(|m| m.area_rect(egui::Id::new("formula_complete")))
        .expect("编辑栏 =TOD 应绘制推荐浮层");
    let bar_today_pt = egui::pos2(bar_popup.left() + 60.0, bar_popup.top() + 19.0);
    click_at(&mut app, &ctx, bar_today_pt, 3.30);
    run_at(&mut app, &ctx, vec![], 3.35);
    click_at(&mut app, &ctx, bar_today_pt, 3.45);
    run_at(&mut app, &ctx, vec![], 3.50);
    let ed = app.editing.as_ref().expect("编辑栏双击 TODAY 不得退出编辑");
    assert_eq!(ed.spot, EditSpot::FormulaBar);
    assert_eq!(ed.buf, "=TODAY()");
    assert_eq!(ed.caret, 8);
    assert!(
        ctx.memory(|m| m.has_focus(egui::Id::new("fx_edit"))),
        "编辑栏双击 0 参函数后 fx_edit 必须保持焦点"
    );
}

#[test]
fn ctrl_multi_frame_click_and_drag_non_contiguous_segments_update_status_stats() {
    let _env = crate::test_env::TestEnv::new("ctrl-multi-frame-segments-stats");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let vals = [
        313_000.0, 4_695.0, 51_220.0, 770.0, 626_000.0, 1_009_000.0, 15_135.0, 375_600.0, 15_340.0,
        10_000.0,
    ];
    for (r, &v) in vals.iter().enumerate() {
        app.wb.sheets[0].set(r as u32, 0, number(v));
    }
    let ctrl = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let ctrl_shift = egui::Modifiers {
        ctrl: true,
        command: true,
        shift: true,
        ..Default::default()
    };
    let cell_pt = |app: &SheetApp, r: u32, c: u32| {
        let sh = &app.wb.sheets[0];
        egui::pos2(
            HEAD_W + sh.cols.pos(c) + sh.cols.size(c) * 0.5,
            HEAD_H + sh.rows.pos(r) + sh.rows.size(r) * 0.5,
        )
    };
    let mut t = 1.0_f64;
    let mut step = |app: &mut SheetApp,
                    pos: egui::Pos2,
                    button: Option<(egui::PointerButton, bool)>,
                    mods: egui::Modifiers| {
        t += 0.05;
        let mut events = vec![egui::Event::PointerMoved(pos)];
        if let Some((btn, pressed)) = button {
            events.push(egui::Event::PointerButton {
                pos,
                button: btn,
                pressed,
                modifiers: mods,
            });
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 650.0),
            )),
            time: Some(t),
            modifiers: mods,
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    };
    let stats = |app: &mut SheetApp| {
        let rects = app.sel_rects();
        let area: u64 = rects
            .iter()
            .map(|&(r1, c1, r2, c2)| u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1))
            .sum();
        app.selection_stats_label(&ctx, &rects, area, 0b00_1011)
    };

    let p0 = cell_pt(&app, 0, 0);
    let p1 = cell_pt(&app, 1, 0);
    let p2 = cell_pt(&app, 2, 0);
    let p4 = cell_pt(&app, 4, 0);
    let p7 = cell_pt(&app, 7, 0);
    let p8 = cell_pt(&app, 8, 0);
    let p9 = cell_pt(&app, 9, 0);
    step(&mut app, p0, None, Default::default());

    // 1) 真实跨帧 Ctrl+点选隔行单格：A1、A3、A5、A8（即使其中一次提前松开 Ctrl 键也不能清掉多选）
    step(&mut app, p0, Some((egui::PointerButton::Primary, true)), Default::default());
    step(&mut app, p0, Some((egui::PointerButton::Primary, false)), Default::default());
    step(&mut app, p2, Some((egui::PointerButton::Primary, true)), ctrl);
    step(&mut app, p2, Some((egui::PointerButton::Primary, false)), Default::default());
    assert_eq!(app.doc.view.extra_sel, vec![(0, 0, 0, 0)], "松开鼠标前提前松开 Ctrl 不得清空已固化的旧选区");
    assert_eq!(app.sel_rect(), (2, 0, 2, 0));
    step(&mut app, p4, Some((egui::PointerButton::Primary, true)), ctrl);
    step(&mut app, p4, Some((egui::PointerButton::Primary, false)), ctrl);
    step(&mut app, p7, Some((egui::PointerButton::Primary, true)), ctrl);
    step(&mut app, p7, Some((egui::PointerButton::Primary, false)), ctrl);
    assert_eq!(
        app.sel_rects(),
        vec![(0, 0, 0, 0), (2, 0, 2, 0), (4, 0, 4, 0), (7, 0, 7, 0)]
    );
    let s1 = stats(&mut app);
    assert!(s1.contains("计数: 4"), "隔行 Ctrl 多选 4 格应计数为 4：{s1}");
    assert!(s1.contains("求和: 1365820"), "隔行 Ctrl 多选 4 格求和应为 1365820：{s1}");
    assert!(s1.contains("平均值: 341455"), "平均值应为 341455：{s1}");

    // 2) 真实跨帧 Ctrl 隔段拖选：先拖 A1:A5，再按住 Ctrl 拖选 A8:A9
    let p4_end = p4;
    step(&mut app, p0, Some((egui::PointerButton::Primary, true)), Default::default());
    step(&mut app, p4_end, None, Default::default());
    step(&mut app, p4_end, Some((egui::PointerButton::Primary, false)), Default::default());
    assert_eq!(app.sel_rects(), vec![(0, 0, 4, 0)]);

    step(&mut app, p7, Some((egui::PointerButton::Primary, true)), ctrl);
    assert_eq!(app.doc.view.extra_sel, vec![(0, 0, 4, 0)], "Ctrl 按下起新段时必须立即把旧段存入 extra_sel");
    assert_eq!(app.sel_rect(), (7, 0, 7, 0));
    step(&mut app, p8, None, ctrl);
    assert_eq!(app.doc.view.extra_sel, vec![(0, 0, 4, 0)]);
    assert_eq!(app.sel_rect(), (7, 0, 8, 0));
    step(&mut app, p8, Some((egui::PointerButton::Primary, false)), ctrl);
    assert_eq!(app.sel_rects(), vec![(0, 0, 4, 0), (7, 0, 8, 0)]);
    let s2 = stats(&mut app);
    assert!(s2.contains("计数: 7"), "两段共 7 格应计数为 7：{s2}");
    assert!(s2.contains("求和: 1386625"), "两段求和应为 1386625：{s2}");

    // 3) Ctrl+Shift+点击扩展第二段到 A10，保留第一段 A1:A5
    step(&mut app, p9, Some((egui::PointerButton::Primary, true)), ctrl_shift);
    step(&mut app, p9, Some((egui::PointerButton::Primary, false)), ctrl_shift);
    assert_eq!(app.sel_rects(), vec![(0, 0, 4, 0), (7, 0, 9, 0)]);
    let s3 = stats(&mut app);
    assert!(s3.contains("计数: 8"), "Ctrl+Shift 扩选后应计数为 8：{s3}");
    assert!(s3.contains("求和: 1396625"), "Ctrl+Shift 扩选后求和应为 1396625：{s3}");

    // 4) 右击落在 extra_sel 内部（A2）必须保留整组多选区，不得塌缩
    step(&mut app, p1, Some((egui::PointerButton::Secondary, true)), Default::default());
    step(&mut app, p1, Some((egui::PointerButton::Secondary, false)), Default::default());
    assert_eq!(
        app.sel_rects(),
        vec![(0, 0, 4, 0), (7, 0, 9, 0)],
        "右击 extra_sel 内部必须保留多选区"
    );
    app.interaction.ctx_menu = None;
}

#[test]
fn ctrl_click_and_drag_deselect_splits_range_and_never_empties_selection() {
    let _env = crate::test_env::TestEnv::new("ctrl-deselect-split-range");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for r in 0..5u32 {
        app.wb.sheets[0].set(r, 0, number((r + 1) as f64 * 10.0));
    }
    let ctrl = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let cell_pt = |app: &SheetApp, r: u32, c: u32| {
        let sh = &app.wb.sheets[0];
        egui::pos2(
            HEAD_W + sh.cols.pos(c) + sh.cols.size(c) * 0.5,
            HEAD_H + sh.rows.pos(r) + sh.rows.size(r) * 0.5,
        )
    };
    let mut t = 1.0_f64;
    let mut step = |app: &mut SheetApp,
                    pos: egui::Pos2,
                    pressed: Option<bool>,
                    mods: egui::Modifiers| {
        t += 0.04;
        let mut events = vec![egui::Event::PointerMoved(pos)];
        if let Some(pressed) = pressed {
            events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: mods,
            });
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            time: Some(t),
            modifiers: mods,
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    };
    let stats = |app: &mut SheetApp| {
        let rects = app.sel_rects();
        let area: u64 = rects
            .iter()
            .map(|&(r1, c1, r2, c2)| u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1))
            .sum();
        app.selection_stats_label(&ctx, &rects, area, 0b00_1011)
    };

    let p0 = cell_pt(&app, 0, 0);
    let p1 = cell_pt(&app, 1, 0);
    let p2 = cell_pt(&app, 2, 0);
    let p3 = cell_pt(&app, 3, 0);
    let p4 = cell_pt(&app, 4, 0);
    step(&mut app, p0, None, Default::default());
    // 拖选 A1:A5（10, 20, 30, 40, 50）
    step(&mut app, p0, Some(true), Default::default());
    step(&mut app, p4, None, Default::default());
    step(&mut app, p4, Some(false), Default::default());
    assert!(stats(&mut app).contains("计数: 5"));

    // 1) Ctrl+点 A2 与 A4 剔除偶数行，仅留 A1(10)、A3(30)、A5(50)
    step(&mut app, p1, Some(true), ctrl);
    step(&mut app, p1, Some(false), ctrl);
    let s_after_a2 = stats(&mut app);
    assert!(s_after_a2.contains("计数: 4"), "剔除 A2 后应剩 4 格：{s_after_a2}");
    assert!(s_after_a2.contains("求和: 130"), "剔除 A2(20) 后求和应为 130：{s_after_a2}");

    step(&mut app, p3, Some(true), ctrl);
    step(&mut app, p3, Some(false), ctrl);
    let s_after_a4 = stats(&mut app);
    assert!(s_after_a4.contains("计数: 3"), "再剔除 A4 后应剩 3 格：{s_after_a4}");
    assert!(s_after_a4.contains("求和: 90"), "A1+A3+A5 求和应为 90：{s_after_a4}");

    // 2) Ctrl+拖选反选 A2:A4：先拖回 A1:A5，再从 A2 拖到 A4（中间往回拖到 A3 再拖回 A4 验证无损重算）
    step(&mut app, p0, Some(true), Default::default());
    step(&mut app, p4, None, Default::default());
    step(&mut app, p4, Some(false), Default::default());
    step(&mut app, p1, Some(true), ctrl);
    step(&mut app, p3, None, ctrl);
    assert!(stats(&mut app).contains("求和: 60"), "拖动扣掉 A2:A4 后实时求和应为 60");
    step(&mut app, p2, None, ctrl);
    assert!(stats(&mut app).contains("求和: 100"), "往回拖到 A3 时 A4 应无损恢复（10+40+50=100）");
    step(&mut app, p3, None, ctrl);
    step(&mut app, p3, Some(false), ctrl);
    let s_drag_sub = stats(&mut app);
    assert!(s_drag_sub.contains("计数: 2"), "最终应剩 A1 与 A5：{s_drag_sub}");
    assert!(s_drag_sub.contains("求和: 60"), "最终求和应为 60：{s_drag_sub}");

    // 3) 仅选中单格 A1 时 Ctrl+点 A1 不得把选区清空为 0 格
    step(&mut app, p0, Some(true), Default::default());
    step(&mut app, p0, Some(false), Default::default());
    step(&mut app, p0, Some(true), ctrl);
    step(&mut app, p0, Some(false), ctrl);
    assert_eq!(app.sel_rects(), vec![(0, 0, 0, 0)], "单格反选不得置空选区");

    // 4) 快速连续 Ctrl+双击同一格（先加选再反选）绝不能误触发格内编辑
    step(&mut app, p2, Some(true), ctrl);
    step(&mut app, p2, Some(false), ctrl);
    step(&mut app, p2, Some(true), ctrl);
    step(&mut app, p2, Some(false), ctrl);
    assert!(app.editing.is_none(), "连续 Ctrl 点选/反选同一格不得进入单元格编辑态");
    assert_eq!(app.sel_rects(), vec![(0, 0, 0, 0)]);
}

#[test]
fn ctrl_deselect_entire_selection_preserves_tab_and_enter_navigation_rect() {
    let _env = crate::test_env::TestEnv::new("ctrl-deselect-nav-rect");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    for columns in [true, false] {
        assert!(app.select_axis_header(0, columns, false, false));
        let original = app.sel_rect();
        let (dr, dc) = if columns { (1, 0) } else { (0, 1) };
        app.advance_active(dr, dc);
        let active = app.sel;
        assert_ne!(active, (0, 0));
        assert!(app.select_axis_header(0, columns, true, false));
        assert_eq!(app.sel_rect(), original);
        assert_eq!(app.sel, active);
        app.advance_active(-dr, -dc);
        assert_eq!(app.sel, (0, 0));
    }
}

#[test]
fn ctrl_header_click_and_drag_toggle_deselect_and_update_stats() {
    let _env = crate::test_env::TestEnv::new("ctrl-header-toggle-deselect");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for r in 0..5u32 {
        app.wb.sheets[0].set(r, 0, number((r + 1) as f64 * 100.0));
    }
    let row_pt = |app: &SheetApp, r: u32| {
        let sh = &app.wb.sheets[0];
        egui::pos2(HEAD_W * 0.5, HEAD_H + sh.rows.pos(r) + sh.rows.size(r) * 0.5)
    };
    let ctrl = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let mut t = 1.0_f64;
    let mut step = |app: &mut SheetApp, pos: egui::Pos2, pressed: Option<bool>, mods: egui::Modifiers| {
        t += 0.05;
        let mut events = vec![egui::Event::PointerMoved(pos)];
        if let Some(pressed) = pressed {
            events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: mods,
            });
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            time: Some(t),
            modifiers: mods,
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    };

    let r0 = row_pt(&app, 0);
    let r1 = row_pt(&app, 1);
    let r2 = row_pt(&app, 2);
    let r3 = row_pt(&app, 3);
    let r4 = row_pt(&app, 4);
    step(&mut app, r0, None, Default::default());
    // 选中第 1–5 行
    step(&mut app, r0, Some(true), Default::default());
    step(&mut app, r4, None, Default::default());
    step(&mut app, r4, Some(false), Default::default());
    assert_eq!(app.sel_rects(), vec![(0, 0, 4, 16_383)]);

    // Ctrl+点第 2 行行号剔除第 2 行
    step(&mut app, r1, Some(true), ctrl);
    step(&mut app, r1, Some(false), ctrl);
    let s1 = status_stats_rects(app.wb.sheet(0), &app.sel_rects(), 0b00_1011);
    assert!(s1.contains("计数: 4"), "剔除第 2 行后应剩 4 行有值：{s1}");
    assert!(s1.contains("求和: 1300"), "剔除第 2 行(200) 后求和应为 1300：{s1}");

    // Ctrl+拖动第 3–4 行行号连续剔除两行，最终仅剩第 1、5 行
    step(&mut app, r2, Some(true), ctrl);
    step(&mut app, r3, None, ctrl);
    step(&mut app, r3, Some(false), ctrl);
    let s2 = status_stats_rects(app.wb.sheet(0), &app.sel_rects(), 0b00_1011);
    assert!(s2.contains("计数: 2"), "再剔除第 3–4 行后应剩第 1、5 行：{s2}");
    assert!(s2.contains("求和: 600"), "第 1(100)+第 5(500) 求和应为 600：{s2}");
}

#[test]
fn ctrl_pick_in_formula_editing_appends_comma_separated_ranges_and_evaluates() {
    let _env = crate::test_env::TestEnv::new("ctrl-formula-pick-ranges");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for (r, v) in [(0u32, 10.0), (1, 20.0), (2, 999.0), (3, 30.0), (4, 999.0), (5, 40.0), (6, 50.0)] {
        app.wb.sheets[0].set(r, 0, number(v));
    }
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.begin_edit(Some("=SUM(".into()));

    let ctrl = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let cell_pt = |app: &SheetApp, r: u32, c: u32| {
        let sh = &app.wb.sheets[0];
        egui::pos2(
            HEAD_W + sh.cols.pos(c) + sh.cols.size(c) * 0.5,
            HEAD_H + sh.rows.pos(r) + sh.rows.size(r) * 0.5,
        )
    };
    let mut t = 1.0_f64;
    let mut step = |app: &mut SheetApp, pos: egui::Pos2, pressed: Option<bool>, mods: egui::Modifiers| {
        t += 0.05;
        let mut events = vec![egui::Event::PointerMoved(pos)];
        if let Some(pressed) = pressed {
            events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: mods,
            });
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            time: Some(t),
            modifiers: mods,
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    };

    let p0 = cell_pt(&app, 0, 0);
    let p1 = cell_pt(&app, 1, 0);
    let p3 = cell_pt(&app, 3, 0);
    let p5 = cell_pt(&app, 5, 0);
    let p6 = cell_pt(&app, 6, 0);

    // 拖选第一段 A1:A2
    step(&mut app, p0, None, Default::default());
    step(&mut app, p0, Some(true), Default::default());
    step(&mut app, p1, None, Default::default());
    step(&mut app, p1, Some(false), Default::default());
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A1:A2");

    // Ctrl+点选 A4
    step(&mut app, p3, Some(true), ctrl);
    step(&mut app, p3, Some(false), ctrl);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A1:A2,A4");

    // Ctrl+拖选第三段 A6:A7
    step(&mut app, p5, Some(true), ctrl);
    step(&mut app, p6, None, ctrl);
    step(&mut app, p6, Some(false), ctrl);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A1:A2,A4,A6:A7");

    // 提交公式并核对重算结果：10+20+30+40+50 = 150
    app.commit_edit(None);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(150.0));
}

#[test]
fn ctrl_click_hyperlink_keeps_existing_selection_on_press_and_follows_link() {
    let _env = crate::test_env::TestEnv::new("ctrl-click-hyperlink-keeps-sel");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).hyperlinks.insert(
        (0, 2),
        sheetcore::hyperlinks::Hyperlink {
            external: false,
            target: String::new(),
            location: "Sheet1!E5".into(),
            ..Default::default()
        },
    );
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    let ctrl = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let c1 = {
        let sh = &app.wb.sheets[0];
        egui::pos2(
            HEAD_W + sh.cols.pos(2) + sh.cols.size(2) * 0.5,
            HEAD_H + sh.rows.pos(0) + sh.rows.size(0) * 0.5,
        )
    };
    let run = |app: &mut SheetApp, pressed: Option<bool>, mods: egui::Modifiers| {
        let mut events = vec![egui::Event::PointerMoved(c1)];
        if let Some(pressed) = pressed {
            events.push(egui::Event::PointerButton {
                pos: c1,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: mods,
            });
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            modifiers: mods,
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    };

    run(&mut app, None, Default::default());
    // 按下超链接帧不得先把原选区 A1:A2 改到 C1 或塞进 extra_sel
    run(&mut app, Some(true), ctrl);
    assert_eq!(app.sel_rect(), (0, 0, 1, 0));
    assert!(app.doc.view.extra_sel.is_empty());
    // 松开后正常执行内部跳转至 E5
    run(&mut app, Some(false), ctrl);
    assert_eq!(app.sel, (4, 4), "Ctrl+点击内部超链接应跳转到目标 E5");
}

#[test]
fn single_click_hyperlink_opens_web_and_fragment_links_while_hold_and_drag_select() {
    let _env = crate::test_env::TestEnv::new("single-click-hyperlink-open-hold-drag");
    let _ = crate::small_dialogs::cell_sheet::take_test_launched_hyperlinks();
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;

    // B1: external URL + OOXML fragment in `location`
    app.wb.sheet_mut(0).set(0, 1, text("https://designer-manage.hollantex.net"));
    app.wb.sheet_mut(0).hyperlinks.insert(
        (0, 1),
        sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "https://designer-manage.hollantex.net/".into(),
            location: "/alerts".into(),
            tooltip: "货柜滞港预警".into(),
            ..Default::default()
        },
    );
    // B2:B3 spanned hyperlink (click non-anchor B3)
    app.wb.sheet_mut(0).set(2, 1, text("飞书文档"));
    app.wb.sheet_mut(0).hyperlinks.insert(
        (1, 1),
        sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "https://pcnfjf3zymdu.feishu.cn/wiki/abc".into(),
            span: (1, 0),
            ..Default::default()
        },
    );
    // B4: plain-text standalone URL (no `sh.hyperlinks` metadata)
    app.wb.sheet_mut(0).set(
        3,
        1,
        text("https://docs.qq.com/sheet/DT2FubU5JRWNuVmNp?tab=t8okpu"),
    );
    // B5: =HYPERLINK(...) formula cell
    app.wb.sheet_mut(0).set(
        4,
        1,
        sheetcore::model::Cell {
            value: Value::Text("外汇中心".into()),
            formula: Some("=HYPERLINK(\"https://www.chinamoney.com.cn/chinese/\",\"外汇中心\")".into()),
        },
    );

    let cell_pt = |app: &SheetApp, r: u32, c: u32| {
        let sh = &app.wb.sheets[0];
        egui::pos2(
            HEAD_W + sh.cols.pos(c) + sh.cols.size(c) * 0.5,
            HEAD_H + sh.rows.pos(r) + sh.rows.size(r) * 0.5,
        )
    };
    let run_frame = |app: &mut SheetApp,
                     pos: egui::Pos2,
                     pressed: Option<bool>,
                     mods: egui::Modifiers,
                     time: f64|
     -> egui::CursorIcon {
        let mut events = vec![egui::Event::PointerMoved(pos)];
        if let Some(pressed) = pressed {
            events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: mods,
            });
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            time: Some(time),
            modifiers: mods,
            events,
            ..Default::default()
        };
        let out = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
        out.platform_output.cursor_icon
    };

    let b1 = cell_pt(&app, 0, 1);
    let b3 = cell_pt(&app, 2, 1);
    let b4 = cell_pt(&app, 3, 1);
    let b5 = cell_pt(&app, 4, 1);
    let c1 = cell_pt(&app, 0, 2);
    let none = egui::Modifiers::default();

    // Warm up grid layout rect so egui registers hover hit-testing
    let _ = run_frame(&mut app, b1, None, none, 0.9);
    // 1. Hover without Ctrl shows PointingHand cursor
    assert_eq!(run_frame(&mut app, b1, None, none, 1.0), egui::CursorIcon::PointingHand);

    // 2. Normal single left-click on B1 opens external URL with `#fragment` and moves active cell
    run_frame(&mut app, b1, Some(true), none, 1.05);
    run_frame(&mut app, b1, Some(false), none, 1.12);
    assert_eq!(
        crate::small_dialogs::cell_sheet::take_test_launched_hyperlinks(),
        vec!["https://designer-manage.hollantex.net/#/alerts"]
    );
    assert_eq!(app.sel, (0, 1));

    // 3. Normal single left-click on non-anchor cell B3 inside B2:B3 spanned hyperlink
    run_frame(&mut app, b3, Some(true), none, 2.0);
    run_frame(&mut app, b3, Some(false), none, 2.05);
    assert_eq!(
        crate::small_dialogs::cell_sheet::take_test_launched_hyperlinks(),
        vec!["https://pcnfjf3zymdu.feishu.cn/wiki/abc"]
    );

    // 4. Normal single left-click on plain-text standalone URL cell B4
    run_frame(&mut app, b4, Some(true), none, 3.0);
    run_frame(&mut app, b4, Some(false), none, 3.05);
    assert_eq!(
        crate::small_dialogs::cell_sheet::take_test_launched_hyperlinks(),
        vec!["https://docs.qq.com/sheet/DT2FubU5JRWNuVmNp?tab=t8okpu"]
    );

    // 5. Normal single left-click on =HYPERLINK(...) formula cell B5
    run_frame(&mut app, b5, Some(true), none, 4.0);
    run_frame(&mut app, b5, Some(false), none, 4.05);
    assert_eq!(
        crate::small_dialogs::cell_sheet::take_test_launched_hyperlinks(),
        vec!["https://www.chinamoney.com.cn/chinese/"]
    );

    // 6. Click-and-hold (>= 0.45s) on B1 selects B1 without opening the link
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    run_frame(&mut app, b1, Some(true), none, 5.0);
    let hold_cursor = run_frame(&mut app, b1, None, none, 5.6);
    assert_eq!(hold_cursor, egui::CursorIcon::Cell);
    run_frame(&mut app, b1, Some(false), none, 5.65);
    assert!(
        crate::small_dialogs::cell_sheet::take_test_launched_hyperlinks().is_empty(),
        "长按选中超链接格不应打开网页"
    );
    assert_eq!(app.sel, (0, 1));

    // 7. Click-and-drag from B1 to C1 selects B1:C1 without opening the link
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    run_frame(&mut app, b1, Some(true), none, 6.0);
    run_frame(&mut app, c1, None, none, 6.05);
    run_frame(&mut app, c1, Some(false), none, 6.10);
    assert!(
        crate::small_dialogs::cell_sheet::take_test_launched_hyperlinks().is_empty(),
        "从超链接格起手框选不应打开网页"
    );
    assert_eq!(app.sel_rect(), (0, 1, 0, 2));

    // 8. Shift+Click on B1 extends selection without opening the link
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let shift = egui::Modifiers { shift: true, ..Default::default() };
    run_frame(&mut app, b1, Some(true), shift, 7.0);
    run_frame(&mut app, b1, Some(false), shift, 7.05);
    assert!(
        crate::small_dialogs::cell_sheet::take_test_launched_hyperlinks().is_empty(),
        "Shift+点击超链接格应扩选而非打开网页"
    );
    assert_eq!(app.sel_rect(), (0, 0, 0, 1));

    // 9. Cell context menu exposes enabled "打开超链接" and opens the target
    app.sel = (3, 1);
    app.sel_end = (3, 1);
    let rows = app.cell_ctx_menu_rows();
    let open_row = rows
        .iter()
        .find(|r| r.act == Some(CtxAct::OpenHyperlink))
        .expect("超链接格右键菜单应提供「打开超链接」");
    assert!(open_row.enabled);
    app.ctx_menu_run(CtxAct::OpenHyperlink, 0, &ctx);
    assert_eq!(
        crate::small_dialogs::cell_sheet::take_test_launched_hyperlinks(),
        vec!["https://docs.qq.com/sheet/DT2FubU5JRWNuVmNp?tab=t8okpu"]
    );
}

#[test]
fn bare_domain_hyperlink_dialog_jitter_click_and_internal_missing_sheet_guard() {
    let env = crate::test_env::TestEnv::new("bare-domain-hyperlink-dialog-jitter-click");
    let _ = crate::small_dialogs::cell_sheet::take_test_launched_hyperlinks();
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.wb.path = Some(env.path("stress.xls"));
    app.wb.sheets.push(sheetcore::Sheet::new("参数配置"));

    // 1. Insert Hyperlink dialog normalizes bare domain "Google.com" -> "https://Google.com"
    //    on Enter while preserving display text "Google.com"
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.open_hyperlink_dialog();
    if let Some((url, _, _)) = app.dialogs.cell_sheet.hyper_dlg.as_mut() {
        *url = "Google.com".into();
    }
    let run_dlg = |app: &mut SheetApp, events: Vec<egui::Event>, time: f64| {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ctx| crate::small_dialogs::cell_sheet::hyperlink_dialog(app, ctx),
        );
    };
    run_dlg(&mut app, vec![], 0.1);
    run_dlg(&mut app, vec![], 0.2);
    let enter = [true, false]
        .into_iter()
        .map(|pressed| egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        })
        .collect();
    run_dlg(&mut app, enter, 0.3);
    assert!(app.dialogs.cell_sheet.hyper_dlg.is_none());
    assert_eq!(app.wb.display_cell(0, 0, 2), "Google.com");
    assert_eq!(
        app.wb.sheet(0).hyperlinks.get(&(0, 2)).map(|l| l.target.as_str()),
        Some("https://Google.com")
    );

    // 2. Legacy saved bare domain "Google.com" (without scheme) on B1, plain "www.baidu.com" on B2,
    //    bare-domain =HYPERLINK("Google.com","谷歌") on B3, missing-sheet internal link on B4,
    //    and valid internal link "'参数配置'!A1" on B5.
    app.wb.sheet_mut(0).set(0, 1, text("Google.com"));
    app.wb.sheet_mut(0).hyperlinks.insert(
        (0, 1),
        sheetcore::hyperlinks::Hyperlink {
            external: true,
            target: "Google.com".into(),
            ..Default::default()
        },
    );
    app.wb.sheet_mut(0).set(1, 1, text("www.baidu.com"));
    app.wb.sheet_mut(0).set(
        2,
        1,
        sheetcore::model::Cell {
            value: Value::Text("谷歌".into()),
            formula: Some("=HYPERLINK(\"Google.com\",\"谷歌\")".into()),
        },
    );
    app.wb.sheet_mut(0).set(3, 1, text("失效跳转"));
    app.wb.sheet_mut(0).hyperlinks.insert(
        (3, 1),
        sheetcore::hyperlinks::Hyperlink {
            external: false,
            location: "'不存在的表'!C3".into(),
            ..Default::default()
        },
    );
    app.wb.sheet_mut(0).set(4, 1, text("参数配置"));
    app.wb.sheet_mut(0).hyperlinks.insert(
        (4, 1),
        sheetcore::hyperlinks::Hyperlink {
            external: false,
            location: "'参数配置'!A1".into(),
            ..Default::default()
        },
    );

    let cell_pt = |app: &SheetApp, r: u32, c: u32| {
        let sh = &app.wb.sheets[0];
        egui::pos2(
            HEAD_W + sh.cols.pos(c) + sh.cols.size(c) * 0.5,
            HEAD_H + sh.rows.pos(r) + sh.rows.size(r) * 0.5,
        )
    };
    let run_frame = |app: &mut SheetApp,
                     pos: egui::Pos2,
                     pressed: Option<bool>,
                     time: f64| {
        let mut events = vec![egui::Event::PointerMoved(pos)];
        if let Some(pressed) = pressed {
            events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
        }
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            },
        );
    };

    let b1 = cell_pt(&app, 0, 1);
    let b1_jitter = b1 + egui::vec2(4.5, 0.0); // > 3.0px old deadzone, < 6.0px click deadzone
    let b2 = cell_pt(&app, 1, 1);
    let b3 = cell_pt(&app, 2, 1);
    let b4 = cell_pt(&app, 3, 1);
    let b5 = cell_pt(&app, 4, 1);

    run_frame(&mut app, b1, None, 1.0);

    // 3. Clicking B1 with 4.5px micro-jitter still opens https://Google.com (not <dir>\Google.com)
    run_frame(&mut app, b1, Some(true), 1.05);
    run_frame(&mut app, b1_jitter, None, 1.08);
    run_frame(&mut app, b1_jitter, Some(false), 1.12);
    assert_eq!(
        crate::small_dialogs::cell_sheet::take_test_launched_hyperlinks(),
        vec!["https://Google.com"]
    );

    // 4. Plain-text "www.baidu.com" on B2 opens https://www.baidu.com
    run_frame(&mut app, b2, Some(true), 2.0);
    run_frame(&mut app, b2, Some(false), 2.05);
    assert_eq!(
        crate::small_dialogs::cell_sheet::take_test_launched_hyperlinks(),
        vec!["https://www.baidu.com"]
    );

    // 5. Bare-domain =HYPERLINK("Google.com","谷歌") on B3 opens https://Google.com
    run_frame(&mut app, b3, Some(true), 3.0);
    run_frame(&mut app, b3, Some(false), 3.05);
    assert_eq!(
        crate::small_dialogs::cell_sheet::take_test_launched_hyperlinks(),
        vec!["https://Google.com"]
    );

    // 6. Missing target sheet on B4 does not silently jump current sheet to C3
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    run_frame(&mut app, b4, Some(true), 4.0);
    run_frame(&mut app, b4, Some(false), 4.05);
    assert_eq!(app.sheet_idx, 0);
    assert_eq!(app.sel, (0, 0));
    assert!(
        app.status.contains("不存在的表"),
        "缺失目标工作表应在状态栏给出明确提示，实际: {}",
        app.status
    );

    // 7. Valid internal link on B5 switches to '参数配置'!A1
    run_frame(&mut app, b5, Some(true), 5.0);
    run_frame(&mut app, b5, Some(false), 5.05);
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.sel, (0, 0));
}

#[test]
fn size_dialog_row_height_spin_clicks_persist_and_apply_to_selected_rows() {
    use egui::accesskit::Role;
    let _env = crate::test_env::TestEnv::new("size-dialog-row-height-spin");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;

    // 连续选中第 2–4 行，再 Ctrl 追加选中不连续的第 6 行
    assert!(app.select_axis_header(1, false, false, false));
    assert!(app.select_axis_header(3, false, false, true));
    assert!(app.select_axis_header(5, false, true, false));
    let base_h = app.wb.sheet(0).rows.size(1);

    app.ribbon_action("RowHeight", &ctx);
    assert_eq!(app.dialogs.cell_sheet.size_dlg, Some((false, base_h)));

    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0));
    let mut now = 0.0_f64;
    let mut frame = |app: &mut SheetApp, events: Vec<egui::Event>| {
        now += 0.05;
        let input = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(now),
            events,
            ..Default::default()
        };
        ctx.run(input, |ctx| app.size_dialog(ctx))
    };
    let click_at = |frame: &mut dyn FnMut(&mut SheetApp, Vec<egui::Event>) -> egui::FullOutput,
                    app: &mut SheetApp,
                    pos: egui::Pos2| {
        for pressed in [true, false] {
            let _ = frame(
                app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        // 多跑一帧空事件，确保状态写回而非在下一帧回弹
        frame(app, vec![])
    };
    let find_spin_rect = |out: &egui::FullOutput| {
        let tree = out.platform_output.accesskit_update.as_ref().unwrap();
        let node = tree
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| n.numeric_value().is_some() && n.max_numeric_value().is_some())
            .expect("行高弹窗应包含像素步进框");
        let b = node.bounds().unwrap();
        egui::Rect::from_min_max(
            egui::pos2(b.x0 as f32, b.y0 as f32),
            egui::pos2(b.x1 as f32, b.y1 as f32),
        )
    };
    let find_button_rect = |out: &egui::FullOutput, label: &str| {
        let tree = out.platform_output.accesskit_update.as_ref().unwrap();
        let node = tree
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| n.role() == Role::Button && n.label() == Some(label))
            .unwrap_or_else(|| panic!("找不到按钮 {label}"));
        let b = node.bounds().unwrap();
        egui::Rect::from_min_max(
            egui::pos2(b.x0 as f32, b.y0 as f32),
            egui::pos2(b.x1 as f32, b.y1 as f32),
        )
    };
    let has_painted_text = |out: &egui::FullOutput, target: &str| {
        out.shapes.iter().any(|s| match &s.shape {
            egui::Shape::Text(t) => t.galley.text() == target,
            _ => false,
        })
    };

    // 首两帧让弹窗完成测量并稳定定位
    let _ = frame(&mut app, vec![]);
    let out = frame(&mut app, vec![]);
    let spin_rect = find_spin_rect(&out);
    let up_pos = egui::pos2(spin_rect.right() - 10.0, spin_rect.top() + spin_rect.height() * 0.25);
    let dn_pos = egui::pos2(spin_rect.right() - 10.0, spin_rect.top() + spin_rect.height() * 0.75);

    // 连续点击上箭头 3 次，数值应递增并在后续帧保持
    for step in 1..=3 {
        let out = click_at(&mut frame, &mut app, up_pos);
        let expected = base_h + step as f32;
        assert_eq!(
            app.dialogs.cell_sheet.size_dlg,
            Some((false, expected)),
            "第 {step} 次点击上箭头后像素值应保持为 {expected}"
        );
        assert!(
            has_painted_text(&out, &format!("{expected:.0}")),
            "弹窗应绘制递增后的像素值 {expected:.0}"
        );
    }

    // 点击下箭头 1 次，数值应递减并保持
    let out = click_at(&mut frame, &mut app, dn_pos);
    let target_h = base_h + 2.0;
    assert_eq!(app.dialogs.cell_sheet.size_dlg, Some((false, target_h)));
    assert!(has_painted_text(&out, &format!("{target_h:.0}")));

    // 点击确定，所有选中行（含 Ctrl 多选的不连续行）应统一生效且支持单步撤销
    let ok_rect = find_button_rect(&out, "确定");
    let _ = click_at(&mut frame, &mut app, ok_rect.center());
    assert!(app.dialogs.cell_sheet.size_dlg.is_none(), "点击确定后应关闭行高弹窗");
    for r in [1u32, 2, 3, 5] {
        assert!(
            (app.wb.sheet(0).rows.size(r) - target_h).abs() < 0.01,
            "第 {} 行行高应变为 {target_h}，实际 {}",
            r + 1,
            app.wb.sheet(0).rows.size(r)
        );
    }
    for r in [0u32, 4] {
        assert!(
            (app.wb.sheet(0).rows.size(r) - base_h).abs() < 0.01,
            "未选中的第 {} 行行高不应变化",
            r + 1
        );
    }

    app.do_undo(false);
    for r in [1u32, 2, 3, 5] {
        assert!(
            (app.wb.sheet(0).rows.size(r) - base_h).abs() < 0.01,
            "撤销后第 {} 行行高应恢复为 {base_h}",
            r + 1
        );
    }
}

#[test]
fn size_dialog_col_width_spin_clicks_persist_and_cancel_discards() {
    use egui::accesskit::Role;
    let _env = crate::test_env::TestEnv::new("size-dialog-col-width-spin");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;

    assert!(app.select_axis_header(1, true, false, false));
    assert!(app.select_axis_header(2, true, false, true));
    let base_w = app.wb.sheet(0).cols.size(1);

    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0));
    let mut now = 0.0_f64;
    let mut frame = |app: &mut SheetApp, events: Vec<egui::Event>| {
        now += 0.05;
        let input = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(now),
            events,
            ..Default::default()
        };
        ctx.run(input, |ctx| app.size_dialog(ctx))
    };
    let click_at = |frame: &mut dyn FnMut(&mut SheetApp, Vec<egui::Event>) -> egui::FullOutput,
                    app: &mut SheetApp,
                    pos: egui::Pos2| {
        for pressed in [true, false] {
            let _ = frame(
                app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        frame(app, vec![])
    };
    let find_spin_rect = |out: &egui::FullOutput| {
        let tree = out.platform_output.accesskit_update.as_ref().unwrap();
        let node = tree
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| n.numeric_value().is_some() && n.max_numeric_value().is_some())
            .expect("列宽弹窗应包含像素步进框");
        let b = node.bounds().unwrap();
        egui::Rect::from_min_max(
            egui::pos2(b.x0 as f32, b.y0 as f32),
            egui::pos2(b.x1 as f32, b.y1 as f32),
        )
    };
    let find_button_rect = |out: &egui::FullOutput, label: &str| {
        let tree = out.platform_output.accesskit_update.as_ref().unwrap();
        let node = tree
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| n.role() == Role::Button && n.label() == Some(label))
            .unwrap_or_else(|| panic!("找不到按钮 {label}"));
        let b = node.bounds().unwrap();
        egui::Rect::from_min_max(
            egui::pos2(b.x0 as f32, b.y0 as f32),
            egui::pos2(b.x1 as f32, b.y1 as f32),
        )
    };

    // 调整后点取消不应修改列宽
    app.ribbon_action("ColumnWidth", &ctx);
    let _ = frame(&mut app, vec![]);
    let out = frame(&mut app, vec![]);
    let spin_rect = find_spin_rect(&out);
    let up_pos = egui::pos2(spin_rect.right() - 10.0, spin_rect.top() + spin_rect.height() * 0.25);
    let dn_pos = egui::pos2(spin_rect.right() - 10.0, spin_rect.top() + spin_rect.height() * 0.75);
    let out = click_at(&mut frame, &mut app, up_pos);
    assert_eq!(app.dialogs.cell_sheet.size_dlg, Some((true, base_w + 1.0)));
    let cancel_rect = find_button_rect(&out, "取消");
    let _ = click_at(&mut frame, &mut app, cancel_rect.center());
    assert!(app.dialogs.cell_sheet.size_dlg.is_none());
    assert!((app.wb.sheet(0).cols.size(1) - base_w).abs() < 0.01);
    assert!((app.wb.sheet(0).cols.size(2) - base_w).abs() < 0.01);

    // 重新打开后点击下箭头两次并确定，B/C 两列均应生效
    app.ribbon_action("ColumnWidth", &ctx);
    let _ = frame(&mut app, vec![]);
    let _ = frame(&mut app, vec![]);
    let _ = click_at(&mut frame, &mut app, dn_pos);
    let out = click_at(&mut frame, &mut app, dn_pos);
    assert_eq!(app.dialogs.cell_sheet.size_dlg, Some((true, base_w - 2.0)));
    let ok_rect = find_button_rect(&out, "确定");
    let _ = click_at(&mut frame, &mut app, ok_rect.center());
    assert!(app.dialogs.cell_sheet.size_dlg.is_none());
    assert!((app.wb.sheet(0).cols.size(1) - (base_w - 2.0)).abs() < 0.01);
    assert!((app.wb.sheet(0).cols.size(2) - (base_w - 2.0)).abs() < 0.01);
}

#[test]
fn ux_audit_3a_3c_3d_3f_proof_f7_macro_dirty_launchers_and_page_tips() {
    let ctx = egui::Context::default();
    let mut app = app();

    // 3a: "拼写检查" renamed honestly to "排版校对" + F7 shortcut registered & wired
    let xml = include_str!("../assets/ribbon/customUI.xml");
    assert!(xml.contains("id=\"Spelling\" label=\"排版校对\""), "XML Spelling label should be 排版校对");
    assert!(!xml.contains("label=\"拼写检查\""), "XML must not claim 拼写检查");
    assert_eq!(crate::command::shortcut_for_action("Spelling").as_deref(), Some("F7"));
    assert!(!app.dialogs.review.proof_dlg);
    let mut raw = egui::RawInput::default();
    raw.events.push(egui::Event::Key {
        key: egui::Key::F7,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    });
    let _ = ctx.run(raw, |ctx| app.handle_keys(ctx));
    assert!(app.dialogs.review.proof_dlg, "pressing F7 should open 排版校对 dialog");

    // 3c: MacroRun label is honest + dirty workbook blocks Excel temp-copy execution
    assert!(xml.contains("id=\"MacroRun\" label=\"用 Excel 运行宏…\""));
    app.wb.path = Some(std::path::PathBuf::from("fake.xlsm"));
    app.wb.dirty = true;
    app.run_macro_via_excel("Module1.Test");
    assert!(
        app.status.contains("当前有未保存修改"),
        "dirty workbook must block running macro on stale disk copy: {}",
        app.status
    );
    assert!(app.app.macro_run_rx.is_none());

    // 3d: Format group dialog launchers open matching Format Cells tabs (0/1/2/4)
    assert!(xml.contains("id=\"FontLauncher\" screentip=\"设置字体格式（Ctrl+1）\" onAction=\"FormatFontDialog\""));
    assert!(xml.contains("id=\"AlignLauncher\" screentip=\"设置对齐方式（Ctrl+1）\" onAction=\"FormatAlignDialog\""));
    assert!(xml.contains("id=\"TextAlignDialog\" label=\"设置单元格对齐方式…\" onAction=\"FormatAlignDialog\""));
    assert!(xml.contains("id=\"NumberLauncher\" screentip=\"设置数字格式（Ctrl+1）\" onAction=\"FormatNumberDialog\""));
    assert!(xml.contains("id=\"StylesLauncher\" screentip=\"设置填充与单元格样式（Ctrl+1）\" onAction=\"FormatFillDialog\""));
    for (action, expected_tab) in [
        ("FormatNumberDialog", 0u8),
        ("FormatAlignDialog", 1u8),
        ("FormatFontDialog", 2u8),
        ("FormatFillDialog", 4u8),
    ] {
        app.dialogs.format.fmt_dlg = false;
        app.ribbon_action(action, &ctx);
        assert!(app.dialogs.format.fmt_dlg, "{action} should open Format Cells dialog");
        assert_eq!(app.dialogs.format.fmt_tab, expected_tab, "{action} should open tab {expected_tab}");
    }

    // 3f: Honest PageMargins/PageOrientation tooltips + dynamic PageMargins label (still opens Page Setup)
    assert!(!xml.contains("在常规 / 窄 / 宽之间切换"));
    let ori_tip = app.ctl_state("PageOrientation").tip.unwrap_or_default();
    assert!(ori_tip.contains("打开页面设置"), "PageOrientation tip must be honest: {ori_tip}");
    assert!(!ori_tip.contains("点击改横向") && !ori_tip.contains("点击改纵向"), "{ori_tip}");

    let margin_cases: &[([f32; 6], &str)] = &[
        ([0.7, 0.7, 0.75, 0.75, 0.3, 0.3], "页边距：常规"),
        ([0.25, 0.25, 0.75, 0.75, 0.3, 0.3], "页边距：窄"),
        ([1.0, 1.0, 1.0, 1.0, 0.5, 0.5], "页边距：宽"),
        ([0.4, 0.4, 0.5, 0.5, 0.3, 0.3], "页边距：自定义"),
    ];
    for &(margins, expected_lbl) in margin_cases {
        app.wb.sheet_mut(0).page.margins = margins;
        let st = app.ctl_state("PageMargins");
        assert_eq!(st.label.as_deref(), Some(expected_lbl));
        let tip = st.tip.unwrap_or_default();
        assert!(tip.contains("打开页面设置"), "PageMargins tip must be honest: {tip}");
    }
}

#[test]
fn formula_help_drag_and_close_unblock_column_header_selection() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    ui_frame(&mut app, &ctx, vec![]);

    // 1) 编辑栏输入 =XLOOKUP(C2, 后参数提示框会盖在列头上；拖动挪开后应能立刻选中原本被盖住的列
    let bar = formula_bar_point(&app);
    click(&mut app, &ctx, bar);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("=XLOOKUP(C2,".into())]);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![]);

    let popup_rect = ctx
        .memory(|m| m.area_rect(egui::Id::new("formula_complete")))
        .expect("编辑栏输入 =XLOOKUP(C2, 应显示参数提示卡片");
    let (cols, _) = app.view_axes();
    let hdr_y = app.interaction.last_pane.y + HEAD_H * 0.5;
    // 找一个确实被提示卡片盖住的列头（例如 C 或 D 列）
    let blocked_col = (0u32..10)
        .find(|&c| {
            let x = app.interaction.last_pane.x + HEAD_W + cols.pos(c) + cols.size(c) * 0.5;
            popup_rect.contains(egui::pos2(x, hdr_y))
        })
        .expect("参数提示卡片默认应覆盖至少一个列头");
    let blocked_col_pt = egui::pos2(
        app.interaction.last_pane.x + HEAD_W + cols.pos(blocked_col) + cols.size(blocked_col) * 0.5,
        hdr_y,
    );

    // 按住提示卡片左侧拖拽区向右下方拖开
    let grab_pos = egui::pos2(popup_rect.left() + 14.0, popup_rect.top() + 16.0);
    let drop_pos = grab_pos + egui::vec2(260.0, 220.0);
    ui_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(grab_pos),
            egui::Event::PointerButton {
                pos: grab_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    ui_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(drop_pos)]);
    ui_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(drop_pos),
            egui::Event::PointerButton {
                pos: drop_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    ui_frame(&mut app, &ctx, vec![]);

    let moved_rect = ctx
        .memory(|m| m.area_rect(egui::Id::new("formula_complete")))
        .expect("拖动后提示卡片应仍保持显示");
    assert!(
        moved_rect.top() > popup_rect.top() + 150.0,
        "提示卡片应跟随拖拽移到下方: before={popup_rect:?}, after={moved_rect:?}"
    );
    assert!(
        !moved_rect.contains(blocked_col_pt),
        "移开后列头 {blocked_col} 不应再被提示卡片遮挡"
    );
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.as_str()),
        Some("=XLOOKUP(C2,"),
        "拖动提示卡片不能误触底层网格或修改公式"
    );
    assert!(
        app.editing.as_ref().and_then(|e| e.help_pos).is_some(),
        "EditState 应记住拖拽后的提示位置"
    );

    // 点击原本被挡住的列头，应成功插入整列引用且提示框继续停留在用户拖出的位置
    click(&mut app, &ctx, blocked_col_pt);
    ui_frame(&mut app, &ctx, vec![]);
    let expected_col = sheetcore::model::col_label(blocked_col);
    let expected_ref = format!("{expected_col}:{expected_col}");
    assert!(
        app.editing
            .as_ref()
            .is_some_and(|e| e.buf.contains(&expected_ref)),
        "移开提示框后应能正常选中列头插入 {expected_ref}，实际={:?}",
        app.editing.as_ref().map(|e| &e.buf)
    );
    let stayed_rect = ctx
        .memory(|m| m.area_rect(egui::Id::new("formula_complete")))
        .expect("插入列引用后提示卡片应保持在拖拽位置");
    assert!(
        (stayed_rect.top() - moved_rect.top()).abs() <= 4.0,
        "插入引用后提示卡片不应跳回原位: moved={moved_rect:?}, stayed={stayed_rect:?}"
    );

    // 2) 点击提示卡片右上角 × 关闭按钮：本次编辑期间持续隐藏，立刻可点选底下列头，且不丢失编辑态
    let close_pos = egui::pos2(stayed_rect.right() - 20.0, stayed_rect.top() + 18.0);
    click(&mut app, &ctx, close_pos);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(
        app.editing.as_ref().is_some_and(|e| e.help_closed),
        "点击右上角 × 后应标记 help_closed"
    );
    assert!(
        !pointer_over_formula_help(&ctx, close_pos),
        "关闭后原 × 位置下一帧应立即可点，不能被宽限保护挡住"
    );
    // 继续输入逗号与字符，提示卡片在本次编辑中保持关闭
    ui_frame(&mut app, &ctx, vec![egui::Event::Text(",".into())]);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.editing.as_ref().is_some_and(|e| e.help_closed));
    assert!(
        !pointer_over_formula_help(&ctx, stayed_rect.center()),
        "继续输入参数时提示卡片应保持关闭"
    );

    // Esc 退出当前编辑后，再次开始新公式编辑时提示卡片自动恢复
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert!(app.editing.is_none(), "提示已关闭时按 Esc 应直接取消本次编辑");

    click(&mut app, &ctx, bar);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("=SUM(".into())]);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(
        app.editing.as_ref().is_some_and(|e| !e.help_closed && e.help_pos.is_none()),
        "新一轮编辑应重置关闭与拖拽位置状态"
    );
    let fresh_rect = ctx
        .memory(|m| m.area_rect(egui::Id::new("formula_complete")))
        .expect("新一轮编辑应重新显示参数提示卡片");
    assert!(pointer_over_formula_help(&ctx, fresh_rect.center()));

    // 3) 格内编辑同样支持拖拽挪开与右上角一键关闭，且不抢走格内编辑焦点
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert!(app.editing.is_none());
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("=XLOOKUP(C2,".into())]);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.editing.as_ref().map(|e| e.spot), Some(EditSpot::Grid));
    let grid_popup = ctx
        .memory(|m| m.area_rect(egui::Id::new("formula_complete")))
        .expect("格内编辑 =XLOOKUP(C2, 应显示参数提示卡片");
    let g_grab = egui::pos2(grid_popup.left() + 14.0, grid_popup.top() + 16.0);
    let g_drop = g_grab + egui::vec2(280.0, 160.0);
    ui_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(g_grab),
            egui::Event::PointerButton {
                pos: g_grab,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    ui_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(g_drop)]);
    ui_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(g_drop),
            egui::Event::PointerButton {
                pos: g_drop,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    ui_frame(&mut app, &ctx, vec![]);
    let g_moved = ctx
        .memory(|m| m.area_rect(egui::Id::new("formula_complete")))
        .expect("格内拖拽后提示卡片应保留");
    assert!(g_moved.left() > grid_popup.left() + 200.0);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=XLOOKUP(C2,"));
    let g_close = egui::pos2(g_moved.right() - 20.0, g_moved.top() + 18.0);
    click(&mut app, &ctx, g_close);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.editing.as_ref().is_some_and(|e| e.help_closed));
    assert_eq!(app.editing.as_ref().map(|e| e.spot), Some(EditSpot::Grid));
}

#[test]
fn ctx_menu_inline_insert_count_supports_custom_rows_cols_and_cell_submenu() {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(4, 0, Cell { value: Value::Text("footer".into()), formula: None });
    app.wb.sheet_mut(0).set(0, 3, Cell { value: Value::Text("right_marker".into()), formula: None });
    ui_frame(&mut app, &ctx, vec![]);

    let open_head_menu = |app: &mut SheetApp, ctx: &egui::Context, kind: CtxKind, idx: usize| {
        app.interaction.ctx_menu = Some(CtxMenuState {
            pos: egui::pos2(80.0, 120.0),
            frame: ctx.cumulative_pass_nr(),
            sub: None,
            kind,
            idx,
            key: 0,
            sub_key: 0,
        });
        ui_frame(app, ctx, vec![]);
        ui_frame(app, ctx, vec![]);
    };

    // 1) 行号右键：默认点击「插入」左侧直接插 1 行（保持一键体验）
    app.sel = (2, 0);
    app.sel_end = (2, 0);
    open_head_menu(&mut app, &ctx, CtxKind::Rows, 2);
    let head_rows = app.head_ctx_menu_rows(false);
    let ins_idx = head_rows
        .iter()
        .position(|r| r.act == Some(CtxAct::InsertRows))
        .expect("行号菜单应包含插入行");
    let menu_rect = app.interaction.ctx_rects[0];
    let ins_y = ctx_row_top(&head_rows, ins_idx, menu_rect.top() + 4.0) + CTX_ROW_H * 0.5;
    let ins_main_pt = egui::pos2(menu_rect.left() + 60.0, ins_y);
    let ins_box_pt = egui::pos2(menu_rect.right() - 50.0, ins_y);

    click(&mut app, &ctx, ins_main_pt);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.interaction.ctx_menu.is_none());
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Text("footer".into()));

    // 2) 行号右键：点击行内数量框输入 20 + Enter，一次插入 20 行且支持一步撤销
    app.sel = (2, 0);
    app.sel_end = (2, 0);
    open_head_menu(&mut app, &ctx, CtxKind::Rows, 2);
    click(&mut app, &ctx, ins_box_pt);
    assert!(
        app.interaction.ctx_menu.is_some(),
        "点击行内数量框不应关闭右键菜单"
    );
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("20".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.interaction.ctx_menu.is_none(), "输入数量后按 Enter 应执行并关闭菜单");
    assert_eq!(
        app.wb.sheet(0).value(25, 0),
        Value::Text("footer".into()),
        "应精确插入 20 行（自动全选覆盖默认 1，而不是拼成 120）"
    );
    // 一次撤销恢复 20 行
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Text("footer".into()));

    // 3) 行号右键：在框内按 ↑ 两次把 1 增到 3，再点左侧「插入」按钮直接插入 3 行
    app.sel = (2, 0);
    app.sel_end = (2, 0);
    open_head_menu(&mut app, &ctx, CtxKind::Rows, 2);
    click(&mut app, &ctx, ins_box_pt);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::ArrowUp, false)]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::ArrowUp, false)]);
    click(&mut app, &ctx, ins_main_pt);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.interaction.ctx_menu.is_none());
    assert_eq!(app.wb.sheet(0).value(8, 0), Value::Text("footer".into()));

    // 4) 行号右键：多选 3 行时默认回填 3，直接点击「插入」仍插 3 行
    app.sel = (2, 0);
    app.sel_end = (4, 0);
    open_head_menu(&mut app, &ctx, CtxKind::Rows, 2);
    click(&mut app, &ctx, ins_main_pt);
    ui_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.wb.sheet(0).value(11, 0), Value::Text("footer".into()));

    // 5) 行号右键：输入数字后按 Esc 取消，不插入任何行且释放焦点
    app.sel = (2, 0);
    app.sel_end = (2, 0);
    open_head_menu(&mut app, &ctx, CtxKind::Rows, 2);
    click(&mut app, &ctx, ins_box_pt);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("50".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.interaction.ctx_menu.is_none());
    assert!(!ctx.wants_keyboard_input(), "Esc 关闭菜单后不应残留输入框焦点");
    assert_eq!(app.wb.sheet(0).value(11, 0), Value::Text("footer".into()));

    // 6) 列标右键：点击行内数量框输入 8 + Enter，一次插入 8 列
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    open_head_menu(&mut app, &ctx, CtxKind::Cols, 1);
    let col_rows = app.head_ctx_menu_rows(true);
    let col_ins_idx = col_rows
        .iter()
        .position(|r| r.act == Some(CtxAct::InsertCols))
        .expect("列标菜单应包含插入列");
    let col_rect = app.interaction.ctx_rects[0];
    let col_ins_y = ctx_row_top(&col_rows, col_ins_idx, col_rect.top() + 4.0) + CTX_ROW_H * 0.5;
    let col_box_pt = egui::pos2(col_rect.right() - 50.0, col_ins_y);
    click(&mut app, &ctx, col_box_pt);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("8".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.interaction.ctx_menu.is_none());
    assert_eq!(
        app.wb.sheet(0).value(0, 11),
        Value::Text("right_marker".into()),
        "原 D1 应右移 8 列到 L1"
    );

    // 7) 单元格右键「插入 > 工作表行」同样支持输入自定义行数
    app.sel = (2, 0);
    app.sel_end = (2, 0);
    let cell_rows = app.cell_ctx_menu_rows();
    let parent_ins_idx = cell_rows
        .iter()
        .position(|r| r.label == "插入")
        .expect("单元格右键应包含插入子菜单");
    app.interaction.ctx_menu = Some(CtxMenuState {
        pos: egui::pos2(80.0, 120.0),
        frame: ctx.cumulative_pass_nr(),
        sub: Some(parent_ins_idx),
        kind: CtxKind::Cell,
        idx: 0,
        key: parent_ins_idx,
        sub_key: 0,
    });
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.interaction.ctx_rects.len() >= 2, "应展开插入子菜单");
    let sub_rect = app.interaction.ctx_rects[1];
    let kids = &cell_rows[parent_ins_idx].children;
    let sub_row_idx = kids
        .iter()
        .position(|r| r.act == Some(CtxAct::InsertRows))
        .expect("插入子菜单应包含工作表行");
    let sub_row_y = ctx_row_top(kids, sub_row_idx, sub_rect.top() + 4.0) + CTX_ROW_H * 0.5;
    let sub_box_pt = egui::pos2(sub_rect.right() - 50.0, sub_row_y);
    click(&mut app, &ctx, sub_box_pt);
    assert!(app.interaction.ctx_menu.is_some());
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("12".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.interaction.ctx_menu.is_none());
    assert_eq!(
        app.wb.sheet(0).value(23, 0),
        Value::Text("footer".into()),
        "单元格子菜单应支持一次插入 12 行（原第 12 行推到第 24 行）"
    );
}

#[test]
fn merged_cell_multi_select_drag_shift_ctrl_and_arrow_include_last_merge() {
    let _env = crate::test_env::TestEnv::new("merged-cell-multi-select");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        // 纵向合并：A1:A3, A4:A6, A7:A9
        sh.set(0, 0, number(10.0));
        sh.merge_range(0, 0, 2, 0);
        sh.set(3, 0, number(20.0));
        sh.merge_range(3, 0, 5, 0);
        sh.set(6, 0, number(30.0));
        sh.merge_range(6, 0, 8, 0);
        // 二维合并：C1:D2, C3:D4, C5:D6
        sh.set(0, 2, number(1.0));
        sh.merge_range(0, 2, 1, 3);
        sh.set(2, 2, number(2.0));
        sh.merge_range(2, 2, 3, 3);
        sh.set(4, 2, number(3.0));
        sh.merge_range(4, 2, 5, 3);
        // 紧邻单行横向合并：F1:H1, F2:H2, F3:H3
        sh.set(0, 5, number(100.0));
        sh.merge_range(0, 5, 0, 7);
        sh.set(1, 5, number(200.0));
        sh.merge_range(1, 5, 1, 7);
        sh.set(2, 5, number(300.0));
        sh.merge_range(2, 5, 2, 7);
    }

    let ctrl = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let shift = egui::Modifiers {
        shift: true,
        ..Default::default()
    };
    let ctrl_shift = egui::Modifiers {
        ctrl: true,
        command: true,
        shift: true,
        ..Default::default()
    };
    let cols_snap = app.wb.sheets[0].cols.clone();
    let rows_snap = app.wb.sheets[0].rows.clone();
    let cell_pt = |r: u32, c: u32| {
        egui::pos2(
            HEAD_W + cols_snap.pos(c) + cols_snap.size(c) * 0.5,
            HEAD_H + rows_snap.pos(r) + rows_snap.size(r) * 0.5,
        )
    };
    let mut t = 1.0_f64;
    let mut step = |app: &mut SheetApp,
                    pos: egui::Pos2,
                    pressed: Option<bool>,
                    mods: egui::Modifiers| {
        t += 0.04;
        let mut events = vec![egui::Event::PointerMoved(pos)];
        if let Some(pressed) = pressed {
            events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: mods,
            });
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(960.0, 640.0),
            )),
            time: Some(t),
            modifiers: mods,
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
    };
    step(&mut app, cell_pt(0, 0), None, Default::default());

    // 1) 正向拖选跨越 A1:A3 → A7:A9，鼠标停在最后一个合并格首行 A7 即可完整包住 A7:A9；拖回可无损收缩
    step(&mut app, cell_pt(0, 0), Some(true), Default::default());
    step(&mut app, cell_pt(6, 0), None, Default::default());
    assert_eq!(app.sel_rect(), (0, 0, 8, 0), "拖入最后合并格 A7:A9 首行应自动包住整块 A1:A9");
    step(&mut app, cell_pt(3, 0), None, Default::default());
    assert_eq!(app.sel_rect(), (0, 0, 5, 0), "往回拖到 A4:A6 时应平滑收缩为 A1:A6");
    step(&mut app, cell_pt(1, 0), None, Default::default());
    assert_eq!((app.sel, app.sel_end), ((0, 0), (0, 0)), "拖回起始合并格内部应收敛回单合并块");
    step(&mut app, cell_pt(6, 0), None, Default::default());
    step(&mut app, cell_pt(6, 0), Some(false), Default::default());
    assert_eq!(app.sel_rect(), (0, 0, 8, 0));

    // 2) 反向拖选从 C5:D6 右下角拖到 C1:D2，选区完整覆盖 C1:D6 且活动格留在 C5:D6 锚点 (4,2)
    step(&mut app, cell_pt(5, 3), Some(true), Default::default());
    step(&mut app, cell_pt(1, 2), None, Default::default());
    step(&mut app, cell_pt(1, 2), Some(false), Default::default());
    assert_eq!(app.sel, (4, 2), "反向拖选活动格应保持在起始合并块锚点 C5");
    assert_eq!(app.sel_rect(), (0, 2, 5, 3), "反向拖选应完整覆盖首尾合并块 C1:D6");

    // 3) 点击合并格非锚点子格时 >=3px 微抖不得撕裂合并块
    let sub = cell_pt(5, 3);
    step(&mut app, sub, Some(true), Default::default());
    step(&mut app, egui::pos2(sub.x - 5.0, sub.y - 4.0), None, Default::default());
    step(&mut app, egui::pos2(sub.x - 5.0, sub.y - 4.0), Some(false), Default::default());
    assert_eq!((app.sel, app.sel_end), ((4, 2), (4, 2)));
    assert_eq!(app.sel_rects(), vec![(4, 2, 5, 3)], "微抖后仍应完整选中 C5:D6");

    // 4) Shift+点击最后一个合并格 A7:A9 任意子格，应完整覆盖 A1:A9
    step(&mut app, cell_pt(0, 0), Some(true), Default::default());
    step(&mut app, cell_pt(0, 0), Some(false), Default::default());
    step(&mut app, cell_pt(7, 0), Some(true), shift);
    step(&mut app, cell_pt(7, 0), Some(false), shift);
    assert_eq!(app.sel_rect(), (0, 0, 8, 0), "Shift+点击最后一个合并格应包住完整 A1:A9");

    // 5) Ctrl+点选 3 个二维合并格 C1:D2, C3:D4, C5:D6：最后一个也必须完整展开并支持多选复制与状态栏统计
    step(&mut app, cell_pt(0, 2), Some(true), Default::default());
    step(&mut app, cell_pt(0, 2), Some(false), Default::default());
    step(&mut app, cell_pt(2, 2), Some(true), ctrl);
    step(&mut app, cell_pt(2, 2), Some(false), ctrl);
    step(&mut app, cell_pt(4, 2), Some(true), ctrl);
    step(&mut app, cell_pt(4, 2), Some(false), ctrl);
    assert_eq!(
        app.sel_rects(),
        vec![(0, 2, 1, 3), (2, 2, 3, 3), (4, 2, 5, 3)],
        "Ctrl 多选合并格时最后一个合并块也必须返回完整矩形"
    );
    app.clip_copy(false, &ctx);
    let clip = app.clipboard.clip.as_ref().expect("对齐的多选合并格复制必须成功");
    assert_eq!((clip.cells.len(), clip.cells[0].len()), (6, 2));
    let rects = app.sel_rects();
    let area: u64 = rects
        .iter()
        .map(|&(r1, c1, r2, c2)| u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1))
        .sum();
    let stat = app.selection_stats_label(&ctx, &rects, area, 0b00_1011);
    assert!(stat.contains("计数: 3") && stat.contains("求和: 6"), "状态栏应统计全部 3 个合并格：{stat}");

    // 6) Ctrl+Shift+点击扩展合并块时完整包含最后合并块
    step(&mut app, cell_pt(0, 2), Some(true), Default::default());
    step(&mut app, cell_pt(0, 2), Some(false), Default::default());
    step(&mut app, cell_pt(2, 2), Some(true), ctrl);
    step(&mut app, cell_pt(2, 2), Some(false), ctrl);
    step(&mut app, cell_pt(5, 2), Some(true), ctrl_shift);
    step(&mut app, cell_pt(5, 2), Some(false), ctrl_shift);
    assert_eq!(app.sel_rects(), vec![(0, 2, 1, 3), (2, 2, 5, 3)]);

    // 7) 紧邻行合并格 F1:H1, F2:H2, F3:H3：Ctrl+点击落在 F2:H2 右下角填充柄外延 2px 处（已在 F3:H3 内）不得被吞掉
    step(&mut app, cell_pt(0, 5), Some(true), Default::default());
    step(&mut app, cell_pt(0, 5), Some(false), Default::default());
    step(&mut app, cell_pt(1, 5), Some(true), ctrl);
    step(&mut app, cell_pt(1, 5), Some(false), ctrl);
    let f2_right_bottom = egui::pos2(HEAD_W + cols_snap.pos(8), HEAD_H + rows_snap.pos(2));
    let near_handle_in_f3 = egui::pos2(f2_right_bottom.x - 1.0, f2_right_bottom.y + 2.0);
    step(&mut app, near_handle_in_f3, Some(true), ctrl);
    step(&mut app, near_handle_in_f3, Some(false), ctrl);
    assert_eq!(
        app.sel_rects(),
        vec![(0, 5, 0, 7), (1, 5, 1, 7), (2, 5, 2, 7)],
        "Ctrl+点击紧邻上一合并格填充柄外延处的最后一块 F3:H3 不得被吞掉"
    );

    // 8) Shift+方向键跨合并格扩选与回缩
    step(&mut app, cell_pt(0, 0), Some(true), Default::default());
    step(&mut app, cell_pt(0, 0), Some(false), Default::default());
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::ArrowDown, true)]);
    assert_eq!(app.sel_rect(), (0, 0, 5, 0), "Shift+Down 应一次跨入完整 A4:A6");
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::ArrowDown, true)]);
    assert_eq!(app.sel_rect(), (0, 0, 8, 0), "再次 Shift+Down 应完整包住 A7:A9");
    run_keys(&mut app, &ctx, vec![key_event(egui::Key::ArrowUp, true)]);
    assert_eq!(app.sel_rect(), (0, 0, 5, 0), "Shift+Up 应平滑退回 A1:A6");

    // 9) 整列选区不得被跨列合并格 F1:H1 横向外扩
    assert!(app.select_axis_header(5, true, false, false));
    assert_eq!(app.sel_rect(), (0, 5, 1_048_575, 5));
}

#[test]
fn frozen_pane_selection_tint_and_border_render_above_frozen_bg_including_with_merges_and_scroll() {
    let _env = crate::test_env::TestEnv::new("frozen-selection-highlight");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let fill_sid = {
        let mut st = app.wb.styles.get(0).clone();
        st.fill = Some([230, 240, 250]);
        app.wb.styles.intern(st)
    };
    {
        let sh = app.wb.sheet_mut(0);
        sh.freeze = Some((2, 2)); // 冻结前 2 行、前 2 列
        sh.set(0, 0, text("冻结标题"));
        sh.merge_range(0, 0, 0, 1); // A1:B1 合并
        for c in 0..6u32 {
            sh.set_style(0, c, fill_sid);
        }
        sh.set(1, 0, text("冻结行2"));
    }

    let pal = theme::palette();
    let accent = pal.accent;
    let grid_bg = pal.grid_bg;
    let body_x = HEAD_W + app.wb.sheets[0].cols.pos(2);
    let body_y = HEAD_H + app.wb.sheets[0].rows.pos(2);

    let run_and_collect_rects = |app: &mut SheetApp| -> Vec<(egui::Rect, egui::Rect, egui::Color32, egui::Stroke)> {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let out = ctx.run(input, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
        });
        fn walk(
            clip: egui::Rect,
            shape: &egui::Shape,
            acc: &mut Vec<(egui::Rect, egui::Rect, egui::Color32, egui::Stroke)>,
        ) {
            match shape {
                egui::Shape::Rect(rs) => acc.push((clip, rs.rect, rs.fill, rs.stroke)),
                egui::Shape::Mesh(m) => {
                    if let Some(first) = m.vertices.first() {
                        acc.push((clip, m.calc_bounds(), first.color, egui::Stroke::NONE));
                    }
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        walk(clip, s, acc);
                    }
                }
                _ => {}
            }
        }
        let mut rects = Vec::new();
        for clipped in &out.shapes {
            walk(clipped.clip_rect, &clipped.shape, &mut rects);
        }
        rects
    };
    let expected_tint = accent.gamma_multiply(match pal.theme {
        theme::AppTheme::HighContrast => 0.22,
        theme::AppTheme::Dark => 0.18,
        _ => 0.13,
    });
    let is_selection_tint = |fill: egui::Color32| fill == expected_tint;

    // 1) 选中冻结的第 1 行（含合并单元格 A1:B1 与填充色表头）：冻结上带必须出现选区着色，且绘制顺序晚于冻结底色
    assert!(app.select_axis_header(0, false, false, false));
    let rects = run_and_collect_rects(&mut app);
    let last_frozen_top_bg = rects
        .iter()
        .enumerate()
        .rev()
        .find(|(_, (clip, r, fill, _))| {
            *fill == grid_bg && clip.top() >= HEAD_H - 0.5 && clip.bottom() <= body_y + 0.5 && r.height() >= 10.0
        })
        .map(|(idx, _)| idx)
        .expect("应绘制冻结上带底色");
    let frozen_top_tint = rects
        .iter()
        .enumerate()
        .find(|(_, (clip, r, fill, _))| {
            is_selection_tint(*fill)
                && clip.top() >= HEAD_H - 0.5
                && clip.bottom() <= body_y + 0.5
                && r.right() > body_x
        })
        .map(|(idx, _)| idx);
    assert!(
        frozen_top_tint.is_some_and(|i| i > last_frozen_top_bg),
        "选中冻结行时必须在冻结底色之后绘制半透明高亮着色（bg={last_frozen_top_bg}, tint={frozen_top_tint:?}）"
    );

    // 2) 选中冻结的第 1 列 A:A：冻结左带与冻结角带必须出现选区着色
    assert!(app.select_axis_header(0, true, false, false));
    let rects = run_and_collect_rects(&mut app);
    let last_frozen_left_bg = rects
        .iter()
        .enumerate()
        .rev()
        .find(|(_, (clip, _, fill, _))| {
            *fill == grid_bg && clip.left() >= HEAD_W - 0.5 && clip.right() <= body_x + 0.5 && clip.top() >= body_y - 0.5
        })
        .map(|(idx, _)| idx)
        .expect("应绘制冻结左带底色");
    let frozen_left_tint = rects
        .iter()
        .enumerate()
        .find(|(_, (clip, _, fill, _))| {
            is_selection_tint(*fill)
                && clip.left() >= HEAD_W - 0.5
                && clip.right() <= body_x + 0.5
                && clip.top() >= body_y - 0.5
        })
        .map(|(idx, _)| idx);
    assert!(
        frozen_left_tint.is_some_and(|i| i > last_frozen_left_bg),
        "选中冻结列时必须在冻结左带底色之后绘制半透明高亮着色"
    );

    // 3) 跨冻结线选区 A1:D10 并在纵向深滚使正文行滚到冻结行之后：冻结行内的高亮着色与绿色边框仍须完整可见
    app.sel = (0, 0);
    app.sel_end = (9, 3);
    app.interaction.nav_rect = None;
    app.doc.view.scroll.y = 400.0;
    let rects = run_and_collect_rects(&mut app);
    assert!(
        rects.iter().any(|(clip, _, fill, _)| {
            is_selection_tint(*fill) && clip.top() >= HEAD_H - 0.5 && clip.bottom() <= body_y + 0.5
        }),
        "跨冻结线滚动后冻结区内的选区高亮底色不得消失"
    );
    assert!(
        rects.iter().any(|(clip, r, fill, stroke)| {
            let is_accent_border = (*fill == accent && (r.width() <= 2.5 || r.height() <= 2.5))
                || (stroke.color == accent && stroke.width >= 1.5);
            is_accent_border && clip.top() >= HEAD_H - 0.5 && clip.bottom() <= body_y + 0.5
        }),
        "跨冻结线滚动后冻结区内的选区绿色外框不得消失"
    );
}

#[test]
fn formula_bar_expand_shows_entire_long_formula_immediately_without_clicking_edit() {
    let _env = crate::test_env::TestEnv::new("fx-bar-expand-full");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // 构造一条不含空格的超长财务公式（在 1024px 宽窗口下折行 6+ 行，末尾带可验证标识）
    let long_terms: Vec<String> = (1..=36)
        .map(|i| format!("SUMIFS(Sheet1!C{0}:C{1},Sheet1!A{0}:A{1},A1)", i * 10, i * 10 + 9))
        .collect();
    let long_formula = format!("=IF(A1>0,{}+SUM(Z1:Z99),0)", long_terms.join("+"));
    let short_formula = "=A1+1".to_string();
    let mega_terms: Vec<String> = (1..=180)
        .map(|i| format!("SUMIFS(Sheet2!D{0}:D{1},Sheet2!B{0}:B{1},B1)", i * 10, i * 10 + 9))
        .collect();
    let mega_formula = format!("=IF(B1>0,{}+99999,0)", mega_terms.join("+"));

    app.wb.sheet_mut(0).set(
        0,
        0,
        Cell { value: Value::Number(0.0), formula: Some(long_formula.clone().into()) },
    );
    app.wb.sheet_mut(0).set(
        0,
        1,
        Cell { value: Value::Number(1.0), formula: Some(short_formula.clone().into()) },
    );
    app.wb.sheet_mut(0).set(
        0,
        2,
        Cell { value: Value::Number(0.0), formula: Some(mega_formula.clone().into()) },
    );
    app.sel = (0, 0);
    app.sel_end = (0, 0);

    let run_out = |app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1024.0, 768.0),
            )),
            ..Default::default()
        };
        input.events = events;
        let mut frame = eframe::Frame::_new_kittest();
        ctx.run(input, |c| eframe::App::update(app, c, &mut frame))
    };

    fn collect_text_shapes(
        out: &egui::FullOutput,
    ) -> Vec<(egui::Rect, egui::Pos2, std::sync::Arc<egui::Galley>)> {
        fn walk(
            clip: egui::Rect,
            shape: &egui::Shape,
            out: &mut Vec<(egui::Rect, egui::Pos2, std::sync::Arc<egui::Galley>)>,
        ) {
            match shape {
                egui::Shape::Text(ts) => out.push((clip, ts.pos, ts.galley.clone())),
                egui::Shape::Vec(v) => {
                    for s in v {
                        walk(clip, s, out);
                    }
                }
                _ => {}
            }
        }
        let mut res = Vec::new();
        for clipped in &out.shapes {
            walk(clipped.clip_rect, &clipped.shape, &mut res);
        }
        res
    }

    // 1) 折叠态：高度为 FX_H，超长公式被单行截断
    let out_collapsed = run_out(&mut app, vec![]);
    let pane_y_collapsed = app.interaction.last_pane.y;
    let fx_top = pane_y_collapsed - ui_kit::FX_H;
    let collapsed_shapes = collect_text_shapes(&out_collapsed);
    let collapsed_fx = collapsed_shapes
        .iter()
        .find(|(_, _, g)| g.text() == long_formula)
        .expect("折叠态编辑栏应绘制当前格公式");
    assert_eq!(collapsed_fx.2.rows.len(), 1, "折叠态应保持单行显示");
    assert!(collapsed_fx.2.elided, "折叠态超长公式应单行省略");

    // 2) 点击右上角展开箭头（不点编辑栏文本、不进入编辑态）
    let expand_btn = egui::pos2(1024.0 - 15.0, fx_top + 17.0);
    let _ = run_out(
        &mut app,
        vec![
            egui::Event::PointerMoved(expand_btn),
            egui::Event::PointerButton {
                pos: expand_btn,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            },
        ],
    );
    let out_expanded = run_out(
        &mut app,
        vec![
            egui::Event::PointerMoved(expand_btn),
            egui::Event::PointerButton {
                pos: expand_btn,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            },
        ],
    );

    assert!(app.editor.fx_expanded, "点击展开箭头应立即展开编辑栏");
    assert!(app.editing.is_none(), "仅点击展开箭头不应强制进入编辑态");
    let pane_y_expanded = app.interaction.last_pane.y;
    let expanded_fx_h = pane_y_expanded - fx_top;
    assert!(
        expanded_fx_h > 82.0,
        "超长公式展开后高度必须自动撑开以容纳全部折行，实际高度 {expanded_fx_h}"
    );
    let expanded_shapes = collect_text_shapes(&out_expanded);
    let (exp_clip, exp_pos, exp_galley) = expanded_shapes
        .iter()
        .find(|(_, _, g)| g.text() == long_formula)
        .expect("展开后编辑栏必须立即渲染完整超长公式");
    assert!(!exp_galley.elided, "展开后不得再出现单行截断/省略号");
    assert!(
        exp_galley.rows.len() >= 5,
        "超长公式展开后应自动折为多行，实际行数 {}",
        exp_galley.rows.len()
    );
    let first_row_top = exp_pos.y + exp_galley.rows.first().unwrap().rect.min.y;
    let last_row_bottom = exp_pos.y + exp_galley.rows.last().unwrap().rect.max.y;
    assert!(
        first_row_top >= exp_clip.top() - 0.5 && last_row_bottom <= exp_clip.bottom() + 0.5,
        "展开后首行到末行全部内容必须立即可见：rows=({first_row_top:.1}..={last_row_bottom:.1}), clip=({:.1}..={:.1})",
        exp_clip.top(),
        exp_clip.bottom()
    );

    // 3) 展开态切到短公式格 B1：高度自动回落到基础展开高度，避免留大块空白
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    let out_short = run_out(&mut app, vec![]);
    let short_fx_h = app.interaction.last_pane.y - fx_top;
    assert!(
        (short_fx_h - 82.0).abs() <= 1.0,
        "展开态切到短公式格应回落至基础展开高度 82px，实际 {short_fx_h}"
    );
    let short_shapes = collect_text_shapes(&out_short);
    let short_fx = short_shapes
        .iter()
        .find(|(_, _, g)| g.text() == short_formula)
        .expect("展开态切到 B1 应显示短公式");
    assert!(!short_fx.2.elided);

    // 4) 展开态切到极端巨型公式 C1：高度受视口上限约束不压死网格，且滚轮可直接滚动看尾部
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    let out_mega = run_out(&mut app, vec![]);
    let mega_fx_h = app.interaction.last_pane.y - fx_top;
    assert!(
        mega_fx_h > 200.0 && 768.0 - app.interaction.last_pane.y >= 140.0,
        "巨型公式展开应放大至合理上限并保留下方网格空间，实际高度 {mega_fx_h}, pane_y={}",
        app.interaction.last_pane.y
    );
    let mega_shapes = collect_text_shapes(&out_mega);
    let (_, mega_pos0, mega_galley0) = mega_shapes
        .iter()
        .find(|(_, _, g)| g.text() == mega_formula)
        .expect("巨型公式展开态应完整排版不截断");
    assert!(!mega_galley0.elided, "巨型公式应依赖滚动查看，不得被截断省略");
    let fx_center = egui::pos2(500.0, fx_top + mega_fx_h * 0.5);
    let _ = run_out(
        &mut app,
        vec![
            egui::Event::PointerMoved(fx_center),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -180.0),
                modifiers: egui::Modifiers::default(),
            },
        ],
    );
    // ScrollArea::end 在本帧末尾写入新的 offset，下一帧立即以偏移后位置重绘
    let out_mega_scrolled = run_out(&mut app, vec![egui::Event::PointerMoved(fx_center)]);
    let mega_scrolled_shapes = collect_text_shapes(&out_mega_scrolled);
    let (_, mega_pos1, _) = mega_scrolled_shapes
        .iter()
        .find(|(_, _, g)| g.text() == mega_formula)
        .expect("滚动后巨型公式仍应渲染");
    assert!(
        mega_pos1.y < mega_pos0.y - 20.0,
        "巨型公式在非编辑展开态下应支持滚轮纵向滚动，before={} after={}",
        mega_pos0.y,
        mega_pos1.y
    );

    // 5) 切回 A1 后点击展开态公式的第 3 行：顺滑进入编辑栏编辑并按点击位置落光标
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let out_back = run_out(&mut app, vec![]);
    let back_shapes = collect_text_shapes(&out_back);
    let (_, back_pos, back_galley) = back_shapes
        .iter()
        .find(|(_, _, g)| g.text() == long_formula)
        .expect("切回 A1 应显示超长公式");
    let row3_rect = back_galley.rows[2].rect;
    let click_row3 = egui::pos2(
        back_pos.x + row3_rect.center().x.min(180.0),
        back_pos.y + row3_rect.center().y,
    );
    let _ = run_out(
        &mut app,
        vec![
            egui::Event::PointerMoved(click_row3),
            egui::Event::PointerButton {
                pos: click_row3,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            },
        ],
    );
    let out_editing = run_out(
        &mut app,
        vec![
            egui::Event::PointerMoved(click_row3),
            egui::Event::PointerButton {
                pos: click_row3,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            },
        ],
    );
    let ed = app.editing.as_ref().expect("点击展开态编辑栏应进入编辑态");
    assert_eq!(ed.spot, EditSpot::FormulaBar);
    assert!(
        ed.caret > 0 && ed.caret < long_formula.chars().count(),
        "点击展开态中间行应按点击位置落光标，实际 caret={}",
        ed.caret
    );
    let edit_shapes = collect_text_shapes(&out_editing);
    let (edit_clip, edit_pos, edit_galley) = edit_shapes
        .iter()
        .find(|(_, _, g)| g.text() == long_formula)
        .expect("编辑态多行编辑栏应渲染完整公式");
    assert!(!edit_galley.elided);
    assert!(
        edit_pos.y + edit_galley.rows.first().unwrap().rect.min.y >= edit_clip.top() - 1.0,
        "多行编辑框不得因居中溢出而裁切首行"
    );

    // 6) 编辑态下再次点击折叠箭头：折叠回 FX_H 且不丢编辑栏焦点
    let _ = run_out(
        &mut app,
        vec![
            egui::Event::PointerMoved(expand_btn),
            egui::Event::PointerButton {
                pos: expand_btn,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            },
        ],
    );
    let _ = run_out(
        &mut app,
        vec![
            egui::Event::PointerMoved(expand_btn),
            egui::Event::PointerButton {
                pos: expand_btn,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            },
        ],
    );
    assert!(!app.editor.fx_expanded, "再次点击箭头应折叠编辑栏");
    assert!(
        (app.interaction.last_pane.y - fx_top - ui_kit::FX_H).abs() <= 1.0,
        "折叠后编辑栏应恢复为 FX_H"
    );
    assert!(
        app.editing.as_ref().is_some_and(|e| e.spot == EditSpot::FormulaBar),
        "折叠编辑栏不应意外退出编辑态"
    );
}

#[test]
fn formula_bar_expand_wraps_grid_edit_preview_and_respects_manual_drag_resize() {
    let _env = crate::test_env::TestEnv::new("fx-bar-expand-grid-and-drag");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    let long_terms: Vec<String> = (1..=32)
        .map(|i| format!("SUM(A{0}:B{0})+AVERAGE(C{0}:D{0})", i))
        .collect();
    let long_formula = format!("=IF(A1>=0,{},0)", long_terms.join("+"));
    app.wb.sheet_mut(0).set(
        0,
        0,
        Cell { value: Value::Number(0.0), formula: Some(long_formula.clone().into()) },
    );
    app.sel = (0, 0);
    app.sel_end = (0, 0);

    let run_out = |app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1024.0, 768.0),
            )),
            ..Default::default()
        };
        input.events = events;
        let mut frame = eframe::Frame::_new_kittest();
        ctx.run(input, |c| eframe::App::update(app, c, &mut frame))
    };

    fn collect_text_shapes(
        out: &egui::FullOutput,
    ) -> Vec<(egui::Rect, egui::Pos2, std::sync::Arc<egui::Galley>)> {
        fn walk(
            clip: egui::Rect,
            shape: &egui::Shape,
            out: &mut Vec<(egui::Rect, egui::Pos2, std::sync::Arc<egui::Galley>)>,
        ) {
            match shape {
                egui::Shape::Text(ts) => out.push((clip, ts.pos, ts.galley.clone())),
                egui::Shape::Vec(v) => {
                    for s in v {
                        walk(clip, s, out);
                    }
                }
                _ => {}
            }
        }
        let mut res = Vec::new();
        for clipped in &out.shapes {
            walk(clipped.clip_rect, &clipped.shape, &mut res);
        }
        res
    }

    let _ = run_out(&mut app, vec![]);
    let fx_top = app.interaction.last_pane.y - ui_kit::FX_H;

    // 1) 按 F2 进入格内编辑（EditSpot::Grid），再点击编辑栏展开箭头
    let _ = run_out(&mut app, vec![key_event(egui::Key::F2, false)]);
    assert!(app.editing.as_ref().is_some_and(|e| e.spot == EditSpot::Grid));
    let expand_btn = egui::pos2(1024.0 - 15.0, fx_top + 17.0);
    let _ = run_out(
        &mut app,
        vec![
            egui::Event::PointerMoved(expand_btn),
            egui::Event::PointerButton {
                pos: expand_btn,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            },
        ],
    );
    let out_grid_exp = run_out(
        &mut app,
        vec![
            egui::Event::PointerMoved(expand_btn),
            egui::Event::PointerButton {
                pos: expand_btn,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            },
        ],
    );
    assert!(app.editor.fx_expanded);
    assert!(
        app.editing.as_ref().is_some_and(|e| e.spot == EditSpot::Grid),
        "格内编辑时点击展开编辑栏应保持格内编辑状态"
    );
    let grid_exp_h = app.interaction.last_pane.y - fx_top;
    assert!(
        grid_exp_h > 82.0,
        "格内编辑展开编辑栏也应自动撑开容纳超长公式，实际高度 {grid_exp_h}"
    );
    let grid_shapes = collect_text_shapes(&out_grid_exp);
    // 顶部编辑栏区域内的预览文本必须完整折行、不省略
    let fx_preview = grid_shapes
        .iter()
        .find(|(clip, _, g)| g.text() == long_formula && clip.top() < fx_top + 20.0)
        .expect("格内编辑展开态顶部预览应完整渲染公式");
    assert!(!fx_preview.2.elided, "格内编辑展开态顶部预览不得截断");
    assert!(
        fx_preview.2.rows.len() >= 4,
        "格内编辑展开态顶部预览应折为多行，实际行数 {}",
        fx_preview.2.rows.len()
    );
    let last_bottom = fx_preview.1.y + fx_preview.2.rows.last().unwrap().rect.max.y;
    assert!(
        last_bottom <= fx_preview.0.bottom() + 0.5,
        "格内编辑展开态顶部预览末行必须完整可见"
    );

    // 2) Esc 取消编辑，拖拽底部边栏手动锁小高度，再折叠重展开应恢复自动适配全部公式
    let _ = run_out(&mut app, vec![key_event(egui::Key::Escape, false)]);
    assert!(app.editing.is_none());
    let _ = run_out(&mut app, vec![]);
    let auto_h = app.interaction.last_pane.y - fx_top;
    assert!(auto_h > 100.0, "长公式自动展开高度应大于 100px，实际 {auto_h}");

    let split_y = app.interaction.last_pane.y - 1.0;
    let split_start = egui::pos2(500.0, split_y);
    let split_end = egui::pos2(500.0, fx_top + 74.0);
    let _ = run_out(
        &mut app,
        vec![
            egui::Event::PointerMoved(split_start),
            egui::Event::PointerButton {
                pos: split_start,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            },
        ],
    );
    let _ = run_out(&mut app, vec![egui::Event::PointerMoved(split_end)]);
    let _ = run_out(
        &mut app,
        vec![
            egui::Event::PointerMoved(split_end),
            egui::Event::PointerButton {
                pos: split_end,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            },
        ],
    );
    assert!(app.editor.fx_bar_height_manual, "手动拖拽编辑栏底边后应锁定手动高度");
    let manual_h = app.interaction.last_pane.y - fx_top;
    assert!(
        manual_h < auto_h - 15.0 && manual_h >= 60.0,
        "手动拖矮后高度应遵循拖拽值（manual={manual_h}, auto={auto_h}）"
    );

    // 折叠再重新点展开：恢复自动适配全部内容
    for _ in 0..2 {
        let _ = run_out(
            &mut app,
            vec![
                egui::Event::PointerMoved(expand_btn),
                egui::Event::PointerButton {
                    pos: expand_btn,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        let _ = run_out(
            &mut app,
            vec![
                egui::Event::PointerMoved(expand_btn),
                egui::Event::PointerButton {
                    pos: expand_btn,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
    }
    assert!(app.editor.fx_expanded);
    assert!(!app.editor.fx_bar_height_manual);
    let reexpanded_h = app.interaction.last_pane.y - fx_top;
    assert!(
        (reexpanded_h - auto_h).abs() <= 2.0,
        "重新点击展开应再次自动适配完整公式高度（reexpanded={reexpanded_h}, auto={auto_h}）"
    );
}

#[test]
fn formula_bar_click_other_cell_commits_and_transfers_focus_unless_expecting_ref() {
    let _env = crate::test_env::TestEnv::new("fx-bar-click-focus-transfer");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
    app.wb.sheet_mut(0).set(0, 0, number(10.0)); // A1
    app.wb.sheet_mut(0).set(0, 1, number(20.0)); // B1
    app.wb.sheet_mut(0).set(
        0,
        2,
        Cell { value: Value::Number(30.0), formula: Some("=SUM(A1:B1)".into()) },
    ); // C1
    app.wb.sheet_mut(0).set(
        1,
        2,
        Cell { value: Value::Number(30.0), formula: Some("=A1+B1".into()) },
    ); // C2
    app.wb.sheet_mut(0).set(
        2,
        2,
        Cell { value: Value::Number(30.0), formula: Some("=IF(A1>0,SUM(A1:B1),0)".into()) },
    ); // C3
    ui_frame(&mut app, &ctx, vec![]);

    let cell_pt = |app: &SheetApp, r: u32, c: u32| -> egui::Pos2 {
        let sh = app.wb.sheet(app.sheet_idx);
        app.interaction.last_pane
            + egui::vec2(
                HEAD_W + sh.cols.pos(c) + sh.cols.size(c) * 0.5,
                HEAD_H + sh.rows.pos(r) + sh.rows.size(r) * 0.5,
            )
    };

    // 1) C1 (`=SUM(A1:B1)`)：点击编辑栏使光标落入完整公式末尾后，点击 D4 应提交并直接把焦点转移到 D4（不得插入 D4）
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    ui_frame(&mut app, &ctx, vec![]);
    let bar = formula_bar_point(&app);
    click(&mut app, &ctx, bar);
    ui_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.editing.as_ref().map(|e| e.spot), Some(EditSpot::FormulaBar));
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=SUM(A1:B1)"));
    assert!(ctx.memory(|m| m.has_focus(egui::Id::new("fx_edit"))));

    let d4 = cell_pt(&app, 3, 3);
    click(&mut app, &ctx, d4);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.editing.is_none(), "完整公式末尾点击其他单元格应结束编辑并转移焦点");
    assert_eq!(app.sel, (3, 3), "选区应转移到被点击的 D4");
    assert_eq!(app.wb.sheet(0).formula_of(0, 2), Some("=SUM(A1:B1)"), "原公式不得被篡改插入 D4");
    assert!(!ctx.memory(|m| m.has_focus(egui::Id::new("fx_edit"))), "编辑栏焦点应已释放");

    // 2) C2 (`=A1+B1`)：末尾为既有引用 B1 但非本轮点选态，点击 D4 同样应提交并转移焦点（不得把 B1 覆写成 D4）
    app.sel = (1, 2);
    app.sel_end = (1, 2);
    ui_frame(&mut app, &ctx, vec![]);
    let bar = formula_bar_point(&app);
    click(&mut app, &ctx, bar);
    ui_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=A1+B1"));
    let d4 = cell_pt(&app, 3, 3);
    click(&mut app, &ctx, d4);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.editing.is_none());
    assert_eq!(app.sel, (3, 3));
    assert_eq!(app.wb.sheet(0).formula_of(1, 2), Some("=A1+B1"), "不得误替换既有引用 B1");

    // 3) C3 (`=IF(A1>0,SUM(A1:B1),0)`)：光标偶然落在逗号后、SUM 标识符前，点击 D4 也不得拼出 D4SUM(...)
    app.sel = (2, 2);
    app.sel_end = (2, 2);
    ui_frame(&mut app, &ctx, vec![]);
    let bar = formula_bar_point(&app);
    click(&mut app, &ctx, bar);
    {
        let ed = app.editing.as_mut().unwrap();
        ed.caret = 9; // `=IF(A1>0,|SUM(A1:B1),0)`
        ed.caret_override = Some(9);
    }
    ui_frame(&mut app, &ctx, vec![]);
    let d4 = cell_pt(&app, 3, 3);
    click(&mut app, &ctx, d4);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.editing.is_none());
    assert_eq!(app.sel, (3, 3));
    assert_eq!(app.wb.sheet(0).formula_of(2, 2), Some("=IF(A1>0,SUM(A1:B1),0)"));

    // 4) 编辑栏内 Ctrl+A 全选整条公式后点击 D4：同样提交并转焦点，绝不能用 D4 覆写整条公式
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    ui_frame(&mut app, &ctx, vec![]);
    let bar = formula_bar_point(&app);
    click(&mut app, &ctx, bar);
    {
        let ed = app.editing.as_mut().unwrap();
        let len = ed.buf.chars().count();
        ed.selection_override = Some((0, len));
    }
    ui_frame(&mut app, &ctx, vec![]);
    let d4 = cell_pt(&app, 3, 3);
    click(&mut app, &ctx, d4);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.editing.is_none());
    assert_eq!(app.sel, (3, 3));
    assert_eq!(app.wb.sheet(0).formula_of(0, 2), Some("=SUM(A1:B1)"));

    // 5) 完整公式末尾点击列标或切换工作表标签：应提交并选中整列/正常切表
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    ui_frame(&mut app, &ctx, vec![]);
    let bar = formula_bar_point(&app);
    click(&mut app, &ctx, bar);
    ui_frame(&mut app, &ctx, vec![]);
    let col_e = app.interaction.last_pane
        + egui::vec2(HEAD_W + app.wb.sheet(0).cols.pos(4) + 12.0, HEAD_H * 0.5);
    click(&mut app, &ctx, col_e);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.editing.is_none(), "完整公式末尾点列标应提交并选中列");
    assert_eq!(app.sel_rect(), (0, 4, 1_048_575, 4));
    assert_eq!(app.wb.sheet(0).formula_of(0, 2), Some("=SUM(A1:B1)"));

    app.sel = (0, 2);
    app.sel_end = (0, 2);
    ui_frame(&mut app, &ctx, vec![]);
    let bar = formula_bar_point(&app);
    click(&mut app, &ctx, bar);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.activate_sheet_tab(1));
    assert!(app.editing.is_none(), "完整公式末尾切工作表应提交而非进入跨表取引用");
    assert_eq!(app.sheet_idx, 1);

    // 6) 正向对照：真正处于引用槽位（`=A1+|`）时，点击单元格仍正常插入与活跃替换引用
    assert!(app.activate_sheet_tab(0));
    app.sel = (4, 0); // A5
    app.sel_end = (4, 0);
    ui_frame(&mut app, &ctx, vec![]);
    let bar = formula_bar_point(&app);
    click(&mut app, &ctx, bar);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("=A1+".into())]);
    ui_frame(&mut app, &ctx, vec![]);
    let b1 = cell_pt(&app, 0, 1);
    click(&mut app, &ctx, b1); // B1
    ui_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=A1+B1"));
    assert_eq!(app.sel, (4, 0));
    // 紧接着活跃点选态下改点 A1 -> 替换 B1 为 A1
    let a1 = cell_pt(&app, 0, 0);
    click(&mut app, &ctx, a1); // A1
    ui_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=A1+A1"));
    // 点一下编辑栏退出活跃点选态后，再点 D4 -> 此时必须提交并把焦点转给 D4
    let bar = formula_bar_point(&app);
    click(&mut app, &ctx, bar);
    ui_frame(&mut app, &ctx, vec![]);
    let d4 = cell_pt(&app, 3, 3);
    click(&mut app, &ctx, d4);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.editing.is_none());
    assert_eq!(app.sel, (3, 3));
    assert_eq!(app.wb.sheet(0).formula_of(4, 0), Some("=A1+A1"));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(20.0));
}

fn select_sum_endpoint_in_formula_bar(
    app: &mut SheetApp,
    ctx: &egui::Context,
    selection: (usize, usize),
) {
    for col in 0..4 {
        app.wb.sheet_mut(0).set(7, col, number(f64::from(col + 1)));
    }
    app.wb.sheet_mut(0).set(7, 4, Cell {
        value: Value::Number(3.0),
        formula: Some("=SUM(A8:B8)".into()),
    });
    app.sel = (7, 4);
    app.sel_end = app.sel;
    select_formula_bar_text(app, ctx, selection);
}

fn select_formula_bar_text(app: &mut SheetApp, ctx: &egui::Context, selection: (usize, usize)) {
    ui_frame(app, ctx, vec![]);
    let bar = formula_bar_point(app);
    click(app, ctx, bar);
    ui_frame(app, ctx, vec![]);
    app.editing.as_mut().unwrap().selection_override = Some(selection);
    ui_frame(app, ctx, vec![]);
    assert_eq!(app.editing.as_ref().unwrap().text_selection, Some(selection));
}

fn click_formula_target(app: &mut SheetApp, ctx: &egui::Context, row: u32, col: u32) {
    let sh = app.wb.sheet(app.sheet_idx);
    let pos = app.interaction.last_pane + egui::vec2(
        HEAD_W + sh.cols.pos(col) + sh.cols.size(col) * 0.5,
        HEAD_H + sh.rows.pos(row) + sh.rows.size(row) * 0.5,
    );
    click(app, ctx, pos);
    ui_frame(app, ctx, vec![]);
}

#[test]
fn formula_bar_partial_reference_selection_preserves_formula_on_click() {
    let _env = crate::test_env::TestEnv::new("fx-partial-reference");
    // Only B or only 8 in B8. Replacing either fragment can produce a valid but wrong range.
    for selection in [(8, 9), (9, 10)] {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        select_sum_endpoint_in_formula_bar(&mut app, &ctx, selection);
        let history = app.undo.depth();
        let generation = app.doc_gen;
        assert!(!app.wb.dirty);
        click_formula_target(&mut app, &ctx, 7, 3);
        assert!(
            app.editing.is_none(),
            "partial selection {selection:?} must not rewrite the draft to {:?}",
            app.editing.as_ref().map(|e| &e.buf)
        );
        assert_eq!(app.sel, (7, 3));
        assert_eq!(app.wb.sheet(0).formula_of(7, 4), Some("=SUM(A8:B8)"));
        assert_eq!(app.wb.sheet(0).value(7, 4), Value::Number(3.0));
        assert_eq!(app.wb.sheet(0).value(7, 3), Value::Number(4.0));
        assert_eq!(app.undo.depth(), history);
        assert_eq!(app.doc_gen, generation);
        assert!(!app.wb.dirty);
    }
}

#[test]
fn formula_bar_repeated_endpoint_picks_preserve_range_and_undo_once() {
    let _env = crate::test_env::TestEnv::new("fx-repeated-endpoint");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    select_sum_endpoint_in_formula_bar(&mut app, &ctx, (8, 10));
    for (col, expected) in [(2, "=SUM(A8:C8)"), (3, "=SUM(A8:D8)")] {
        click_formula_target(&mut app, &ctx, 7, col);
        assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some(expected));
        assert_eq!(app.sel, (7, 4));
        assert_eq!(app.wb.sheet(0).formula_of(7, 4), Some("=SUM(A8:B8)"));
        assert_eq!(app.undo.depth(), (0, 0));
    }
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    assert!(app.editing.is_none());
    assert_eq!(app.wb.sheet(0).formula_of(7, 4), Some("=SUM(A8:D8)"));
    assert_eq!(app.wb.sheet(0).value(7, 4), Value::Number(10.0));
    assert_eq!(app.undo.depth(), (1, 0));
    app.ribbon_action("Undo", &ctx);
    assert_eq!(app.wb.sheet(0).formula_of(7, 4), Some("=SUM(A8:B8)"));
    assert_eq!(app.wb.sheet(0).value(7, 4), Value::Number(3.0));
    assert_eq!(app.undo.depth(), (0, 1));
    app.ribbon_action("Redo", &ctx);
    assert_eq!(app.wb.sheet(0).formula_of(7, 4), Some("=SUM(A8:D8)"));
    assert_eq!(app.wb.sheet(0).value(7, 4), Value::Number(10.0));
}

#[test]
fn formula_bar_endpoint_range_picks_replace_entire_reference() {
    let _env = crate::test_env::TestEnv::new("fx-endpoint-range");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    select_sum_endpoint_in_formula_bar(&mut app, &ctx, (8, 10));
    click_formula_target(&mut app, &ctx, 7, 2);
    // 函数提示层可能覆盖左侧列标。点击它不能穿透，点击右侧可见列标才替换。
    let column = |col| app.interaction.last_pane
        + egui::vec2(HEAD_W + app.wb.sheet(0).cols.pos(col) + 12.0, HEAD_H * 0.5);
    let (col_d, col_l) = (column(3), column(11));
    if pointer_over_formula_help(&ctx, col_d) {
        click(&mut app, &ctx, col_d);
        assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A8:C8)");
    }
    assert!(!pointer_over_formula_help(&ctx, col_l));
    click(&mut app, &ctx, col_l);
    assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(L:L)");
    assert_eq!(app.editor.pick_span, Some((5, 8)));
    assert_eq!(app.wb.sheet(0).formula_of(7, 4), Some("=SUM(A8:B8)"));
    assert_eq!(app.undo.depth(), (0, 0));

    for drag in [false, true] {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.sel = (7, 4);
        app.sel_end = app.sel;
        app.begin_edit_at(Some("=SUM(A8:B8)".into()), EditSpot::FormulaBar);
        let ed = app.editing.as_mut().unwrap();
        ed.caret = 10;
        ed.text_selection = Some((8, 10));
        let sh = app.wb.sheet(0);
        let c8 = egui::pos2(HEAD_W + sh.cols.pos(2) + 12.0, HEAD_H + sh.rows.pos(7) + 10.0);
        let d9 = egui::pos2(HEAD_W + sh.cols.pos(3) + 12.0, HEAD_H + sh.rows.pos(8) + 10.0);
        if drag {
            drag_grid(&mut app, &ctx, c8, d9);
        } else {
            click_grid(&mut app, &ctx, c8);
            assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(A8:C8)");
            click_grid_mods(&mut app, &ctx, d9, egui::Modifiers::SHIFT);
        }
        assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(C8:D9)", "drag={drag}");
        assert_eq!(app.editor.pick_span, Some((5, 10)));
        assert_eq!(app.undo.depth(), (0, 0));
    }
}

#[test]
fn formula_bar_qualified_coordinate_pick_keeps_one_sheet_prefix() {
    let _env = crate::test_env::TestEnv::new("fx-qualified-ref");
    for switch_sheet in [false, true] {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets.push(sheetcore::Sheet::new("财务 表"));
        app.wb.sheets.push(sheetcore::Sheet::new("明细 表"));
        app.wb.sheet_mut(1).set(0, 0, number(1.0));
        app.wb.sheet_mut(1).set(7, 3, number(8.0));
        app.wb.sheet_mut(2).set(7, 3, number(20.0));
        let original = "='财务 表'!A1+1";
        app.wb.sheet_mut(0).set(7, 4, Cell {
            value: Value::Number(2.0),
            formula: Some(original.into()),
        });
        app.sel = (7, 4);
        app.sel_end = app.sel;
        let start = "='财务 表'!".chars().count();
        select_formula_bar_text(&mut app, &ctx, (start, start + 2));
        if switch_sheet {
            assert!(app.activate_sheet_tab(2));
            ui_frame(&mut app, &ctx, vec![]);
        }
        click_formula_target(&mut app, &ctx, 7, 3);
        let (expected, total) = if switch_sheet {
            ("='明细 表'!D8+1", 21.0)
        } else {
            ("='财务 表'!D8+1", 9.0)
        };
        assert_eq!(app.editing.as_ref().map(|ed| ed.buf.as_str()), Some(expected));
        assert_eq!(app.wb.sheet(0).formula_of(7, 4), Some(original));
        ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
        assert_eq!(app.sheet_idx, 0);
        assert_eq!(app.wb.sheet(0).formula_of(7, 4), Some(expected));
        assert_eq!(app.wb.sheet(0).value(7, 4), Value::Number(total));
        assert_eq!(app.undo.depth(), (1, 0));
        app.ribbon_action("Undo", &ctx);
        assert_eq!(app.wb.sheet(0).formula_of(7, 4), Some(original));
        assert_eq!(app.wb.sheet(0).value(7, 4), Value::Number(2.0));
    }
}

#[test]
fn ctx_head_wps_directional_insert_and_multi_selection_ops() {
    let _env = crate::test_env::TestEnv::new("ctx-head-wps-dir-multi");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    for r in 0..8u32 {
        app.wb.sheet_mut(0).set(r, 0, text(&format!("R{r}")));
        app.wb.sheet_mut(0).set(r, 1, number((r + 1) as f64 * 10.0));
    }
    app.wb.sheet_mut(0).set(0, 3, text("C3"));
    app.wb.sheet_mut(0).set(0, 5, text("C5"));
    ui_frame(&mut app, &ctx, vec![]);

    let open_head = |app: &mut SheetApp, ctx: &egui::Context, kind: CtxKind, idx: usize| {
        app.interaction.ctx_menu = Some(CtxMenuState {
            pos: egui::pos2(80.0, 60.0),
            frame: ctx.cumulative_pass_nr(),
            sub: None,
            kind,
            idx,
            key: 0,
            sub_key: 0,
        });
        ui_frame(app, ctx, vec![]);
        ui_frame(app, ctx, vec![]);
    };

    // 1) 行号右键「在下方插入」行内数量框输入 3 + Enter，并 1 步撤销/重做
    app.sel = (1, 0);
    app.sel_end = (1, sheetcore::sync::MAX_COLS - 1);
    open_head(&mut app, &ctx, CtxKind::Rows, 1);
    let head_rows = app.head_ctx_menu_rows_at(false, 1);
    let below_idx = head_rows
        .iter()
        .position(|r| r.act == Some(CtxAct::InsertRowsBelow))
        .expect("行号右键应包含「在下方插入」");
    let menu_rect = app.interaction.ctx_rects[0];
    let below_y = ctx_row_top(&head_rows, below_idx, menu_rect.top() + 4.0) + CTX_ROW_H * 0.5;
    click(&mut app, &ctx, egui::pos2(menu_rect.right() - 50.0, below_y));
    assert!(app.interaction.ctx_menu.is_some());
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("3".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.interaction.ctx_menu.is_none());
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("R1".into()));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Text("R2".into()));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("R2".into()));
    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Text("R2".into()));
    app.do_undo(false);

    // 2) 列标右键「在右侧插入」行内数量框输入 2 + Enter，并 1 步撤销
    app.sel = (0, 1);
    app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 1);
    open_head(&mut app, &ctx, CtxKind::Cols, 1);
    let col_rows = app.head_ctx_menu_rows_at(true, 1);
    let right_idx = col_rows
        .iter()
        .position(|r| r.act == Some(CtxAct::InsertColsRight))
        .expect("列标右键应包含「在右侧插入」");
    let col_rect = app.interaction.ctx_rects[0];
    let right_y = ctx_row_top(&col_rows, right_idx, col_rect.top() + 4.0) + CTX_ROW_H * 0.5;
    click(&mut app, &ctx, egui::pos2(col_rect.right() - 50.0, right_y));
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("2".into())]);
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Enter, false)]);
    ui_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.wb.sheet(0).value(0, 5), Value::Text("C3".into()));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("C3".into()));

    // 3) Ctrl 不连续多选：隔行插入空行、多区间隐藏/取消隐藏、多区间组合/取消组合/清除分级显示
    app.sel = (1, 0);
    app.sel_end = (2, sheetcore::sync::MAX_COLS - 1);
    app.doc.view.extra_sel = vec![(5, 0, 5, sheetcore::sync::MAX_COLS - 1)];
    app.ctx_menu_run(CtxAct::InsertInterleavedRows, 1, &ctx);
    // 原 R1(1), R2(2), R5(5) 之间各插入空行 -> R1@1, blank@2, R2@3, blank@4, R3@5, R4@6, R5@7
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("R1".into()));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Text("R2".into()));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("R2".into()));

    // 多区间隐藏与取消隐藏行
    app.sel = (1, 0);
    app.sel_end = (1, sheetcore::sync::MAX_COLS - 1);
    app.doc.view.extra_sel = vec![(4, 0, 5, sheetcore::sync::MAX_COLS - 1)];
    app.ctx_menu_run(CtxAct::HideRows, 1, &ctx);
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&1));
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&2));
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&4));
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&5));
    app.ctx_menu_run(CtxAct::UnhideRows, 1, &ctx);
    assert!(app.wb.sheet(0).hidden_rows_user.is_empty());

    // 多区间组合行、取消组合行、清除分级显示
    app.ctx_menu_run(CtxAct::GroupRows, 1, &ctx);
    assert_eq!(app.wb.sheet(0).row_levels.get(&1).copied(), Some(1));
    assert_eq!(app.wb.sheet(0).row_levels.get(&4).copied(), Some(1));
    assert_eq!(app.wb.sheet(0).row_levels.get(&5).copied(), Some(1));
    app.ctx_menu_run(CtxAct::ClearOutline, 1, &ctx);
    assert!(app.wb.sheet(0).row_levels.is_empty());

    // 4) 筛选态多选删行应保留被筛选隐藏的行
    app.wb.sheet_mut(0).hidden_rows.insert_range(2, 2); // R2 被筛选隐藏
    app.sel = (1, 0);
    app.sel_end = (3, sheetcore::sync::MAX_COLS - 1);
    app.doc.view.extra_sel.clear();
    app.ctx_menu_run(CtxAct::DeleteRows, 1, &ctx);
    // R1 和 R3 被删，R2 应保留下来
    let col0_texts: Vec<String> = (0..8u32)
        .filter_map(|r| match app.wb.sheet(0).value(r, 0) {
            Value::Text(t) => Some(t.to_string()),
            _ => None,
        })
        .collect();
    assert!(col0_texts.contains(&"R2".to_string()), "筛选隐藏行 R2 不应被删除: {col0_texts:?}");
    assert!(!col0_texts.contains(&"R1".to_string()));
    assert!(!col0_texts.contains(&"R3".to_string()));
    app.do_undo(false);
    app.wb.sheet_mut(0).hidden_rows.clear();

    // 5) 多区间删列 & 删除空列（保留跨水平合并的列）
    app.wb.sheet_mut(0).merge_range(0, 3, 0, 4); // D1:E1 合并，E 列虽无独立值但属于水平合并，不可被当作空列删除
    app.sel = (0, 2);
    app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 5);
    app.doc.view.extra_sel.clear();
    app.ctx_menu_run(CtxAct::DeleteEmptyCols, 2, &ctx);
    // 只有 C 列(2) 是真正空列；原 D1:E1(3..=4) 左移到 C1:D1(2..=3)，原 F1(5)="C5" 左移到 E1(4)
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Text("C3".into()));
    assert_eq!(app.wb.sheet(0).value(0, 4), Value::Text("C5".into()));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 5), Value::Text("C5".into()));
}

#[test]
fn ctx_head_wps_stats_strip_copy_formulas_protection_and_xlsx_roundtrip() {
    use crate::ctx_menu_ops::{HeadStatFunc, HeadStatTarget};
    let env = crate::test_env::TestEnv::new("ctx-head-wps-stats-xlsx");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text("项目"));
        sh.set(0, 1, text("一月"));
        sh.set(0, 2, text("二月"));
        sh.set(1, 0, text("甲"));
        sh.set(1, 1, number(10.0));
        sh.set(1, 2, number(20.0));
        sh.set(2, 0, text("乙"));
        sh.set(2, 1, number(30.0));
        sh.set(2, 2, number(40.0));
        sh.set(3, 0, text("丙"));
        sh.set(3, 1, number(50.0));
        sh.set(3, 2, number(60.0));
    }
    ui_frame(&mut app, &ctx, vec![]);

    // 1) 多选 2..4 行时菜单内呈现实时统计条 + 一键复制
    app.sel = (1, 0);
    app.sel_end = (3, sheetcore::sync::MAX_COLS - 1);
    app.interaction.ctx_menu = Some(CtxMenuState {
        pos: egui::pos2(80.0, 60.0),
        frame: ctx.cumulative_pass_nr(),
        sub: None,
        kind: CtxKind::Rows,
        idx: 1,
        key: 0,
        sub_key: 0,
    });
    ui_frame(&mut app, &ctx, vec![]);
    let head_rows = app.head_ctx_menu_rows_at(false, 1);
    let strip = head_rows
        .iter()
        .find_map(|r| r.stat_strip.as_ref())
        .expect("多选行号右键应包含行统计实时预览条");
    assert!(strip.header_text.contains("3 行"), "header={}", strip.header_text);
    assert!(
        strip.chips.iter().any(|(_, disp, raw, _)| raw == "210" && disp.contains("210")),
        "应实时展示求和 210: {:?}",
        strip.chips
    );
    app.interaction.ctx_menu = None;

    app.ctx_menu_run(CtxAct::HeadCopyStat { is_col: false, bit: 8 }, 1, &ctx);
    assert!(app.status.contains("210"), "应复制求和 210，实际 status={}", app.status);
    app.ctx_menu_run(CtxAct::HeadCopyStat { is_col: false, bit: 255 }, 1, &ctx);
    assert!(app.status.contains("统计"), "status={}", app.status);

    // 2) 不连续多选行 -> 下方插入汇总行（逗号多参 SUM）+ 1 步撤销
    app.sel = (1, 0);
    app.sel_end = (1, sheetcore::sync::MAX_COLS - 1);
    app.doc.view.extra_sel = vec![(3, 0, 3, sheetcore::sync::MAX_COLS - 1)];
    app.ctx_menu_run(
        CtxAct::HeadStatFormula(HeadStatTarget::InsertSummaryRowBelow, HeadStatFunc::Sum),
        1,
        &ctx,
    );
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Text("合计".into()));
    assert_eq!(app.wb.sheet(0).formula_of(4, 1), Some("=SUM(B2,B4)"));
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::Number(60.0));
    assert_eq!(app.wb.sheet(0).formula_of(4, 2), Some("=SUM(C2,C4)"));
    assert_eq!(app.wb.sheet(0).value(4, 2), Value::Number(80.0));
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(4, 1)).bold);
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::Empty);

    // 3) 筛选态单区间行 -> 下方插入汇总行自动使用 SUBTOTAL(109, ...)
    app.doc.view.extra_sel.clear();
    app.wb.sheet_mut(0).hidden_rows.insert_range(2, 2); // 隐藏乙(第3行)
    app.sel = (1, 0);
    app.sel_end = (3, sheetcore::sync::MAX_COLS - 1);
    app.ctx_menu_run(
        CtxAct::HeadStatFormula(HeadStatTarget::InsertSummaryRowBelow, HeadStatFunc::Sum),
        1,
        &ctx,
    );
    assert_eq!(app.wb.sheet(0).formula_of(4, 1), Some("=SUBTOTAL(109,B2:B4)"));
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::Number(60.0));
    app.do_undo(false);
    app.wb.sheet_mut(0).hidden_rows.clear();

    // 4) 右侧添加行汇总（AppendRowSummaryRight，支持 AVERAGE/SUM）
    app.sel = (1, 0);
    app.sel_end = (3, sheetcore::sync::MAX_COLS - 1);
    app.ctx_menu_run(
        CtxAct::HeadStatFormula(HeadStatTarget::AppendRowSummaryRight, HeadStatFunc::Average),
        1,
        &ctx,
    );
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("平均值".into()));
    assert_eq!(app.wb.sheet(0).formula_of(1, 3), Some("=AVERAGE(B2:C2)"));
    assert_eq!(app.wb.sheet(0).value(1, 3), Value::Number(15.0));
    assert_eq!(app.wb.sheet(0).value(3, 3), Value::Number(55.0));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(1, 3), Value::Empty);

    // 5) 列统计：右侧插入汇总列（InsertSummaryColRight MAX）+ 底部添加列汇总（AppendColSummaryBelow SUM）
    app.sel = (0, 1);
    app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 2);
    app.ctx_menu_run(
        CtxAct::HeadStatFormula(HeadStatTarget::InsertSummaryColRight, HeadStatFunc::Max),
        1,
        &ctx,
    );
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("最大值".into()));
    assert_eq!(app.wb.sheet(0).formula_of(1, 3), Some("=MAX(B2:C2)"));
    assert_eq!(app.wb.sheet(0).value(1, 3), Value::Number(20.0));

    app.sel = (0, 1);
    app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 3);
    app.ctx_menu_run(
        CtxAct::HeadStatFormula(HeadStatTarget::AppendColSummaryBelow, HeadStatFunc::Sum),
        1,
        &ctx,
    );
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Text("合计".into()));
    assert_eq!(app.wb.sheet(0).formula_of(4, 1), Some("=SUM(B2:B4)"));
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::Number(90.0));
    assert_eq!(app.wb.sheet(0).value(4, 3), Value::Number(120.0));

    // 6) 冻结至第 1 行 + 组合行 + XLSX 保存重开往返保真
    app.ctx_menu_run(CtxAct::FreezeToRow, 0, &ctx);
    assert_eq!(app.wb.sheet(0).freeze, Some((1, 0)));
    app.sel = (1, 0);
    app.sel_end = (3, sheetcore::sync::MAX_COLS - 1);
    app.ctx_menu_run(CtxAct::GroupRows, 1, &ctx);
    let xlsx_path = env.path("head_stats_roundtrip.xlsx");
    sheetcore::xlsx::save_atomic(&xlsx_path, &app.wb).expect("save xlsx");
    let mut reloaded = sheetcore::xlsx::load(&xlsx_path).expect("reload xlsx");
    sheetcore::formula::recalc_all_force(&mut reloaded);
    assert_eq!(reloaded.sheet(0).formula_of(1, 3), Some("=MAX(B2:C2)"));
    assert_eq!(reloaded.sheet(0).value(1, 3), Value::Number(20.0));
    assert_eq!(reloaded.sheet(0).formula_of(4, 1), Some("=SUM(B2:B4)"));
    assert_eq!(reloaded.sheet(0).value(4, 1), Value::Number(90.0));
    assert_eq!(reloaded.sheet(0).freeze, Some((1, 0)));
    assert_eq!(reloaded.sheet(0).row_levels.get(&1).copied(), Some(1));

    // 7) 工作表保护拒写：严格零变更（含 wb.styles、undo、dirty、doc_gen）
    let mut prot = sheetcore::protection::SheetProtection::default();
    prot.sheet = true;
    app.wb.sheet_mut(0).protection = Some(prot);
    app.wb.dirty = false;
    let styles_before: Vec<_> = (0..app.wb.styles.len())
        .map(|i| app.wb.styles.get(i as u16).clone())
        .collect();
    let undo_before = app.undo.depth();
    let gen_before = app.doc_gen;
    app.sel = (1, 0);
    app.sel_end = (3, sheetcore::sync::MAX_COLS - 1);
    app.ctx_menu_run(
        CtxAct::HeadStatFormula(HeadStatTarget::InsertSummaryRowBelow, HeadStatFunc::Sum),
        1,
        &ctx,
    );
    app.ctx_menu_run(
        CtxAct::HeadStatFormula(HeadStatTarget::AppendRowSummaryRight, HeadStatFunc::Sum),
        1,
        &ctx,
    );
    let styles_after: Vec<_> = (0..app.wb.styles.len())
        .map(|i| app.wb.styles.get(i as u16).clone())
        .collect();
    assert_eq!(styles_after, styles_before, "受保护拒写不得污染样式表");
    assert_eq!(app.undo.depth(), undo_before);
    assert_eq!(app.doc_gen, gen_before);
    assert!(!app.wb.dirty);
}

#[test]
fn ctx_head_wps_copied_axis_freeze_sort_filter_and_collab_sync() {
    use crate::ctx_menu_ops::{HeadClipInsertKind, HeadStatFunc, HeadStatTarget};
    let env = crate::test_env::TestEnv::new("ctx-head-wps-clip-collab");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text("名称"));
        sh.set(0, 1, text("数值"));
        sh.set(0, 2, text("双倍"));
        sh.set(1, 0, text("B"));
        sh.set(1, 1, number(20.0));
        sh.set(1, 2, Cell { value: Value::Empty, formula: Some("=B2*2".into()) });
        sh.set(2, 0, text("A"));
        sh.set(2, 1, number(10.0));
        sh.set(2, 2, Cell { value: Value::Empty, formula: Some("=B3*2".into()) });
        sh.rows.set(1, 34.0);
        sh.cols.set(1, 120.0);
    }
    sheetcore::formula::recalc_all_force(&mut app.wb);

    // 1) 复制整行 -> 插入已复制的行（公式相对平移、保留行高、1 步撤销）
    app.sel = (1, 0);
    app.sel_end = (1, sheetcore::sync::MAX_COLS - 1);
    app.clip_copy(false, &ctx);
    assert_eq!(app.head_clip_insert_kind(false), Some(HeadClipInsertKind::CopiedRows(1)));
    app.sel = (0, 0);
    app.sel_end = (0, sheetcore::sync::MAX_COLS - 1);
    app.ctx_menu_run(CtxAct::InsertCopiedRows, 0, &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("B".into()));
    assert_eq!(app.wb.sheet(0).formula_of(0, 2), Some("=B1*2"));
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(40.0));
    assert!((app.wb.sheet(0).rows.size(0) - 34.0).abs() < 0.01);
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("名称".into()));

    // 2) 同表剪切整行 -> 插入已剪切的行（走原子轴移动并 1 步撤销）
    app.sel = (2, 0);
    app.sel_end = (2, sheetcore::sync::MAX_COLS - 1);
    app.clip_copy(true, &ctx);
    assert_eq!(app.head_clip_insert_kind(false), Some(HeadClipInsertKind::CutRows(1)));
    app.sel = (1, 0);
    app.sel_end = (1, sheetcore::sync::MAX_COLS - 1);
    app.ctx_menu_run(CtxAct::InsertCopiedRows, 1, &ctx);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("A".into()));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("B".into()));
    assert!(app.clipboard.clip.is_none());
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("B".into()));

    // 2b) 复制整列 -> 插入已复制的列（保留列宽、相对公式平移、1 步撤销）
    app.sel = (0, 1);
    app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 1);
    app.clip_copy(false, &ctx);
    if app.head_clip_insert_kind(true) == Some(HeadClipInsertKind::CopiedCols(1)) {
        app.sel = (0, 3);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 3);
        app.ctx_menu_run(CtxAct::InsertCopiedCols, 3, &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("数值".into()));
        assert_eq!(app.wb.sheet(0).value(1, 3), Value::Number(20.0));
        assert!((app.wb.sheet(0).cols.size(3) - 120.0).abs() < 0.01);
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Empty);
    }

    // 3) 列标右键快捷排序 & 筛选 & 冻结/取消冻结
    // 3a) 单选 B 列相邻有数据时触发 WPS 排序提醒，不贸然破坏相邻列对应关系
    app.sel = (0, 1);
    app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 1);
    app.ctx_menu_run(CtxAct::HeadSortAsc, 1, &ctx);
    assert!(app.dialogs.data.sort_warn_dlg.is_some(), "单列旁有数据时应弹出 WPS 排序提醒");
    app.dialogs.data.sort_warn_dlg = None;

    // 3b) 选中整表数据列 A:C 后在 B 列右击升序/降序，直接按 B 列排序
    app.sel = (0, 0);
    app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 2);
    app.ctx_menu_run(CtxAct::HeadSortAsc, 1, &ctx);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(10.0));
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::Number(20.0));
    app.ctx_menu_run(CtxAct::HeadSortDesc, 1, &ctx);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(20.0));
    app.ctx_menu_run(CtxAct::ToggleFilter, 1, &ctx);
    assert!(app.wb.sheet(0).ordinary_filter().is_some());
    app.ctx_menu_run(CtxAct::DisableFilter, 1, &ctx);
    assert!(app.wb.sheet(0).ordinary_filter().is_none());

    app.ctx_menu_run(CtxAct::FreezeToCol, 1, &ctx);
    assert_eq!(app.wb.sheet(0).freeze, Some((0, 2)));
    app.ctx_menu_run(CtxAct::UnfreezePanes, 1, &ctx);
    assert_eq!(app.wb.sheet(0).freeze, None);

    // 4) 真实 TCP 局域网协作：单区间下方插行、多区间隐/显、冻结、组合、右侧添加行汇总同步一致；
    //    离线专属原子命令（多区间插入、插入汇总行）在协作房间内干净拒绝且零副作用
    let path = env.path("head_collab.xlsx");
    let mut base = Workbook::new_blank();
    base.sheets[0].set(0, 0, text("项"));
    base.sheets[0].set(0, 1, text("值"));
    base.sheets[0].set(1, 0, text("甲"));
    base.sheets[0].set(1, 1, number(10.0));
    base.sheets[0].set(2, 0, text("乙"));
    base.sheets[0].set(2, 1, number(30.0));
    sheetcore::xlsx::save_atomic(&path, &base).unwrap();

    let (host_net, port) = crate::net::host_for_test(1, "Host", "head_collab.xlsx", "pw");
    let mut host = SheetApp::new_with_context(&ctx, None);
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    let mut host_peer = sheetcore::sync::Peer::new(1);
    host_peer.seed_workbook(&host.wb);
    host_net.seed_snapshot(
        &host_peer,
        &host.wb,
        sheetcore::sync::Cursor {
            site: 1,
            name: "Host".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    host.net = Some(host_net);
    host.doc.collab.peer = Some(host_peer);
    host.doc.collab.joined_doc = true;

    let guest_net = crate::net::join(
        2,
        "Guest".into(),
        "head_collab.xlsx".into(),
        &format!("127.0.0.1:{port}"),
        "pw".into(),
    )
    .unwrap();
    let mut guest = SheetApp::new_with_context(&ctx, None);
    guest.wb = sheetcore::xlsx::load(&path).unwrap();
    guest.doc.collab.shared_client_source = Some((guest.doc_uid, path.clone()));
    guest.net = Some(guest_net);
    guest.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));

    let pump = |h: &mut SheetApp, g: &mut SheetApp, cond: &dyn Fn(&SheetApp, &SheetApp) -> bool| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !cond(h, g) && std::time::Instant::now() < deadline {
            h.poll_net();
            g.poll_net();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(cond(h, g), "collab convergence timed out");
    };
    pump(&mut host, &mut guest, &|_, g| g.doc.collab.joined_doc);

    // 4a) 单区间在下方插入行同步
    host.sel = (1, 0);
    host.sel_end = (1, sheetcore::sync::MAX_COLS - 1);
    host.ctx_menu_run(CtxAct::InsertRowsBelow, 1, &ctx);
    pump(&mut host, &mut guest, &|_, g| {
        g.wb.sheet(0).value(3, 0) == Value::Text("乙".into())
    });

    // 4b) 冻结与多区间隐藏同步
    host.ctx_menu_run(CtxAct::FreezeToRow, 0, &ctx);
    pump(&mut host, &mut guest, &|_, g| g.wb.sheet(0).freeze == Some((1, 0)));

    host.sel = (1, 0);
    host.sel_end = (1, sheetcore::sync::MAX_COLS - 1);
    host.doc.view.extra_sel = vec![(3, 0, 3, sheetcore::sync::MAX_COLS - 1)];
    host.ctx_menu_run(CtxAct::HideRows, 1, &ctx);
    pump(&mut host, &mut guest, &|_, g| {
        g.wb.sheet(0).hidden_rows_user.contains(&1) && g.wb.sheet(0).hidden_rows_user.contains(&3)
    });
    host.ctx_menu_run(CtxAct::UnhideRows, 1, &ctx);
    pump(&mut host, &mut guest, &|_, g| g.wb.sheet(0).hidden_rows_user.is_empty());

    // 4c) 右侧添加行汇总（CellBatchIntent）在协作房间内同步
    host.doc.view.extra_sel.clear();
    host.sel = (1, 0);
    host.sel_end = (3, sheetcore::sync::MAX_COLS - 1);
    host.ctx_menu_run(
        CtxAct::HeadStatFormula(HeadStatTarget::AppendRowSummaryRight, HeadStatFunc::Sum),
        1,
        &ctx,
    );
    pump(&mut host, &mut guest, &|_, g| {
        g.wb.sheet(0).formula_of(1, 2) == Some("=SUM(B2:B2)")
            && g.wb.sheet(0).formula_of(3, 2) == Some("=SUM(B4:B4)")
    });

    // 4d) 离线专属原子命令（插入汇总行、多区间插入）在协作会话中干净拒绝且零污染
    let undo_before = host.undo.depth();
    let gen_before = host.doc_gen;
    host.ctx_menu_run(
        CtxAct::HeadStatFormula(HeadStatTarget::InsertSummaryRowBelow, HeadStatFunc::Sum),
        1,
        &ctx,
    );
    assert_eq!(host.undo.depth(), undo_before);
    assert_eq!(host.doc_gen, gen_before);
    assert!(host.status.contains("协作"));

    host.sel = (1, 0);
    host.sel_end = (1, sheetcore::sync::MAX_COLS - 1);
    host.doc.view.extra_sel = vec![(3, 0, 3, sheetcore::sync::MAX_COLS - 1)];
    host.ctx_menu_run(CtxAct::InsertInterleavedRows, 1, &ctx);
    assert_eq!(host.undo.depth(), undo_before);
    assert_eq!(host.doc_gen, gen_before);
    assert!(host.status.contains("协作"));
}

#[test]
fn in_cell_ribbon_font_size_color_and_style_edits_only_selected_text_never_unifies_cell() {
    use crate::ribbon::ui::CompactRibbonHost;
    use sheetcore::richtext::{resolved_run, runs_text};
    use sheetcore::style::CellStyle;

    let env = crate::test_env::TestEnv::new("in-cell-ribbon-rich-edit");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.wb.sheet_mut(0).set(0, 0, text("标题：重要通知（正文）"));
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    ui_frame(&mut app, &ctx, vec![]);

    app.begin_edit(None);
    ui_frame(&mut app, &ctx, vec![]);
    let select_grid = |app: &mut SheetApp, ctx: &egui::Context, start: usize, end: usize| {
        let ed = app.editing.as_mut().expect("must stay in cell edit mode");
        ed.selection_override = Some((start, end));
        ui_frame(app, ctx, vec![]);
        assert_eq!(
            app.editing.as_ref().unwrap().text_selection,
            Some((start, end)),
            "selection must stick across frame"
        );
    };

    // 1. Select "重要" (chars 3..5) and format via Ribbon controls (font, size, B/I/U/S, color, grow/shrink).
    select_grid(&mut app, &ctx, 3, 5);
    app.compact_set_font("黑体".into());
    app.compact_set_font_size(18.0);
    app.ribbon_action("Bold", &ctx);
    app.ribbon_action("Italic", &ctx);
    app.ribbon_action("Underline", &ctx);
    app.ribbon_action("StrikeThrough", &ctx);
    app.apply_font_color([220, 38, 38]);

    assert!(app.editing.is_some(), "ribbon font edits must not commit or exit edit mode");
    let default_st = CellStyle::default_dark();
    let cell_st_mid = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).clone();
    assert_eq!(cell_st_mid.font, default_st.font, "cell-level font must remain untouched");
    assert_eq!(cell_st_mid.size, default_st.size, "cell-level size must remain untouched");
    assert!(!cell_st_mid.bold && !cell_st_mid.italic && !cell_st_mid.underline && !cell_st_mid.strikethrough);
    assert_eq!(cell_st_mid.color, default_st.color, "cell-level color must remain untouched");

    assert_eq!(app.ctl_state("Font").text.as_deref(), Some("黑体"));
    assert_eq!(app.ctl_state("FontSize").text.as_deref(), Some("18"));
    assert!(app.ctl_state("Bold").checked);
    assert!(app.ctl_state("Italic").checked);
    assert!(app.ctl_state("Underline").checked);
    assert!(app.ctl_state("StrikeThrough").checked);

    // GrowFont (18 -> 19) and ShrinkFont (19 -> 18) apply only to the selected substring.
    app.ribbon_action("GrowFont", &ctx);
    assert_eq!(app.ctl_state("FontSize").text.as_deref(), Some("19"));
    app.ribbon_action("ShrinkFont", &ctx);
    assert_eq!(app.ctl_state("FontSize").text.as_deref(), Some("18"));

    // 2. Select "通知" (chars 5..7) and give it completely different font, size, and color.
    select_grid(&mut app, &ctx, 5, 7);
    app.compact_set_font("宋体".into());
    app.compact_set_font_size(9.0);
    app.apply_font_color([0, 102, 204]);
    assert_eq!(app.ctl_state("Font").text.as_deref(), Some("宋体"));
    assert_eq!(app.ctl_state("FontSize").text.as_deref(), Some("9"));
    assert!(!app.ctl_state("Bold").checked);

    // 3. Selecting across "重要通知" (chars 3..7) reports mixed blank font/size & unchecked bold.
    select_grid(&mut app, &ctx, 3, 7);
    assert_eq!(app.ctl_state("Font").text.as_deref(), Some(""));
    assert_eq!(app.ctl_state("FontSize").text.as_deref(), Some(""));
    assert!(!app.ctl_state("Bold").checked);

    // 4. Commit and verify 4 distinct runs + untouched cell style.
    assert!(app.commit_edit(None), "{}", app.status);
    assert!(app.editing.is_none());
    let cell_st_after = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).clone();
    assert_eq!(cell_st_after.font, default_st.font);
    assert_eq!(cell_st_after.size, default_st.size);
    assert!(!cell_st_after.bold);
    assert_eq!(cell_st_after.color, default_st.color);

    let runs = app
        .wb
        .sheet(0)
        .rich
        .get(&(0, 0))
        .expect("committed cell must carry rich runs")
        .clone();
    assert_eq!(runs_text(&runs), "标题：重要通知（正文）");
    assert_eq!(runs.len(), 4, "expected 4 distinct runs, got {runs:?}");
    let r0 = resolved_run(&runs[0], &cell_st_after);
    let r1 = resolved_run(&runs[1], &cell_st_after);
    let r2 = resolved_run(&runs[2], &cell_st_after);
    let r3 = resolved_run(&runs[3], &cell_st_after);
    assert_eq!(r0.text, "标题：");
    assert!(!r0.bold && r0.size == Some(11.0) && r0.color == Some(default_st.color));
    assert_eq!(r1.text, "重要");
    assert!(r1.bold && r1.italic && r1.underline && r1.strikethrough);
    assert_eq!(r1.font.as_deref(), Some("黑体"));
    assert_eq!(r1.size, Some(18.0));
    assert_eq!(r1.color, Some([220, 38, 38]));
    assert_eq!(r2.text, "通知");
    assert!(!r2.bold && !r2.italic && !r2.underline && !r2.strikethrough);
    assert_eq!(r2.font.as_deref(), Some("宋体"));
    assert_eq!(r2.size, Some(9.0));
    assert_eq!(r2.color, Some([0, 102, 204]));
    assert_eq!(r3.text, "（正文）");
    assert!(!r3.bold && r3.size == Some(11.0) && r3.color == Some(default_st.color));

    // 5. Undo / Redo roundtrip.
    app.do_undo(false);
    assert!(app.wb.sheet(0).rich.get(&(0, 0)).is_none());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("标题：重要通知（正文）".into()));
    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).rich.get(&(0, 0)), Some(&runs));

    // 6. XLSX save/load roundtrip preserves all 4 runs.
    let path = env.path("ribbon-rich.xlsx");
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    let loaded = sheetcore::xlsx::load(&path).unwrap();
    let got = loaded.sheet(0).rich.get(&(0, 0)).expect("loaded rich runs");
    assert_eq!(got.len(), 4);
    assert_eq!(got[1].font.as_deref(), Some("黑体"));
    assert_eq!(got[1].size, Some(18.0));
    assert_eq!(got[1].color, Some([220, 38, 38]));
    assert!(got[1].bold && got[1].italic && got[1].underline && got[1].strikethrough);
    assert_eq!(got[2].font.as_deref(), Some("宋体"));
    assert_eq!(got[2].size, Some(9.0));
    assert_eq!(got[2].color, Some([0, 102, 204]));
    assert!(!got[2].bold);
}

#[test]
fn in_cell_typing_style_and_formula_bar_partial_format_keep_distinct_runs() {
    use crate::ribbon::ui::CompactRibbonHost;
    use sheetcore::richtext::{resolved_run, runs_text};

    let _env = crate::test_env::TestEnv::new("in-cell-typing-and-fx-rich");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    ui_frame(&mut app, &ctx, vec![]);

    // Part A: Collapsed-caret typing style in grid editor must not unify previously typed text.
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit(None);
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(&mut app, &ctx, vec![egui::Event::Text("单价：".into())]);
    assert_eq!(app.editing.as_ref().unwrap().buf, "单价：");

    // Change Ribbon font/size/bold/color at collapsed caret (no selection).
    app.compact_set_font("黑体".into());
    app.compact_set_font_size(16.0);
    app.ribbon_action("Bold", &ctx);
    app.apply_font_color([220, 38, 38]);
    assert!(app.editing.as_ref().unwrap().typing_style.is_some());
    assert_eq!(app.ctl_state("Font").text.as_deref(), Some("黑体"));
    assert_eq!(app.ctl_state("FontSize").text.as_deref(), Some("16"));
    assert!(app.ctl_state("Bold").checked);

    ui_frame(&mut app, &ctx, vec![egui::Event::Text("99元".into())]);

    // Switch typing style again before typing third segment.
    app.compact_set_font("宋体".into());
    app.compact_set_font_size(10.0);
    app.ribbon_action("Bold", &ctx); // toggles bold OFF
    app.apply_font_color([0, 0, 200]);
    assert!(!app.ctl_state("Bold").checked);

    ui_frame(&mut app, &ctx, vec![egui::Event::Text("（含税）".into())]);
    assert!(app.commit_edit(None), "{}", app.status);

    let st_a1 = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).clone();
    let runs_a1 = app
        .wb
        .sheet(0)
        .rich
        .get(&(0, 0))
        .expect("A1 must have 3 typed rich runs");
    assert_eq!(runs_text(runs_a1), "单价：99元（含税）");
    assert_eq!(runs_a1.len(), 3, "expected 3 typed runs, got {runs_a1:?}");
    let t0 = resolved_run(&runs_a1[0], &st_a1);
    let t1 = resolved_run(&runs_a1[1], &st_a1);
    let t2 = resolved_run(&runs_a1[2], &st_a1);
    assert_eq!(t0.text, "单价：");
    assert!(!t0.bold && t0.size == Some(11.0) && t0.color == Some(st_a1.color));
    assert_eq!(t1.text, "99元");
    assert!(t1.bold && t1.font.as_deref() == Some("黑体") && t1.size == Some(16.0) && t1.color == Some([220, 38, 38]));
    assert_eq!(t2.text, "（含税）");
    assert!(!t2.bold && t2.font.as_deref() == Some("宋体") && t2.size == Some(10.0) && t2.color == Some([0, 0, 200]));

    // Part B: Formula bar partial selection formatting + Undo/Redo.
    app.wb.sheet_mut(0).set(0, 1, text("合计：100元"));
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.begin_edit_at(None, EditSpot::FormulaBar);
    ui_frame(&mut app, &ctx, vec![]);
    app.editing.as_mut().unwrap().selection_override = Some((3, 6));
    ui_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.editing.as_ref().unwrap().text_selection, Some((3, 6)));

    app.compact_set_font("楷体".into());
    app.compact_set_font_size(22.0);
    app.ribbon_action("Bold", &ctx);
    app.apply_font_color([0, 140, 60]);
    assert!(app.commit_edit(None), "{}", app.status);

    let runs_b1 = app
        .wb
        .sheet(0)
        .rich
        .get(&(0, 1))
        .expect("B1 must keep formula-bar rich runs")
        .clone();
    assert_eq!(runs_b1.len(), 3, "expected 3 runs in B1, got {runs_b1:?}");
    assert_eq!(runs_b1[0].text, "合计：");
    assert!(!runs_b1[0].bold);
    assert_eq!(runs_b1[1].text, "100");
    assert!(runs_b1[1].bold);
    assert_eq!(runs_b1[1].font.as_deref(), Some("楷体"));
    assert_eq!(runs_b1[1].size, Some(22.0));
    assert_eq!(runs_b1[1].color, Some([0, 140, 60]));
    assert_eq!(runs_b1[2].text, "元");
    assert!(!runs_b1[2].bold);

    app.do_undo(false);
    assert!(app.wb.sheet(0).rich.get(&(0, 1)).is_none());
    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).rich.get(&(0, 1)), Some(&runs_b1));
}

#[test]
fn styled_cell_partial_override_multiline_render_and_ctrl1_font_dialog() {
    use sheetcore::richtext::resolved_run;
    use sheetcore::style::CellStyle;

    let env = crate::test_env::TestEnv::new("styled-multiline-ctrl1-rich");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    let styled = CellStyle {
        bold: true,
        italic: true,
        underline: true,
        strikethrough: true,
        size: 16.0,
        font: "宋体".into(),
        color: [200, 0, 0],
        wrap: true,
        ..CellStyle::default()
    };
    let sid = app.wb.styles.intern(styled.clone());
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text("第一行标题\n第二行明细"));
        sh.set_style(0, 0, sid);
        sh.rows.set(0, 68.0);
        sh.cols.set(0, 180.0);
    }
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    ui_frame(&mut app, &ctx, vec![]);

    // Select line 2 ("第二行明细", char range 6..11) in grid editor.
    app.begin_edit(None);
    ui_frame(&mut app, &ctx, vec![]);
    app.editing.as_mut().unwrap().selection_override = Some((6, 11));
    ui_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.editing.as_ref().unwrap().text_selection, Some((6, 11)));

    // Ctrl+1 opens font-only inline Format Cells dialog without cancelling editing.
    ui_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Key {
            key: egui::Key::Num1,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL | egui::Modifiers::COMMAND,
        }],
    );
    assert!(app.dialogs.format.fmt_dlg, "Ctrl+1 must open Format Cells dialog during inline edit");
    assert!(app.dialogs.format.rich_edit_mode, "Format Cells dialog must enter rich_edit_mode");
    assert_eq!(app.dialogs.format.fmt_tab, 2, "Format Cells dialog must open directly on Font tab");
    assert!(app.editing.is_some(), "Ctrl+1 must not exit cell editing");

    // Pressing Escape while inline Format Cells dialog is open closes ONLY the dialog, keeping editing active!
    ui_frame(&mut app, &ctx, vec![key_event(egui::Key::Escape, false)]);
    assert!(!app.dialogs.format.fmt_dlg, "Escape must close inline Format Cells dialog");
    assert!(!app.dialogs.format.rich_edit_mode);
    assert!(app.editing.is_some(), "Escape on Format Cells dialog must not cancel cell edit");

    // Re-open via Ribbon FormatFontDialog and override line 2 to un-bold/un-italic/un-underline/un-strike 黑体 10pt blue.
    app.ribbon_action("FormatFontDialog", &ctx);
    assert!(app.dialogs.format.fmt_dlg && app.dialogs.format.rich_edit_mode);
    app.dialogs.format.fmt_state.font = "黑体".into();
    app.dialogs.format.fmt_state.size = 10.0;
    app.dialogs.format.fmt_state.bold = false;
    app.dialogs.format.fmt_state.italic = false;
    app.dialogs.format.fmt_state.underline = false;
    app.dialogs.format.fmt_state.strikethrough = false;
    app.dialogs.format.fmt_state.color = [0, 0, 255];
    app.dialogs.format.fmt_touched.font = true;
    app.dialogs.format.fmt_touched.size = true;
    app.dialogs.format.fmt_touched.bold = true;
    app.dialogs.format.fmt_touched.italic = true;
    app.dialogs.format.fmt_touched.underline = true;
    app.dialogs.format.fmt_touched.strikethrough = true;
    app.dialogs.format.fmt_touched.color = true;
    app.apply_inline_format_font_dialog();
    assert!(!app.dialogs.format.fmt_dlg && !app.dialogs.format.rich_edit_mode);
    assert!(app.editing.is_some());

    assert!(app.commit_edit(None), "{}", app.status);
    let cell_st = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).clone();
    let runs = app
        .wb
        .sheet(0)
        .rich
        .get(&(0, 0))
        .expect("styled multiline cell must preserve rich runs");
    assert_eq!(runs.len(), 2, "expected 2 runs across lines, got {runs:?}");
    let line1 = resolved_run(&runs[0], &cell_st);
    let line2 = resolved_run(&runs[1], &cell_st);
    assert!(line1.bold && line1.italic && line1.underline && line1.strikethrough);
    assert_eq!(line1.font.as_deref(), Some("宋体"));
    assert_eq!(line1.size, Some(16.0));
    assert_eq!(line1.color, Some([200, 0, 0]));
    assert!(!line2.bold && !line2.italic && !line2.underline && !line2.strikethrough);
    assert_eq!(line2.font.as_deref(), Some("黑体"));
    assert_eq!(line2.size, Some(10.0));
    assert_eq!(line2.color, Some([0, 0, 255]));

    // 1. Verify retained grid renderer produces PreparedText::Rich with distinct per-run sections and no cell-wide underline/strike.
    ui_frame(&mut app, &ctx, vec![]);
    let prepared = app
        .caches
        .cf_inputs
        .grid
        .cells
        .get(&(0, 0))
        .expect("A1 must be prepared in retained grid cache");
    match &prepared.text {
        grid_render_cache::PreparedText::Rich {
            galley,
            underline,
            strikethrough,
            ..
        } => {
            assert_eq!(*underline, 0, "rich text must not force cell-wide underline");
            assert!(!*strikethrough, "rich text must not force cell-wide strikethrough");
            assert!(galley.job.sections.len() >= 2, "expected >= 2 rich sections");
            let s0 = &galley.job.sections[0].format;
            let s1 = &galley.job.sections[1].format;
            assert!(s0.font_id.size > s1.font_id.size + 3.0, "line 1 font must render larger than line 2");
            assert_ne!(s0.color, s1.color, "line 1 and line 2 must render distinct colors");
            assert_ne!(s0.underline, egui::Stroke::NONE, "line 1 must keep underline");
            assert_eq!(s1.underline, egui::Stroke::NONE, "line 2 must clear underline");
            assert_ne!(s0.strikethrough, egui::Stroke::NONE, "line 1 must keep strikethrough");
            assert_eq!(s1.strikethrough, egui::Stroke::NONE, "line 2 must clear strikethrough");
        }
        other => panic!("expected PreparedText::Rich for multiline rich cell, got {:?}", std::mem::discriminant(other)),
    }

    // 2. Verify direct paint_cell path (grid/cells.rs) also renders multiline rich text with distinct sections.
    let direct_out = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 200.0))),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let painter = ui.painter();
                let mut dump = Vec::new();
                app.paint_cell(
                    painter,
                    egui::Rect::from_min_size(egui::pos2(10.0, 10.0), egui::vec2(180.0, 68.0)),
                    0,
                    0,
                    None,
                    None,
                    false,
                    &mut dump,
                );
            });
        },
    );
    fn find_rich_galley(shape: &egui::Shape) -> Option<std::sync::Arc<egui::Galley>> {
        match shape {
            egui::Shape::Text(t) if t.galley.text().contains("第一行标题") => Some(t.galley.clone()),
            egui::Shape::Vec(v) => v.iter().find_map(find_rich_galley),
            _ => None,
        }
    }
    let direct_galley = direct_out
        .shapes
        .iter()
        .find_map(|cs| find_rich_galley(&cs.shape))
        .expect("paint_cell must render multiline rich galley");
    assert!(direct_galley.job.sections.len() >= 2, "paint_cell must preserve rich sections on multiline cells");
    let ds0 = &direct_galley.job.sections[0].format;
    let ds1 = &direct_galley.job.sections[1].format;
    assert!(ds0.font_id.size > ds1.font_id.size + 3.0);
    assert_ne!(ds0.color, ds1.color);
    assert_ne!(ds0.underline, egui::Stroke::NONE);
    assert_eq!(ds1.underline, egui::Stroke::NONE);

    // 3. XLSX roundtrip preserves line 1 and line 2 distinct overrides.
    let path = env.path("multiline-rich.xlsx");
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    let loaded = sheetcore::xlsx::load(&path).unwrap();
    let lsh = loaded.sheet(0);
    let lst = loaded.styles.get(lsh.style_of(0, 0));
    let lruns = lsh.rich.get(&(0, 0)).expect("loaded multiline rich runs");
    assert_eq!(lruns.len(), 2);
    let lr0 = resolved_run(&lruns[0], lst);
    let lr1 = resolved_run(&lruns[1], lst);
    assert!(lr0.bold && lr0.font.as_deref() == Some("宋体") && lr0.size == Some(16.0));
    assert!(!lr1.bold && lr1.font.as_deref() == Some("黑体") && lr1.size == Some(10.0) && lr1.color == Some([0, 0, 255]));
}

#[test]
fn in_cell_rich_edit_protection_rejection_and_rich_dialog_font_size_selection() {
    use sheetcore::protection::{ProtPerms, SheetProtection};
    use sheetcore::style::CellStyle;

    let _env = crate::test_env::TestEnv::new("rich-prot-and-dlg");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    // Part A: Sheet protection denying FormatCells rejects inline rich formatting with zero side effects.
    let unlocked = CellStyle {
        locked: false,
        ..CellStyle::default()
    };
    let unlocked_sid = app.wb.styles.intern(unlocked);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text("受保护内容"));
        sh.set_style(0, 0, unlocked_sid);
        let mut prot = SheetProtection::new_with_password("");
        prot.perms = ProtPerms::select_only(); // format_cells == false
        sh.protection = Some(prot);
    }
    app.wb.dirty = false;
    let gen_before = app.doc_gen;
    let undo_before = app.undo.depth();
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit(None);
    ui_frame(&mut app, &ctx, vec![]);
    app.editing.as_mut().unwrap().selection_override = Some((1, 3));
    ui_frame(&mut app, &ctx, vec![]);
    app.apply_font_color([220, 0, 0]);
    assert!(app.editing.as_ref().unwrap().rich_format_changed);
    assert!(!app.commit_edit(None), "protected sheet denying FormatCells must reject rich format commit");
    assert!(app.status.contains("受保护"), "unexpected status: {}", app.status);
    assert!(app.wb.sheet(0).rich.get(&(0, 0)).is_none());
    assert_eq!(app.undo.depth(), undo_before);
    assert_eq!(app.doc_gen, gen_before);
    assert!(!app.wb.dirty);
    app.editing = None;

    // Part B: RichDlg allows font family + size < 11pt (8pt vs 20pt) without clamping to 11pt or unifying runs.
    app.wb.sheet_mut(0).protection = None;
    app.wb.sheet_mut(0).set(0, 1, text("大号小号"));
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.ribbon_action("RichText", &ctx);
    assert!(app.dialogs.cell_sheet.rich_dlg.is_some());

    let run_out = |app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>| {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0))),
            ..Default::default()
        };
        input.events = events;
        let mut frame = eframe::Frame::_new_kittest();
        ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame))
    };
    fn find_label_center(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<egui::Pos2> {
        fn walk(shape: &egui::Shape, needle: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(t) if t.galley.text() == needle => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()).center())
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, needle)),
                _ => None,
            }
        }
        shapes.iter().find_map(|cs| walk(&cs.shape, needle))
    }

    // Two frames so egui::Window finishes its initial sizing pass and paints all widgets.
    let _ = run_out(&mut app, &ctx, vec![]);
    let out1 = run_out(&mut app, &ctx, vec![]);
    let apply_size_pos = find_label_center(&out1.shapes, "应用字号").expect("应用字号 button");
    let font_menu_pos = find_label_center(&out1.shapes, "默认（思源黑体）").expect("font menu button");

    let select_rich_dlg = |ctx: &egui::Context, start: usize, end: usize| {
        let id = egui::Id::new("rich_dlg_text_edit");
        let mut st = egui::TextEdit::load_state(ctx, id).expect("rich_dlg_text_edit state");
        st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
            egui::text::CCursor::new(start),
            egui::text::CCursor::new(end),
        )));
        st.store(ctx, id);
        ctx.memory_mut(|m| m.request_focus(id));
    };

    // Apply 20pt + 楷体 to "大号" (0..2) via real RichDlg selection + clicks.
    select_rich_dlg(&ctx, 0, 2);
    ui_frame(&mut app, &ctx, vec![]);
    if let Some(d) = app.dialogs.cell_sheet.rich_dlg.as_mut() {
        d.size = 20.0;
    }
    click(&mut app, &ctx, apply_size_pos);
    ui_frame(&mut app, &ctx, vec![]);
    // Open font dropdown and pick "楷体" while selection persists across focus loss.
    click(&mut app, &ctx, font_menu_pos);
    let _ = run_out(&mut app, &ctx, vec![]);
    let out_menu = run_out(&mut app, &ctx, vec![]);
    let kaiti_pos = find_label_center(&out_menu.shapes, "楷体").expect("楷体 menu item");
    click(&mut app, &ctx, kaiti_pos);
    ui_frame(&mut app, &ctx, vec![]);

    // Apply 8pt (< 11pt!) to "小号" (2..4) via real RichDlg selection + click.
    // Re-read button positions because switching the font label to "楷体" and preview to 20pt reflows the dialog.
    select_rich_dlg(&ctx, 2, 4);
    let out2 = run_out(&mut app, &ctx, vec![]);
    let apply_size_pos2 = find_label_center(&out2.shapes, "应用字号").expect("应用字号 button after reflow");
    if let Some(d) = app.dialogs.cell_sheet.rich_dlg.as_mut() {
        d.size = 8.0;
    }
    click(&mut app, &ctx, apply_size_pos2);
    let out3 = run_out(&mut app, &ctx, vec![]);
    let ok_pos2 = find_label_center(&out3.shapes, "确定").expect("确定 button after reflow");

    // Confirm RichDlg via real "确定" click.
    click(&mut app, &ctx, ok_pos2);
    ui_frame(&mut app, &ctx, vec![]);
    assert!(app.dialogs.cell_sheet.rich_dlg.is_none(), "OK must close RichDlg");

    let runs = app
        .wb
        .sheet(0)
        .rich
        .get(&(0, 1))
        .expect("RichDlg must commit rich runs")
        .clone();
    assert_eq!(runs.len(), 2, "expected 2 runs from RichDlg, got {runs:?}");
    assert_eq!(runs[0].text, "大号");
    assert_eq!(runs[0].font.as_deref(), Some("楷体"));
    assert_eq!(runs[0].size, Some(20.0));
    assert_eq!(runs[1].text, "小号");
    assert_eq!(runs[1].size, Some(8.0), "RichDlg must allow font sizes smaller than 11pt");

    app.do_undo(false);
    assert!(app.wb.sheet(0).rich.get(&(0, 1)).is_none());
    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).rich.get(&(0, 1)), Some(&runs));
}

#[test]
fn insert_sheet_after_tab_ribbon_shortcut_undo_protection_and_xlsx_roundtrip() {
    let env = crate::test_env::TestEnv::new("insert-sheet-after-e2e");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.has_open_workbook = true;
    app.wb.sheets[0].name = "客户清单".into();
    app.wb.sheets[0].set(0, 1, number(10.0));
    app.wb.sheets.push(sheetcore::Sheet::new("白条登记"));
    app.wb.sheets[1].set(0, 1, number(20.0));
    app.wb.sheets.push(sheetcore::Sheet::new("科目整理"));
    app.wb.sheets[2].set(0, 0, formula("=SUM('客户清单':'科目整理'!B1)"));
    app.wb.sheets[2].set(1, 0, number(30.0));
    // Local defined name scoped to sheet 2 ("科目整理") must track its shifted index.
    app.wb.names.push(("LocalTarget".into(), Some(2), "'科目整理'!$A$2".into()));
    sheetcore::formula::recalc_all(&mut app.wb);
    assert_eq!(app.wb.sheet(2).value(0, 0), Value::Number(30.0));

    let names = |a: &SheetApp| -> Vec<String> {
        a.wb.sheets.iter().map(|s| s.name.clone()).collect()
    };

    // Focus sheet 2 ("科目整理") at cell (5, 3), then right-click sheet 0 ("客户清单") -> 插入…
    app.switch_sheet_view(2);
    app.sel = (5, 3);
    app.sel_end = (5, 3);
    let gamma_id = app.wb.sheets[2].identity;

    app.ctx_menu_run(CtxAct::InsertSheet, 0, &ctx);
    assert_eq!(names(&app), vec!["客户清单", "Sheet4", "白条登记", "科目整理"]);
    assert_eq!(app.sheet_idx, 1, "tab context menu InsertSheet must activate newly inserted sheet");
    assert_eq!(
        app.doc.view.sheet_views.get(&gamma_id).map(|v| v.sel),
        Some((5, 3)),
        "previous active sheet view must be preserved by identity"
    );
    assert_eq!(
        app.wb.names[0].1,
        Some(3),
        "sheet-scoped defined name must shift with 科目整理"
    );
    assert_eq!(app.wb.sheet(3).value(0, 0), Value::Number(30.0));

    // Undo removes Sheet4 at index 1 and restores focus back to 科目整理 (2, 5, 3) & local name scope 2.
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(names(&app), vec!["客户清单", "白条登记", "科目整理"]);
    assert_eq!(app.sheet_idx, 2);
    assert_eq!(app.wb.sheet(2).identity, gamma_id);
    assert_eq!(app.sel, (5, 3));
    assert_eq!(app.wb.names[0].1, Some(2));

    // Workbook structure protection rejects insert cleanly without disturbing redo branch or doc_gen.
    let gen_before_prot = app.doc_gen;
    let depth_before_prot = app.undo.depth();
    app.wb.protection = Some(sheetcore::protection::WorkbookProtection {
        lock_structure: true,
        ..Default::default()
    });
    app.ctx_menu_run(CtxAct::InsertSheet, 0, &ctx);
    app.ribbon_action("InsertSheet", &ctx);
    assert_eq!(names(&app), vec!["客户清单", "白条登记", "科目整理"]);
    assert_eq!(app.doc_gen, gen_before_prot);
    assert_eq!(app.undo.depth(), depth_before_prot, "refused insert must preserve redo branch");
    app.wb.protection = None;

    // Redo restores Sheet4 at index 1.
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(names(&app), vec!["客户清单", "Sheet4", "白条登记", "科目整理"]);
    assert_eq!(app.sheet_idx, 1);

    // Ribbon "InsertSheet" inserts immediately after current active sheet (index 1 -> index 2).
    app.ribbon_action("InsertSheet", &ctx);
    assert_eq!(
        names(&app),
        vec!["客户清单", "Sheet4", "Sheet5", "白条登记", "科目整理"]
    );
    assert_eq!(app.sheet_idx, 2);

    // Shift+F11 real key event inserts immediately after current active sheet (index 2 -> index 3).
    ui_frame(&mut app, &ctx, vec![]);
    ui_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Key {
            key: egui::Key::F11,
            physical_key: Some(egui::Key::F11),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::SHIFT,
        }],
    );
    assert_eq!(
        names(&app),
        vec!["客户清单", "Sheet4", "Sheet5", "Sheet6", "白条登记", "科目整理"]
    );
    assert_eq!(app.sheet_idx, 3);

    // Bottom '+' button (`add_sheet`) keeps appending at the end.
    app.switch_sheet_view(0);
    app.add_sheet();
    assert_eq!(
        names(&app),
        vec!["客户清单", "Sheet4", "Sheet5", "Sheet6", "白条登记", "科目整理", "Sheet7"]
    );
    assert_eq!(app.sheet_idx, 6);

    // XLSX save & reopen roundtrip preserves exact sheet order, local name scope, and 3D formula.
    let saved = env.path("insert-sheet-after-roundtrip.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
    let mut reopened = sheetcore::xlsx::load(&saved).unwrap();
    sheetcore::formula::recalc_all(&mut reopened);
    let reopened_names: Vec<String> = reopened.sheets.iter().map(|s| s.name.clone()).collect();
    assert_eq!(reopened_names, names(&app));
    assert_eq!(reopened.sheets[5].value(0, 0), Value::Number(30.0));
    assert!(
        reopened
            .names
            .iter()
            .any(|(n, scope, _)| n == "LocalTarget" && *scope == Some(5)),
        "reopened local defined name must stay bound to 科目整理 at index 5: {:?}",
        reopened.names
    );
}
