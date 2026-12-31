//! Linear spreadsheet models for the planning solver. Compile references symbolically so
//! variable products and unsupported functions cannot silently produce a false optimum.
#[path = "solver_nonlinear.rs"]
mod nonlinear;
#[cfg(test)]
mod m5p2a_b;

use super::{Cell, SheetApp, Value, Workbook};
use crate::ui_kit::{self, PickField};
use eframe::egui;
use microlp::{ComparisonOp, OptimizationDirection, Problem};
use sheetcore::formula::{self, BinOp, Node, RefExpr};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::mpsc;
type Pos = (u32, u32);
type Key = (usize, u32, u32);
type R<T> = Result<T, String>;

#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum Mode {
    #[default]
    Max,
    Min,
    Target,
}
#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum Method {
    #[default]
    Auto,
    Linear,
    Nonlinear,
    Evolutionary,
}
impl Method {
    fn title(self) -> &'static str {
        if crate::i18n::is_en() {
            match self {
                Self::Auto => "Automatic",
                Self::Linear => "Linear / Mixed-Integer",
                Self::Nonlinear => "Continuous Nonlinear (COBYLA)",
                Self::Evolutionary => "Evolutionary (Integer Supported)",
            }
        } else {
            match self {
                Self::Auto => "自动",
                Self::Linear => "线性 / 混合整数",
                Self::Nonlinear => "连续非线性（COBYLA）",
                Self::Evolutionary => "进化搜索（支持整数）",
            }
        }
    }
    fn excel_engine_code(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Nonlinear => 1,
            Self::Linear => 2,
            Self::Evolutionary => 3,
        }
    }
    fn from_excel_engine_code(code: u8) -> Self {
        match code {
            1 => Self::Nonlinear,
            2 => Self::Linear,
            3 => Self::Evolutionary,
            _ => Self::Auto,
        }
    }
}
#[derive(Clone, Default, PartialEq, Debug)]
struct Model {
    target: String,
    variables: String,
    constraints: String,
    mode: Mode,
    method: Method,
    goal: String,
    nonnegative: bool,
}
#[derive(Clone, Debug)]
struct VarReport {
    pos: Pos,
    orig: f64,
    final_val: f64,
    domain: Option<bool>,
}
#[derive(Clone, Debug)]
struct ConstraintReport {
    lhs_label: String,
    formula_text: String,
    final_lhs: f64,
    binding: bool,
    slack: f64,
}
#[derive(Clone, Default)]
struct ReportData {
    sheet_name: String,
    target_pos: Pos,
    target_orig: f64,
    mode: Mode,
    goal: Option<f64>,
    nonnegative: bool,
    vars: Vec<VarReport>,
    user_checks: Vec<(Bound, ComparisonOp, Bound)>,
    constraints: Vec<ConstraintReport>,
}
struct Answer {
    method: Method,
    values: Vec<(Pos, f64)>,
    target: f64,
    optimal: bool,
    report: ReportData,
}
#[derive(Default)]
pub(super) struct Dialog {
    model: Model,
    constraint_selection: Option<(usize, usize)>,
    message: String,
    preview: Option<Answer>,
    pending: Option<mpsc::Receiver<R<Answer>>>,
    revision: (u64, u64, u64),
    source_revisions: Vec<(u64, u64, u64)>,
    answer_report: bool,
}
impl Dialog {
    pub fn new(target: String) -> Self {
        Self {
            model: Model {
                target,
                nonnegative: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    pub fn for_sheet(wb: &Workbook, si: usize, fallback_target: String) -> Self {
        if let Some(model) = load_model_from_workbook(wb, si) {
            Self {
                model,
                ..Default::default()
            }
        } else {
            Self::new(fallback_target)
        }
    }
}

fn quote_sheet_for_ref(sheet: &str) -> String {
    let simple = !sheet.is_empty()
        && sheet
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        && !sheet.chars().next().is_some_and(|ch| ch.is_ascii_digit());
    if simple {
        sheet.to_string()
    } else {
        format!("'{}'", sheet.replace('\'', "''"))
    }
}

fn format_abs_cell(sheet_prefix: &str, (r, c): Pos) -> String {
    format!(
        "{sheet_prefix}!${}${}",
        sheetcore::model::col_label(c),
        r + 1
    )
}

fn format_abs_range(sheet_prefix: &str, text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    for piece in trimmed
        .split([',', '，', ';', '；'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some((a, b)) = piece.split_once(':') {
            if let (Ok(p1), Ok(p2)) = (address(a), address(b)) {
                parts.push(format!(
                    "{sheet_prefix}!${}${}:${}${}",
                    sheetcore::model::col_label(p1.1),
                    p1.0 + 1,
                    sheetcore::model::col_label(p2.1),
                    p2.0 + 1
                ));
                continue;
            }
        } else if let Ok(p) = address(piece) {
            parts.push(format_abs_cell(sheet_prefix, p));
            continue;
        }
        parts.push(piece.to_string());
    }
    parts.join(",")
}

fn strip_sheet_and_dollars(raw: &str) -> String {
    let s = raw.trim().trim_start_matches('=').trim();
    let mut pieces = Vec::new();
    // A solver range list is a comma-separated formula fragment; a
    // comma in a quoted sheet name does not split the corresponding area.
    let (areas, _) = crate::formula_edit::split_call_args_from_open(&format!("({s})"), 0);
    for part in areas {
        let p = part.trim();
        let after_bang = match p.rsplit_once('!') {
            Some((_, rest)) => rest,
            None => p,
        };
        pieces.push(after_bang.replace('$', "").trim().to_string());
    }
    pieces.join(",")
}

/// Encode `Model` into Excel-compatible sheet-scoped hidden `solver_*` defined names.
fn encode_model_names(sheet_name: &str, si: usize, model: &Model) -> Vec<(String, Option<usize>, String)> {
    let prefix = quote_sheet_for_ref(sheet_name);
    let mut out: Vec<(String, Option<usize>, String)> = Vec::new();
    if !model.target.trim().is_empty() {
        out.push((
            "solver_opt".into(),
            Some(si),
            format_abs_range(&prefix, &model.target),
        ));
    }
    if !model.variables.trim().is_empty() {
        out.push((
            "solver_adj".into(),
            Some(si),
            format_abs_range(&prefix, &model.variables),
        ));
    }
    let typ = match model.mode {
        Mode::Max => "1",
        Mode::Min => "2",
        Mode::Target => "3",
    };
    out.push(("solver_typ".into(), Some(si), typ.into()));
    if model.mode == Mode::Target && !model.goal.trim().is_empty() {
        out.push(("solver_val".into(), Some(si), model.goal.trim().to_string()));
    }
    out.push((
        "solver_neg".into(),
        Some(si),
        if model.nonnegative { "1" } else { "2" }.into(),
    ));
    out.push((
        "solver_eng".into(),
        Some(si),
        model.method.excel_engine_code().to_string(),
    ));

    let mut parsed_constraints: Vec<(String, u8, Option<String>)> = Vec::new();
    for line in model
        .constraints
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let Some((lhs_raw, op_str, rhs_raw)) = ["<=", ">=", "="]
            .into_iter()
            .find_map(|s| line.split_once(s).map(|(a, b)| (a.trim(), s, b.trim())))
        else {
            continue;
        };
        let lhs = format_abs_range(&prefix, lhs_raw);
        if op_str == "=" && rhs_raw.eq_ignore_ascii_case("int") {
            parsed_constraints.push((lhs, 4, None));
        } else if op_str == "=" && rhs_raw.eq_ignore_ascii_case("bin") {
            parsed_constraints.push((lhs, 5, None));
        } else {
            let rel = match op_str {
                "<=" => 1,
                "=" => 2,
                ">=" => 3,
                _ => continue,
            };
            let rhs = match rhs_raw.parse::<f64>() {
                Ok(n) if n.is_finite() => rhs_raw.to_string(),
                _ => format_abs_range(&prefix, rhs_raw),
            };
            parsed_constraints.push((lhs, rel, Some(rhs)));
        }
    }
    out.push((
        "solver_num".into(),
        Some(si),
        parsed_constraints.len().to_string(),
    ));
    for (idx, (lhs, rel, rhs)) in parsed_constraints.into_iter().enumerate() {
        let k = idx + 1;
        out.push((format!("solver_lhs{k}"), Some(si), lhs));
        out.push((format!("solver_rel{k}"), Some(si), rel.to_string()));
        if let Some(r) = rhs {
            out.push((format!("solver_rhs{k}"), Some(si), r));
        }
    }
    out
}

/// Restore a sheet's Solver `Model` from Excel-compatible hidden `solver_*` defined names.
fn load_model_from_workbook(wb: &Workbook, si: usize) -> Option<Model> {
    let mut map: HashMap<String, String> = HashMap::new();
    for (name, scope, formula) in &wb.names {
        if *scope == Some(si) && Workbook::is_solver_hidden_name(name, *scope) {
            map.insert(name.to_ascii_lowercase(), formula.trim().to_string());
        }
    }
    if map.is_empty() {
        return None;
    }
    let get = |k: &str| map.get(k).map(String::as_str);
    let target = get("solver_opt").map(strip_sheet_and_dollars).unwrap_or_default();
    let variables = get("solver_adj").map(strip_sheet_and_dollars).unwrap_or_default();
    let mode = match get("solver_typ").map(|s| s.trim().trim_start_matches('=')) {
        Some("2") => Mode::Min,
        Some("3") => Mode::Target,
        _ => Mode::Max,
    };
    let goal = get("solver_val")
        .map(|s| s.trim().trim_start_matches('=').to_string())
        .unwrap_or_default();
    let nonnegative = match get("solver_neg").map(|s| s.trim().trim_start_matches('=')) {
        Some(v) if v == "2" || v == "0" || v.eq_ignore_ascii_case("false") => false,
        _ => true,
    };
    let method = get("solver_eng")
        .and_then(|s| s.trim().trim_start_matches('=').parse::<u8>().ok())
        .map(Method::from_excel_engine_code)
        .unwrap_or(Method::Auto);
    let num = get("solver_num")
        .and_then(|s| s.trim().trim_start_matches('=').parse::<usize>().ok())
        .unwrap_or(0);
    let mut lines = Vec::new();
    for k in 1..=num {
        let Some(lhs_raw) = get(&format!("solver_lhs{k}")) else {
            continue;
        };
        let Some(rel_raw) = get(&format!("solver_rel{k}")) else {
            continue;
        };
        let lhs = strip_sheet_and_dollars(lhs_raw);
        let rel = rel_raw.trim().trim_start_matches('=');
        match rel {
            "4" => lines.push(format!("{lhs} = int")),
            "5" => lines.push(format!("{lhs} = bin")),
            "1" | "2" | "3" => {
                let op = match rel {
                    "1" => "<=",
                    "2" => "=",
                    _ => ">=",
                };
                let rhs = get(&format!("solver_rhs{k}"))
                    .map(strip_sheet_and_dollars)
                    .unwrap_or_default();
                if !rhs.is_empty() {
                    lines.push(format!("{lhs} {op} {rhs}"));
                }
            }
            _ => {}
        }
    }
    Some(Model {
        target,
        variables,
        constraints: lines.join("\n"),
        mode,
        method,
        goal,
        nonnegative,
    })
}

#[derive(Default, Clone)]
struct Affine {
    offset: f64,
    terms: BTreeMap<usize, f64>,
}
impl Affine {
    fn constant(offset: f64) -> Self {
        Self {
            offset,
            ..Default::default()
        }
    }
    fn add(mut self, rhs: &Self, weight: f64) -> Self {
        self.offset += rhs.offset * weight;
        for (&i, &v) in &rhs.terms {
            let entry = self.terms.entry(i).or_default();
            *entry += weight * v;
            if *entry == 0.0 {
                self.terms.remove(&i);
            }
        }
        self
    }
    fn scaled(self, factor: f64) -> Self {
        Self::default().add(&self, factor)
    }
    fn mul(self, rhs: Self) -> R<Self> {
        if rhs.terms.is_empty() {
            Ok(self.scaled(rhs.offset))
        } else if self.terms.is_empty() {
            Ok(rhs.scaled(self.offset))
        } else {
            Err("模型含可变单元格相乘，请使用线性目标和约束".into())
        }
    }
}
fn address(text: &str) -> R<Pos> {
    let r = formula::parse_a1(text.trim()).ok_or_else(|| format!("无效单元格 {text}"))?;
    if r.book.is_some() || r.sheet.is_some() {
        return Err("请指定当前工作表内的单元格".into());
    }
    coords(&r)
}

/// Replace an explicit selection or the operand under the caret. egui cursors
/// count characters, while the operator and line boundaries below use bytes.
fn insert_constraint_cell(text: &mut String, selection: Option<(usize, usize)>, cell: &str) -> usize {
    let Some((a, b)) = selection else {
        // A loaded model has no active operand. Keep its existing constraints.
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(cell);
        return text.chars().count();
    };
    let mut start = crate::formula_edit::byte_index_of_char(text, a.min(b));
    let mut end = crate::formula_edit::byte_index_of_char(text, a.max(b));
    if start == end {
        let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
        let line_end = text[start..].find('\n').map_or(text.len(), |i| start + i);
        let line = &text[line_start..line_end];
        let (offset, side) = ["<=", ">=", "="].into_iter()
            .find_map(|op| line.split_once(op).map(|(left, right)| {
                if start <= line_start + left.len() {
                    (line_start, left)
                } else {
                    (line_start + left.len() + op.len(), right)
                }
            }))
            .unwrap_or((line_start, line));
        let operand = side.trim();
        if !operand.is_empty() {
            start = offset + side.len() - side.trim_start().len();
            end = start + operand.len();
        } else {
            // Do not split a two-character operator even when clicked in the middle.
            start = start.clamp(offset, offset + side.len());
            end = start;
        }
    }
    text.replace_range(start..end, cell);
    text[..start + cell.len()].chars().count()
}

fn coords(r: &RefExpr) -> R<Pos> {
    if !(0..sheetcore::sync::MAX_ROWS as i64).contains(&r.row)
        || !(0..sheetcore::sync::MAX_COLS as i64).contains(&r.col)
    {
        return Err("单元格地址超出工作表范围".into());
    }
    Ok((r.row as u32, r.col as u32))
}
struct Compiler<'a> {
    wb: &'a Workbook,
    variables: HashMap<Key, usize>,
    memo: HashMap<Key, Affine>,
    visiting: HashSet<Key>,
    remaining: usize,
}
impl Compiler<'_> {
    fn key(&self, si: usize, r: &RefExpr) -> R<Key> {
        if r.book.is_some() || r.sheet2.is_some() {
            return Err("线性模型暂不支持外部或三维引用".into());
        }
        let s = match &r.sheet {
            None => si,
            Some(n) => self
                .wb
                .sheets
                .iter()
                .position(|s| s.name.eq_ignore_ascii_case(n))
                .ok_or_else(|| format!("未找到工作表 {n}"))?,
        };
        let (row, col) = coords(r)?;
        Ok((s, row, col))
    }
    fn cell(&mut self, key: Key) -> R<Affine> {
        if let Some(&i) = self.variables.get(&key) {
            return Ok(Affine {
                offset: 0.,
                terms: BTreeMap::from([(i, 1.)]),
            });
        }
        if let Some(v) = self.memo.get(&key) {
            return Ok(v.clone());
        }
        if self.visiting.len() >= 100 || !self.visiting.insert(key) {
            return Err("模型公式存在循环或引用链过深".into());
        }
        let (si, r, c) = key;
        let cell = self
            .wb
            .sheet(si)
            .get(r, c)
            .map(|v| v.into_owned())
            .unwrap_or_default();
        let value = if let Some(f) = cell.formula {
            let body = f.trim_start_matches('=');
            let expanded =
                sheetcore::table::expand_structured_at(self.wb, si, Some(r), Some(c), body);
            let n = formula::parse(expanded.as_deref().unwrap_or(body))
                .map_err(|_| format!("无法解析公式 {f}"))?;
            self.scalar(si, &n)?
        } else {
            match cell.value {
                Value::Empty => Affine::default(),
                Value::Number(x) => Affine::constant(x),
                _ => {
                    return Err(format!(
                        "{} 必须引用数值",
                        sheetcore::model::cell_name(r, c)
                    ));
                }
            }
        };
        self.visiting.remove(&key);
        self.memo.insert(key, value.clone());
        Ok(value)
    }
    fn array(&mut self, si: usize, n: &Node) -> R<(u32, u32, Vec<Affine>)> {
        if let Node::Range(a, b) = n {
            let (s, r, c) = self.key(si, a)?;
            let (end, rr, cc) = self.key(s, b)?;
            if end != s {
                return Err("求和区域不能跨工作表".into());
            }
            let h = r.abs_diff(rr) + 1;
            let w = c.abs_diff(cc) + 1;
            let size = u64::from(h) * u64::from(w);
            if size > self.remaining as u64 {
                return Err("模型引用区域过大".into());
            }
            self.remaining -= size as usize;
            let mut out = Vec::with_capacity(size as usize);
            for row in r.min(rr)..=r.max(rr) {
                for col in c.min(cc)..=c.max(cc) {
                    out.push(self.cell((s, row, col))?)
                }
            }
            Ok((h, w, out))
        } else {
            Ok((1, 1, vec![self.scalar(si, n)?]))
        }
    }
    fn scalar(&mut self, si: usize, n: &Node) -> R<Affine> {
        match n {
            Node::Number(x) => Ok(Affine::constant(*x)),
            Node::Ref(r) => self.cell(self.key(si, r)?),
            Node::Unary(negative, v) => {
                Ok(self.scalar(si, v)?.scaled(if *negative { -1. } else { 1. }))
            }
            Node::Percent(v) => Ok(self.scalar(si, v)?.scaled(0.01)),
            Node::Binary(op, a, b) => {
                let a = self.scalar(si, a)?;
                let b = self.scalar(si, b)?;
                match op {
                    BinOp::Add | BinOp::FinalAdd => Ok(a.add(&b, 1.)),
                    BinOp::Sub | BinOp::FinalSub => Ok(a.add(&b, -1.)),
                    BinOp::Mul => a.mul(b),
                    BinOp::Div if b.terms.is_empty() && b.offset != 0. => {
                        Ok(a.scaled(1. / b.offset))
                    }
                    _ => Err("模型含非线性或非数值运算".into()),
                }
            }
            Node::Func(name, args) if name.as_str().eq_ignore_ascii_case("SUM") => {
                let mut total = Affine::default();
                for arg in args {
                    for v in self.array(si, arg)?.2 {
                        total = total.add(&v, 1.)
                    }
                }
                Ok(total)
            }
            Node::Func(name, args)
                if name.as_str().eq_ignore_ascii_case("SUMPRODUCT") && !args.is_empty() =>
            {
                let (h, w, mut vals) = self.array(si, &args[0])?;
                for arg in &args[1..] {
                    let (hh, ww, others) = self.array(si, arg)?;
                    if (h, w) != (hh, ww) {
                        return Err("SUMPRODUCT 数组形状不一致".into());
                    }
                    for (v, other) in vals.iter_mut().zip(others) {
                        *v = std::mem::take(v).mul(other)?
                    }
                }
                Ok(vals
                    .into_iter()
                    .fold(Affine::default(), |s, v| s.add(&v, 1.)))
            }
            _ => Err("线性规划支持数值引用、加减、常数乘除、SUM 和 SUMPRODUCT".into()),
        }
    }
}
#[derive(Clone, Copy)]
enum Bound {
    Cell(Pos),
    Number(f64),
}
impl Bound {
    fn parse(s: &str) -> R<Self> {
        match s.trim().parse::<f64>() {
            Ok(n) if n.is_finite() => Ok(Self::Number(n)),
            _ => address(s).map(Self::Cell),
        }
    }
    fn lin(self, c: &mut Compiler, si: usize) -> R<Affine> {
        match self {
            Self::Cell((r, col)) => c.cell((si, r, col)),
            Self::Number(n) => Ok(Affine::constant(n)),
        }
    }
    fn value(self, wb: &Workbook, si: usize) -> R<f64> {
        match self {
            Self::Number(n) => Ok(n),
            Self::Cell((r, c)) => match wb
                .sheet(si)
                .get(r, c)
                .map(|v| v.value.clone())
                .unwrap_or_default()
            {
                Value::Number(n) if n.is_finite() => Ok(n),
                Value::Empty => Ok(0.),
                _ => Err("求解后目标或约束未得到有限数值".into()),
            },
        }
    }
}
fn writable_variable(sheet: &sheetcore::Sheet, (r, c): Pos) -> bool {
    let key = sheetcore::model::CellRef::new(r, c);
    !sheet.spilled.contains(&key)
        && !sheet.spill_shapes.iter().any(|(a, &(height, width))| {
            r >= a.row && c >= a.col && r - a.row < height && c - a.col < width
        })
        && !sheet
            .arrays
            .iter()
            .any(|(_, (r1, c1, r2, c2))| (*r1..=*r2).contains(&r) && (*c1..=*c2).contains(&c))
        && sheet
            .merge_at(r, c)
            .is_none_or(|(r1, c1, _, _)| (r1, c1) == (r, c))
        && sheet.get(r, c).is_none_or(|cell| {
            cell.formula.is_none() && matches!(cell.value, Value::Number(_) | Value::Empty)
        })
}
fn sheet_revisions(wb: &Workbook) -> Vec<(u64, u64, u64)> {
    wb.sheets
        .iter()
        .map(|s| (s.identity, s.cell_revision(), s.coordinate_revision()))
        .collect()
}

fn bound_label(b: Bound) -> String {
    match b {
        Bound::Cell((r, c)) => sheetcore::model::cell_name(r, c),
        Bound::Number(n) => format!("{n}"),
    }
}

fn cmp_op_str(op: ComparisonOp) -> &'static str {
    match op {
        ComparisonOp::Le => "<=",
        ComparisonOp::Ge => ">=",
        ComparisonOp::Eq => "=",
    }
}

fn eval_initial_cell_num(wb: &Workbook, si: usize, (r, c): Pos) -> f64 {
    match wb.sheet(si).value(r, c) {
        Value::Number(n) if n.is_finite() => n,
        _ => {
            if wb
                .sheet(si)
                .get(r, c)
                .is_some_and(|cell| cell.formula.is_some())
            {
                let mut calc = formula::Calc::new(wb);
                match calc.cell_value(si, r, c) {
                    formula::FValue::Number(n) if n.is_finite() => n,
                    _ => 0.0,
                }
            } else {
                0.0
            }
        }
    }
}

fn solve(mut wb: Workbook, si: usize, m: Model) -> R<Answer> {
    let target_pos = address(&m.target)?;
    let target = Bound::Cell(target_pos);
    let mut positions = Vec::new();
    let mut unique = HashSet::new();
    for piece in m
        .variables
        .split([',', '，', ';', '；'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (a, b) = piece.split_once(':').unwrap_or((piece, piece));
        let ((r1, c1), (r2, c2)) = (address(a)?, address(b)?);
        for r in r1.min(r2)..=r1.max(r2) {
            for c in c1.min(c2)..=c1.max(c2) {
                if !unique.insert((r, c)) {
                    continue;
                }
                if positions.len() >= 1024 {
                    return Err("单次求解支持最多 1024 个可变单元格".into());
                }
                if !writable_variable(wb.sheet(si), (r, c)) {
                    return Err(
                        "可变单元格须为独立可写的数值或空白，不能使用数组区域或合并从属格".into(),
                    );
                }
                positions.push((r, c))
            }
        }
    }
    if positions.is_empty() {
        return Err("请选择可变单元格".into());
    }
    let mut domains = HashMap::new();
    let mut checks = Vec::new();
    let mut user_checks = Vec::new();
    let mut parsed_goal = None;
    if m.mode == Mode::Target {
        let goal = m
            .goal
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .ok_or("请输入有限的目标值")?;
        parsed_goal = Some(goal);
        checks.push((target, ComparisonOp::Eq, Bound::Number(goal)))
    }
    for line in m
        .constraints
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (a, op, b) = [
            ("<=", ComparisonOp::Le),
            (">=", ComparisonOp::Ge),
            ("=", ComparisonOp::Eq),
        ]
        .into_iter()
        .find_map(|(s, op)| line.split_once(s).map(|(a, b)| (a, op, b)))
        .ok_or_else(|| format!("无效约束 {line}"))?;
        if b.trim().eq_ignore_ascii_case("int") || b.trim().eq_ignore_ascii_case("bin") {
            if !matches!(op, ComparisonOp::Eq) {
                return Err("整数、二元约束使用等号".into());
            }
            let position = address(a)?;
            if !unique.contains(&position) {
                return Err(format!("{a} 未列入可变单元格"));
            }
            let binary = b.trim().eq_ignore_ascii_case("bin");
            if domains
                .insert(position, binary)
                .is_some_and(|prior| prior != binary)
            {
                return Err(format!("{a} 的变量类型重复指定"));
            }
        } else {
            let check = (Bound::parse(a)?, op, Bound::parse(b)?);
            checks.push(check);
            user_checks.push(check);
        }
    }
    let orig_target = eval_initial_cell_num(&wb, si, target_pos);
    let orig_vars: Vec<(Pos, f64, Option<bool>)> = positions
        .iter()
        .map(|&pos| (pos, eval_initial_cell_num(&wb, si, pos), domains.get(&pos).copied()))
        .collect();
    let sheet_name = wb.sheet(si).name.clone();
    let report_seed = ReportData {
        sheet_name,
        target_pos,
        target_orig: orig_target,
        mode: m.mode,
        goal: parsed_goal,
        nonnegative: m.nonnegative,
        vars: orig_vars
            .into_iter()
            .map(|(pos, orig, domain)| VarReport {
                pos,
                orig,
                final_val: orig,
                domain,
            })
            .collect(),
        user_checks,
        constraints: Vec::new(),
    };
    let mut compiler = Compiler {
        wb: &wb,
        variables: positions
            .iter()
            .enumerate()
            .map(|(i, &(r, c))| ((si, r, c), i))
            .collect(),
        memo: HashMap::new(),
        visiting: HashSet::new(),
        remaining: 200_000,
    };
    let objective = target.lin(&mut compiler, si);
    let constraints: R<Vec<_>> = checks
        .iter()
        .map(|&(a, op, b)| {
            Ok((
                a.lin(&mut compiler, si)?
                    .add(&b.lin(&mut compiler, si)?, -1.),
                op,
            ))
        })
        .collect();
    let use_nonlinear = match m.method {
        Method::Auto => objective.is_err() || constraints.is_err(),
        Method::Linear => false,
        Method::Nonlinear | Method::Evolutionary => true,
    };
    if use_nonlinear {
        let result = nonlinear::optimize(&mut wb, si, &m, target, &positions, &checks, &domains)?;
        return verify(wb, si, &checks, target, Answer { report: report_seed, ..result });
    }
    let obj = objective?;
    let mut p = Problem::new(if m.mode == Mode::Max {
        OptimizationDirection::Maximize
    } else {
        OptimizationDirection::Minimize
    });
    p.set_time_limit(std::time::Duration::from_secs(20));
    if !obj.offset.is_finite() || obj.terms.values().any(|n| !n.is_finite()) {
        return Err("目标公式的系数超出数值范围".into());
    }
    let vars: Vec<_> = positions
        .iter()
        .enumerate()
        .map(|(i, pos)| {
            let weight = if m.mode == Mode::Target {
                0.
            } else {
                obj.terms.get(&i).copied().unwrap_or(0.)
            };
            match domains.get(pos) {
                Some(true) => p.add_binary_var(weight),
                Some(false) => {
                    p.add_integer_var(weight, (if m.nonnegative { 0 } else { i32::MIN }, i32::MAX))
                }
                None => p.add_var(
                    weight,
                    (
                        if m.nonnegative { 0. } else { f64::NEG_INFINITY },
                        f64::INFINITY,
                    ),
                ),
            }
        })
        .collect();
    for (v, op) in constraints? {
        if !v.offset.is_finite() || v.terms.values().any(|n| !n.is_finite()) {
            return Err("约束公式的系数超出数值范围".into());
        }
        p.add_constraint(
            v.terms.iter().map(|(&i, &weight)| (vars[i], weight)),
            op,
            -v.offset,
        );
    }
    let result = p
        .solve()
        .map_err(|e| format!("求解失败：{e}"))?
        .into_solution()
        .map_err(|_| "求解已超时")?;
    let optimal = matches!(result.status(), microlp::SolutionStatus::Optimal);
    let values: Vec<_> = positions
        .into_iter()
        .zip(vars.iter())
        .map(|(pos, &var)| {
            let v = result.var_value(var);
            (
                pos,
                if domains.contains_key(&pos) {
                    v.round()
                } else {
                    v
                },
            )
        })
        .collect();
    let expected = obj
        .terms
        .iter()
        .fold(obj.offset, |n, (&i, &k)| n + k * values[i].1);
    verify(
        wb,
        si,
        &checks,
        target,
        Answer {
            method: Method::Linear,
            values,
            target: expected,
            optimal,
            report: report_seed,
        },
    )
}

impl Answer {
    fn check_domains(&self) -> R<()> {
        if self.values.len() != self.report.vars.len() {
            return Err("可变单元格已改变，请重新求解".into());
        }
        for (&(pos, v), var) in self.values.iter().zip(&self.report.vars) {
            if pos != var.pos || !v.is_finite() {
                return Err("可变单元格或求解结果无效，请重新求解".into());
            }
            let allowed = match var.domain {
                Some(true) => v == 0.0 || v == 1.0,
                Some(false) => v.fract() == 0.0 && (i32::MIN as f64..=i32::MAX as f64).contains(&v),
                None => true,
            };
            if !allowed {
                return Err(format!("{} 的求解结果超出整数或二元约束，请检查取值范围",
                    sheetcore::model::cell_name(pos.0, pos.1)));
            }
        }
        Ok(())
    }
}

fn verify(
    mut wb: Workbook,
    si: usize,
    checks: &[(Bound, ComparisonOp, Bound)],
    target: Bound,
    answer: Answer,
) -> R<Answer> {
    answer.check_domains()?;
    let Answer {
        method,
        values,
        target: expected,
        optimal,
        mut report,
    } = answer;
    for &((r, c), n) in &values {
        wb.sheet_mut(si).set(
            r,
            c,
            Cell {
                value: Value::Number(n),
                formula: None,
            },
        )
    }
    formula::recalc_all_force(&mut wb);
    for &((r, c), v) in &values {
        if !v.is_finite()
            || SheetApp::check_dv_for_cell_in(
                &wb,
                si,
                r,
                c,
                &v.to_string(),
                false,
                Some(Value::Number(v)),
                &mut None,
            )
            .is_err()
        {
            return Err(format!(
                "{} 的结果不符合单元格验证规则",
                sheetcore::model::cell_name(r, c)
            ));
        }
    }
    for &(lhs, op, rhs) in checks {
        let (a, b) = (lhs.value(&wb, si)?, rhs.value(&wb, si)?);
        let eps = 1e-7 + 1e-10 * a.abs().max(b.abs());
        if !match op {
            ComparisonOp::Le => a <= b + eps,
            ComparisonOp::Ge => a >= b - eps,
            ComparisonOp::Eq => (a - b).abs() <= eps,
        } {
            return Err("工作簿重算结果未通过约束校验".into());
        }
    }
    let actual = target.value(&wb, si)?;
    if (actual - expected).abs() > 1e-7 + 1e-10 * actual.abs() {
        return Err("工作簿重算的目标值与模型不一致".into());
    }
    for (vr, &(_, v)) in report.vars.iter_mut().zip(&values) {
        vr.final_val = v;
    }
    report.constraints.clear();
    let user_checks = report.user_checks.clone();
    for (lhs, op, rhs) in user_checks {
        let (a, b) = (lhs.value(&wb, si)?, rhs.value(&wb, si)?);
        let tol = 1e-6_f64.max(16.0 * f64::EPSILON * a.abs().max(b.abs()));
        let slack = match op {
            ComparisonOp::Le => (b - a).max(0.0),
            ComparisonOp::Ge => (a - b).max(0.0),
            ComparisonOp::Eq => (a - b).abs(),
        };
        let binding = slack <= tol;
        let lhs_label = bound_label(lhs);
        let rhs_label = bound_label(rhs);
        report.constraints.push(ConstraintReport {
            lhs_label: lhs_label.clone(),
            formula_text: format!("{lhs_label} {} {rhs_label}", cmp_op_str(op)),
            final_lhs: a,
            binding,
            slack,
        });
    }
    Ok(Answer {
        method,
        values,
        target: actual,
        optimal,
        report,
    })
}
impl SheetApp {
    fn save_solver_model(&mut self, sheet_idx: usize, model: &Model) {
        if sheet_idx >= self.wb.sheets.len() {
            return;
        }
        let sheet_name = self.wb.sheet(sheet_idx).name.clone();
        let encoded = encode_model_names(&sheet_name, sheet_idx, model);
        let mut next_names: Vec<(String, Option<usize>, String)> = self
            .wb
            .names
            .iter()
            .filter(|(n, scope, _)| {
                !(*scope == Some(sheet_idx) && Workbook::is_solver_hidden_name(n, *scope))
            })
            .cloned()
            .collect();
        next_names.extend(encoded);
        if next_names == self.wb.names {
            return;
        }
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let _ = self.submit_defined_name_intent(
            sheetcore::tx::DefinedNameIntent::ReplaceAll { names: next_names },
            "保存规划求解模型",
            focus,
        );
    }

    fn create_solver_answer_report(&mut self, answer: &Answer) -> R<String> {
        if !self.can_change_sheets() {
            return Err(self.status.clone());
        }
        let mut n = 1usize;
        let name = loop {
            let candidate = format!("答案报告 {n}");
            if !self
                .wb
                .sheets
                .iter()
                .any(|s| s.name.eq_ignore_ascii_case(&candidate))
            {
                break candidate;
            }
            n += 1;
        };
        let rpt = &answer.report;
        let mode_label = match rpt.mode {
            Mode::Max => "最大值".to_string(),
            Mode::Min => "最小值".to_string(),
            Mode::Target => match rpt.goal {
                Some(g) => format!("指定值 ({g})"),
                None => "指定值".to_string(),
            },
        };
        let spec = sheetcore::solver_report::SolverAnswerReport {
            source_sheet: rpt.sheet_name.clone(),
            method_title: answer.method.title().to_string(),
            optimal: answer.optimal,
            target_row: rpt.target_pos.0,
            target_col: rpt.target_pos.1,
            mode_label,
            target_orig: rpt.target_orig,
            target_final: answer.target,
            nonnegative: rpt.nonnegative,
            vars: rpt
                .vars
                .iter()
                .map(|v| sheetcore::solver_report::SolverVarRow {
                    row: v.pos.0,
                    col: v.pos.1,
                    orig: v.orig,
                    final_val: v.final_val,
                    kind_label: match v.domain {
                        Some(true) => "二进制 (0/1)",
                        Some(false) => "整数",
                        None if rpt.nonnegative => "连续（非负）",
                        None => "连续",
                    },
                })
                .collect(),
            constraints: rpt
                .constraints
                .iter()
                .map(|c| sheetcore::solver_report::SolverConstraintRow {
                    lhs_label: c.lhs_label.clone(),
                    final_lhs: c.final_lhs,
                    formula_text: c.formula_text.clone(),
                    binding: c.binding,
                    slack: c.slack,
                })
                .collect(),
        };
        let sh = sheetcore::solver_report::build_answer_report_sheet(
            &mut self.wb.styles,
            name.clone(),
            &spec,
        );
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let intent = sheetcore::tx::TxIntent::from_sheet_tab(
            sheetcore::tx::SheetTabIntent::Append { sheet: Box::new(sh) },
        );
        self.execute_local_tx(intent, Some("生成规划求解答案报告".into()), focus)
            .map_err(|_| "无法创建答案报告工作表".to_string())?;
        Ok(name)
    }

    fn apply_solver_answer(
        &mut self,
        result: &Answer,
        revision: (u64, u64, u64),
        source_revisions: &[(u64, u64, u64)],
    ) -> R<()> {
        result.check_domains()?;
        if !self.finish_pending_edit() {
            return Err("请先完成当前单元格编辑".into());
        }
        let sheet = self.sheet_idx;
        let keys: Vec<_> = result.values.iter().map(|item| item.0).collect();
        if revision != (self.doc_uid, self.doc_gen, self.wb.sheet(sheet).identity)
            || source_revisions != sheet_revisions(&self.wb)
            || keys
                .iter()
                .any(|&p| !writable_variable(self.wb.sheet(sheet), p))
        {
            return Err("工作簿或可变单元格已改变，请重新求解".into());
        }
        if !self.write_preflight(&keys, "写入规划求解结果") {
            return Err(self.status.clone());
        }
        let txn = self.txn_begin(&keys);
        for &((r, c), v) in &result.values {
            self.wb.sheet_mut(sheet).set(
                r,
                c,
                Cell {
                    value: Value::Number(v),
                    formula: None,
                },
            );
        }
        let _delegated_scope = crate::collab_session::scoped_delegated_post_commit_sync();
        self.txn_end("规划求解", txn);
        self.recalc_and_broadcast(&keys.iter().map(|&(r, c)| (sheet, r, c)).collect::<Vec<_>>());
        Ok(())
    }
    pub(super) fn solver_window(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.dialogs.what_if.solver.take() else {
            return;
        };
        let rev = (
            self.doc_uid,
            self.doc_gen,
            self.wb.sheet(self.sheet_idx).identity,
        );
        if d.revision != rev {
            d.preview = None;
            d.pending = None;
            d.revision = rev;
        }
        if let Some(rx) = &d.pending {
            match rx.try_recv() {
                Ok(Ok(sol)) => {
                    d.preview = Some(sol);
                    d.pending = None;
                }
                Ok(Err(e)) => {
                    d.message = e;
                    d.pending = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    d.pending = None;
                    d.message = "求解任务已中断".into();
                }
                _ => ctx.request_repaint_after(std::time::Duration::from_millis(80)),
            }
        }
        let en = crate::i18n::is_en();
        let mut open = true;
        let mut want_solve = false;
        let mut want_apply = false;
        let pal = crate::theme::palette();
        crate::ui_kit::window(ctx, if en { "Solver" } else { "规划求解" }, if en { 480.0_f32 } else { 460.0_f32 })
            .min_width(420.0)
            .block_background(false)
            .resizable(true)
            .scrollable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                crate::ui_kit::body_above_footer(ui, |ui| {
                    let before = d.model.clone();
                    ui.add_enabled_ui(d.pending.is_none(), |ui| {
                        crate::ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            crate::ui_kit::dialog_section_title(
                                ui,
                                if en { "Objective & Method" } else { "目标与求解方法" },
                            );
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(if en { "Solving Method" } else { "求解方法" })
                                        .size(crate::ui_kit::T_SMALL)
                                        .color(pal.text_weak),
                                );
                                let _ = crate::ui_kit::combo_box(
                                    ui,
                                    "solver_method",
                                    &mut d.model.method,
                                    &[
                                        (Method::Auto, Method::Auto.title()),
                                        (Method::Linear, Method::Linear.title()),
                                        (Method::Nonlinear, Method::Nonlinear.title()),
                                        (Method::Evolutionary, Method::Evolutionary.title()),
                                    ],
                                    if en { 248.0_f32 } else { 220.0_f32 },
                                );
                            });
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(if en { "Set Objective" } else { "目标单元格" })
                                    .size(crate::ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            );
                            let target_resp = ui_kit::pick_input(
                                ui, &mut d.model.target, ui.available_width(), "C1", PickField::SolverTarget,
                            );
                            crate::ui_kit::autofocus(ui, &target_resp);
                            ui.add_space(4.0);
                            let mode_items = [
                                (Mode::Max, if en { "Max" } else { "最大值" }),
                                (Mode::Min, if en { "Min" } else { "最小值" }),
                                (Mode::Target, if en { "Value Of" } else { "指定值" }),
                            ];
                            if let Some(m) =
                                crate::ui_kit::dialog_segmented_pills(ui, Some(d.model.mode), &mode_items)
                            {
                                d.model.mode = m;
                            }
                            if d.model.mode == Mode::Target {
                                ui.add_space(4.0);
                                let _ = crate::ui_kit::singleline_input(
                                    ui,
                                    &mut d.model.goal,
                                    ui.available_width(),
                                    if en { "Enter target value" } else { "输入目标数值" },
                                );
                            }
                        });

                        crate::ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            crate::ui_kit::dialog_section_title(
                                ui,
                                if en { "Variables & Constraints" } else { "可变单元格与约束" },
                            );
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(if en {
                                    "By Changing Variable Cells (e.g. A1:B2,D4)"
                                } else {
                                    "可变单元格（如 A1:B2,D4）"
                                })
                                .size(crate::ui_kit::T_SMALL)
                                .color(pal.text_weak),
                            );
                            ui_kit::pick_input(
                                ui, &mut d.model.variables, ui.available_width(), "A1:B2,D4", PickField::SolverVariables,
                            );
                            ui.add_space(4.0);
                            let edit_id = ui.make_persistent_id(("solver_constraint", d.revision.0, d.revision.2));
                            let returning = ui_kit::pick_returning(ctx, PickField::SolverConstraint);
                            let picked = ui.horizontal(|ui| {
                                let label_w = (ui.available_width() - 44.0 - ui.spacing().item_spacing.x).max(1.0);
                                let hint = crate::i18n::pick(
                                    "每行一个约束，如 B5 <= 100、C4 = D4、A1 = int（32 位整数）或 A2 = bin（0/1）。将光标放在要拾取的一侧。",
                                    "One constraint per line, e.g. B5 <= 100, C4 = D4, A1 = int (32-bit integer), or A2 = bin (0/1). Place the cursor on the side to pick.",
                                );
                                ui.add_sized(
                                    [label_w, 24.0],
                                    egui::Label::new(egui::RichText::new(hint).size(ui_kit::T_SMALL).color(pal.text_weak)).wrap(),
                                );
                                ui_kit::pick_button(ui, PickField::SolverConstraint)
                            }).inner;
                            if let Some(cell) = picked {
                                let caret = insert_constraint_cell(
                                    &mut d.model.constraints, d.constraint_selection, &cell,
                                );
                                d.constraint_selection = Some((caret, caret));
                            }
                            if returning {
                                if let Some(range) = d.constraint_selection {
                                    crate::sync_text_edit_cursor(ctx, edit_id, range);
                                }
                                ui.memory_mut(|m| m.request_focus(edit_id));
                            }
                            ui.scope(|ui| {
                                let base_widgets = ui.visuals().widgets.clone();
                                crate::ui_kit::style_list_scrollbar(ui);
                                egui::ScrollArea::vertical()
                                    .id_salt("solver_constraints_scroll")
                                    .max_height(120.0)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        ui.visuals_mut().widgets = base_widgets;
                                        let out = ui_kit::multiline_edit_with_id_output(
                                            ui,
                                            edit_id,
                                            &mut d.model.constraints,
                                            |te| te.desired_rows(4).desired_width(f32::INFINITY),
                                        );
                                        if let Some(range) = out.cursor_range {
                                            let r = range.as_ccursor_range();
                                            d.constraint_selection = Some((r.secondary.index, r.primary.index));
                                        }
                                    });
                            });
                            ui.add_space(4.0);
                            ui.checkbox(
                                &mut d.model.nonnegative,
                                if en {
                                    "Make Unconstrained Variables Non-Negative"
                                } else {
                                    "可变单元格非负"
                                },
                            );
                            ui.checkbox(
                                &mut d.answer_report,
                                if en { "Create Answer Report" } else { "生成答案报告" },
                            );
                        });
                    });
                    if before != d.model {
                        d.preview = None;
                        d.message.clear();
                    }
                    if d.pending.is_some() {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                egui::RichText::new(if en { "Solving..." } else { "正在求解…" })
                                    .color(pal.text_weak),
                            );
                        });
                    }
                    if let Some(sol) = &d.preview {
                        egui::Frame::NONE
                            .fill(pal.accent_tint)
                            .stroke(egui::Stroke::new(1.0_f32, pal.accent_border()))
                            .corner_radius(6.0)
                            .inner_margin(egui::Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    egui::RichText::new(if en {
                                        format!(
                                            "{} · {} objective {}, {} variable(s)",
                                            sol.method.title(),
                                            if sol.optimal { "Optimal" } else { "Feasible" },
                                            sol.target,
                                            sol.values.len()
                                        )
                                    } else {
                                        format!(
                                            "{} · {}目标值 {}，{} 个可变单元格",
                                            sol.method.title(),
                                            if sol.optimal { "最优" } else { "可行" },
                                            sol.target,
                                            sol.values.len()
                                        )
                                    })
                                    .color(pal.text),
                                );
                            });
                    }
                    if !d.message.is_empty() {
                        let msg_col = if d.message.starts_with("已采用结果")
                            || d.message.starts_with("Solution applied")
                        {
                            pal.accent
                        } else {
                            pal.err_fg
                        };
                        ui.label(egui::RichText::new(&d.message).color(msg_col));
                    }
                });
                let has_preview = d.preview.is_some();
                let idle = d.pending.is_none();
                crate::ui_kit::footer(ui, |ui| {
                    if crate::ui_kit::secondary_button(ui, if en { "Close" } else { "关闭" })
                        .clicked()
                    {
                        open = false;
                    }
                    if has_preview {
                        ui.add_enabled_ui(idle, |ui| {
                            if crate::ui_kit::secondary_button(
                                ui,
                                if en { "Re-solve" } else { "重新求解" },
                            )
                            .clicked()
                            {
                                want_solve = true;
                            }
                        });
                        if crate::ui_kit::primary_button(
                            ui,
                            if en { "Apply Solution" } else { "采用结果" },
                        )
                        .clicked()
                        {
                            want_apply = true;
                        }
                    } else {
                        ui.add_enabled_ui(idle, |ui| {
                            if crate::ui_kit::primary_button(ui, if en { "Solve" } else { "求解" })
                                .clicked()
                            {
                                want_solve = true;
                            }
                        });
                    }
                });
            });
        if want_apply {
            if let Some(sol) = d.preview.take() {
                match self.apply_solver_answer(&sol, d.revision, &d.source_revisions) {
                    Ok(()) => {
                        self.save_solver_model(self.sheet_idx, &d.model);
                        if d.answer_report {
                            match self.create_solver_answer_report(&sol) {
                                Ok(report_name) => {
                                    d.message = if en {
                                        format!("Solution applied and \"{report_name}\" created")
                                    } else {
                                        format!("已采用结果，并生成「{report_name}」")
                                    };
                                }
                                Err(err) => {
                                    d.message = if en {
                                        format!("Solution applied (Answer Report failed: {err})")
                                    } else {
                                        format!("已采用结果（答案报告未生成：{err}）")
                                    };
                                }
                            }
                        } else {
                            d.message = if en {
                                "Solution applied"
                            } else {
                                "已采用结果"
                            }
                            .into();
                        }
                    }
                    Err(reason) => {
                        d.message = reason;
                    }
                }
            }
        } else if want_solve {
            if !self.finish_pending_edit() {
                d.message = if en {
                    "Finish editing the current cell first"
                } else {
                    "请先完成当前单元格编辑"
                }
                .into();
            } else {
                d.revision = (self.doc_uid, self.doc_gen, self.wb.sheet(self.sheet_idx).identity);
                d.source_revisions = sheet_revisions(&self.wb);
                let wb = self.wb.clone_for_calc();
                let si = self.sheet_idx;
                let m = d.model.clone();
                let (tx, rx) = mpsc::channel();
                let repaint = ctx.clone();
                crate::bg_gate::spawn_named("cellan-solver", move || {
                    let _ = tx.send(solve(wb, si, m));
                    repaint.request_repaint();
                });
                d.pending = Some(rx);
                d.preview = None;
                d.message.clear();
            }
        }
        if open {
            self.dialogs.what_if.solver = Some(d)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solver_pick_replies_update_distinct_fields_without_submitting() {
        let _env = crate::test_env::TestEnv::new("solver-pick-fields");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ribbon_action("Solver", &ctx);
        let d = app.dialogs.what_if.solver.as_mut().unwrap();
        d.model.constraints = "C4 = D4\nA1 = int".into();
        d.constraint_selection = Some((7, 5));
        let _ = ctx.run(Default::default(), |ctx| app.solver_window(ctx));
        for (field, text) in [
            (PickField::SolverTarget, Some("F2")),
            (PickField::SolverVariables, Some("A1:B2,D4")),
            (PickField::SolverConstraint, None),
            (PickField::SolverConstraint, Some("E5")),
        ] {
            let source = crate::sheet_edit_target::SheetEditTarget::current(&app, app.sel);
            ui_kit::return_pick(&ctx, field, text.map(|s| (s.to_string(), source)));
            let _ = ctx.run(Default::default(), |ctx| app.solver_window(ctx));
            assert!(ui_kit::finish_pick_frame(&ctx).is_none());
            if text.is_none() {
                let d = app.dialogs.what_if.solver.as_ref().unwrap();
                assert_eq!(d.model.constraints, "C4 = D4\nA1 = int");
                assert!(ctx.memory(|m| m.focused().is_some()));
            }
        }
        let d = app.dialogs.what_if.solver.as_ref().unwrap();
        assert_eq!(d.model.target, "F2");
        assert_eq!(d.model.variables, "A1:B2,D4");
        assert_eq!(d.model.constraints, "C4 = E5\nA1 = int");
        assert_eq!(d.constraint_selection, Some((7, 7)));
        assert!(d.pending.is_none() && d.preview.is_none());
        assert_eq!(app.undo.depth(), (0, 0));
    }

    #[test]
    fn solver_pick_replaces_selection_or_current_operand_and_preserves_other_lines() {
        let _env = crate::test_env::TestEnv::new("solver-constraint-pick");
        for (before, selection, expected, caret) in [
            ("", None, "Z9", 2),
            ("B5 <= 100", None, "B5 <= 100\nZ9", 12),
            (" A1  <= B3\nQ4 = int", Some((2, 2)), " Z9  <= B3\nQ4 = int", 3),
            ("A1 >= 100\nD4 = bin", Some((8, 8)), "A1 >= Z9\nD4 = bin", 8),
            ("A1 <=", Some((4, 4)), "A1 <=Z9", 7),
            ("A1 = B1\nC4 = D4", Some((12, 12)), "A1 = B1\nC4 = Z9", 15),
            ("A1 <= 3\n名称 = B2", Some((10, 8)), "A1 <= 3\nZ9 = B2", 10),
        ] {
            let mut text = before.to_owned();
            let actual = insert_constraint_cell(&mut text, selection, "Z9");
            assert_eq!(text, expected);
            assert_eq!(actual, caret);
        }
    }

    #[test]
    fn workbench_review_solver_checks_true_optimum_and_rejects_nonlinear_models() {
        let _env = crate::test_env::TestEnv::new("linear-solver");
        let mut wb = Workbook::new_blank();
        for (c, n) in [4., 3.].into_iter().enumerate() {
            wb.sheet_mut(0).set(
                1,
                c as u32,
                Cell {
                    value: Value::Number(n),
                    formula: None,
                },
            );
        }
        for (r, s) in [(0, "=SUMPRODUCT(A1:B1,A2:B2)"), (1, "=SUM(A1:B1)")] {
            wb.sheet_mut(0).set(
                r,
                2,
                Cell {
                    value: Value::Empty,
                    formula: Some(s.into()),
                },
            );
        }
        let m = Model {
            target: "C1".into(),
            variables: "A1:B1".into(),
            constraints: "C2 <= 8\nA1 <= 5".into(),
            nonnegative: true,
            ..Default::default()
        };
        let s = solve(wb.clone(), 0, m.clone()).unwrap();
        assert!(s.optimal);
        let mut spill = wb.clone();
        spill.sheet_mut(0).set(
            0,
            5,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(2)".into()),
            },
        );
        formula::recalc_all_force(&mut spill);
        assert!(!writable_variable(spill.sheet(0), (1, 5)));
        assert!(
            solve(
                spill,
                0,
                Model {
                    variables: "A1:B1,F2".into(),
                    ..m.clone()
                }
            )
            .is_err()
        );
        let mixed = solve(
            wb.clone(),
            0,
            Model {
                constraints: "C2 <= 3.6\nA1 = bin\nB1 = int".into(),
                ..m.clone()
            },
        )
        .unwrap();
        assert_eq!(mixed.target, 10.);
        assert_eq!(mixed.values, vec![((0, 0), 1.), ((0, 1), 2.)]);
        assert_eq!(s.target, 29.);
        assert_eq!(s.values, vec![((0, 0), 5.), ((0, 1), 3.)]);
        assert!(
            solve(
                wb.clone(),
                0,
                Model {
                    constraints: "A1 <= -1".into(),
                    ..m.clone()
                }
            )
            .is_err()
        );
        wb.sheet_mut(0).set(
            0,
            2,
            Cell {
                value: Value::Empty,
                formula: Some("=A1*B1".into()),
            },
        );
        assert!(
            solve(
                wb,
                0,
                Model {
                    method: Method::Linear,
                    ..m
                }
            )
            .is_err()
        );
    }

    #[test]
    fn solver_model_persists_in_workbook_hidden_names_and_restores_on_reopen() {
        let env = crate::test_env::TestEnv::new("solver-persist");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let m = Model {
            target: "C1".into(),
            variables: "A1:B1".into(),
            constraints: "C2 <= 8\nA1 <= 5\nB1 = int".into(),
            mode: Mode::Max,
            method: Method::Linear,
            goal: String::new(),
            nonnegative: true,
        };
        app.save_solver_model(0, &m);
        assert!(app.wb.names.iter().any(|(n, s, _)| n == "solver_opt" && *s == Some(0)));
        assert!(app.wb.names.iter().all(|(n, s, _)| app.wb.is_name_hidden(n, *s)));

        let path = env.path("solver_model.xlsx");
        sheetcore::xlsx::save(&path, &app.wb).unwrap();
        let reloaded = sheetcore::xlsx::load(&path).unwrap();
        assert!(reloaded.is_name_hidden("solver_opt", Some(0)));

        let dlg = Dialog::for_sheet(&reloaded, 0, "Z9".into());
        assert_eq!(dlg.model.target, "C1");
        assert_eq!(dlg.model.variables, "A1:B1");
        assert_eq!(dlg.model.constraints, "C2 <= 8\nA1 <= 5\nB1 = int");
        assert_eq!(dlg.model.mode, Mode::Max);
        assert_eq!(dlg.model.method, Method::Linear);
        assert!(dlg.model.nonnegative);
    }

    #[test]
    fn solver_answer_report_generates_structured_sheet_with_slack_and_undo() {
        let env = crate::test_env::TestEnv::new("solver-answer-report");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(1.0), formula: None });
        app.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(4.0), formula: None });
        app.wb.sheet_mut(0).set(1, 1, Cell { value: Value::Number(3.0), formula: None });
        app.wb.sheet_mut(0).set(0, 2, Cell { value: Value::Empty, formula: Some("=SUMPRODUCT(A1:B1,A2:B2)".into()) });
        app.wb.sheet_mut(0).set(1, 2, Cell { value: Value::Empty, formula: Some("=SUM(A1:B1)".into()) });
        sheetcore::formula::recalc_all(&mut app.wb);
        // Save once so appending Answer Report exercises existing-workbook (non-fresh) layout patching
        let base_path = env.path("existing_solver.xlsx");
        sheetcore::xlsx::save(&base_path, &app.wb).unwrap();
        app.wb = sheetcore::xlsx::load(&base_path).unwrap();

        let m = Model {
            target: "C1".into(),
            variables: "A1:B1".into(),
            constraints: "C2 <= 8\nA1 <= 5\nB1 <= 10".into(),
            mode: Mode::Max,
            method: Method::Linear,
            goal: String::new(),
            nonnegative: true,
        };
        let snapshot = (app.doc_uid, app.doc_gen, app.wb.sheet(0).identity);
        let revs = sheet_revisions(&app.wb);
        let answer = solve(app.wb.clone(), 0, m).unwrap();
        assert_eq!(answer.report.target_orig, 7.0);
        assert_eq!(answer.target, 29.0);

        app.apply_solver_answer(&answer, snapshot, &revs).unwrap();
        let report_name = app.create_solver_answer_report(&answer).unwrap();
        assert_eq!(report_name, "答案报告 1");
        assert_eq!(app.wb.sheets.len(), 2);
        let rsh = &app.wb.sheets[1];
        assert!(rsh.layout_dirty, "Answer Report sheet must mark layout_dirty for non-fresh save");
        assert_eq!(rsh.value(0, 0).display(), "规划求解答案报告");
        assert_eq!(rsh.value(4, 0).display(), "C1");
        assert_eq!(rsh.value(4, 2).display(), "7");
        assert_eq!(rsh.value(4, 3).display(), "29");
        // Variables A1: orig 1 -> final 5; B1: orig 1 -> final 3
        assert_eq!(rsh.value(8, 0).display(), "A1");
        assert_eq!(rsh.value(8, 1).display(), "1");
        assert_eq!(rsh.value(8, 2).display(), "5");
        assert_eq!(rsh.value(9, 0).display(), "B1");
        assert_eq!(rsh.value(9, 2).display(), "3");
        // Constraints: C2<=8 binding (slack 0), A1<=5 binding (slack 0), B1<=10 non-binding (slack 7)
        assert_eq!(rsh.value(13, 3).display(), "紧约束");
        assert_eq!(rsh.value(14, 3).display(), "紧约束");
        assert_eq!(rsh.value(15, 3).display(), "非紧约束");
        assert_eq!(rsh.value(15, 4).display(), "7");

        // Saving over existing workbook must preserve Answer Report custom column widths
        sheetcore::xlsx::save(&base_path, &app.wb).unwrap();
        let reloaded = sheetcore::xlsx::load(&base_path).unwrap();
        assert_eq!(reloaded.sheets.len(), 2);
        assert!(
            (reloaded.sheets[1].cols.size(2) - 170.0).abs() < 2.0,
            "expected col 2 width ~170px, got {}",
            reloaded.sheets[1].cols.size(2)
        );

        // Undo removes the generated report sheet cleanly
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheets.len(), 1);
    }

    #[test]
    fn consolidate_cross_workbook_and_undo_works() {
        let env = crate::test_env::TestEnv::new("consolidate-ext-undo");
        let ext_path = env.path("branch_feb.xlsx");
        let mut ext_wb = Workbook::new_blank();
        ext_wb.sheets[0].name = "二月".into();
        ext_wb.sheets[0].set(0, 0, Cell { value: Value::Text("地区".into()), formula: None });
        ext_wb.sheets[0].set(0, 1, Cell { value: Value::Text("销售额".into()), formula: None });
        ext_wb.sheets[0].set(1, 0, Cell { value: Value::Text("上海".into()), formula: None });
        ext_wb.sheets[0].set(1, 1, Cell { value: Value::Number(75.0), formula: None });
        ext_wb.sheets[0].set(2, 0, Cell { value: Value::Text("深圳".into()), formula: None });
        ext_wb.sheets[0].set(2, 1, Cell { value: Value::Number(40.0), formula: None });
        sheetcore::xlsx::save(&ext_path, &ext_wb).unwrap();

        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets[0].name = "一月".into();
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Text("地区".into()), formula: None });
        app.wb.sheets[0].set(0, 1, Cell { value: Value::Text("销售额".into()), formula: None });
        app.wb.sheets[0].set(1, 0, Cell { value: Value::Text("北京".into()), formula: None });
        app.wb.sheets[0].set(1, 1, Cell { value: Value::Number(100.0), formula: None });
        app.wb.sheets[0].set(2, 0, Cell { value: Value::Text("上海".into()), formula: None });
        app.wb.sheets[0].set(2, 1, Cell { value: Value::Number(50.0), formula: None });
        app.wb.sheets.push(sheetcore::Sheet::new("汇总"));
        app.sheet_idx = 1;
        app.sel = (0, 0);

        let ext_ref = sheetcore::consolidate::format_external_ref(&ext_path, "二月", "A1:B3");
        let sources = format!("一月!A1:B3\n{ext_ref}");
        app.consolidate_run(&sources, sheetcore::consolidate::ConsFn::Sum, true, true)
            .unwrap();
        assert_eq!(app.wb.sheet(1).value(1, 0).display(), "北京");
        assert_eq!(app.wb.sheet(1).value(1, 1).display(), "100");
        assert_eq!(app.wb.sheet(1).value(2, 0).display(), "上海");
        assert_eq!(app.wb.sheet(1).value(2, 1).display(), "125");
        assert_eq!(app.wb.sheet(1).value(3, 0).display(), "深圳");
        assert_eq!(app.wb.sheet(1).value(3, 1).display(), "40");

        // Consolidate is now transactionally undoable
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(1).value(1, 1), Value::Empty);
        assert_eq!(app.wb.sheet(1).value(2, 1), Value::Empty);
    }

    #[test]
    fn consolidate_async_external_workbook_commits_and_discards_stale_doc_changes() {
        let env = crate::test_env::TestEnv::new("consolidate-async-ext");
        let ext_path = env.path("branch_async.xlsx");
        let mut ext_wb = Workbook::new_blank();
        ext_wb.sheets[0].name = "二月".into();
        ext_wb.sheets[0].set(0, 0, Cell { value: Value::Text("地区".into()), formula: None });
        ext_wb.sheets[0].set(0, 1, Cell { value: Value::Text("销售额".into()), formula: None });
        ext_wb.sheets[0].set(1, 0, Cell { value: Value::Text("上海".into()), formula: None });
        ext_wb.sheets[0].set(1, 1, Cell { value: Value::Number(80.0), formula: None });
        sheetcore::xlsx::save(&ext_path, &ext_wb).unwrap();

        let ctx = egui::Context::default();
        // 1. Background external workbook probe resolves first sheet + used_bounds off UI thread
        let asker = crate::file_password::FilePasswords::default().asker(
            0,
            crate::file_password::Reader::Consolidate,
            None,
        );
        let probe_rx =
            SheetApp::spawn_consolidate_ext_probe(ext_path.clone(), false, asker, ctx.clone());
        let probed_ref = probe_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("ext probe reply")
            .expect("ext probe ok");
        assert!(probed_ref.contains("二月"), "{probed_ref}");
        assert!(probed_ref.ends_with("!A1:B2"), "{probed_ref}");

        // 2. Async consolidate offloads external xlsx::load + plan_consolidate_sheets and commits via tx
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].name = "一月".into();
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Text("地区".into()), formula: None });
        app.wb.sheets[0].set(0, 1, Cell { value: Value::Text("销售额".into()), formula: None });
        app.wb.sheets[0].set(1, 0, Cell { value: Value::Text("上海".into()), formula: None });
        app.wb.sheets[0].set(1, 1, Cell { value: Value::Number(45.0), formula: None });
        app.wb.sheets.push(sheetcore::Sheet::new("汇总"));
        app.sheet_idx = 1;
        app.sel = (0, 0);

        let sources = format!("一月!A1:B2\n{probed_ref}");
        let outcome = app
            .consolidate_run_with_ctx(
                Some(&ctx),
                &sources,
                sheetcore::consolidate::ConsFn::Sum,
                true,
                true,
            )
            .expect("async consolidate dispatch");
        assert_eq!(outcome, crate::ConsRunOutcome::RunningBg);
        assert!(app.doc.calc.bg_consolidate_rx.is_some());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.doc.calc.bg_consolidate_rx.is_some() {
            app.poll_async_ui_jobs();
            assert!(std::time::Instant::now() < deadline, "bg consolidate timed out");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(app.wb.sheet(1).value(1, 0).display(), "上海");
        assert_eq!(app.wb.sheet(1).value(1, 1).display(), "125");
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(1).value(1, 1), Value::Empty);

        // 3. Switching active sheet before completion discards stale background result safely
        let outcome2 = app
            .consolidate_run_with_ctx(
                Some(&ctx),
                &sources,
                sheetcore::consolidate::ConsFn::Sum,
                true,
                true,
            )
            .expect("second async dispatch");
        assert_eq!(outcome2, crate::ConsRunOutcome::RunningBg);
        app.sheet_idx = 0; // User switched away from target sheet
        let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.doc.calc.bg_consolidate_rx.is_some() {
            app.poll_async_ui_jobs();
            assert!(std::time::Instant::now() < deadline2, "bg consolidate stale timed out");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(app.status.contains("放弃过期"), "status={}", app.status);
        assert_eq!(app.wb.sheet(1).value(1, 1), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(1, 1).display(), "45");
    }
}

#[cfg(test)]
#[test]
fn solver_hidden_refs_roundtrip_comma_apostrophe_and_bang_sheet_names() {
    let env = crate::test_env::TestEnv::new("solver-name-lists");
    env.sc("SC_AUTO_SHARE", "0");
    for (i, name) in ["Sales", "Sales,Jan", "O'Jan", "Sale's,Jan", "Jan!Actual"]
        .into_iter()
        .enumerate()
    {
        for single in [true, false] {
            let ctx = eframe::egui::Context::default();
            let mut a = crate::SheetApp::new_with_context(&ctx, None);
            a.app.autosave = false;
            a.doc.collab.auto_share = false;
            let s = a.wb.sheet_mut(0);
            s.name = name.into();
            for c in 0..2 {
                s.set(
                    0,
                    c,
                    sheetcore::Cell {
                        value: sheetcore::Value::Number(1.),
                        formula: None,
                    },
                );
            }
            s.set(
                0,
                2,
                sheetcore::Cell {
                    value: sheetcore::Value::Empty,
                    formula: Some("=SUM(A1:B1)".into()),
                },
            );
            let model = Model {
                target: "C1".into(),
                variables: if single { "A1" } else { "A1,B1" }.into(),
                constraints: if single {
                    "A1 <= 5"
                } else {
                    "A1 <= 5\nB1 <= 8"
                }
                .into(),
                mode: Mode::Max,
                method: Method::Linear,
                nonnegative: true,
                ..Default::default()
            };
            let expected = if single { 6. } else { 13. };
            let before = solve(a.wb.clone(), 0, model.clone()).unwrap().target;
            assert!((before - expected).abs() < 1e-8);
            a.save_solver_model(0, &model);
            let p = env.path(&format!("solver-{i}-{single}.xlsx"));
            sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
            let read = sheetcore::xlsx::load(&p).unwrap();
            assert!(read.is_name_hidden("solver_opt", Some(0)));
            let stored = &read.names.iter().find(|n| n.0 == "solver_opt").unwrap().2;
            assert!(
                stored.contains(&name.replace('\'', "''")),
                "{name} {stored}"
            );
            let m = Dialog::for_sheet(&read, 0, "Z9".into()).model;
            assert_eq!(m.target, "C1");
            assert_eq!(m.variables.replace(' ', ""), model.variables);
            assert_eq!(m.constraints, model.constraints);
            let after = solve(read, 0, m).unwrap().target;
            assert!((after - expected).abs() < 1e-8, "{name}: {after}");
        }
    }
}

#[cfg(test)]
mod m5p2a_r;
