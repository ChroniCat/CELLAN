//! 网页表格的合并格在各种选择性粘贴里也要占住自己的位置。
#![cfg(test)]
use crate::SheetApp;
use crate::office_clipboard::{RichClipboard, parse_html_checked};
use crate::test_env::TestEnv;
use crate::wps_menus::PasteMode;
use eframe::egui;
use sheetcore::{Cell, Value};

/// 首格横跨两列，另一张首格纵跨两行。第二张里 42 只能落在 B 列。
const ACROSS: &str = "<table><tr><td colspan='2'>10</td><td>90</td></tr></table>";
const DOWN: &str =
    "<table><tr><td rowspan='2'>10</td><td>90</td></tr><tr><td>42</td></tr></table>";
/// 横跨、纵跨混在一起，最后一行的格子要让开上方伸下来的两列。
const BOTH: &str = "<table><tr><td colspan='2' rowspan='2'>1</td><td>2</td></tr>\
<tr><td>3</td></tr><tr><td>4</td><td>5</td><td>6</td></tr></table>";

fn html(source: &str) -> RichClipboard {
    RichClipboard::Block(parse_html_checked(source).unwrap())
}

/// A1:D4 原来都是 7。
fn app() -> Box<SheetApp> {
    crate::clear_test_clipboard();
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    for r in 0..4 {
        for c in 0..4 {
            app.wb.sheet_mut(0).set(r, c, Cell { value: Value::Number(7.0), formula: None });
        }
    }
    app
}

/// 空格显示为 0，方便逐格对照。
fn grid(app: &SheetApp) -> [[f64; 4]; 4] {
    std::array::from_fn(|r| {
        std::array::from_fn(|c| match app.wb.sheet(0).value(r as u32, c as u32) {
            Value::Number(n) => n,
            Value::Empty => 0.0,
            other => panic!("第 {} 行第 {} 列意外写入 {other:?}", r + 1, c + 1),
        })
    })
}

const OLD: [f64; 4] = [7.0; 4];

#[test]
fn m5p1_584_merged_web_cells_keep_later_numbers_in_their_own_columns() {
    let env = TestEnv::new("m5p1-584-spans");
    for (source, want) in [
        (ACROSS, [[10.0, 0.0, 90.0, 7.0], OLD, OLD, OLD]),
        (DOWN, [[10.0, 90.0, 7.0, 7.0], [0.0, 42.0, 7.0, 7.0], OLD, OLD]),
        (BOTH, [[1.0, 0.0, 2.0, 7.0], [0.0, 0.0, 3.0, 7.0], [4.0, 5.0, 6.0, 7.0], OLD]),
    ] {
        let RichClipboard::Block(block) = html(source) else { unreachable!() };
        let mut plain = app();
        assert!(plain.paste_office_block(&block));
        assert_eq!(grid(&plain), want, "普通粘贴 {source}");
        for mode in [
            PasteMode::Values,
            PasteMode::ValuesNumFmt,
            PasteMode::ValuesSourceFmt,
            PasteMode::NoBorders,
        ] {
            let mut app = app();
            app.apply_wps_paste_variant_rich(mode, None, Some(html(source)));
            assert_eq!(grid(&app), want, "{mode:?} {source} {}", app.status);
            let path = env.path("pasted.xlsx");
            sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
            let history = app.undo.depth();
            assert_eq!(history.0, 1);
            assert!(app.apply_undo(false));
            assert_eq!(grid(&app), [OLD; 4]);
            app.wb = sheetcore::xlsx::load(&path).unwrap();
            assert_eq!(grid(&app), want, "{mode:?} 重开 {source}");
        }
        // 「选择性粘贴」对话框：数值。
        let mut app = app();
        app.dialogs.cell_sheet.ps_kind = 1;
        app.paste_special_apply_rich(&egui::Context::default(), None, Some(html(source)));
        assert_eq!(grid(&app), want, "对话框 {source} {}", app.status);
        let mut visible = self::app();
        visible.paste_values_visible_ext(None, Some(html(source)));
        assert_eq!(grid(&visible), want, "仅可见单元格 {source} {}", visible.status);
    }
}

#[test]
fn m5p1_584_skip_blanks_transpose_and_filtered_rows_use_the_same_layout() {
    let _env = TestEnv::new("m5p1-584-options");
    let ctx = egui::Context::default();
    let mut skip = app();
    skip.dialogs.cell_sheet.ps_kind = 1;
    skip.dialogs.cell_sheet.ps_skip_blanks = true;
    skip.paste_special_apply_rich(&ctx, None, Some(html(ACROSS)));
    assert_eq!(grid(&skip)[0], [10.0, 7.0, 90.0, 7.0], "跳过空单元格时合并格盖住的位置保留原值");

    let mut turned = app();
    turned.dialogs.cell_sheet.ps_kind = 1;
    turned.dialogs.cell_sheet.ps_transpose = true;
    turned.paste_special_apply_rich(&ctx, None, Some(html(ACROSS)));
    assert_eq!(
        grid(&turned),
        [[10.0, 7.0, 7.0, 7.0], [0.0, 7.0, 7.0, 7.0], [90.0, 7.0, 7.0, 7.0], OLD]
    );

    let mut filtered = app();
    filtered.wb.sheet_mut(0).hidden_rows.insert(1);
    filtered.apply_wps_paste_variant_rich(PasteMode::Values, None, Some(html(DOWN)));
    assert_eq!(
        grid(&filtered),
        [[10.0, 90.0, 7.0, 7.0], OLD, [0.0, 42.0, 7.0, 7.0], OLD],
        "筛掉的第 2 行不动，42 落在下一可见行的 B 列"
    );
}
