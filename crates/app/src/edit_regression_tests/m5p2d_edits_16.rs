#![cfg(test)]
use super::*;

#[test]
fn m5p2d_16_full_style_table_never_reuses_the_last_unrelated_date() {
    use sheetcore::style::CellStyle;
    let env = crate::test_env::TestEnv::new("full-styles");
    let _lang = env.chinese_controls();
    let mut a = app();
    let existing = a.wb.styles.intern(CellStyle {
        italic: true,
        ..Default::default()
    });
    for i in 0..65536u32 {
        let n = a.wb.styles.len();
        if n == 65535 {
            break;
        }
        a.wb.styles.intern(CellStyle {
            fill: Some([i as u8, (i >> 8) as u8, 1]),
            format: if n == 65534 {
                "yyyy-mm-dd".into()
            } else {
                "".into()
            },
            ..Default::default()
        });
    }
    assert_eq!(a.wb.styles.len(), 65535);
    assert_eq!(a.wb.styles.get(65534).format, "yyyy-mm-dd");
    a.wb.sheet_mut(0).set(0, 0, number(45000.));
    for n in [1, 1024, 1025] {
        a.sel = (0, 0);
        a.sel_end = (n - 1, 0);
        let before = (a.undo.depth(), a.wb.dirty);
        a.apply_style(|s| s.bold = true);
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(45000.));
        assert_eq!(a.wb.sheet(0).style_of(0, 0), 0, "n={n}");
        assert_eq!(a.wb.sheet(0).style_of(n - 1, 0), 0);
        assert_eq!((a.undo.depth(), a.wb.dirty), before);
        assert!(a.status.contains("上限"));
    }
    a.sel_end = (0, 0);
    a.apply_style(|s| s.italic = true);
    assert_eq!(a.wb.sheet(0).style_of(0, 0), existing);
    a.do_undo(false);
    assert_eq!(a.wb.sheet(0).style_of(0, 0), 0);
    // 第一格可复用，第二格缺少同时具备日期和斜体的样式，必须一起拒绝。
    a.wb.sheet_mut(0).set_style(1, 0, 65534);
    a.sel = (0, 0);
    a.sel_end = (1, 0);
    let depth = a.undo.depth();
    a.apply_style(|s| s.italic = true);
    assert_eq!(a.wb.sheet(0).style_of(0, 0), 0);
    assert_eq!(a.wb.sheet(0).style_of(1, 0), 65534);
    assert_eq!(a.undo.depth(), depth);
}
