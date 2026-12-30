#![cfg(test)]
//! 打印计划、PDF 字体、链接形状在画布上的文字。

use super::*;
use sheetcore::Sheet;
use sheetcore::style::CellStyle;
use sheetcore::textbox::TextBox;

fn printed(t: &mut Ui) -> Vec<String> {
    let pages = t.a.print_studio.test_printed.take().unwrap_or_else(|| panic!("{}", t.a.status));
    t.a.print_studio.test_printed = Some(Vec::new());
    pages.into_iter().flatten().collect()
}

/// 第一张表三页（100、200、300），另有一张可见表和一张隐藏表。
fn three_pages() -> Ui {
    let mut t = Ui::with(|wb| {
        let sh = wb.sheet_mut(0);
        for r in 0..3 {
            sh.set(r, 0, num(f64::from(r + 1) * 100.0));
        }
        sh.page.row_breaks = vec![1, 2];
        for (name, hidden, amount) in [("other", false, 500.0), ("hidden", true, 900.0)] {
            let mut sh = Sheet::new(name);
            sh.hidden = hidden;
            sh.set(0, 0, num(amount));
            wb.sheets.push(sh);
        }
    });
    t.a.print_studio.printers_requested = true;
    t.a.print_studio.test_printed = Some(Vec::new());
    t
}

/// 在打印预览里用过一次再按 Esc 离开。
fn use_studio(t: &mut Ui, scope: u8, range: u8, pages: &str) -> Vec<String> {
    t.a.dialogs.page_setup.print_preview = true;
    t.idle(3);
    t.a.print_studio.scope = scope;
    t.a.dialogs.page_setup.print_range = range;
    t.a.dialogs.page_setup.preview_page = 1;
    t.a.print_studio.page_range_text = pages.into();
    t.idle(2);
    t.a.print_to_printer();
    let sent = printed(t);
    t.key(Key::Escape, Modifiers::NONE, None);
    assert!(!t.a.dialogs.page_setup.print_preview);
    sent
}

/// 从独立的“页面设置”窗口打印。
fn use_page_setup(t: &mut Ui, range: u8, from: u32, to: u32) -> Vec<String> {
    t.a.open_page_setup();
    t.idle(4);
    let ps = &mut t.a.dialogs.page_setup;
    (ps.print_range, ps.print_from, ps.print_to) = (range, from, to);
    t.idle(1);
    t.click_text("打印…", Modifiers::NONE);
    assert!(!t.a.dialogs.page_setup.page_setup_open);
    printed(t)
}

#[test]
fn m5p1_1477_page_setup_window_prints_only_what_it_shows() {
    let _env = TestEnv::new("m5p1-1477");
    // 整簿预览之后选当前页。
    let mut t = three_pages();
    assert_eq!(use_studio(&mut t, 1, 0, ""), ["100", "200", "300", "500"]);
    assert_eq!(use_page_setup(&mut t, 1, 1, 1), ["200"]);
    // 预览里填过 1,3，窗口改选第 2 页到第 2 页。
    let mut t = three_pages();
    assert_eq!(use_studio(&mut t, 0, 2, "1,3"), ["100", "300"]);
    assert_eq!(use_page_setup(&mut t, 2, 2, 2), ["200"]);
    assert_eq!(use_page_setup(&mut t, 0, 1, 1), ["100", "200", "300"]);
    // 预览里打过选区，窗口仍按整张表算页。
    let mut t = three_pages();
    t.select((0, 0), (0, 0));
    assert_eq!(use_studio(&mut t, 2, 0, ""), ["100"]);
    assert_eq!(use_page_setup(&mut t, 0, 1, 1), ["100", "200", "300"]);
    // 预览里明确选择整簿时仍输出每张可见表。
    assert_eq!(use_studio(&mut t, 1, 0, ""), ["100", "200", "300", "500"]);
}

#[test]
fn m5p1_1477_a_partial_range_is_named_before_printing() {
    let _env = TestEnv::new("m5p1-1477-note");
    let mut t = three_pages();
    use_studio(&mut t, 0, 1, "");
    t.a.open_page_setup();
    t.idle(4);
    let shown = |t: &Ui, s: &str| t.paint.iter().any(|(p, _)| p.contains(s));
    assert!(shown(&t, "只打印第 2 页"));
    t.a.dialogs.page_setup.print_range = 2;
    t.a.dialogs.page_setup.print_from = 1;
    t.a.dialogs.page_setup.print_to = 2;
    t.idle(1);
    assert!(shown(&t, "只打印第 1–2 页"));
    t.a.dialogs.page_setup.print_range = 0;
    t.idle(1);
    assert!(!shown(&t, "只打印"));
}

#[test]
fn m5p1_1199_exported_pdf_keeps_every_currency_symbol() {
    let env = TestEnv::new("m5p1-1199");
    let symbols = ["$", "€", "£", "¥", "₩", "₹", "₽", "₺", "₫", "฿", "₴", "₦", "₪", "₱", "₡", "₲", "₵", "₸", "₭", "₮"];
    let mut t = Ui::with(|wb| {
        for (r, s) in symbols.iter().enumerate() {
            for (c, bold) in [(0, false), (1, true)] {
                let st = CellStyle {
                    format: format!("\"{s}\"#,##0.00;-\"{s}\"#,##0.00"),
                    bold,
                    ..Default::default()
                };
                let id = wb.styles.intern(st);
                let sh = wb.sheet_mut(0);
                sh.set(r as u32, c, num(if bold { -1234.5 } else { 1234.5 }));
                sh.set_style(r as u32, c, id);
                sh.cols.set(c, 130.0);
            }
        }
    });
    t.a.print_studio.scope = 0;
    let path = env.path("currency.pdf");
    t.a.export_pdf_from_studio_to(&path);
    let report = sheetcore::pdf_import::inspect_pdf(
        &std::fs::read(&path).unwrap(),
        &Default::default(),
        &Default::default(),
    )
    .unwrap();
    let all = report.pages.iter().flat_map(|p| p.rows.iter().flatten()).cloned().collect::<Vec<_>>();
    for s in symbols {
        for want in [format!("{s}1,234.50"), format!("-{s}1,234.50")] {
            assert!(all.iter().any(|t| t.contains(&want)), "{want}: {all:?}");
        }
    }
}

fn linked_file(env: &TestEnv) -> PathBuf {
    let path = env.path("linked.xlsx");
    let mut wb = Workbook::new_blank();
    let mut other = Sheet::new("明细 (2)");
    other.set(1, 1, num(77.0));
    wb.sheet_mut(0).name = "Sheet1".into();
    wb.sheets.push(other);
    let id = wb.styles.intern(CellStyle { format: "\"¥\"#,##0.00".into(), ..Default::default() });
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, num(620.0));
    sh.set_style(0, 0, id);
    let tb = |n: u32, text: &str, link: &str| TextBox {
        id: 10 + n,
        name: format!("T{n}"),
        text: text.into(),
        textlink: link.into(),
        from: (4 + n * 5, 0, 2, 0),
        to: (8 + n * 5, 0, 6, 0),
        ..Default::default()
    };
    sh.textboxes = vec![
        tb(0, "¥620.00", "Sheet1!$A$1"),
        tb(1, "77", "'明细 (2)'!$B$2"),
        tb(2, "原文 620", ""),
    ];
    sh.textboxes_dirty = true;
    xlsx::save_atomic(&path, &wb).unwrap();
    path
}

#[test]
fn m5p1_1306_linked_shape_follows_its_cell_on_the_canvas() {
    let env = TestEnv::new("m5p1-1306");
    env.sc("SC_AUTO_SHARE", "0");
    let path = linked_file(&env);
    let mut t = Ui::open(&path);
    let count = |t: &Ui, s: &str| t.paint.iter().filter(|(p, _)| p == s).count();
    let check = |t: &mut Ui, amount: &str, stale: &[&str]| {
        t.idle(3);
        // 单元格和形状各一处；编辑栏显示的是原始数字。
        assert_eq!(count(t, amount), 2, "{amount}");
        for s in stale {
            assert_eq!(count(t, s), 0, "{s}");
        }
        assert_eq!(count(t, "原文 620"), 1);
    };
    check(&mut t, "¥620.00", &[]);
    t.select((0, 0), (0, 0));
    t.key(Key::Num8, Modifiers::NONE, Some("840"));
    t.key(Key::Enter, Modifiers::NONE, None);
    check(&mut t, "¥840.00", &["¥620.00"]);
    t.key(Key::Z, CTRL, None);
    check(&mut t, "¥620.00", &["¥840.00"]);
    t.key(Key::Y, CTRL, None);
    check(&mut t, "¥840.00", &["¥620.00"]);
    // 跨表引用。
    t.a.wb.sheet_mut(1).set(1, 1, num(78.0));
    t.idle(2);
    assert_eq!((count(&t, "78"), count(&t, "77")), (1, 0));
    t.a.wb.sheet_mut(1).set(1, 1, num(77.0));
    let saved = t.save(&path);
    assert_eq!(saved.sheet(0).textboxes[0].text, "¥840.00");
    assert_eq!(saved.sheet(0).textboxes[2].text, "原文 620");
    t.key(Key::Z, CTRL, None);
    assert_eq!(t.save(&path).sheet(0).textboxes[0].text, "¥620.00");
    t.key(Key::Y, CTRL, None);
    assert_eq!(t.save(&path).sheet(0).textboxes[0].text, "¥840.00");
    let mut t = Ui::open(&path);
    check(&mut t, "¥840.00", &["¥620.00"]);
    assert_eq!(t.a.wb.sheet(0).textboxes[0].textlink, "Sheet1!$A$1");
}

#[test]
fn m5p1_1306_typing_into_a_linked_shape_replaces_the_link_with_the_typed_text() {
    let env = TestEnv::new("m5p1-1306-type");
    env.sc("SC_AUTO_SHARE", "0");
    let path = linked_file(&env);
    let mut t = Ui::open(&path);
    t.select((0, 0), (0, 0));
    t.key(Key::Num8, Modifiers::NONE, Some("840"));
    t.key(Key::Enter, Modifiers::NONE, None);
    let draft = |t: &Ui| t.a.interaction.tb_inline_edit.as_ref().unwrap().1.clone();
    // 编辑框从当前金额开始；没改字就提交不动链接。
    t.a.tb_begin_inline_edit(0);
    assert_eq!(draft(&t), "¥840.00");
    t.a.tb_commit_inline_edit();
    assert_eq!(t.a.wb.sheet(0).textboxes[0].textlink, "Sheet1!$A$1");
    t.a.tb_begin_inline_edit(0);
    t.a.interaction.tb_inline_edit.as_mut().unwrap().1 = "说明".into();
    t.a.tb_commit_inline_edit();
    let state = |t: &Ui| {
        let tb = &t.a.wb.sheet(0).textboxes[0];
        (tb.text.clone(), tb.textlink.clone())
    };
    assert_eq!(state(&t), ("说明".into(), String::new()));
    t.idle(3);
    assert!(t.paint.iter().any(|(s, _)| s == "说明"));
    let (_, back) = reopen(&env, "typed", &t.a.wb);
    assert_eq!((&*back.sheet(0).textboxes[0].text, &*back.sheet(0).textboxes[0].textlink), ("说明", ""));
    assert!(t.a.apply_undo(false));
    assert_eq!(state(&t).1, "Sheet1!$A$1");
    t.idle(3);
    assert_eq!(t.paint.iter().filter(|(s, _)| s == "¥840.00").count(), 2);
}
