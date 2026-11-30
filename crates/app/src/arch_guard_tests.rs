//! 代码级防返潮护栏测试（Architecture Guardrails）。
//!
//! 防止后续迭代（或多 AI 协作）重新退回 Ad-hoc 写法：
//! 1. 右侧侧边栏统一走 `ui_kit::side_panel_card`（禁止散装 `egui::SidePanel::right`）；
//! 2. 所有 `egui::ScrollArea` 必须显式配置 `.auto_shrink(...)`；
//! 3. 面向用户的 UI 展示模块禁止对单元格值裸调 `Value::display()`（统一走 `Workbook::display_cell` / `format_cell_display`）；
//! 4. 已退场的旧 1 代 / 2 代透视表模块、字段与弹窗入口不得回流。

use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/app must live two levels under workspace root")
        .to_path_buf()
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if matches!(name, "tests" | "target" | ".git") {
                continue;
            }
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn rel_posix(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn is_test_only_file(rel: &str) -> bool {
    rel.ends_with("_tests.rs")
        || rel.ends_with("/test_env.rs")
        || rel.ends_with("/perf_wave_bench.rs")
        || rel.contains("/tests/")
}

/// 提取生产代码行（跳过 `#[cfg(test)]` 块以及整行注释），保留原始 1-based 行号。
fn production_lines(src: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut pending_cfg_test = false;
    let mut skip_brace_depth: usize = 0;
    let mut in_block_comment = false;

    for (idx, raw_line) in src.lines().enumerate() {
        let trimmed = raw_line.trim();
        let line_no = idx + 1;

        if in_block_comment {
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("/*") {
            if !trimmed.contains("*/") {
                in_block_comment = true;
            }
            continue;
        }
        if trimmed.starts_with("//") {
            continue;
        }

        // 跳过 #[cfg(test)] 修饰的整个 mod / fn / item 块
        if skip_brace_depth > 0 {
            let (opens, closes) = count_braces_outside_strings(raw_line);
            skip_brace_depth = skip_brace_depth.saturating_add(opens).saturating_sub(closes);
            continue;
        }

        if trimmed.starts_with("#[cfg(test)]") || trimmed.starts_with("#[cfg(all(test,") {
            pending_cfg_test = true;
            continue;
        }

        if pending_cfg_test {
            // 可能连着其它属性（如 #[allow(...)]）或紧跟 mod/use/fn
            if trimmed.starts_with("#[") || trimmed.is_empty() {
                continue;
            }
            let (opens, closes) = count_braces_outside_strings(raw_line);
            if opens > closes {
                skip_brace_depth = opens - closes;
                pending_cfg_test = false;
                continue;
            }
            if trimmed.ends_with(';') {
                pending_cfg_test = false;
                continue;
            }
            // 多行函数签名等：等左花括号出现再开始计数
            continue;
        }

        out.push((line_no, raw_line));
    }
    out
}

fn count_braces_outside_strings(line: &str) -> (usize, usize) {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut opens = 0usize;
    let mut closes = 0usize;
    let mut in_str = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            break;
        }
        if b == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        if b == b'\'' {
            // 简单跳过字符字面量 '{' / '}'，避免误计数
            if i + 2 < bytes.len() && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                i += 3;
                continue;
            }
            if i + 3 < bytes.len() && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                i += 4;
                continue;
            }
        }
        if b == b'{' {
            opens += 1;
        } else if b == b'}' {
            closes += 1;
        }
        i += 1;
    }
    (opens, closes)
}

#[test]
fn right_side_panels_must_use_ui_kit_side_panel_card() {
    let root = repo_root();
    let app_src = root.join("crates/app/src");
    let mut files = Vec::new();
    collect_rs_files(&app_src, &mut files);

    // 仅允许唯一封装体 `ui_kit.rs` 与网格右侧滚动条轨道 `grid/mod.rs` 直接调 `SidePanel::right`
    let allowed = [
        "crates/app/src/ui_kit.rs",
        "crates/app/src/grid/mod.rs",
    ];
    let mut violations = Vec::new();

    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) || allowed.contains(&rel.as_str()) {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read app rs file");
        for (line_no, line) in production_lines(&content) {
            if line.contains("SidePanel::right(") && !line.contains("arch-allow: side-panel-right") {
                violations.push(format!("{rel}:{line_no}: {}", line.trim()));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "检测到绕过 `ui_kit::side_panel_card` 的裸 `SidePanel::right(`（防撑宽/防回弹护栏）：\n{}",
        violations.join("\n")
    );
}

#[test]
fn scroll_areas_must_set_auto_shrink() {
    let root = repo_root();
    let app_src = root.join("crates/app/src");
    let mut files = Vec::new();
    collect_rs_files(&app_src, &mut files);

    let mut violations = Vec::new();
    let mut checked = 0usize;

    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read app rs file");
        let prod = production_lines(&content);
        for (idx, (line_no, line)) in prod.iter().enumerate() {
            if line.contains("ScrollArea::vertical(")
                || line.contains("ScrollArea::horizontal(")
                || line.contains("ScrollArea::both(")
            {
                checked += 1;
                let end = (idx + 14).min(prod.len());
                let has_auto_shrink = prod[idx..end]
                    .iter()
                    .any(|(_, l)| l.contains(".auto_shrink(") || l.contains("arch-allow: scroll-shrink"));
                if !has_auto_shrink {
                    violations.push(format!("{rel}:{line_no}: {}", line.trim()));
                }
            }
        }
    }

    assert!(checked >= 40, "预期扫描到全仓 40+ 处 ScrollArea，实际仅 {checked}");
    assert!(
        violations.is_empty(),
        "检测到未显式设置 `.auto_shrink(...)` 的 `ScrollArea`（全宽滚轮响应护栏）：\n{}",
        violations.join("\n")
    );
}

#[test]
fn ui_modules_must_not_call_bare_value_display() {
    let root = repo_root();
    // 面向用户的界面展示模块：禁止对可能含日期/数字格式的单元格值裸调 `Value::display()`
    let guarded_ui_prefixes = [
        "crates/app/src/app_dialogs/",
        "crates/app/src/ribbon/",
        "crates/app/src/pivot_ui.rs",
        "crates/app/src/pivot_desktop.rs",
        "crates/app/src/chart_ui.rs",
        "crates/app/src/comments_panel.rs",
        "crates/app/src/version_history.rs",
        "crates/app/src/templates.rs",
        "crates/app/src/wps_dialogs.rs",
        "crates/app/src/document_sign_ui.rs",
        "crates/app/src/audit_ui.rs",
        "crates/app/src/page_setup.rs",
        "crates/app/src/print_studio.rs",
    ];

    let app_src = root.join("crates/app/src");
    let mut files = Vec::new();
    collect_rs_files(&app_src, &mut files);

    let mut violations = Vec::new();
    let mut scanned = 0usize;

    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) {
            continue;
        }
        let guarded = guarded_ui_prefixes
            .iter()
            .any(|p| if p.ends_with('/') { rel.starts_with(p) } else { rel == *p });
        if !guarded {
            continue;
        }
        scanned += 1;
        let content = fs::read_to_string(&path).expect("read ui rs file");
        for (line_no, line) in production_lines(&content) {
            if line.contains("arch-allow: raw-value-display") {
                continue;
            }
            let stripped = line.split("//").next().unwrap_or("");
            // 仅拦截单元格 Value::display() 模式，放行 Path::display()
            let hits_value_display = stripped.contains(".value.display()")
                || stripped.contains(".value(") && stripped.contains(").display()")
                || (stripped.contains("Value::") && stripped.contains(".display()"));
            if hits_value_display {
                violations.push(format!("{rel}:{line_no}: {}", line.trim()));
            }
        }
    }

    assert!(scanned >= 10, "预期扫描到 10+ 个 UI 展示模块，实际仅 {scanned}");
    assert!(
        violations.is_empty(),
        "检测到 UI 展示模块对单元格值裸调 `Value::display()`（请改用 `Workbook::display_cell` 或 `sheetcore::style::format_cell_display`）：\n{}",
        violations.join("\n")
    );
}

#[test]
fn legacy_pivot_v1_v2_must_not_reappear() {
    let root = repo_root();
    assert!(
        !root.join("crates/core/src/pivot_parts.rs").exists(),
        "已退场的旧 1 代部件文件 `crates/core/src/pivot_parts.rs` 不得重新出现"
    );

    let banned_tokens = [
        "pivots_pending",
        "pivots_pending2",
        "pub mod pivot_parts;",
        "fn pivot_dialog(",
        "fn pivot2_dialog(",
        "fn apply_pivot2(",
        "fn generate_pivot(",
        "struct SlicerUI",
        "fn slicer_open(",
        "fn slicer_window(",
        "pub fn attach2(",
    ];

    let mut files = Vec::new();
    collect_rs_files(&root.join("crates/core/src"), &mut files);
    collect_rs_files(&root.join("crates/app/src"), &mut files);

    let mut violations = Vec::new();
    for path in files {
        let rel = rel_posix(&root, &path);
        if is_test_only_file(&rel) || rel.ends_with("/arch_guard_tests.rs") {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read rs file");
        for (line_no, line) in production_lines(&content) {
            let code = line.split("//").next().unwrap_or("");
            for tok in banned_tokens {
                if code.contains(tok) {
                    violations.push(format!("{rel}:{line_no} [{tok}]: {}", line.trim()));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "检测到已退场的旧 1 代 / 2 代透视表符号回流（透视表必须统一走 `pivot_engine + pivot_parts2 + pivot_xml + pivot_ui`）：\n{}",
        violations.join("\n")
    );
}
