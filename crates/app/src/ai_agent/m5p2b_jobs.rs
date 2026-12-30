#![cfg(test)]
use super::*;
use crate::test_env::TestEnv;
thread_local! {
    static PROBES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static STATS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
}
pub(super) fn classifying() {
    PROBES.set(PROBES.get() + 1);
}
pub(super) fn scanning() {
    STATS.set(STATS.get() + 1);
}
#[test]
fn m5p2b_859_send_does_not_probe_candidate_paths_on_ui() {
    let env = TestEnv::new("m5p2b_path_dispatch");
    let folder = env.path("selected");
    std::fs::create_dir_all(&folder).unwrap();
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    app.ai.cfg.base_url = "http://127.0.0.1:9/v1".to_owned();
    app.ai.cfg.model = "test-model".to_owned();
    app.ai.cfg.api_key = "test-key".to_owned();
    PROBES.set(0);
    app.start_ai_prompt(format!("查询目录 \"{}\"", folder.display()));
    let calls = PROBES.get();
    app.reset_ai_runtime_session();
    assert_eq!(
        calls, 0,
        "probing each candidate synchronously delays message dispatch"
    );
}
#[test]
fn m5p2b_1047_mount_batch_stats_are_not_rescanned_in_dispatch() {
    let env = TestEnv::new("m5p2b_mount_many");
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    let paths = (0..32)
        .map(|i| {
            let p = env.path(&format!("a{i}.csv"));
            std::fs::write(&p, b"1,2").unwrap();
            p
        })
        .collect::<Vec<_>>();
    STATS.set(0);
    for path in &paths {
        app.ai.add_sandbox_mount(app.doc_uid, path.clone());
    }
    assert_eq!(app.ai.sandbox_mounts.len(), 32);
    assert!(
        STATS.get() <= paths.len(),
        "scanned {} entries for 32 files",
        STATS.get()
    );
}

fn consume(app: &mut crate::SheetApp) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while app.ai.pending_mounts.is_some() {
        assert!(std::time::Instant::now() < deadline);
        app.poll_mount_probe(&egui::Context::default());
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}
#[test]
fn m5p2b_1047_background_attachment_delivery_is_atomic_and_bound_to_the_document() {
    let env = TestEnv::new("attach_background");
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    let paths = (0..64)
        .map(|i| {
            let p = env.path(&format!("a{i}.csv"));
            std::fs::write(&p, b"1,2").unwrap();
            p
        })
        .collect::<Vec<_>>();
    STATS.set(0);
    app.queue_read_only_attachments(paths.clone());
    assert!(app.ai.sandbox_mounts.is_empty() && app.ai.pending_mounts.is_some());
    app.doc.instance_epoch = app.doc.instance_epoch.wrapping_add(1);
    consume(&mut app);
    assert!(app.ai.sandbox_mounts.is_empty());
    app.queue_read_only_attachments(paths.clone());
    app.ai.clear_sandbox_mounts();
    consume(&mut app);
    assert!(app.ai.sandbox_mounts.is_empty());
    app.queue_read_only_attachments([paths.clone(), paths.clone()].concat());
    consume(&mut app);
    assert_eq!(app.ai.sandbox_mounts, paths);
    assert_eq!(app.ai.mount_hint_stats.table_count, 64);
    assert_eq!(
        app.ai.cached_specs(),
        crate::ai_sandbox::mount_specs_from_paths(&paths)
    );
    assert_eq!(STATS.get(), 0);
    app.queue_read_only_attachments(paths);
    app.ai.remove_sandbox_mount(0);
    consume(&mut app);
    assert_eq!(app.ai.mount_hint_stats.table_count, 63);
}
#[test]
fn m5p2b_859_stale_prompt_and_cancelled_send_never_attach_or_dispatch() {
    let env = TestEnv::new("attach_stale_prompt");
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    let file = env.path("costs.csv");
    std::fs::write(&file, b"1,2").unwrap();
    let text = format!("use \"{}\"", file.display());
    for step in 0..3 {
        app.ai.draft.clear();
        app.queue_mount_probe(attachment_batch::Purpose::Send(false), text.clone());
        assert!(app.ai.pending_mounts.is_some());
        match step {
            0 => app.ai.draft = "new input".into(),
            1 => app.reset_ai_runtime_session(),
            _ => app.doc_gen = app.doc_gen.wrapping_add(1),
        }
        consume(&mut app);
        assert!(app.ai.sandbox_mounts.is_empty());
        assert!(!app.ai.busy && app.ai.messages.is_empty());
        if step == 0 {
            assert_eq!(app.ai.draft, "new input");
        }
        if step == 2 {
            assert_eq!(app.ai.draft, text);
        }
    }
}

#[test]
fn m5p2b_859_offline_send_and_steer_deliver_once_to_the_original_turn() {
    use crate::ai_runtime::protocol::Op;
    let env = TestEnv::new("offline_dispatch");
    let ctx = egui::Context::default();
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    app.ai.cfg.api_key = "offline".into();
    app.ai.cfg.model = "offline".into();
    app.ai.cfg.base_url = "http://127.0.0.1:9/v1".into();
    let input = env.path("ledger.csv");
    std::fs::write(&input, b"a,b").unwrap();
    let prompt = format!("read \"{}\"", input.display());
    PROBES.set(0);
    for step in 0..3 {
        app.ai.draft.clear();
        app.start_ai_prompt(prompt.clone());
        assert!(app.ai.pending_mounts.is_some());
        match step {
            0 => app.sel = (7, 4),
            1 => app.ai.cfg.model = "other".into(),
            _ => app.cancel_pending_mounts(),
        }
        consume(&mut app);
        assert_eq!(app.ai.draft, prompt);
        assert!(!app.ai.busy && app.ai.sandbox_mounts.is_empty());
    }
    let (handle, rx, _events) = crate::ai_runtime::session::offline_steer_events_for_render_tests();
    app.ai.runtime_session = Some(handle);
    app.ai.bound_doc_uid = Some(app.doc_uid);
    app.ai.bound_session_key = Some(app.ai_session_binding_key());
    app.ai.runtime_session_doc_uid = Some(app.doc_uid);
    app.ai.runtime_session_cfg_sig = Some(app.runtime_session_cfg_sig());
    app.ai.draft.clear();
    app.start_ai_prompt(prompt.clone());
    assert!(rx.try_recv().is_err());
    consume(&mut app);
    let (Op::SubmitTurn { input, config, .. }, _) = rx.try_recv().unwrap() else {
        panic!("submit expected")
    };
    assert_eq!(input.display_text, prompt);
    assert!(
        input.wire_text.contains("/files/ledger.csv"),
        "{}",
        input.wire_text
    );
    assert_eq!(input.attachments.len(), 1);
    app.ai.runtime_active_turn_id = Some(49);
    app.steer_ai_turn(prompt.clone());
    consume(&mut app);
    let (Op::Steer { text, attachments }, _) = rx.try_recv().unwrap() else {
        panic!("steer expected")
    };
    assert_eq!(text, input.wire_text);
    assert_eq!(attachments.len(), 1);
    app.steer_ai_turn(prompt.clone());
    app.ai
        .runtime_session
        .as_ref()
        .unwrap()
        .submit(Op::RetryTurn {
            config,
            refresh_reason: None,
        })
        .unwrap();
    assert!(matches!(rx.try_recv().unwrap().0, Op::RetryTurn { .. }));
    consume(&mut app);
    assert!(rx.try_recv().is_err());
    assert_eq!(app.ai.draft, prompt);
    app.ai.draft.clear();
    app.steer_ai_turn(prompt);
    app.ai.runtime_active_turn_id = Some(50);
    consume(&mut app);
    assert!(rx.try_recv().is_err());
    assert_eq!(PROBES.get(), 0);
}

#[test]
fn m5p2b_859_turn_completion_precedes_path_delivery_in_the_same_frame() {
    use crate::ai_runtime::protocol::{Event, EventMsg, TurnEndStatus};
    let env = TestEnv::new("offline_same_frame");
    let ctx = egui::Context::default();
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    let input = env.path("summary.csv");
    std::fs::write(&input, b"a,b").unwrap();
    let prompt = format!("review \"{}\"", input.display());
    let (handle, rx, tx) = crate::ai_runtime::session::offline_steer_events_for_render_tests();
    app.ai.runtime_session = Some(handle);
    app.ai.bound_doc_uid = Some(app.doc_uid);
    app.ai.bound_session_key = Some(app.ai_session_binding_key());
    app.ai.runtime_session_doc_uid = Some(app.doc_uid);
    app.ai.runtime_session_cfg_sig = Some(app.runtime_session_cfg_sig());
    app.ai.busy = true;
    app.ai.runtime_active_turn_id = Some(52);
    app.steer_ai_turn(prompt.clone());
    let pending = app.ai.pending_mounts.as_mut().unwrap();
    let result = pending
        .rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    assert_eq!(result.1.attached_inputs.len(), 1);
    let (deliver, queued) = std::sync::mpsc::channel();
    deliver.send(result).unwrap();
    pending.rx = queued;
    tx.send(Event {
        attempt: 0,
        seq: 1,
        turn_id: Some(52),
        timestamp_ms: 1,
        msg: EventMsg::TurnCompleted {
            turn_id: 52,
            status: TurnEndStatus::Completed,
            final_text: "done".into(),
            usage: Default::default(),
            undo_ids: vec![],
            exported_files: vec![],
            completion_notes: vec![],
        },
    })
    .unwrap();
    app.poll_ai(&ctx);
    assert!(!app.ai.busy);
    assert!(
        rx.try_recv().is_err(),
        "steering was submitted after the turn ended"
    );
    assert!(app.ai.sandbox_mounts.is_empty());
    assert_eq!(app.ai.draft, prompt);
}

#[test]
fn m5p2b_1047_file_replaced_by_folder_requires_reselection() {
    let env = TestEnv::new("m5p2b_attachment_kinds");
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    let p = env.path("report.csv");
    std::fs::write(&p, b"1,2").unwrap();
    app.queue_read_only_attachments(vec![p.clone()]);
    consume(&mut app);
    let specs = app.ai.cached_specs();
    assert_eq!(specs.len(), 1);
    assert!(specs[0].virtual_path.starts_with("/files/"));
    assert!(crate::ai_sandbox::fs_guard::ReadOnlyMounts::from_specs(&specs).is_ok());
    std::fs::remove_file(&p).unwrap();
    std::fs::create_dir(&p).unwrap();
    app.queue_read_only_attachments(vec![p.clone()]);
    consume(&mut app);
    assert!(
        crate::ai_sandbox::fs_guard::ReadOnlyMounts::from_specs(&specs).is_err(),
        "a previously selected single file unexpectedly became a directory"
    );
    assert!(
        app.ai.status_hint.contains("重新选择"),
        "{}",
        app.ai.status_hint
    );
    app.ai.remove_sandbox_mount(0);
    app.queue_read_only_attachments(vec![p]);
    consume(&mut app);
    assert_eq!(app.ai.cached_specs()[0].virtual_path, "/input");
}
