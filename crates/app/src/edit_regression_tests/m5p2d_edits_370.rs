#![cfg(test)]
use super::*;

#[test]
fn m5p2d_370_axis_move_splits_multicell_links_without_losing_locations() {
    let env = crate::test_env::TestEnv::new("axis-split-hyperlink");
    for rows in [true, false] {
        let mut a = app();
        let pos = |i| if rows { (i, 0) } else { (0, i) };
        let external_pos = |i| if rows { (i, 4) } else { (4, i) };
        let sh = a.wb.sheet_mut(0);
        for x in 1..=3 {
            let (r, c) = pos(x);
            sh.set(r, c, text("Open"));
            let (r, c) = external_pos(x);
            sh.set(r, c, text("Invoice"));
        }
        sh.hyperlinks.insert(
            pos(1),
            sheetcore::hyperlinks::Hyperlink {
                location: "Sheet1!A1".into(),
                span: pos(2),
                ..Default::default()
            },
        );
        sh.hyperlinks.insert(
            external_pos(1),
            sheetcore::hyperlinks::Hyperlink {
                target: "https://example.invalid/invoice?id=42".into(),
                tooltip: "凭证".into(),
                external: true,
                span: pos(2),
                ..Default::default()
            },
        );
        assert!(a.move_axis_headers(rows, 5, 1, 2), "{}", a.status);
        let check = |wb: &Workbook| {
            let links = &wb.sheet(0).hyperlinks;
            assert_eq!(links.len(), 4);
            for (i, len) in [(1, 0), (3, 1)] {
                let link = links.get(&pos(i)).unwrap();
                assert_eq!(link.location, "Sheet1!A1");
                assert_eq!(link.span, pos(len));
                let ext = &links[&external_pos(i)];
                assert!(ext.external);
                assert_eq!(ext.span, pos(len));
                assert_eq!(ext.target, "https://example.invalid/invoice?id=42");
                assert_eq!(ext.tooltip, "凭证");
            }
        };
        check(&a.wb);
        let p = env.path(&format!("link{rows}.xlsx"));
        sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
        check(&sheetcore::xlsx::load(&p).unwrap());
        a.do_undo(false);
        assert_eq!(a.wb.sheet(0).hyperlinks.get(&pos(1)).unwrap().span, pos(2));
        a.do_undo(true);
        check(&a.wb);
    }
}
