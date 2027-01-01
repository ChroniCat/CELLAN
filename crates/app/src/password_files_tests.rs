//! 带打开密码的文件在客户端里的真实路径：打开、改密码、取消、读取别的文件、受邀者另存。

use crate::doc_io::{self, dialogs::EncryptDialog};
use crate::file_password::Reader;
use crate::test_env::TestEnv;
use crate::{SheetApp, session_lock, small_dialogs};
use eframe::egui;
use sheetcore::crypto::{self, EncryptionSettings, OpenDenied};
use sheetcore::{Cell, Value, Workbook, xlsx};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DEFAULT: &str = "VelvetSweatshop";

fn cell(text: &str) -> Cell {
    Cell { value: Value::text(text), formula: None }
}

fn book(text: &str, password: Option<&str>) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, cell("项目"));
    wb.sheet_mut(0).set(1, 0, cell(text));
    // 测试文件少迭代几次，省时间。
    wb.encryption =
        password.map(|p| EncryptionSettings { password: p.into(), spin: 1000 });
    wb
}

fn write(env: &TestEnv, name: &str, password: Option<&str>) -> PathBuf {
    let path = env.path(name);
    xlsx::save_atomic(&path, &book(name, password)).unwrap();
    path
}

fn new_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app
}

fn until(app: &mut SheetApp, mut done: impl FnMut(&mut SheetApp) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done(app) {
        assert!(Instant::now() < deadline, "等待超时：{}", app.status);
        std::thread::sleep(Duration::from_millis(3));
    }
}

fn frame(
    ctx: &egui::Context,
    events: Vec<egui::Event>,
    draw: &mut dyn FnMut(&egui::Context),
) -> Vec<(String, egui::Pos2)> {
    fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
        match shape {
            egui::Shape::Text(t) => {
                out.push((t.galley.text().to_owned(), t.pos + t.galley.size() * 0.5));
            }
            egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100.0, 760.0))),
        events,
        ..Default::default()
    };
    let out = ctx.run(input, |ctx| draw(ctx));
    let mut seen = Vec::new();
    out.shapes.iter().for_each(|s| walk(&s.shape, &mut seen));
    seen
}

/// 点一下写着 `label` 的位置。同样的字既是标题又是按钮时，按钮在下面。
fn click(ctx: &egui::Context, label: &str, draw: &mut dyn FnMut(&egui::Context)) {
    let _ = frame(ctx, vec![], draw);
    let seen = frame(ctx, vec![], draw);
    let pos = seen
        .iter()
        .rfind(|(text, _)| text == label)
        .unwrap_or_else(|| panic!("找不到「{label}」：{seen:?}"))
        .1;
    let _ = frame(ctx, vec![egui::Event::PointerMoved(pos)], draw);
    for pressed in [true, false] {
        let event = egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = frame(ctx, vec![event], draw);
    }
}

fn key(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

/// 在密码对话框里填两遍密码，再点 `button`。
fn enter_password(app: &mut SheetApp, ctx: &egui::Context, password: &str, button: &str) {
    let mut draw = |ctx: &egui::Context| doc_io::dialogs::encrypt_dialog_ui(app, ctx);
    for hint in ["请输入密码", "请再次输入密码"] {
        click(ctx, hint, &mut draw);
        let _ = frame(ctx, vec![egui::Event::Text(password.into())], &mut draw);
    }
    click(ctx, button, &mut draw);
}

fn dialog_texts(app: &mut SheetApp, ctx: &egui::Context) -> String {
    let mut draw = |ctx: &egui::Context| doc_io::dialogs::encrypt_dialog_ui(app, ctx);
    let _ = frame(ctx, vec![], &mut draw);
    let seen = frame(ctx, vec![], &mut draw);
    seen.into_iter().map(|(text, _)| text).collect::<Vec<_>>().join("\n")
}

fn save_and_wait(app: &mut SheetApp) {
    app.save(false);
    until(app, |a| {
        a.poll_save();
        a.tasks.saving.is_none()
    });
}

#[test]
fn opening_damaged_or_rights_managed_files_never_asks_for_the_password_again() {
    let env = TestEnv::new("password-open-errors");
    let good = write(&env, "正常.xlsx", Some("正确"));
    let damaged = env.path("损坏.xlsx");
    std::fs::copy(&good, &damaged).unwrap();
    damage(&damaged);
    let managed = env.path("受控.xlsx");
    let mut cf = cfb::create(&managed).unwrap();
    cf.create_stream("EncryptedPackage").unwrap().write_all(&[7; 4096]).unwrap();
    cf.flush().unwrap();
    drop(cf);

    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    let open = |app: &mut SheetApp, path: &Path, password: &str| {
        doc_io::open::open_path_with_password_inner(app, path.to_owned(), password.into(), true);
        until(app, |a| {
            a.poll_open();
            a.tasks.open_rx.is_none()
        });
    };
    open(&mut app, &good, "错误");
    assert!(app.tasks.pending_open_password.is_some(), "输错了要能重输");
    assert_eq!(app.status, "打开密码不正确");
    app.tasks.pending_open_password = None;
    app.tasks.open_path = None;

    open(&mut app, &damaged, "正确");
    assert!(app.tasks.pending_open_password.is_none(), "密码是对的，不能再要");
    assert!(app.status.starts_with("打开失败") && !app.status.contains("密码不正确"), "{}", app.status);

    app.open_path(managed);
    until(&mut app, |a| {
        a.poll_open();
        a.tasks.open_rx.is_none()
    });
    assert!(app.tasks.pending_open_password.is_none());
    assert!(app.status.contains("权限管理"), "{}", app.status);
}

#[test]
fn office_default_password_is_not_shown_or_used_as_a_user_password() {
    let env = TestEnv::new("password-default");
    let path = env.path("默认.xlsx");
    let mut wb = book("内容", None);
    wb.encryption = Some(EncryptionSettings { password: DEFAULT.into(), spin: 1000 });
    xlsx::save_atomic(&path, &wb).unwrap();
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    app.open_path(path.clone());
    until(&mut app, |a| {
        a.poll_open();
        a.tasks.open_rx.is_none()
    });
    assert!(app.tasks.pending_open_password.is_none(), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(1, 0).display(), "内容");
    assert!(!app.protected_workbook() && !app.wb.has_open_password());
    assert_eq!(app.workbook_open_password_secret(), "", "公开的密码不能派生房间密钥");
}

#[test]
fn password_can_be_changed_directly_and_removal_needs_confirmation() {
    let env = TestEnv::new("password-change");
    let path = write(&env, "工资.xlsx", Some("旧密码"));
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    app.wb = xlsx::load_with_password(&path, "旧密码").unwrap();

    app.dialogs.security.enc_dlg = Some(EncryptDialog::set(app.doc_uid));
    let seen = dialog_texts(&mut app, &ctx);
    assert!(seen.contains("修改打开密码") && seen.contains("旧密码打开"), "{seen}");
    // 不合用的密码留在对话框里说明原因，原密码不动。
    enter_password(&mut app, &ctx, DEFAULT, "确定");
    assert!(dialog_texts(&mut app, &ctx).contains("内置密码"));
    assert_eq!(app.wb.encryption.as_ref().unwrap().password, "旧密码");
    app.dialogs.security.enc_dlg = Some(EncryptDialog::set(app.doc_uid));
    enter_password(&mut app, &ctx, "新密码", "确定");
    assert!(app.dialogs.security.enc_dlg.is_none());
    save_and_wait(&mut app);
    assert_eq!(
        OpenDenied::of(&xlsx::load_with_password(&path, "旧密码").err().unwrap()),
        Some(OpenDenied::WrongPassword)
    );
    assert!(xlsx::load_with_password(&path, "新密码").is_ok(), "{}", app.status);

    // 取消密码：保留就什么都不变，确认后保存才生效。
    for (button, removed) in [("保留密码", false), ("取消打开密码", true)] {
        app.dialogs.security.enc_dlg = Some(EncryptDialog::remove(app.doc_uid));
        let mut draw = |ctx: &egui::Context| doc_io::dialogs::encrypt_dialog_ui(&mut *app, ctx);
        click(&ctx, button, &mut draw);
        assert!(app.dialogs.security.enc_dlg.is_none());
        assert_eq!(app.wb.encryption.is_none(), removed, "{button}");
        assert!(crypto::needs_password(&path), "保存前磁盘上的文件不变");
    }
    save_and_wait(&mut app);
    assert!(!crypto::needs_password(&path), "{}", app.status);
    assert_eq!(xlsx::load(&path).unwrap().sheet(0).value(1, 0).display(), "工资.xlsx");
}

#[test]
fn password_dialog_warns_about_weak_xls_long_wps_passwords_and_old_backups() {
    let env = TestEnv::new("password-notes");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    let mut show = |name: &str, password: &str, backups: bool| {
        app.wb = book("x", None);
        app.wb.path = Some(env.path(name));
        app.app.prefs.backup_enabled = backups;
        app.app.prefs.local_history = false;
        app.dialogs.security.enc_dlg = Some(EncryptDialog::set(app.doc_uid));
        if !password.is_empty() {
            let mut draw = |ctx: &egui::Context| doc_io::dialogs::encrypt_dialog_ui(&mut *app, ctx);
            click(&ctx, "请输入密码", &mut draw);
            let _ = frame(&ctx, vec![egui::Event::Text(password.into())], &mut draw);
        }
        dialog_texts(&mut app, &ctx)
    };
    let seen = show("a.xls", "", true);
    assert!(seen.contains("加密较弱") && seen.contains("以前的本地备份没有这个密码"), "{seen}");
    let seen = show("a.xls", "1234567890123456", false);
    assert!(seen.contains("WPS 可能打不开") && !seen.contains("本地备份"), "{seen}");
    let seen = show("a.xlsx", "1234567890123456", false);
    assert!(!seen.contains("WPS") && !seen.contains("加密较弱"), "{seen}");
}

#[test]
fn file_password_prompt_retries_remembers_and_drops_abandoned_requests() {
    let env = TestEnv::new("file-password-prompt");
    let path = env.path("报表.xlsx");
    let ctx = egui::Context::default();
    let app = new_app(&ctx);
    let (desk, uid) = (&app.dialogs.security.file_passwords, app.doc_uid);
    let ask = |wrong: bool| {
        let asker = desk.asker(uid, Reader::DataTool, None);
        let path = path.clone();
        let thread = std::thread::spawn(move || asker.ask(&path, wrong));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !desk.asking(uid) && !thread.is_finished() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        thread
    };
    let mut draw = |ctx: &egui::Context| desk.show(ctx, uid);
    let mut type_and_enter = |text: &str| {
        click(&ctx, "请输入打开密码", &mut draw);
        let _ = frame(&ctx, vec![egui::Event::Text(text.into())], &mut draw);
        let _ = frame(&ctx, vec![key(egui::Key::Enter)], &mut draw);
    };
    let first = ask(false);
    type_and_enter("手误");
    assert_eq!(first.join().unwrap().as_deref(), Some("手误"));
    let retry = ask(true);
    let mut draw_again = |ctx: &egui::Context| desk.show(ctx, uid);
    let _ = frame(&ctx, vec![], &mut draw_again);
    let seen = frame(&ctx, vec![], &mut draw_again);
    assert!(seen.iter().any(|(t, _)| t == "打开密码不正确"), "{seen:?}");
    type_and_enter("正确");
    assert_eq!(retry.join().unwrap().as_deref(), Some("正确"));
    // 同一个文件再读一次不再问；文件换过密码才重新问，也不说成用户输错。
    assert_eq!(ask(false).join().unwrap().as_deref(), Some("正确"));
    let changed = ask(true);
    let _ = frame(&ctx, vec![], &mut draw_again);
    let seen = frame(&ctx, vec![], &mut draw_again);
    assert!(!seen.iter().any(|(t, _)| t == "打开密码不正确"), "{seen:?}");
    click(&ctx, "取消", &mut draw_again);
    assert_eq!(changed.join().unwrap(), None);

    // 发起它的操作关掉了，或标签关了，读取线程要能结束。
    let abandoned = ask(false);
    desk.prune(uid, |_| false, |_| true);
    assert_eq!(abandoned.join().unwrap(), None);
    let closed = ask(false);
    desk.prune(uid + 1, |_| true, |_| false);
    assert_eq!(closed.join().unwrap(), None);
}

#[test]
fn import_compare_and_consolidate_read_protected_files_after_asking() {
    let env = TestEnv::new("file-password-readers");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    let uid = app.doc_uid;

    // 导入：先答错，再答对。
    let path = write(&env, "导入.xlsx", Some("正确"));
    doc_io::export_import::start_import_workbook(&mut *app, path.clone());
    let desk = &app.dialogs.security.file_passwords;
    assert_eq!(desk.reply(uid, Some("错误")), (path.clone(), false));
    assert_eq!(desk.reply(uid, Some("正确")), (path, true));
    until(&mut app, |a| {
        doc_io::export_import::poll_bg_import_and_macro(a, &ctx);
        a.tasks.import_wb_rx.is_none()
    });
    assert_eq!(app.wb.sheets.len(), 2, "{}", app.status);
    assert_eq!(app.wb.sheet(1).value(1, 0).display(), "导入.xlsx");
    assert!(app.wb.encryption.is_none(), "密码不能跟着带进来");

    // 不给密码：什么都不变，并说清楚。
    let path = write(&env, "不给.xlsx", Some("x"));
    doc_io::export_import::start_import_workbook(&mut *app, path);
    let _ = app.dialogs.security.file_passwords.reply(uid, None);
    until(&mut app, |a| {
        doc_io::export_import::poll_bg_import_and_macro(a, &ctx);
        a.tasks.import_wb_rx.is_none()
    });
    assert_eq!(app.wb.sheets.len(), 2);
    assert!(app.status.contains("没有输入打开密码"), "{}", app.status);

    // 并排比较。
    let path = write(&env, "比较.xls", Some("比较密码"));
    let asker = app.dialogs.security.file_passwords.asker(uid, Reader::Compare, None);
    small_dialogs::workspace_info::start_compare_load(
        &mut app.doc.compare, &mut app.status, path, asker, None,
    );
    let _ = app.dialogs.security.file_passwords.reply(uid, Some("比较密码"));
    until(&mut app, |a| {
        small_dialogs::workspace_info::poll_compare_load(
            &mut a.doc.compare, &mut a.caches, &mut a.status,
        );
        a.doc.compare.loading.is_none()
    });
    let compared = &app.doc.compare.compare.as_ref().expect("应当读到比较文件").0;
    assert_eq!(compared.sheet(0).value(1, 0).display(), "比较.xls");

    // 合并计算：添加时问一次，执行时用记住的密码。
    let path = env.path("分公司.xlsx");
    let mut branch = book("上海", Some("合计密码"));
    branch.sheet_mut(0).set(1, 1, Cell { value: Value::Number(80.0), formula: None });
    xlsx::save_atomic(&path, &branch).unwrap();
    let asker = app.dialogs.security.file_passwords.asker(uid, Reader::Consolidate, None);
    let probe = SheetApp::spawn_consolidate_ext_probe(path, false, asker, ctx.clone());
    let _ = app.dialogs.security.file_passwords.reply(uid, Some("合计密码"));
    let source = probe.recv_timeout(Duration::from_secs(20)).unwrap().unwrap();
    app.wb.sheets.push(sheetcore::Sheet::new("汇总"));
    app.sheet_idx = 2;
    app.sel = (0, 0);
    let sum = sheetcore::consolidate::ConsFn::Sum;
    app.consolidate_run_with_ctx(Some(&ctx), &source, sum, false, true).unwrap();
    until(&mut app, |a| {
        a.poll_async_ui_jobs();
        a.doc.calc.bg_consolidate_rx.is_none()
    });
    assert!(!app.dialogs.security.file_passwords.asking(uid));
    let found = app.wb.sheet(2).iter().any(|(_, c)| c.value == Value::Number(80.0));
    assert!(found, "{}", app.status);
}

/// 主持人打开加密文件并共享，受邀者没有这个文件，也没有它的密码。
fn invited_guest(env: &TestEnv, ctx: &egui::Context) -> (Box<SheetApp>, Box<SheetApp>) {
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let original = write(env, "主持.xlsx", Some("主持密码"));
    let mut host = new_app(ctx);
    host.wb = xlsx::load_with_password(&original, "主持密码").unwrap();
    host.doc.collab.room_password = "room".into();
    host.start_host();
    let mut guest = new_app(ctx);
    guest.doc.collab.room_password = "room".into();
    guest.dialogs.collab_chart_app.join_addr = session_lock::read(&original).unwrap().host;
    guest.join_shared_in_place();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !guest.doc.collab.joined_doc || guest.doc.collab.in_snapshot {
        assert!(Instant::now() < deadline, "{}", guest.status);
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    (host, guest)
}

#[test]
fn invited_guest_is_asked_to_protect_the_local_copy_of_a_protected_workbook() {
    let env = TestEnv::new("guest-copy-password");
    let ctx = egui::Context::default();
    let (mut host, mut guest) = invited_guest(&env, &ctx);
    assert!(guest.wb.encryption.is_none() && guest.wb.host_has_open_password);

    // 取消：不写文件，状态不变。
    let copy = env.path("副本.xlsx");
    env.sc("SC_SAVE_AS", copy.to_str().unwrap());
    guest.save(true);
    assert!(guest.tasks.saving.is_none() && !copy.exists(), "问清楚之前不能写文件");
    assert!(dialog_texts(&mut guest, &ctx).contains("原文件设置了打开密码"));
    let mut draw = |ctx: &egui::Context| doc_io::dialogs::encrypt_dialog_ui(&mut *guest, ctx);
    click(&ctx, "取消", &mut draw);
    assert!(guest.dialogs.security.enc_dlg.is_none() && guest.tasks.saving.is_none());
    assert!(!copy.exists() && guest.wb.encryption.is_none());

    // 显式导出副本不切换原工作簿。
    doc_io::save::save_standalone_copy(&mut *guest);
    let mut draw = |ctx: &egui::Context| doc_io::dialogs::encrypt_dialog_ui(&mut *guest, ctx);
    click(&ctx, "不加密", &mut draw);
    until(&mut guest, |g| {
        g.poll_save();
        g.tasks.saving.is_none()
    });
    assert!(copy.exists() && !crypto::needs_password(&copy), "{}", guest.status);

    assert!(guest.net.is_some() && guest.wb.path.is_none());
    // 另存为：副本加密，切到独立文件，之后保存也不再问。
    let locked = env.path("加密副本.xlsx");
    env.sc("SC_SAVE_AS", locked.to_str().unwrap());
    guest.save(true);
    enter_password(&mut guest, &ctx, "副本密码", "加密并保存");
    until(&mut guest, |g| {
        g.poll_save();
        g.tasks.saving.is_none()
    });
    assert!(guest.net.is_none() && guest.wb.path.as_ref() == Some(&locked));
    assert!(crypto::needs_password(&locked), "{}", guest.status);
    let back = xlsx::load_with_password(&locked, "副本密码").unwrap();
    assert_eq!(back.sheet(0).value(1, 0).display(), "主持.xlsx");
    guest.save(true);
    assert!(guest.dialogs.security.enc_dlg.is_none(), "已经有密码就不再问");
    until(&mut guest, |g| {
        g.poll_save();
        g.tasks.saving.is_none()
    });
    guest.leave_session();
    host.leave_session();
}

#[test]
fn closing_a_guest_tab_still_asks_before_writing_an_unprotected_copy() {
    let env = TestEnv::new("guest-copy-close");
    let ctx = egui::Context::default();
    let (mut host, mut guest) = invited_guest(&env, &ctx);
    host.leave_session();
    guest.leave_session();
    let copy = env.path("关闭时另存.xlsx");
    env.sc("SC_SAVE_AS", copy.to_str().unwrap());
    guest.wb.dirty = true;
    let (active, uid) = (guest.workspace.active_tab, guest.doc_uid);
    guest.workspace.pending_tab_closes.push(uid);
    doc_io::save::save_closing_document(&mut *guest, active, true);
    assert!(guest.dialogs.security.enc_dlg.is_some(), "{}", guest.status);
    assert!(!copy.exists() && guest.tasks.saving.is_none());
    assert!(!guest.workspace.pending_tab_closes.contains(&uid), "没存好之前不能关掉标签");
    assert!(guest.workspace.tab_close_confirm.is_none(), "两个对话框不能叠在一起");
}

/// 密码对、内容坏了的文件。
fn damage(path: &Path) {
    let mut cf = cfb::open_rw(path).unwrap();
    let mut package = Vec::new();
    cf.open_stream("EncryptedPackage").unwrap().read_to_end(&mut package).unwrap();
    let at = package.len() - 20;
    package[at] ^= 0xFF;
    cf.create_stream("EncryptedPackage").unwrap().write_all(&package).unwrap();
    cf.flush().unwrap();
}

#[test]
fn drafts_and_backups_blame_the_password_only_when_it_is_wrong() {
    use crate::backup_center::worker::{LoadSnapError, load_verified_detached};
    use crate::recovery::{LoadRecoveryOutcome, RecoveryEntry, load_recovery_workbook};
    let _env = TestEnv::new("password-drafts");
    let entry = RecoveryEntry {
        token: "rec-0-70001".into(),
        title: "草稿.xlsx".into(),
        original_path: None,
        saved_unix_secs: 1_700_000_000,
        pid: 0,
        doc_uid: 70_001,
        backup_draft_id: None,
        ext: "xlsx".into(),
    };
    let path = entry.snapshot_path();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    xlsx::save_atomic(&path, &book("草稿", Some("正确"))).unwrap();

    assert!(matches!(load_verified_detached(&path, None), Err(LoadSnapError::NeedsPassword)));
    let Err(LoadSnapError::WrongPassword(text)) = load_verified_detached(&path, Some("错误")) else {
        panic!("应当说密码不对");
    };
    assert_eq!(text, "打开密码不正确，请重新输入");
    let Ok(LoadRecoveryOutcome::Password(text)) = load_recovery_workbook(&entry, Some("错误")) else {
        panic!("输错了要能重输");
    };
    assert_eq!(text, "打开密码不正确");
    assert!(matches!(
        load_recovery_workbook(&entry, Some("正确")),
        Ok(LoadRecoveryOutcome::Ready(_))
    ));
    assert!(load_verified_detached(&path, Some("正确")).is_ok());

    damage(&path);
    assert!(load_recovery_workbook(&entry, Some("正确")).is_err(), "文件坏了不能再要密码");
    let Err(LoadSnapError::Other(text)) = load_verified_detached(&path, Some("正确")) else {
        panic!("文件坏了不能说成密码不对");
    };
    assert!(!text.contains("密码不正确"), "{text}");
}

#[test]
fn c1_host_open_password_blocks_autorecover_backup_and_templates() {
    let env = TestEnv::new("c1-host-pw-no-plaintext-leak");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    app.wb = book("机密薪资", None);
    app.wb.host_has_open_password = true;
    app.wb.dirty = true;
    app.doc_gen = app.doc_gen.wrapping_add(1);
    app.app.autosave = false;
    app.app.prefs.autorecover = true;
    app.app.prefs.autorecover_secs = 10;
    app.app.prefs.backup_enabled = true;
    app.app.prefs.backup_interval_secs = 60;
    assert!(app.wb.password_protected());
    assert!(app.wb.lacks_local_open_password());

    // 1. AutoRecover: the draft is sealed with a machine-local key, never written as plaintext,
    //    and opens again without asking for the host's password.
    let entry = crate::recovery::build_entry(app.doc_uid, "机密薪资", None, false);
    crate::recovery::write_recovery_snapshot(&entry, &app.wb).unwrap();
    let draft = entry.snapshot_path();
    assert!(crypto::needs_password(&draft), "the draft must not be plaintext");
    assert!(crate::recovery::draft_has_local_key(&draft));
    assert!(!entry.wal_path().exists(), "a plaintext delta log must not exist");
    match crate::recovery::load_recovery_workbook(&entry, None).unwrap() {
        crate::recovery::LoadRecoveryOutcome::Ready(wb) => {
            assert_eq!(wb.sheet(0).value(1, 0), Value::text("机密薪资"));
            assert!(wb.encryption.is_none() && wb.lacks_local_open_password());
        }
        crate::recovery::LoadRecoveryOutcome::Password(why) => panic!("asked for a password: {why}"),
    }

    // 2. Backup Center: manual backup, timed backup, and pre-slim backup all refuse / skip.
    app.trigger_manual_backup_now("手动尝试".into());
    assert_eq!(app.app.backup_center.pending_job_count_for_test(), 0);
    let (fb_msg, fb_err) = app.app.backup_center.last_feedback_for_test().unwrap();
    assert!(fb_err && fb_msg.contains("打开密码") && fb_msg.contains("另存为"), "{fb_msg}");

    app.app
        .backup_center
        .rewind_timed_tick_for_test(Duration::from_secs(600));
    app.tick_backup_center(&ctx);
    assert_eq!(
        app.app.backup_center.pending_job_count_for_test(),
        0,
        "tick_backup_center must skip host_has_open_password tabs without local password"
    );

    assert!(!app.app.backup_center.trigger_pre_slim_backup(
        Some(&ctx),
        app.doc_uid,
        "机密薪资".into(),
        &app.wb,
        &app.app.prefs,
    ));
    let slim_err = app
        .app
        .backup_center
        .take_pre_slim_backup_outcome(app.doc_uid)
        .expect("pre-slim rejection should record an error outcome")
        .expect_err("pre-slim must fail closed");
    assert!(slim_err.contains("打开密码"), "{slim_err}");

    // 3. My Templates: store::check & store::save_workbook refuse without writing anything.
    let tpl_dir = env.path("templates");
    let check_err = crate::my_templates::store::check(&app.wb)
        .expect_err("my_templates::store::check must reject host_has_open_password");
    assert!(check_err.contains("密码"), "{check_err}");
    let save_err = crate::my_templates::store::save_workbook(&tpl_dir, &app.wb, "薪资模板", &[])
        .expect_err("save_workbook must reject host_has_open_password");
    assert!(save_err.contains("密码"), "{save_err}");
    assert!(crate::my_templates::store::list(&tpl_dir).is_empty());
}

#[test]
fn c1_saving_an_own_copy_ends_the_host_password_state() {
    let env = TestEnv::new("c1-own-copy");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    app.wb = book("受邀机密", None);
    app.wb.host_has_open_password = true;
    app.wb.dirty = true;
    let path = env.path("own.xlsx");
    let target = xlsx::SaveTarget::for_workbook(&app.wb, &path).unwrap();
    doc_io::save::save_guest_copy(&mut *app, true, target, None);
    until(&mut app, |a| {
        a.poll_save();
        a.tasks.saving.is_none()
    });
    assert!(path.is_file(), "{}", app.status);
    assert!(!app.wb.lacks_local_open_password(), "backups must work again for the saved copy");
}

#[test]
fn m2_save_guest_copy_does_not_mutate_live_encryption_before_or_after_async_failure() {
    let env = TestEnv::new("m2-guest-copy-async-failure");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    app.wb = book("受邀机密", None);
    app.wb.host_has_open_password = true;
    app.wb.dirty = true;
    assert!(app.wb.encryption.is_none() && !app.wb.has_open_password());

    // Bind SaveTarget before creating a blocking directory at the destination so `save_guest_copy`
    // launches the async save worker and the worker deterministically fails asynchronously.
    let blocked_dir = env.path("occupied_dir.xlsx");
    let bad_target = xlsx::SaveTarget::for_workbook(&app.wb, &blocked_dir).unwrap();
    std::fs::create_dir_all(&blocked_dir).unwrap();

    doc_io::save::save_guest_copy(&mut *app, true, bad_target, Some("FailedCopyPw#1".into()));
    assert!(
        app.tasks.saving.is_some(),
        "expected async save worker to start for bad_target: {}",
        app.status
    );
    // While async save is in flight, live `wb.encryption` MUST remain untouched (`None`).
    assert!(
        app.wb.encryption.is_none() && !app.wb.has_open_password(),
        "live wb.encryption must not be mutated before async save succeeds"
    );

    // Wait for async save failure; live `wb.encryption` MUST stay `None` (never stuck!).
    until(&mut app, |a| {
        a.poll_save();
        a.tasks.saving.is_none()
    });
    assert!(
        app.wb.encryption.is_none()
            && app.wb.source_encryption.is_none()
            && !app.wb.has_open_password(),
        "failed async save_guest_copy must leave live wb.encryption clean, status={}",
        app.status
    );
    assert!(app.wb.lacks_local_open_password());

    // Now save_guest_copy to a valid path with a copy password: live `wb.encryption` is adopted
    // ONLY after the async save succeeds, and the written file is encrypted with that password.
    let good_copy = env.path("valid_copy.xlsx");
    let good_target = xlsx::SaveTarget::for_workbook(&app.wb, &good_copy).unwrap();
    doc_io::save::save_guest_copy(&mut *app, true, good_target, Some("GoodCopyPw#2".into()));
    assert!(app.tasks.saving.is_some());
    assert!(
        app.wb.encryption.is_none(),
        "live wb.encryption must still wait until async save returns Ok"
    );
    until(&mut app, |a| {
        a.poll_save();
        a.tasks.saving.is_none()
    });
    assert_eq!(
        app.wb.encryption.as_ref().map(|e| e.password.as_str()),
        Some("GoodCopyPw#2")
    );
    assert!(app.wb.has_open_password() && !app.wb.lacks_local_open_password());
    assert!(crypto::needs_password(&good_copy));
    let reopened = xlsx::load_with_password(&good_copy, "GoodCopyPw#2").unwrap();
    assert_eq!(reopened.sheet(0).value(1, 0), Value::text("受邀机密"));
}
