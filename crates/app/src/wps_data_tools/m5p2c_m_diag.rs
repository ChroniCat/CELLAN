#![cfg(test)]
use super::*;

#[test]
fn m5p2c_422_reject_long_active_title_and_preserve_original_draft() {
    let _env = crate::test_env::TestEnv::new("m5p2c_header");
    let book = sheetcore::Workbook::new_blank();
    let view = SplitView {
        book: &book,
        recalc: false,
        room: false,
    };
    for part in 0..3 {
        let mut p = DiagonalHeaderPanel::new(&view, 0, (0, 0));
        if part == 2 {
            p.spec.kind = DiagonalKind::Double;
        }
        let valid = format!("{}尾", "头".repeat(63));
        let long = format!("头{valid}");
        let set = |p: &mut DiagonalHeaderPanel, t: String| match part {
            0 => p.spec.top_right = t,
            1 => p.spec.bottom_left = t,
            _ => p.spec.middle = t,
        };
        set(&mut p, valid.clone());
        let ok = p.build_apply_plan(&view, 0).unwrap();
        assert!(ok.cell_text.as_ref().unwrap().contains('尾'));
        set(&mut p, long.clone());
        let err = p
            .build_apply_plan(&view, 0)
            .err()
            .expect("the final character was silently dropped");
        assert!(err.contains("64"));
        assert!([&p.spec.top_right, &p.spec.bottom_left, &p.spec.middle].contains(&&long));
        set(&mut p, valid);
        assert!(p.build_apply_plan(&view, 0).is_ok());
        assert_eq!(book.sheet(0).value(0, 0), sheetcore::Value::Empty);
    }
}
