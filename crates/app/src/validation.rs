use super::SheetApp;
use eframe::egui;
use sheetcore::{dv, formula, Value, Workbook};
use std::collections::BTreeSet;
use std::sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc};

#[derive(Default)]
struct Circles {
    cells: BTreeSet<(u32, u32)>,
    config_error: Option<String>,
}

pub(super) struct InvalidJob {
    view: (u64, u64, u64),
    generation: u64,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Circles>,
}

impl Drop for InvalidJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::{Cell, Sheet};

    fn text(value: &str) -> Cell {
        Cell { value: Value::Text(value.into()), formula: None }
    }

    fn poll_until_checked(app: &mut SheetApp, ctx: &egui::Context) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            app.refresh_invalid(ctx);
            if app.caches.invalid_job.is_none() && app.caches.invalid_gen == app.caches.validation_gen { break; }
            assert!(std::time::Instant::now() < deadline, "validation worker did not complete");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn circles_discard_stale_sources_and_follow_sheet_switches() {
        let _env = crate::test_env::TestEnv::new("circles-revision");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mut list = Sheet::new("List");
        for row in 0..4_000 { list.set(row, 1, text("unrelated")); }
        list.set(0, 0, Cell { value: Value::Text("old".into()), formula: Some("=\"old\"".into()) });
        app.wb.sheets.push(list);
        app.wb.sheets[0].dv.push(dv::DataValidation {
            ranges: vec![(0, 0, 1_048_575, 0)],
            kind: dv::DvKind::List, f1: "List!$A:$A".into(), ..Default::default()
        });
        app.wb.sheets[0].set(900_000, 0, text("old"));
        app.show_invalid(&ctx);
        assert!(app.caches.invalid_job.is_some());
        // Cached formula results can change with no user edit generation.
        app.wb.sheets[1].set_formula_cache(0, 0, Value::Text("new".into()));
        poll_until_checked(&mut app, &ctx);
        assert!(app.caches.invalid_cells.contains(&(900_000, 0)));
        app.sheet_idx = 1;
        poll_until_checked(&mut app, &ctx);
        assert!(app.caches.invalid_cells.is_empty());
        app.sheet_idx = 0;
        app.refresh_invalid(&ctx);
        app.doc.analysis.circle_invalid = false;
        app.refresh_invalid(&ctx);
        assert!(app.caches.invalid_job.as_ref().is_none_or(|job| job.cancel.load(Ordering::Relaxed)));
        app.wb.sheets[0].set(900_000, 0, text("new"));
        app.show_invalid(&ctx);
        poll_until_checked(&mut app, &ctx);
        assert!(app.caches.invalid_cells.is_empty());
    }

    #[test]
    fn duplicate_circles_include_rows_beyond_fifty_thousand() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        for row in 0..50_002 {
            sh.set(row, 0, Cell { value: Value::Number(row as f64), formula: None });
        }
        sh.set(50_001, 0, text("0001"));
        sh.dv.push(dv::DataValidation {
            ranges: vec![(0, 0, 50_001, 0)], kind: dv::DvKind::Custom,
            f1: "=COUNTIF($A$1:$A$50002,A1)<=1".into(), ..Default::default()
        });
        let start = std::time::Instant::now();
        let circles = find_invalid(&wb, 0, &AtomicBool::new(false)).unwrap();
        assert_eq!(circles.cells, [(1, 0), (50_001, 0)].into_iter().collect());
        eprintln!("50,002 COUNTIF validation cells: {:?}", start.elapsed());
    }

    #[test]
    fn named_relative_list_membership_uses_each_targets_actual_source() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, text("first"));
        wb.sheets[0].set(1, 0, text("second"));
        wb.sheets[0].set(2, 0, text("third"));
        wb.sheets[0].set(0, 2, text("first"));
        wb.sheets[0].set(1, 2, text("first"));
        wb.sheets[0].set(2, 2, text("third"));
        wb.names.push(("Choices".into(), None, "=$A1:$A1".into()));
        wb.sheets[0].dv.push(dv::DataValidation {
            ranges: vec![(0, 2, 2, 2)], kind: dv::DvKind::List, f1: "=Choices".into(),
            ..Default::default()
        });
        let result = find_invalid(&wb, 0, &AtomicBool::new(false)).unwrap();
        assert_eq!(result.cells, [(1, 2)].into_iter().collect());
    }

    #[test]
    fn protected_sheet_keeps_its_rule_when_applying_a_multiselect_draft() {
        let _env = crate::test_env::TestEnv::new("protected-multiselect-draft");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let rect = (0, 0, 0, 0);
        let mut draft = dv::DataValidation {
            kind: dv::DvKind::List, f1: r#""甲,乙""#.into(), ranges: vec![rect],
            ..Default::default()
        };
        app.wb.sheets[0].dv.push(draft.clone());
        app.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection {
            sheet: true, ..Default::default()
        });
        draft.multi_select = true;
        assert!(!app.replace_validation_rule(rect, Some(draft.clone())));
        assert!(!app.wb.sheets[0].dv[0].multi_select);
        assert!(app.status.contains("受保护"));
        let protection = app.wb.sheets[0].protection.as_mut().unwrap();
        protection.sheet = false;
        protection.objects = true;
        assert!(app.replace_validation_rule(rect, Some(draft)));
        assert!(app.wb.sheets[0].dv[0].multi_select);
    }

    #[test]
    fn editing_and_clearing_rules_refresh_circles_dropdown_and_in_flight_save() {
        let env = crate::test_env::TestEnv::new("validation-rule-save");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let rect = (0, 0, 0, 0);
        let rule = |f: &str| dv::DataValidation {
            kind: dv::DvKind::List, f1: f.into(), ..Default::default()
        };
        app.sel = (0, 0);
        app.sel_end = app.sel;
        app.wb.sheets[0].set(0, 0, text("old"));
        app.replace_validation_rule(rect, Some(rule("\"old\"")));
        app.show_invalid(&ctx);
        app.dv_open_for_selection();
        assert_eq!(app.caches.dv_cache, ["old"]);
        let path = env.root().join("rules.xlsx");
        app.tasks.start_save(&mut app.wb, path.clone());
        app.replace_validation_rule(rect, Some(rule("\"new\"")));
        app.refresh_dv_source(0, 0);
        app.refresh_invalid(&ctx);
        assert_eq!(app.caches.dv_cache, ["new"]);
        assert!(app.caches.invalid_cells.contains(&(0, 0)));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(done) = app.tasks.poll_save(&mut app.wb) {
                assert!(done.is_ok());
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(app.wb.dirty && app.wb.sheet(0).dv_dirty);
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).dv[0].f1, "\"old\"");
        app.clear_dv_in_sel();
        app.refresh_dv_source(0, 0);
        app.refresh_invalid(&ctx);
        assert!(app.caches.invalid_cells.is_empty());
        assert!(app.caches.dv_cache.is_empty());
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        assert!(sheetcore::xlsx::load(&path).unwrap().sheet(0).dv.is_empty());
    }

    #[test]
    fn clear_all_clears_dv_with_undo_while_delete_and_clear_formats_preserve_dv() {
        let _env = crate::test_env::TestEnv::new("clear-all-dv");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let bold = app.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        let rule = dv::DataValidation {
            ranges: vec![(0, 0, 2, 0)],
            kind: dv::DvKind::List,
            f1: r#""甲,乙""#.into(),
            ..Default::default()
        };
        app.wb.sheets[0].set(0, 0, text("甲"));
        app.wb.sheets[0].set_style(0, 0, bold);
        app.replace_validation_rule((0, 0, 2, 0), Some(rule.clone()));

        // Delete (Clear Contents) preserves DV
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.clear_values();
        assert!(app.wb.sheet(0).get(0, 0).is_none());
        assert!(dv::find(&app.wb.sheet(0).dv, 0, 0).is_some());

        // Clear Formats preserves DV
        app.clear_formats();
        assert_eq!(app.wb.sheet(0).style_of(0, 0), 0);
        assert!(dv::find(&app.wb.sheet(0).dv, 0, 0).is_some());

        // Clear All removes DV on A1 while keeping A2:A3 intact, and Undo/Redo restores/removes it
        app.clear_all();
        assert!(dv::find(&app.wb.sheet(0).dv, 0, 0).is_none());
        assert!(dv::find(&app.wb.sheet(0).dv, 1, 0).is_some());
        app.do_undo(false);
        assert!(dv::find(&app.wb.sheet(0).dv, 0, 0).is_some());
        app.do_undo(true);
        assert!(dv::find(&app.wb.sheet(0).dv, 0, 0).is_none());

        // Large CoW batch Clear All (whole column A:A) also clears DV and undoes cleanly
        app.sel = (0, 0);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 0);
        app.clear_all();
        assert!(app.wb.sheet(0).dv.is_empty());
        app.do_undo(false);
        assert!(dv::find(&app.wb.sheet(0).dv, 1, 0).is_some());
    }

    #[test]
    fn ctrl_drag_copy_transfers_blank_cell_style_and_dv_with_undo() {
        let _env = crate::test_env::TestEnv::new("ctrl-drag-copy-dv");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let fill = app.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some([255, 242, 204]),
            ..Default::default()
        });
        let rule = dv::DataValidation {
            ranges: vec![(11, 14, 11, 14)],
            kind: dv::DvKind::List,
            f1: r#""普通常规,普通常规1""#.into(),
            ..Default::default()
        };
        app.wb.sheets[0].set_style(11, 14, fill);
        app.replace_validation_rule((11, 14, 11, 14), Some(rule.clone()));

        app.sel = (11, 14);
        app.sel_end = (11, 14);
        app.copy_selection_by(2, 1); // O12 -> P14
        assert_eq!(app.wb.sheet(0).style_of(13, 15), fill);
        assert!(dv::find(&app.wb.sheet(0).dv, 11, 14).is_some_and(|d| d.same_rule(&rule)));
        assert!(dv::find(&app.wb.sheet(0).dv, 13, 15).is_some_and(|d| d.same_rule(&rule)));

        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).style_of(13, 15), 0);
        assert!(dv::find(&app.wb.sheet(0).dv, 13, 15).is_none());
        assert!(dv::find(&app.wb.sheet(0).dv, 11, 14).is_some());
    }

    #[test]
    fn fill_cmd_cow_clears_existing_cells_on_blank_source_and_single_col_right_and_hidden_fill_down() {
        let _env = crate::test_env::TestEnv::new("fill-cmd-edge-fixes");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let bold = app.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        let rule = dv::DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            kind: dv::DvKind::List,
            f1: r#""A,B""#.into(),
            ..Default::default()
        };
        // A1 is blank default-styled with DV; A2 has old text & bold style.
        // >20k Ctrl+D on A1:A25000 must clear A2's text & style AND copy A1's DV!
        app.wb.sheets[0].set(1, 0, text("stale"));
        app.wb.sheets[0].set_style(1, 0, bold);
        app.replace_validation_rule((0, 0, 0, 0), Some(rule.clone()));
        app.sel = (0, 0);
        app.sel_end = (25_000, 0);
        app.fill_cmd(true);
        assert!(app.wb.sheet(0).get(1, 0).is_none(), "CoW Ctrl+D from blank source must clear stale value");
        assert_eq!(app.wb.sheet(0).style_of(1, 0), 0, "CoW Ctrl+D from default style must clear stale style");
        assert!(dv::find(&app.wb.sheet(0).dv, 25_000, 0).is_some_and(|d| d.same_rule(&rule)));

        // Single-col whole-column Ctrl+R on B:B copies A's value & DV via CoW batch without stalling.
        app.wb.sheets[0].set(5, 0, text("fromA"));
        app.wb.sheets[0].set(6, 1, text("oldB"));
        app.sel = (0, 1);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 1);
        app.fill_cmd(false);
        assert_eq!(app.wb.sheet(0).value(5, 1), Value::Text("fromA".into()));
        assert!(app.wb.sheet(0).get(6, 1).is_none());
        assert!(dv::find(&app.wb.sheet(0).dv, 25_000, 1).is_some_and(|d| d.same_rule(&rule)));

        // fill_down skips hidden rows.
        app.wb.sheets[0].set(10, 3, text("top"));
        app.wb.sheets[0].set(11, 3, text("hidden_keep"));
        app.wb.sheets[0].set(12, 3, text("vis_overwrite"));
        app.wb.sheets[0].hidden_rows.insert(11);
        app.sel = (10, 3);
        app.sel_end = (12, 3);
        app.fill_down();
        assert_eq!(app.wb.sheet(0).value(11, 3), Value::Text("hidden_keep".into()));
        assert_eq!(app.wb.sheet(0).value(12, 3), Value::Text("top".into()));

        // fill_down_limit ignores stored blank cells.
        app.wb.sheets[0].set(20, 5, text("anchor"));
        app.wb.sheets[0].set(21, 4, text("row22"));
        app.wb.sheets[0].set(22, 4, Cell::default()); // stored blank cell
        app.wb.sheets[0].set(23, 4, text("row24_after_gap"));
        app.sel = (20, 5);
        app.sel_end = (20, 5);
        assert_eq!(app.fill_down_limit(5, 5), 21);
    }

    #[test]
    fn dv_dialog_open_smart_lookup_literal_list_quoting_and_xls_error_message() {
        let _env = crate::test_env::TestEnv::new("dv-dialog-ux");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let rule = dv::DataValidation {
            ranges: vec![(12, 14, 17, 14)],
            kind: dv::DvKind::List,
            f1: r#""普通常规,普通常规1""#.into(),
            ..Default::default()
        };
        app.replace_validation_rule((12, 14, 17, 14), Some(rule));

        // Selecting O12:O18 where O12 has no DV but O13:O18 has DV must pre-populate and flag extend_notice!
        app.sel = (11, 14);
        app.sel_end = (17, 14);
        app.open_dv_dialog();
        let draft = app.dialogs.data.dv_edit.as_ref().expect("draft opened");
        assert_eq!(draft.kind, dv::DvKind::List);
        assert_eq!(draft.f1, "普通常规,普通常规1", "outer quotes should be stripped for clean editing");
        assert!(app.dialogs.data.dv_edit_meta.extend_notice);
        assert!(!app.dialogs.data.dv_edit_meta.has_other_same);

        // Selecting O13 inside O13:O18 flags has_other_same (for apply-to-all-same checkbox).
        app.sel = (12, 14);
        app.sel_end = (12, 14);
        app.open_dv_dialog();
        assert!(!app.dialogs.data.dv_edit_meta.extend_notice);
        assert!(app.dialogs.data.dv_edit_meta.has_other_same);

        // Literal lists with parentheses / colons / exclamation marks get quoted properly; refs stay unquoted.
        assert_eq!(
            app.normalize_dv_list_source("普通常规(A),普通常规(B)"),
            r#""普通常规(A),普通常规(B)""#
        );
        assert_eq!(
            app.normalize_dv_list_source("选项1:正常,选项2:异常"),
            r#""选项1:正常,选项2:异常""#
        );
        assert_eq!(app.normalize_dv_list_source("$K$12:$K$18"), "$K$12:$K$18");
        assert_eq!(app.normalize_dv_list_source("Sheet1!$K$12:$K$18"), "Sheet1!$K$12:$K$18");
        assert_eq!(app.normalize_dv_list_source("=$K$12:$K$18"), "=$K$12:$K$18");

        // Multi-area replace_validation_rules applies cleanly and clears last_fill.
        app.replace_validation_rules(&[(0, 0, 0, 0), (2, 2, 2, 2)], Some(dv::DataValidation {
            kind: dv::DvKind::List,
            f1: r#""X,Y""#.into(),
            ..Default::default()
        }));
        assert!(dv::find(&app.wb.sheet(0).dv, 0, 0).is_some());
        assert!(dv::find(&app.wb.sheet(0).dv, 2, 2).is_some());
        assert!(app.editor.last_fill.is_none());

        // Sheet switch clears dv_open.
        app.wb.sheets.push(Sheet::new("Sheet2"));
        app.interaction.dv_open = Some((0, 0));
        assert!(app.switch_sheet_view(1));
        assert!(app.interaction.dv_open.is_none());

        // Restricted-compat .xls save message clarifies DV edits.
        app.wb.sheet_mut(0).dv_dirty = true;
        let msg = SheetApp::format_save_error_detail(
            &app.wb,
            "原包写回只接受已有单元格的数值、布尔值或文本".into(),
        );
        assert!(msg.contains("数据验证"));
        assert!(msg.contains(".xlsx"));
    }

    #[test]
    fn dv_dialog_apply_to_same_preserves_intact_rect_and_relative_anchor() {
        let _env = crate::test_env::TestEnv::new("dv-apply-to-same-anchor");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let orig = dv::DataValidation {
            ranges: vec![(11, 14, 17, 14)],
            kind: dv::DvKind::Custom,
            f1: "=A12>0".into(),
            ..Default::default()
        };
        assert!(app.replace_validation_rule((11, 14, 17, 14), Some(orig)));

        // Selecting interior cell O15 (14, 14) with apply_to_same must keep O12:O18 unfragmented.
        app.sel = (14, 14);
        app.sel_end = (14, 14);
        app.open_dv_dialog();
        assert!(app.dialogs.data.dv_edit_meta.has_other_same);
        app.dialogs.data.dv_edit_meta.apply_to_same = true;
        let meta = std::mem::take(&mut app.dialogs.data.dv_edit_meta);
        let mut draft = app.dialogs.data.dv_edit.take().unwrap();
        draft.f1 = "=A12>=10".into();
        let target_rects = app.resolve_dv_dialog_target_rects(&meta, &draft.ranges);
        assert!(app.replace_validation_rules(&target_rects, Some(draft)));
        assert_eq!(app.wb.sheet(0).dv.len(), 1);
        assert_eq!(app.wb.sheet(0).dv[0].ranges, vec![(11, 14, 17, 14)]);
        assert_eq!(dv::range_anchor(&app.wb.sheet(0).dv[0], 14, 14), (11, 14));

        // Partial overlap O11:O15 with apply_to_same keeps O12:O18 intact and appends only O11.
        app.sel = (10, 14);
        app.sel_end = (14, 14);
        app.open_dv_dialog();
        assert!(app.dialogs.data.dv_edit_meta.extend_notice);
        assert!(app.dialogs.data.dv_edit_meta.has_other_same);
        app.dialogs.data.dv_edit_meta.apply_to_same = true;
        let meta2 = std::mem::take(&mut app.dialogs.data.dv_edit_meta);
        let draft2 = app.dialogs.data.dv_edit.take().unwrap();
        let target_rects2 = app.resolve_dv_dialog_target_rects(&meta2, &draft2.ranges);
        assert!(app.replace_validation_rules(&target_rects2, Some(draft2)));
        assert_eq!(app.wb.sheet(0).dv.len(), 1);
        assert_eq!(
            app.wb.sheet(0).dv[0].ranges,
            vec![(11, 14, 17, 14), (10, 14, 10, 14)]
        );
        assert_eq!(dv::range_anchor(&app.wb.sheet(0).dv[0], 14, 14), (11, 14));
    }

    #[test]
    fn table_growth_only_fills_gaps_in_existing_validation() {
        let _env = crate::test_env::TestEnv::new("table-preserve-validation");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let sh = app.wb.sheet_mut(0);
        sh.tables.push(sheetcore::table::Table {
            name: "Orders".into(),
            display: "Orders".into(),
            range: (0, 0, 2, 3),
            columns: vec!["订单".into(), "类别".into(), "金额".into(), "备注".into()],
            header_row: true,
            totals_row: false,
            ..Default::default()
        });
        sh.dv.push(dv::DataValidation {
            ranges: vec![(1, 1, 2, 2)],
            kind: dv::DvKind::List,
            f1: r#""甲,乙""#.into(),
            ..Default::default()
        });
        let existing = dv::DataValidation {
            ranges: vec![(3, 2, 5, 3)],
            kind: dv::DvKind::Whole,
            f1: "0".into(),
            f2: "999".into(),
            ..Default::default()
        };
        sh.dv.push(existing.clone());
        sh.set(3, 3, Cell { value: Value::Number(250.), formula: None });
        let before = sh.dv.clone();
        app.sel = (3, 0);
        app.sel_end = app.sel;
        app.begin_edit(Some("新订单".into()));
        assert!(app.commit_edit(None));
        let sh = app.wb.sheet(0);
        assert_eq!(sh.tables[0].range, (0, 0, 3, 3));
        assert_eq!(dv::find(&sh.dv, 3, 1).unwrap().kind, dv::DvKind::List);
        // C4 has a source rule and D4 has none. Both already have a destination rule.
        for col in [2, 3] {
            assert_eq!(dv::find(&sh.dv, 3, col), Some(&existing));
        }
        let after = sh.dv.clone();
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).dv, before);
        app.do_undo(true);
        assert_eq!(app.wb.sheet(0).dv, after);
    }

    #[test]
    fn dynamic_list_survives_dialog_and_fresh_and_patched_xlsx_saves() {
        let env = crate::test_env::TestEnv::new("dynamic-list-roundtrip");
        let path = env.path("choices.xlsx");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let source = "OFFSET($A$1,0,0,2,1)";
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text("甲"));
        sh.set(1, 0, text("乙"));
        sh.dv.push(dv::DataValidation {
            ranges: vec![(0, 1, 0, 1)],
            kind: dv::DvKind::List,
            f1: source.into(),
            ..Default::default()
        });
        let check = |wb: &Workbook| {
            let rule = &wb.sheet(0).dv[0];
            assert_eq!(rule.f1, source);
            assert_eq!(dv::list_items_wb(wb, 0, rule, 0, 1).unwrap(), ["甲", "乙"]);
        };
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        app.wb = sheetcore::xlsx::load(&path).unwrap();
        check(&app.wb);
        app.sel = (0, 1);
        app.sel_end = app.sel;
        app.open_dv_dialog();
        let mut draft = app.dialogs.data.dv_edit.take().unwrap();
        draft.f1 = app.normalize_dv_list_source(&draft.f1);
        draft.prompt_msg = "选择类别".into();
        assert!(app.replace_validation_rule((0, 1, 0, 1), Some(draft)));
        check(&app.wb);
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let saved = sheetcore::xlsx::load(&path).unwrap();
        check(&saved);
        assert_eq!(saved.sheet(0).dv[0].prompt_msg, "选择类别");
    }

    #[test]
    fn split_biff8_rules_keep_the_same_validation_result() {
        let env = crate::test_env::TestEnv::new("split-biff8-validation");
        let path = env.path("many-areas.xls");
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        for (r, c, n) in [(0, 1, 2.), (864, 1, 3.), (864, 2, 9.)] {
            sh.set(r, c, Cell { value: Value::Number(n), formula: None });
        }
        sh.dv.push(dv::DataValidation {
            ranges: (0..433).map(|i| (2 * i, 2, 2 * i, 2)).collect(),
            kind: dv::DvKind::Custom,
            f1: "MOD(B1,2)=0".into(),
            ..Default::default()
        });
        let cancel = AtomicBool::new(false);
        let before = find_invalid(&wb, 0, &cancel).unwrap();
        assert!(before.cells.is_empty() && before.config_error.is_none());
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        let restored = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(restored.sheet(0).dv.len(), 2);
        let after = find_invalid(&restored, 0, &cancel).unwrap();
        assert_eq!(after.cells, before.cells);
        assert!(after.config_error.is_none());
    }

    #[test]
    fn open_dv_dialog_closes_dropdown_and_preserves_quotes_for_ref_like_literals() {
        let _env = crate::test_env::TestEnv::new("dv-open-ref-like-literal");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.names.push(("Choices".into(), None, "Sheet1!$K$1:$K$3".into()));

        let mk_list = |f1: &str| dv::DataValidation {
            kind: dv::DvKind::List,
            f1: f1.into(),
            ..Default::default()
        };
        assert!(app.replace_validation_rule((0, 0, 0, 0), Some(mk_list(r#""A1""#))));
        assert!(app.replace_validation_rule((0, 1, 0, 1), Some(mk_list(r#""Choices""#))));
        assert!(app.replace_validation_rule((0, 2, 0, 2), Some(mk_list(r#""普通常规,普通常规1""#))));

        // Literal "A1" resembles a cell ref -> keep outer quotes and close active dv_open popup.
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.interaction.dv_open = Some((0, 0));
        app.open_dv_dialog();
        assert!(app.interaction.dv_open.is_none(), "opening DV dialog must close open dropdown");
        let f1_a1 = app.dialogs.data.dv_edit.as_ref().unwrap().f1.clone();
        assert_eq!(f1_a1, r#""A1""#);
        assert_eq!(app.normalize_dv_list_source(&f1_a1), r#""A1""#);

        // Literal "Choices" resembles a defined name -> keep outer quotes.
        app.sel = (0, 1);
        app.sel_end = (0, 1);
        app.open_dv_dialog();
        let f1_name = app.dialogs.data.dv_edit.as_ref().unwrap().f1.clone();
        assert_eq!(f1_name, r#""Choices""#);
        assert_eq!(app.normalize_dv_list_source(&f1_name), r#""Choices""#);

        // Normal literal list strips outer quotes cleanly and round-trips identically on OK.
        app.sel = (0, 2);
        app.sel_end = (0, 2);
        app.open_dv_dialog();
        let f1_plain = app.dialogs.data.dv_edit.as_ref().unwrap().f1.clone();
        assert_eq!(f1_plain, "普通常规,普通常规1");
        assert_eq!(app.normalize_dv_list_source(&f1_plain), r#""普通常规,普通常规1""#);
    }
}

fn find_invalid(wb: &Workbook, si: usize, cancel: &AtomicBool) -> Option<Circles> {
    let sheet = wb.sheet(si);
    let mut result = Circles::default();
    let mut calc = formula::Calc::new(wb);
    let mut formulas = formula::RuleFormulas::default();
    for rule in &sheet.dv {
        let mut membership = (rule.kind == dv::DvKind::List)
            .then(|| dv::ListMembership::new(wb, si, rule));
        if let Some(list) = &mut membership {
            let (r, c) = rule.ranges.first().map_or((0, 0), |r| (r.0, r.1));
            if list.contains(&Value::Empty, r, c).is_none() {
                result.config_error = Some(format!("列表来源无法解析：{}", rule.f1));
            }
        }
        for &rect in &rule.ranges {
            for (key, cell) in sheet.iter_rect(rect) {
                if cancel.load(Ordering::Relaxed) { return None; }
                if matches!(cell.value, Value::Empty) { continue; }
                let (r, c) = (key.row, key.col);
                let valid = if let Some(list) = &mut membership {
                    list.contains(&cell.value, r, c).unwrap_or_else(|| {
                        result.config_error.get_or_insert_with(|| format!("列表来源无法解析：{}", rule.f1));
                        true // Report an invalid rule separately from invalid data.
                    })
                } else {
                    dv::validate_wb(wb, si, rule, &cell.value, r, c, |src, rr, cc| {
                        let (ar, ac) = dv::range_anchor(rule, rr, cc);
                        match formulas.shifted(src, rr - ar, cc - ac) {
                            Ok(node) => calc.eval_node_at(&node, si, (rr, cc)),
                            Err(e) => {
                                result.config_error = Some(format!("公式阈值无法解析：{src}（{e}）"));
                                formula::FValue::Error(formula::ErrKind::Value)
                            }
                        }
                    })
                };
                if !valid { result.cells.insert((r, c)); }
            }
        }
    }
    Some(result)
}

pub(crate) fn subtract_rect(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> Vec<(u32, u32, u32, u32)> {
    let (ar1, ac1, ar2, ac2) = a;
    let (br1, bc1, br2, bc2) = b;
    if ar1 > br2 || br1 > ar2 || ac1 > bc2 || bc1 > ac2 {
        return vec![a];
    }
    let mut out = Vec::new();
    if ar1 < br1 {
        out.push((ar1, ac1, br1 - 1, ac2));
    }
    if ar2 > br2 {
        out.push((br2 + 1, ac1, ar2, ac2));
    }
    let mr1 = ar1.max(br1);
    let mr2 = ar2.min(br2);
    if ac1 < bc1 {
        out.push((mr1, ac1, mr2, bc1 - 1));
    }
    if ac2 > bc2 {
        out.push((mr1, bc2 + 1, mr2, ac2));
    }
    out
}

pub(crate) fn ranges_cover_rects(
    cover: &[(u32, u32, u32, u32)],
    targets: &[(u32, u32, u32, u32)],
) -> bool {
    for &target in targets {
        let mut remaining = vec![target];
        for &rect in cover {
            remaining = remaining
                .into_iter()
                .flat_map(|piece| subtract_rect(piece, rect))
                .collect();
            if remaining.is_empty() {
                break;
            }
        }
        if !remaining.is_empty() {
            return false;
        }
    }
    true
}

fn disjoint_rects(rects: &[(u32, u32, u32, u32)]) -> Vec<(u32, u32, u32, u32)> {
    let mut out = Vec::with_capacity(rects.len());
    for &(r1, c1, r2, c2) in rects {
        let rect = (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2));
        let mut pieces = vec![rect];
        for &existing in &out {
            pieces = pieces
                .into_iter()
                .flat_map(|piece| subtract_rect(piece, existing))
                .collect();
            if pieces.is_empty() {
                break;
            }
        }
        out.extend(pieces);
    }
    out
}

impl SheetApp {
    pub(super) fn replace_validation_rule(&mut self, rect: (u32, u32, u32, u32),
                                          rule: Option<dv::DataValidation>) -> bool {
        self.replace_validation_rules_labeled(&[rect], rule, "设置数据验证")
    }

    pub(crate) fn replace_validation_rule_labeled(
        &mut self,
        rect: (u32, u32, u32, u32),
        rule: Option<dv::DataValidation>,
        set_label: &str,
    ) -> bool {
        self.replace_validation_rules_labeled(&[rect], rule, set_label)
    }

    pub(super) fn replace_validation_rules(&mut self, rects: &[(u32, u32, u32, u32)],
                                           rule: Option<dv::DataValidation>) -> bool {
        self.replace_validation_rules_labeled(rects, rule, "设置数据验证")
    }

    fn replace_validation_rules_labeled(
        &mut self,
        rects: &[(u32, u32, u32, u32)],
        rule: Option<dv::DataValidation>,
        set_label: &str,
    ) -> bool {
        let clean_rects = disjoint_rects(rects);
        if clean_rects.is_empty() {
            return false;
        }
        if !self.can_paste_validations(true) {
            return false;
        }
        let room_original = self.room_paste_original(true);
        let si = self.sheet_idx;
        let before_dv = self.wb.sheet(si).dv.clone();
        let sheet = self.wb.sheet_mut(si);
        for &rect in &clean_rects {
            crate::clipboard::CopiedValidations::remove_from_source(sheet, rect, None, None);
        }
        let carved_any = before_dv != sheet.dv;
        let label = if let Some(mut rule) = rule {
            rule.ranges = clean_rects.clone();
            sheet.dv.push(rule);
            set_label
        } else if !carved_any {
            return false;
        } else {
            "清除数据验证"
        };
        sheet.dv_dirty = true;
        if let Some(original) = room_original {
            let submitted = self.submit_room_paste(original, false, false);
            if submitted {
                self.editor.last_fill = None;
            }
            return submitted;
        }
        let after_dv = sheet.dv.clone();
        self.editor.last_fill = None;
        self.caches.invalid_gen = u64::MAX;
        self.commit_meta_tx(
            label,
            (si, clean_rects[0].0, clean_rects[0].1),
            sheetcore::undo::MetaEdit {
                sheet: si,
                dv: Some((before_dv, after_dv)),
                ..Default::default()
            },
            sheetcore::tx::RecalcScope::None,
            true,
            Vec::new(),
        );
        true
    }

    pub(crate) fn clear_validation_rects(&mut self, rects: &[(u32, u32, u32, u32)]) -> bool {
        let clean_rects = disjoint_rects(rects);
        if clean_rects.is_empty() {
            return false;
        }
        if !self.can_paste_validations(true) {
            return false;
        }
        let room_original = self.room_paste_original(true);
        let si = self.sheet_idx;
        let before_dv = self.wb.sheet(si).dv.clone();
        let sheet = self.wb.sheet_mut(si);
        for &rect in &clean_rects {
            crate::clipboard::CopiedValidations::remove_from_source(sheet, rect, None, None);
        }
        if before_dv == sheet.dv {
            return false;
        }
        sheet.dv_dirty = true;
        if let Some(original) = room_original {
            let submitted = self.submit_room_paste(original, false, false);
            if submitted {
                self.editor.last_fill = None;
            }
            return submitted;
        }
        let after_dv = sheet.dv.clone();
        self.editor.last_fill = None;
        self.caches.invalid_gen = u64::MAX;
        let focus = (si, self.sel.0, self.sel.1);
        self.commit_meta_tx(
            "清除数据验证",
            focus,
            sheetcore::undo::MetaEdit {
                sheet: si,
                dv: Some((before_dv, after_dv)),
                ..Default::default()
            },
            sheetcore::tx::RecalcScope::None,
            true,
            Vec::new(),
        );
        true
    }

    pub(super) fn validation_generation(&mut self) -> u64 {
        // List sources and custom rules may read any sheet, including formula
        // results installed by a worker without a user edit to the target sheet.
        let revisions = || self.wb.sheets.iter().map(|s| (s.identity, s.cell_revision()));
        if self.caches.validation_doc_gen != self.doc_gen || self.caches.validation_cells.iter().copied().ne(revisions()) {
            self.caches.validation_doc_gen = self.doc_gen;
            self.caches.validation_cells.clear();
            self.caches.validation_cells.extend(revisions());
            self.caches.validation_gen = self.caches.validation_gen.wrapping_add(1);
        }
        self.caches.validation_gen
    }

    fn install_circles(&mut self, result: Circles) {
        self.caches.invalid_gen = self.caches.validation_gen;
        self.caches.invalid_cells = result.cells;
        if let Some(error) = result.config_error {
            self.status = format!("数据验证配置无效：{error}");
        } else if self.status == "正在检查无效数据…" {
            self.status = format!("已圈出 {} 个不合规单元格", self.caches.invalid_cells.len());
        }
    }

    /// Used by deterministic probes and tests that read the result immediately.
    pub(super) fn compute_invalid(&mut self) {
        self.caches.invalid_job = None;
        let result = find_invalid(&self.wb, self.sheet_idx, &AtomicBool::new(false)).unwrap();
        self.install_circles(result);
    }

    pub(super) fn show_invalid(&mut self, ctx: &egui::Context) {
        self.doc.analysis.circle_invalid = true;
        self.caches.invalid_gen = u64::MAX;
        self.status = "正在检查无效数据…".into();
        self.refresh_invalid(ctx);
    }

    pub(super) fn refresh_invalid(&mut self, ctx: &egui::Context) {
        if !self.doc.analysis.circle_invalid {
            if let Some(job) = &self.caches.invalid_job {
                job.cancel.store(true, Ordering::Relaxed);
                // Keep the worker slot until a long formula or sort has returned,
                // even if the user switches circles off and back on immediately.
                if !matches!(job.rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                    self.caches.invalid_job = None;
                }
            }
            return;
        }
        let view = (self.doc_uid, self.workspace.wb_epoch, self.wb.sheet(self.sheet_idx).identity);
        let generation = self.validation_generation();
        if self.caches.invalid_view != Some(view) {
            self.caches.invalid_view = Some(view);
            self.caches.invalid_gen = u64::MAX;
            self.caches.invalid_cells.clear();
        }
        if let Some(job) = &self.caches.invalid_job {
            let current = job.view == view && job.generation == generation && !job.cancel.load(Ordering::Relaxed);
            if !current { job.cancel.store(true, Ordering::Relaxed); }
            match job.rx.try_recv() {
                Ok(result) if current => self.install_circles(result),
                Err(mpsc::TryRecvError::Empty) => return,
                _ => {}
            }
            self.caches.invalid_job = None;
        }
        if self.caches.invalid_gen == generation { return; }
        if self.wb.sheet(self.sheet_idx).dv.is_empty() {
            self.install_circles(Circles::default());
            return;
        }
        // Defer circle-invalid recomputation (and expensive `wb.clone()` for large sheets)
        // while the user is actively typing/editing or within 200ms of a rapid cell commit.
        // An explicit `show_invalid` click (`status == "正在检查无效数据…"`) starts immediately.
        const VALIDATION_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(200);
        if self.editing.is_some()
            || self.dialogs.note.note_edit.is_some()
            || (self.status != "正在检查无效数据…" && ctx.wants_keyboard_input())
        {
            return;
        }
        if let Some(t) = self.app.last_typing_input {
            let elapsed = t.elapsed();
            if elapsed < VALIDATION_DEBOUNCE {
                ctx.request_repaint_after(VALIDATION_DEBOUNCE - elapsed);
                return;
            }
        }
        let total_cells: usize = self.wb.sheets.iter().map(|sh| sh.len()).sum();
        if total_cells <= 2_000 {
            self.compute_invalid();
            return;
        }
        if self.status != "正在检查无效数据…" {
            if let Some(t) = self.tasks.last_edit {
                let elapsed = t.elapsed();
                if elapsed < VALIDATION_DEBOUNCE {
                    ctx.request_repaint_after(VALIDATION_DEBOUNCE - elapsed);
                    return;
                }
            }
        }
        let wb = self.wb.clone();
        let si = self.sheet_idx;
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        self.caches.invalid_job = Some(InvalidJob { view, generation, cancel: cancel.clone(), rx });
        let wake = ctx.clone();
        std::thread::spawn(move || {
            if let Some(result) = find_invalid(&wb, si, &cancel) { let _ = tx.send(result); }
            drop(tx);
            wake.request_repaint();
        });
    }
}
