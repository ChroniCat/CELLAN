#![cfg(test)]

use super::*;
use sheetcore::{Cell, Value, xlinks::ExternalBook};
#[test]
fn m5p2d_825_passive_switch_respects_signed_cache_and_manual_refresh_remains_available() {
    let env = crate::test_env::TestEnv::new("825-cache");
    env.sc("SC_AUTO_SHARE", "0");
    for signed in [true, false] {
        let mut a = crate::document_tests::app();
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.wb.path = Some(env.path("report.xlsx"));
        let uid = a.doc_uid;
        let mut link = ExternalBook {
            index: 1,
            target: "live.xlsx".into(),
            sheets: vec!["Src".into()],
            ..Default::default()
        };
        link.cache.insert((0, 0, 0), Value::Number(42.));
        a.wb.links.push(link);
        a.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(42.),
                formula: Some("=[1]Src!A1".into()),
            },
        );
        if signed {
            a.wb.document_signature_source = Some([7; 32]);
        }
        a.wb.dirty = false;
        let history = a.undo.depth();
        a.open_in_new_tab(std::path::PathBuf::new());
        assert_eq!(a.workspace.tabs.len(), 2);
        a.wb.path = Some(env.path("live.xlsx"));
        a.wb.sheets[0].name = "Src".into();
        a.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(999.),
                formula: None,
            },
        );
        let source_uid = a.doc_uid;
        a.app.xlink_tab_uids.insert((uid, 1), source_uid);
        a.switch_tab(0);
        assert_eq!(a.doc_uid, uid);
        if signed {
            assert_eq!(
                a.wb.links[0].cache.get(&(0, 0, 0)),
                Some(&Value::Number(42.))
            );
            assert!(!a.wb.links[0].refreshed && !a.wb.dirty);
            assert_eq!(a.undo.depth(), history);
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(42.));
            request_refresh(&mut *a, &egui::Context::default(), Some(1));
        }
        assert_eq!(
            a.wb.links[0].cache.get(&(0, 0, 0)),
            Some(&Value::Number(999.))
        );
    }
}
