//! 「我的模板」的真实路径：存、加、用、改名、删除，以及各处入口。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{self, accesskit::Role};
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::xlinks::ExternalBook;

mod store {
    #![allow(unused_imports)]
    pub(super) use super::super::store::{
        add_file, dir, list, load, rename, save_workbook,
    };

    thread_local! {
        static HELD_ON_THIS_THREAD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(super) struct Guard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

    impl Drop for Guard {
        fn drop(&mut self) {
            HELD_ON_THIS_THREAD.with(|c| c.set(c.get().saturating_sub(1)));
        }
    }

    pub(super) fn lock() -> Guard {
        let g = super::super::store::lock();
        HELD_ON_THIS_THREAD.with(|c| c.set(c.get() + 1));
        Guard(g)
    }

    pub(super) fn held_on_current_thread() -> bool {
        HELD_ON_THIS_THREAD.with(|c| c.get() > 0)
    }
}
use crate::SheetApp;
use crate::test_env::TestEnv;

mod m5p1;
mod m5p2c_o_presets;

const SCREEN: egui::Vec2 = egui::vec2(1360.0, 820.0);

fn book(amount: f64) -> Workbook {
    let mut wb = Workbook::new_blank();
    let text = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
    let sh = &mut wb.sheets[0];
    for (c, title) in ["部门", "金额", "税额"].into_iter().enumerate() {
        sh.set(0, c as u32, text(title));
    }
    sh.set(1, 0, text("市场"));
    sh.set(1, 1, Cell { value: Value::Number(amount), formula: None });
    sh.set(1, 2, Cell { value: Value::Number(amount * 0.06), formula: Some("=B2*0.06".into()) });
    wb
}

fn save(path: &Path, wb: &Workbook) -> Vec<u8> {
    sheetcore::xlsx::save_atomic(path, wb).unwrap();
    std::fs::read(path).unwrap()
}

/// 把 xlsx 改成模板格式。应用自己只读不写这种格式。
fn as_xltx(source: &Path, target: &Path) {
    std::fs::copy(source, target).unwrap();
    sheetcore::patch::rewrite_zip(target, |name, body| {
        if name == "[Content_Types].xml" {
            String::from_utf8(body).unwrap().replace("sheet.main+xml", "template.main+xml").into_bytes()
        } else {
            body
        }
    })
    .unwrap();
}

fn dir(env: &TestEnv) -> PathBuf {
    let dir = store::dir().unwrap();
    assert!(dir.starts_with(env.profile()), "测试不能碰真实模板目录：{}", dir.display());
    dir
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = store::list(dir).into_iter().map(|i| i.name).collect();
    names.sort();
    names
}

fn amount(wb: &Workbook) -> Value {
    wb.sheets[0].value(1, 1)
}

/// 完整跑应用的一帧，所有点击都用真实指针事件。
struct Probe {
    app: Box<SheetApp>,
    ctx: egui::Context,
    frame: eframe::Frame,
    time: f64,
}

impl Probe {
    fn new() -> Self {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        Self { app, ctx, frame: eframe::Frame::_new_kittest(), time: 1.0 }
    }

    fn step(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
        self.time += 0.05;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let (app, frame) = (&mut self.app, &mut self.frame);
        self.ctx.run(input, |ctx| eframe::App::update(&mut **app, ctx, frame))
    }

    fn until(&mut self, what: &str, done: impl Fn(&SheetApp) -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !done(&self.app) {
            assert!(std::time::Instant::now() < deadline, "等待超时：{what}，状态：{}", self.app.status);
            let _ = self.step(vec![]);
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
    }

    fn nodes(&mut self, role: Role) -> Vec<(String, egui::Pos2)> {
        let _ = self.step(vec![]);
        let tree = self.step(vec![]).platform_output.accesskit_update.unwrap();
        tree.nodes
            .iter()
            .filter(|(_, n)| n.role() == role)
            .filter_map(|(_, n)| {
                let b = n.bounds()?;
                let center = egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32);
                Some((n.label()?.to_owned(), center))
            })
            .collect()
    }

    fn has(&mut self, label: &str) -> bool {
        self.nodes(Role::Button).iter().any(|(l, _)| l == label)
    }

    fn click(&mut self, label: &str) {
        let nodes = self.nodes(Role::Button);
        let hits: Vec<_> = nodes.iter().filter(|(l, _)| l == label).collect();
        let [(_, pos)] = hits[..] else {
            panic!("「{label}」应恰好一个，实际 {}：{:?}", hits.len(), nodes.iter().map(|n| &n.0).collect::<Vec<_>>());
        };
        let pos = *pos;
        assert!(pos.x > 0.0 && pos.x < SCREEN.x && pos.y > 0.0 && pos.y < SCREEN.y, "「{label}」在屏幕外：{pos:?}");
        self.click_at(pos);
    }

    fn click_at(&mut self, pos: egui::Pos2) {
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = self.step(vec![egui::Event::PointerMoved(pos)]);
        let _ = self.step(vec![press(true)]);
        let _ = self.step(vec![press(false)]);
    }

    fn key(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
        for pressed in [true, false] {
            let _ = self.step(vec![egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers }]);
        }
    }

    /// 在弹窗的名称框里全选后输入。
    fn type_name(&mut self, name: &str) {
        let fields = self.nodes(Role::TextInput);
        let (_, pos) = fields.iter().find(|(l, _)| l == "模板名称").expect("弹窗应有名称框").clone();
        self.click_at(pos);
        self.key(egui::Key::A, egui::Modifiers::COMMAND);
        let _ = self.step(vec![egui::Event::Text(name.into())]);
    }

    fn go_home(&mut self) {
        self.app.workspace.show_start = true;
        if store::held_on_current_thread() {
            // Same-thread lock holder (e.g. loading-placeholder tests) intentionally blocks the
            // background worker while inspecting loading state; only wait for refresh dispatch.
            self.until("触发读取模板列表", |app| app.app.my_templates.listed && !app.app.my_templates.busy());
        } else {
            self.until("读取模板列表完成", |app| app.app.my_templates.list_refresh_settled());
        }
        let _ = self.step(vec![]);
    }

    fn open_page(&mut self, page: u8) {
        self.app.app.backstage = true;
        self.app.app.backstage_page = page;
        let _ = self.step(vec![]);
    }

    fn settle(&mut self) {
        self.until("后台任务结束", |app| {
            let t = &app.app.my_templates;
            !t.busy() && t.opening.is_none() && t.ready.is_none()
        });
    }
}

#[test]
fn save_as_template_then_use_never_changes_source_or_template() {
    let env = TestEnv::new("my-templates-round-trip");
    let dir = dir(&env);
    let source = env.path("七月报销.xlsx");
    let original = save(&source, &book(100.0));

    let mut p = Probe::new();
    p.app.wb = sheetcore::xlsx::load(&source).unwrap();
    // 未保存的改动也要进模板，但原文件和修改标记不动。
    p.app.wb.sheets[0].set(1, 1, Cell { value: Value::Number(250.0), formula: None });
    p.app.wb.dirty = true;
    let uid = p.app.doc_uid;
    p.open_page(0);
    p.click("存为模板…");
    assert!(!p.app.app.backstage, "弹窗应显示在表格上方");
    p.type_name("报销单");
    p.click("存为模板");
    p.settle();
    assert_eq!(names(&dir), ["报销单"], "{}", p.app.status);
    assert!(p.app.wb.dirty && p.app.doc_uid == uid);
    assert_eq!(p.app.wb.path.as_deref(), Some(source.as_path()));
    assert_eq!(std::fs::read(&source).unwrap(), original);

    let template = dir.join("报销单.xlsx");
    let stored = std::fs::read(&template).unwrap();
    p.open_page(1);
    p.click("报销单");
    p.settle();
    assert_ne!(p.app.doc_uid, uid, "应在新标签打开");
    assert_eq!(p.app.workspace.tabs.len(), 2);
    assert_eq!((p.app.wb.path.as_ref(), p.app.wb.save_file_stem()), (None, "报销单"));
    assert_eq!(amount(&p.app.wb), Value::Number(250.0));

    // 改动并保存副本：写到新位置，模板逐字节不变。
    p.app.wb.sheets[0].set(1, 1, Cell { value: Value::Number(7.0), formula: None });
    p.app.wb.dirty = true;
    let copy = env.path("八月报销.xlsx");
    env.sc("SC_SAVE_AS", copy.to_str().unwrap());
    p.app.save(false);
    p.until("保存副本", |app| !app.has_pending_save() && app.wb.path.is_some());
    assert_eq!(p.app.wb.path.as_ref(), Some(&copy));
    let saved = sheetcore::xlsx::load(&copy).unwrap();
    assert_eq!(amount(&saved), Value::Number(7.0));
    assert_eq!(saved.sheets[0].get(1, 2).unwrap().formula.as_deref(), Some("=B2*0.06"));
    assert_eq!(std::fs::read(&template).unwrap(), stored);
    assert_eq!(std::fs::read(&source).unwrap(), original);
}

#[test]
fn same_name_asks_to_replace_and_cancel_keeps_the_old_template() {
    let env = TestEnv::new("my-templates-replace");
    let dir = dir(&env);
    store::save_workbook(&dir, &book(1.0), "月报", &[]).unwrap();
    let old = std::fs::read(dir.join("月报.xlsx")).unwrap();
    assert!(store::save_workbook(&dir, &book(2.0), "月报", &[]).is_err(), "未确认时不能覆盖");
    assert_eq!(std::fs::read(dir.join("月报.xlsx")).unwrap(), old);

    let mut p = Probe::new();
    p.app.wb = book(2.0);
    p.app.wb.draft_title = Some("月报".into());
    p.open_page(0);
    p.click("存为模板…");
    p.until("读取模板列表", |app| !app.app.my_templates.items().is_empty());
    assert!(p.has("替换"));
    p.click("取消");
    assert_eq!(std::fs::read(dir.join("月报.xlsx")).unwrap(), old);

    p.open_page(0);
    p.click("存为模板…");
    p.click("替换");
    p.settle();
    assert_eq!(names(&dir), ["月报"]);
    assert_eq!(amount(&store::load(&dir, "月报.xlsx").unwrap()), Value::Number(2.0));
}

#[test]
fn replacing_a_template_requires_a_separate_confirmation_for_the_displayed_name() {
    let env = TestEnv::new("my-templates-confirm-after-input");
    let dir = dir(&env);
    store::save_workbook(&dir, &book(11.), "A", &[]).unwrap();
    store::save_workbook(&dir, &book(33.), "C", &[]).unwrap();
    let mut p = Probe::new();
    p.app.wb = book(22.);
    p.app.wb.draft_title = Some("B".into());
    p.open_page(0);
    p.click("存为模板…");
    p.until("读取模板列表", |app| app.app.my_templates.items().len() == 2);
    assert!(p.has("存为模板"));
    let enter = |pressed, repeat| egui::Event::Key {
        key: egui::Key::Enter, physical_key: None, pressed, repeat, modifiers: egui::Modifiers::NONE,
    };
    // 先从空闲名切到已有名，再从一个已有名切到另一个，最后改回最初的 A。
    for input in [egui::Event::Text("A".into()), egui::Event::Paste("C".into()), egui::Event::Paste("A".into())] {
        let field = p.nodes(Role::TextInput).into_iter().find(|(s, _)| s == "模板名称").unwrap().1;
        p.click_at(field);
        p.key(egui::Key::A, egui::Modifiers::COMMAND);
        let _ = p.step(vec![input, enter(true, false)]);
        assert!(p.app.app.my_templates.dialog_open());
        assert!(p.has("替换"));
        let _ = p.step(vec![enter(true, true)]);
        let _ = p.step(vec![enter(false, false)]);
        assert!(p.app.app.my_templates.dialog_open());
        assert!(!p.app.app.my_templates.busy());
        assert_eq!(amount(&store::load(&dir, "A.xlsx").unwrap()), Value::Number(11.));
        assert_eq!(amount(&store::load(&dir, "C.xlsx").unwrap()), Value::Number(33.));
    }
    p.key(egui::Key::Enter, egui::Modifiers::NONE);
    p.settle();
    assert!(!p.app.app.my_templates.dialog_open());
    assert_eq!(amount(&store::load(&dir, "A.xlsx").unwrap()), Value::Number(22.));
    assert_eq!(amount(&store::load(&dir, "C.xlsx").unwrap()), Value::Number(33.));
}

#[test]
fn template_worker_rechecks_the_exact_files_shown_before_replacing() {
    let env = TestEnv::new("my-templates-recheck-files");
    let dir = dir(&env);
    let path = dir.join("A.xlsx");
    store::save_workbook(&dir, &book(11.), "A", &[]).unwrap();
    let shown = store::list(&dir).remove(0).version.unwrap();
    let other = dir.join("A.xltx");
    std::fs::copy(&path, &other).unwrap();
    assert!(store::save_workbook(&dir, &book(22.), "A", std::slice::from_ref(&shown)).is_err());
    assert!(other.exists());
    assert_eq!(amount(&store::load(&dir, "A.xlsx").unwrap()), Value::Number(11.));
    std::fs::remove_file(&other).unwrap();
    // 同一路径换成另一个实际文件，旧凭据仍不能用。
    std::fs::rename(&path, env.path("original.xlsx")).unwrap();
    store::save_workbook(&dir, &book(44.), "A", &[]).unwrap();
    assert!(store::save_workbook(&dir, &book(22.), "A", &[shown]).is_err());
    assert_eq!(amount(&store::load(&dir, "A.xlsx").unwrap()), Value::Number(44.));
    let current = store::list(&dir).remove(0).version.unwrap();
    store::save_workbook(&dir, &book(22.), "A", &[current]).unwrap();
    assert_eq!(amount(&store::load(&dir, "A.xlsx").unwrap()), Value::Number(22.));
}

#[test]
fn replacing_all_template_formats_requires_every_displayed_version() {
    let env = TestEnv::new("my-templates-formats-changed");
    let dir = dir(&env);
    let primary = dir.join("A.xlsx");
    let alternate = dir.join("A.xltx");
    store::save_workbook(&dir, &book(11.), "A", &[]).unwrap();
    as_xltx(&primary, &alternate);
    let original = std::fs::read(&primary).unwrap();
    let shown = || store::list(&dir).into_iter().map(|i| i.version.unwrap()).collect::<Vec<_>>();
    let stale = shown();
    assert_eq!(stale.len(), 2);
    let other = env.path("replacement.xlsx");
    save(&other, &book(44.));
    std::fs::rename(&alternate, env.path("previous.xltx")).unwrap();
    as_xltx(&other, &alternate);
    let replaced = std::fs::read(&alternate).unwrap();
    assert!(store::save_workbook(&dir, &book(22.), "A", &stale).is_err());
    assert_eq!(std::fs::read(&primary).unwrap(), original);
    assert_eq!(std::fs::read(&alternate).unwrap(), replaced);
    assert_eq!(amount(&store::load(&dir, "A.xltx").unwrap()), Value::Number(44.));

    let saved = store::save_workbook(&dir, &book(22.), "A", &shown());
    assert!(matches!(super::save_message("A", saved).1, super::ToastLevel::Success));
    assert_eq!(amount(&store::load(&dir, "A.xlsx").unwrap()), Value::Number(22.));
    assert!(!alternate.exists());
    assert_eq!(names(&dir), ["A"]);
}

// Open a real reader at the boundary between publishing the new template and
// removing its old sibling. A thread-local hook avoids a timing-dependent race.
#[cfg(windows)]
thread_local! {
    pub(super) static AFTER_PUBLISH: std::cell::Cell<Option<fn(&Path) -> std::fs::File>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(windows)]
#[test]
fn template_occupied_sibling_blocks_publish_or_reports_partial_completion() {
    fn hold(dir: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::File::options().read(true).share_mode(1 | 2).open(dir.join("A.xltx")).unwrap()
    }
    let env = TestEnv::new("my-templates-held-sibling");
    let dir = dir(&env);
    let primary = dir.join("A.xlsx");
    let alternate = dir.join("A.xltx");
    store::save_workbook(&dir, &book(11.), "A", &[]).unwrap();
    as_xltx(&primary, &alternate);
    let original = std::fs::read(&primary).unwrap();
    let other = std::fs::read(&alternate).unwrap();
    let writable = std::fs::metadata(&alternate).unwrap().permissions();
    let mut readonly = writable.clone();
    readonly.set_readonly(true);
    std::fs::set_permissions(&alternate, readonly).unwrap();
    let read_only: Vec<_> = store::list(&dir).into_iter().map(|i| i.version.unwrap()).collect();
    let refused = store::save_workbook(&dir, &book(22.), "A", &read_only);
    std::fs::set_permissions(&alternate, writable).unwrap();
    assert!(refused.unwrap_err().contains("A.xltx"));
    assert_eq!(std::fs::read(&primary).unwrap(), original);
    assert_eq!(std::fs::read(&alternate).unwrap(), other);

    let shown: Vec<_> = store::list(&dir).into_iter().map(|i| i.version.unwrap()).collect();
    assert_eq!(shown.len(), 2);
    let reader = hold(&dir);
    let error = store::save_workbook(&dir, &book(22.), "A", &shown).unwrap_err();
    assert!(error.contains("A.xltx"), "{error}");
    assert_eq!(std::fs::read(&primary).unwrap(), original);
    assert_eq!(std::fs::read(&alternate).unwrap(), other);
    drop(reader);

    AFTER_PUBLISH.set(Some(hold));
    let saved = store::save_workbook(&dir, &book(22.), "A", &shown);
    let (message, level) = super::save_message("A", saved);
    assert!(matches!(level, super::ToastLevel::Warn), "{message}");
    assert!(message.contains(crate::i18n::pick("已写入", "Saved")), "{message}");
    assert!(message.contains("A.xlsx") && message.contains("A.xltx"), "{message}");
    assert_eq!(amount(&store::load(&dir, "A.xlsx").unwrap()), Value::Number(22.));
    assert_eq!(std::fs::read(&alternate).unwrap(), other);
    assert_eq!(amount(&store::load(&dir, "A.xltx").unwrap()), Value::Number(11.));
    assert_eq!(names(&dir), ["A", "A"]);

    // A new file at the approved path is not ours to clean up, even when deletable.
    let fresh: Vec<_> = store::list(&dir).into_iter().map(|i| i.version.unwrap()).collect();
    AFTER_PUBLISH.set(Some(|dir| {
        let old = dir.join("A.xltx");
        std::fs::rename(&old, dir.join(".previous.xltx")).unwrap();
        as_xltx(&dir.join("A.xlsx"), &old);
        std::fs::File::open(old).unwrap()
    }));
    let saved = store::save_workbook(&dir, &book(33.), "A", &fresh);
    let (message, level) = super::save_message("A", saved);
    assert!(matches!(level, super::ToastLevel::Warn), "{message}");
    assert!(message.contains(crate::i18n::pick("已写入", "Saved")), "{message}");
    assert!(message.contains("A.xlsx") && message.contains("A.xltx"), "{message}");
    assert_eq!(amount(&store::load(&dir, "A.xlsx").unwrap()), Value::Number(33.));
    assert_eq!(amount(&store::load(&dir, "A.xltx").unwrap()), Value::Number(33.));
}

#[test]
fn switching_workbook_cancels_a_pending_save_dialog() {
    let env = TestEnv::new("my-templates-switched");
    let mut p = Probe::new();
    p.app.wb = book(1.0);
    p.open_page(0);
    p.click("存为模板…");
    assert!(p.app.app.my_templates.dialog_open());
    p.app.doc_uid += 1000;
    let _ = p.step(vec![]);
    assert!(!p.app.app.my_templates.dialog_open());
    assert!(names(&dir(&env)).is_empty());
}

#[test]
fn add_files_reports_rejected_ones_and_keeps_the_rest() {
    let env = TestEnv::new("my-templates-add");
    let dir = dir(&env);
    let plain = env.path("预算.xlsx");
    let bytes = save(&plain, &book(3.0));
    let locked = env.path("工资.xlsx");
    let mut secret = book(4.0);
    secret.encryption =
        Some(sheetcore::crypto::EncryptionSettings { password: "x1".into(), spin: 1000 });
    save(&locked, &secret);
    let broken = env.path("损坏.xlsx");
    std::fs::write(&broken, b"not a workbook").unwrap();
    let csv = env.path("流水.csv");
    std::fs::write(&csv, b"a,b").unwrap();

    let mut p = Probe::new();
    p.go_home();
    let ctx = p.ctx.clone();
    p.app.app.my_templates.add_files(&ctx, vec![plain.clone(), locked.clone(), broken, csv]);
    p.settle();
    assert_eq!(names(&dir), ["预算"]);
    assert_eq!(std::fs::read(dir.join("预算.xlsx")).unwrap(), bytes, "普通文件逐字节保存");
    assert_eq!(std::fs::read(&plain).unwrap(), bytes);
    assert!(store::add_file(&dir, &locked).unwrap_err().contains("密码"));
    assert_eq!(store::add_file(&dir, &plain).unwrap(), "预算 (2)", "重名自动编号，不覆盖");
    let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(!left.iter().any(|n| n.to_string_lossy().starts_with(".staging")), "{left:?}");
    let preview = store::list(&dir).into_iter().find(|i| i.name == "预算").unwrap().preview.unwrap();
    assert_eq!(preview.cells[0].iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["部门", "金额", "税额"]);
}

#[test]
fn signed_or_encrypted_workbooks_are_refused_with_a_reason() {
    let env = TestEnv::new("my-templates-refuse");
    let dir = dir(&env);
    let mut signed = book(1.0);
    signed.document_signature_source = Some([7; 32]);
    assert!(store::save_workbook(&dir, &signed, "签名", &[]).unwrap_err().contains("签名"));
    let mut locked = book(1.0);
    locked.encryption = Some(sheetcore::crypto::EncryptionSettings { password: "x1".into(), spin: 1000 });
    assert!(store::save_workbook(&dir, &locked, "密码", &[]).unwrap_err().contains("密码"));
    assert!(store::save_workbook(&dir, &book(1.0), "a/b", &[]).is_err());
    assert!(names(&dir).is_empty());
}

#[test]
fn edit_history_stays_out_of_templates_and_new_copies() {
    let env = TestEnv::new("my-templates-history");
    let dir = dir(&env);
    let keys = sheetcore::audit::generate_keypair().unwrap();
    let author = sheetcore::audit::AuditAuthor { display_name: "测试".into(), pubkey_hex: keys.pubkey_hex.clone(), ..Default::default() };
    let mut wb = book(5.0);
    let log = sheetcore::audit::AuditLog::enable(&wb, author, &keys, 1_700_000_000_000).unwrap();
    wb.audit.log = Some(Arc::new(log));
    let source = env.path("台账.xlsx");
    let original = save(&source, &wb);
    assert!(sheetcore::xlsx::load(&source).unwrap().audit.is_enabled(), "样本应带修改记录");

    store::add_file(&dir, &source).unwrap();
    store::save_workbook(&dir, &wb, "另存", &[]).unwrap();
    // 用户直接拷进文件夹的文件没有经过清理，使用时也不能带出记录。
    std::fs::copy(&source, dir.join("手动.xlsx")).unwrap();
    for file in ["台账.xlsx", "另存.xlsx"] {
        let stored = sheetcore::xlsx::load(&dir.join(file)).unwrap();
        assert!(!stored.audit.is_enabled() && stored.audit.stripped_marker.is_none(), "{file}");
    }
    for file in ["台账.xlsx", "另存.xlsx", "手动.xlsx"] {
        let copy = store::load(&dir, file).unwrap();
        assert!(!copy.audit.is_enabled(), "{file}");
        assert_eq!(amount(&copy), Value::Number(5.0));
        let out = env.path(&format!("新-{file}"));
        save(&out, &copy);
        let out = sheetcore::xlsx::load(&out).unwrap();
        assert!(!out.audit.is_enabled() && out.audit.stripped_marker.is_none(), "{file}");
    }
    assert_eq!(std::fs::read(&source).unwrap(), original);
}

#[test]
fn relative_external_links_still_reach_the_original_workbook() {
    let env = TestEnv::new("my-templates-links");
    let dir = dir(&env);
    let folder = env.path("账套");
    std::fs::create_dir_all(&folder).unwrap();
    let linked = folder.join("汇率.xlsx");
    save(&linked, &book(6.0));
    let mut wb = book(5.0);
    wb.links.push(ExternalBook {
        index: 1,
        part: "xl/externalLinks/externalLink1.xml".into(),
        target: "汇率.xlsx".into(),
        sheets: vec!["Sheet1".into()],
        ..Default::default()
    });
    wb.sheets[0].set(2, 1, Cell { value: Value::Number(6.0), formula: Some("=[1]Sheet1!B2".into()) });
    let source = folder.join("报表.xlsx");
    save(&source, &wb);
    let reopened = sheetcore::xlsx::load(&source).unwrap();
    assert_eq!(reopened.links.len(), 1, "样本应带外部链接");

    store::add_file(&dir, &source).unwrap();
    store::save_workbook(&dir, &reopened, "另存", &[]).unwrap();
    let template = folder.join("版式.xltx");
    as_xltx(&source, &template);
    store::add_file(&dir, &template).unwrap();
    let elsewhere = env.path("别处");
    std::fs::create_dir_all(&elsewhere).unwrap();
    for file in ["报表.xlsx", "另存.xlsx", "版式.xlsx"] {
        let copy = store::load(&dir, file).unwrap();
        let out = elsewhere.join(file);
        save(&out, &copy);
        let out_wb = sheetcore::xlsx::load(&out).unwrap();
        let found = sheetcore::xlinks::resolve_link_target_lexical(&out_wb.links[0], Some(&out)).unwrap();
        assert!(crate::recent::same(&found, &linked), "{file} 指向了 {}", found.display());
        assert_eq!(out_wb.sheets[0].get(2, 1).unwrap().formula, reopened.sheets[0].get(2, 1).unwrap().formula);
    }
}

#[test]
fn macros_and_template_formats_survive_a_new_copy() {
    let env = TestEnv::new("my-templates-formats");
    let dir = dir(&env);
    let part = |path: &Path, name: &str| sheetcore::pic::read_part(path, name);
    let content_types = |path: &Path| String::from_utf8(part(path, "[Content_Types].xml").unwrap()).unwrap();

    let macros = env.path("宏.xlsm");
    std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/data/real_macro.xlsm"), &macros).unwrap();
    let project = part(&macros, "xl/vbaProject.bin").unwrap();
    assert!(sheetcore::xlsx::load(&macros).unwrap().has_vba, "样本应带宏");
    store::add_file(&dir, &macros).unwrap();
    let opened = sheetcore::xlsx::load(&macros).unwrap();
    store::save_workbook(&dir, &opened, "宏另存", &[]).unwrap();
    for file in ["宏.xlsm", "宏另存.xlsm"] {
        let copy = store::load(&dir, file).unwrap();
        assert!(copy.has_vba, "{file}");
        let out = env.path(&format!("新-{file}"));
        save(&out, &copy);
        assert_eq!(part(&out, "xl/vbaProject.bin").as_ref(), Some(&project), "{file}");
    }

    let plain = env.path("普通.xlsx");
    save(&plain, &book(9.0));
    let template = env.path("公司版式.xltx");
    as_xltx(&plain, &template);
    assert!(content_types(&template).contains("template.main+xml"), "样本应是 xltx");
    store::add_file(&dir, &template).unwrap();
    let mut copy = store::load(&dir, "公司版式.xltx").unwrap();
    copy.sheets[0].set(1, 1, Cell { value: Value::Number(10.0), formula: None });
    let out = env.path("新表.xlsx");
    save(&out, &copy);
    assert!(content_types(&out).contains("sheet.main+xml") && !content_types(&out).contains("template.main+xml"));
    assert_eq!(amount(&sheetcore::xlsx::load(&out).unwrap()), Value::Number(10.0));
}

fn age_template_sample(path: &Path) {
    use std::time::{Duration, SystemTime};
    let old = SystemTime::now() - Duration::from_secs(72 * 3600);
    std::fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(old).unwrap();
}

#[test]
fn adding_an_old_copy_and_refreshing_the_gallery_preserve_user_files() {
    let env = TestEnv::new("templates-copy-age");
    let dir = dir(&env);
    let src = env.path("早期样表.xlsx");
    let bytes = save(&src, &book(17.0));
    assert_eq!(store::add_file(&dir, &src).unwrap(), "早期样表");
    age_template_sample(&src);
    let original_time = std::fs::metadata(&src).unwrap().modified().unwrap();
    assert_eq!(store::add_file(&dir, &src).unwrap(), "早期样表 (2)");
    assert_eq!(std::fs::metadata(&src).unwrap().modified().unwrap(), original_time);
    assert_eq!(std::fs::read(&src).unwrap(), bytes);
    assert_eq!(names(&dir), ["早期样表", "早期样表 (2)"]);
    for file in ["早期样表.xlsx", "早期样表 (2).xlsx"] {
        assert_eq!(std::fs::read(dir.join(file)).unwrap(), bytes);
        assert_eq!(amount(&store::load(&dir, file).unwrap()), Value::Number(17.0));
    }
    // 模拟其他写入者的新副本也继承了旧 mtime。列表和发布回调只能清理各自拥有的文件。
    let hidden = dir.join(".staging-~$CELLAN-101-100-1.xlsx");
    std::fs::write(&hidden, &bytes).unwrap();
    age_template_sample(&hidden);
    assert_eq!(names(&dir), ["早期样表", "早期样表 (2)"]);
    assert!(store::save_workbook(&dir, &book(22.), "早期样表", &[]).is_err());
    assert_eq!(std::fs::read(dir.join("早期样表.xlsx")).unwrap(), bytes);
    store::save_workbook(&dir, &book(22.), "附表", &[]).unwrap();
    assert_eq!(std::fs::read(&hidden).unwrap(), bytes);
    let pending: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(".staging-~$CELLAN-")).collect();
    assert_eq!(pending, [hidden]);
}

#[test]
fn reserved_template_names_are_refused_without_hiding_old_templates() {
    let env = TestEnv::new("templates-old-names");
    let dir = dir(&env);
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("月报.xlsx");
    let bytes = save(&source, &book(11.));
    age_template_sample(&source);
    for name in [".staging-月报", ".STAGING-月报", "~$月报", ".~月报"] {
        let file = format!("{name}.xlsx");
        let new = env.path(&file);
        std::fs::write(&new, &bytes).unwrap();
        assert!(store::add_file(&dir, &new).is_err(), "{name}");
        assert!(store::save_workbook(&dir, &book(55.), name, &[]).is_err(), "{name}");
        assert!(store::rename(&dir, "月报.xlsx", &format!(" {name} ")).is_err(), "{name}");
        assert_eq!(std::fs::read(&new).unwrap(), bytes);
        assert_eq!(std::fs::read(&source).unwrap(), bytes);
        assert!(!dir.join(&file).exists());
    }
    // 既有模板即便恰好符合旧临时命名模型，也不能仅按名称或年龄推断其来源。
    for name in [".staging-月报", ".staging-101-100-1"] {
        let file = format!("{name}.xlsx");
        std::fs::write(dir.join(&file), &bytes).unwrap();
        age_template_sample(&dir.join(&file));
        let v = store::list(&dir).into_iter().find(|i| i.name == name).unwrap().version.unwrap();
        assert!(store::save_workbook(&dir, &book(88.), name, &[v]).is_err());
        assert_eq!(std::fs::read(dir.join(&file)).unwrap(), bytes);
        assert_eq!(amount(&store::load(&dir, &file).unwrap()), Value::Number(11.));
    }
    store::rename(&dir, ".staging-月报.xlsx", "已恢复").unwrap();
    store::rename(&dir, "月报.xlsx", ".月报").unwrap();
    assert_eq!(amount(&store::load(&dir, ".月报.xlsx").unwrap()), Value::Number(11.));
    assert!(names(&dir).iter().any(|n| n == ".月报"));
    store::rename(&dir, ".月报.xlsx", "~月报").unwrap();
    assert_eq!(names(&dir), [".staging-101-100-1", "~月报", "已恢复"]);
    for file in ["~月报.xlsx", "已恢复.xlsx", ".staging-101-100-1.xlsx"] {
        assert_eq!(std::fs::read(dir.join(file)).unwrap(), bytes);
    }
}

#[test]
fn template_dialog_keeps_reserved_name_in_edit_until_corrected() {
    let env = TestEnv::new("templates-name-frames");
    let dir = dir(&env);
    let mut p = Probe::new();
    p.app.wb = book(18.0);
    p.open_page(0);
    p.click("存为模板…");
    p.type_name("~$月报");
    p.key(egui::Key::Enter, egui::Modifiers::NONE);
    p.settle();
    assert!(p.app.app.my_templates.dialog_open());
    assert!(names(&dir).is_empty());
    p.type_name("月报");
    p.click("存为模板");
    p.settle();
    assert_eq!(names(&dir), ["月报"]);
    age_template_sample(&dir.join("月报.xlsx"));
    let bytes = std::fs::read(dir.join("月报.xlsx")).unwrap();
    p.go_home();
    p.click("模板库");
    p.click("更多操作：月报");
    p.click("重命名…");
    p.type_name(".staging-月报");
    p.key(egui::Key::Enter, egui::Modifiers::NONE);
    p.settle();
    assert!(p.app.app.my_templates.dialog_open());
    assert_eq!(std::fs::read(dir.join("月报.xlsx")).unwrap(), bytes);
    p.type_name("新月报");
    p.click("重命名");
    p.settle();
    assert_eq!(names(&dir), ["新月报"]);
    assert_eq!(std::fs::read(dir.join("新月报.xlsx")).unwrap(), bytes);
}

#[test]
fn legacy_xls_keeps_its_format() {
    let env = TestEnv::new("my-templates-xls");
    let dir = dir(&env);
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/fixtures/real_excel.xls");
    let original = std::fs::read(&source).unwrap();
    let name = store::add_file(&dir, &source).unwrap();
    let file = format!("{name}.xls");
    assert_eq!(std::fs::read(dir.join(&file)).unwrap(), original);
    let expected = sheetcore::xlsx::load(&source).unwrap();
    let copy = store::load(&dir, &file).unwrap();
    assert!(copy.path.is_none());
    let out = env.path("新表.xls");
    save(&out, &copy);
    let out = sheetcore::xlsx::load(&out).unwrap();
    assert_eq!(out.sheets.len(), expected.sheets.len());
    assert_eq!(out.sheets[0].used_bounds(), expected.sheets[0].used_bounds());
    assert_eq!(std::fs::read(dir.join(&file)).unwrap(), original);
}

#[test]
fn gallery_menu_renames_and_deletes_only_the_chosen_template() {
    let env = TestEnv::new("my-templates-manage");
    let dir = dir(&env);
    store::save_workbook(&dir, &book(1.0), "甲", &[]).unwrap();
    store::save_workbook(&dir, &book(2.0), "乙", &[]).unwrap();
    let kept = std::fs::read(dir.join("乙.xlsx")).unwrap();
    let mut p = Probe::new();
    p.go_home();
    p.click("模板库");

    p.click("更多操作：甲");
    p.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(p.has("更多操作：甲"), "Esc 只关菜单，不离开模板库");
    p.click("更多操作：甲");
    p.click("重命名…");
    p.type_name("乙");
    p.click("重命名");
    assert!(p.app.app.my_templates.dialog_open(), "重名时不能确认");
    p.type_name("丙");
    p.click("重命名");
    p.settle();
    assert_eq!(names(&dir), ["丙", "乙"]);
    assert_eq!(amount(&store::load(&dir, "丙.xlsx").unwrap()), Value::Number(1.0));
    assert!(store::list(&dir).iter().all(|i| i.preview.is_some()), "改名后缩略图仍在");

    p.click("更多操作：丙");
    p.click("删除…");
    p.click("取消");
    assert_eq!(names(&dir), ["丙", "乙"]);
    p.click("更多操作：丙");
    p.click("删除…");
    p.click("删除");
    p.settle();
    assert_eq!(names(&dir), ["乙"]);
    assert_eq!(std::fs::read(dir.join("乙.xlsx")).unwrap(), kept);
}

#[test]
fn home_shows_recent_templates_only_when_some_exist() {
    let env = TestEnv::new("my-templates-home");
    let dir = dir(&env);
    let mut p = Probe::new();
    p.go_home();
    assert!(p.app.app.my_templates.list_refresh_settled());
    assert!(p.app.app.my_templates.list_completed_gen() >= 1);
    assert!(p.app.app.my_templates.items().is_empty());
    assert!(!p.has("全部模板"), "没有自己的模板时首页保持原样");
    p.click("模板库");
    assert!(p.has("添加文件…"));

    for (n, name) in ["一", "二", "三", "四"].into_iter().enumerate() {
        store::save_workbook(&dir, &book(n as f64), name, &[]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    let mut p = Probe::new();
    p.go_home();
    assert!(p.app.app.my_templates.list_refresh_settled());
    let listed_names: Vec<&str> = p.app.app.my_templates.items().iter().map(|i| i.name.as_str()).collect();
    assert_eq!(listed_names, ["四", "三", "二", "一"], "4 个模板应按最近使用倒序完整载入");
    let buttons = p.nodes(Role::Button);
    let pos_of = |label: &str| {
        buttons
            .iter()
            .find(|(l, _)| l == label)
            .unwrap_or_else(|| panic!("首页应有「{label}」"))
            .1
    };
    let (x4, x3, x2) = (pos_of("四").x, pos_of("三").x, pos_of("二").x);
    assert!(x4 < x3 && x3 < x2, "首页快捷行应按最近使用顺序从左到右排列: {x4} < {x3} < {x2}");
    assert!(!p.has("一"), "首页最多三个");
    p.click("二");
    p.settle();
    assert!(!p.app.workspace.show_start);
    assert_eq!(p.app.wb.save_file_stem(), "二");
    assert_eq!(store::list(&dir)[0].name, "二", "刚用过的排最前");
    p.go_home();
    assert!(p.app.app.my_templates.list_refresh_settled());
    let reordered: Vec<&str> = p.app.app.my_templates.items().iter().map(|i| i.name.as_str()).collect();
    assert_eq!(reordered, ["二", "四", "三", "一"], "再次回到首页时列表应反映最新顺序");
    p.click("全部模板");
    assert!(p.has("更多操作：一"));
}

#[test]
fn m5p3d2_792_go_home_waits_for_async_template_list_under_vault_contention() {
    let env = TestEnv::new("m5p3d2-792-template-list-contention");
    let dir = dir(&env);

    // 1. Empty vault under cross-thread vault mutex contention: refresh is requested,
    //    stays unsettled while held, and completes cleanly once released.
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let empty_holder = std::thread::spawn(move || {
        let _guard = super::store::lock();
        let _ = locked_tx.send(());
        let _ = release_rx.recv();
    });
    locked_rx.recv().unwrap();

    let mut p = Probe::new();
    p.app.workspace.show_start = true;
    for _ in 0..3 {
        let _ = p.step(vec![]);
    }
    assert!(p.app.app.my_templates.listed, "entering home must request initial list refresh");
    assert!(p.app.app.my_templates.list_requested_gen() >= 1);
    assert_eq!(
        p.app.app.my_templates.list_completed_gen(),
        0,
        "list refresh must NOT report completed while vault mutex is held"
    );
    assert!(!p.app.app.my_templates.list_refresh_settled());

    release_tx.send(()).unwrap();
    empty_holder.join().unwrap();
    p.go_home();
    assert!(p.app.app.my_templates.list_refresh_settled());
    assert_eq!(
        p.app.app.my_templates.list_completed_gen(),
        p.app.app.my_templates.list_requested_gen()
    );
    assert!(p.app.app.my_templates.items().is_empty());
    assert!(!p.has("全部模板"));

    // 2. 4-template vault under live cross-thread contention held across Probe::go_home():
    //    go_home() must block until contention clears AND the real 4-template list publishes.
    for (n, name) in ["甲", "乙", "丙", "丁"].into_iter().enumerate() {
        store::save_workbook(&dir, &book((n + 1) as f64), name, &[]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
    }

    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let content_holder = std::thread::spawn(move || {
        let guard = super::store::lock();
        locked_tx.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(120));
        let released_at = std::time::Instant::now();
        drop(guard);
        released_at
    });
    locked_rx.recv().unwrap();

    let mut p = Probe::new();
    p.go_home();
    let returned_at = std::time::Instant::now();
    let released_at = content_holder.join().unwrap();
    assert!(
        returned_at >= released_at,
        "Probe::go_home must wait until vault lock contention releases and real list publishes"
    );
    assert!(p.app.app.my_templates.list_refresh_settled());
    let listed: Vec<&str> = p.app.app.my_templates.items().iter().map(|i| i.name.as_str()).collect();
    assert_eq!(listed, ["丁", "丙", "乙", "甲"]);

    let buttons = p.nodes(Role::Button);
    let pos_of = |label: &str| {
        buttons
            .iter()
            .find(|(l, _)| l == label)
            .unwrap_or_else(|| panic!("首页应展示「{label}」"))
            .1
    };
    let (x4, x3, x2) = (pos_of("丁").x, pos_of("丙").x, pos_of("乙").x);
    assert!(x4 < x3 && x3 < x2, "4 模板首页快捷行顺序应为 丁 < 丙 < 乙: {x4}, {x3}, {x2}");
    assert!(!p.has("甲"), "首页快捷行最多展示最近 3 个模板");
    p.click("全部模板");
    for name in ["丁", "丙", "乙", "甲"] {
        assert!(p.has(&format!("更多操作：{name}")), "模板库应包含「{name}」");
    }
}

#[test]
fn finished_copy_waits_for_the_cell_being_edited() {
    let env = TestEnv::new("my-templates-late");
    let dir = dir(&env);
    store::save_workbook(&dir, &book(1.0), "周报", &[]).unwrap();
    let mut p = Probe::new();
    p.app.wb = book(42.0);
    p.open_page(1);
    p.until("读取模板列表", |app| !app.app.my_templates.items().is_empty());
    let uid = p.app.doc_uid;
    p.click("周报");
    p.app.begin_edit(Some("输入中".into()));
    p.until("副本读好", |app| app.app.my_templates.opening.is_none());
    let _ = p.step(vec![]);
    assert!(p.app.doc_uid == uid && p.app.editing.is_some(), "不能打断正在输入的单元格");
    assert!(p.app.app.my_templates.ready.is_some());
    assert!(p.app.finish_pending_edit());
    p.settle();
    assert_ne!(p.app.doc_uid, uid);
    assert_eq!(p.app.wb.save_file_stem(), "周报");
}

#[test]
fn damaged_index_and_missing_file_do_not_block_templates() {
    let env = TestEnv::new("my-templates-damaged");
    let dir = dir(&env);
    store::save_workbook(&dir, &book(1.0), "甲", &[]).unwrap();
    store::save_workbook(&dir, &book(2.0), "乙", &[]).unwrap();
    std::fs::write(dir.join("index.json"), b"{broken").unwrap();
    assert_eq!(names(&dir), ["乙", "甲"]);
    let mut p = Probe::new();
    p.go_home();
    p.click("模板库");
    std::fs::remove_file(dir.join("甲.xlsx")).unwrap();
    let uid = p.app.doc_uid;
    p.click("甲");
    p.settle();
    assert_eq!(p.app.doc_uid, uid);
    // The failure is reported before the list is read again.
    p.until("列表更新", |app| !app.app.my_templates.items().iter().any(|i| i.name == "甲"));
    p.click("模板库");
    p.click("乙");
    p.settle();
    assert_eq!(amount(&p.app.wb), Value::Number(2.0));
    assert!(store::list(&dir)[0].preview.is_some(), "使用后补上缩略图");
}

#[test]
fn m314x_window_close_waits_for_a_template_that_is_still_being_saved() {
    let env = TestEnv::new("m314x-template-close");
    env.sc("SC_AUTO_SHARE", "0");
    let d = dir(&env);
    for fails in [false, true] {
        let name = if fails { "Blocked" } else { "Wait" };
        let mut p = Probe::new();
        p.app.app.prefs.name_onboarded = true;
        p.app.doc.collab.auto_share = false;
        p.app.wb = book(44.);
        p.app.wb.dirty = false;
        p.app.wb.draft_title = Some(name.into());
        p.open_page(0);
        p.click("存为模板…");
        p.type_name(name);
        let _ = p.step(vec![]);
        let hold = store::lock();
        p.click("存为模板");
        assert!(p.app.app.my_templates.busy());
        let mut close = |p: &mut Probe, request: bool| {
            p.time += 0.05;
            let mut raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
                time: Some(p.time),
                ..Default::default()
            };
            if request {
                raw.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().events.push(egui::ViewportEvent::Close);
            }
            let (app, frame) = (&mut p.app, &mut p.frame);
            let mut out = p.ctx.run(raw, |ctx| eframe::App::update(&mut **app, ctx, frame));
            out.viewport_output.remove(&egui::ViewportId::ROOT).unwrap().commands
        };
        assert!(close(&mut p, true).contains(&egui::ViewportCommand::CancelClose));
        assert!(!close(&mut p, false).contains(&egui::ViewportCommand::Close));
        assert!(!d.join(format!("{name}.xlsx")).exists());
        if fails {
            // The library turns read-only for this name while the job waits.
            std::fs::create_dir(d.join(format!("{name}.xlsx"))).unwrap();
        }
        drop(hold);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut closed = false;
        while p.app.workspace.save_all_before_exit {
            closed |= close(&mut p, false).contains(&egui::ViewportCommand::Close);
            assert!(std::time::Instant::now() < deadline, "{}", p.app.status);
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        assert_eq!(closed, !fails);
        // The reason of a failure arrives before the end of its job.
        while p.app.app.my_templates.busy() {
            assert!(!close(&mut p, false).contains(&egui::ViewportCommand::Close));
            assert!(std::time::Instant::now() < deadline, "{}", p.app.status);
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        assert_eq!(d.join(format!("{name}.xlsx")).is_file(), !fails);
    }
}

#[cfg(test)]
mod m5p2c_o_convert_ui;
