#![cfg(test)]

use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use eframe::egui::{self, Pos2, RawInput, Rect, Vec2};
use serde_json::{Value as JsonValue, json};
use sheetcore::model::{Cell, Value, Workbook};

use crate::SheetApp;
use crate::ai_runtime::orchestrator::ToolOrchestrator;
use crate::ai_runtime::patch::{
    CollabDeliveryStatus, PatchCommitReceipt, PatchCommitStats, PatchPreview, PendingRoomTxKind,
    WorkbookPatch,
};
use crate::ai_runtime::protocol::{
    ApprovalDecision, ApprovalId, ApprovalPolicy, ApprovalRequest, WorkbookRevision,
};
use crate::ai_runtime::sandbox_backend::MontyBackend;
use crate::ai_runtime::skills::SkillRegistry;
use crate::ai_runtime::tools::{ToolRouter, register_builtin_tools};
use crate::ai_runtime::traits::{
    ApprovalPrompter, CancelToken, ReadQuery, SandboxSnapshot, SheetMetaSnapshot,
    StagedSandboxPatchBox, StaleCheckResult, ToolExecutionContext, ToolInvocation,
    WorkbookEnvSnapshot, WorkbookHostPort,
};
use crate::ai_sandbox::host_ops::StagedWorkbookPatch;
use crate::app_state::RightSidebarSlot;
use crate::backstage_ui::{OptionsCtx, show_options_dialog};
use crate::backup_center::types::{BackupCenterTab, BackupCenterUiState, BackupCenterView};
use crate::backup_center::ui::show_backup_center;
use crate::error_opts::ErrorCheckOptions;
use crate::frame_pipeline::normal_autosave_toggle_tooltip;
use crate::i18n::{self, AppLang};
use crate::session_lock;
use crate::test_env::TestEnv;
use crate::ui_prefs::UiPrefs;

struct LangGuard(AppLang);

impl LangGuard {
    fn set(lang: AppLang) -> Self {
        let prev = i18n::current_lang();
        i18n::set_current_lang(lang);
        Self(prev)
    }
}

impl Drop for LangGuard {
    fn drop(&mut self) {
        i18n::set_current_lang(self.0);
    }
}

fn collect_all_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
    fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
            egui::Shape::Vec(v) => {
                for s in v {
                    walk(s, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for cs in shapes {
        walk(&cs.shape, &mut out);
    }
    out
}

fn find_text_rect(shapes: &[egui::epaint::ClippedShape], exact: &str) -> Option<Rect> {
    fn walk(shape: &egui::Shape, exact: &str) -> Option<Rect> {
        match shape {
            egui::Shape::Text(t) if t.galley.text() == exact => {
                Some(Rect::from_min_size(t.pos, t.galley.size()))
            }
            egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, exact)),
            _ => None,
        }
    }
    shapes.iter().find_map(|cs| walk(&cs.shape, exact))
}

fn workspace_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/app must live two levels under workspace root")
        .to_path_buf()
}

// ============================================================================
// #8 (R01-root-standalone-tests) — Non-Git standalone fallback + ceiling check
// ============================================================================

#[test]
fn m5p3d1_8_standalone_non_git_copy_with_git_ceiling_fallback_and_explicit_base_rejection() {
    let env = TestEnv::new("m5p3d1-8-standalone-non-git");
    let standalone = env.path("standalone-src-copy");
    let sample_dir = standalone.join("crates/app/src");
    std::fs::create_dir_all(&sample_dir).unwrap();
    std::fs::write(sample_dir.join("sample.rs"), "pub fn ok() {}\n").unwrap();

    // Verify `git` itself reports this isolated directory is outside any Git repository
    // when GIT_CEILING_DIRECTORIES caps traversal at TestEnv::root().
    let probe = std::process::Command::new("git")
        .current_dir(&standalone)
        .env("GIT_CEILING_DIRECTORIES", env.root())
        .args(["rev-parse", "--git-dir"])
        .output()
        .expect("spawn git");
    assert!(
        !probe.status.success(),
        "isolated standalone copy must not belong to a Git repository"
    );

    assert_eq!(
        crate::arch_guard_tests::m6_base_git_fallback(&standalone),
        None,
        "standalone non-Git copy must resolve fallback base as None"
    );
    assert_eq!(
        crate::arch_guard_tests::m6_base_with_override(&standalone, None),
        Ok(None),
        "unset CELLAN_ARCH_DIFF_BASE in standalone copy must cleanly yield Ok(None)"
    );
    assert_eq!(
        crate::arch_guard_tests::m6_incremental_admission_for_root(&standalone, None),
        Ok(false),
        "standalone non-Git incremental admission must succeed cleanly without panicking"
    );

    // Explicitly configured invalid CELLAN_ARCH_DIFF_BASE must always fail closed.
    let bad_hex = "g".repeat(40);
    for bad in ["", "HEAD^", "not-a-commit", bad_hex.as_str()] {
        assert!(
            crate::arch_guard_tests::m6_base_with_override(&standalone, Some(bad)).is_err(),
            "invalid explicit CELLAN_ARCH_DIFF_BASE `{bad}` must fail"
        );
        assert!(
            crate::arch_guard_tests::m6_incremental_admission_for_root(&standalone, Some(bad))
                .is_err(),
            "incremental admission must reject invalid explicit base `{bad}`"
        );
    }

    // Even a syntactically valid 40-hex commit ID on a non-Git standalone copy must fail closed.
    let valid_hex = "a".repeat(40);
    assert_eq!(
        crate::arch_guard_tests::m6_base_with_override(&standalone, Some(&valid_hex)),
        Ok(Some(valid_hex.clone()))
    );
    assert!(
        crate::arch_guard_tests::m6_incremental_admission_for_root(&standalone, Some(&valid_hex))
            .is_err(),
        "explicit 40-hex base in a non-Git copy must fail closed rather than silently skipping"
    );

    // Even if a standalone archive is unpacked beneath a parent Git repo, missing `.git`
    // at the unpacked root still resolves to None.
    let parent_repo = env.path("parent-repo");
    std::fs::create_dir_all(&parent_repo).unwrap();
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(&parent_repo)
            .env("GIT_CEILING_DIRECTORIES", env.root())
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "test@cellan.local"]);
    run_git(&["config", "user.name", "CELLAN Test"]);
    run_git(&["config", "commit.gpgsign", "false"]);
    std::fs::write(parent_repo.join("root.txt"), "v1\n").unwrap();
    run_git(&["add", "root.txt"]);
    run_git(&["commit", "-q", "-m", "init"]);

    let nested_standalone = parent_repo.join("unpacked-source");
    std::fs::create_dir_all(&nested_standalone).unwrap();
    assert_eq!(
        crate::arch_guard_tests::m6_base_git_fallback(&nested_standalone),
        None,
        "unpacked non-Git copy nested under a parent Git repo must still yield None"
    );
}

// ============================================================================
// #670 (R05-coverage-fw-real-address) — Deterministic timeout stub probe
// ============================================================================

#[test]
fn m5p3d1_670_timeout_stub_probe_is_deterministic_without_real_network() {
    let env = TestEnv::new("m5p3d1-670-timeout-stub");
    let file = env.path("shared_fw.xlsx");
    std::fs::write(&file, b"x").unwrap();
    session_lock::ensure_sidecar_dir(&file).unwrap();

    // Verify sharing_fixes_tests.rs no longer probes RFC1112 240.0.0.1 on real OS sockets.
    let sharing_tests_src = std::fs::read_to_string(
        workspace_root().join("crates/app/src/sharing_fixes_tests.rs"),
    )
    .expect("read sharing_fixes_tests.rs");
    assert!(
        !sharing_tests_src.contains("240.0.0.1"),
        "sharing_fixes_tests.rs must use the deterministic 10.255.255.x timeout stub instead of 240.0.0.1"
    );

    // 10.255.255.1:7878 hits session_lock's deterministic timeout stub (never OS ECONNREFUSED).
    let skewed_beat = session_lock::now_secs().saturating_sub(60);
    let started_ms = session_lock::now_ms().saturating_sub(60_000);
    let card_path = session_lock::lock_path(&file);
    std::fs::write(
        &card_path,
        format!(
            "version=2\nfile=shared_fw.xlsx\nhost=10.255.255.1:7878\nhosts=10.255.255.1:7878\nuser=FWHost\nmachine=FW-HOST\npid=9999\nbeat={skewed_beat}\nsession=sess-stub-fw\nstarted_ms={started_ms}\npeers=2\n"
        ),
    )
    .unwrap();
    let info = session_lock::read(&file).expect("read lock card");
    assert!(!session_lock::is_fresh(&info));
    assert_eq!(
        session_lock::probe_host_for_file(&file, &info),
        session_lock::HostLiveness::UnreachableButFresh,
        "fresh mtime + deterministic 10.255.255.1 timeout stub must deterministically yield UnreachableButFresh"
    );

    // Backdating file mtime beyond STALE_SECS deterministically transitions to Dead.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&card_path)
        .unwrap()
        .set_modified(
            std::time::SystemTime::now() - Duration::from_secs(session_lock::STALE_SECS + 60),
        )
        .unwrap();
    assert_eq!(
        session_lock::probe_host_for_file(&file, &info),
        session_lock::HostLiveness::Dead,
        "stale mtime + deterministic timeout stub must yield Dead"
    );
}

// ============================================================================
// #688 (R05-coverage-test-unjoined-room) — RAII mock listener cleanup
// ============================================================================

#[test]
fn m5p3d1_688_mock_room_listener_releases_thread_and_port_on_drop() {
    let greeting = serde_json::to_string(&sheetcore::sync::Msg::ChallengeSalt {
        nonce: 7,
        salt: sheetcore::wire::b64_encode(&[3; 16]),
        room_salt: sheetcore::wire::b64_encode(&[4; 16]),
        protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
        min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
        room_tag: session_lock::room_tag("sess-mock-cleanup"),
    })
    .unwrap();
    let mock = session_lock::test_mock_room::MockRoomListener::start(greeting.clone());
    let sock = mock.socket_addr();
    let exited = mock.exited_flag();
    assert!(!exited.load(Ordering::Acquire));

    {
        let client = TcpStream::connect_timeout(&sock, Duration::from_secs(1))
            .expect("connect to active mock room listener");
        let _ = client.set_read_timeout(Some(Duration::from_secs(1)));
        let mut line = String::new();
        BufReader::new(client).read_line(&mut line).unwrap();
        assert_eq!(line.trim_end_matches(['\r', '\n']), greeting);
    }

    drop(mock);
    assert!(
        exited.load(Ordering::Acquire),
        "MockRoomListener background thread must exit and join on drop"
    );
    assert!(
        TcpStream::connect_timeout(&sock, Duration::from_millis(200)).is_err(),
        "MockRoomListener port must refuse connections after drop"
    );
}

// ============================================================================
// #829 (R06-root-bc-always) — Backup Center settings copy (ZH & EN)
// ============================================================================

#[test]
fn m5p3d1_829_backup_center_settings_copy_distinguishes_manual_and_autosave_cooldown_zh_and_en() {
    let _env = TestEnv::new("m5p3d1-829-bc-settings-copy");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0_f32, 760.0_f32));

    let mut view = BackupCenterView::default();
    view.open = true;

    let render_texts = |lang: AppLang| -> String {
        let _lang_guard = LangGuard::set(lang);
        let mut ui_state = BackupCenterUiState::default();
        ui_state.active_tab = BackupCenterTab::Settings;
        let mut out = None;
        for _ in 0..2 {
            out = Some(ctx.run(
                RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    let _ = show_backup_center(ctx, &view, &mut ui_state);
                },
            ));
        }
        collect_all_texts(&out.unwrap().shapes).join("\n")
    };

    let zh = render_texts(AppLang::ZhCn);
    assert!(
        !zh.contains("每次保存文档时自动留存一份历史快照"),
        "ZH Backup Center settings must not promise unconditional per-save snapshots:\n{zh}"
    );
    assert!(
        zh.contains("手动保存") && zh.contains("连续自动保存") && zh.contains("合并") && zh.contains("冷却"),
        "ZH Backup Center settings must distinguish manual saves from coalesced/skipped auto-saves within cooldown:\n{zh}"
    );

    let en = render_texts(AppLang::EnUs);
    assert!(
        !en.contains("whenever the workbook is saved"),
        "EN Backup Center settings must not promise unconditional per-save snapshots:\n{en}"
    );
    assert!(
        en.contains("Manual saves")
            && en.contains("auto-saves")
            && en.contains("coalesce")
            && en.contains("cooldown"),
        "EN Backup Center settings must distinguish manual saves from coalesced/skipped auto-saves within cooldown:\n{en}"
    );
}

// ============================================================================
// #1663 (R11-coverage-update-query-redirection) — Redirect path preservation
// ============================================================================

#[test]
fn m5p3d1_1663_resolve_redirect_target_preserves_resource_path_on_query_only_location() {
    let cases: &[(&str, &str, &str, &str)] = &[
        // Query-only redirects preserve manifest & installer filenames and replace prior query.
        (
            "http://127.0.0.1:8080/r/manifest.txt",
            "?v=219",
            "127.0.0.1:8080",
            "/r/manifest.txt?v=219",
        ),
        (
            "http://127.0.0.1:8080/r/CELLAN.exe?old=1",
            "?v=219",
            "127.0.0.1:8080",
            "/r/CELLAN.exe?v=219",
        ),
        (
            "http://127.0.0.1:8080/r/CELLAN.exe?old=1",
            "?v=219#section",
            "127.0.0.1:8080",
            "/r/CELLAN.exe?v=219",
        ),
        (
            "http://127.0.0.1:8080/manifest.txt",
            "?token=a:b",
            "127.0.0.1:8080",
            "/manifest.txt?token=a:b",
        ),
        (
            "http://127.0.0.1:8080/?old=1",
            "?new=2",
            "127.0.0.1:8080",
            "/?new=2",
        ),
        // Normal relative filenames still resolve relative to directory prefix.
        (
            "http://127.0.0.1:8080/r/manifest.txt",
            "other.txt",
            "127.0.0.1:8080",
            "/r/other.txt",
        ),
        (
            "http://127.0.0.1:8080/r/CELLAN.exe?old=1",
            "CELLAN-2.19.exe?sig=1",
            "127.0.0.1:8080",
            "/r/CELLAN-2.19.exe?sig=1",
        ),
        // Root-relative, scheme-relative, and full http URL redirects stay intact.
        (
            "http://127.0.0.1:8080/r/manifest.txt",
            "/v2/manifest.txt?v=219",
            "127.0.0.1:8080",
            "/v2/manifest.txt?v=219",
        ),
        (
            "http://127.0.0.1:8080/r/manifest.txt",
            "//127.0.0.1:9000/v3/CELLAN.exe?v=219",
            "127.0.0.1:9000",
            "/v3/CELLAN.exe?v=219",
        ),
        (
            "http://127.0.0.1:8080/r/manifest.txt",
            "http://127.0.0.1:9001/rel/manifest.txt?v=219",
            "127.0.0.1:9001",
            "/rel/manifest.txt?v=219",
        ),
    ];

    for &(cur, loc, exp_host, exp_path) in cases {
        let got = crate::update::resolve_redirect_target_for_test(cur, loc)
            .unwrap_or_else(|e| panic!("redirect ({cur}, {loc}) unexpectedly failed: {e}"));
        assert_eq!(
            got,
            (exp_host.to_owned(), exp_path.to_owned()),
            "mismatch for current={cur} location={loc}"
        );
    }

    // Unsupported schemes remain rejected.
    assert!(
        crate::update::resolve_redirect_target_for_test(
            "http://127.0.0.1:8080/r/manifest.txt",
            "https://example.invalid/manifest.txt",
        )
        .is_err()
    );
}

// ============================================================================
// #1666 (R11-root-save-manual) — 4-way (autosave, autorecover) matrix + copy
// ============================================================================

#[test]
fn m5p3d1_1666_autosave_autorecover_four_matrix_close_prompt_and_copy_zh_en() {
    let env = TestEnv::new("m5p3d1-1666-save-recovery-matrix");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0_f32, 760.0_f32));

    // Part A: Exercise all 4 combinations of (autosave, autorecover).
    for (idx, (autosave, autorecover)) in [
        (true, true),
        (true, false),
        (false, true),
        (false, false),
    ]
    .into_iter()
    .enumerate()
    {
        let _zh = LangGuard::set(AppLang::ZhCn);
        let path = env.path(&format!("matrix_{idx}.xlsx"));
        let mut init_wb = Workbook::new_blank();
        init_wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("disk-v1".into()),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(&path, &init_wb).unwrap();

        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = autosave;
        app.app.prefs.autosave = autosave;
        app.app.prefs.autorecover = autorecover;
        app.app.prefs.autorecover_secs = 10;
        app.app.prefs.backup_enabled = false;
        app.doc.collab.auto_share = false;
        app.doc.collab.awaiting_initial_discovery = false;
        app.wb = sheetcore::xlsx::load(&path).unwrap();

        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.begin_edit(Some("unsaved-edit".into()));
        assert!(app.commit_edit(None));
        assert!(app.wb.dirty);

        app.app.last_typing_input = None;
        let past_edit = Instant::now() - Duration::from_secs(15);
        app.tasks.last_edit = Some(past_edit);
        app.tasks.autosave_dirty_since = Some(past_edit);
        app.app.recovery_last_tick = Instant::now() - Duration::from_secs(30);

        if !autosave {
            // 1. Background autosave must stay idle and leave disk untouched.
            app.tick_autosave(Some(&ctx));
            assert!(
                app.tasks.saving.is_none(),
                "autosave=false must never start a background save"
            );
            assert_eq!(
                sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
                Value::Text("disk-v1".into())
            );

            // 2. AutoRecover runs strictly according to the independent `autorecover` switch.
            if autorecover {
                let dl = Instant::now() + Duration::from_secs(5);
                while app.app.recovery_saved_gen.get(&app.doc_uid) != Some(&app.doc_gen)
                    && Instant::now() < dl
                {
                    app.tick_recovery(&ctx);
                    std::thread::sleep(Duration::from_millis(15));
                }
                assert_eq!(
                    app.app.recovery_saved_gen.get(&app.doc_uid),
                    Some(&app.doc_gen),
                    "autosave=false, autorecover=true must create a recovery draft"
                );
            } else {
                app.tick_recovery(&ctx);
                assert!(
                    app.app.recovery_inflight_gen.is_empty()
                        && app.app.recovery_saved_gen.is_empty(),
                    "autosave=false, autorecover=false must NOT create any recovery draft"
                );
            }

            // 3. Closing a dirty named local workbook with autosave=false prompts confirmation
            //    and does NOT silently overwrite the file on disk.
            app.request_close_tab(0);
            assert_eq!(
                app.workspace.tab_close_confirm,
                Some(app.doc_uid),
                "closing dirty named workbook with autosave=false must open close confirmation"
            );
            assert!(app.tasks.saving.is_none());
            assert_eq!(
                sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
                Value::Text("disk-v1".into()),
                "close prompt must NOT silently write back to disk"
            );

            // 4. Clicking Cancel on the close confirmation keeps the tab open and dirty.
            let mut out0 = None;
            for _ in 0..2 {
                out0 = Some(ctx.run(
                    RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ctx| crate::doc_io::dialogs::tab_close_confirm_dialog(&mut *app, ctx),
                ));
            }
            let cancel_pos = find_text_rect(&out0.unwrap().shapes, "取消")
                .expect("Cancel button must be visible in close confirmation dialog")
                .center();
            for pressed in [true, false] {
                let _ = ctx.run(
                    RawInput {
                        screen_rect: Some(screen),
                        events: vec![
                            egui::Event::PointerMoved(cancel_pos),
                            egui::Event::PointerButton {
                                pos: cancel_pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ],
                        ..Default::default()
                    },
                    |ctx| crate::doc_io::dialogs::tab_close_confirm_dialog(&mut *app, ctx),
                );
            }
            assert!(
                app.workspace.tab_close_confirm.is_none(),
                "clicking Cancel must dismiss close confirmation"
            );
            assert_eq!(app.workspace.tabs.len(), 1);
            assert!(app.wb.dirty, "cancelling close must preserve dirty unsaved state");
            assert_eq!(
                app.wb.sheet(0).value(0, 0),
                Value::Text("unsaved-edit".into())
            );
            assert_eq!(
                sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
                Value::Text("disk-v1".into()),
                "cancelling close must leave disk file untouched"
            );
        } else {
            // 1. Named workbook with autosave=true writes back via tick_autosave.
            app.tick_autosave(Some(&ctx));
            assert!(
                app.tasks.saving.is_some(),
                "autosave=true must dispatch background writeback for dirty named workbook"
            );
            let dl = Instant::now() + Duration::from_secs(5);
            while app.tasks.saving.is_some() && Instant::now() < dl {
                crate::doc_io::save::poll_save(&mut *app);
                std::thread::sleep(Duration::from_millis(15));
            }
            assert!(app.tasks.saving.is_none());
            assert_eq!(
                sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
                Value::Text("unsaved-edit".into()),
                "autosave=true must write changes back to disk"
            );

            // 2. Verify independent `autorecover` behavior on a dirty untitled workbook
            //    even when `autosave=true`.
            let mut untitled = SheetApp::new_with_context(&ctx, None);
            untitled.workspace.show_start = false;
            untitled.workspace.has_open_workbook = true;
            untitled.app.autosave = true;
            untitled.app.prefs.autosave = true;
            untitled.app.prefs.autorecover = autorecover;
            untitled.app.prefs.autorecover_secs = 10;
            untitled.app.prefs.backup_enabled = false;
            untitled.doc.collab.auto_share = false;
            untitled.sel = (0, 0);
            untitled.sel_end = (0, 0);
            untitled.begin_edit(Some("untitled-draft".into()));
            assert!(untitled.commit_edit(None));
            untitled.app.last_typing_input = None;
            untitled.tasks.last_edit = Some(Instant::now() - Duration::from_secs(15));
            untitled.app.recovery_last_tick = Instant::now() - Duration::from_secs(30);

            if autorecover {
                let dl2 = Instant::now() + Duration::from_secs(5);
                while untitled.app.recovery_saved_gen.get(&untitled.doc_uid)
                    != Some(&untitled.doc_gen)
                    && Instant::now() < dl2
                {
                    untitled.tick_recovery(&ctx);
                    std::thread::sleep(Duration::from_millis(15));
                }
                assert_eq!(
                    untitled.app.recovery_saved_gen.get(&untitled.doc_uid),
                    Some(&untitled.doc_gen),
                    "autosave=true, autorecover=true must save recovery draft for untitled workbook"
                );
            } else {
                untitled.tick_recovery(&ctx);
                assert!(
                    untitled.app.recovery_inflight_gen.is_empty()
                        && untitled.app.recovery_saved_gen.is_empty(),
                    "autosave=true, autorecover=false must NOT create recovery drafts"
                );
            }
        }
    }

    // Part B: Verify ZH & EN copy across AutoSave tooltip, Options -> Save & Recovery,
    // and Document Recovery empty panel when AutoRecover is off.
    for lang in [AppLang::ZhCn, AppLang::EnUs] {
        let _lang_guard = LangGuard::set(lang);
        let is_en = lang == AppLang::EnUs;

        for (autosave, autorecover) in [(true, true), (true, false), (false, true), (false, false)]
        {
            let tip = normal_autosave_toggle_tooltip(false, autosave, autorecover);
            if is_en {
                assert!(
                    !tip.contains("while keeping AutoRecover drafts"),
                    "EN tooltip must not falsely claim drafts are unconditionally kept: {tip}"
                );
                assert!(
                    tip.contains("prompts for confirmation") && tip.contains("AutoRecover"),
                    "EN tooltip ({autosave}, {autorecover}) must distinguish writeback, close prompt, and independent AutoRecover: {tip}"
                );
                if !autorecover {
                    assert!(
                        tip.contains("no crash-recovery drafts are created"),
                        "EN tooltip must state no drafts are created when autorecover=false: {tip}"
                    );
                }
                if !autosave {
                    assert!(
                        tip.contains("not silently written back"),
                        "EN tooltip must state no silent writeback when autosave=false: {tip}"
                    );
                }
            } else {
                assert!(
                    !tip.contains("同时自动在独立恢复区保留草稿"),
                    "ZH tooltip must not falsely claim drafts are unconditionally kept: {tip}"
                );
                assert!(
                    tip.contains("询问") && tip.contains("自动恢复草稿"),
                    "ZH tooltip ({autosave}, {autorecover}) must distinguish writeback, close prompt, and independent AutoRecover: {tip}"
                );
                if !autorecover {
                    assert!(
                        tip.contains("不会生成异常退出恢复草稿"),
                        "ZH tooltip must state no drafts are created when autorecover=false: {tip}"
                    );
                }
                if !autosave {
                    assert!(
                        tip.contains("不会在后台或关闭时静默写回"),
                        "ZH tooltip must state no silent writeback when autosave=false: {tip}"
                    );
                }
            }
        }

        // Options -> Save & Recovery rendered in both autorecover=true and autorecover=false.
        for autorecover in [true, false] {
            let mut open = true;
            let mut tab = 1u8;
            let mut prefs = UiPrefs::default();
            prefs.autorecover = autorecover;
            let mut autosave = false;
            let mut ec = ErrorCheckOptions::default();
            let mut manual_calc = false;
            let mut wb_calc_manual = false;
            let mut calc_iterate = false;
            let mut calc_max_iterations = 100u32;
            let mut calc_max_change = 0.001_f64;

            let mut out = None;
            for _ in 0..2 {
                out = Some(ctx.run(
                    RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ctx| {
                        let mut opts = OptionsCtx {
                            open: &mut open,
                            tab: &mut tab,
                            prefs: &mut prefs,
                            autosave: &mut autosave,
                            ec: &mut ec,
                            manual_calc: &mut manual_calc,
                            wb_calc_manual: &mut wb_calc_manual,
                            calc_iterate: &mut calc_iterate,
                            calc_max_iterations: &mut calc_max_iterations,
                            calc_max_change: &mut calc_max_change,
                            my_name: "Tester",
                            wheel_scroll_lines: 3,
                            has_wb_path: true,
                        };
                        let _ = show_options_dialog(ctx, &mut opts);
                    },
                ));
            }
            let txt = collect_all_texts(&out.unwrap().shapes).join("\n");
            if is_en {
                assert!(
                    txt.contains("AutoSave and AutoRecover are independent")
                        && txt.contains("prompts for confirmation"),
                    "EN Options Save & Recovery must distinguish AutoSave, close confirmation, and AutoRecover:\n{txt}"
                );
                if !autorecover {
                    assert!(
                        txt.contains("no crash-recovery drafts will be created"),
                        "EN Options must explicitly note no drafts when autorecover=false:\n{txt}"
                    );
                }
            } else {
                assert!(
                    txt.contains("相互独立") && txt.contains("不会静默写入"),
                    "ZH Options Save & Recovery must distinguish AutoSave, close confirmation, and AutoRecover:\n{txt}"
                );
                if !autorecover {
                    assert!(
                        txt.contains("不会生成异常退出恢复草稿"),
                        "ZH Options must explicitly note no drafts when autorecover=false:\n{txt}"
                    );
                }
            }
        }

        // Document Recovery panel empty state when autorecover=false.
        let mut rec_app = SheetApp::new_with_context(&ctx, None);
        rec_app.app.prefs.lang = lang as u8;
        i18n::set_current_lang(lang);
        rec_app.workspace.show_start = false;
        rec_app.workspace.has_open_workbook = true;
        rec_app.app.prefs.autorecover = false;
        rec_app.app.recovery_orphans.clear();
        rec_app.open_non_ai_sidebar(RightSidebarSlot::Recovery);
        let mut out_rec = None;
        for _ in 0..2 {
            out_rec = Some(ctx.run(
                RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| rec_app.recovery_dialog(ctx),
            ));
        }
        let rec_txt = collect_all_texts(&out_rec.unwrap().shapes).join("\n");
        if is_en {
            assert!(
                rec_txt.contains("AutoRecover drafts are currently off"),
                "EN Recovery panel empty state must reflect autorecover=false:\n{rec_txt}"
            );
        } else {
            assert!(
                rec_txt.contains("自动恢复草稿当前已关闭"),
                "ZH Recovery panel empty state must reflect autorecover=false:\n{rec_txt}"
            );
        }
    }
}

// ============================================================================
// #962 — Doc `run_python` slice JSON execution + legacy `repeat` rejection
// ============================================================================

enum DocTestRpc {
    CurrentRevision(mpsc::SyncSender<WorkbookRevision>),
    EnvSnapshot(mpsc::SyncSender<WorkbookEnvSnapshot>),
    CaptureSnapshot(mpsc::SyncSender<SandboxSnapshot>),
    CommitStaged(
        StagedSandboxPatchBox,
        Option<WorkbookRevision>,
        mpsc::SyncSender<Result<PatchCommitReceipt, String>>,
    ),
}

struct SheetAppTestHostPort {
    tx: mpsc::Sender<DocTestRpc>,
}

impl WorkbookHostPort for SheetAppTestHostPort {
    fn current_revision(&self) -> Result<WorkbookRevision, String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.tx
            .send(DocTestRpc::CurrentRevision(tx))
            .map_err(|_| "rpc closed".to_owned())?;
        rx.recv().map_err(|_| "rpc recv closed".to_owned())
    }

    fn environment_snapshot(&self) -> Result<WorkbookEnvSnapshot, String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.tx
            .send(DocTestRpc::EnvSnapshot(tx))
            .map_err(|_| "rpc closed".to_owned())?;
        rx.recv().map_err(|_| "rpc recv closed".to_owned())
    }

    fn check_staleness(&self, expected: WorkbookRevision) -> Result<StaleCheckResult, String> {
        let cur = self.current_revision()?;
        Ok(StaleCheckResult {
            is_stale: cur != expected,
            current_revision: cur,
            reason: None,
        })
    }

    fn execute_read(
        &self,
        _query: ReadQuery,
        _cancel: &CancelToken,
    ) -> Result<JsonValue, String> {
        Ok(json!({}))
    }

    fn preview_patch(
        &self,
        _patch: &WorkbookPatch,
        _cancel: &CancelToken,
    ) -> Result<PatchPreview, String> {
        Err("unused in run_python doc regression".to_owned())
    }

    fn commit_patch(
        &self,
        _patch: WorkbookPatch,
        _cancel: &CancelToken,
    ) -> Result<PatchCommitReceipt, String> {
        Err("unused in run_python doc regression".to_owned())
    }

    fn capture_sandbox_snapshot(
        &self,
        _require_calculated: bool,
        _cancel: &CancelToken,
    ) -> Result<SandboxSnapshot, String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.tx
            .send(DocTestRpc::CaptureSnapshot(tx))
            .map_err(|_| "rpc closed".to_owned())?;
        rx.recv().map_err(|_| "rpc recv closed".to_owned())
    }

    fn commit_staged_sandbox_patch(
        &self,
        patch: StagedSandboxPatchBox,
        expected_revision: Option<WorkbookRevision>,
        _cancel: &CancelToken,
    ) -> Result<PatchCommitReceipt, String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.tx
            .send(DocTestRpc::CommitStaged(patch, expected_revision, tx))
            .map_err(|_| "rpc closed".to_owned())?;
        rx.recv().map_err(|_| "rpc recv closed".to_owned())?
    }

    fn await_room_receipt(
        &self,
        _room_tx_id: u64,
        _kind: PendingRoomTxKind,
        _cancel: &CancelToken,
    ) -> Result<PatchCommitReceipt, String> {
        Err("unused in local doc regression".to_owned())
    }
}

struct CountingApprovePrompter {
    seq: AtomicU64,
    prompts: AtomicUsize,
}

impl CountingApprovePrompter {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(1),
            prompts: AtomicUsize::new(0),
        }
    }

    fn prompt_count(&self) -> usize {
        self.prompts.load(Ordering::Acquire)
    }
}

impl ApprovalPrompter for CountingApprovePrompter {
    fn request_approval(&self, _request: ApprovalRequest) -> Result<ApprovalDecision, String> {
        self.prompts.fetch_add(1, Ordering::AcqRel);
        Ok(ApprovalDecision::Approve)
    }

    fn next_approval_id(&self) -> ApprovalId {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }
}

fn extract_doc_run_python_json(md: &str) -> JsonValue {
    let mut rest = md;
    while let Some(pos) = rest.find("```json") {
        let after_fence = &rest[pos + "```json".len()..];
        let after_nl = after_fence
            .strip_prefix("\r\n")
            .or_else(|| after_fence.strip_prefix('\n'))
            .unwrap_or(after_fence);
        if let Some(end) = after_nl.find("```") {
            let body = after_nl[..end].trim();
            if body.contains("\"run_python\"") {
                return serde_json::from_str(body)
                    .unwrap_or_else(|e| panic!("failed to parse doc run_python JSON: {e}\n{body}"));
            }
            rest = &after_nl[end + 3..];
        } else {
            break;
        }
    }
    panic!("could not find ```json run_python snippet in docs/feature-development-guide.md");
}

fn run_tool_against_sheet_app(
    app: &mut SheetApp,
    name: &str,
    arguments: JsonValue,
) -> (crate::ai_runtime::traits::ToolExecutionResult, usize) {
    let (rpc_tx, rpc_rx) = mpsc::channel::<DocTestRpc>();
    let host = Arc::new(SheetAppTestHostPort { tx: rpc_tx });
    let router = Arc::new(ToolRouter::new());
    let skills = Arc::new(SkillRegistry::with_builtins());
    register_builtin_tools(&router, skills);
    let orchestrator = Arc::new(ToolOrchestrator::new());
    let backend = Arc::new(MontyBackend::new());
    let prompter = Arc::new(CountingApprovePrompter::new());
    let prompter_bg = Arc::clone(&prompter);
    let inv = ToolInvocation {
        turn_id: 1,
        call_id: "doc_slice_call".to_owned(),
        name: name.to_owned(),
        arguments,
    };

    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        let cancel = CancelToken::new();
        let ctx = ToolExecutionContext {
            host: host.as_ref(),
            code_backend: Some(backend.as_ref()),
            approval_policy: ApprovalPolicy::OnRequest,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };
        let outcome = orchestrator.execute_single(&inv, router.as_ref(), &ctx, prompter_bg.as_ref());
        let _ = done_tx.send(outcome.result);
    });

    let rev_of = |a: &SheetApp| WorkbookRevision::new(a.doc_uid, a.doc_gen, a.workspace.wb_epoch);
    let dl = Instant::now() + Duration::from_secs(30);
    let result = loop {
        while let Ok(msg) = rpc_rx.try_recv() {
            match msg {
                DocTestRpc::CurrentRevision(reply) => {
                    let _ = reply.send(rev_of(app));
                }
                DocTestRpc::EnvSnapshot(reply) => {
                    let active = app.wb.sheet(app.sheet_idx);
                    let sheet_metas = app
                        .wb
                        .sheets
                        .iter()
                        .enumerate()
                        .map(|(index, sh)| SheetMetaSnapshot {
                            index,
                            identity: sh.identity,
                            name: sh.name.clone(),
                            hidden: sh.is_hidden(),
                            protected: sh.protection.is_some(),
                            used_bounds: sh.used_bounds(),
                            cell_rev: sh.cell_revision(),
                            coord_rev: sh.coordinate_revision(),
                        })
                        .collect();
                    let _ = reply.send(WorkbookEnvSnapshot {
                        revision: rev_of(app),
                        active_sheet_idx: app.sheet_idx,
                        active_sheet_name: active.name.clone(),
                        active_sheet_identity: active.identity,
                        sheet_metas,
                        ..WorkbookEnvSnapshot::default()
                    });
                }
                DocTestRpc::CaptureSnapshot(reply) => {
                    let _ = reply.send(SandboxSnapshot::new(
                        rev_of(app),
                        true,
                        app.sheet_idx,
                        app.wb.clone(),
                    ));
                }
                DocTestRpc::CommitStaged(patch_box, expected_rev, reply) => {
                    let cur = rev_of(app);
                    if expected_rev.is_some() && expected_rev != Some(cur) {
                        let _ = reply.send(Err("revision mismatch during slice commit".to_owned()));
                        continue;
                    }
                    let Ok(staged) = patch_box.downcast::<StagedWorkbookPatch>() else {
                        let _ = reply.send(Err("expected StagedWorkbookPatch".to_owned()));
                        continue;
                    };
                    let summary = staged.summary_lines().join("；");
                    let res = staged.commit_to_app(app).map(|receipt| PatchCommitReceipt {
                        summary,
                        mutated_workbook: receipt.mutated_workbook,
                        undo_ids: receipt.undo_ids,
                        collab: CollabDeliveryStatus::LocalCommitted,
                        revision_after: rev_of(app),
                        active_sheet: receipt.active_sheet,
                        stats: PatchCommitStats {
                            cells_written: receipt.stats.cells_written,
                            images_inserted: receipt.stats.images_inserted,
                            sheets_created: receipt.stats.sheets_created,
                            sheets_renamed: receipt.stats.sheets_renamed,
                            ..PatchCommitStats::default()
                        },
                        details: json!({}),
                    });
                    let _ = reply.send(res);
                }
            }
        }
        if let Ok(res) = done_rx.try_recv() {
            break res;
        }
        assert!(
            Instant::now() < dl,
            "timed out executing run_python tool against SheetApp"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    worker.join().expect("join tool worker");
    (result, prompter.prompt_count())
}

#[test]
fn m5p3d1_962_doc_run_python_slice_executes_1_to_1000_and_legacy_repeat_is_rejected() {
    let _env = TestEnv::new("m5p3d1-962-doc-slice-and-repeat");
    let ctx = egui::Context::default();

    // (a) Extract the actual `run_python` JSON snippet from docs/feature-development-guide.md,
    // parse it, execute it via the real Monty slice runner, and assert A1:A1000 == 1..=1000.
    let doc_path = workspace_root().join("docs/feature-development-guide.md");
    let doc_md = std::fs::read_to_string(&doc_path).expect("read docs/feature-development-guide.md");
    let doc_call = extract_doc_run_python_json(&doc_md);
    assert_eq!(doc_call["name"], json!("run_python"));
    let doc_args = doc_call["arguments"].clone();
    assert_eq!(doc_args["slice"]["mode"], json!("workbook"));
    assert_eq!(doc_args["slice"]["total"], json!(1000));
    assert_eq!(doc_args["slice"]["batch_size"], json!(100));
    assert!(doc_args.get("repeat").is_none());

    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;
    app.doc.collab.auto_share = false;

    let (res, prompts) = run_tool_against_sheet_app(&mut app, "run_python", doc_args.clone());
    assert!(res.ok, "doc run_python slice call must succeed: {:?}", res.output);
    assert_eq!(prompts, 1, "sliced run_python must ask approval exactly once");
    assert_eq!(res.output["slice_report"]["batches_completed"], json!(10));
    assert_eq!(res.output["slice_report"]["completed"], json!(1000));
    assert_eq!(res.output["slice_report"]["cells_written"], json!(1000));
    for r in 0..1000u32 {
        assert_eq!(
            app.wb.sheet(0).value(r, 0),
            Value::Number(f64::from(r + 1)),
            "row {} (A{}) must equal {}",
            r,
            r + 1,
            r + 1
        );
    }

    // (b) Replace `"slice"` with legacy `"repeat"` and assert explicit rejection (not silent no-op).
    let mut legacy_args = doc_args;
    let slice_val = legacy_args
        .as_object_mut()
        .expect("arguments must be JSON object")
        .remove("slice")
        .expect("doc arguments must contain slice");
    legacy_args
        .as_object_mut()
        .unwrap()
        .insert("repeat".to_owned(), slice_val);

    let router = ToolRouter::new();
    register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));
    let val_err = router
        .get("run_python")
        .expect("run_python registered")
        .validate_arguments(&legacy_args)
        .expect_err("legacy `repeat` argument must be rejected by validate_arguments");
    assert!(
        val_err.contains("repeat") && val_err.contains("slice"),
        "rejection error must mention `repeat` and direct caller to `slice`: {val_err}"
    );

    let mut fresh_app = SheetApp::new_with_context(&ctx, None);
    fresh_app.workspace.show_start = false;
    fresh_app.workspace.has_open_workbook = true;
    fresh_app.app.autosave = false;
    fresh_app.app.prefs.autorecover = false;
    fresh_app.app.prefs.backup_enabled = false;
    fresh_app.doc.collab.auto_share = false;

    let (rej_res, rej_prompts) = run_tool_against_sheet_app(&mut fresh_app, "run_python", legacy_args);
    assert!(
        !rej_res.ok,
        "legacy `repeat` must fail instead of silently running without slicing: {:?}",
        rej_res.output
    );
    assert_eq!(
        rej_prompts, 0,
        "invalid legacy `repeat` must be rejected before prompting approval"
    );
    let rej_text = rej_res.output.to_string();
    assert!(
        rej_text.contains("repeat") && rej_text.contains("slice"),
        "rejected tool output must explain replacing `repeat` with `slice`: {rej_text}"
    );
    assert_eq!(
        fresh_app.wb.sheet(0).value(0, 0),
        Value::Empty,
        "rejected legacy `repeat` must not mutate workbook cells"
    );
}
