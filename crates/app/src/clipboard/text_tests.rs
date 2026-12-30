//! 同一段外来文字从各个粘贴入口进来，结果必须一致；目标格的格式决定保留原文还是转成数字。

use crate::SheetApp;
use crate::office_clipboard::{RichClipboard, convert_block, parse_html};
use crate::test_env::TestEnv;
use crate::wps_menus::PasteMode;
use eframe::egui;
use sheetcore::Value;
use sheetcore::model::DateSystem;
use sheetcore::style::CellStyle;

const ID: &str = "110101199003078515";
/// 证件号、编号、金额、百分比、日期
const ROW: &str = "110101199003078515\t00123\t1,234.50\t12.5%\t2026/12/1";

fn new_app() -> Box<SheetApp> {
    SheetApp::new_with_context(&egui::Context::default(), None)
}

fn date(y: i32, m: u32, d: u32) -> f64 {
    sheetcore::formula::date_to_serial_in(DateSystem::D1900, y, m, d).unwrap()
}

fn text(t: &str) -> Value {
    Value::Text(t.into())
}

fn format_at(app: &SheetApp, r: u32, c: u32) -> String {
    let sheet = app.wb.sheet(app.sheet_idx);
    app.wb.styles.get(sheet.style_of(r, c)).format.clone()
}

fn set_format(app: &mut SheetApp, r: u32, c: u32, format: &str) {
    let id = app.wb.styles.intern(CellStyle { format: format.into(), ..Default::default() });
    app.wb.sheet_mut(0).set_style(r, c, id);
}

/// `ROW` 落在常规格里的样子。
#[track_caller]
fn assert_row(app: &SheetApp, r: u32, c: u32, entry: &str) {
    let sheet = app.wb.sheet(0);
    let expected = [
        (text(ID), ""),
        (text("00123"), ""),
        (Value::Number(1234.5), "#,##0.00"),
        (Value::Number(0.125), "0.0%"),
        (Value::Number(date(2026, 12, 1)), "yyyy/mm/dd"),
    ];
    for (i, (value, format)) in expected.into_iter().enumerate() {
        let col = c + i as u32;
        assert_eq!(sheet.value(r, col), value, "{entry}：第 {i} 列的值");
        assert_eq!(format_at(app, r, col), format, "{entry}：第 {i} 列的格式");
    }
}

fn html_row() -> String {
    let cells: String = ROW.split('\t').map(|t| format!("<td>{t}</td>")).collect();
    format!("<table><tr>{cells}</tr></table>")
}

#[test]
fn every_paste_entry_reads_the_same_text_the_same_way() {
    let _env = TestEnv::new("clip-text-entries");
    let ctx = egui::Context::default();

    let mut app = new_app();
    app.clip_paste(false, Some(ROW.into()));
    assert_row(&app, 0, 0, "粘贴纯文本");
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(format_at(&app, 0, 4), "", "撤销要连格式一起恢复");
    app.do_undo(true);
    assert_row(&app, 0, 0, "重做");

    let mut app = new_app();
    app.clip_paste(true, Some(ROW.into()));
    assert_row(&app, 0, 0, "只粘贴数值");

    let mut app = new_app();
    assert!(app.paste_office_block(&parse_html(&html_row())));
    assert_row(&app, 0, 0, "粘贴网页表格");

    for (entry, html) in [("纯文本", false), ("网页表格", true)] {
        let source = || (!html).then(|| ROW.to_string());
        let rich = || html.then(|| RichClipboard::Block(parse_html(&html_row())));
        for mode in [PasteMode::Values, PasteMode::ValuesNumFmt, PasteMode::Formulas] {
            let mut app = new_app();
            app.apply_wps_paste_variant_rich(mode, source(), rich());
            assert_row(&app, 0, 0, &format!("粘贴选项 {entry}"));
        }
        let mut app = new_app();
        app.paste_values_visible_ext(source(), rich());
        assert_row(&app, 0, 0, &format!("粘贴值到可见单元格 {entry}"));

        for kind in [0, 1] {
            let mut app = new_app();
            app.dialogs.cell_sheet.ps_kind = kind;
            app.paste_special_apply_rich(&ctx, source(), rich());
            assert_row(&app, 0, 0, &format!("选择性粘贴 {kind} {entry}"));
        }
    }
}

#[test]
fn multi_selection_paste_uses_the_same_rule() {
    let _env = TestEnv::new("clip-text-multi");
    for html in [false, true] {
        let mut app = new_app();
        (app.sel, app.sel_end) = ((0, 0), (0, 4));
        app.doc.view.extra_sel = vec![(5, 0, 5, 4)];
        app.doc.view.bump_extra_sel_rev();
        if html {
            assert!(app.paste_office_block(&parse_html(&html_row())));
        } else {
            app.clip_paste(false, Some(ROW.into()));
        }
        assert_row(&app, 0, 0, "多选区第一块");
        assert_row(&app, 5, 0, "多选区第二块");
    }
}

#[test]
fn text_formatted_targets_keep_the_source_text() {
    let _env = TestEnv::new("clip-text-targets");
    let sources = ["1.10", "2026/12/1", "12.5%", "1e5", "123", "=1+1", "TRUE"];
    for values_only in [false, true] {
        let mut app = new_app();
        for c in 0..sources.len() as u32 {
            set_format(&mut app, 0, c, "@");
        }
        app.clip_paste(values_only, Some(sources.join("\t")));
        for (c, raw) in sources.iter().enumerate() {
            let cell = app.wb.sheet(0).get(0, c as u32).unwrap().into_owned();
            assert_eq!(cell.value, text(raw), "{raw}");
            assert!(cell.formula.is_none(), "{raw}");
            assert_eq!(format_at(&app, 0, c as u32), "@");
        }
    }
    // 只粘贴数值时，网页表格也要看目标格
    let mut app = new_app();
    set_format(&mut app, 0, 0, "@");
    let block = parse_html("<table><tr><td>2026/12/1</td></tr></table>");
    app.apply_wps_paste_variant_rich(PasteMode::Values, None, Some(RichClipboard::Block(block)));
    assert_eq!(app.wb.sheet(0).value(0, 0), text("2026/12/1"));
}

#[test]
fn existing_number_formats_survive_except_for_dates() {
    let _env = TestEnv::new("clip-text-existing-format");
    let mut app = new_app();
    for c in 0..3 {
        set_format(&mut app, 0, c, "0.00");
    }
    app.clip_paste(false, Some("1,234.5\t12%\t2026-12-01".into()));
    assert_eq!(format_at(&app, 0, 0), "0.00");
    assert_eq!(format_at(&app, 0, 1), "0.00");
    assert_eq!(format_at(&app, 0, 2), "yyyy-mm-dd");
}

#[test]
fn switching_paste_options_keeps_text_rules() {
    let _env = TestEnv::new("clip-text-options");
    let mut app = new_app();
    set_format(&mut app, 0, 0, "@");
    app.clip_paste(false, Some("2026/12/1\t2026/12/1".into()));
    for mode in [1, 0, 2] {
        app.reapply_last_paste(mode);
        assert_eq!(app.wb.sheet(0).value(0, 0), text("2026/12/1"), "方式 {mode}");
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(date(2026, 12, 1)), "方式 {mode}");
        assert_eq!(format_at(&app, 0, 1), "yyyy/mm/dd", "方式 {mode}");
    }
    // 转置后第二格落到 A2，仍要带上日期格式
    app.reapply_last_paste(4);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(date(2026, 12, 1)));
    assert_eq!(format_at(&app, 1, 0), "yyyy/mm/dd");
}

#[test]
fn large_text_paste_uses_the_same_rule() {
    let _env = TestEnv::new("clip-text-cow");
    let rows = sheetcore::undo::COW_BATCH_THRESHOLD as u32 / 5 + 10;
    let mut app = new_app();
    app.wb.sheet_mut(0).set(0, 1, sheetcore::Cell { value: Value::Number(7.0), formula: None });
    set_format(&mut app, 1, 0, "@");
    app.clip_paste(false, Some(vec![ROW; rows as usize].join("\n")));
    if app.clipboard.bg_paste.is_some() {
        for _ in 0..2_000 {
            app.poll_background_paste();
            if app.clipboard.bg_paste.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    assert_row(&app, 0, 0, "大块第一行");
    assert_row(&app, rows - 1, 0, "大块最后一行");
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(rows - 1, 4), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(7.0));
    assert_eq!(format_at(&app, 0, 4), "");
}

#[test]
fn protected_sheets_keep_dates_readable_without_format_permission() {
    let _env = TestEnv::new("clip-text-protected");
    for visible in [false, true] {
        let mut app = new_app();
        let open = app.wb.styles.intern(CellStyle { locked: false, ..Default::default() });
        for c in 0..2 {
            app.wb.sheet_mut(0).set_style(0, c, open);
        }
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection {
            sheet: true,
            ..Default::default()
        });
        let source = Some("2026/12/1\t1,234.5".to_string());
        if visible {
            app.paste_values_visible_ext(source, None);
        } else {
            app.clip_paste(false, source);
        }
        assert_eq!(app.wb.sheet(0).value(0, 0), text("2026/12/1"), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(1234.5));
        assert_eq!(app.wb.sheet(0).style_of(0, 1), open, "没有格式权限就不能改格式");
    }
}

#[test]
fn declared_types_win_over_the_displayed_text() {
    let _env = TestEnv::new("clip-text-declared");
    let mut app = new_app();
    let html = concat!(
        "<table><tr>",
        "<td x:num=\"0.125\" style=\"mso-number-format:'0\\.0%'\">12.5%</td>",
        "<td x:str>00123</td>",
        "<td x:num=\"110101199003078515\">1.10E+17</td>",
        "<td style=\"mso-number-format:'\\@'\">1.10</td>",
        "<td style=\"mso-number-format:000000\">000123</td>",
        "<td x:num>42</td>",
        "</tr></table>"
    );
    assert!(app.paste_office_block(&parse_html(html)));
    let expected = [
        Value::Number(0.125),
        text("00123"),
        text(ID),
        text("1.10"),
        Value::Number(123.0),
        Value::Number(42.0),
    ];
    for (c, value) in expected.into_iter().enumerate() {
        assert_eq!(app.wb.sheet(0).value(0, c as u32), value, "第 {c} 列");
    }

    // Excel 写明类型时照单全收：文本不转换，日期带上格式，超过 15 位的数字不丢位
    let xml = format!(
        r#"<?xml version="1.0"?><Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
 xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet ss:Name="S"><Table><Row>
 <Cell><Data ss:Type="String">2026-12-01</Data></Cell>
 <Cell><Data ss:Type="DateTime">2026-12-01T00:00:00.000</Data></Cell>
 <Cell><Data ss:Type="Number">{ID}</Data></Cell>
 <Cell><Data ss:Type="Number">100000000000000000000</Data></Cell>
 </Row></Table></Worksheet></Workbook>"#
    );
    let mut app = new_app();
    assert!(app.paste_office_block(&convert_block(sheetcore::clipboard_xmlss::parse(&xml))));
    assert_eq!(app.wb.sheet(0).value(0, 0), text("2026-12-01"));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(date(2026, 12, 1)));
    assert_eq!(format_at(&app, 0, 1), "yyyy-mm-dd");
    assert_eq!(app.wb.sheet(0).value(0, 2), text(ID));
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(1e20));
}

#[test]
fn arithmetic_paste_reads_grouped_amounts_and_leaves_formats_alone() {
    let _env = TestEnv::new("clip-text-arithmetic");
    let mut app = new_app();
    app.wb.sheet_mut(0).set(0, 0, sheetcore::Cell { value: Value::Number(1.0), formula: None });
    set_format(&mut app, 0, 0, "0.00");
    app.dialogs.cell_sheet.ps_kind = 0;
    app.dialogs.cell_sheet.ps_op = 1;
    app.paste_special_apply_text(&egui::Context::default(), Some("1,234.5".into()));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1235.5));
    assert_eq!(format_at(&app, 0, 0), "0.00");
}

#[test]
fn replace_and_convert_never_shorten_codes() {
    let _env = TestEnv::new("clip-text-replace");
    let mut app = new_app();
    for (r, raw) in ["6222 0212 3456 7890 123", "0012-3456", "2026.12.1", "12 34"].iter().enumerate() {
        let cell = sheetcore::Cell { value: text(raw), formula: None };
        app.wb.sheet_mut(0).set(r as u32, 0, cell);
    }
    let replace = |app: &SheetApp, r: u32, needle: &str, with: &str| {
        let cell = app.wb.sheet(0).get(r, 0).unwrap().into_owned();
        crate::find_navigation::replacement(
            &app.wb, 0, r, 0, &cell, needle, &Default::default(), with, false,
        )
        .unwrap()
        .value
    };
    assert_eq!(replace(&app, 0, " ", ""), text("6222021234567890123"));
    assert_eq!(replace(&app, 1, "-", ""), text("00123456"));
    assert_eq!(replace(&app, 2, ".", "-"), text("2026-12-1"), "替换不改格式，日期不能变成五位数字");
    assert_eq!(replace(&app, 3, " ", ""), Value::Number(1234.0));

    app.wb.sheet_mut(0).set(0, 0, sheetcore::Cell { value: text(ID), formula: None });
    app.wb.sheet_mut(0).set(1, 0, sheetcore::Cell { value: text("00123"), formula: None });
    let converted = crate::small_dialogs::review_security::convert_text_cells_to_numbers(
        &mut *app,
        &[(0, 0), (1, 0)],
    );
    assert_eq!(converted, 1);
    assert_eq!(app.wb.sheet(0).value(0, 0), text(ID), "转换为数字不能丢掉末几位");
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(123.0));
}

#[test]
fn csv_import_follows_the_same_rule_and_respects_format_locks() {
    let env = TestEnv::new("clip-text-csv");
    let path = env.path("流水.csv");
    let line: Vec<String> = ROW.split('\t').map(|t| format!("\"{t}\"")).collect();
    std::fs::write(&path, line.join(",") + "\n").unwrap();

    let mut app = new_app();
    app.import_csv_from(&path);
    app.finish_csv_probe();
    assert_row(&app, 0, 0, "导入 CSV");
    app.refresh_import();
    app.finish_csv_probe();
    assert_row(&app, 0, 0, "刷新 CSV");
    app.do_undo(false);
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(0, 4), Value::Empty);
    assert_eq!(format_at(&app, 0, 4), "", "撤销要连格式一起恢复");

    // 协作房间里导入不改格式：金额是数字，日期看目标格能不能显示
    let mut app = new_app();
    app.net = Some(crate::net::host_for_test(91, "test", "csv-text", "test").0);
    app.doc.collab.peer = Some(sheetcore::sync::Peer::new(91));
    app.undo.set_site(91);
    app.import_csv_from(&path);
    app.finish_csv_probe();
    assert_eq!(app.wb.sheet(0).value(0, 0), text(ID), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(1234.5));
    assert_eq!(app.wb.sheet(0).value(0, 4), text("2026/12/1"));
    assert_eq!(format_at(&app, 0, 2), "");
    set_format(&mut app, 0, 4, "yyyy-mm-dd");
    app.refresh_import();
    app.finish_csv_probe();
    assert_eq!(app.wb.sheet(0).value(0, 4), Value::Number(date(2026, 12, 1)));

    // 后台准备期间样式变了，编号对不上就不能写入
    let mut app = new_app();
    app.import_csv_from(&path);
    set_format(&mut app, 9, 9, "0.000");
    app.finish_csv_probe();
    if app.wb.sheet(0).value(0, 0) == Value::Empty {
        assert!(app.status.contains("请重新操作"), "{}", app.status);
    } else {
        assert_row(&app, 0, 0, "导入期间改了别处的格式");
    }
    assert_eq!(format_at(&app, 9, 9), "0.000");
}

#[path = "external_special_input.rs"]
mod external_special_input;
