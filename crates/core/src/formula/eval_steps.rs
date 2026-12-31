//! 公式求值（Evaluate Formula）：逐步拆解并高亮展示下一次求值的子表达式，支持单步求值、步入引用与重新开始。

use crate::formula::{from_fvalue, parse, FValue, Node, RefExpr};
use crate::model::{cell_name, Value, Workbook};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvalStep {
    /// 当前待求值公式的完整展示文本（含前导 `=` 或最终值）
    pub expr: String,
    /// 下一步将被求值子表达式在 `expr` 中的字节区间 `(start, end)`（下划线高亮）
    pub highlight: Option<(usize, usize)>,
    /// 若当前高亮子表达式是可直接步入的公式单元格引用，给出其 `(sheet, row, col)`
    pub step_in_target: Option<(usize, u32, u32)>,
    /// 是否已求值到最终结果
    pub done: bool,
}

#[derive(Clone, Debug)]
struct Frame {
    sheet: usize,
    row: u32,
    col: u32,
    original_formula: String,
    node: Node,
    done: bool,
    /// Path in the parent frame's AST for the reference node that spawned this child frame.
    parent_path: Option<Vec<usize>>,
}

/// 交互式“公式求值”状态机（支持嵌套步入/步出引用公式）。
#[derive(Clone, Debug)]
pub struct FormulaEvaluator {
    frames: Vec<Frame>,
}

impl FormulaEvaluator {
    pub fn new(wb: &Workbook, sheet: usize, row: u32, col: u32, formula: &str) -> Self {
        let raw = formula.trim();
        let body = raw.strip_prefix('=').unwrap_or(raw);
        let expanded = crate::table::expand_structured_at(wb, sheet, Some(row), Some(col), body);
        let src = expanded.as_deref().unwrap_or(body);
        let (node, done) = match parse(src) {
            Ok(n) => {
                let is_lit = is_terminal(&n);
                (n, is_lit)
            }
            Err(e) => (Node::Err(e), true),
        };
        Self {
            frames: vec![Frame {
                sheet,
                row,
                col,
                original_formula: if raw.starts_with('=') {
                    raw.to_string()
                } else {
                    format!("={raw}")
                },
                node,
                done,
                parent_path: None,
            }],
        }
    }

    pub fn depth(&self) -> usize {
        self.frames.len()
    }

    pub fn active_cell(&self) -> (usize, u32, u32) {
        let f = self.frames.last().expect("evaluator has at least one frame");
        (f.sheet, f.row, f.col)
    }

    pub fn restart(&mut self, wb: &Workbook) {
        let root = self.frames[0].clone();
        *self = Self::new(wb, root.sheet, root.row, root.col, &root.original_formula);
    }

    /// 返回当前步骤的展示文本、下划线高亮范围及是否可步入。
    pub fn current(&self, wb: &Workbook) -> EvalStep {
        let frame = self.frames.last().expect("frame");
        if frame.done || is_terminal(&frame.node) {
            return EvalStep {
                expr: render_terminal(&frame.node),
                highlight: None,
                step_in_target: None,
                done: true,
            };
        }
        let target_path = find_next_redex(&frame.node, wb, frame.sheet, frame.row, frame.col);
        let mut out = String::from("=");
        let mut highlight = None;
        let mut step_in_target = None;
        render_node(
            &frame.node,
            &[],
            target_path.as_deref(),
            wb,
            frame.sheet,
            &mut out,
            &mut highlight,
            &mut step_in_target,
        );
        EvalStep {
            expr: out,
            highlight,
            step_in_target,
            done: false,
        }
    }

    /// 单步求值当前高亮的子表达式。返回 `true` 表示有推进。
    pub fn step(&mut self, wb: &Workbook) -> bool {
        let frame = self.frames.last_mut().expect("frame");
        if frame.done || is_terminal(&frame.node) {
            frame.done = true;
            return false;
        }
        let Some(path) = find_next_redex(&frame.node, wb, frame.sheet, frame.row, frame.col) else {
            // Fallback: evaluate whole node directly at the frame's active cell
            let val = eval_ast_at(wb, frame.sheet, frame.row, frame.col, &frame.node, &[]);
            frame.node = fvalue_to_node(&val);
            frame.done = true;
            return true;
        };
        let (sheet, row, col) = (frame.sheet, frame.row, frame.col);
        let mut env = Vec::new();
        if let Some(result) = replace_at_path(&mut frame.node, &path, wb, sheet, row, col, &mut env)
        {
            // Keep an oversized array out of the persistent syntax tree. Consume it in
            // the same step via one shared binding, without recomputing volatile inputs.
            let value = if path.is_empty() {
                result
            } else {
                let mut calc = super::Calc::new(wb);
                let mut bindings = super::value::EnvFrame::new_small();
                bindings.insert(STEP_ARRAY, result);
                calc.env_stack.push(std::sync::Arc::new(bindings));
                calc.env_extra.push(None);
                calc.eval_node_at(&frame.node, sheet, (row, col))
            };
            frame.node = fvalue_to_node(&value);
        }
        if is_terminal(&frame.node) {
            frame.done = true;
        }
        true
    }

    /// 若当前高亮节点是含公式的单元格引用，则步入该单元格公式。
    pub fn step_in(&mut self, wb: &Workbook) -> bool {
        let cur = self.current(wb);
        let Some((si, r, c)) = cur.step_in_target else {
            return false;
        };
        if wb.is_formula_hidden(si, r, c) {
            return false;
        }
        let Some(f) = wb
            .sheets
            .get(si)
            .and_then(|s| s.formula_ref_of(r, c))
        else {
            return false;
        };
        let parent_path = {
            let parent = self.frames.last().expect("frame");
            find_next_redex(&parent.node, wb, parent.sheet, parent.row, parent.col)
        };
        let f_cow = f.as_cow();
        let sub = Self::new(wb, si, r, c, f_cow.as_ref());
        if let Some(mut frame) = sub.frames.into_iter().next() {
            frame.parent_path = parent_path;
            self.frames.push(frame);
            return true;
        }
        false
    }

    /// 步出当前子帧；若子帧已求值完成，直接将其结果写回父帧对应的引用节点而不重复求值；
    /// 若子帧尚未求值完成，则仅退回父帧并保留原引用节点。
    pub fn step_out(&mut self, wb: &Workbook) -> bool {
        if self.frames.len() <= 1 {
            return false;
        }
        let child = self.frames.pop().expect("child frame");
        if !(child.done || is_terminal(&child.node)) {
            return true;
        }
        let parent = self.frames.last_mut().expect("parent frame");
        let path = child
            .parent_path
            .or_else(|| find_next_redex(&parent.node, wb, parent.sheet, parent.row, parent.col));
        let Some(path) = path else {
            return true;
        };
        let replacement = match child.node {
            Node::Empty => Node::Number(0.0),
            other => other,
        };
        if write_node_at_path(&mut parent.node, &path, replacement) && is_terminal(&parent.node) {
            parent.done = true;
        }
        true
    }
}

fn write_node_at_path(node: &mut Node, path: &[usize], replacement: Node) -> bool {
    if path.is_empty() {
        *node = replacement;
        return true;
    }
    let idx = path[0];
    let rest = &path[1..];
    match node {
        Node::Implicit(x) | Node::Unary(_, x) | Node::Percent(x) => {
            write_node_at_path(x, rest, replacement)
        }
        Node::Binary(_, l, r) => {
            if idx == 0 {
                write_node_at_path(l, rest, replacement)
            } else {
                write_node_at_path(r, rest, replacement)
            }
        }
        Node::Func(_, args) => args
            .get_mut(idx)
            .is_some_and(|a| write_node_at_path(a, rest, replacement)),
        _ => false,
    }
}

fn terminal_scalar_fvalue(node: &Node) -> Option<FValue> {
    match node {
        Node::Empty => Some(FValue::Empty),
        Node::Number(n) => Some(FValue::Number(*n)),
        Node::Text(s) => Some(FValue::Text(crate::model::CellText::from(
            std::sync::Arc::clone(s),
        ))),
        Node::Bool(b) => Some(FValue::Bool(*b)),
        Node::Err(e) => Some(FValue::Error(*e)),
        Node::Array(rows, cols, vals) if *rows == 1 && *cols == 1 => {
            vals.first().map(super::to_fvalue)
        }
        _ => None,
    }
}

fn is_terminal(node: &Node) -> bool {
    matches!(
        node,
        Node::Empty | Node::Number(_) | Node::Text(_) | Node::Bool(_) | Node::Err(_) | Node::Array(..)
    )
}

const MAX_EVAL_INLINE_RANGE_CELLS: u64 = 64;
const MAX_EVAL_ARRAY_PREVIEW_ITEMS: usize = 32;
const MAX_EVAL_STORED_ARRAY_CELLS: usize = 100_000;

fn eval_ast_at(
    wb: &Workbook,
    sheet: usize,
    row: u32,
    col: u32,
    node: &Node,
    env: &[(String, Node)],
) -> FValue {
    let mut calc = super::Calc::new(wb);
    if !env.is_empty() {
        calc.env_stack
            .push(std::sync::Arc::new(super::value::EnvFrame::with_capacity(env.len())));
        for (nm, val_node) in env {
            let v = calc.eval_node_at(val_node, sheet, (row, col));
            std::sync::Arc::make_mut(calc.env_stack.last_mut().unwrap()).insert(nm.as_str(), v);
        }
    }
    calc.eval_node_at(node, sheet, (row, col))
}

fn range_cell_count(a: &RefExpr, b: &RefExpr) -> u64 {
    let r1 = a.row.min(b.row).max(0) as u64;
    let r2 = a.row.max(b.row).max(0) as u64;
    let c1 = a.col.min(b.col).max(0) as u64;
    let c2 = a.col.max(b.col).max(0) as u64;
    (r2 - r1 + 1).saturating_mul(c2 - c1 + 1)
}

fn fvalue_to_node(v: &FValue) -> Node {
    match v {
        FValue::Empty => Node::Empty,
        FValue::Number(n) => Node::Number(*n),
        FValue::Text(s) => Node::Text(std::sync::Arc::clone(s)),
        FValue::Bool(b) => Node::Bool(*b),
        FValue::Error(e) => Node::Err(*e),
        FValue::Array(a) => {
            if a.rows == 1 && a.cols == 1 {
                fvalue_to_node(&a.data[0])
            } else if a.data.len() > MAX_EVAL_STORED_ARRAY_CELLS {
                let take = a.data.len().min(MAX_EVAL_ARRAY_PREVIEW_ITEMS);
                let vals: Vec<Value> = a.data[..take].iter().map(from_fvalue).collect();
                Node::Array(a.rows, a.cols, vals)
            } else {
                let vals: Vec<Value> = a.data.iter().map(from_fvalue).collect();
                Node::Array(a.rows, a.cols, vals)
            }
        }
        FValue::Lambda(_) => Node::Text("#LAMBDA".into()),
    }
}

fn render_terminal(node: &Node) -> String {
    match node {
        Node::Empty => "0".into(),
        Node::Number(n) => Value::Number(*n).display(),
        Node::Text(s) => format!("\"{}\"", s.replace('"', "\"\"")),
        Node::Bool(b) => if *b { "TRUE".into() } else { "FALSE".into() },
        Node::Err(e) => e.text().into(),
        Node::Array(rows, cols, vals) => {
            let total = rows.saturating_mul(*cols);
            let mut s = String::from("{");
            let mut emitted = 0usize;
            let limit = MAX_EVAL_ARRAY_PREVIEW_ITEMS;
            'outer: for r in 0..*rows {
                if r > 0 {
                    s.push(';');
                }
                for c in 0..*cols {
                    if c > 0 {
                        s.push(',');
                    }
                    let idx = r * *cols + c;
                    if emitted >= limit || idx >= vals.len() {
                        s.push_str(&format!("… (共 {}×{} 项)", rows, cols));
                        break 'outer;
                    }
                    match &vals[idx] {
                        Value::Text(t) => s.push_str(&format!("\"{}\"", t.replace('"', "\"\""))),
                        v => s.push_str(&v.display()),
                    }
                    emitted += 1;
                }
            }
            if total > emitted && !s.contains('…') {
                s.push_str(&format!("… (共 {}×{} 项)", rows, cols));
            }
            s.push('}');
            s
        }
        _ => render_plain(node),
    }
}

fn sheet_needs_quotes(sh: &str) -> bool {
    if sh.is_empty()
        || sh.chars().next().is_some_and(|c| c.is_ascii_digit() || c == '.')
        || sh.eq_ignore_ascii_case("TRUE")
        || sh.eq_ignore_ascii_case("FALSE")
        || crate::formula::parse_a1(sh).is_some()
        || sh.chars().any(|c| !c.is_alphanumeric() && c != '_' && c != '.')
    {
        return true;
    }
    // R1C1-like names (R, C, R1, C1, R1C1)
    let up = sh.to_ascii_uppercase();
    let b = up.as_bytes();
    if matches!(up.as_str(), "R" | "C") {
        return true;
    }
    if b[0] == b'R' || b[0] == b'C' {
        let mut i = 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == b.len() && i > 1 {
            return true;
        }
        if b[0] == b'R' && i < b.len() && b[i] == b'C' {
            let j = i + 1;
            if j == b.len() || b[j..].iter().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

fn push_ref_sheet_prefix(r: &RefExpr, s: &mut String) {
    let raw = match (&r.book, &r.sheet, &r.sheet2) {
        (Some(bk), Some(sh), Some(sh2)) => Some((format!("[{bk}]{sh}:{sh2}"), true)),
        (Some(bk), Some(sh), None) => Some((format!("[{bk}]{sh}"), true)),
        (Some(bk), None, _) => Some((format!("[{bk}]"), false)),
        (None, Some(sh), Some(sh2)) => Some((format!("{sh}:{sh2}"), true)),
        (None, Some(sh), None) => Some((sh.clone(), sheet_needs_quotes(sh))),
        (None, None, _) => None,
    };
    if let Some((label, quote)) = raw {
        if quote {
            s.push('\'');
            s.push_str(&label.replace('\'', "''"));
            s.push('\'');
        } else {
            s.push_str(&label);
        }
        s.push('!');
    }
}

fn push_ref_coords(r: &RefExpr, s: &mut String) {
    if r.col_abs {
        s.push('$');
    }
    s.push_str(&crate::model::col_label(r.col.max(0) as u32));
    if r.row_abs {
        s.push('$');
    }
    s.push_str(&(r.row.max(0) + 1).to_string());
}

fn render_ref(r: &RefExpr) -> String {
    let mut s = String::new();
    push_ref_sheet_prefix(r, &mut s);
    push_ref_coords(r, &mut s);
    s
}

fn render_range(a: &RefExpr, b: &RefExpr) -> String {
    let min_r = a.row.min(b.row);
    let max_r = a.row.max(b.row);
    let min_c = a.col.min(b.col);
    let max_c = a.col.max(b.col);
    if min_r == 0 && max_r >= 1_048_575 {
        let mut s = String::new();
        push_ref_sheet_prefix(a, &mut s);
        if a.col_abs {
            s.push('$');
        }
        s.push_str(&crate::model::col_label(a.col.max(0) as u32));
        s.push(':');
        if b.col_abs {
            s.push('$');
        }
        s.push_str(&crate::model::col_label(b.col.max(0) as u32));
        return s;
    }
    if min_c == 0 && max_c >= 16_383 {
        let mut s = String::new();
        push_ref_sheet_prefix(a, &mut s);
        if a.row_abs {
            s.push('$');
        }
        s.push_str(&(a.row.max(0) + 1).to_string());
        s.push(':');
        if b.row_abs {
            s.push('$');
        }
        s.push_str(&(b.row.max(0) + 1).to_string());
        return s;
    }
    let mut s = String::new();
    push_ref_sheet_prefix(a, &mut s);
    push_ref_coords(a, &mut s);
    s.push(':');
    push_ref_coords(b, &mut s);
    s
}

fn render_plain(node: &Node) -> String {
    match node {
        Node::Empty => String::new(),
        Node::Number(n) => Value::Number(*n).display(),
        Node::Text(s) => format!("\"{}\"", s.replace('"', "\"\"")),
        Node::Bool(b) => if *b { "TRUE".into() } else { "FALSE".into() },
        Node::Err(e) => e.text().into(),
        Node::Array(..) => render_terminal(node),
        Node::Ref(r) => render_ref(r),
        Node::Spill(r) => format!("{}#", render_ref(r)),
        Node::Range(a, b) => render_range(a, b),
        Node::DynRange(a, b) => format!("{}:{}", render_plain(a), render_plain(b)),
        Node::Intersect(a, b) => format!("{} {}", render_plain(a), render_plain(b)),
        Node::Union(items) => {
            let parts: Vec<String> = items.iter().map(render_plain).collect();
            format!("({})", parts.join(","))
        }
        Node::Name(n) => n.clone(),
        Node::ScopedName { book, sheet, name } => {
            let mut out = String::new();
            if let Some(b) = book {
                out.push('[');
                out.push_str(b);
                out.push(']');
            }
            if let Some(s) = sheet {
                out.push_str(s);
            }
            out.push('!');
            out.push_str(name);
            out
        }
        Node::Implicit(x) => format!("@{}", render_plain(x)),
        Node::Unary(neg, x) => {
            if *neg {
                format!("-{}", render_plain(x))
            } else {
                format!("+{}", render_plain(x))
            }
        }
        Node::Percent(x) => format!("{}%", render_plain(x)),
        Node::Binary(op, l, r) => {
            let op_s = match op {
                crate::formula::BinOp::Add | crate::formula::BinOp::FinalAdd => "+",
                crate::formula::BinOp::Sub | crate::formula::BinOp::FinalSub => "-",
                crate::formula::BinOp::Mul => "*",
                crate::formula::BinOp::Div => "/",
                crate::formula::BinOp::Pow => "^",
                crate::formula::BinOp::Concat => "&",
                crate::formula::BinOp::Eq => "=",
                crate::formula::BinOp::Ne => "<>",
                crate::formula::BinOp::Lt => "<",
                crate::formula::BinOp::Le => "<=",
                crate::formula::BinOp::Gt => ">",
                crate::formula::BinOp::Ge => ">=",
            };
            format!("({}{op_s}{})", render_plain(l), render_plain(r))
        }
        Node::Func(name, args) => {
            if name.as_str() == "__CALL__" && !args.is_empty() {
                let mut s = format!("{}(", render_plain(&args[0]));
                for (i, a) in args[1..].iter().enumerate() {
                    if i > 0 {
                        s.push(',');
                    }
                    s.push_str(&render_plain(a));
                }
                s.push(')');
                return s;
            }
            let mut s = format!("{}(", name.as_str());
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                s.push_str(&render_plain(a));
            }
            s.push(')');
            s
        }
    }
}

fn resolve_sheet(wb: &Workbook, name: Option<&str>, cur: usize) -> Option<usize> {
    match name {
        None => Some(cur),
        Some(n) => wb.sheets.iter().position(|s| s.name.eq_ignore_ascii_case(n)),
    }
}

/// Find the leftmost-innermost evaluable sub-expression (respecting `IF` short-circuiting,
/// `LET`/`LAMBDA` binding names, and reference-preserving functions).
fn find_next_redex(
    node: &Node,
    wb: &Workbook,
    sheet: usize,
    row: u32,
    col: u32,
) -> Option<Vec<usize>> {
    let mut path = Vec::new();
    let mut env = Vec::new();
    if find_redex_inner(node, wb, sheet, row, col, &mut env, &mut path) {
        Some(path)
    } else {
        None
    }
}

// Reducing one of these expressions to a displayed literal would erase the
// reference before its enclosing aggregation can apply cell coercion rules.
fn can_return_reference(node: &Node) -> bool {
    match node {
        Node::Ref(_) | Node::Range(..) | Node::Spill(_) | Node::DynRange(..) | Node::Intersect(..)
        | Node::Name(_) | Node::ScopedName { .. } | Node::Implicit(_) => true,
        Node::Func(f, _) => matches!(f.as_str(), "IF" | "IFS" | "SWITCH" | "CHOOSE" | "LET"
            | "INDEX" | "INDIRECT" | "OFFSET" | "XLOOKUP" | "__CALL__")
            || (f.id() == super::FuncId::Other && !super::functions::listed_builtin(f.as_str())),
        _ => false,
    }
}

fn is_lambda_node(node: &Node) -> bool {
    matches!(node, Node::Func(f, _) if f.as_str().eq_ignore_ascii_case("LAMBDA"))
}

fn find_redex_inner(
    node: &Node,
    wb: &Workbook,
    sheet: usize,
    row: u32,
    col: u32,
    env: &mut Vec<(String, Node)>,
    path: &mut Vec<usize>,
) -> bool {
    match node {
        Node::Empty | Node::Number(_) | Node::Text(_) | Node::Bool(_) | Node::Err(_) | Node::Array(..) => {
            false
        }
        Node::Ref(_)
        | Node::Spill(_)
        | Node::Range(..)
        | Node::DynRange(..)
        | Node::Intersect(..)
        | Node::Union(_)
        | Node::Name(_)
        | Node::ScopedName { .. } => {
            true
        }
        Node::Implicit(x) => {
            if !matches!(x.as_ref(), Node::Range(..)) {
                path.push(0);
                if find_redex_inner(x, wb, sheet, row, col, env, path) {
                    return true;
                }
                path.pop();
            }
            true
        }
        Node::Unary(_, x) | Node::Percent(x) => {
            if !matches!(x.as_ref(), Node::Range(a, b) if range_cell_count(a, b) > MAX_EVAL_INLINE_RANGE_CELLS) {
                path.push(0);
                if find_redex_inner(x, wb, sheet, row, col, env, path) {
                    return true;
                }
                path.pop();
            }
            true
        }
        Node::Binary(_, l, r) => {
            if !matches!(l.as_ref(), Node::Range(a, b) if range_cell_count(a, b) > MAX_EVAL_INLINE_RANGE_CELLS) {
                path.push(0);
                if find_redex_inner(l, wb, sheet, row, col, env, path) {
                    return true;
                }
                path.pop();
            }
            if !matches!(r.as_ref(), Node::Range(a, b) if range_cell_count(a, b) > MAX_EVAL_INLINE_RANGE_CELLS) {
                path.push(1);
                if find_redex_inner(r, wb, sheet, row, col, env, path) {
                    return true;
                }
                path.pop();
            }
            true
        }
        Node::Func(name, args) => {
            let upper = name.as_str().to_ascii_uppercase();
            if upper == "LAMBDA" {
                // LAMBDA parameter names and body cannot be evaluated out of context.
                return false;
            }
            if upper == "LET" && args.len() >= 3 {
                let env_base = env.len();
                let mut i = 0usize;
                let mut has_deferred_binding = false;
                while i + 2 < args.len() {
                    let val_node = &args[i + 1];
                    let huge_range = matches!(
                        val_node,
                        Node::Range(a, b) if range_cell_count(a, b) > MAX_EVAL_INLINE_RANGE_CELLS
                    );
                    if is_lambda_node(val_node) || huge_range || can_return_reference(val_node) {
                        has_deferred_binding = true;
                    } else {
                        path.push(i + 1);
                        if find_redex_inner(val_node, wb, sheet, row, col, env, path) {
                            env.truncate(env_base);
                            return true;
                        }
                        path.pop();
                        if let Node::Name(nm) = &args[i] {
                            env.push((nm.clone(), val_node.clone()));
                        }
                    }
                    i += 2;
                }
                if !has_deferred_binding {
                    let body_idx = args.len() - 1;
                    path.push(body_idx);
                    if find_redex_inner(&args[body_idx], wb, sheet, row, col, env, path) {
                        env.truncate(env_base);
                        return true;
                    }
                    path.pop();
                }
                env.truncate(env_base);
                return true;
            }
            if upper == "__CALL__" && !args.is_empty() {
                for (i, a) in args.iter().enumerate().skip(1) {
                    if can_return_reference(a) {
                        continue;
                    }
                    path.push(i);
                    if find_redex_inner(a, wb, sheet, row, col, env, path) {
                        return true;
                    }
                    path.pop();
                }
                return true;
            }
            // Functions that take raw range/reference args evaluate as a whole once non-range args are ready.
            let ref_preserving = matches!(
                upper.as_str(),
                "SUM"
                    | "AVERAGE"
                    | "AVERAGEIF"
                    | "AVERAGEIFS"
                    | "COUNT"
                    | "COUNTA"
                    | "COUNTBLANK"
                    | "MIN"
                    | "MAX"
                    | "MINIFS"
                    | "MAXIFS"
                    | "SUMIF"
                    | "SUMIFS"
                    | "SUMPRODUCT"
                    | "SUMSQ"
                    | "COUNTIF"
                    | "COUNTIFS"
                    | "VLOOKUP"
                    | "HLOOKUP"
                    | "XLOOKUP"
                    | "LOOKUP"
                    | "INDEX"
                    | "MATCH"
                    | "XMATCH"
                    | "SUBTOTAL"
                    | "AGGREGATE"
                    | "OFFSET"
                    | "ROW"
                    | "COLUMN"
                    | "ROWS"
                    | "COLUMNS"
                    | "ISREF"
                    | "ISFORMULA"
                    | "FORMULATEXT"
                    | "CELL"
                    | "SHEET"
                    | "SHEETS"
                    | "AREAS"
                    | "GETPIVOTDATA"
                    | "GROUPBY"
                    | "PIVOTBY"
                    | "BYROW"
                    | "BYCOL"
                    | "MAP"
                    | "REDUCE"
                    | "SCAN"
                    | "UNIQUE"
                    | "SORT"
                    | "SORTBY"
                    | "FILTER"
                    | "MEDIAN"
                    | "LARGE"
                    | "SMALL"
                    | "RANK"
                    | "TEXTJOIN"
                    | "CONCAT"
                    | "TRANSPOSE"
                    | "MMULT"
                    | "TAKE"
                    | "DROP"
                    | "TOCOL"
                    | "TOROW"
                    | "HSTACK"
                    | "VSTACK"
                    | "CHOOSECOLS"
                    | "CHOOSEROWS"
                    | "STDEV"
                    | "STDEVP"
                    | "STDEV.S"
                    | "STDEV.P"
                    | "VAR"
                    | "VARP"
                    | "VAR.S"
                    | "VAR.P"
                    | "NPV"
                    | "IRR"
                    | "XNPV"
                    | "XIRR"
                    | "PERCENTILE"
                    | "QUARTILE"
                    | "FREQUENCY"
                    | "MODE"
                    | "CORREL"
                    | "SLOPE"
                    | "INTERCEPT"
                    | "FORECAST"
            );
            if upper == "IF" && !args.is_empty() {
                path.push(0);
                if find_redex_inner(&args[0], wb, sheet, row, col, env, path) {
                    return true;
                }
                path.pop();
                // Reuse main engine logical coercion; on error/non-bool/array, evaluate whole IF.
                if let Some(cond_val) = terminal_scalar_fvalue(&args[0])
                    && let Ok(cond_true) = cond_val.to_bool()
                {
                    let branch_idx = if cond_true { 1 } else { 2 };
                    if let Some(branch) = args.get(branch_idx)
                        && !matches!(
                            branch,
                            Node::Range(r1, r2) if range_cell_count(r1, r2) > MAX_EVAL_INLINE_RANGE_CELLS
                        )
                    {
                        path.push(branch_idx);
                        if find_redex_inner(branch, wb, sheet, row, col, env, path) {
                            return true;
                        }
                        path.pop();
                    }
                }
                return true;
            }
            if matches!(upper.as_str(), "IFERROR" | "IFNA") && args.len() >= 2 {
                path.push(0);
                if find_redex_inner(&args[0], wb, sheet, row, col, env, path) {
                    return true;
                }
                path.pop();
                if let Some(first_val) = terminal_scalar_fvalue(&args[0]) {
                    let take_fallback = if upper == "IFNA" {
                        matches!(first_val, FValue::Error(super::ErrKind::Na))
                    } else {
                        first_val.is_error()
                    };
                    if take_fallback
                        && !matches!(
                            &args[1],
                            Node::Range(r1, r2) if range_cell_count(r1, r2) > MAX_EVAL_INLINE_RANGE_CELLS
                        )
                    {
                        path.push(1);
                        if find_redex_inner(&args[1], wb, sheet, row, col, env, path) {
                            return true;
                        }
                        path.pop();
                    }
                }
                return true;
            }
            if upper == "CHOOSE" && args.len() >= 2 {
                path.push(0);
                if find_redex_inner(&args[0], wb, sheet, row, col, env, path) {
                    return true;
                }
                path.pop();
                if let Some(idx_val) = terminal_scalar_fvalue(&args[0])
                    && let Ok(n) = idx_val.to_number()
                    && n.is_finite()
                {
                    let k = n.trunc();
                    if k >= 1.0 && k < args.len() as f64 {
                        let choice_idx = k as usize;
                        let choice = &args[choice_idx];
                        if !matches!(
                            choice,
                            Node::Range(r1, r2) if range_cell_count(r1, r2) > MAX_EVAL_INLINE_RANGE_CELLS
                        ) {
                            path.push(choice_idx);
                            if find_redex_inner(choice, wb, sheet, row, col, env, path) {
                                return true;
                            }
                            path.pop();
                        }
                    }
                }
                return true;
            }
            let group_reducer_idx = match upper.as_str() {
                "GROUPBY" => Some(2usize),
                "PIVOTBY" => Some(3usize),
                _ => None,
            };
            let lambda_helper_eta = args.len() >= 2
                && matches!(
                    upper.as_str(),
                    "BYROW" | "BYCOL" | "MAP" | "REDUCE" | "SCAN" | "MAKEARRAY"
                );
            for (i, a) in args.iter().enumerate() {
                if name.preserves_scalar_reference() && can_return_reference(a) {
                    continue;
                }
                // A scalar step cannot represent a closure or an eta-reduced
                // name. Let its caller resolve and apply it in the same step.
                if group_reducer_idx == Some(i) || (lambda_helper_eta && i + 1 == args.len()) {
                    continue;
                }
                if let Node::Range(r1, r2) = a {
                    if ref_preserving || range_cell_count(r1, r2) > MAX_EVAL_INLINE_RANGE_CELLS {
                        continue;
                    }
                }
                if ref_preserving && matches!(a, Node::Spill(_)) {
                    continue;
                }
                let keep_ref_arg = (i == 0
                    && matches!(
                        upper.as_str(),
                        "ROW"
                            | "COLUMN"
                            | "ROWS"
                            | "COLUMNS"
                            | "OFFSET"
                            | "ISREF"
                            | "ISFORMULA"
                            | "FORMULATEXT"
                            | "SHEET"
                            | "SHEETS"
                            | "AREAS"
                    ))
                    || (i == 1 && matches!(upper.as_str(), "CELL" | "GETPIVOTDATA"));
                if (keep_ref_arg
                    || (name.id() == super::FuncId::Other
                        && !super::functions::listed_builtin(&upper)))
                    && can_return_reference(a)
                {
                    continue;
                }
                path.push(i);
                if find_redex_inner(a, wb, sheet, row, col, env, path) {
                    return true;
                }
                path.pop();
            }
            true
        }
    }
}

// An internal binding that the formula lexer cannot produce.
const STEP_ARRAY: &str = "\0step_array";

fn replace_at_path(
    node: &mut Node,
    path: &[usize],
    wb: &Workbook,
    sheet: usize,
    row: u32,
    col: u32,
    env: &mut Vec<(String, Node)>,
) -> Option<FValue> {
    if path.is_empty() {
        // 整列/整行或超大区域独立求值时，裁切到工作表实际已用区间（避免 1,048,576 格全量展开卡死界面）。
        if let Node::Range(a, b) = node
            && range_cell_count(a, b) > MAX_EVAL_INLINE_RANGE_CELLS * 4
        {
            let target_si = resolve_sheet(wb, a.sheet.as_deref(), sheet).unwrap_or(sheet);
            let mut ca = a.clone();
            let mut cb = b.clone();
            if let Some(sh) = wb.sheets.get(target_si) {
                let (ur1, uc1, ur2, uc2) = sh.used_bounds().unwrap_or((0, 0, 0, 0));
                let r1 = ca.row.min(cb.row).max(0);
                let r2 = ca.row.max(cb.row).max(0).min(ur2 as i64);
                let c1 = ca.col.min(cb.col).max(0);
                let c2 = ca.col.max(cb.col).max(0).min(uc2 as i64);
                if r1 <= r2 && c1 <= c2 {
                    ca.row = r1.max(ur1 as i64);
                    cb.row = r2;
                    ca.col = c1.max(uc1 as i64);
                    cb.col = c2;
                    let cropped = Node::Range(ca, cb);
                    let val = eval_ast_at(wb, sheet, row, col, &cropped, env);
                    if matches!(&val, FValue::Array(a) if a.data.len() > MAX_EVAL_STORED_ARRAY_CELLS)
                    {
                        *node = Node::Name(STEP_ARRAY.to_owned());
                        return Some(val);
                    }
                    *node = fvalue_to_node(&val);
                    return None;
                } else {
                    *node = Node::Empty;
                    return None;
                }
            }
        }
        let val = eval_ast_at(wb, sheet, row, col, node, env);
        if matches!(&val, FValue::Array(a) if a.data.len() > MAX_EVAL_STORED_ARRAY_CELLS) {
            *node = Node::Name(STEP_ARRAY.to_owned());
            return Some(val);
        }
        *node = fvalue_to_node(&val);
        return None;
    }
    let idx = path[0];
    let rest = &path[1..];
    match node {
        Node::Implicit(x) | Node::Unary(_, x) | Node::Percent(x) => {
            replace_at_path(x, rest, wb, sheet, row, col, env)
        }
        Node::Binary(_, l, r) => {
            if idx == 0 {
                replace_at_path(l, rest, wb, sheet, row, col, env)
            } else {
                replace_at_path(r, rest, wb, sheet, row, col, env)
            }
        }
        Node::Func(name, args) => {
            let env_base = env.len();
            if name.as_str().eq_ignore_ascii_case("LET") && args.len() >= 3 {
                let mut i = 0usize;
                while i + 2 < args.len() && i + 1 < idx {
                    if let Node::Name(nm) = &args[i] {
                        env.push((nm.clone(), args[i + 1].clone()));
                    }
                    i += 2;
                }
            }
            let installed = args
                .get_mut(idx)
                .and_then(|a| replace_at_path(a, rest, wb, sheet, row, col, env));
            env.truncate(env_base);
            installed
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_node(
    node: &Node,
    cur_path: &[usize],
    target_path: Option<&[usize]>,
    wb: &Workbook,
    sheet: usize,
    out: &mut String,
    highlight: &mut Option<(usize, usize)>,
    step_in_target: &mut Option<(usize, u32, u32)>,
) {
    let is_target = target_path == Some(cur_path);
    let start = out.len();
    match node {
        Node::Empty | Node::Number(_) | Node::Text(_) | Node::Bool(_) | Node::Err(_) | Node::Array(..) => {
            out.push_str(&render_terminal(node));
        }
        Node::Ref(r) => {
            out.push_str(&render_ref(r));
            if is_target && r.book.is_none() && r.sheet2.is_none() {
                if let Some(si) = resolve_sheet(wb, r.sheet.as_deref(), sheet) {
                    let row = r.row.max(0) as u32;
                    let col = r.col.max(0) as u32;
                    if wb.sheets.get(si).and_then(|s| s.formula_ref_of(row, col)).is_some()
                        && !wb.is_formula_hidden(si, row, col)
                    {
                        *step_in_target = Some((si, row, col));
                    }
                }
            }
        }
        Node::Spill(r) => {
            out.push_str(&render_ref(r));
            out.push('#');
        }
        Node::Range(a, b) => {
            out.push_str(&render_range(a, b));
        }
        Node::DynRange(..) | Node::Intersect(..) | Node::Union(_) => {
            out.push_str(&render_plain(node));
        }
        Node::Name(n) => out.push_str(n),
        Node::ScopedName { book, sheet: s, name } => {
            if let Some(b) = book {
                out.push('[');
                out.push_str(b);
                out.push(']');
            }
            if let Some(sh) = s {
                out.push_str(sh);
            }
            out.push('!');
            out.push_str(name);
        }
        Node::Implicit(x) => {
            out.push('@');
            let mut p = cur_path.to_vec();
            p.push(0);
            render_node(x, &p, target_path, wb, sheet, out, highlight, step_in_target);
        }
        Node::Unary(neg, x) => {
            out.push(if *neg { '-' } else { '+' });
            let mut p = cur_path.to_vec();
            p.push(0);
            render_node(x, &p, target_path, wb, sheet, out, highlight, step_in_target);
        }
        Node::Percent(x) => {
            let mut p = cur_path.to_vec();
            p.push(0);
            render_node(x, &p, target_path, wb, sheet, out, highlight, step_in_target);
            out.push('%');
        }
        Node::Binary(op, l, r) => {
            let op_s = match op {
                crate::formula::BinOp::Add | crate::formula::BinOp::FinalAdd => "+",
                crate::formula::BinOp::Sub | crate::formula::BinOp::FinalSub => "-",
                crate::formula::BinOp::Mul => "*",
                crate::formula::BinOp::Div => "/",
                crate::formula::BinOp::Pow => "^",
                crate::formula::BinOp::Concat => "&",
                crate::formula::BinOp::Eq => "=",
                crate::formula::BinOp::Ne => "<>",
                crate::formula::BinOp::Lt => "<",
                crate::formula::BinOp::Le => "<=",
                crate::formula::BinOp::Gt => ">",
                crate::formula::BinOp::Ge => ">=",
            };
            let need_paren = !cur_path.is_empty();
            if need_paren {
                out.push('(');
            }
            let mut pl = cur_path.to_vec();
            pl.push(0);
            render_node(l, &pl, target_path, wb, sheet, out, highlight, step_in_target);
            out.push_str(op_s);
            let mut pr = cur_path.to_vec();
            pr.push(1);
            render_node(r, &pr, target_path, wb, sheet, out, highlight, step_in_target);
            if need_paren {
                out.push(')');
            }
        }
        Node::Func(name, args) => {
            if name.as_str() == "__CALL__" && !args.is_empty() {
                let mut p0 = cur_path.to_vec();
                p0.push(0);
                render_node(&args[0], &p0, target_path, wb, sheet, out, highlight, step_in_target);
                out.push('(');
                for (idx, a) in args[1..].iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    let mut pa = cur_path.to_vec();
                    pa.push(idx + 1);
                    render_node(a, &pa, target_path, wb, sheet, out, highlight, step_in_target);
                }
                out.push(')');
            } else {
                out.push_str(name.as_str());
                out.push('(');
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    let mut pa = cur_path.to_vec();
                    pa.push(i);
                    render_node(a, &pa, target_path, wb, sheet, out, highlight, step_in_target);
                }
                out.push(')');
            }
        }
    }
    if is_target {
        *highlight = Some((start, out.len()));
    }
}

/// Format an active cell label for the Evaluate Formula dialog header (e.g. `Sheet1!C5`).
pub fn eval_cell_label(wb: &Workbook, sheet: usize, row: u32, col: u32) -> String {
    let sname = wb.sheets.get(sheet).map(|s| s.name.as_str()).unwrap_or("Sheet1");
    format!("{sname}!{}", cell_name(row, col))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Cell;

    #[test]
    fn steps_through_nested_formula_and_short_circuits_if() {
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(5.0), formula: Some("=A1/2".into()) });
        let mut ev = FormulaEvaluator::new(&wb, 0, 0, 2, "=IF(A1>5, B1*3, 1/0)");

        let s0 = ev.current(&wb);
        assert!(!s0.done);
        let (h1, h2) = s0.highlight.unwrap();
        assert_eq!(&s0.expr[h1..h2], "A1");

        assert!(ev.step(&wb)); // A1 -> 10
        assert!(ev.step(&wb)); // 10>5 -> TRUE
        let s_b1 = ev.current(&wb);
        let (b1, b2) = s_b1.highlight.unwrap();
        assert_eq!(&s_b1.expr[b1..b2], "B1");
        assert_eq!(s_b1.step_in_target, Some((0, 0, 1)));

        // Step into B1 (=A1/2)
        assert!(ev.step_in(&wb));
        assert_eq!(ev.depth(), 2);
        assert!(ev.step(&wb)); // A1 -> 10
        assert!(ev.step(&wb)); // 10/2 -> 5
        assert!(ev.current(&wb).done);
        assert_eq!(ev.current(&wb).expr, "5");

        // Step out back to parent
        assert!(ev.step_out(&wb));
        assert_eq!(ev.depth(), 1);
        while ev.step(&wb) {}
        let done = ev.current(&wb);
        assert!(done.done);
        assert_eq!(done.expr, "15");
    }

    #[test]
    fn stepping_preserves_reference_coercion_in_aggregates() {
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("2".into()), formula: None });
        for (expr, expected) in [
            ("=SUM(A1)", "0"), ("=SUM(IF(TRUE,INDEX(A1:A2,1),0))", "0"),
            ("=LET(x,A1,SUM(x))", "0"), ("=PRODUCT(A1,3)", "3"),
            ("=SUM(IF(TRUE,\"2\",A1))", "2"),
        ] {
            let mut ev = FormulaEvaluator::new(&wb, 0, 0, 2, expr);
            while ev.step(&wb) {}
            assert_eq!(ev.current(&wb).expr, expected, "{expr}");
        }
    }

    #[test]
    fn evaluate_whole_column_references_does_not_hang_or_expand_million_cells() {
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(2.0), formula: None });
        wb.sheet_mut(0).set(2, 0, Cell { value: Value::Number(3.0), formula: None });
        wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(10.0), formula: None });
        wb.sheet_mut(0).set(1, 1, Cell { value: Value::Number(20.0), formula: None });
        wb.sheet_mut(0).set(2, 1, Cell { value: Value::Number(30.0), formula: None });

        let t0 = std::time::Instant::now();
        let mut ev1 = FormulaEvaluator::new(&wb, 0, 0, 2, "=SUM(A:A)");
        assert_eq!(ev1.current(&wb).expr, "=SUM($A:$A)");
        while ev1.step(&wb) {}
        assert!(ev1.current(&wb).done);
        assert_eq!(ev1.current(&wb).expr, "6");

        let mut ev2 = FormulaEvaluator::new(&wb, 0, 0, 3, "=SUMPRODUCT(A:A,B:B)");
        assert_eq!(ev2.current(&wb).expr, "=SUMPRODUCT($A:$A,$B:$B)");
        while ev2.step(&wb) {}
        assert!(ev2.current(&wb).done);
        assert_eq!(ev2.current(&wb).expr, "140");

        let mut ev3 = FormulaEvaluator::new(&wb, 0, 0, 4, "=A:A");
        while ev3.step(&wb) {}
        assert!(ev3.current(&wb).done);
        assert!(
            t0.elapsed().as_millis() < 2000,
            "整列公式求值必须在毫秒级完成，实际耗时 {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn piu14_eval_uses_actual_cell_position_for_row_column_implicit_and_structured() {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("Name".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("Amount".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("Item1".into()), formula: None });
        sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
        sh.set(2, 0, Cell { value: Value::Text("Item2".into()), formula: None });
        sh.set(2, 1, Cell { value: Value::Number(25.0), formula: None });
        sh.set(4, 0, Cell { value: Value::Number(55.0), formula: None }); // A5 = 55
        sh.tables.push(crate::table::Table {
            name: "Sales".into(),
            display: "Sales".into(),
            range: (0, 0, 2, 2),
            columns: vec!["Name".into(), "Amount".into(), "Double".into()],
            ..Default::default()
        });

        // C5 (row=4, col=2): ROW() -> 5, COLUMN() -> 3
        let mut ev_row = FormulaEvaluator::new(&wb, 0, 4, 2, "=ROW()");
        while ev_row.step(&wb) {}
        assert_eq!(ev_row.current(&wb).expr, "5");

        let mut ev_col = FormulaEvaluator::new(&wb, 0, 4, 2, "=COLUMN()");
        while ev_col.step(&wb) {}
        assert_eq!(ev_col.current(&wb).expr, "3");

        // C5: =@A1:A10 must intersect row 5 (A5 = 55), not A1
        let mut ev_imp = FormulaEvaluator::new(&wb, 0, 4, 2, "=@A1:A10");
        while ev_imp.step(&wb) {}
        assert_eq!(ev_imp.current(&wb).expr, "55");

        // Row 2, Col 2 (inside table row 2): =[@Amount]*2 -> 25*2 = 50
        let mut ev_tbl = FormulaEvaluator::new(&wb, 0, 2, 2, "=[@Amount]*2");
        while ev_tbl.step(&wb) {}
        assert_eq!(ev_tbl.current(&wb).expr, "50");
    }

    #[test]
    fn piu14_eval_large_array_does_not_fail_after_preview_truncation() {
        let wb = Workbook::new_blank();
        let mut ev = FormulaEvaluator::new(&wb, 0, 0, 0, "=SUM(SEQUENCE(33))");
        assert!(ev.step(&wb)); // evaluates SEQUENCE(33) into Node::Array(33, 1, 33 items)
        let mid = ev.current(&wb);
        assert!(!mid.done);
        assert!(mid.expr.contains("33×1"), "preview should show compact summary: {}", mid.expr);
        while ev.step(&wb) {}
        let done = ev.current(&wb);
        assert!(done.done);
        assert_eq!(done.expr, "561");
    }

    #[test]
    fn piu14_eval_formats_cross_sheet_ranges_once_and_handles_let_and_ref_funcs() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(crate::model::Sheet::new("Sheet2"));
        wb.sheets.push(crate::model::Sheet::new("Q1"));
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(4.0), formula: None });
        wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(8.0), formula: Some("=A1*2".into()) });
        wb.sheet_mut(1).set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        wb.sheet_mut(1).set(0, 1, Cell { value: Value::Number(2.0), formula: None });
        wb.sheet_mut(1).set(1, 0, Cell { value: Value::Number(3.0), formula: None });
        wb.sheet_mut(1).set(1, 1, Cell { value: Value::Number(4.0), formula: None });
        wb.sheet_mut(2).set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        wb.sheet_mut(2).set(1, 0, Cell { value: Value::Number(8.0), formula: None });

        // Cross-sheet range must format sheet prefix once: Sheet2!A1:B2
        let mut ev_xs = FormulaEvaluator::new(&wb, 0, 0, 2, "=SUM(Sheet2!A1:B2)");
        assert_eq!(ev_xs.current(&wb).expr, "=SUM(Sheet2!A1:B2)");
        while ev_xs.step(&wb) {}
        assert_eq!(ev_xs.current(&wb).expr, "10");

        // Ambiguous sheet name 'Q1' must stay quoted once
        let mut ev_q1 = FormulaEvaluator::new(&wb, 0, 0, 2, "=SUM('Q1'!A1:A2)");
        assert_eq!(ev_q1.current(&wb).expr, "=SUM('Q1'!A1:A2)");
        while ev_q1.step(&wb) {}
        assert_eq!(ev_q1.current(&wb).expr, "15");

        // LET with simple binding, dependent bindings, and LAMBDA binding
        let mut ev_let1 = FormulaEvaluator::new(&wb, 0, 0, 2, "=LET(x, 5, x+1)");
        while ev_let1.step(&wb) {}
        assert_eq!(ev_let1.current(&wb).expr, "6");

        let mut ev_let2 = FormulaEvaluator::new(&wb, 0, 0, 2, "=LET(x, A1+1, y, x*2, y+3)");
        while ev_let2.step(&wb) {}
        assert_eq!(ev_let2.current(&wb).expr, "13");

        let mut ev_let_lam = FormulaEvaluator::new(&wb, 0, 0, 2, "=LET(f, LAMBDA(x, x+1), f(5))");
        while ev_let_lam.step(&wb) {}
        assert_eq!(ev_let_lam.current(&wb).expr, "6");

        // Reference-taking functions must not prematurely dereference their ref arg
        let mut ev_isf = FormulaEvaluator::new(&wb, 0, 0, 2, "=ISFORMULA(B1)");
        while ev_isf.step(&wb) {}
        assert_eq!(ev_isf.current(&wb).expr, "TRUE");

        let mut ev_ft = FormulaEvaluator::new(&wb, 0, 0, 2, "=FORMULATEXT(B1)");
        while ev_ft.step(&wb) {}
        assert_eq!(ev_ft.current(&wb).expr, "\"=A1*2\"");

        let mut ev_cell = FormulaEvaluator::new(&wb, 0, 0, 2, "=CELL(\"address\", B1)");
        while ev_cell.step(&wb) {}
        assert_eq!(ev_cell.current(&wb).expr, "\"$B$1\"");

        let mut ev_sh = FormulaEvaluator::new(&wb, 0, 0, 2, "=SHEET(Sheet2!A1)");
        while ev_sh.step(&wb) {}
        assert_eq!(ev_sh.current(&wb).expr, "2");
    }

    #[test]
    fn h9_eval_steps_refuses_step_in_to_hidden_formula_on_protected_sheet() {
        let mut wb = Workbook::new_blank();
        let hidden_sid = wb.styles.intern(crate::style::CellStyle {
            hidden: true,
            ..Default::default()
        });
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None }); // A1
            sh.set(0, 1, Cell { value: Value::Number(20.0), formula: Some("=A1*2".into()) }); // B1 hidden
            sh.set_style(0, 1, hidden_sid);
            sh.set(1, 1, Cell { value: Value::Number(13.0), formula: Some("=A1+3".into()) }); // B2 visible
            sh.set(0, 2, Cell { value: Value::Number(33.0), formula: Some("=B1+B2".into()) }); // C1
            sh.protection = Some(crate::protection::SheetProtection::default());
        }
        let mut ev = FormulaEvaluator::new(&wb, 0, 0, 2, "=B1+B2");
        let s0 = ev.current(&wb);
        assert_eq!(s0.step_in_target, None, "hidden formula B1 must not expose step_in_target");
        assert!(!ev.step_in(&wb), "step_in must refuse hidden formula on protected sheet");
        assert_eq!(ev.depth(), 1);

        // Stepping evaluates B1 to its value; next redex is visible B2 which CAN be stepped into.
        assert!(ev.step(&wb));
        let s1 = ev.current(&wb);
        assert_eq!(s1.step_in_target, Some((0, 1, 1)));
        assert!(ev.step_in(&wb));
        assert_eq!(ev.depth(), 2);
        assert_eq!(ev.current(&wb).expr, "=A1+3");

        // Unprotecting allows stepping into B1 again.
        wb.sheet_mut(0).protection = None;
        let mut ev2 = FormulaEvaluator::new(&wb, 0, 0, 2, "=B1+B2");
        assert_eq!(ev2.current(&wb).step_in_target, Some((0, 0, 1)));
        assert!(ev2.step_in(&wb));
        assert_eq!(ev2.current(&wb).expr, "=A1*2");
    }
}

#[cfg(test)]
mod m5p2d_steps;
