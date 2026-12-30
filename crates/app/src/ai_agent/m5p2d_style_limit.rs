#![cfg(test)]
use super::*;

fn full() -> Box<SheetApp> {
    let mut a = SheetApp::new_with_context(&egui::Context::default(), None);
    let mut st = a.wb.styles.get(0).clone();
    st.italic = true;
    a.wb.styles.intern(st);
    a.wb.styles.intern(sheetcore::style::CellStyle {
        hidden: true,
        locked: true,
        ..a.wb.styles.get(0).clone()
    });
    for i in 0..65536u32 {
        let n = a.wb.styles.len();
        if n == 65535 {
            break;
        }
        a.wb.styles.intern(sheetcore::style::CellStyle {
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
    a.wb.sheet_mut(0)
        .set(0, 0, sheetcore::wps_data::text_cell("金额"));
    a.wb.sheet_mut(0)
        .set(0, 1, sheetcore::wps_data::text_cell("日期"));
    a.wb.sheet_mut(0).set(
        1,
        0,
        sheetcore::Cell {
            value: sheetcore::Value::Number(45000.),
            formula: None,
        },
    );
    a.wb.sheet_mut(0).set_style(1, 0, 65534);
    a
}

#[test]
fn m5p2d_16_async_range_with_a_reusable_style_fails_as_one_edit() {
    let _env = crate::test_env::TestEnv::new("style-limit-range");
    let mut a = full();
    let args = serde_json::json!({"range":"A1:A2001","italic":true});
    assert!(SheetApp::style_range_needs_async(&args));
    let before = (
        a.wb.dirty,
        a.undo.depth(),
        a.wb.styles.allocation_failures(),
    );
    for lan in [false, true] {
        let spec = a.parse_and_preflight_style_range(&args).unwrap();
        let prepared = if lan {
            sheet_results::build_style_range_prep_lan(spec, a.wb.sheet(0).search_snapshot(), None)
        } else {
            sheet_results::build_style_range_prep_offline(
                spec,
                a.wb.sheet(0).clone(),
                a.wb.styles.clone(),
                None,
            )
        }
        .unwrap();
        let result = a.commit_prepared_style_range(prepared).1;
        assert_eq!(result["ok"], false, "lan={lan}, {result}");
        assert!(result["error"].as_str().unwrap().contains("上限"));
        assert_eq!(
            (
                a.wb.dirty,
                a.undo.depth(),
                a.wb.styles.allocation_failures()
            ),
            before
        );
        assert_eq!(a.wb.sheet(0).style_of(0, 0), 0);
        assert_eq!(a.wb.sheet(0).style_of(1, 0), 65534);
    }
}

#[test]
fn m5p2d_16_table_paint_and_rename_cannot_publish_a_substitute_style() {
    let _env = crate::test_env::TestEnv::new("style-limit-table");
    use sheetcore::table_sync::{TableIntent, TablePatch};
    let mut a = full();
    let make = |paint_cells| TableIntent::MakeTable {
        sheet: 0,
        range: (0, 0, 1, 1),
        style_name: Some("TableStyleMedium2".into()),
        paint_cells,
    };
    let err = TablePatch::prepare(&a.wb, &make(true)).unwrap_err();
    assert!(err.to_string().contains("上限"), "{err}");
    let plain = TablePatch::prepare(&a.wb, &make(false)).unwrap();
    assert!(plain.apply(&mut a.wb, true));
    let rename = TableIntent::RenameColumn {
        sheet: 0,
        table_name: plain.table_name.clone(),
        col_index: 0,
        new_name: "收入".into(),
        header_style: Some(sheetcore::style::CellStyle {
            format: "0.000".into(),
            ..Default::default()
        }),
    };
    let err = TablePatch::prepare(&a.wb, &rename).unwrap_err();
    assert!(err.to_string().contains("上限"), "{err}");
    assert_eq!(a.wb.sheet(0).style_of(1, 0), 65534);
    assert_eq!(a.wb.sheet(0).tables[0].columns[0], "金额");
}

#[test]
fn m5p2d_16_remote_format_frames_preserve_formula_protection_at_capacity() {
    use crate::net;
    let _env = crate::test_env::TestEnv::new("style-limit-room");
    let mut app = full();
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    app.net = Some(net::host_for_test(1, "Host", "room", "pw").0);
    app.doc.collab.peer = Some(sheetcore::sync::Peer::new(1));
    app.doc.calc.manual_calc = true;
    let mut prot = sheetcore::protection::SheetProtection::default();
    prot.sheet = true;
    prot.perms.format_cells = true;
    app.wb.sheet_mut(0).protection = Some(prot);
    let id = app.wb.styles.intern(sheetcore::style::CellStyle {
        hidden: true,
        locked: true,
        ..app.wb.styles.get(0).clone()
    });
    assert!(app.wb.styles.get(id).hidden);
    app.wb.sheet_mut(0).set_style(0, 0, id);
    let italic = sheetcore::style::CellStyle {
        italic: true,
        ..app.wb.styles.get(0).clone()
    };
    let bold = sheetcore::style::CellStyle {
        bold: true,
        ..app.wb.styles.get(0).clone()
    };
    let before = (
        app.doc_gen,
        app.wb.dirty,
        app.wb.styles.allocation_failures(),
    );
    for frame in [
        net::NetEvent::StylePalette {
            site: 2,
            sheet: 0,
            snapshot: false,
            palette: vec![italic.clone(), bold.clone()],
            items: vec![(0, 1, 0), (0, 0, 1)],
        },
        net::NetEvent::Styles {
            site: 2,
            snapshot: false,
            items: vec![(0, 0, 1, italic), (0, 0, 0, bold)],
        },
    ] {
        app.net.as_ref().unwrap().inject_event_for_test(frame);
        app.poll_net();
        assert_eq!(app.wb.sheet(0).style_of(0, 0), id);
        assert_eq!(app.wb.sheet(0).style_of(0, 1), 0);
        assert_eq!(
            before,
            (
                app.doc_gen,
                app.wb.dirty,
                app.wb.styles.allocation_failures()
            )
        );
    }
    let styles = |bold| sheetcore::style::CellStyle {
        bold,
        italic: !bold,
        ..Default::default()
    };
    for protected in [true, false] {
        let mut p = sheetcore::protection::SheetProtection::default();
        p.sheet = true;
        p.perms.format_rows = true;
        p.perms.format_columns = true;
        app.wb.sheet_mut(0).protection = protected.then_some(p);
        for frame in [
            net::NetEvent::AxisStyles {
                site: 2,
                sheet: 0,
                snapshot: false,
                patch: sheetcore::sync::AxisStylePatch {
                    rows: vec![(4, Some(styles(false)))],
                    cols: vec![(5, Some(styles(true)))],
                    ..Default::default()
                },
            },
            net::NetEvent::AxisStyleSpans {
                site: 2,
                sheet: 0,
                snapshot: false,
                patch: sheetcore::sync::AxisStyleSpanPatch {
                    palette: vec![styles(false), styles(true)],
                    rows: vec![(4, 4, Some(0))],
                    cols: vec![(5, 5, Some(1))],
                },
            },
        ] {
            app.net.as_ref().unwrap().inject_event_for_test(frame);
            app.poll_net();
            assert!(app.status.contains("样式数量已达上限"), "{}", app.status);
            assert!(app.wb.sheet(0).row_styles.is_empty());
            assert!(app.wb.sheet(0).col_styles.is_empty());
            assert_eq!(
                before,
                (
                    app.doc_gen,
                    app.wb.dirty,
                    app.wb.styles.allocation_failures()
                )
            );
        }
    }
}
