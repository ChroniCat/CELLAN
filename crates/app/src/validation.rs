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

    #[test]
    fn local_validation_ignores_unrelated_sheet_edits_and_uses_lightweight_snapshot() {
        let _env = crate::test_env::TestEnv::new("dv-scoped-and-light-snapshot");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // Sheet 0 has a purely local DV rule (whole 1..=100) and one invalid cell (200)
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(200.0), formula: None });
        app.wb.sheets[0].set(1, 0, Cell { value: Value::Number(50.0), formula: None });
        app.wb.sheets[0].dv.push(dv::DataValidation {
            ranges: vec![(0, 0, 1, 0)],
            kind: dv::DvKind::Whole,
            op: dv::DvOp::Between,
            f1: "1".into(),
            f2: "100".into(),
            ..Default::default()
        });

        // Sheet 1 has > 2,000 cells + heavy presentation objects on workbook/sheets
        let mut other = Sheet::new("Other");
        for r in 0..2_500u32 {
            other.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        }
        other.pictures.push(sheetcore::pic::Picture {
            rect: (0, 0, 5, 5),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: Some(Arc::new(vec![0u8; 4096])),
            ext: "png".into(),
            name: "Pic1".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        other.textboxes.push(sheetcore::textbox::TextBox::default());
        other.threads.insert(
            sheetcore::model::CellRef::new(0, 0),
            sheetcore::notes::ThreadedComment {
                r: 0,
                c: 0,
                resolved: false,
                entries: Vec::new(),
            },
        );
        app.wb.sheets.push(other);
        app.wb.sheets[0].charts.push(sheetcore::charts::Chart::default());
        app.wb.pivots.push(sheetcore::pivot_engine::PivotTableModel::new(
            "P1".into(),
            "Other".into(),
            Some(app.wb.sheets[1].identity),
            1,
            (0, 3),
            sheetcore::pivot_multi::PivotSpec2 {
                source: (0, 0, 10, 1),
                rows: Vec::new(),
                cols: Vec::new(),
                values: Vec::new(),
                filters: Vec::new(),
                layout: sheetcore::pivot_multi::PivotLayout::default(),
            },
        ));

        // 1. Local-only rules are detected as non-cross-sheet
        assert!(!sheet_dv_may_reference_other_sheets(&app.wb, 0));
        app.show_invalid(&ctx);
        poll_until_checked(&mut app, &ctx);
        assert_eq!(app.caches.invalid_cells, [(0, 0)].into_iter().collect());
        let gen_before = app.validation_generation();

        // 2. Editing unrelated Sheet 1 (even bumping doc_gen) must NOT bump validation_generation or spawn a job
        app.wb.sheets[1].set(0, 0, Cell { value: Value::Number(9999.0), formula: None });
        app.doc_gen = app.doc_gen.wrapping_add(1);
        assert_eq!(
            app.validation_generation(),
            gen_before,
            "unrelated sheet edit must not invalidate local-only DV circles"
        );
        app.refresh_invalid(&ctx);
        assert!(
            app.caches.invalid_job.is_none(),
            "unrelated sheet edit must not respawn background validation worker"
        );

        // 3. Lightweight snapshot skips heavy non-validation objects while preserving eval metadata
        app.wb.cell_images.insert(
            "ID_IMG1".into(),
            sheetcore::cell_images::CellImage {
                data: Arc::new(vec![1, 2, 3, 4]),
                ext: "png".into(),
                alt: "img".into(),
                width: 10,
                height: 10,
            },
        );
        // Trigger pending spill invalidation through public API and verify snapshot preserves it
        app.wb.sheets[0].set_with_dynamic_declaration(
            0,
            5,
            Cell { value: Value::Empty, formula: Some("=SEQUENCE(2)".into()) },
            true,
        );
        sheetcore::formula::recalc_all_force(&mut app.wb);
        app.wb.sheets[0].remove(0, 5);
        assert!(app.wb.sheets[0].has_pending_spill_invalidation());
        app.wb.calc_pending = true;
        app.wb.calc_pending_sheets.insert(0);
        let light = app.wb.clone_for_validation_scoped(0, false);
        assert!(light.pivots.is_empty(), "ordinary local DV must skip pivots");
        assert!(light.sheets[0].charts.is_empty(), "charts must be skipped");
        assert!(light.sheets[1].pictures.is_empty(), "pictures must be skipped");
        assert!(light.sheets[1].textboxes.is_empty(), "textboxes must be skipped");
        assert!(light.sheets[1].threads.is_empty(), "threads must be skipped");
        assert_eq!(light.sheets[1].len(), 0, "unrelated sheet stub stays empty for local-only DV");
        assert!(light.styles.ptr_eq(&app.wb.styles), "styles must be O(1) Arc-shared");
        assert!(light.cell_images.contains_key("ID_IMG1"), "cell_images must be preserved for DISPIMG/IMAGE");
        assert!(light.calc_pending, "calc_pending must be preserved");
        assert!(light.calc_pending_sheets.contains(&0));
        assert!(light.sheets[0].has_pending_spill_invalidation(), "spill invalidation flags must be preserved");
        let calc_snap = app.wb.clone_for_calc();
        assert_eq!(calc_snap.pivots.len(), 1, "clone_for_calc must preserve pivots for GETPIVOTDATA");
        assert!(calc_snap.cell_images.contains_key("ID_IMG1"));
        let res_light = find_invalid(&light, 0, &AtomicBool::new(false)).unwrap();
        let res_full = find_invalid(&app.wb, 0, &AtomicBool::new(false)).unwrap();
        assert_eq!(res_light.cells, res_full.cells);

        // 3b. Local scope fingerprint reacts to local table changes, precision_as_displayed, and display_style_revision
        let gen_pre_local_meta = app.validation_generation();
        app.wb.precision_as_displayed = !app.wb.precision_as_displayed;
        let gen_prec = app.validation_generation();
        assert_ne!(gen_prec, gen_pre_local_meta, "precision_as_displayed change must invalidate validation");
        let fmt_st = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "0.00".into(),
            ..Default::default()
        });
        app.wb.sheets[0].set_style(0, 0, fmt_st);
        let gen_style = app.validation_generation();
        assert_ne!(gen_style, gen_prec, "display_style_revision change must invalidate validation");
        app.wb.sheets[0].tables.push(sheetcore::table::Table {
            name: "LocalTbl".into(),
            display: "LocalTbl".into(),
            range: (0, 0, 5, 1),
            header_row: true,
            totals_row: false,
            columns: vec!["A".into(), "B".into()],
            ..Default::default()
        });
        let gen_tbl = app.validation_generation();
        assert_ne!(gen_tbl, gen_style, "local table change must invalidate validation");

        // 4. Cross-sheet / workbook-metadata functions (GETPIVOTDATA, SHEET, SHEETS, INFO) & `!` trigger cross-sheet tracking
        for expr in ["=GETPIVOTDATA(\"Val\",$D$1)", "=SHEET()>1", "=SHEETS()>1", "=INFO(\"numfile\")"] {
            app.wb.sheets[0].dv.push(dv::DataValidation {
                ranges: vec![(3, 0, 3, 0)],
                kind: dv::DvKind::Custom,
                f1: expr.into(),
                ..Default::default()
            });
            assert!(
                sheet_dv_may_reference_other_sheets(&app.wb, 0),
                "{expr} must be classified as cross-sheet"
            );
            if expr.contains("GETPIVOTDATA") {
                assert!(sheet_dv_uses_pivots(&app.wb, 0));
                let with_piv = app.wb.clone_for_validation_with_pivots(0, true, true);
                assert_eq!(with_piv.pivots.len(), 1);
            }
            app.wb.sheets[0].dv.pop();
        }
        assert!(!sheet_dv_uses_pivots(&app.wb, 0));

        app.wb.sheets[0].dv.push(dv::DataValidation {
            ranges: vec![(2, 0, 2, 0)],
            kind: dv::DvKind::List,
            f1: "Other!$A$1:$A$3".into(),
            ..Default::default()
        });
        assert!(sheet_dv_may_reference_other_sheets(&app.wb, 0));
        let gen_cross = app.validation_generation();
        assert_ne!(gen_cross, gen_tbl);
        app.wb.sheets[1].set(1, 0, Cell { value: Value::Number(1234.0), formula: None });
        assert_ne!(
            app.validation_generation(),
            gen_cross,
            "cross-sheet DV must react to source sheet edits"
        );
    }

    #[test]
    fn local_subtotal_validation_refreshes_on_row_hide_and_cell_fn_tracks_workbook() {
        let _env = crate::test_env::TestEnv::new("dv-subtotal-hide-and-cell-fn");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // Local Custom DV: =SUBTOTAL(109,$A$1:$A$3)>100 applied to B1 (value 1).
        // Initially A1=60, A2=60, A3=10 => visible sum = 130 (>100), so B1 is valid.
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(60.0), formula: None });
        app.wb.sheets[0].set(1, 0, Cell { value: Value::Number(60.0), formula: None });
        app.wb.sheets[0].set(2, 0, Cell { value: Value::Number(10.0), formula: None });
        app.wb.sheets[0].set(0, 1, Cell { value: Value::Number(1.0), formula: None });
        app.wb.sheets[0].dv.push(dv::DataValidation {
            ranges: vec![(0, 1, 0, 1)],
            kind: dv::DvKind::Custom,
            f1: "=SUBTOTAL(109,$A$1:$A$3)>100".into(),
            ..Default::default()
        });
        assert!(
            !sheet_dv_may_reference_other_sheets(&app.wb, 0),
            "SUBTOTAL over local range stays local-scoped"
        );

        app.show_invalid(&ctx);
        poll_until_checked(&mut app, &ctx);
        assert!(
            app.caches.invalid_cells.is_empty(),
            "B1 should be valid when SUBTOTAL(109, A1:A3)=130 > 100"
        );
        let gen0 = app.validation_generation();

        // Manually hide row 1 (value 60) -> SUBTOTAL(109, A1:A3)=70 <= 100 -> B1 becomes invalid!
        app.wb.sheets[0].hidden_rows_user.insert(1);
        let gen_manual_hide = app.validation_generation();
        assert_ne!(
            gen_manual_hide, gen0,
            "manual row hide must bump validation_generation for SUBTOTAL(109) DV"
        );
        app.refresh_invalid(&ctx);
        poll_until_checked(&mut app, &ctx);
        assert_eq!(
            app.caches.invalid_cells,
            [(0, 1)].into_iter().collect(),
            "B1 must be circled invalid after manual hide drops SUBTOTAL(109) below threshold"
        );

        // Unhide row 1 manually -> valid again, then AutoFilter-hide row 0 -> invalid again.
        app.wb.sheets[0].hidden_rows_user.remove(&1);
        let gen_unhide = app.validation_generation();
        assert_ne!(gen_unhide, gen_manual_hide);
        app.refresh_invalid(&ctx);
        poll_until_checked(&mut app, &ctx);
        assert!(app.caches.invalid_cells.is_empty());

        app.wb.sheets[0].hidden_rows.insert(0);
        let gen_filter_hide = app.validation_generation();
        assert_ne!(
            gen_filter_hide, gen_unhide,
            "AutoFilter row hide must bump validation_generation for SUBTOTAL/AGGREGATE DV"
        );
        app.refresh_invalid(&ctx);
        poll_until_checked(&mut app, &ctx);
        assert_eq!(
            app.caches.invalid_cells,
            [(0, 1)].into_iter().collect(),
            "B1 must be circled invalid after AutoFilter hide"
        );

        // Column hide and zero row-height revisions also invalidate local fingerprint.
        app.wb.sheets[0].hidden_cols.insert(0);
        let gen_col_hide = app.validation_generation();
        assert_ne!(gen_col_hide, gen_filter_hide);
        app.wb.sheets[0].rows.set(2, 0.0);
        let gen_zero_row = app.validation_generation();
        assert_ne!(gen_zero_row, gen_col_hide);

        // CELL("filename") must be classified as workbook/cross-sheet scoped and react to path/doc_gen.
        app.wb.sheets[0].dv.push(dv::DataValidation {
            ranges: vec![(1, 1, 1, 1)],
            kind: dv::DvKind::Custom,
            f1: r#"=LEN(CELL("filename"))>0"#.into(),
            ..Default::default()
        });
        assert!(
            sheet_dv_may_reference_other_sheets(&app.wb, 0),
            "CELL(\"filename\") must stay workbook-scoped so path/sheet metadata changes invalidate circles"
        );
        let gen_cell_before = app.validation_generation();
        app.wb.path = Some(std::path::PathBuf::from("report_v2.xlsx"));
        assert_ne!(
            app.validation_generation(),
            gen_cell_before,
            "workbook path change must invalidate CELL(\"filename\") DV"
        );
    }

    use crate::test_env::FixtureSheets as _;

    #[test]
    fn named_pivot_validation_matches_foreground_after_background_scan() {
        use sheetcore::{
            pivot::Agg,
            pivot_engine::PivotTableModel,
            pivot_multi::{AxisField, PivotSpec2, ShowAs, ValueField},
        };
        let env = crate::test_env::TestEnv::new("named-pivot-validation");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        for padding in [100u32, 2001] {
            for (f, valid) in [
                (r#"=GETPIVOTDATA("金额",$A$1)=100"#, true),
                ("=TotalName=100", true),
                ("=Alias=100", true),
                ("=Alias<0", false),
                ("=NestedSum=100", true),
            ] {
                let mut a = SheetApp::new_with_context(&ctx, None);
                a.workspace.show_start = false;
                a.workspace.has_open_workbook = true;
                a.app.autosave = false;
                a.doc.collab.auto_share = false;
                let n = |v| Cell {
                    formula: None,
                    value: Value::Number(v),
                };
                let s = a.wb.fixture_sheet_mut(0);
                s.name = "Data".into();
                s.set(0, 0, text("区域"));
                s.set(0, 1, text("金额"));
                s.set(1, 0, text("华东"));
                s.set(1, 1, n(100.));
                let id = s.identity;
                a.wb.sheets.push(Sheet::new("Report"));
                let p = PivotTableModel::new(
                    "Sales".into(),
                    "Data".into(),
                    Some(id),
                    1,
                    (0, 0),
                    PivotSpec2 {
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
                    },
                );
                let pid = p.id;
                a.wb.pivots.push(p);
                a.sheet_idx = 1;
                a.recompute_pivot_by_id(pid, "生成", false);
                for (key, def) in [
                    ("TotalName", r#"=GETPIVOTDATA("金额",$A$1)"#),
                    ("Alias", "=TotalName"),
                    ("NestedSum", "=SUM(Alias)"),
                ] {
                    a.wb.names.push((key.into(), None, def.into()));
                }
                let s = a.wb.fixture_sheet_mut(1);
                s.set(0, 6, n(55.));
                s.dv.push(dv::DataValidation {
                    ranges: vec![(0, 6, 0, 6)],
                    kind: dv::DvKind::Custom,
                    f1: f.into(),
                    ..Default::default()
                });
                a.wb.sheets.push(Sheet::new("Padding"));
                for r in 0..padding {
                    a.wb.fixture_sheet_mut(2).set(r, 0, n(2.));
                }
                let full = find_invalid(&a.wb, 1, &AtomicBool::new(false))
                    .unwrap()
                    .cells;
                assert_eq!(full.contains(&(0, 6)), !valid, "{f} foreground");
                a.show_invalid(&ctx);
                assert_eq!(a.caches.invalid_job.is_some(), padding > 2000);
                poll_until_checked(&mut a, &ctx);
                assert_eq!(a.caches.invalid_cells, full, "{padding}/{f}: {}", a.status);
                assert_eq!(a.wb.sheet(1).value(0, 6), Value::Number(55.));
            }
        }
    }
}

fn find_invalid(wb: &Workbook, si: usize, cancel: &AtomicBool) -> Option<Circles> {
    let sheet = wb.sheet(si);
    let mut result = Circles::default();
    let mut calc = formula::Calc::new(wb);
    let mut formulas = formula::RuleFormulas::default();
    let index = dv::DvIndex::new(&sheet.dv);
    for (rule_idx, rule) in sheet.dv.iter().enumerate() {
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
                if index.find_idx(r, c) != Some(rule_idx) { continue; }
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

fn expr_contains_ident_ci(expr: &str, target: &str) -> bool {
    if target.is_empty() || expr.len() < target.len() {
        return false;
    }
    let expr_b = expr.as_bytes();
    let target_b = target.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b >= 0x80;
    for start in 0..=expr_b.len() - target_b.len() {
        if expr_b[start..start + target_b.len()].eq_ignore_ascii_case(target_b) {
            let left_ok = start == 0 || !is_ident(expr_b[start - 1]);
            let right_ok = start + target_b.len() == expr_b.len()
                || !is_ident(expr_b[start + target_b.len()]);
            if left_ok && right_ok {
                return true;
            }
        }
    }
    false
}

/// 检查 `si` 工作表的数据验证规则是否可能引用其他工作表、定义名称或跨表对象。
/// 仅引用当前工作表或字面量/常量阈值时返回 `false`，避免其他无关工作表编辑每 200ms 触发重算。
pub(super) fn sheet_dv_may_reference_other_sheets(wb: &Workbook, si: usize) -> bool {
    let Some(sheet) = wb.sheets.get(si) else {
        return false;
    };
    let expr_is_cross_sheet = |expr: &str| -> bool {
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            return false;
        }
        if trimmed.contains('!')
            || expr_contains_ident_ci(trimmed, "INDIRECT")
            || expr_contains_ident_ci(trimmed, "GETPIVOTDATA")
            || expr_contains_ident_ci(trimmed, "SHEETS")
            || expr_contains_ident_ci(trimmed, "SHEET")
            || expr_contains_ident_ci(trimmed, "INFO")
            || expr_contains_ident_ci(trimmed, "CELL")
        {
            return true;
        }
        if wb
            .names
            .iter()
            .any(|(name, _, _)| expr_contains_ident_ci(trimmed, name))
        {
            return true;
        }
        wb.sheets.iter().enumerate().any(|(idx, sh)| {
            idx != si
                && sh.tables.iter().any(|t| {
                    expr_contains_ident_ci(trimmed, &t.name)
                        || expr_contains_ident_ci(trimmed, &t.display)
                })
        })
    };
    for rule in &sheet.dv {
        match rule.kind {
            dv::DvKind::Any => continue,
            dv::DvKind::List => {
                if dv::inline_list_literal(&rule.f1).is_some() {
                    continue;
                }
                if expr_is_cross_sheet(&rule.f1) {
                    return true;
                }
            }
            dv::DvKind::Custom => {
                if expr_is_cross_sheet(&rule.f1) {
                    return true;
                }
            }
            dv::DvKind::Whole
            | dv::DvKind::Decimal
            | dv::DvKind::Date
            | dv::DvKind::Time
            | dv::DvKind::TextLength => {
                if expr_is_cross_sheet(&rule.f1)
                    || (rule.op.needs_pair() && expr_is_cross_sheet(&rule.f2))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// 检查 `si` 工作表的数据验证规则是否可能调用 `GETPIVOTDATA`（含经由 `INDIRECT` 或定义名称间接调用），
/// 仅在需要时将重量级 `pivots`/`external_pivots` 带入后台验证快照。
pub(super) fn sheet_dv_uses_pivots(wb: &Workbook, si: usize) -> bool {
    let Some(sheet) = wb.sheets.get(si) else {
        return false;
    };
    let reads =
        std::cell::LazyCell::new(|| sheetcore::formula::deps::FormulaSnapshotReads::new(wb));
    let expr_uses_pivots = |expr: &str| -> bool {
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            return false;
        }
        if expr_contains_ident_ci(trimmed, "GETPIVOTDATA")
            || expr_contains_ident_ci(trimmed, "INDIRECT")
        {
            return true;
        }
        !wb.names.is_empty() && reads.may_use_pivot_data(si, trimmed)
    };
    for rule in &sheet.dv {
        match rule.kind {
            dv::DvKind::Any => continue,
            dv::DvKind::List => {
                if dv::inline_list_literal(&rule.f1).is_some() {
                    continue;
                }
                if expr_uses_pivots(&rule.f1) {
                    return true;
                }
            }
            dv::DvKind::Custom => {
                if expr_uses_pivots(&rule.f1) {
                    return true;
                }
            }
            dv::DvKind::Whole
            | dv::DvKind::Decimal
            | dv::DvKind::Date
            | dv::DvKind::Time
            | dv::DvKind::TextLength => {
                if expr_uses_pivots(&rule.f1)
                    || (rule.op.needs_pair() && expr_uses_pivots(&rule.f2))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn validation_scope_fingerprint(wb: &Workbook, si: usize, cross_sheet: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    cross_sheet.hash(&mut h);
    si.hash(&mut h);
    wb.sheets.len().hash(&mut h);
    wb.date_system.is_1904().hash(&mut h);
    wb.precision_as_displayed.hash(&mut h);
    if cross_sheet {
        wb.path.hash(&mut h);
    }
    if let Some(sh) = wb.sheets.get(si) {
        sh.identity.hash(&mut h);
        sh.name.hash(&mut h);
        sh.coordinate_revision().hash(&mut h);
        sh.display_style_revision().hash(&mut h);
        sh.hidden_rows.revision().hash(&mut h);
        sh.hidden_rows_user.revision().hash(&mut h);
        sh.hidden_cols.revision().hash(&mut h);
        sh.rows.zero_size_revision().hash(&mut h);
        sh.dv.hash(&mut h);
        sh.tables.len().hash(&mut h);
        for t in &sh.tables {
            t.name.hash(&mut h);
            t.display.hash(&mut h);
            t.range.hash(&mut h);
            t.header_row.hash(&mut h);
            t.totals_row.hash(&mut h);
            t.columns.hash(&mut h);
        }
    }
    h.finish()
}

impl SheetApp {
    pub(super) fn replace_validation_rule(&mut self, rect: (u32, u32, u32, u32),
                                          rule: Option<dv::DataValidation>) -> bool {
        self.replace_validation_rules_labeled(&[rect], rule, "设置数据验证")
    }

    pub(crate) fn replace_validation_rule_checked(
        &mut self,
        rect: (u32, u32, u32, u32),
        rule: Option<dv::DataValidation>,
    ) -> Result<bool, String> {
        self.try_replace_validation_rules(&[rect], rule, "设置数据验证", None).map_err(|()| {
            if self.status.is_empty() {
                "无法更改数据验证".into()
            } else {
                self.status.clone()
            }
        })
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
        // An accepted unchanged rule still permits an explicitly requested
        // multiselect export. The checked caller needs the actual change bit.
        let setting = rule.is_some();
        self.try_replace_validation_rules(rects, rule, set_label, None)
            .is_ok_and(|changed| changed || setting)
    }

    pub(super) fn replace_dialog_validation_rules(
        &mut self,
        rects: &[(u32, u32, u32, u32)],
        rule: Option<dv::DataValidation>,
        source: &dv::DataValidation,
    ) -> bool {
        let setting = rule.is_some();
        self.try_replace_validation_rules(rects, rule, "设置数据验证", Some(source))
            .is_ok_and(|changed| changed || setting)
    }
    fn try_replace_validation_rules(
        &mut self,
        rects: &[(u32, u32, u32, u32)],
        rule: Option<dv::DataValidation>,
        set_label: &str,
        source: Option<&dv::DataValidation>,
    ) -> Result<bool, ()> {
        let clean_rects = disjoint_rects(rects);
        if clean_rects.is_empty() || !self.can_paste_validations(true) {
            return Err(());
        }
        let room_original = self.room_paste_original(true);
        let si = self.sheet_idx;
        let mut after_dv =
            crate::clipboard::CopiedValidations::outside_selection(self.wb.sheet(si), &clean_rects);
        let label = if let Some(mut rule) = rule {
            if let Some(original) = source.filter(|s| s.kind == rule.kind) {
                // Rebase only unchanged bounds. Text newly entered in the dialog already
                // belongs to the selection. Explicit "apply to same" keeps its original ranges.
                rule.ranges.clear();
                let parts = clean_rects.iter().map(|&rect| {
                    let cell = (rect.0, rect.1);
                    let from = original.ranges.iter()
                        .find(|&&(r, c, end_r, end_c)| r <= rect.0 && rect.0 <= end_r && c <= rect.1 && rect.1 <= end_c)
                        .map_or(cell, |&(r, c, ..)| (r, c));
                    (from, rect)
                });
                after_dv.extend(dv::reanchored_validations(&rule, original, parts));
            } else {
                rule.ranges = clean_rects.clone();
                after_dv.push(rule);
            }
            set_label
        } else {
            "清除数据验证"
        };
        let edit = self.wb.replace_rule_sets(si, None, Some(after_dv));
        if edit.dv.is_none() {
            return Ok(false);
        }
        if let Some(original) = room_original {
            let submitted = self.submit_room_paste(original, false, false);
            if submitted {
                self.editor.last_fill = None;
            }
            return if submitted { Ok(true) } else { Err(()) };
        }
        self.editor.last_fill = None;
        self.caches.invalid_gen = u64::MAX;
        self.commit_meta_tx(
            label,
            (si, clean_rects[0].0, clean_rects[0].1),
            edit,
            sheetcore::tx::RecalcScope::None,
            false,
            Vec::new(),
        );
        self.invalidate_render_caches_with(crate::grid_render_cache::RenderCacheInvalidation::DV);
        Ok(true)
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
            false,
            Vec::new(),
        );
        self.invalidate_render_caches_with(crate::grid_render_cache::RenderCacheInvalidation::DV);
        true
    }

    /// Resolve the affected metadata before authorizing either change. Single-kind
    /// selections keep the existing room and compatibility paths.
    pub(crate) fn clear_selected_rules(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let rects = disjoint_rects(&self.sel_rects());
        let si = self.sheet_idx;
        let intersects = |&(r, c, s, t): &(u32, u32, u32, u32)| {
            rects
                .iter()
                .any(|&(a, b, x, y)| r <= x && c <= y && s >= a && t >= b)
        };
        let sh = self.wb.sheet(si);
        let cf = sh.cf.blocks.iter().any(|b| b.ranges.iter().any(intersects));
        let dv = sh.dv.iter().any(|b| b.ranges.iter().any(intersects));
        match (cf, dv) {
            (false, false) => {
                self.status = "所选范围没有条件格式或数据验证".into();
                return;
            }
            (true, false) => {
                self.clear_cf();
                return;
            }
            (false, true) => {
                if self.clear_validation_rects(&rects) && self.net.is_none() {
                    self.status = "已清除所选范围的数据验证".into();
                }
                return;
            }
            (true, true) => {}
        }
        let label = "清除条件格式与数据验证";
        if self.waiting_for_shared_snapshot()
            || self.prot_denied(sheetcore::protection::ProtOp::FormatCells, label)
            || !self.can_paste_validations(true)
        {
            return;
        }
        if self.doc.collab.room_lost
            || self
                .net
                .as_ref()
                .is_some_and(|net| !net.supports_conditional_paste())
        {
            self.set_status_warn("当前协作会话不支持同时清除两类规则，未修改");
            return;
        }
        let original = self.room_paste_original(true);
        let sheet = self.wb.sheet(si);
        let mut cf = sheet.cf.clone();
        Self::subtract_cf_selection(&mut cf, &rects);
        let dv = crate::clipboard::CopiedValidations::outside_selection(sheet, &rects);
        let edit = self.wb.replace_rule_sets(si, Some(cf), Some(dv));
        if let Some(original) = original {
            if self.submit_room_paste(original, false, false) {
                self.editor.last_fill = None;
            }
            return;
        }
        self.editor.last_fill = None;
        self.caches.invalid_gen = u64::MAX;
        self.commit_meta_tx(
            label,
            (si, self.sel.0, self.sel.1),
            edit,
            sheetcore::tx::RecalcScope::None,
            false,
            Vec::new(),
        );
        self.invalidate_render_caches_with(crate::grid_render_cache::RenderCacheInvalidation::DV);
        self.invalidate_render_caches_with(crate::grid_render_cache::RenderCacheInvalidation::CF);
        self.status = "已清除所选范围的条件格式与数据验证".into();
    }

    pub(super) fn validation_generation(&mut self) -> u64 {
        // 仅当当前活动表的数据验证规则含跨表引用（`!` / `INDIRECT` / 命名区域 / 跨表 ListObject）时
        // 才追踪全工作簿修订；纯当前表规则仅追踪活动表 `(identity, cell_revision())` 与当前表 DV 指纹，
        // 避免编辑无关工作表频繁触发后台圈释无效数据重算。
        let cross_sheet = sheet_dv_may_reference_other_sheets(&self.wb, self.sheet_idx);
        let doc_gen_key = if cross_sheet { self.doc_gen } else { 0 };
        let scope_fp = validation_scope_fingerprint(&self.wb, self.sheet_idx, cross_sheet);
        let sheet_revs_changed = if cross_sheet {
            self.caches
                .validation_cells
                .iter()
                .copied()
                .ne(self.wb.sheets.iter().map(|s| (s.identity, s.cell_revision())))
        } else {
            let active = self.wb.sheet(self.sheet_idx);
            let cur = (active.identity, active.cell_revision());
            self.caches.validation_cells.as_slice() != [cur]
        };
        if self.caches.validation_doc_gen != doc_gen_key
            || self.caches.validation_scope_fp != scope_fp
            || sheet_revs_changed
        {
            self.caches.validation_doc_gen = doc_gen_key;
            self.caches.validation_scope_fp = scope_fp;
            self.caches.validation_cells.clear();
            if cross_sheet {
                self.caches
                    .validation_cells
                    .extend(self.wb.sheets.iter().map(|s| (s.identity, s.cell_revision())));
            } else {
                let active = self.wb.sheet(self.sheet_idx);
                self.caches
                    .validation_cells
                    .push((active.identity, active.cell_revision()));
            }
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
        let cross_sheet = sheet_dv_may_reference_other_sheets(&self.wb, self.sheet_idx);
        let include_pivots = sheet_dv_uses_pivots(&self.wb, self.sheet_idx);
        let wb = self.wb.clone_for_validation_with_pivots(
            self.sheet_idx,
            cross_sheet,
            include_pivots,
        );
        let si = self.sheet_idx;
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        self.caches.invalid_job = Some(InvalidJob { view, generation, cancel: cancel.clone(), rx });
        let wake = ctx.clone();
        crate::bg_gate::spawn_named("cellan-validation", move || {
            let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
            if let Some(result) = find_invalid(&wb, si, &cancel) { let _ = tx.send(result); }
            drop(tx);
            wake.request_repaint();
        });
    }

    // =========================================================================
    // Multi-Level Cascading Dropdown Wizard, Fuzzy Search & Stale-Child Clear
    // =========================================================================

    pub(crate) fn open_cascade_dv_wizard(&mut self) {
        self.interaction.dv_open = None;
        self.dialogs.data.dv_edit = None;
        let rect = self.sel_rect();
        self.dialogs.data.cascade_dv_wizard = Some(crate::cascade_dv_ui::open_state(
            &self.wb,
            self.doc_uid,
            self.sheet_idx,
            rect,
        ));
    }

    pub(crate) fn draw_cascade_dv_wizard(&mut self, ctx: &egui::Context) {
        let Some(mut state) = self.dialogs.data.cascade_dv_wizard.take() else {
            return;
        };
        if state.doc_uid != self.doc_uid {
            return;
        }
        let in_collab = self.net.is_some() || self.doc.collab.room_lost;
        let action = crate::cascade_dv_ui::show_wizard_window(ctx, &mut state, &self.wb, in_collab);
        match action {
            crate::cascade_dv_ui::CascadeWizardAction::None => {
                self.dialogs.data.cascade_dv_wizard = Some(state);
            }
            crate::cascade_dv_ui::CascadeWizardAction::Close => {}
            crate::cascade_dv_ui::CascadeWizardAction::Apply { intent, preview } => {
                if self.net.is_some() || self.doc.collab.room_lost {
                    state.submit_error = Some(
                        "多级联动向导暂不支持在实时协作房间内应用，请退出协作后重试".into(),
                    );
                    self.status = "多级联动向导暂不支持在实时协作房间内应用".into();
                    self.dialogs.data.cascade_dv_wizard = Some(state);
                    return;
                }
                match self.execute_cascade_validation_tx(intent) {
                    Ok(()) => {
                        self.editor.last_fill = None;
                        self.caches.invalid_gen = u64::MAX;
                        self.invalidate_render_caches_with(
                            crate::grid_render_cache::RenderCacheInvalidation::DV,
                        );
                        let levels = if preview.level3_formula.is_some() { 3 } else { 2 };
                        self.status = format!(
                            "已应用 {levels} 级联动下拉（生成 {} 个定义名称）",
                            preview.defined_name_count
                        );
                    }
                    Err(err) => {
                        state.submit_error = Some(err.clone());
                        self.status = err;
                        self.dialogs.data.cascade_dv_wizard = Some(state);
                    }
                }
            }
        }
    }

    /// Return a friendly hint when opening a cascade dropdown whose upstream parent is empty.
    pub(crate) fn dv_open_blank_parent_hint(&self, r: u32, c: u32) -> Option<&'static str> {
        let sh = self.wb.sheet(self.sheet_idx);
        let dv = dv::find(&sh.dv, r, c)?;
        sheetcore::cascade_dv::is_cascade_blank_parent(&self.wb, self.sheet_idx, dv, r, c)
            .then_some("请先选择上级下拉选项")
    }

    /// Whether `raw`, typed into a cascade parent, is one of its options but would read
    /// differently as a number (`001`, `80%`, a date). Children look up the option text, so it is
    /// stored as text, as when it is picked from the dropdown.
    pub(crate) fn typed_cascade_option(&self, r: u32, c: u32, raw: &str) -> bool {
        self.typed_cascade_option_on(self.sheet_idx, r, c, raw)
    }

    pub(crate) fn typed_cascade_option_on(&self, si: usize, r: u32, c: u32, raw: &str) -> bool {
        let sheet = self.wb.sheet(si);
        let Some(rule) = dv::find(&sheet.dv, r, c) else {
            return false;
        };
        if rule.kind != dv::DvKind::List || rule.multi_select || raw.is_empty() {
            return false;
        }
        let format = &self.wb.styles.get(sheet.style_of(r, c)).format;
        let parsed = sheetcore::input_parse::parse_cell_input(raw, format, self.wb.date_system).value;
        !matches!(parsed, Value::Text(_))
            && !parsed.with_display_str(|s| s == raw)
            && sheetcore::cascade_dv::is_cascade_parent_cell(&self.wb, si, r, c)
            && dv::cached_list_set_wb(&self.wb, si, rule, r, c).is_some_and(|set| set.contains(raw))
    }

    fn plan_cascade_clear(
        &mut self,
        si: usize,
        changes: &[(u32, u32, Value)],
        label: &str,
    ) -> (Vec<(u32, u32)>, usize) {
        use sheetcore::cascade_dv::{CascadePreview, ParentChanges};
        let Some(preview) = CascadePreview::new(&self.wb, si, ParentChanges::Values(changes))
        else {
            return Default::default();
        };
        let status = self.status.clone();
        let planned = preview.plan(|r, c| {
            let req =
                crate::tx_exec::AccessRequirements::for_sheet(si).with_content_rect((r, c, r, c));
            self.preflight_access(&req, label).is_ok()
        });
        self.status = status;
        planned
    }

    /// Commit a single cell edit together with auto-clearing any stale downstream cascade cells
    /// in ONE atomic single-step transaction (preserving sheet protection & collab locks).
    /// `style` is the format derived from the typed input, which needs no format permission.
    /// Returns `Ok((cleared_count, skipped_locked_count))` on commit.
    pub(crate) fn commit_single_cell_with_cascade_clear(
        &mut self,
        r: u32,
        c: u32,
        cell: sheetcore::Cell,
        style: Option<u16>,
        label: &str,
    ) -> Result<(usize, usize), ()> {
        let si = self.sheet_idx;
        let new_parent =
            sheetcore::cascade_dv::preview_cell_value_for_cascade(&self.wb, si, r, c, &cell);
        let (stale, skipped_locked) = new_parent
            .map(|v| self.plan_cascade_clear(si, &[(r, c, v)], label))
            .unwrap_or_default();
        let mut writes = vec![sheetcore::tx::CellWrite::cell(r, c, cell)];
        let cleared = stale.len();
        writes.extend(
            stale
                .into_iter()
                .map(|(sr, sc)| sheetcore::tx::CellWrite::cell(sr, sc, sheetcore::Cell::default())),
        );
        let intent = sheetcore::tx::CellBatchIntent::new(si, writes);
        match self.execute_typed_cell_batch(intent, style, label, (si, r, c)) {
            Ok(_) => Ok((cleared, skipped_locked)),
            Err(_) => Err(()),
        }
    }

    /// Commit multiple cleared cells (e.g. Delete key) plus any transitively invalidated cascade
    /// child cells in ONE atomic single-step transaction.
    pub(crate) fn clear_cells_with_cascade_clear(&mut self, coords: &[(u32, u32)]) -> bool {
        let si = self.sheet_idx;
        if coords.is_empty()
            || !self
                .wb
                .sheet(si)
                .dv
                .iter()
                .any(|d| d.cascade_clear && d.kind == dv::DvKind::List)
        {
            return false;
        }
        let proposed: Vec<(u32, u32, Value)> = coords
            .iter()
            .map(|&(r, c)| (r, c, Value::Empty))
            .collect();
        let (stale, skipped_locked) = self.plan_cascade_clear(si, &proposed, "清除单元格");
        if coords.iter().chain(stale.iter()).any(|&(r, c)| {
            crate::table_growth::includes_header(self.wb.sheet(si), (r, c, r, c))
        }) {
            self.status = crate::table_growth::header_edit_notice();
            return true;
        }
        if stale.is_empty() && skipped_locked == 0 {
            return false;
        }
        let mut writes: Vec<sheetcore::tx::CellWrite> = coords
            .iter()
            .map(|&(r, c)| sheetcore::tx::CellWrite::cell(r, c, sheetcore::Cell::default()))
            .collect();
        let cleared_children = stale.len();
        writes.extend(
            stale
                .into_iter()
                .map(|(sr, sc)| sheetcore::tx::CellWrite::cell(sr, sc, sheetcore::Cell::default())),
        );
        let anchor = coords[0];
        let intent = sheetcore::tx::CellBatchIntent::new(si, writes);
        if self
            .execute_cell_batch_edit(intent, "清除内容", (si, anchor.0, anchor.1))
            .is_ok()
        {
            if skipped_locked > 0 {
                self.status = format!(
                    "已清除所选内容并自动清空 {cleared_children} 个失效下级（另有 {skipped_locked} 个下级受保护或被他人锁定未清空）"
                );
            } else if cleared_children > 0 {
                self.status = format!("已清除所选内容并自动清空 {cleared_children} 个失效下级");
            }
            return true;
        }
        false
    }

    pub(crate) fn dv_encode_selection<'a>(&self, items: impl IntoIterator<Item = &'a str>) -> Result<String, &'static str> {
        dv::encode_selected_for_grid(items, crate::doc_io::xls_bounds_guard::enforces_xls_grid_bounds(&self.wb))
            .ok_or("多选文本超过旧版 .xls 的 32767 个 UTF-16 码元，请减少选项或另存为 .xlsx")
    }

    /// Multi-select dropdown toolbar: select all currently filtered visible items while preserving
    /// any already-checked items that are temporarily hidden by the active search filter.
    pub(crate) fn dv_apply_multi_select_matched(&mut self, dr: u32, dc: u32) -> bool {
        let si = self.sheet_idx;
        let Some(rule) = dv::find(&self.wb.sheet(si).dv, dr, dc).cloned() else {
            return false;
        };
        if rule.kind != dv::DvKind::List || !rule.multi_select {
            return false;
        }
        let Some(source) = dv::cached_list_set_wb(&self.wb, si, &rule, dr, dc) else {
            self.status = "列表来源已失效，请检查数据验证规则".into();
            return false;
        };
        let old = self.wb.display_cell(si, dr, dc);
        let items = dv::selected_items(&old);
        let mut seen = std::collections::HashSet::new();
        let mut added = 0usize;
        let prior = items.iter().map(|s| (false, s.as_str()));
        let visible = (0..self.dv_item_count()).map(|idx| (true, self.dv_item_at(idx).as_str()));
        let selected = prior.chain(visible).filter_map(|(new, s)| {
            if s.is_empty() || !source.contains(s) || !seen.insert(s) { return None; }
            added += usize::from(new);
            Some(s)
        });
        let encoded = match self.dv_encode_selection(selected) {
            Ok(text) => text,
            Err(msg) => { self.status = msg.into(); return false; }
        };
        if added == 0 {
            self.status = "当前匹配项已全部选中".into();
            return false;
        }
        let cell = sheetcore::Cell {
            value: if encoded.is_empty() {
                Value::Empty
            } else {
                Value::Text(encoded.into())
            },
            formula: None,
        };
        match self.commit_single_cell_with_cascade_clear(dr, dc, cell, None, "多选全选匹配项") {
            Ok((cleared, _)) => {
                self.status = if cleared > 0 {
                    format!("已追加勾选 {added} 个匹配项（自动清空 {cleared} 个失效下级）")
                } else {
                    format!("已追加勾选 {added} 个匹配项")
                };
                true
            }
            Err(()) => false,
        }
    }

    /// Multi-select dropdown toolbar: clear all checked items (respecting `allow_blank`).
    pub(crate) fn dv_apply_multi_select_clear(&mut self, dr: u32, dc: u32) -> bool {
        let si = self.sheet_idx;
        let Some(rule) = dv::find(&self.wb.sheet(si).dv, dr, dc).cloned() else {
            return false;
        };
        if rule.kind != dv::DvKind::List || !rule.multi_select {
            return false;
        }
        if !rule.allow_blank {
            self.status = "此列表至少需要选中一项".into();
            return false;
        }
        if self.wb.display_cell(si, dr, dc).is_empty() {
            return false;
        }
        match self.commit_single_cell_with_cascade_clear(
            dr,
            dc,
            sheetcore::Cell::default(),
            None,
            "清空多选值",
        ) {
            Ok((cleared, _)) => {
                self.status = if cleared > 0 {
                    format!("已清空多选内容并自动清空 {cleared} 个失效下级")
                } else {
                    "已清空多选内容".into()
                };
                true
            }
            Err(()) => false,
        }
    }
}

/// Ranked case-insensitive dropdown search (Tier 1 exact/prefix -> Tier 2 substring ->
/// Tier 3 space-separated multi-token AND / ordered subsequence fuzzy match).
pub(crate) fn dv_fuzzy_matching_indices(items: &[String], query: &str) -> Vec<usize> {
    let q_trim = query.trim();
    if q_trim.is_empty() {
        return (0..items.len()).collect();
    }
    let q_lower = q_trim.to_lowercase();
    let tokens: Vec<&str> = q_lower.split_whitespace().collect();
    let q_chars: Vec<char> = q_lower.chars().filter(|c| !c.is_whitespace()).collect();

    let mut tier1_prefix = Vec::new();
    let mut tier2_substr = Vec::new();
    let mut tier3_fuzzy = Vec::new();

    for (idx, item) in items.iter().enumerate() {
        let lower = item.to_lowercase();
        if lower.starts_with(&q_lower) {
            tier1_prefix.push(idx);
        } else if lower.contains(&q_lower) {
            tier2_substr.push(idx);
        } else if tokens.len() > 1 && tokens.iter().all(|tok| lower.contains(tok)) {
            tier3_fuzzy.push(idx);
        } else if q_chars.len() >= 2 && is_subsequence(&lower, &q_chars) {
            tier3_fuzzy.push(idx);
        }
    }

    let mut out =
        Vec::with_capacity(tier1_prefix.len() + tier2_substr.len() + tier3_fuzzy.len());
    out.extend(tier1_prefix);
    out.extend(tier2_substr);
    out.extend(tier3_fuzzy);
    out
}

fn is_subsequence(haystack: &str, needle: &[char]) -> bool {
    let mut ni = 0usize;
    for ch in haystack.chars() {
        if ch == needle[ni] {
            ni += 1;
            if ni == needle.len() {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod encoded_selection_tests {
    use crate::{SheetApp, test_env::TestEnv};
    use sheetcore::{
        Cell, Value, Workbook,
        dv::{self, DataValidation, DvKind},
        xlsx,
    };

    fn dropdown(book: Workbook, rows: &[String], prior: &str) -> Box<SheetApp> {
        let mut a = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.local_history = false;
        a.wb = book;
        let sh = a.wb.sheet_mut(0);
        for (i, item) in rows.iter().enumerate() {
            sh.set(i as u32, 0, Cell { value: Value::text(item.as_str()), formula: None });
        }
        sh.dv.push(DataValidation {
            ranges: vec![(0, 1, 0, 1)],
            kind: DvKind::List,
            multi_select: true,
            f1: format!("=$A$1:$A${}", rows.len()),
            ..Default::default()
        });
        sh.dv_dirty = true;
        if !prior.is_empty() {
            sh.set(0, 1, Cell { value: Value::text(prior), formula: None });
        }
        a.sel = (0, 1);
        a.sel_end = a.sel;
        a.dv_open_for_selection();
        a
    }

    #[test]
    fn multi_select_counts_encoded_units_for_all_and_one_with_the_same_source() {
        let env = TestEnv::new("multi-select-encoded");
        env.sc("SC_AUTO_SHARE", "0");
        let path = env.path("plain.xls");
        let mut seed = Workbook::new_blank();
        seed.sheet_mut(0).set(0, 2, Cell { value: Value::Number(88.), formula: None });
        sheetcore::xls_write::write(&path, &seed).unwrap();
        let raw = std::fs::read(&path).unwrap();
        for legacy in [false, true] {
            for (n, escaped, tail, expected) in [
                (3_276, false, "", 32_758),
                (3_276, false, "1234567😃", 32_767),
                (3_277, false, "", 32_768),
                (3_276, false, "12345678😃", 32_768),
                (3_276, true, "", 36_034),
                (5_000, false, "", 49_998),
            ] {
                let mut rows: Vec<_> = (1..=n)
                    .map(|i| {
                        if !escaped {
                            format!("item{i:04}")
                        } else if i % 2 == 0 {
                            format!("ia;d{i:04}")
                        } else {
                            format!("ia\\d{i:04}")
                        }
                    })
                    .collect();
                rows.last_mut().unwrap().push_str(tail);
                let old = dv::encode_selected(rows[..rows.len() - 1].to_vec());
                let all = dv::encode_selected(rows.clone());
                assert_eq!(all.encode_utf16().count(), expected);
                for single in [false, true] {
                    if single && old.encode_utf16().count() > 32_767 {
                        continue;
                    }
                    let prior = if single { old.as_str() } else { "" };
                    let book = if legacy { xlsx::load(&path).unwrap() } else { Workbook::new_blank() };
                    let mut a = dropdown(book, &rows, prior);
                    assert_eq!(a.dv_item_count(), rows.len());
                    let depth = a.undo.depth();
                    let dirty = a.wb.dirty;
                    let accepted = if single {
                        a.dv_pick_apply(0, 1, rows.last().unwrap())
                    } else {
                        a.dv_apply_multi_select_matched(0, 1)
                    };
                    let result = a.wb.display_cell(0, 0, 1);
                    if legacy && expected > 32_767 {
                        assert!(!accepted && !a.status.is_empty());
                        assert_eq!(result, prior);
                        assert_eq!((a.undo.depth(), a.wb.dirty), (depth, dirty));
                    } else {
                        assert!(accepted, "{}", a.status);
                        assert_eq!(result, all);
                        assert_eq!(dv::selected_items(&result), rows);
                        assert_eq!(a.undo.depth().0, depth.0 + 1);
                        if legacy && !single && expected == 32_758 {
                            // 长度可表示和多选规则可导出是两个独立条件。
                            let copy = env.path("multi-rule.xls");
                            assert!(sheetcore::xls_write::compatibility_warnings(&a.wb)
                                .iter().any(|line| line.contains("数据验证")));
                            let err = sheetcore::xls_write::write(&copy, &a.wb).unwrap_err();
                            assert!(format!("{err:#}").contains("数据验证"));
                            assert!(!copy.exists());
                            let mut text_only = a.wb.clone();
                            text_only.sheet_mut(0).dv.clear();
                            sheetcore::xls_write::write(&copy, &text_only).unwrap();
                            assert_eq!(xlsx::load(&copy).unwrap().display_cell(0, 0, 1), all);
                        }
                        if !legacy && !single {
                            let x = env.path(&format!("long-{n}-{escaped}-{expected}.xlsx"));
                            xlsx::save_atomic(&x, &a.wb).unwrap();
                            assert_eq!(xlsx::load(&x).unwrap().display_cell(0, 0, 1), all);
                        }
                        a.do_undo_now(false);
                        assert_eq!(a.wb.display_cell(0, 0, 1), prior);
                    }
                    assert_eq!(std::fs::read(&path).unwrap(), raw);
                }
            }
        }
    }

    #[test]
    fn matching_all_preserves_a_filtered_out_selection_and_eliminates_duplicates() {
        let env = TestEnv::new("multi-select-visible");
        env.sc("SC_AUTO_SHARE", "0");
        let rows = ["other", "取;一", "取\\二", "取;一"].map(str::to_owned);
        let mut a = dropdown(Workbook::new_blank(), &rows, "other");
        a.interaction.dv_query = "取".into();
        a.refresh_dv_filter();
        assert!(a.dv_item_count() >= 2);
        assert!(a.dv_apply_multi_select_matched(0, 1));
        assert_eq!(a.wb.display_cell(0, 0, 1), "other; 取\\;一; 取\\\\二");
        let depth = a.undo.depth();
        assert!(!a.dv_apply_multi_select_matched(0, 1));
        assert_eq!(a.undo.depth(), depth);
        a.do_undo_now(false);
        assert_eq!(a.wb.display_cell(0, 0, 1), "other");
    }
}
