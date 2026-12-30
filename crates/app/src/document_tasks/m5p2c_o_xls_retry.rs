#![cfg(test)]

use super::*;
#[test]
fn xls_lock_and_network_failures_retry_without_an_edit() {
    let env = crate::test_env::TestEnv::new("qv-biff-flags");
    for mode in ["anon", "named", "path", "disk", "limit"] {
        let mut wb = sheetcore::Workbook::new_blank();
        let target = env.path("binary.xls");
        wb.path = Some(target.clone());
        wb.biff8_source = Some([7; 32]);
        wb.load_incomplete = true;
        wb.dirty = true;
        let mut diag = sheetcore::xlsx::LoadDiag::default();
        diag.biff8_relocatable = true;
        let mut t = DocumentTasks::default();
        let generation = Some(3);
        t.last_edit = Some(Instant::now() - Duration::from_secs(95));
        t.autosave_dirty_since = t.last_edit;
        let due = |t: &mut DocumentTasks, b: &sheetcore::Workbook| {
            t.autosave_due_for_doc(b, Some(&diag), generation, None, false, None, false)
        };
        let eligible = due(&mut t, &wb);
        let (tx, rx) = std::sync::mpsc::channel();
        t.saving = Some(PendingSave {
            used_dirty_graph: false,
            target,
            rx,
            quiet: true,
            host: None,
            original: None,
            adopted_encryption: None,
        });
        t.save_start_generation = generation;
        t.save_inflight_is_autosave = true;
        wb.dirty = false;
        let err = match mode {
            "named" => format_save_occupied_message(Some("Simulated")),
            "path" => humanize_save_io_error(&std::io::Error::from_raw_os_error(53))
                .unwrap()
                .to_owned(),
            "disk" => humanize_save_io_error(&std::io::Error::from_raw_os_error(112))
                .unwrap()
                .to_owned(),
            "limit" => "超过 .xls 格式上限，请另存为 .xlsx".to_owned(),
            _ => format_save_occupied_message(None),
        };
        tx.send(Err(err)).unwrap();
        assert!(t.poll_save(&mut wb).unwrap().is_err());
        let pause = t.autosave_paused_for_format.is_some();
        let retry = t.autosave_retry_at.is_some();
        if retry {
            t.autosave_retry_at = Some(Instant::now() - Duration::from_secs(1));
        }
        let after = due(&mut t, &wb);
        let still = t.autosave_paused_for_format.is_some();
        let changed = t.autosave_due_for_doc(&wb, Some(&diag), Some(4), None, false, None, false);

        assert!(eligible && wb.dirty);
        assert_eq!(
            (pause, retry, after, still, changed),
            if mode == "limit" {
                (true, false, false, true, true)
            } else {
                (false, true, true, false, true)
            },
            "{mode}"
        );
    }
}
#[test]
fn xls_save_worker_preserves_io_retry_and_writes_after_unlock() {
    use std::os::windows::fs::OpenOptionsExt;
    let env = crate::test_env::TestEnv::new("xls-retry-lifecycle");
    let target = env.path("old.xls");
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures/office-compat/metadata.xls");
    std::fs::copy(fixture, &target).unwrap();
    let before = std::fs::read(&target).unwrap();
    let mut wb = sheetcore::xlsx::load(&target).unwrap();
    assert!(wb.biff8_source.is_some());
    wb.sheets[0].set(
        10,
        2,
        sheetcore::Cell {
            value: sheetcore::Value::Number(12.),
            formula: None,
        },
    );
    wb.dirty = true;
    let mut tasks = DocumentTasks::default();
    let poll = |t: &mut DocumentTasks, w: &mut Workbook| {
        let now = Instant::now();
        loop {
            if let Some(result) = t.poll_save(w) {
                return result;
            }
            assert!(now.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(4));
        }
    };
    tasks.automatic_history_save = true;
    let lock = std::fs::File::options()
        .read(true)
        .share_mode(1)
        .open(&target)
        .unwrap();
    tasks.start_save_checked(&mut wb, target.clone(), None, Some(8), None, |_| None);
    let error = poll(&mut tasks, &mut wb).unwrap_err();
    drop(lock);
    assert!(
        wb.dirty && tasks.autosave_retry_at.is_some() && tasks.autosave_paused_for_format.is_none(),
        "{error}"
    );
    assert_eq!(std::fs::read(&target).unwrap(), before);
    tasks.automatic_history_save = true;
    tasks.start_save_checked(&mut wb, target.clone(), None, Some(8), None, |_| None);
    poll(&mut tasks, &mut wb).unwrap();
    assert_eq!(
        sheetcore::xlsx::load(&target).unwrap().sheets[0].value(10, 2),
        sheetcore::Value::Number(12.)
    );
}
