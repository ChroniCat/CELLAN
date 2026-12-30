use super::*;
use crate::test_env::TestEnv;
use HomePageAction::*;
use egui::{Event, Key, Modifiers, PointerButton, Pos2, accesskit::Role};

fn key(key: Key) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

fn node(out: &egui::FullOutput, role: Role, label: &str) -> Option<Pos2> {
    out.platform_output
        .accesskit_update
        .as_ref()?
        .nodes
        .iter()
        .find_map(|(_, n)| {
            if n.role() != role || n.label() != Some(label) {
                return None;
            }
            let b = n.bounds()?;
            Some(egui::pos2(
                (b.x0 + b.x1) as f32 / 2.0,
                (b.y0 + b.y1) as f32 / 2.0,
            ))
        })
}

fn entry(path: PathBuf, pinned: bool) -> HomeRecentEntry {
    HomeRecentEntry {
        lower_haystack: path.to_string_lossy().to_lowercase(),
        name: path.file_name().unwrap().to_string_lossy().into_owned(),
        path,
        pinned,
        short_dir: "…/finance".into(),
        size_txt: "—".into(),
        modified_ms: None,
    }
}

impl HomeProbe {
    fn right_click(&mut self, point: Pos2) -> egui::FullOutput {
        assert!(self.press_at(point, PointerButton::Secondary).is_empty());
        self.frame(vec![]);
        self.frame(vec![]).0
    }

    fn choose(&mut self, pos: Pos2, label: &str) -> HomePageAction {
        let out = self.right_click(pos);
        let center = node(&out, Role::MenuItem, label).unwrap_or_else(|| panic!("no {label}"));
        let mut acts = self.click_at(center);
        assert_eq!(acts.len(), 1, "{label} at {center:?}: {acts:?}");
        acts.remove(0)
    }
}

#[test]
fn recent_menu_dispatches_to_right_clicked_path_including_pin_and_remove_zones() {
    let _env = TestEnv::new("home-recent-context");
    let mut probe = HomeProbe::new(1120.0, 740.0, 1.25);
    let path = PathBuf::from(r"\\nas\finance\预算 2026.03.xls");
    probe.entries.push(entry(path.clone(), true));
    let other = PathBuf::from(r"D:\临时\预算 2026.03.xls");
    probe.entries.push(entry(other.clone(), false));
    // AccessKit 节点的枚举次序不代表屏幕次序，按唯一的固定按钮定位同名行。
    let pin = probe.button("取消固定").center();
    let at_pin = |rect: &Rect| rect.y_range().contains(pin.y);
    let rows = probe.buttons("预算 2026.03.xls");
    assert_eq!(rows.len(), 2);
    let row = rows.iter().copied().find(at_pin).unwrap().center();
    let lower = rows.iter().find(|r| r.top() > pin.y).unwrap().center();
    let close = probe
        .buttons("从最近列表移除")
        .into_iter()
        .find(at_pin)
        .unwrap()
        .center();
    assert!(matches!(probe.choose(lower, "打开"), OpenRecent(p) if p == other));
    assert!(matches!(probe.choose(pin, "重命名"), RenameRecent(p) if p == path));
    assert!(
        matches!(probe.choose(close, "打开文件位置"), RecentShell(p, recent::ShellAction::Reveal) if p == path)
    );
    assert!(matches!(probe.choose(row, "打开"), OpenRecent(p) if p == path));
    assert!(matches!(probe.choose(row, "取消固定"), TogglePin(p) if p == path));
    assert!(matches!(probe.choose(row, "从最近列表移除"), RemoveRecent(p) if p == path));
    assert!(matches!(probe.choose(row, "复制文件"), CopyRecentFile(p) if p == path));
    assert!(matches!(probe.choose(row, "查找此文件的备份"), SearchBackups(p) if p == path));
    assert!(matches!(probe.choose(row, "重新定位文件…"), RelinkRecent(p) if p == path));
    assert!(
        matches!(probe.choose(row, "文件属性"), RecentShell(p, recent::ShellAction::Properties) if p == path)
    );
    assert!(matches!(
        probe.choose(row, "清理失效记录"),
        PruneMissingRecent
    ));
    for (label, expected) in [
        ("复制文件路径", r"\\nas\finance\预算 2026.03.xls"),
        ("复制文件夹路径", r"\\nas\finance\"),
        ("复制文件名", "预算 2026.03.xls"),
        ("复制文件名（不含扩展名）", "预算 2026.03"),
    ] {
        let CopyRecentText(text) = probe.choose(row, label) else {
            panic!("{label}")
        };
        assert_eq!(text.trim_end_matches('\\'), expected.trim_end_matches('\\'));
    }
    assert!(!probe.thumb_worker.has_worker_thread());
}

#[test]
fn recent_menu_escape_keyboard_and_outside_click_do_not_open_or_clear_search() {
    let env = TestEnv::new("home-menu-keyboard");
    let mut probe = HomeProbe::new(460.0, 350.0, 1.5);
    let path = env.path("Budget.xls");
    probe.entries.push(entry(path.clone(), false));
    probe.query = "budget".into();
    let row = probe.button("Budget.xls").center();
    let out = probe.right_click(row);
    assert!(node(&out, Role::MenuItem, "清理失效记录").is_none());
    let mut point = node(&out, Role::MenuItem, "打开文件位置").unwrap();
    assert!(point.y > 0.0 && point.y < probe.size.y);
    assert!(probe.frame(vec![key(Key::Escape)]).1.is_empty());
    assert_eq!(probe.query, "budget");
    assert!(node(&probe.frame(vec![]).0, Role::MenuItem, "打开").is_none());
    assert!(
        matches!(probe.frame(vec![key(Key::F2)]).1.as_slice(), [RenameRecent(p)] if p == &path)
    );
    let mut shortcut = key(Key::F10);
    if let Event::Key { modifiers, .. } = &mut shortcut {
        *modifiers = Modifiers::SHIFT;
    }
    probe.frame(vec![shortcut]);
    probe.frame(vec![]);
    assert!(probe.frame(vec![key(Key::ArrowDown)]).1.is_empty());
    assert!(
        matches!(probe.frame(vec![key(Key::Enter)]).1.as_slice(), [RenameRecent(p)] if p == &path)
    );
    probe.frame(vec![]);
    let out = probe.right_click(row);
    point = node(&out, Role::MenuItem, "重命名").unwrap();
    let outside = egui::pos2(
        if point.x > row.x {
            row.x - 110.0
        } else {
            row.x + 110.0
        },
        row.y,
    );
    assert!(probe.click_at(outside).is_empty());
    assert!(node(&probe.frame(vec![]).0, Role::MenuItem, "重命名").is_none());
    assert_eq!(probe.query, "budget");
    probe.right_click(row);
    probe.entries.clear();
    assert!(node(&probe.frame(vec![]).0, Role::MenuItem, "重命名").is_none());
}

fn pointer(pos: Pos2, button: PointerButton) -> Vec<Event> {
    let press = |pressed| Event::PointerButton {
        pos,
        button,
        pressed,
        modifiers: Modifiers::NONE,
    };
    vec![Event::PointerMoved(pos), press(true), press(false)]
}

fn draw_frame(
    ctx: &egui::Context,
    events: Vec<Event>,
    mut contents: impl FnMut(&mut egui::Ui),
) -> egui::FullOutput {
    ctx.run(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1100.0, 740.0))),
            events,
            ..Default::default()
        },
        |ctx| {
            ui_kit::reset_dialog_blocking(ctx);
            egui::CentralPanel::default().show(ctx, &mut contents);
        },
    )
}

#[test]
fn recent_menu_host_renames_closed_file_and_copies_new_path_without_opening_it() {
    let env = TestEnv::new("home-menu-rename");
    let old = env.path("内部预算.xls");
    let new = env.path("预算 2026.03.xls");
    std::fs::write(&old, b"unchanged ledger").unwrap();
    recent::toggle_pin(&old);
    let ctx = egui::Context::default();
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    ctx.enable_accesskit();
    app.workspace.show_start = true;
    let uid = app.doc_uid;
    let draw = |app: &mut crate::SheetApp, events| draw_frame(&ctx, events, |ui| app.home_page(ui));
    let choose = |app: &mut crate::SheetApp, name, label| {
        draw(app, vec![]);
        let out = draw(app, vec![]);
        let at = node(&out, Role::Button, name).expect("recent row");
        draw(app, pointer(at, PointerButton::Secondary));
        draw(app, vec![]);
        let out = draw(app, vec![]);
        let at = node(&out, Role::MenuItem, label).expect("menu item");
        draw(app, pointer(at, PointerButton::Primary))
    };
    let begin_rename = |app: &mut crate::SheetApp| {
        choose(app, "内部预算.xls", "重命名");
        let edit = egui::Id::new("home_recent_rename").with(&old);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            draw(app, vec![]);
            assert!(crate::doc_io::tabs::recent_rename::is_open(&ctx));
            if ctx.memory(|m| m.has_focus(edit)) {
                break;
            }
            assert!(
                std::time::Instant::now() < until,
                "rename field never ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        draw(app, vec![]);
    };
    begin_rename(&mut app);
    for event in [
        egui::ImeEvent::Preedit("yusuan".into()),
        egui::ImeEvent::Commit("预算".into()),
    ] {
        draw(&mut app, vec![Event::Ime(event), key(Key::Enter)]);
        draw(&mut app, vec![]);
        assert!(crate::doc_io::tabs::recent_rename::is_open(&ctx));
        assert!(old.is_file());
    }
    draw(&mut app, vec![key(Key::Escape)]);
    assert!(!crate::doc_io::tabs::recent_rename::is_open(&ctx));
    assert_eq!(recent::load(), [old.clone()]);
    begin_rename(&mut app);
    draw(&mut app, vec![Event::Text("预算 2026.03".into())]);
    draw(&mut app, vec![key(Key::Enter)]);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while crate::doc_io::tabs::recent_rename::is_open(&ctx) {
        draw(&mut app, vec![]);
        assert!(
            std::time::Instant::now() < until,
            "rename dialog still open"
        );
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    assert!(!old.exists());
    assert_eq!(std::fs::read(&new).unwrap(), b"unchanged ledger");
    assert_eq!(recent::load(), [new.clone()]);
    assert!(recent::is_pinned(&new));
    app.clipboard.tb_clip_objs.push(Default::default());
    let out = choose(&mut app, "预算 2026.03.xls", "复制文件路径");
    assert!(out.platform_output.commands.iter().any(|c| {
        matches!(c, egui::OutputCommand::CopyText(text) if text == &new.display().to_string())
    }));
    assert!(app.clipboard.tb_clip_objs.is_empty());
    choose(&mut app, "预算 2026.03.xls", "查找此文件的备份");
    assert!(app.app.backup_center.open);
    assert_eq!(
        app.app.backup_center.ui_state.search_query,
        new.display().to_string()
    );
    assert!(app.workspace.show_start);
    assert_eq!(uid, app.doc_uid);
}

#[cfg(test)]
mod m5p2c_o_convert_menu;
