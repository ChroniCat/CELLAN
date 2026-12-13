//! 复用公共生产 token 扫描器，一次遍历供四项 UI 门禁共用。
//! 仅检查创建入口和普通回车提交，业务层仍可操作 Response、光标状态和快捷键。

use super::{
    Delim::*, FileHits, Hit, ParsedSource, Token, TokenKind::*, collect_rs_tree,
    find_matching_close, m6_test_module, parse_production_source, rel_posix, repo_root,
    split_top_level_commas,
};
use std::{collections::HashMap, fs, path::Path, sync::OnceLock};

#[derive(Default)]
pub(super) struct Audit {
    controls: Vec<String>,
    pub(super) panels: Vec<String>,
    pub(super) scroll: Vec<String>,
    pub(super) scroll_count: usize,
    pub(super) text: Vec<FileHits>,
}

#[derive(Default)]
struct Sites {
    controls: Vec<Hit>,
    panels: Vec<Hit>,
    scroll: Vec<Hit>,
    scroll_count: usize,
    text: Vec<Hit>,
}

fn is_ui_kit(rel: &str) -> bool {
    rel == "crates/app/src/ui_kit.rs" || rel.starts_with("crates/app/src/ui_kit/")
}

// 测试辅助函数可不带 #[test]，但只凭文件名或目录名不能豁免生产代码。
// 只对有命中的文件检查父级声明，也覆盖 #[cfg(test)] mod tests 下的子模块。
fn test_module(src: &Path, path: &Path) -> bool {
    let mut child = path;
    while child != src {
        let dir = child.parent().unwrap();
        let name = child.file_stem().unwrap().to_str().unwrap();
        if name != "mod"
            && [
                dir.join("main.rs"),
                dir.join("mod.rs"),
                dir.with_extension("rs"),
                dir.join("lib.rs"),
            ]
            .iter()
            .filter(|owner| owner.as_path() != path)
            .filter_map(|owner| fs::read_to_string(owner).ok())
            .any(|owner| m6_test_module(&owner, name))
        {
            return true;
        }
        child = dir;
    }
    false
}

pub(super) fn audit() -> &'static Audit {
    static RESULT: OnceLock<Audit> = OnceLock::new();
    RESULT.get_or_init(|| {
        let root = repo_root();
        let src = root.join("crates/app/src");
        let mut files = Vec::new();
        collect_rs_tree(&src, &mut files, true);
        assert!(files.contains(&src.join("main.rs")) && files.contains(&src.join("ui_kit.rs")));
        let mut report = Audit::default();
        for path in files {
            let rel = rel_posix(&root, &path);
            let content = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{rel}: {e}"));
            let parsed = parse_production_source(&content);
            let sites = inspect(&rel, &parsed);
            if sites.controls.is_empty()
                && sites.panels.is_empty()
                && sites.text.is_empty()
                && sites.scroll_count == 0
            {
                continue;
            }
            if test_module(&src, &path) {
                continue;
            }
            let describe =
                |h: Hit| format!("{rel}:{} {}  {}", h.line, h.detail, parsed.snippet(h.line));
            report
                .controls
                .extend(sites.controls.into_iter().map(describe));
            report.panels.extend(sites.panels.into_iter().map(describe));
            report.scroll.extend(sites.scroll.into_iter().map(describe));
            report.scroll_count += sites.scroll_count;
            if !sites.text.is_empty() {
                report.text.push(FileHits {
                    rel,
                    entries: sites
                        .text
                        .into_iter()
                        .map(|h| (h.line, h.detail, parsed.snippet(h.line).to_owned()))
                        .collect(),
                });
            }
        }
        report
    })
}

#[test]
fn standard_controls_and_enter_must_use_ui_kit() {
    let violations = &audit().controls;
    assert!(
        violations.is_empty(),
        "业务控件和普通 Enter 提交请复用 ui_kit，缺少变体时扩展公共组件：\n{}",
        violations.join("\n")
    );
}

// Rust 词法层仅解析文件内常见的 use / type 别名。显式来自其他库的同名类型不属于 egui。
#[derive(Default)]
struct Names<'a>(HashMap<&'a str, &'a str>);

impl<'a> Names<'a> {
    fn imports(&mut self, path: &'a [Token<'a>], mut egui: bool) {
        let mut name = "";
        let mut alias = "";
        for (i, token) in path.iter().enumerate() {
            match token.kind {
                Ident("as") => {
                    if let Some(Ident(a)) = path.get(i + 1).map(|t| t.kind) {
                        alias = a;
                    }
                    break;
                }
                Ident(n) => {
                    name = n;
                    egui |= n == "egui" || self.0.get(n) == Some(&"egui");
                }
                Open(Brace) => {
                    if let Some(end) = find_matching_close(path, i) {
                        for sub in split_top_level_commas(&path[i + 1..end]) {
                            self.imports(sub, egui);
                        }
                    }
                    return;
                }
                _ => {}
            }
        }
        if name.is_empty() || (name == "self" && alias.is_empty()) {
            return;
        }
        let local = if alias.is_empty() { name } else { alias };
        let ty = if !egui {
            ""
        } else if name == "self" {
            "egui"
        } else {
            name
        };
        self.0.insert(local, ty);
    }

    fn collect(t: &'a [Token<'a>]) -> Self {
        let mut names = Self::default();
        for (i, token) in t.iter().enumerate() {
            match token.kind {
                Ident("use") => {
                    let tail = &t[i + 1..];
                    if let Some(end) = tail.iter().position(|tok| tok.kind == Semi) {
                        names.imports(&tail[..end], false);
                    }
                }
                Ident("struct" | "enum" | "union") => {
                    if let Some(Ident(n)) = t.get(i + 1).map(|tok| tok.kind) {
                        names.0.insert(n, "");
                    }
                }
                Ident("type") => {
                    if let Some(Ident(local)) = t.get(i + 1).map(|tok| tok.kind)
                        && let Some(eq) =
                            t[i + 1..].iter().position(|x| matches!(x.kind, Eq | Semi))
                        && t[i + 1 + eq].kind == Eq
                    {
                        let mut j = i + 2 + eq;
                        while t.get(j + 1).is_some_and(|x| x.kind == ColonColon) {
                            j += 2;
                        }
                        let ty = names.resolve(t, j).unwrap_or("");
                        names.0.insert(local, ty);
                    }
                }
                _ => {}
            }
        }
        names
    }

    fn resolve(&self, t: &[Token<'a>], i: usize) -> Option<&'a str> {
        let Ident(name) = t.get(i)?.kind else {
            return None;
        };
        if i == 0 || t[i - 1].kind != ColonColon {
            return Some(self.0.get(name).copied().unwrap_or(name));
        }
        // egui::widgets::Button、eframe::egui::Button、use egui as gui。
        let mut j = i;
        while j >= 2 && t[j - 1].kind == ColonColon {
            j -= 2;
            if let Ident(n) = t[j].kind
                && (n == "egui" || self.0.get(n) == Some(&"egui"))
            {
                return Some(name);
            }
        }
        None
    }
}

// 只沿当前 builder 的方法链前进，跨过参数与闭包，不借用嵌套或相邻控件的配置。
fn configured_chain_method(t: &[Token<'_>], mut open: usize, target_method: &str) -> bool {
    while let Some(end) = find_matching_close(t, open) {
        let Some(next) = t.get(end + 1..end + 4) else {
            break;
        };
        let [Dot, Ident(method), Open(Paren)] = [next[0].kind, next[1].kind, next[2].kind] else {
            break;
        };
        if method == target_method {
            return true;
        }
        if method.starts_with("show") {
            break;
        }
        open = end + 3;
    }
    false
}

fn configured_scroll(t: &[Token<'_>], open: usize) -> bool {
    configured_chain_method(t, open, "auto_shrink")
}

fn pointer_button(t: &[Token<'_>], open: usize, names: &Names<'_>) -> bool {
    let Some(end) = find_matching_close(t, open) else {
        return false;
    };
    let args = &t[open + 1..end];
    args.is_empty()
        || (args
            .iter()
            .all(|t| matches!(t.kind, Ident(_) | ColonColon | Comma))
            && args.iter().any(|t| {
                matches!(t.kind, Ident(n) if matches!(n, "PointerButton" | "MouseButton")
                    || matches!(names.0.get(n).copied(), Some("PointerButton" | "MouseButton")))
            }))
}

fn negated(t: &[Token<'_>], mut i: usize) -> bool {
    while i >= 2 && t[i - 1].kind == Dot {
        i -= 2;
    }
    i > 0 && t[i - 1].kind == Bang
}

// 普通提交可能写成 (r.lost_focus() || r.has_focus()) && ui.input(|i| { ... })。
// 不跨越语句、条件分支和参数边界，不拦截显式修饰键组合或 consume_key。
fn plain_enter<'a>(t: &[Token<'a>], dot: usize, names: &Names<'a>) -> bool {
    if negated(t, dot + 1) {
        return false;
    }
    let mut and = false;
    let mut enter = false;
    let mut depth = 0usize;
    let start = t[..dot]
        .iter()
        .rposition(|x| {
            matches!(
                x.kind,
                Semi | Eq | Open(Brace) | Close(Brace) | FatArrow | Comma | Ident("if")
            )
        })
        .map_or(0, |i| i + 1);
    for i in start..t.len() {
        let next = |n: usize| t.get(i + n).map(|x| x.kind);
        if matches!(
            t[i].kind,
            Ident("ctrl" | "alt" | "shift" | "command" | "mac_cmd")
        ) && !negated(t, i)
        {
            return false;
        }
        if i < dot + 4 {
            continue;
        }
        match t[i].kind {
            Semi | Eq | FatArrow => break,
            Open(Brace) if t[i - 1].kind != OtherPunct('|') => break,
            Comma | Close(Brace) if depth == 0 => break,
            Open(_) => depth += 1,
            Close(_) => depth = depth.saturating_sub(1),
            OtherPunct('|') if depth == 0 && next(1) == Some(OtherPunct('|')) => {
                let also_focused = t[i + 2..]
                    .iter()
                    .take_while(|x| matches!(x.kind, Ident(_) | Dot))
                    .last()
                    .is_some_and(|x| x.kind == Ident("has_focus"));
                if and || !also_focused {
                    break;
                }
            }
            OtherPunct('&') if next(1) == Some(OtherPunct('&')) => and = true,
            Ident("key_pressed") if and && next(1) == Some(Open(Paren)) && !negated(t, i) => {
                let mut key = i + 2;
                while t.get(key + 1).is_some_and(|x| x.kind == ColonColon) {
                    key += 2;
                }
                enter |= t.get(key).is_some_and(|x| x.kind == Ident("Enter"))
                    && (key == i + 2 || names.resolve(t, key - 2) == Some("Key"));
            }
            _ => {}
        }
    }
    enter
}

/// 检测字体字号参数是否使用了 `.5` 半像素字号字面量（Windows 100%/125% DPI 下易致中文发虚）。
fn has_half_pt_font_arg(
    parsed: &ParsedSource<'_>,
    tokens: &[Token<'_>],
    open_paren: usize,
    callee: &str,
) -> bool {
    let Some(close_paren) = find_matching_close(tokens, open_paren) else {
        return false;
    };
    let args = split_top_level_commas(&tokens[open_paren + 1..close_paren]);
    let Some(last) = args.last() else {
        return false;
    };
    if last.len() != 1 || last[0].kind != NumberLit {
        return false;
    }
    let line_txt = parsed.snippet(last[0].line);
    // 仅在对应调用的括号内扫描，避免同行后续参数（如 `FontId::proportional(10.0), fg, bounds, 1.5`）误报
    let needle = format!("{callee}(");
    let search_slice = if let Some(start) = line_txt.find(&needle) {
        let after = &line_txt[start + needle.len()..];
        let end = after.find(')').unwrap_or(after.len());
        &after[..end]
    } else {
        // 多行调用时，字面量单独成行，直接检查该行即可
        line_txt
    };
    let bytes = search_slice.as_bytes();
    for idx in 0..bytes.len() {
        if bytes[idx] == b'.'
            && idx > 0
            && bytes[idx - 1].is_ascii_digit()
            && bytes.get(idx + 1) == Some(&b'5')
        {
            let next = bytes.get(idx + 2).copied();
            if next.is_none_or(|c| !c.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

fn inspect(rel: &str, parsed: &ParsedSource<'_>) -> Sites {
    let mut sites = Sites::default();
    let t = &parsed.tokens;
    let names = Names::collect(t);
    let host = is_ui_kit(rel);
    let has_side_panel_header = !host
        && t.iter()
            .any(|tok| tok.kind == Ident("side_panel_header"));
    for (i, w) in t.windows(3).enumerate() {
        let hit = |detail: String| Hit {
            line: w[0].line,
            end_line: w[2].line,
            detail,
        };
        // 禁止在 ui_kit 之外手写 `egui::Shadow { ... }` / `egui::epaint::Shadow { ... }`，
        // 避免绕过 HighContrast 零阴影策略与统一阴影令牌（跳过函数返回类型 `-> egui::epaint::Shadow {`）。
        if !host
            && w[1].kind == Open(Brace)
            && names.resolve(t, i) == Some("Shadow")
            && !parsed.has_allow_tag_in_span(w[0].line, w[1].line, "manual-shadow")
        {
            let mut path_start = i;
            while path_start >= 2 && t[path_start - 1].kind == ColonColon {
                path_start -= 2;
            }
            let is_return_type =
                path_start >= 1 && t[path_start - 1].kind == ThinArrow;
            if !is_return_type {
                sites.controls.push(hit("Shadow { … } (use ui_kit::*_shadow)".into()));
            }
        }
        let (ty, method) = match [w[0].kind, w[1].kind, w[2].kind] {
            [Dot, Ident("weak_bg_fill"), Eq] if !host => {
                sites.controls.push(hit("widget.weak_bg_fill = …".into()));
                continue;
            }
            [Dot, Ident(method), Open(Paren)] if !host => {
                if method == "button" && pointer_button(t, i + 2, &names) {
                    continue;
                }
                if method == "lost_focus" && plain_enter(t, i, &names) {
                    sites
                        .controls
                        .push(hit(".lost_focus() && ...key_pressed(Key::Enter)".into()));
                }
                if method == "size"
                    && has_half_pt_font_arg(parsed, t, i + 2, method)
                    && !parsed.has_allow_tag_in_span(w[0].line, t[i + 2].line, "half-pt-font")
                {
                    sites.controls.push(hit(
                        "fractional .5pt font size in `.size(…)` (snap to integer tokens::text)"
                            .into(),
                    ));
                }
                ("Ui", method)
            }
            [Ident(_), ColonColon, Ident(method)] => {
                if !host
                    && has_side_panel_header
                    && method == "side_panel_card"
                    && t.get(i + 3).is_some_and(|x| x.kind == Open(Paren))
                    && !configured_chain_method(t, i + 3, "with_header")
                {
                    sites.panels.push(hit(
                        "side_panel_card + side_panel_header missing .with_header()".into(),
                    ));
                }
                if matches!(
                    method,
                    "proportional" | "monospace" | "medium_in" | "bold_in" | "ui_bold_in"
                ) && t.get(i + 3).is_some_and(|x| x.kind == Open(Paren))
                    && has_half_pt_font_arg(parsed, t, i + 3, method)
                    && !parsed.has_allow_tag_in_span(w[0].line, t[i + 3].line, "half-pt-font")
                {
                    sites.controls.push(hit(format!(
                        "fractional .5pt font size in `{method}(…)` (snap to integer tokens::text)"
                    )));
                }
                let Some(ty) = names.resolve(t, i) else {
                    continue;
                };
                (ty, method)
            }
            _ => continue,
        };
        let open = i + 3;
        let constructor = t.get(open).is_some_and(|x| x.kind == Open(Paren));
        match (ty, method) {
            ("ScrollArea", "vertical" | "horizontal" | "both" | "new" | "neither" | "default")
                if constructor =>
            {
                sites.scroll_count += 1;
                if !configured_scroll(t, open)
                    && !parsed.has_allow_tag_in_span(w[0].line, t[open].line, "scroll-shrink")
                {
                    sites.scroll.push(hit(format!("ScrollArea::{method}")));
                }
            }
            _ if host => {}
            ("SidePanel", "right" | "new") if constructor => {
                // 网格的滚动条轨道不属于功能侧栏。显式 Left 也不占用右侧栏槽位。
                let grid_bar = rel == "crates/app/src/grid/mod.rs"
                    && method == "right"
                    && t.get(open + 1).is_some_and(|arg| {
                        arg.kind == StringLit && parsed.snippet(arg.line).contains("\"grid_vsb\"")
                    });
                let left = method == "new"
                    && t[open + 1..]
                        .iter()
                        .take_while(|x| matches!(x.kind, Ident(_) | ColonColon))
                        .last()
                        .is_some_and(|x| x.kind == Ident("Left"));
                if !grid_bar
                    && !left
                    && !parsed.has_allow_tag_in_span(w[0].line, t[open].line, "side-panel-right")
                {
                    sites.panels.push(hit(format!("SidePanel::{method}")));
                }
            }
            (
                "Ui",
                "button"
                | "small_button"
                | "selectable_label"
                | "selectable_value"
                | "color_edit_button_srgb"
                | "color_edit_button_srgba",
            )
            | ("Button" | "Window", "new")
            | ("ComboBox" | "Slider" | "ProgressBar", _)
            | ("Frame", "popup") => {
                sites.controls.push(hit(format!("{ty}::{method}")));
            }
            ("TextEdit", "singleline" | "multiline") => {
                sites.text.push(hit(format!("TextEdit::{method}")));
            }
            ("Ui", "text_edit_singleline" | "text_edit_multiline") => {
                sites.text.push(hit(format!(".{method}(")));
            }
            _ => {}
        }
    }
    sites
}

pub(super) fn find_bare_text_edit_hits(parsed: &ParsedSource<'_>) -> Vec<Hit> {
    inspect("", parsed).text
}

#[test]
fn guard_engine_distinguishes_ui_controls_shortcuts_and_builder_chains() {
    let rel = "crates/app/src/pivot_ui/grid_filter/dialogs.rs";
    let bad = r#"
        use eframe::egui::{Button as B, Slider as S, SidePanel as Pane, TextEdit as Editor};
        use egui as gui;
        type Picker = gui::ComboBox;
        fn wrapper(ui: &mut egui::Ui) {
            ui /* newline */
                .button("Save");
            ui.small_button("Open");
            row.selectable_label(true, label);
            egui::Ui::selectable_value(ui, &mut selected, a, label);
            ui.add(B::new("x"));
            Picker::from_id_salt(id);
            S::from_get_set(range, f);
            gui::ProgressBar::new(0.5);
            egui::Frame::popup(ui.style());
            visuals.widgets.hovered.weak_bg_fill = pal.hover;
            Editor::multiline(&mut value);
            egui::Ui::text_edit_singleline(ui, &mut value);
            Pane::right(id);
            Pane::new(egui::panel::Side::Right, id);
            egui::SidePanel::new(side, id);
            ScrollArea::vertical().show(ui, |ui| {
                ScrollArea::both().auto_shrink([false, false]).show(ui, content);
            });
            ScrollArea::new([true, false]).show(ui, content);
            ScrollArea::horizontal().auto_shrink([false, false]);
        }
    "#;
    let hits = inspect(rel, &parse_production_source(bad));
    assert_eq!(hits.controls.len(), 10, "{:?}", hits.controls);
    assert_eq!(hits.text.len(), 2);
    assert_eq!(hits.panels.len(), 3);
    assert_eq!((hits.scroll.len(), hits.scroll_count), (2, 4));
    let rail =
        parse_production_source("SidePanel::right(\"grid_vsb\");\nSidePanel::right(\"other\");");
    assert_eq!(inspect("crates/app/src/grid/mod.rs", &rail).panels.len(), 1);
    assert_eq!(inspect(rel, &rail).panels.len(), 2);
    let long = format!(
        "ScrollArea::both(){}.auto_shrink([false, false])",
        "\n".repeat(20)
    );
    let areas = inspect(rel, &parse_production_source(&long));
    assert_eq!((areas.scroll.len(), areas.scroll_count), (0, 1));
    for host in [
        "crates/app/src/ui_kit.rs",
        "crates/app/src/ui_kit/controls.rs",
    ] {
        let hits = inspect(host, &parse_production_source(bad));
        assert!(hits.controls.is_empty() && hits.text.is_empty() && hits.panels.is_empty());
        assert_eq!(hits.scroll.len(), 2);
    }
    for expression in [
        "r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))",
        "r.lost_focus() && input.key_pressed(egui::Key::Enter)",
        "(r.lost_focus() || r.has_focus()) && ui.input(|i| i.key_pressed(Key::Enter))",
        "(te.response.lost_focus() || te.response.has_focus()) && ui.input(|i| i.key_pressed(eframe::egui::Key::Enter))",
        "(r.has_focus() || r.lost_focus()) && ui.input(|i| { i.key_pressed(\negui::Key::Enter,\n) && !i.modifiers.ctrl })",
    ] {
        let hits = inspect(
            "crates/app/src/ui_kit_copy.rs",
            &parse_production_source(expression),
        );
        assert_eq!(hits.controls.len(), 1, "{expression}");
    }

    let ok = r##"
        // ui.button("x"); egui::Button::new("x")
        let doc = r#"Slider::new(1); ui.small_button("x")"#;
        #[cfg(test)] mod fixtures { fn helper() { ui.selectable_value(&mut n, 1, "One"); } }
        #[test] fn exercise() { ui.button("Test"); }
        use other::Button;
        Button::new(label);
        transport::Frame::popup(state);
        other::Slider::new(n);
        let _ = visuals.widgets.hovered.weak_bg_fill == pal.hover;
        pointer.button(egui::PointerButton::Primary);
        use egui::PointerButton as Mouse;
        pointer.button(Mouse::Secondary);
        event.button();
        ui_kit::compact_button(ui, "Save");
        egui::TextEdit::load_state(ctx, id);
        SidePanel::left(id);
        SidePanel::new(egui::panel::Side::Left, id);
        use eframe::egui::ScrollArea as List;
        List::vertical().max_height(if narrow { 8. } else { 20. })
            .auto_shrink([false, false]).show(ui, content);
        if r.lost_focus() { if ui.input(|i| i.key_pressed(Key::Enter)) {} }
        let blur = r.lost_focus(); let enter = ui.input(|i| i.key_pressed(Key::Enter));
        if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {}
        if !r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {}
        if r.lost_focus() && ui.input(|i| i.modifiers.ctrl && i.key_pressed(Key::Enter)) {}
        if r.lost_focus() && ui.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Enter)) {}
        if r.lost_focus() || ui.input(|i| i.key_pressed(Key::Enter)) {}
    "##;
    let safe = inspect(rel, &parse_production_source(ok));
    assert!(safe.controls.is_empty(), "{:?}", safe.controls);
    assert!(safe.text.is_empty() && safe.panels.is_empty());
    assert_eq!((safe.scroll.len(), safe.scroll_count), (0, 1));

    // 新增防返潮门禁：裸 Window::new / 手写 Shadow { } / 裸 color_edit_button / side_panel_card 漏 .with_header() / 半像素 .5pt 字号
    let bad_shells = r#"
        fn bad(ctx: &egui::Context, ui: &mut egui::Ui, c: &mut [u8; 3], c32: &mut egui::Color32) {
            egui::Window::new("raw").show(ctx, |_| {});
            let _ = egui::epaint::Shadow { offset: [0, 2], blur: 8, spread: 0, color: egui::Color32::BLACK };
            let _ = ui.color_edit_button_srgb(c);
            let _ = ui.color_edit_button_srgba(c32);
            let _ = egui::FontId::proportional(11.5);
            let _ = egui::RichText::new("hi").size(10.5);
            let _ = ui_kit::medium_in(ctx, 12.5);
            ui_kit::side_panel_card("p", 300.0, 240.0..=400.0).show(ctx, |ui, _| {
                ui_kit::side_panel_header(ui, Icon::Pivot, c32, c32, c32, "t", None, |_| {});
            });
        }
    "#;
    let shell_hits = inspect(rel, &parse_production_source(bad_shells));
    assert_eq!(shell_hits.controls.len(), 7, "{:?}", shell_hits.controls);
    assert_eq!(shell_hits.panels.len(), 1, "{:?}", shell_hits.panels);

    let ok_shells = r#"
        fn paper_shadow() -> egui::epaint::Shadow {
            egui::epaint::Shadow::NONE
        }
        fn good(ctx: &egui::Context, ui: &mut egui::Ui, c: &mut [u8; 3]) {
            let _ = paper_shadow();
            let _ = egui::FontId::proportional(12.0);
            let _ = egui::RichText::new("hi").size(11.0);
            let _ = ui_kit::medium_in(ctx, 12.0);
            ui_kit::color_swatch_picker(ui, "id", c, "tip");
            ui_kit::side_panel_card("p", 300.0, 240.0..=400.0).with_header().show(ctx, |ui, _| {
                ui_kit::side_panel_header(ui, Icon::Pivot, c32, c32, c32, "t", None, |_| {});
            });
        }
    "#;
    let ok_shell_hits = inspect(rel, &parse_production_source(ok_shells));
    assert!(ok_shell_hits.controls.is_empty(), "{:?}", ok_shell_hits.controls);
    assert!(ok_shell_hits.panels.is_empty(), "{:?}", ok_shell_hits.panels);
}
