#![cfg(test)]
use crate::{
    SheetApp,
    office_clipboard::{XmlssRawParse, parse_raw_xmlss_checked, selection_xmlss},
    test_env::TestEnv,
};
use sheetcore::{
    Value,
    style::{Border, CellStyle},
};

fn app() -> Box<SheetApp> {
    crate::clear_test_clipboard();
    let mut a = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a
}
#[test]
fn m5p2a_620_tsv_quotes_inside_text_and_formulas_do_not_eat_later_fields() {
    let _env = TestEnv::new("k620");
    let raw = SheetApp::parse_clip_text("\"未闭合\t77\n件\t46", Default::default()).rows;
    assert_eq!(raw.len(), 2);
    assert_eq!(raw[0][0].0.value, Value::text("\"未闭合"));
    assert_eq!(raw[1][1].0.value, Value::Number(46.));
    for nl in ["\r", "\n", "\r\n"] {
        for part in ["部件1\"大号", "\"部件1\"\"大号\""] {
            let input = format!("{part}\t77{nl}=IF(1,\"A\",\"B\")\t46{nl}");
            let rows = SheetApp::parse_clip_text(&input, Default::default()).rows;
            assert_eq!(rows.len(), 2, "{input:?}");
            assert_eq!(rows[0][0].0.value, Value::text("部件1\"大号"));
            assert_eq!(rows[0][1].0.value, Value::Number(77.));
            assert_eq!(rows[1][0].0.formula.as_deref(), Some("=IF(1,\"A\",\"B\")"));
            assert_eq!(rows[1][1].0.value, Value::Number(46.));
        }
    }
}

#[test]
fn m5p2a_520_html_quotes_allow_greater_than_in_cell_attributes() {
    let _env = TestEnv::new("k520");
    for attr in [
        r#"title="金额>0""#,
        r#"title='金额>0'"#,
        r#"title="金额&gt;0""#,
    ] {
        let mut a = app();
        a.paste_external_html_bytes(
            format!("<table><tr><td {attr}>123</td><td>456</td></tr></table>").into_bytes(),
        );
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(123.), "{attr}");
        assert_eq!(a.wb.sheet(0).value(0, 1), Value::Number(456.));
        assert!(a.apply_undo(false));
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Empty);
    }
}

#[test]
fn m5p2a_521_background_color_never_supplies_the_foreground() {
    let _env = TestEnv::new("k521");
    let mut b = app();
    b.paste_external_html_bytes(
        b"<style>.amount {background-color:#FFFF00;color:#00FF00;border-left:1px solid #112233}</style><table><tr><td class='amount' style='color:#FF0000'>1</td></tr></table>".to_vec(),
    );
    let st = b.wb.styles.get(b.wb.sheet(0).style_of(0, 0));
    assert_eq!(st.color, [255, 0, 0]);
    assert_eq!(st.fill, Some([255, 255, 0]));
    assert_eq!(st.border[0].color, [17, 34, 51]);
    assert!(st.border[1..].iter().all(|b| b.style == 0));
    for declarations in [
        "background-color:#FFFF00;color:#FF0000",
        "color:#FF0000;background-color:#FFFF00",
        "background-color:#FFFF00",
        "color:#00FF00;color:#FF0000;background-color:#FFFF00",
    ] {
        let mut a = app();
        a.paste_external_html_bytes(
            format!("<table><tr><td style='{declarations}'>123</td></tr></table>").into_bytes(),
        );
        let st = a.wb.styles.get(a.wb.sheet(0).style_of(0, 0));
        assert_eq!(st.fill, Some([255, 255, 0]));
        assert_eq!(
            st.color,
            if declarations.contains("#FF0000") {
                [255, 0, 0]
            } else {
                CellStyle::default().color
            },
            "{declarations}"
        );
    }
}

#[test]
fn m5p2a_482_spreadsheetml_preserves_each_border_style_and_color() {
    let _env = TestEnv::new("k482");
    let mut a = app();
    for code in 1..=13u8 {
        let mut style = CellStyle::default();
        style.border[0] = Border {
            style: code,
            color: [48, 34, 22],
        };
        style.border[3] = Border {
            style: 4,
            color: [10, 9, 18],
        };
        let id = a.wb.styles.intern(style.clone());
        a.wb.sheet_mut(0).set_style(0, 1, id);
        let src = selection_xmlss(&a.wb, 0, (0, 1, 0, 1));
        let XmlssRawParse::Sparse(sb) = parse_raw_xmlss_checked(src.as_bytes(), false) else {
            panic!("未接收 XMLSS")
        };
        let mut b = app();
        b.paste_sparse_xmlss(&sb);
        let dest = b.wb.styles.get(b.wb.sheet(0).style_of(0, 0));
        assert_eq!(dest.border[3].style, 4);
        for edge in [0, 3] {
            assert_eq!(
                dest.border[edge].style, style.border[edge].style,
                "{code} side {edge}"
            );
            assert_eq!(dest.border[edge].color, style.border[edge].color);
        }
        assert!(b.apply_undo(false));
        assert_eq!(b.wb.sheet(0).style_of(0, 0), 0);
        b.paste_sparse_xmlss_ext(&sb, true);
        assert_eq!(b.wb.sheet(0).style_of(0, 0), 0);
    }
}
