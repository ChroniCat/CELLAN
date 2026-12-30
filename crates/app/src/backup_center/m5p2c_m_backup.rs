#![cfg(test)]
use super::*;

#[test]
fn m5p2c_839_selection_and_snapshots_survive_an_older_catalog() {
    use sheetcore::backup::vault::{BackupTrigger, Vault, doc_id_for_path};
    let env = crate::test_env::TestEnv::new("m5p2c_catalog_receipt");
    let ctx = egui::Context::default();
    let prefs = crate::ui_prefs::UiPrefs::default();
    let a = env.path("A.xlsx");
    let b = env.path("B.xlsx");
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    for (idx, path) in [(1, &a), (2, &b)] {
        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(idx as f64),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(path, &wb).unwrap();
        wb.path = Some(path.clone());
        vault
            .capture_workbook(
                &wb,
                sheetcore::backup::vault::CaptureWorkbookRequest {
                    doc_key: super::doc_key_and_id(idx, Some(path)).0,
                    title: path.display().to_string(),
                    original_path: Some(path.clone()),
                    ext: Some("xlsx".into()),
                    trigger: BackupTrigger::Manual,
                    note: String::new(),
                },
            )
            .unwrap();
    }
    drop(vault);
    let active = ActiveDocContext {
        has_active_doc: true,
        version: RestoreVersion {
            doc_uid: 1,
            wb_epoch: 1,
            doc_gen: 0,
        },
        title: "A.xlsx".into(),
        path: Some(a.clone()),
        is_collab: false,
        is_busy: false,
        is_signed: false,
        requires_modify_password: false,
        is_encrypted: false,
        lacks_local_open_password: false,
        crash_orphans: &[],
        prefs: &prefs,
    };
    let aid = doc_id_for_path(&a);
    let bid = doc_id_for_path(&b);
    let poll = |s: &mut BackupCenterState| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let _ = s.poll_worker(Some(&ctx), Some(aid.clone()), Some(a.clone()), &prefs);
            if !s.is_busy() {
                return;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    };
    let select = |s: &mut BackupCenterState, id: &str| {
        let _ = s.handle_ui_actions(
            &ctx,
            &active,
            Some(aid.clone()),
            vec![BackupCenterAction::SelectDoc(id.to_owned())],
        );
    };
    let refresh = |s: &mut BackupCenterState| {
        s.trigger_refresh(Some(&ctx), Some(aid.clone()), Some(a.clone()), &prefs)
    };
    let mut state = BackupCenterState::default();
    state.open_window(Some(BackupCenterTab::AllBackups), true, 0);
    refresh(&mut state);
    poll(&mut state);
    for overlap in [false, true] {
        select(&mut state, &aid);
        poll(&mut state);
        state.set_worker_paused_for_test(Some(&ctx), true);
        refresh(&mut state);
        if !overlap {
            state.set_worker_paused_for_test(Some(&ctx), false);
            poll(&mut state);
        }
        select(&mut state, &bid);
        state.set_worker_paused_for_test(Some(&ctx), false);
        poll(&mut state);
        assert_eq!(state.ui_state.selected_doc_id.as_ref(), Some(&bid));
        assert!(!state.selected_doc_snapshots.is_empty());
        assert!(
            state
                .selected_doc_snapshots
                .iter()
                .all(|item| item.doc_id == bid)
        );
    }
}
