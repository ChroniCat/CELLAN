#![cfg(test)]

use super::*;
use crate::test_env::TestEnv;
use sheetcore::Value;
use sheetcore::clipboard_xmlss::{Kind, SparseBlock, SparseCell, Style as XmlssStyle};

#[test]
fn m5p3b_77_app_xmlss_full_col_paste_compressed_row_styles_and_undo() {
    let _env = TestEnv::new("m5p3b-77-xmlss-col-paste");
    let ctx = eframe::egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;
    app.doc.collab.auto_share = false;

    let mut st_row = app.wb.styles.get(0).clone();
    st_row.fill = Some([255, 230, 180]);
    let sid_row = app.wb.styles.intern(st_row);

    let mut st_col = app.wb.styles.get(0).clone();
    st_col.fill = Some([180, 230, 255]);
    let sid_col = app.wb.styles.intern(st_col);

    // 64 full 256-row pages stored as 1 compressed row_styles span.
    app.wb.sheet_mut(0).set_row_style_range(0, 16_383, sid_row);
    app.sel = (0, 0);
    app.sel_end = (0, 0);

    let mut col_styles = Vec::new();
    for c in 6..10u32 {
        col_styles.push((c, 1u32)); // matches sid_row
    }
    for c in 10..16u32 {
        col_styles.push((c, 2u32)); // sid_col (differs from sid_row)
    }
    let block = SparseBlock {
        rows: 1_048_576,
        cols: 16,
        full_columns: true,
        date1904: false,
        styles: vec![
            XmlssStyle::default(),
            XmlssStyle {
                fill: Some([255, 230, 180]),
                ..Default::default()
            },
            XmlssStyle {
                fill: Some([180, 230, 255]),
                ..Default::default()
            },
        ],
        col_styles,
        cells: vec![SparseCell {
            row: 0,
            col: 0,
            text: "Header".into(),
            kind: Kind::Text,
            ..Default::default()
        }],
    };

    assert!(app.paste_sparse_xmlss(&block));
    {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(0, 0), Value::text("Header"));
        for r in [0u32, 255, 256, 8192, 16_383] {
            assert_eq!(sh.style_of(r, 0), 0);
            assert_eq!(sh.explicit_style_of(r, 0), Some(0));
            assert_eq!(sh.style_of(r, 6), sid_row);
            assert_eq!(sh.explicit_style_of(r, 6), None);
            assert_eq!(sh.style_of(r, 10), sid_col);
            assert_eq!(sh.explicit_style_of(r, 10), Some(sid_col));
        }
        assert_eq!(sh.style_of(20_000, 10), sid_col);
        assert_eq!(sh.explicit_style_of(20_000, 10), None);
        assert!(
            sh.styles.payload_bytes() <= 8_192,
            "full-column XMLSS paste expanded compressed row_styles cell-by-cell: payload_bytes={}",
            sh.styles.payload_bytes()
        );
    }

    // Undo restores original row_styles and clears pasted explicit/column styles.
    app.do_undo(false);
    {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(0, 0), Value::Empty);
        assert_eq!(sh.style_of(0, 0), sid_row);
        assert_eq!(sh.style_of(16_383, 10), sid_row);
        assert_eq!(sh.style_of(20_000, 10), 0);
        assert!(sh.styles.is_empty());
    }

    // Redo reapplies the compressed paste cleanly.
    app.do_undo(true);
    {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(0, 0), Value::text("Header"));
        assert_eq!(sh.style_of(0, 0), 0);
        assert_eq!(sh.style_of(0, 6), sid_row);
        assert_eq!(sh.style_of(0, 10), sid_col);
        assert!(
            sh.styles.payload_bytes() <= 8_192,
            "redo of full-column XMLSS paste must keep compressed style payload, got {}",
            sh.styles.payload_bytes()
        );
    }
}
