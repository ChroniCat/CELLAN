//! Compile in a disposable worker before approval. Inspect only provable direct
//! calls. Dynamic arguments, branches and exception handlers keep runtime checks.
use super::{
    HostRequest, HostResponse, SandboxCancel, SandboxConfig, SandboxHost, SandboxSession, host_ops,
    io_helpers, runtime,
};
use crate::ai_runtime::sheet_ref;
use ruff_python_ast::{Expr, ExprCall, Number, Stmt, UnaryOp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::PathBuf};

#[derive(Default, Serialize, Deserialize)]
struct Report {
    imports: BTreeSet<String>,
    shadowed: BTreeSet<String>,
    sheets: BTreeSet<String>,
    files: BTreeSet<String>,
    unknown: BTreeSet<String>,
    writes: usize,
    images: usize,
}

// Only the leading required arguments are counted. Style-only writes can omit value.
fn signature(name: &str) -> Option<(&'static [&'static str], usize)> {
    Some(match name {
        "list_files" => (&["virtual_dir", "recursive", "exts", "include_dirs"], 0),
        "list_files_page" => (
            &[
                "virtual_dir",
                "recursive",
                "exts",
                "include_dirs",
                "offset",
                "limit",
            ],
            0,
        ),
        "read_text" => (&["virtual_path", "max_bytes"], 1),
        "read_table" => (&["virtual_path", "sheet", "max_rows", "max_cols", "offset", "col_offset"], 1),
        "image_info" => (&["virtual_path"], 1),
        "verify_files" => (&["paths", "kind"], 1),
        "plan_image_batches" => (&["paths", "batch_size", "max_dim_px"], 1),
        "reconcile_ledgers" => (&["left", "right", "mode", "report", "limit", "verify_all"], 2),
        "combine_tables" => (&["sources", "report", "verify_all"], 1),
        "analyze_tables" => (&["left", "right", "reconcile", "limit"], 1),
        "match_keys" => (&["keys", "candidates"], 2),
        "wb_sheets" => (&[], 0),
        "wb_read_range" => (&["sheet", "range", "values_only"], 0),
        "wb_set_cell" => (
            &[
                "row", "col", "value", "sheet", "formula", "format", "bold", "fill_hex", "font_hex",
            ],
            2,
        ),
        "wb_set_cells" => (&["edits", "sheet"], 1),
        "wb_set_row_height" => (&["row", "px", "sheet"], 2),
        "wb_set_col_width" => (&["col", "px", "sheet"], 2),
        "wb_manage_sheet" => (&["op", "name", "new_name"], 2),
        "wb_insert_image" => (
            &["row", "col", "virtual_path", "sheet", "fit", "max_dim_px"],
            3,
        ),
        "wb_insert_images" => (&["items", "sheet", "fit", "max_dim_px"], 1),
        "export_new_xlsx" => (&["rel_path", "sheets_data"], 2),
        "export_filtered_xlsx" => (
            &[
                "rel_path",
                "row_indices",
                "sheet",
                "header_rows",
                "include_images",
                "values_only",
            ],
            2,
        ),
        "export_sheet_image" => (&["rel_path", "index_or_cell", "sheet"], 2),
        _ => return None,
    })
}

fn kwonly_params(name: &str) -> &'static [&'static str] {
    match name {
        "wb_set_cell" => &[
            "style",
            "font",
            "font_family",
            "font_name",
            "size",
            "font_size",
            "italic",
            "underline",
            "double_underline",
            "accounting_underline",
            "strikethrough",
            "vert_align",
            "rotation",
            "text_rotation",
            "vertical_text",
            "fill_pattern",
            "fill_rgb",
            "font_rgb",
            "color_hex",
            "halign",
            "valign",
            "wrap",
            "wrap_text",
            "shrink_to_fit",
            "indent",
            "borders",
            "border_style",
            "border_color",
            "border_color_hex",
            "border_hex",
            "border_left",
            "border_right",
            "border_top",
            "border_bottom",
            "diagonal",
            "locked",
            "hidden",
            "rich_runs",
            "runs",
        ],
        _ => &[],
    }
}

fn bind_call<'a, T>(
    name: &str,
    params: &[&str],
    required: usize,
    args: impl IntoIterator<Item = T>,
    kwargs: impl IntoIterator<Item = (&'a str, T)>,
) -> Result<Vec<Option<T>>, String> {
    let hint = || format!("{name}({})", params.join(", "));
    let kwonly = kwonly_params(name);
    let mut values: Vec<_> = (0..params.len()).map(|_| None).collect();
    let mut seen_kwonly = vec![false; kwonly.len()];
    for (i, arg) in args.into_iter().enumerate() {
        let Some(slot) = values.get_mut(i) else {
            return Err(format!("位置参数过多，请核对 {}", hint()));
        };
        *slot = Some(arg);
    }
    for (key, arg) in kwargs {
        let key = match (name, key) {
            ("list_files" | "list_files_page", "path" | "dir") => "virtual_dir",
            ("list_files" | "list_files_page", "extensions" | "ext") => "exts",
            _ => key,
        };
        if let Some(i) = params.iter().position(|&param| param == key) {
            if values[i].replace(arg).is_some() {
                return Err(format!("{name} 重复指定了 {key}"));
            }
        } else if let Some(j) = kwonly.iter().position(|&param| param == key) {
            if std::mem::replace(&mut seen_kwonly[j], true) {
                return Err(format!("{name} 重复指定了 {key}"));
            }
        } else {
            return Err(format!("未知参数 {key}，请核对 {}", hint()));
        }
    }
    if let Some(i) = values[..required].iter().position(Option::is_none) {
        return Err(format!("缺少参数 {}，请核对 {}", params[i], hint()));
    }
    Ok(values)
}

/// The parser cannot always know the final argument list (loops, *args, **kwargs).
pub(super) fn check_workbook_call<'a>(
    name: &str,
    positional: usize,
    mut keys: impl Iterator<Item = &'a str>,
) -> Result<(), String> {
    if !name.starts_with("wb_") {
        return Ok(());
    }
    let Some((params, required)) = signature(name) else {
        return Ok(());
    };
    let first = keys.next();
    if first.is_none() && (required..=params.len()).contains(&positional) {
        return Ok(());
    }
    bind_call(
        name,
        params,
        required,
        std::iter::repeat_n((), positional),
        first.into_iter().chain(keys).map(|key| (key, ())),
    )?;
    Ok(())
}

fn text(expr: &Expr) -> Option<String> {
    if let Expr::StringLiteral(s) = expr {
        Some(s.value.to_string())
    } else {
        None
    }
}

fn integer(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::NumberLiteral(n) => match &n.value {
            Number::Int(i) => i.as_i64(),
            _ => None,
        },
        Expr::UnaryOp(u) if u.op == UnaryOp::USub => match &*u.operand {
            Expr::NumberLiteral(_) => integer(&u.operand)?.checked_neg(),
            _ => None,
        },
        _ => None,
    }
}

fn list_len(expr: &Expr) -> Option<usize> {
    let items = match expr {
        Expr::List(l) => &l.elts,
        Expr::Tuple(t) => &t.elts,
        _ => return None,
    };
    (!items.iter().any(|e| matches!(e, Expr::Starred(_)))).then_some(items.len())
}

fn coordinates(name: &str, row: Option<&Expr>, col: Option<&Expr>) -> Result<(), String> {
    if let Some(row) = row.and_then(integer)
        && !(1..=host_ops::MAX_ROW_1BASED).contains(&row)
    {
        return Err(format!(
            "{name} 行号从 1 开始，最大为 {}",
            host_ops::MAX_ROW_1BASED
        ));
    }
    if let Some(c) = col
        && let Some(col) = integer(c)
            .map(Value::from)
            .or_else(|| text(c).map(Value::from))
    {
        io_helpers::parse_col_0based(&col).map_err(|e| format!("{name} 列号或列字母无效，{e}"))?;
    }
    Ok(())
}

impl Report {
    fn batch(&mut self, name: &str, expr: &Expr, dynamic: bool) -> Result<(), String> {
        let items = match expr {
            Expr::List(l) => &l.elts,
            Expr::Tuple(t) => &t.elts,
            _ => return Ok(()),
        };
        for (i, item) in items.iter().enumerate() {
            let Expr::Dict(d) = item else { continue };
            let Some(fields) = d
                .items
                .iter()
                .map(|e| Some((text(e.key.as_ref()?)?, &e.value)))
                .collect::<Option<std::collections::BTreeMap<_, _>>>()
            else {
                continue;
            };
            let field = |key: &str| fields.get(key).copied();
            if let Some(addr) = field("cell") {
                if let Some(cell) = text(addr)
                    && io_helpers::parse_a1_checked(&cell).is_none()
                {
                    return Err(format!("{name} 第 {} 项的单元格地址无效", i + 1));
                }
            } else {
                if field("row").is_none() || field("col").is_none() {
                    return Err(format!("{name} 第 {} 项缺少 cell 或 row、col", i + 1));
                }
                coordinates(name, field("row"), field("col"))?;
            }
            if !dynamic
                && let Some(s) = field("sheet").and_then(text)
                && !s.is_empty()
            {
                self.sheets.insert(s);
            }
            if name == "wb_insert_images" {
                let path = field("virtual_path")
                    .or_else(|| field("path"))
                    .ok_or_else(|| format!("第 {} 项缺少图片路径 virtual_path", i + 1))?;
                if let Some(path) = text(path) {
                    self.files.insert(path);
                }
            }
        }
        Ok(())
    }

    // Only walk eager operands. Branches, comprehensions and delayed function
    // bodies may never run. The worker remains authoritative for those.
    fn eager(
        &mut self,
        root: &Expr,
        bound: &BTreeSet<String>,
        dynamic: &mut bool,
    ) -> Result<(), String> {
        let mut stack = vec![root];
        let mut calls = Vec::new();
        while let Some(e) = stack.pop() {
            match e {
                Expr::Call(call) => {
                    // A helper can change the sheet set, even via an alias.
                    if !matches!(&*call.func,Expr::Name(f) if signature(f.id.as_str()).is_some() && !bound.contains(f.id.as_str()))
                    {
                        *dynamic = true;
                    }
                    if matches!(&*call.func,Expr::Name(f) if f.id.as_str()=="wb_manage_sheet") {
                        *dynamic = true;
                    }
                    calls.push(call);
                    stack.push(&call.func);
                    stack.extend(call.arguments.args.iter());
                    stack.extend(call.arguments.keywords.iter().map(|kw| &kw.value));
                }
                Expr::Subscript(e) => {
                    stack.push(&e.value);
                    stack.push(&e.slice);
                }
                Expr::Attribute(e) => stack.push(&e.value),
                Expr::UnaryOp(e) => stack.push(&e.operand),
                Expr::BinOp(e) => {
                    stack.push(&e.left);
                    stack.push(&e.right);
                }
                // Either branch may change the sheet set. Keep checking the
                // eager condition and leave the selected branch to the worker.
                Expr::If(e) => {
                    stack.push(&e.test);
                    *dynamic = true;
                }
                Expr::BoolOp(e) => {
                    stack.extend(e.values.first());
                    *dynamic = true;
                }
                Expr::Tuple(e) => stack.extend(e.elts.iter()),
                Expr::List(e) => stack.extend(e.elts.iter()),
                Expr::Dict(e) => {
                    for item in &e.items {
                        stack.extend(item.key.iter());
                        stack.push(&item.value);
                    }
                }
                _ => {}
            }
        }
        for call in calls {
            self.call(call, bound, dynamic)?;
        }
        Ok(())
    }

    fn call(
        &mut self,
        call: &ExprCall,
        bound: &BTreeSet<String>,
        dynamic_sheets: &mut bool,
    ) -> Result<(), String> {
        let Expr::Name(f) = &*call.func else {
            return Ok(());
        };
        let name = f.id.as_str();
        if bound.contains(name) {
            return Ok(());
        }
        let Some((params, required)) = signature(name) else {
            if name.starts_with("wb_") || name.starts_with("export_") {
                self.unknown.insert(name.to_owned());
            }
            return Ok(());
        };
        if name == "wb_manage_sheet" {
            *dynamic_sheets = true;
        }
        let a = &call.arguments;
        if a.args.iter().any(|x| matches!(x, Expr::Starred(_)))
            || a.keywords.iter().any(|k| k.arg.is_none())
        {
            return Ok(());
        }
        let values = bind_call(
            name,
            params,
            required,
            a.args.iter(),
            a.keywords
                .iter()
                .map(|kw| (kw.arg.as_ref().unwrap().as_str(), &kw.value)),
        )?;
        let arg = |k: &str| params.iter().position(|&p| p == k).and_then(|i| values[i]);
        if matches!(name, "reconcile_ledgers" | "combine_tables") {
            if let Some(mode) = arg("mode").and_then(text)
                && !matches!(mode.as_str(), "strict" | "auto" | "one_to_many" | "many_to_one")
            {
                return Err("核销 mode 需要 strict、one_to_many、many_to_one 或 auto".into());
            }
            if let Some(n) = arg("limit").and_then(integer) && !(1..=20).contains(&n) {
                return Err("异常样本 limit 应为 1 到 20".into());
            }
            if let Some(path) = arg("report").and_then(text)
                && !path.to_ascii_lowercase().ends_with(".xlsx")
            {
                return Err("业务报告须指定新的 .xlsx 文件".into());
            }
        }
        if name == "analyze_tables" {
            if let Some(n) = arg("limit").and_then(integer)
                && !(1..=20).contains(&n)
            {
                return Err("分析异常样本 limit 应为 1 到 20".into());
            }
            for side in ["left", "right"] {
                let Some(Expr::Dict(d)) = arg(side) else {
                    continue;
                };
                // A computed key or expansion can change the descriptor. In
                // that case let the host validate the final dictionary.
                let Some(fields) = d
                    .items
                    .iter()
                    .map(|item| {
                        let k = text(item.key.as_ref()?)?;
                        let v = text(&item.value)
                            .map(Value::from)
                            .or_else(|| integer(&item.value).map(Value::from))?;
                        Some((k, v))
                    })
                    .collect::<Option<serde_json::Map<_, _>>>()
                else {
                    continue;
                };
                let source = crate::ai_agent::business::Source::parse(&Value::Object(fields))?;
                if let Some(path) = source.path {
                    self.files.insert(path);
                } else if !*dynamic_sheets && let Some(sheet) = source.sheet {
                    self.sheets.insert(sheet);
                }
            }
        }
        coordinates(name, arg("row"), arg("col"))?;
        if let Some(entries) = arg("edits").or_else(|| arg("items")) {
            self.batch(name, entries, *dynamic_sheets)?;
        }
        let mut sheet = arg("sheet").and_then(text);
        if name == "wb_read_range" {
            let mut range = arg("range").and_then(text);
            if a.args.len() == 1
                && !a.keywords
                    .iter()
                    .any(|kw| matches!(kw.arg.as_deref(), Some("sheet" | "range")))
                && sheet.as_ref().is_some_and(|s| s.contains(':'))
            {
                range = sheet.take();
            }
            if let Some(s) = range
                && !s.trim().is_empty()
                && !s.trim().eq_ignore_ascii_case("used")
            {
                let (r, c, r2, c2) =
                    host_ops::parse_a1_range(s.trim()).ok_or("请使用有效的 A1 区域，如 A1:C10")?;
                if (r2 - r + 1) as u64 * (c2 - c + 1) as u64 > host_ops::MAX_READ_RANGE_CELLS {
                    return Err(format!(
                        "读取范围过大，请分批读取，每批最多 {} 格",
                        host_ops::MAX_READ_RANGE_CELLS
                    ));
                }
            }
        }
        if !*dynamic_sheets
            && name != "read_table"
            && let Some(s) = sheet
            && !s.is_empty()
        {
            self.sheets.insert(s);
        }
        if let Some(path) = arg("virtual_path").and_then(text) {
            self.files.insert(path);
        }
        match name {
            "wb_insert_image" => self.images += 1,
            "wb_insert_images" => self.images += arg("items").and_then(list_len).unwrap_or(0),
            "wb_set_cell" => self.writes += 1,
            "wb_set_cells" => self.writes += arg("edits").and_then(list_len).unwrap_or(0),
            "list_files_page"
                if arg("limit").and_then(integer).is_some_and(|n| {
                    !(1..=io_helpers::MAX_LIST_FILES_ENTRIES as i64).contains(&n)
                }) =>
            {
                return Err(format!(
                    "分页 limit 应为 1 到 {}",
                    io_helpers::MAX_LIST_FILES_ENTRIES
                ));
            }
            _ => {}
        }
        if self.images > host_ops::MAX_IMAGES_PER_SCRIPT
            || self.writes > host_ops::MAX_TOTAL_CELL_WRITES
        {
            return Err(format!(
                "请拆分任务，每个脚本最多写入 {} 格或插入 {} 张图片",
                host_ops::MAX_TOTAL_CELL_WRITES,
                host_ops::MAX_IMAGES_PER_SCRIPT
            ));
        }
        Ok(())
    }
}

fn scan(code: &str, mut bound: BTreeSet<String>) -> Result<Report, String> {
    runtime::compile_check(code)?;
    let parsed = ruff_python_parser::parse_module(code).map_err(|e| e.to_string())?;
    let mut report = Report::default();
    let mut dynamic_sheets = false;
    for stmt in &parsed.syntax().body {
        let expr = match stmt {
            Stmt::Import(i) => {
                for alias in &i.names {
                    report.imports.insert(alias.name.to_string());
                    bound.insert(alias.asname.as_ref().unwrap_or(&alias.name).to_string());
                }
                continue;
            }
            Stmt::ImportFrom(i) => {
                if i.level == 0
                    && let Some(m) = &i.module
                {
                    report.imports.insert(m.to_string());
                }
                for alias in &i.names {
                    bound.insert(alias.asname.as_ref().unwrap_or(&alias.name).to_string());
                }
                continue;
            }
            Stmt::FunctionDef(f) => {
                bound.insert(f.name.to_string());
                continue;
            }
            Stmt::Expr(e) => &*e.value,
            Stmt::Assign(s) => &*s.value,
            Stmt::AnnAssign(s) => {
                let Some(e) = s.value.as_deref() else {
                    continue;
                };
                e
            }
            // An opaque control-flow block may create or rename sheets.
            _ => {
                dynamic_sheets = true;
                continue;
            }
        };
        report.eager(expr, &bound, &mut dynamic_sheets)?;
        if let Stmt::Assign(a) = stmt {
            for target in &a.targets {
                if let Expr::Name(n) = target {
                    bound.insert(n.id.to_string());
                }
            }
        }
    }
    report.shadowed = bound
        .into_iter()
        .filter(|name| signature(name).is_some())
        .collect();
    Ok(report)
}

pub(super) fn inspect(code: &str, shadowed: BTreeSet<String>) -> Value {
    match scan(code, shadowed) {
        Ok(report) => json!({"report":report}),
        Err(e) => json!({"error":e.chars().take(1024).collect::<String>()}),
    }
}

struct NoCalls;
impl SandboxHost for NoCalls {
    fn exported_functions(&self) -> Vec<String> {
        Vec::new()
    }
    fn handle_call(&mut self, _: HostRequest) -> HostResponse {
        HostResponse::permission_error("预检不可执行宿主操作")
    }
}

pub(crate) fn check(
    code: &str,
    sheets: &[String],
    paths: &[PathBuf],
    prior: Option<BTreeSet<String>>,
    cancel: &SandboxCancel,
) -> Result<BTreeSet<String>, String> {
    check_with_session(None, code, sheets, paths, prior, cancel)
}

/// Runs side-effect-free AST/context preflight. When an already-alive warm
/// [`SandboxSession`] is supplied, reuses it over `ParentMsg::Preflight` (which
/// never mutates the worker REPL state) instead of spawning a disposable
/// `CELLAN.exe --sandbox-worker` subprocess.
pub(crate) fn check_with_session(
    session: Option<&mut SandboxSession>,
    code: &str,
    sheets: &[String],
    paths: &[PathBuf],
    prior: Option<BTreeSet<String>>,
    cancel: &SandboxCancel,
) -> Result<BTreeSet<String>, String> {
    let warm = prior.is_some();
    if code.trim().is_empty() || code.len() > 256 * 1024 {
        return Err("请提供非空且不超过 256 KiB 的脚本".into());
    }
    let mut cfg = SandboxConfig::new(code);
    cfg.limits.wall_timeout_ms = 5000;
    let shadowed_in = prior.unwrap_or_default();
    let result = match session {
        Some(existing) if existing.is_alive() => existing
            .exec_timed(
                &cfg,
                &mut NoCalls,
                cancel,
                &mut super::HostTiming::default(),
                Some(shadowed_in),
                false,
            )
            .map_err(|e| format!("预检进程未能完成，{e}"))?
            .value,
        _ => {
            let mut spawned = SandboxSession::spawn_internal(
                vec![],
                cfg.limits.max_process_memory_bytes,
                None,
                &[],
                Some(cancel),
            )
            .map_err(|e| format!("预检进程未能完成，{e}"))?;
            spawned
                .exec_timed(
                    &cfg,
                    &mut NoCalls,
                    cancel,
                    &mut super::HostTiming::default(),
                    Some(shadowed_in),
                    false,
                )
                .map_err(|e| format!("预检进程未能完成，{e}"))?
                .value
        }
    };
    if let Some(error) = result["error"].as_str() {
        return Err(error.into());
    }
    let report: Report =
        serde_json::from_value(result["report"].clone()).map_err(|_| "无效的预检回执")?;
    for name in report.imports {
        if runtime::module_supported(&name) == Some(false) {
            return Err(format!("ModuleNotFoundError: No module named '{name}'"));
        }
    }
    if !warm && let Some(name) = report.unknown.first() {
        return Err(format!(
            "未注册宿主函数 {name}，请按工具说明使用已提供的函数"
        ));
    }
    for s in report.sheets {
        if sheet_ref::find(sheets.iter().map(|v| v.as_ref()), &s).is_none() {
            return Err(format!("工作表「{s}」不存在，请用 wb_sheets() 核对名称"));
        }
    }
    if !report.files.is_empty() {
        let mut mounts = super::ReadOnlyMounts::from_specs(&super::mount_specs_from_paths(paths))
            .map_err(|_| "附件不可用，请重新核对来源")?;
        for path in report.files {
            if cancel.is_cancelled() {
                return Err("已停止预检".into());
            }
            if !mounts.stat(&path).is_ok_and(|entry| !entry.is_dir) {
                return Err(format!(
                    "输入文件「{path}」不可用，请用 list_files_page 核对虚拟路径"
                ));
            }
        }
    }
    Ok(report.shadowed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    #[test]
    fn preflight_compiles_without_running_and_checks_literal_arguments() {
        let _env = TestEnv::new("monty-preflight");
        // If this were fed to the REPL it would either raise or block.
        check(
            "raise ValueError('never execute')\nwhile True:\n    pass",
            &[],
            &[],
            None,
            &Default::default(),
        )
        .unwrap();
        for name in super::super::DEFAULT_HOST_FUNCTIONS {
            assert!(signature(name).is_some(), "missing {name}");
        }
        for script in [
            "x = (",
            "wb_set_cell(0, 2, 'oops')",
            "wb_set_cell(1, 'XFE', 2)",
            "wb_set_cell(2, 3, 4, row=1)",
            "wb_set_cells(editz=[])",
            "wb_insert_image(1, 1)",
            "wb_read_range('A1:XFD10')",
            "wb_read_range('A1:XFD10', values_only=True)",
            "wb_read_range('A1:B5', bad_kw=True)",
            "reconcile_ledgers(a,b,mode='guess')",
            "reconcile_ledgers(a,b,limit=21)",
            "combine_tables(tables,report='wrong.csv')",
            "analyze_tables({'range':'A1:XFD10'})",
            "analyze_tables({'range':'A1:B2','key_col':'XFE'})",
            "analyze_tables({'range':'A1:B2'},limit=0)",
            "analyze_tables({'path':'/input/a.csv','range':'A1:C4'})",
            "wb_read_range(range='A0:B1')",
            "list_files_page(limit=5001)",
            "match_keys(['123'])",
            "print(wb_set_cell(0,1,1))",
            "x = wb_read_range('A1:XFD1048576')['values']",
            "wb_set_cells([{'row':0,'col':1,'value':1}])",
            "wb_insert_images([{'cell':'A0','path':'/input/p.png'}])",
        ] {
            assert!(scan(script, Default::default()).is_err(), "{script}");
        }
        for script in [
            "wb_set_cell(row=1,col='XFD',bold=True)",
            "wb_set_cell(*args, **kwargs)",
            "if True:\n    wb_manage_sheet('create','Out')\nwb_set_cell(1,1,42,sheet='Out')",
            "def make():\n    wb_manage_sheet('create','Out')\nmake()\nwb_set_cell(1,1,42,sheet='Out')",
            "False and wb_set_cell(0,1,1)",
            "[wb_manage_sheet('create','Out'), wb_set_cell(1,1,42,sheet='Out')]",
            "wb_read_range('A1:B5')",
            "wb_read_range('A1:B5', values_only=True)",
            "wb_read_range(range='used', values_only=True)",
            "list_files(dir='/files',extensions=['png'])",
            "def wb_custom():\n    pass\nwb_custom()",
            "wb_set_cell = lambda x: x\nwb_set_cell(0)",
            "try:\n    import pandas\nexcept ImportError:\n    pass",
            "# wb_set_cell(0,0,0)\n'wb_read_range(\"missing\")'",
        ] {
            let report =
                scan(script, Default::default()).unwrap_or_else(|e| panic!("{script}: {e}"));
            assert!(
                report.imports.is_empty() && report.sheets.is_empty() && report.unknown.is_empty(),
                "{script}"
            );
        }
    }

    #[test]
    fn literal_sources_and_local_sheets_are_checked_without_evaluating_python() {
        let env = TestEnv::new("monty-literals");
        let dir = env.path("input");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.csv"), "x\n1").unwrap();
        let verify = |code, warm: bool| {
            check(
                code,
                &["Sheet1".to_string()],
                std::slice::from_ref(&dir),
                warm.then(BTreeSet::new),
                &Default::default(),
            )
        };
        verify(
            "read_table('/input/a.csv', sheet='External')\nwb_read_range(sheet='sheet1')\nwb_read_range('A1:B5', values_only=True)\nwb_read_range('sheet1', 'A1:B5', True)",
            false,
        )
        .unwrap();
        verify(
            "read_table('/input/a.csv', max_rows=1, max_cols=1, offset=1, col_offset=0)",
            false,
        )
        .unwrap();
        verify(
            "wb_manage_sheet('create','New')\nwb_set_cell(1,1,1,sheet='New')",
            false,
        )
        .unwrap();
        assert!(
            verify("wb_read_range(sheet='Missing')", false)
                .unwrap_err()
                .contains("wb_sheets")
        );
        assert!(
            verify("read_text('/input/missing.csv')", false)
                .unwrap_err()
                .contains("list_files_page")
        );
        assert!(verify("wb_invalid()", false).is_err());
        verify("wb_previous_helper()", true).unwrap();
        if runtime::module_supported("pandas") == Some(false) {
            assert!(
                verify("import pandas as pd", false)
                    .unwrap_err()
                    .contains("pandas")
            );
        }
    }

    #[test]
    fn wb_set_cell_accepts_extended_style_and_rich_runs_kwargs() {
        use crate::ai_sandbox::{host_ops::WorkbookBridge, run_sandbox_in_process};
        use sheetcore::Value;

        let env = TestEnv::new("monty-preflight-rich-style");
        env.sc("SC_AUTO_SHARE", "0");
        let code = concat!(
            "wb_set_cell(",
            "1, 1, ",
            "rich_runs=[{'text': '收入', 'color_hex': '#008000', 'bold': True}, {'text': ' +12%', 'color_hex': '#FF0000'}], ",
            "italic=True, ",
            "font='微软雅黑', ",
            "size=14, ",
            "halign='center', ",
            "valign='middle', ",
            "wrap=True, ",
            "borders='all', ",
            "border_style='medium', ",
            "border_color='#1F4E78', ",
            "border_bottom={'style': 'double', 'color_hex': '#000000'}, ",
            "fill_pattern={'kind': 'lightGray', 'fg_hex': '#CCCCCC'}, ",
            "diagonal={'up': True, 'style': 'thin'}, ",
            "locked=False, ",
            "hidden=True",
            ")\n",
        );
        // 1) Static AST preflight accepts extended style + rich_runs kwargs
        let report = scan(code, Default::default()).expect("rich_runs + extended kwargs must pass scan");
        assert_eq!(report.writes, 1);
        assert!(report.unknown.is_empty());

        // 2) Unknown kwargs and excess positional args are still rejected
        assert!(scan("wb_set_cell(1, 1, 'x', unknown_kw=True)", Default::default()).is_err());
        assert!(scan("wb_set_cell(1, 1, 'x', None, None, None, True, None, None, 'extra')", Default::default()).is_err());

        // 3) Full in-process Monty execution + commit_to_app succeeds cleanly
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.app.prefs.backup_enabled = false;
        app.doc.collab.auto_share = false;
        let mut bridge = WorkbookBridge::from_workbook(&app.wb, 0, &[], None).unwrap();
        let outcome =
            run_sandbox_in_process(&SandboxConfig::new(code), &mut bridge, &SandboxCancel::new());
        assert!(outcome.is_ok(), "sandbox exec failed: {outcome:?}");
        let receipt = bridge.into_patch().commit_to_app(&mut app).unwrap();
        assert!(receipt.mutated_workbook);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("收入 +12%".into()));
        let runs = app.wb.sheet(0).rich.get(&(0, 0)).expect("rich runs stored");
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].color, Some([0x00, 0x80, 0x00]));
        assert!(runs[0].bold);
        assert_eq!(runs[1].color, Some([0xFF, 0x00, 0x00]));
        let st = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0));
        assert!(st.italic);
        assert_eq!(st.font, "微软雅黑");
        assert!((st.size - 14.0).abs() < 0.01);
        assert_eq!(st.halign, 2);
        assert_eq!(st.valign, 2);
        assert!(st.wrap);
        assert_eq!(st.border[0].style, 2);
        assert_eq!(st.border[0].color, [0x1F, 0x4E, 0x78]);
        assert_eq!(st.border[3].style, 4);
        assert_eq!(st.border[3].color, [0x00, 0x00, 0x00]);
        assert!(st.fill_pattern.is_some());
        assert!(st.diagonal.is_some());
        assert!(!st.locked);
        assert!(st.hidden);
    }
}

#[cfg(test)]
#[test] // #856
fn dynamic_cell_calls_use_the_same_sheet_argument_names_as_direct_calls() {
    use crate::ai_sandbox::{host_ops::WorkbookBridge, run_sandbox_in_process};
    use sheetcore::{Cell, Value};
    let env = crate::test_env::TestEnv::new("m2x04-kw");
    env.sc("SC_AUTO_SHARE", "0");
    for in_loop in [false, true] {
        for suffix in [",sheeet='B'", ",sheet='B'", ",'B'", ""] {
            let bad = suffix.contains("sheeet");
            let code = if in_loop {
                format!("for i in [1]:\n    wb_set_cell(i,1,42{suffix})")
            } else {
                format!("wb_set_cell(1,1,42{suffix})")
            };
            let mut a = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
            a.workspace.show_start = false;
            a.workspace.has_open_workbook = true;
            a.app.autosave = false;
            a.app.prefs.backup_enabled = false;
            a.doc.collab.auto_share = false;
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).name = "A".into();
            a.wb.sheets.push(sheetcore::Sheet::new("B"));
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0).set(
                0,
                0,
                Cell {
                    value: Value::Number(80.),
                    formula: None,
                },
            );
            let before = (a.doc_gen, a.undo.depth(), a.wb.dirty);
            let static_check = scan(&code, Default::default());
            let mut b = WorkbookBridge::from_workbook(&a.wb, 0, &[], None).unwrap();
            let outcome =
                run_sandbox_in_process(&SandboxConfig::new(&code), &mut b, &SandboxCancel::new());
            if bad {
                if !in_loop {
                    assert!(static_check.is_err());
                }
                assert!(outcome.is_err(), "the actual dispatch accepted {code}");
                assert_eq!(b.stats().cells_written, 0);
                assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), before);
                assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(80.));
                assert_eq!(a.wb.sheet(1).value(0, 0), Value::Empty);
                crate::edit_regression_tests::m204_probe_file(
                    &env,
                    &a.wb,
                    &format!("arg-{in_loop}-bad"),
                );
            } else {
                assert!(static_check.is_ok() && outcome.is_ok(), "{code}");
                assert_eq!(b.stats().cells_written, 1);
                b.into_patch().commit_to_app(&mut a).unwrap();
                let want = if suffix.is_empty() {
                    [Value::Number(42.), Value::Empty]
                } else {
                    [Value::Number(80.), Value::Number(42.)]
                };
                assert_eq!([0, 1].map(|i| a.wb.sheet(i).value(0, 0)), want);
                let form = if suffix.is_empty() {
                    "default"
                } else if suffix.contains('=') {
                    "named"
                } else {
                    "positional"
                };
                crate::edit_regression_tests::m204_probe_file(
                    &env,
                    &a.wb,
                    &format!("arg-{in_loop}-{form}"),
                );
                assert!(a.apply_undo(false));
                assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(80.));
                assert_eq!(a.wb.sheet(1).value(0, 0), Value::Empty);
            }
        }
    }
}

#[cfg(test)]
mod m5p2a_r;
