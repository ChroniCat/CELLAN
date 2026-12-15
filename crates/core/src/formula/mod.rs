//! Excel 公式：词法、语法、求值
//!
//! 语法优先级（低 → 高），与 Excel 一致：
//!   比较(= <> < > <= >=) < 连接(&) < 加减 < 乘除 < 乘方 < 一元负号 < 百分号 < 区间(:)

mod ansi;
mod byte_text;
mod casing;
mod number_text;
mod text_positions;
mod width;
pub mod array;
mod array_prefix;
pub(crate) mod compiled;
mod scalar_batch;
mod dependency_batch;
pub(crate) mod lookup_cache;
mod conditional_index;
mod criteria_ranges;
mod func_id;
mod fxhash;
pub(crate) mod pool;

/// Initialize the persistent calculation workers before a latency-sensitive frame.
pub fn prepare_workers() {
    pool::max_workers();
}

/// Register an optional idle-time cleanup callback for persistent core pool workers
/// (for example `mi_collect(true)` when the application links `mimalloc`).
pub fn set_worker_idle_hook(hook: fn()) {
    pool::set_worker_idle_hook(hook);
}

/// Signal idle persistent core pool workers (`formula` and `data` pools) that have run
/// work to invoke the registered heap cleanup hook once so cross-thread frees are purged.
pub fn request_worker_heap_collect() {
    pool::request_worker_heap_collect();
}
#[cfg(test)]
mod performance_tests;
pub(crate) use compiled::compile_at;
pub(crate) use compiled::with_node as with_compiled_node;
pub use compiled::RuleFormulas;
pub use func_id::FuncName;
use func_id::FuncId;
use fxhash::{FxBuildHasher, FxHashMap, FxHashSet, PackedCellKey};
pub mod deps;
pub mod eval_steps;
pub mod dist;
pub mod extra;
mod grouped;
pub mod fncat;
pub mod functions;
pub mod value;

pub use value::{ErrKind, FValue};

use crate::model::{Cell, CellRef, Sheet, Workbook};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

// ---------------------------------------------------------------- AST

#[derive(Clone, Debug, PartialEq)]
pub struct RefExpr {
    /// 外部工作簿：`[1]` 或 `[预算.xlsx]` 里的那段；None 表示本簿
    pub book: Option<String>,
    pub sheet: Option<String>,
    /// 三维引用的结束表名：`Sheet1:Sheet3!A1` 的 Sheet3
    pub sheet2: Option<String>,
    pub row: i64, // 0-based
    pub col: i64,
    pub row_abs: bool,
    pub col_abs: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BinOp {
    Add,
    Sub,
    /// A final, unparenthesized addition or subtraction applies Excel's cancellation rule.
    FinalAdd,
    FinalSub,
    Mul,
    Div,
    Pow,
    Concat,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    /// 省略的实参：`VLOOKUP(x, r, 3, )` 里的空位
    Empty,
    Name(String),
    /// 限定作用域的名称：工作簿级 `[1]!TaxRate` 或工作表级 `Sheet1!Rate` / `[1]Sheet1!Rate`
    ScopedName {
        book: Option<String>,
        sheet: Option<String>,
        name: String,
    },
    Number(f64),
    Text(std::sync::Arc<str>),
    Bool(bool),
    Err(ErrKind),
    Ref(RefExpr),
    ///  spills  #：A1# 返回锚点动态数组的完整区域
    Spill(RefExpr),
    /// 隐式交集运算符 `@`：按公式所在行/列与引用区域求交
    Implicit(Box<Node>),
    Range(RefExpr, RefExpr),
    /// 动态冒号区域：`A1:INDEX(A1:A10,5)` / `INDEX(...):C5`
    DynRange(Box<Node>, Box<Node>),
    /// 空格交集运算符：`A1:C5 B2:D6`
    Intersect(Box<Node>, Box<Node>),
    /// 逗号联合运算符：`(A1:A3, C1:C3)`
    Union(Vec<Node>),
    Func(FuncName, Vec<Node>),
    Unary(bool, Box<Node>), // true = 负号
    Percent(Box<Node>),
    Binary(BinOp, Box<Node>, Box<Node>),
    /// 数组常量 {1,2;3,4}
    Array(usize, usize, Vec<crate::Value>),
}

/// Excel omits nested SUBTOTAL and AGGREGATE calls from summary references.
fn contains_summary(wb: &Workbook, sheet: usize, src: &str, row: u32, col: u32) -> bool {
    fn has_call(n: &Node) -> bool {
        match n {
            Node::Func(name, args) => {
                matches!(name.id(), FuncId::Subtotal | FuncId::Aggregate) || args.iter().any(has_call)
            }
            Node::Unary(_, n) | Node::Implicit(n) | Node::Percent(n) => has_call(n),
            Node::Binary(_, left, right)
            | Node::DynRange(left, right)
            | Node::Intersect(left, right) => has_call(left) || has_call(right),
            Node::Union(items) => items.iter().any(has_call),
            _ => false,
        }
    }
    if ![b"SUBTOTAL".as_slice(), b"AGGREGATE"].iter().any(|name| {
        src.as_bytes().windows(name.len()).any(|w| w.eq_ignore_ascii_case(name))
    }) {
        return false;
    }
    let raw = src.strip_prefix('=').unwrap_or(src);
    let expanded = if wb.sheets.iter().any(|s| !s.tables.is_empty()) && raw.contains('[') {
        crate::table::expand_structured_at(wb, sheet, Some(row), Some(col), raw)
    } else {
        None
    };
    compiled::with_shifted(expanded.as_deref().unwrap_or(raw), row, col, |node, _, _| has_call(node))
        .unwrap_or(false)
}

/// A SUMIF amount reference supplies the top-left cell. Dependency indexing and
/// evaluation share this rectangle, while export keeps the user's original formula.
pub(crate) fn sumif_amount_range(args: &[Node]) -> Option<Node> {
    let [criteria, _, amounts] = args else { return None };
    let (height, width) = match criteria {
        Node::Range(a, b) => ((a.row - b.row).abs(), (a.col - b.col).abs()),
        Node::Ref(_) => (0, 0),
        _ => return None,
    };
    let start = match amounts {
        Node::Ref(a) => a.clone(),
        Node::Range(a, b) => RefExpr { row: a.row.min(b.row), col: a.col.min(b.col), ..a.clone() },
        _ => return None,
    };
    let end = RefExpr {
        row: (start.row + height).min(1_048_575),
        col: (start.col + width).min(16_383),
        ..start.clone()
    };
    Some(Node::Range(start, end))
}

// ---------------------------------------------------------------- 词法

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(f64),
    Str(String),
    Ident(String),
    /// `[1]` / `[预算.xlsx]` 里的书名
    Book(String),
    Op(&'static str),
    LParen,
    RParen,
    LBrace,
    RBrace,
    Comma,
    Semi,
    Colon,
    Bang,
    Hash,
    At,
    Percent,
}

/// 单条公式最大允许字节数（Excel 限制 8,192 字符，留出结构化引用/整行展开余量）
const MAX_FORMULA_BYTES: usize = 65_536;
/// 语法解析最大递归嵌套层数（防止恶意深嵌套公式爆栈）
const MAX_PARSE_DEPTH: usize = 128;
/// AST 最大总高度（含二元左结合链与后缀链，确保求值/遍历/析构不超主线程栈）
const MAX_AST_HEIGHT: usize = 256;
/// 扁平二元链最大项数（支持 Excel 8,192 字符及 65,536 字节内所有长公式如 4,096 项连加，保持 O(1) 栈深度）
const MAX_BINARY_CHAIN: usize = 16_384;

#[inline]
fn binop_to_code(op: BinOp) -> f64 {
    match op {
        BinOp::Add => 0.0,
        BinOp::Sub => 1.0,
        BinOp::FinalAdd => 2.0,
        BinOp::FinalSub => 3.0,
        BinOp::Mul => 4.0,
        BinOp::Div => 5.0,
        BinOp::Pow => 6.0,
        BinOp::Concat => 7.0,
        BinOp::Eq => 8.0,
        BinOp::Ne => 9.0,
        BinOp::Lt => 10.0,
        BinOp::Le => 11.0,
        BinOp::Gt => 12.0,
        BinOp::Ge => 13.0,
    }
}

#[inline]
fn binop_from_node(node: &Node) -> Option<BinOp> {
    let Node::Number(n) = node else { return None };
    match *n as u8 {
        0 => Some(BinOp::Add),
        1 => Some(BinOp::Sub),
        2 => Some(BinOp::FinalAdd),
        3 => Some(BinOp::FinalSub),
        4 => Some(BinOp::Mul),
        5 => Some(BinOp::Div),
        6 => Some(BinOp::Pow),
        7 => Some(BinOp::Concat),
        8 => Some(BinOp::Eq),
        9 => Some(BinOp::Ne),
        10 => Some(BinOp::Lt),
        11 => Some(BinOp::Le),
        12 => Some(BinOp::Gt),
        13 => Some(BinOp::Ge),
        _ => None,
    }
}
/// 动态数组与区域物化上限（遵循 Excel 行列边界并防 OOM）
pub(super) const MAX_ARRAY_ROWS: usize = 1_048_576;
pub(super) const MAX_ARRAY_COLS: usize = 16_384;
pub(super) const MAX_ARRAY_CELLS: usize = 16_000_000;
/// LAMBDA 调用栈槽位上限（与 Excel 一致）
const MAX_LAMBDA_SLOTS: usize = 1024;

pub(super) fn checked_array_len(rows: usize, cols: usize, max_cells: usize) -> Result<usize, ErrKind> {
    if rows == 0 || cols == 0 || rows > MAX_ARRAY_ROWS || cols > MAX_ARRAY_COLS {
        return Err(ErrKind::Num);
    }
    let total = rows.checked_mul(cols).ok_or(ErrKind::Num)?;
    if total > max_cells {
        return Err(ErrKind::Num);
    }
    Ok(total)
}

fn lex(src: &str) -> Result<Vec<Tok>, ErrKind> {
    if src.len() > MAX_FORMULA_BYTES {
        return Err(ErrKind::Value);
    }
    let bytes = src.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::with_capacity((bytes.len() / 3).max(4));
    while i < bytes.len() {
        let b0 = bytes[i];
        match b0 {
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b'(' => {
                out.push(Tok::LParen);
                i += 1;
            }
            b')' => {
                out.push(Tok::RParen);
                i += 1;
            }
            b',' => {
                out.push(Tok::Comma);
                i += 1;
            }
            b'{' => {
                out.push(Tok::LBrace);
                i += 1;
            }
            b'}' => {
                out.push(Tok::RBrace);
                i += 1;
            }
            b';' => {
                out.push(Tok::Semi);
                i += 1;
            }
            b':' => {
                out.push(Tok::Colon);
                i += 1;
            }
            b'!' => {
                out.push(Tok::Bang);
                i += 1;
            }
            b'[' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b']' {
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err(ErrKind::Value);
                }
                let name = src[start..i].to_string();
                i += 1;
                out.push(Tok::Book(name));
            }
            b'\'' => {
                i += 1;
                let start = i;
                let mut escaped = false;
                loop {
                    if i >= bytes.len() {
                        return Err(ErrKind::Value);
                    }
                    if bytes[i] == b'\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            escaped = true;
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                let raw = &src[start..i];
                i += 1;
                let name = if escaped {
                    raw.replace("''", "'")
                } else {
                    raw.to_string()
                };
                out.push(Tok::Ident(name));
            }
            b'@' => {
                out.push(Tok::At);
                i += 1;
            }
            b'%' => {
                out.push(Tok::Percent);
                i += 1;
            }
            b'"' => {
                i += 1;
                let start = i;
                let mut escaped = false;
                loop {
                    if i >= bytes.len() {
                        return Err(ErrKind::Value);
                    }
                    if bytes[i] == b'"' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                            escaped = true;
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                let raw = &src[start..i];
                i += 1;
                let s = if escaped {
                    raw.replace("\"\"", "\"")
                } else {
                    raw.to_string()
                };
                out.push(Tok::Str(s));
            }
            b'<' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    out.push(Tok::Op("<="));
                    i += 2;
                } else if i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                    out.push(Tok::Op("<>"));
                    i += 2;
                } else {
                    out.push(Tok::Op("<"));
                    i += 1;
                }
            }
            b'>' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    out.push(Tok::Op(">="));
                    i += 2;
                } else {
                    out.push(Tok::Op(">"));
                    i += 1;
                }
            }
            b'=' => {
                out.push(Tok::Op("="));
                i += 1;
            }
            b'+' | b'-' | b'*' | b'/' | b'^' | b'&' => {
                let s = match b0 {
                    b'+' => "+",
                    b'-' => "-",
                    b'*' => "*",
                    b'/' => "/",
                    b'^' => "^",
                    _ => "&",
                };
                out.push(Tok::Op(s));
                i += 1;
            }
            b'#' => {
                let start = i;
                i += 1;
                while i < bytes.len() {
                    let b = bytes[i];
                    if b == b'/' {
                        // Only `#DIV/0!` and `#N/A` contain `/`; otherwise `#` is the spill operator (e.g. `=A1#/2`).
                        let prefix = &src[start..i];
                        if prefix.eq_ignore_ascii_case("#DIV") || prefix.eq_ignore_ascii_case("#N") {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    if b.is_ascii_alphanumeric() || matches!(b, b'!' | b'_' | b'?') {
                        i += 1;
                        if matches!(b, b'!' | b'?') {
                            break;
                        }
                    } else if b >= 0x80 {
                        let ch = src[i..].chars().next().unwrap();
                        if ch.is_alphanumeric() {
                            i += ch.len_utf8();
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                let lit = &src[start..i];
                if lit == "#" {
                    out.push(Tok::Hash);
                    continue;
                }
                let e = match lit.to_ascii_uppercase().as_str() {
                    "#NULL!" => ErrKind::Null,
                    "#DIV/0!" => ErrKind::Div0,
                    "#VALUE!" => ErrKind::Value,
                    "#REF!" => ErrKind::Ref,
                    "#NAME?" => ErrKind::Name,
                    "#NUM!" => ErrKind::Num,
                    "#N/A" => ErrKind::Na,
                    "#SPILL!" => ErrKind::Spill,
                    "#CALC!" => ErrKind::Calc,
                    "#FIELD!" => ErrKind::Field,
                    _ => return Err(ErrKind::Name),
                };
                out.push(Tok::Ident(format!("\u{0}ERR{}=", e as u8)));
            }
            _ => {
                if b0.is_ascii_digit() || (b0 == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)) {
                    let start = i;
                    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                        i += 1;
                    }
                    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                        let save = i;
                        i += 1;
                        if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                            i += 1;
                        }
                        if i < bytes.len() && bytes[i].is_ascii_digit() {
                            while i < bytes.len() && bytes[i].is_ascii_digit() {
                                i += 1;
                            }
                        } else {
                            i = save;
                        }
                    }
                    out.push(Tok::Num(src[start..i].parse().map_err(|_| ErrKind::Value)?));
                } else {
                    let ch0 = if b0 < 0x80 {
                        b0 as char
                    } else {
                        src[i..].chars().next().ok_or(ErrKind::Value)?
                    };
                    if ch0.is_alphabetic() || matches!(ch0, '_' | '$' | '\\') {
                        let start = i;
                        i += ch0.len_utf8();
                        while i < bytes.len() {
                            let nb = bytes[i];
                            if nb < 0x80 {
                                if nb.is_ascii_alphanumeric() || matches!(nb, b'_' | b'.' | b'$' | b'\\') {
                                    i += 1;
                                } else {
                                    break;
                                }
                            } else {
                                let ch = src[i..].chars().next().unwrap();
                                if ch.is_alphanumeric() {
                                    i += ch.len_utf8();
                                } else {
                                    break;
                                }
                            }
                        }
                        out.push(Tok::Ident(src[start..i].to_string()));
                    } else {
                        return Err(ErrKind::Value);
                    }
                }
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- 语法

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    depth: usize,
}

impl Parser {
    fn enter(&mut self) -> Result<(), ErrKind> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(ErrKind::Value);
        }
        self.depth += 1;
        Ok(())
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }
    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).cloned();
        self.pos += 1;
        t
    }
    /// 判断下一个 token 是否开始空格交集运算符右侧引用（如 `A1:C5 B2:D6`、`A1:C3 INDEX(...)`、`(D1:D3) (D2:D3)`）
    fn starts_intersection_rhs(&self) -> bool {
        match self.peek() {
            Some(Tok::Ident(name)) => {
                if decode_err_ident(name).is_some() {
                    return false;
                }
                if (name.eq_ignore_ascii_case("TRUE") || name.eq_ignore_ascii_case("FALSE"))
                    && !matches!(self.toks.get(self.pos + 1), Some(Tok::Bang | Tok::Colon))
                {
                    return false;
                }
                true
            }
            Some(Tok::Book(_)) | Some(Tok::LParen) => true,
            _ => false,
        }
    }

    fn is_3d_sheet_colon(&self) -> bool {
        matches!(self.peek(), Some(Tok::Colon))
            && matches!(self.toks.get(self.pos + 1), Some(Tok::Ident(_)))
            && matches!(self.toks.get(self.pos + 2), Some(Tok::Bang))
    }

    fn eat(&mut self, t: &Tok) -> bool {
        if self.peek() == Some(t) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_expr(&mut self) -> Result<Node, ErrKind> {
        self.enter()?;
        let res = self.parse_cmp();
        self.leave();
        res
    }

    /// Unwinds a left-associative `Node::Binary` spine of `steps` hops into a flat
    /// `[term0, op1, term1, ...]` list so long binary chains (e.g. 4,096 `+` terms)
    /// stay O(1) AST depth for evaluation, dependency walking, cloning, and drop.
    fn flatten_left_binary_chain(mut node: Node, steps: usize) -> Vec<Node> {
        let mut pairs: Vec<(BinOp, Node)> = Vec::with_capacity(steps);
        for _ in 0..steps {
            match node {
                Node::Binary(op, l, r) => {
                    pairs.push((op, *r));
                    node = *l;
                }
                other => {
                    node = other;
                    break;
                }
            }
        }
        let mut flat = Vec::with_capacity(1 + pairs.len() * 2 + 16);
        flat.push(node);
        for (op, rhs) in pairs.into_iter().rev() {
            flat.push(Node::Number(binop_to_code(op)));
            flat.push(rhs);
        }
        flat
    }

    fn parse_cmp(&mut self) -> Result<Node, ErrKind> {
        let mut left = self.parse_concat()?;
        let mut chain = 0usize;
        let mut flat: Option<Vec<Node>> = None;
        loop {
            let op = match self.peek() {
                Some(Tok::Op("=")) => BinOp::Eq,
                Some(Tok::Op("<>")) => BinOp::Ne,
                Some(Tok::Op("<")) => BinOp::Lt,
                Some(Tok::Op("<=")) => BinOp::Le,
                Some(Tok::Op(">")) => BinOp::Gt,
                Some(Tok::Op(">=")) => BinOp::Ge,
                _ => break,
            };
            chain += 1;
            if chain > MAX_BINARY_CHAIN {
                return Err(ErrKind::Value);
            }
            self.pos += 1;
            let right = self.parse_concat()?;
            if let Some(items) = &mut flat {
                items.push(Node::Number(binop_to_code(op)));
                items.push(right);
            } else if self.depth + chain > MAX_AST_HEIGHT {
                let mut items = Self::flatten_left_binary_chain(
                    std::mem::replace(&mut left, Node::Empty),
                    chain - 1,
                );
                items.push(Node::Number(binop_to_code(op)));
                items.push(right);
                flat = Some(items);
            } else {
                left = Node::Binary(op, Box::new(left), Box::new(right));
            }
        }
        Ok(match flat {
            Some(items) => Node::Func(FuncName::from_id(FuncId::InternalBinChain), items),
            None => left,
        })
    }

    fn parse_concat(&mut self) -> Result<Node, ErrKind> {
        let mut left = self.parse_add()?;
        let mut chain = 0usize;
        let mut flat: Option<Vec<Node>> = None;
        while matches!(self.peek(), Some(Tok::Op("&"))) {
            chain += 1;
            if chain > MAX_BINARY_CHAIN {
                return Err(ErrKind::Value);
            }
            self.pos += 1;
            let right = self.parse_add()?;
            if let Some(items) = &mut flat {
                items.push(Node::Number(binop_to_code(BinOp::Concat)));
                items.push(right);
            } else if self.depth + chain > MAX_AST_HEIGHT {
                let mut items = Self::flatten_left_binary_chain(
                    std::mem::replace(&mut left, Node::Empty),
                    chain - 1,
                );
                items.push(Node::Number(binop_to_code(BinOp::Concat)));
                items.push(right);
                flat = Some(items);
            } else {
                left = Node::Binary(BinOp::Concat, Box::new(left), Box::new(right));
            }
        }
        Ok(match flat {
            Some(items) => Node::Func(FuncName::from_id(FuncId::InternalBinChain), items),
            None => left,
        })
    }

    fn parse_add(&mut self) -> Result<Node, ErrKind> {
        let starts_formula = self.pos == 0;
        let mut left = self.parse_mul()?;
        let mut chain = 0usize;
        let mut flat: Option<Vec<Node>> = None;
        loop {
            let op = match self.peek() {
                Some(Tok::Op("+")) => BinOp::Add,
                Some(Tok::Op("-")) => BinOp::Sub,
                _ => break,
            };
            chain += 1;
            if chain > MAX_BINARY_CHAIN {
                return Err(ErrKind::Value);
            }
            self.pos += 1;
            let right = self.parse_mul()?;
            let op = if starts_formula && self.depth == 1 && self.pos == self.toks.len() {
                if op == BinOp::Add { BinOp::FinalAdd } else { BinOp::FinalSub }
            } else {
                op
            };
            if let Some(items) = &mut flat {
                items.push(Node::Number(binop_to_code(op)));
                items.push(right);
            } else if self.depth + chain > MAX_AST_HEIGHT {
                let mut items = Self::flatten_left_binary_chain(
                    std::mem::replace(&mut left, Node::Empty),
                    chain - 1,
                );
                items.push(Node::Number(binop_to_code(op)));
                items.push(right);
                flat = Some(items);
            } else {
                left = Node::Binary(op, Box::new(left), Box::new(right));
            }
        }
        Ok(match flat {
            Some(items) => Node::Func(FuncName::from_id(FuncId::InternalBinChain), items),
            None => left,
        })
    }

    fn parse_mul(&mut self) -> Result<Node, ErrKind> {
        let mut left = self.parse_pow()?;
        let mut chain = 0usize;
        let mut flat: Option<Vec<Node>> = None;
        loop {
            let op = match self.peek() {
                Some(Tok::Op("*")) => BinOp::Mul,
                Some(Tok::Op("/")) => BinOp::Div,
                _ => break,
            };
            chain += 1;
            if chain > MAX_BINARY_CHAIN {
                return Err(ErrKind::Value);
            }
            self.pos += 1;
            let right = self.parse_pow()?;
            if let Some(items) = &mut flat {
                items.push(Node::Number(binop_to_code(op)));
                items.push(right);
            } else if self.depth + chain > MAX_AST_HEIGHT {
                let mut items = Self::flatten_left_binary_chain(
                    std::mem::replace(&mut left, Node::Empty),
                    chain - 1,
                );
                items.push(Node::Number(binop_to_code(op)));
                items.push(right);
                flat = Some(items);
            } else {
                left = Node::Binary(op, Box::new(left), Box::new(right));
            }
        }
        Ok(match flat {
            Some(items) => Node::Func(FuncName::from_id(FuncId::InternalBinChain), items),
            None => left,
        })
    }

    fn parse_pow(&mut self) -> Result<Node, ErrKind> {
        let mut left = self.parse_unary()?;
        let mut chain = 0usize;
        let mut flat: Option<Vec<Node>> = None;
        while matches!(self.peek(), Some(Tok::Op("^"))) {
            chain += 1;
            if chain > MAX_BINARY_CHAIN {
                return Err(ErrKind::Value);
            }
            self.pos += 1;
            let right = self.parse_unary()?;
            if let Some(items) = &mut flat {
                items.push(Node::Number(binop_to_code(BinOp::Pow)));
                items.push(right);
            } else if self.depth + chain > MAX_AST_HEIGHT {
                let mut items = Self::flatten_left_binary_chain(
                    std::mem::replace(&mut left, Node::Empty),
                    chain - 1,
                );
                items.push(Node::Number(binop_to_code(BinOp::Pow)));
                items.push(right);
                flat = Some(items);
            } else {
                left = Node::Binary(BinOp::Pow, Box::new(left), Box::new(right));
            }
        }
        Ok(match flat {
            Some(items) => Node::Func(FuncName::from_id(FuncId::InternalBinChain), items),
            None => left,
        })
    }

    fn parse_postfix(&mut self) -> Result<Node, ErrKind> {
        let mut node = self.parse_primary()?;
        let mut postfix_chain = 0usize;
        // A LAMBDA returned by an expression or a sheet-qualified name can be called directly.
        // Exclude ref-returning built-ins (INDEX/OFFSET/INDIRECT/XLOOKUP) so `INDEX(...) (B1:B3)` parses as intersection.
        let can_direct_call = match &node {
            Node::Func(fname, _) => !matches!(
                fname.id(),
                FuncId::Index | FuncId::Offset | FuncId::Indirect | FuncId::XLookup
            ),
            Node::ScopedName { book: None, .. } => true,
            _ => false,
        };
        if can_direct_call {
            while self.eat(&Tok::LParen) {
                postfix_chain += 1;
                if self.depth + postfix_chain > MAX_AST_HEIGHT {
                    return Err(ErrKind::Value);
                }
                let mut call = vec![node];
                if !self.eat(&Tok::RParen) {
                    loop {
                        if matches!(self.peek(), Some(Tok::Comma)) {
                            call.push(Node::Empty);
                        } else if matches!(self.peek(), Some(Tok::RParen)) {
                            call.push(Node::Empty);
                            self.pos += 1;
                            break;
                        } else {
                            call.push(self.parse_expr()?);
                        }
                        if self.eat(&Tok::Comma) {
                            continue;
                        }
                        if self.eat(&Tok::RParen) {
                            break;
                        }
                        return Err(ErrKind::Value);
                    }
                }
                node = Node::Func(FuncName::from_id(FuncId::InternalCall), call);
            }
        }
        // 动态冒号运算符：`INDEX(A1:A10,2):C5` / `OFFSET(A1,1,0):B5` / `A1:INDEX(...)` / `A1#:B5`
        while self.eat(&Tok::Colon) {
            postfix_chain += 1;
            if self.depth + postfix_chain > MAX_AST_HEIGHT {
                return Err(ErrKind::Value);
            }
            let rhs = self.parse_primary()?;
            node = Node::DynRange(Box::new(node), Box::new(rhs));
        }
        // 空格交集运算符：`A1:C5 B2:D6` / `RowName ColName` / `E1# E2:E5` / `A1:C3 INDEX(...)` / `(D1:D3) (D2:D3)`
        if matches!(
            node,
            Node::Ref(_)
                | Node::Range(..)
                | Node::DynRange(..)
                | Node::Spill(_)
                | Node::Name(_)
                | Node::ScopedName { .. }
                | Node::Func(..)
                | Node::Union(_)
        ) {
            while self.starts_intersection_rhs() {
                postfix_chain += 1;
                if self.depth + postfix_chain > MAX_AST_HEIGHT {
                    return Err(ErrKind::Value);
                }
                let mut rhs = self.parse_primary()?;
                while self.eat(&Tok::Colon) {
                    postfix_chain += 1;
                    if self.depth + postfix_chain > MAX_AST_HEIGHT {
                        return Err(ErrKind::Value);
                    }
                    let tail = self.parse_primary()?;
                    rhs = Node::DynRange(Box::new(rhs), Box::new(tail));
                }
                node = Node::Intersect(Box::new(node), Box::new(rhs));
            }
        }
        Ok(node)
    }

    fn parse_unary(&mut self) -> Result<Node, ErrKind> {
        self.enter()?;
        let res = (|| -> Result<Node, ErrKind> {
            if matches!(self.peek(), Some(Tok::Op("-"))) {
                self.pos += 1;
                let e = self.parse_unary()?;
                return Ok(Node::Unary(true, Box::new(e)));
            }
            if matches!(self.peek(), Some(Tok::Op("+"))) {
                self.pos += 1;
                return self.parse_unary();
            }
            let mut node = if self.eat(&Tok::At) {
                // `@` binds tighter than trailing `%` so `@A1:A5%` intersects before `/100`.
                let inner = if matches!(self.peek(), Some(Tok::Op("-") | Tok::Op("+") | Tok::At)) {
                    self.parse_unary()?
                } else {
                    self.parse_postfix()?
                };
                Node::Implicit(Box::new(inner))
            } else {
                self.parse_postfix()?
            };
            let mut pct_chain = 0usize;
            while matches!(self.peek(), Some(Tok::Percent)) {
                pct_chain += 1;
                if self.depth + pct_chain > MAX_AST_HEIGHT {
                    return Err(ErrKind::Value);
                }
                self.pos += 1;
                node = Node::Percent(Box::new(node));
            }
            Ok(node)
        })();
        self.leave();
        res
    }

    fn parse_primary(&mut self) -> Result<Node, ErrKind> {
        match self.next() {
            Some(Tok::Num(n)) => Ok(Node::Number(n)),
            Some(Tok::Str(s)) => Ok(Node::Text(s.into())),
            Some(Tok::LParen) => {
                let e = self.parse_expr()?;
                if self.eat(&Tok::Comma) {
                    // 逗号联合运算符：`(A1:A3, C1:C3)`
                    let mut items = vec![e];
                    loop {
                        items.push(self.parse_expr()?);
                        if self.eat(&Tok::RParen) {
                            break;
                        }
                        if !self.eat(&Tok::Comma) {
                            return Err(ErrKind::Value);
                        }
                    }
                    return Ok(Node::Union(items));
                }
                if !self.eat(&Tok::RParen) {
                    return Err(ErrKind::Value);
                }
                Ok(e)
            }
            Some(Tok::LBrace) => {
                let mut rows: Vec<Vec<crate::Value>> = vec![Vec::new()];
                loop {
                    let v = match self.next() {
                        Some(Tok::Num(n)) => FValue::number(n),
                        Some(Tok::Str(s)) => FValue::Text(s.into()),
                        Some(Tok::Op("-")) => match self.next() {
                            Some(Tok::Num(n)) => FValue::number(-n),
                            _ => return Err(ErrKind::Value),
                        },
                        Some(Tok::Op("+")) => match self.next() {
                            Some(Tok::Num(n)) => FValue::number(n),
                            _ => return Err(ErrKind::Value),
                        },
                        Some(Tok::Ident(id)) if id.eq_ignore_ascii_case("TRUE") => FValue::Bool(true),
                        Some(Tok::Ident(id)) if id.eq_ignore_ascii_case("FALSE") => FValue::Bool(false),
                        // 数组常量里的错误字面量：`{1;#N/A}` / `{#CALC!;#SPILL!}`
                        Some(Tok::Ident(id)) if id.starts_with('\u{0}') => {
                            let e = decode_err_ident(&id).ok_or(ErrKind::Name)?;
                            FValue::Error(e)
                        }
                        _ => return Err(ErrKind::Value),
                    };
                    rows.last_mut().unwrap().push(from_fvalue(&v));
                    match self.next() {
                        Some(Tok::Comma) => continue,
                        Some(Tok::Semi) => {
                            rows.push(Vec::new());
                            continue;
                        }
                        Some(Tok::RBrace) => break,
                        _ => return Err(ErrKind::Value),
                    }
                }
                let cols = rows.first().map(|r| r.len()).unwrap_or(0);
                if cols == 0 || rows.iter().any(|r| r.len() != cols) {
                    return Err(ErrKind::Value);
                }
                let nrows = rows.len();
                let mut data = Vec::with_capacity(nrows * cols);
                for row in rows {
                    data.extend(row);
                }
                Ok(Node::Array(nrows, cols, data))
            }
            Some(Tok::Book(book)) => {
                // [1]!TaxRate（外部工作簿级命名范围）
                if self.eat(&Tok::Bang) {
                    return self.parse_bang_target(Some(book), String::new(), None);
                }
                // [1]预算!A1 / [1]First:Third!A1 / [1]'First 1':'Third 3'!A1:B2 / [1]Sheet1!LocalName
                let Some(Tok::Ident(sheet)) = self.next() else {
                    return Err(ErrKind::Ref);
                };
                if self.eat(&Tok::Colon) {
                    let Some(Tok::Ident(end_sheet)) = self.next() else {
                        return Err(ErrKind::Ref);
                    };
                    if !self.eat(&Tok::Bang) {
                        return Err(ErrKind::Ref);
                    }
                    return self.parse_bang_target(Some(book), sheet, Some(end_sheet));
                }
                if !self.eat(&Tok::Bang) {
                    return Err(ErrKind::Ref);
                }
                if let Some((first, last)) = sheet.split_once(':') {
                    if first.is_empty() || last.is_empty() {
                        return Err(ErrKind::Ref);
                    }
                    return self.parse_bang_target(
                        Some(book),
                        first.to_string(),
                        Some(last.to_string()),
                    );
                }
                return self.parse_bang_target(Some(book), sheet, None);
            }
            Some(Tok::Ident(name)) => {
                // 错误字面量
                if let Some(e) = decode_err_ident(&name) {
                    return Ok(Node::Err(e));
                }
                // 函数调用
                if matches!(self.peek(), Some(Tok::LParen)) {
                    self.pos += 1;
                    let mut args = Vec::new();
                    if !self.eat(&Tok::RParen) {
                        loop {
                            // 允许省略参数（如 IF(A1,,1)）
                            if matches!(self.peek(), Some(Tok::Comma)) {
                                args.push(Node::Empty);
                            } else if matches!(self.peek(), Some(Tok::RParen)) {
                                // 末尾省略：VLOOKUP(x, r, 3, )
                                args.push(Node::Empty);
                                self.pos += 1;
                                break;
                            } else {
                                args.push(self.parse_expr()?);
                            }
                            if self.eat(&Tok::Comma) {
                                continue;
                            }
                            if self.eat(&Tok::RParen) {
                                break;
                            }
                            return Err(ErrKind::Value);
                        }
                    }
                    return Ok(Node::Func(FuncName::from_raw(&name), args));
                }
                // TRUE / FALSE（若后接 `!` 或 `:Sheet!` 则为工作表名 `'TRUE'!A1` / `'FALSE'!A1`）
                if !matches!(self.peek(), Some(Tok::Bang)) && !self.is_3d_sheet_colon() {
                    let up = name.to_ascii_uppercase();
                    if up == "TRUE" {
                        return Ok(Node::Bool(true));
                    }
                    if up == "FALSE" {
                        return Ok(Node::Bool(false));
                    }
                }
                // 区域引用
                self.parse_ref_from(name)
            }
            _ => Err(ErrKind::Value),
        }
    }

    fn parse_bang_target(
        &mut self,
        book: Option<String>,
        sheet: String,
        sheet2: Option<String>,
    ) -> Result<Node, ErrKind> {
        let Some(Tok::Ident(target)) = self.next() else {
            return Err(ErrKind::Ref);
        };
        if let Some(e) = decode_err_ident(&target) {
            if self.eat(&Tok::Colon) {
                let _ = self.next();
            }
            return Ok(Node::Err(e));
        }
        if sheet.is_empty() {
            if book.is_some() {
                return Ok(Node::ScopedName {
                    book,
                    sheet: None,
                    name: target,
                });
            }
            return Err(ErrKind::Ref);
        }
        let mut start = match parse_a1(&target) {
            Some(r) => r,
            None if sheet2.is_none() => {
                return Ok(Node::ScopedName {
                    book,
                    sheet: Some(sheet),
                    name: target,
                });
            }
            None => return Err(ErrKind::Ref),
        };
        start.book = book;
        start.sheet = Some(sheet);
        start.sheet2 = sheet2;
        if self.eat(&Tok::Colon) {
            let is_dyn_or_qualified_rhs = match self.peek() {
                Some(Tok::Ident(id)) => {
                    matches!(self.toks.get(self.pos + 1), Some(Tok::LParen | Tok::Bang))
                        || (decode_err_ident(id).is_none() && parse_a1(id).is_none())
                }
                Some(Tok::LParen | Tok::Book(_)) => true,
                _ => false,
            };
            if is_dyn_or_qualified_rhs {
                let rhs = self.parse_primary()?;
                if let Node::Err(e) = rhs {
                    return Ok(Node::Err(e));
                }
                if let Node::Ref(end) = rhs {
                    let same_ci = |a: &Option<String>, b: &Option<String>| match (a, b) {
                        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
                        (None, None) => true,
                        _ => false,
                    };
                    if same_ci(&start.book, &end.book)
                        && same_ci(&start.sheet, &end.sheet)
                        && same_ci(&start.sheet2, &end.sheet2)
                    {
                        return Ok(Node::Range(start, end));
                    }
                    return Err(ErrKind::Ref);
                }
                return Ok(Node::DynRange(Box::new(Node::Ref(start)), Box::new(rhs)));
            }
            let Some(Tok::Ident(cell2)) = self.next() else {
                return Err(ErrKind::Ref);
            };
            if let Some(e) = decode_err_ident(&cell2) {
                return Ok(Node::Err(e));
            }
            let mut end = parse_a1(&cell2).ok_or(ErrKind::Ref)?;
            end.book = start.book.clone();
            end.sheet = start.sheet.clone();
            end.sheet2 = start.sheet2.clone();
            return Ok(Node::Range(start, end));
        }
        if self.eat(&Tok::Hash) {
            return Ok(Node::Spill(start));
        }
        Ok(Node::Ref(start))
    }

    /// name 可能是 "A1"、"$A$1"、"Sheet1"（后面跟 !）或 `'[1]First:Third'`
    fn parse_ref_from(&mut self, name: String) -> Result<Node, ErrKind> {
        // 三维引用：Sheet1:Sheet3!A1 / Sheet1:Sheet3!A1:B2 / '[1]First 1':'Third 3'!A1。
        // 必须在普通 A1 区域的冒号分支之前识别，否则 Sheet3! 会被当成
        // 普通单元格区域的一部分。
        if self.peek() == Some(&Tok::Colon) && parse_a1(&name).is_none() {
            if let (Some(Tok::Ident(end_sheet)), Some(Tok::Bang)) =
                (self.toks.get(self.pos + 1).cloned(), self.toks.get(self.pos + 2))
            {
                self.pos += 3; // ':' end_sheet '!'
                let (book, first_sheet) = split_book_sheet(&name);
                return self.parse_bang_target(book, first_sheet, Some(end_sheet));
            }
        }
        // 带 ! 限定符的引用：本簿表/三维、外部工作簿单表/三维、作用域限定名称。
        if matches!(self.peek(), Some(Tok::Bang)) {
            self.pos += 1;
            let (book, sheet) = split_book_sheet(&name);
            if let Some((first, last)) = sheet.split_once(':') {
                if first.is_empty() || last.is_empty() {
                    return Err(ErrKind::Ref);
                }
                return self.parse_bang_target(book, first.to_owned(), Some(last.to_owned()));
            }
            return self.parse_bang_target(book, sheet, None);
        }

        let start = match parse_a1(&name) {
            Some(r) => r,
            // 不是 A1 形式的标识符 → 当作名字（LET 绑定或未定义名称）
            None => return Ok(Node::Name(name.to_ascii_uppercase())),
        };
        if self.eat(&Tok::Colon) {
            // 动态冒号：`A1:INDEX(A1:A10,5)` / `A1:OFFSET(...)` / `A1:INDIRECT(...)` / `A1:Sheet1!B5`
            let is_dyn_rhs = match self.peek() {
                Some(Tok::Ident(id)) => {
                    matches!(self.toks.get(self.pos + 1), Some(Tok::LParen | Tok::Bang))
                        || (decode_err_ident(id).is_none() && parse_a1(id).is_none())
                }
                Some(Tok::LParen | Tok::Book(_)) => true,
                _ => false,
            };
            if is_dyn_rhs {
                let rhs = self.parse_primary()?;
                return Ok(Node::DynRange(Box::new(Node::Ref(start)), Box::new(rhs)));
            }
            let Some(Tok::Ident(cell2)) = self.next() else {
                return Err(ErrKind::Ref);
            };
            if let Some(e) = decode_err_ident(&cell2) {
                return Ok(Node::Err(e));
            }
            let end = parse_a1(&cell2).ok_or(ErrKind::Ref)?;
            return Ok(Node::Range(start, end));
        }
        if self.eat(&Tok::Hash) {
            return Ok(Node::Spill(start));
        }
        Ok(Node::Ref(start))
    }
}

fn decode_err_ident(name: &str) -> Option<ErrKind> {
    let code = name.strip_prefix("\u{0}ERR")?.trim_end_matches('=').parse::<u8>().ok()?;
    Some(match code {
        0 => ErrKind::Null,
        1 => ErrKind::Div0,
        2 => ErrKind::Value,
        3 => ErrKind::Ref,
        4 => ErrKind::Name,
        5 => ErrKind::Num,
        6 => ErrKind::Na,
        7 => ErrKind::Circular,
        8 => ErrKind::Spill,
        9 => ErrKind::Calc,
        10 => ErrKind::Field,
        _ => ErrKind::Na,
    })
}

/// `'[预算.xlsx]Sheet1'` → `(Some("预算.xlsx"), "Sheet1")`；`'[1]'` → `(Some("1"), "")`；没有书名就原样返回
fn split_book_sheet(name: &str) -> (Option<String>, String) {
    if let Some(close) = name.rfind(']') {
        if let Some(open) = name[..close].rfind('[') {
            let book = name[open + 1..close].to_string();
            let sheet = name[close + 1..].to_string();
            if !book.is_empty() {
                return (Some(book), sheet);
            }
        }
    }
    (None, name.to_string())
}

/// "A1" / "$B$12" → RefExpr
pub fn parse_a1(s: &str) -> Option<RefExpr> {
    let bytes = s.as_bytes();
    let col_abs = bytes.first() == Some(&b'$');
    let mut i = usize::from(col_abs);
    let mut col = 0_i64;
    let mut letter_count = 0usize;
    while let Some(c) = bytes.get(i).filter(|c| c.is_ascii_alphabetic()) {
        letter_count += 1;
        if letter_count > 3 {
            return None;
        }
        col = col.checked_mul(26)?.checked_add((c.to_ascii_uppercase() - b'A' + 1) as i64)?;
        i += 1;
    }
    if col == 0 { return None; }
    let col = col - 1;
    if col > 16_383 { return None; }
    let row_abs = bytes.get(i) == Some(&b'$');
    i += usize::from(row_abs);
    if !bytes.get(i)?.is_ascii_digit() { return None; }
    let row = s[i..].parse::<i64>().ok()?.checked_sub(1)?;
    if !(0..=1_048_575).contains(&row) { return None; }
    Some(RefExpr { book: None, sheet: None, sheet2: None, row, col, row_abs, col_abs })
}

// ---------------------------------------------------------------- 求值

thread_local! {
    /// 本线程这一轮重算里遇到过循环引用的格子
    static CYCLE_CELLS: std::cell::RefCell<HashSet<(usize, u32, u32)>> =
        std::cell::RefCell::new(HashSet::new());
}

/// 取走并清空本轮记录的循环引用格子
pub fn take_cycle_cells() -> HashSet<(usize, u32, u32)> {
    CYCLE_CELLS.with(|c| std::mem::take(&mut *c.borrow_mut()))
}

fn normalize_excel_path_str(path: &std::path::Path) -> std::borrow::Cow<'_, str> {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        std::borrow::Cow::Owned(format!(r"\\{rest}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        std::borrow::Cow::Owned(rest.to_string())
    } else {
        raw
    }
}

fn format_excel_directory(path: &std::path::Path) -> String {
    let clean = normalize_excel_path_str(path);
    let clean_path = std::path::Path::new(clean.as_ref());
    let Some(parent) = clean_path.parent() else {
        return String::new();
    };
    let dir = parent.to_string_lossy();
    if dir.is_empty() {
        return String::new();
    }
    if dir.ends_with('\\') || dir.ends_with('/') {
        dir.into_owned()
    } else {
        let sep = if dir.contains('/') && !dir.contains('\\') {
            '/'
        } else {
            '\\'
        };
        format!("{dir}{sep}")
    }
}

fn format_excel_cell_filename(path: &std::path::Path, sheet_name: &str) -> String {
    let clean = normalize_excel_path_str(path);
    let clean_path = std::path::Path::new(clean.as_ref());
    let Some(file_name) = clean_path.file_name().map(|s| s.to_string_lossy()) else {
        return String::new();
    };
    if file_name.is_empty() {
        return String::new();
    }
    let dir = format_excel_directory(clean_path);
    format!("{dir}[{file_name}]{sheet_name}")
}

type RangeKey = (usize, i64, i64, i64, i64);

/// Zero-allocation resolved range reference (coordinates already shifted by `Calc.ref_offset`).
struct ResolvedRange<'n> {
    book: Option<Cow<'n, str>>,
    sheet: Option<Cow<'n, str>>,
    sheet2: Option<Cow<'n, str>>,
    a_row: i64,
    a_col: i64,
    b_row: i64,
    b_col: i64,
    a_row_abs: bool,
    a_col_abs: bool,
    b_row_abs: bool,
    b_col_abs: bool,
}

impl<'n> ResolvedRange<'n> {
    #[inline]
    fn r1(&self) -> i64 { self.a_row.min(self.b_row) }
    #[inline]
    fn c1(&self) -> i64 { self.a_col.min(self.b_col) }
    #[inline]
    fn r2(&self) -> i64 { self.a_row.max(self.b_row) }
    #[inline]
    fn c2(&self) -> i64 { self.a_col.max(self.b_col) }
    #[inline]
    fn is_ext(&self) -> bool { self.book.is_some() }
    #[inline]
    fn is_3d(&self) -> bool { self.sheet2.is_some() }
}

struct XLookupRangeSource<'n> {
    idx: usize,
    ext_target: Option<(usize, usize)>,
    book: Option<Cow<'n, str>>,
    sheet: Option<Cow<'n, str>>,
    lr1: i64,
    lc1: i64,
    eff_lr2: i64,
    eff_lc2: i64,
    raw_rows: usize,
    raw_cols: usize,
    vertical: bool,
    orig_len: usize,
    eff_len: usize,
    hash: Option<lookup_cache::Index>,
    grid: Option<(usize, usize, std::sync::Arc<Vec<FValue>>)>,
    approx_pos: Option<lookup_cache::ApproxPosResult>,
    xlookup_sorted: Option<lookup_cache::XLookupSortedIndex>,
}

struct XLookupBlockSource {
    data: std::sync::Arc<Vec<FValue>>,
    rows: usize,
    cols: usize,
    vertical: bool,
    hash: Option<lookup_cache::Index>,
    approx_pos: Option<Option<Vec<usize>>>,
}

struct XLookupExprConcatSource {
    orig_len: usize,
    eff_len: usize,
    hash: lookup_cache::Index,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BoolPredOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl BoolPredOp {
    #[inline]
    fn from_binop(op: BinOp) -> Option<Self> {
        match op {
            BinOp::Eq => Some(Self::Eq),
            BinOp::Ne => Some(Self::Ne),
            BinOp::Lt => Some(Self::Lt),
            BinOp::Le => Some(Self::Le),
            BinOp::Gt => Some(Self::Gt),
            BinOp::Ge => Some(Self::Ge),
            _ => None,
        }
    }

    #[inline]
    fn flip(self) -> Self {
        match self {
            Self::Eq => Self::Eq,
            Self::Ne => Self::Ne,
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Gt => Self::Lt,
            Self::Ge => Self::Le,
        }
    }

    #[inline]
    fn eval_cell(self, cell: &FValue, rhs: &FValue) -> Result<bool, ErrKind> {
        if let FValue::Error(e) = cell {
            return Err(*e);
        }
        if let FValue::Error(e) = rhs {
            return Err(*e);
        }
        let ord = cell.compare(rhs)?;
        Ok(match self {
            Self::Eq => ord == std::cmp::Ordering::Equal,
            Self::Ne => ord != std::cmp::Ordering::Equal,
            Self::Lt => ord == std::cmp::Ordering::Less,
            Self::Le => ord != std::cmp::Ordering::Greater,
            Self::Gt => ord == std::cmp::Ordering::Greater,
            Self::Ge => ord != std::cmp::Ordering::Less,
        })
    }
}

#[derive(Clone)]
struct BoolColPred {
    si: usize,
    r1: i64,
    col: i64,
    op: BoolPredOp,
    val: FValue,
}

struct XLookupBoolMulSource {
    orig_len: usize,
    eff_len: usize,
    is_numeric_01: bool,
    all_error: bool,
    blank_tail_matches: bool,
    preds: Vec<BoolColPred>,
}

enum XLookupBinRetSide {
    Col(usize, i64, i64, i64),
    Cell(usize, u32, u32),
    Lit(FValue),
}

struct XLookupBinRetSpec {
    op: BinOp,
    left: XLookupBinRetSide,
    right: XLookupBinRetSide,
}

#[inline]
fn bool_mul_key_kind(key: &FValue) -> Option<bool> {
    match key {
        FValue::Number(n) if *n == 1.0 => Some(true),
        FValue::Bool(true) => Some(false),
        _ => None,
    }
}

enum LookupInput<'n> {
    Reference(ResolvedRange<'n>),
    Value(Arg),
}

enum XLookupSource<'n> {
    Range(XLookupRangeSource<'n>),
    Block(XLookupBlockSource),
    ExprConcat(XLookupExprConcatSource),
    BoolMul(XLookupBoolMulSource),
}

impl XLookupSource<'_> {
    #[inline]
    fn dims(&self) -> (usize, usize) {
        match self {
            Self::Range(r) => (r.raw_rows, r.raw_cols),
            Self::Block(b) => (b.rows, b.cols),
            Self::ExprConcat(e) => (e.orig_len, 1),
            Self::BoolMul(bm) => (bm.orig_len, 1),
        }
    }

    #[inline]
    fn vertical(&self) -> bool {
        match self {
            Self::Range(r) => r.vertical,
            Self::Block(b) => b.vertical,
            Self::ExprConcat(_) | Self::BoolMul(_) => true,
        }
    }
}

/// Lowercase lookup index for `wb.names`, replacing O(N) linear scans on workbooks with many names.
pub(super) struct NameIndex {
    by_lower: FxHashMap<Box<str>, Vec<(Option<usize>, usize)>>,
}

impl NameIndex {
    pub(super) fn build_if_needed(wb: &Workbook) -> Option<Self> {
        if wb.names.len() <= 4 {
            return None;
        }
        let mut by_lower: FxHashMap<Box<str>, Vec<(Option<usize>, usize)>> =
            FxHashMap::with_capacity_and_hasher(wb.names.len(), FxBuildHasher);
        for (index, (nm, scope, _)) in wb.names.iter().enumerate() {
            let key: Box<str> = nm.to_ascii_lowercase().into_boxed_str();
            by_lower.entry(key).or_default().push((*scope, index));
        }
        Some(Self { by_lower })
    }

    pub(super) fn find(&self, name: &str, si: usize, scoped: bool) -> Option<usize> {
        let entries = if !name.bytes().any(|b| b.is_ascii_uppercase()) {
            self.by_lower.get(name)?
        } else {
            let low = name.to_ascii_lowercase();
            self.by_lower.get(low.as_str())?
        };
        let mut global = None;
        for &(scope, index) in entries {
            if scope == Some(si) {
                return Some(index);
            }
            if scope.is_none() && (!scoped || global.is_none()) {
                global = Some(index);
            }
        }
        global
    }
}

/// Packed `FxHashSet<PackedCellKey>` mirror of an incremental recalc `scope`, for O(1) fast membership tests
/// plus per-column sorted dirty rows for O(dirty_in_col) range-aggregate pre-evaluation.
pub(super) struct FastScope {
    packed: FxHashSet<PackedCellKey>,
    fallback: FxHashSet<deps::CellKey>,
    col_rows: FxHashMap<(usize, u32), Vec<u32>>,
}

impl FastScope {
    pub(super) fn from_std(scope: &HashSet<deps::CellKey>) -> Self {
        let mut packed = FxHashSet::with_capacity_and_hasher(scope.len(), FxBuildHasher);
        let mut fallback = FxHashSet::default();
        let mut col_rows: FxHashMap<(usize, u32), Vec<u32>> = FxHashMap::default();
        for &k in scope {
            col_rows.entry((k.0, k.2)).or_default().push(k.1);
            if let Some(pk) = PackedCellKey::pack(k) {
                packed.insert(pk);
            } else {
                fallback.insert(k);
            }
        }
        for rows in col_rows.values_mut() {
            if rows.len() > 1 {
                rows.sort_unstable();
                rows.dedup();
            }
        }
        Self {
            packed,
            fallback,
            col_rows,
        }
    }

    #[inline]
    pub(super) fn dirty_rows_in_col(&self, si: usize, col: u32, r1: u32, r2: u32) -> &[u32] {
        let Some(rows) = self.col_rows.get(&(si, col)) else {
            return &[];
        };
        let lo = rows.partition_point(|&r| r < r1);
        let hi = rows.partition_point(|&r| r <= r2);
        &rows[lo..hi]
    }

    #[inline]
    pub(super) fn contains(&self, key: deps::CellKey) -> bool {
        if let Some(pk) = PackedCellKey::pack(key) {
            self.packed.contains(&pk)
        } else {
            self.fallback.contains(&key)
        }
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
enum CritCacheKey {
    None,
    Empty,
    BlankStr,
    Num(u64),
    Bool(bool),
    Err(ErrKind),
    Text(crate::CellText),
    Other,
}

impl CritCacheKey {
    #[inline]
    fn from_fvalue(v: &FValue) -> Self {
        match v {
            FValue::Empty => Self::Empty,
            FValue::Number(n) => Self::Num((if *n == 0.0 { 0.0 } else { *n }).to_bits()),
            FValue::Bool(b) => Self::Bool(*b),
            FValue::Error(e) => Self::Err(*e),
            FValue::Text(s) => Self::Text(s.clone()),
            FValue::Array(_) => match v.scalar() {
                FValue::Empty => Self::Empty,
                FValue::Number(n) => Self::Num((if n == 0.0 { 0.0 } else { n }).to_bits()),
                FValue::Bool(b) => Self::Bool(b),
                FValue::Error(e) => Self::Err(e),
                FValue::Text(s) => Self::Text(s),
                FValue::Array(_) | FValue::Lambda(_) => Self::Other,
            },
            FValue::Lambda(_) => Self::Other,
        }
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct AggCacheKey {
    range: RangeKey,
    sum_range: Option<RangeKey>,
    func: u8,
    crit: CritCacheKey,
}

#[derive(Clone, Hash, PartialEq, Eq)]
enum VolatileArgKey {
    Empty,
    Num(u64),
    Bool(bool),
    Text(std::sync::Arc<str>),
    Err(u8),
    Other(String),
}

impl VolatileArgKey {
    fn from_arg(a: &Arg) -> Self {
        match a {
            Arg::Val(FValue::Empty) => Self::Empty,
            Arg::Val(FValue::Number(n)) => Self::Num(n.to_bits()),
            Arg::Val(FValue::Bool(b)) => Self::Bool(*b),
            Arg::Val(FValue::Text(s)) => Self::Text(std::sync::Arc::clone(s)),
            Arg::Val(FValue::Error(e)) => Self::Err(*e as u8),
            other => Self::Other(format!("{other:?}")),
        }
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct VolatileKey {
    cell: deps::CellKey,
    seq: usize,
    func: FuncId,
    args: Vec<VolatileArgKey>,
}

fn single_sheet_range(node: &Node) -> Option<(RefExpr, RefExpr)> {
    let (a, b) = match node {
        Node::Range(a, b) => (a, b),
        Node::Ref(a) => (a, a),
        _ => return None,
    };
    (a.sheet2.is_none() && b.sheet2.is_none()).then(|| (a.clone(), b.clone()))
}

type EvalEnvironment = Vec<std::sync::Arc<value::EnvFrame>>;
type EvalFrame = (deps::CellKey, EvalEnvironment);

struct RangeRemainder {
    range: RangeKey,
    offsets: std::ops::Range<usize>,
}

impl Iterator for RangeRemainder {
    type Item = deps::CellKey;

    fn next(&mut self) -> Option<Self::Item> {
        let (si, r1, c1, _, c2) = self.range;
        let width = (c2 - c1 + 1) as usize;
        let i = self.offsets.next()?;
        Some((si, r1 as u32 + (i / width) as u32, c1 as u32 + (i % width) as u32))
    }
}
#[derive(Clone, Copy)]
struct PrefixStats {
    sum: ExcelSum,
    num_count: u32,
    non_empty: u32,
    min: f64,
    max: f64,
    first_err: Option<ErrKind>,
}

impl Default for PrefixStats {
    fn default() -> Self {
        Self {
            sum: ExcelSum::default(),
            num_count: 0,
            non_empty: 0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            first_err: None,
        }
    }
}

type PrefixKey = (usize, i64, i64, bool);
type SumPrefixes = Vec<PrefixStats>;

#[derive(Clone, Hash, PartialEq, Eq)]
pub(crate) struct CriteriaKey {
    pub(crate) function: u8,
    pub(crate) ranges: Vec<RangeKey>,
    pub(crate) criteria: Vec<String>,
}

impl CriteriaKey {
    pub(crate) fn split_ranges(&self) -> Option<(Option<RangeKey>, &[RangeKey])> {
        match self.function {
            1 => (!self.ranges.is_empty()).then_some((None, &self.ranges)),
            2 => {
                let cond = self.ranges.get(..1)?;
                let val = self.ranges.get(1).or_else(|| self.ranges.first()).copied()?;
                Some((Some(val), cond))
            }
            0 | 3 | 4 | 5 => {
                let (&val, cond) = self.ranges.split_first()?;
                (!cond.is_empty()).then_some((Some(val), cond))
            }
            _ => None,
        }
    }
}

const SHARED_SHARDS: usize = 16;

/// O(1) ASCII-case-insensitive sheet name lookup for multi-sheet workbooks (> 4 sheets).
/// Avoids linear `wb.sheets.iter().position(...)` scans across 20-100+ sheets on every cross-sheet ref.
#[derive(Clone, Debug)]
pub(crate) struct SheetNameIndex {
    by_lower: FxHashMap<String, usize>,
}

impl SheetNameIndex {
    pub(crate) fn build_if_needed(wb: &Workbook) -> Option<Self> {
        if wb.sheets.len() <= 4 {
            return None;
        }
        let mut by_lower =
            FxHashMap::with_capacity_and_hasher(wb.sheets.len(), fxhash::FxBuildHasher);
        for (idx, sh) in wb.sheets.iter().enumerate() {
            by_lower.entry(sh.name.to_ascii_lowercase()).or_insert(idx);
        }
        Some(Self { by_lower })
    }

    #[inline]
    pub(crate) fn find(&self, name: &str) -> Option<usize> {
        if !name.bytes().any(|b| b.is_ascii_uppercase()) {
            return self.by_lower.get(name).copied();
        }
        if name.len() <= 64 {
            let mut buf = [0u8; 64];
            for (dst, &src) in buf.iter_mut().zip(name.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            // Safety: ASCII case folding preserves UTF-8 validity identically.
            let lower = unsafe { std::str::from_utf8_unchecked(&buf[..name.len()]) };
            self.by_lower.get(lower).copied()
        } else {
            self.by_lower.get(&name.to_ascii_lowercase()).copied()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ColTransformOp {
    Trim,
    Clean,
    Upper,
    Lower,
    Value,
    Text(String),
    Left(usize),
    Right(usize),
    Mid(usize, usize),
}

impl ColTransformOp {
    #[inline]
    fn apply(&self, ctx: functions::EvalCtx, v: &FValue) -> FValue {
        match self {
            Self::Trim => {
                if let FValue::Text(s) = v {
                    let bytes = s.as_bytes();
                    if s.is_ascii()
                        && bytes.first() != Some(&b' ')
                        && bytes.last() != Some(&b' ')
                        && !bytes.windows(2).any(|w| w == b"  ")
                    {
                        return v.clone();
                    }
                }
                functions::call_id_in(ctx, FuncId::Trim, "TRIM", &[Arg::Val(v.clone())])
            }
            Self::Clean => {
                if let FValue::Text(s) = v
                    && !s
                        .chars()
                        .any(|c| matches!(c, '\u{0000}'..='\u{001F}' | '\u{0080}'..='\u{009F}'))
                {
                    return v.clone();
                }
                functions::call_id_in(ctx, FuncId::Other, "CLEAN", &[Arg::Val(v.clone())])
            }
            Self::Upper => {
                functions::call_id_in(ctx, FuncId::Upper, "UPPER", &[Arg::Val(v.clone())])
            }
            Self::Lower => {
                functions::call_id_in(ctx, FuncId::Lower, "LOWER", &[Arg::Val(v.clone())])
            }
            Self::Value => {
                functions::call_id_in(ctx, FuncId::Value, "VALUE", &[Arg::Val(v.clone())])
            }
            Self::Text(fmt) => functions::call_id_in(
                ctx,
                FuncId::Text,
                "TEXT",
                &[Arg::Val(v.clone()), Arg::Val(FValue::Text(fmt.as_str().into()))],
            ),
            Self::Left(n) => functions::call_id_in(
                ctx,
                FuncId::Left,
                "LEFT",
                &[Arg::Val(v.clone()), Arg::Val(FValue::number(*n as f64))],
            ),
            Self::Right(n) => functions::call_id_in(
                ctx,
                FuncId::Right,
                "RIGHT",
                &[Arg::Val(v.clone()), Arg::Val(FValue::number(*n as f64))],
            ),
            Self::Mid(start, len) => functions::call_id_in(
                ctx,
                FuncId::Mid,
                "MID",
                &[
                    Arg::Val(v.clone()),
                    Arg::Val(FValue::number(*start as f64)),
                    Arg::Val(FValue::number(*len as f64)),
                ],
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ExprColTerm {
    Col(RangeKey),
    Transformed(ColTransformOp, RangeKey),
    Lit(String),
}

impl ExprColTerm {
    #[inline]
    fn range_key(&self) -> Option<RangeKey> {
        match self {
            Self::Col(rk) | Self::Transformed(_, rk) => Some(*rk),
            Self::Lit(_) => None,
        }
    }
}

type ExprLookupKey = Vec<ExprColTerm>;

#[derive(Clone, Debug)]
struct StaticNameRange {
    book: Option<String>,
    sheet: Option<String>,
    a_row: i64,
    a_col: i64,
    b_row: i64,
    b_col: i64,
}

#[derive(Default)]
struct SharedCacheShard {
    ranges: FxHashMap<RangeKey, std::sync::Arc<Vec<FValue>>>,
    range_vals: usize,
    lookups: FxHashMap<(RangeKey, bool), lookup_cache::Index>,
    approx: FxHashMap<(RangeKey, usize, functions::LookupKind), lookup_cache::ApproxPosResult>,
    xlookup_sorted: FxHashMap<(RangeKey, usize), lookup_cache::XLookupSortedIndex>,
    wildcard_hits: FxHashMap<(RangeKey, bool, String), Option<usize>>,
    expr_lookups: FxHashMap<ExprLookupKey, lookup_cache::Index>,
    grouped: FxHashMap<(Option<RangeKey>, Vec<RangeKey>, Vec<bool>), std::sync::Arc<functions::BuiltGroups>>,
    ordered: FxHashMap<(Option<RangeKey>, RangeKey, bool), std::sync::Arc<conditional_index::BuiltOrdered>>,
    cond_cols: FxHashMap<RangeKey, conditional_index::ColumnIndex>,
    /// Pass-local cache of resolved `SharedCondColumn`s (including transient dirty/full-recalc overlays
    /// AND negative `None` for structurally ineligible columns) so concurrent workers build each column ONCE.
    shared_cond_cols: FxHashMap<RangeKey, Option<std::sync::Arc<lookup_cache::SharedCondColumn>>>,
    /// Pass-local cache of sorted finite numbers per `RangeKey` (including negative `None` for
    /// error/non-finite ranges) for `RANK`/`LARGE`/`SMALL`/`PERCENTILE.*`/`QUARTILE.*`/`PERCENTRANK.*`/`MEDIAN`/`FREQUENCY`/`AGGREGATE`.
    sorted_nums: FxHashMap<RangeKey, Option<std::sync::Arc<Vec<f64>>>>,
    criteria: FxHashMap<CriteriaKey, FValue>,
    ext_lookups: FxHashMap<(usize, usize, i64, i64, i64, i64, bool), lookup_cache::Index>,
    ext_ranges: FxHashMap<(usize, usize, u32, u32, u32, u32), std::sync::Arc<Vec<FValue>>>,
    ext_range_vals: usize,
}

pub(crate) struct SharedCalcCaches {
    shards: [std::sync::RwLock<SharedCacheShard>; SHARED_SHARDS],
    ext_bounds: std::sync::RwLock<FxHashMap<(usize, usize), (u32, u32)>>,
    /// Sharded single-flight locks so different columns/groups build in parallel while workers
    /// requesting the same key never duplicate O(N) overlay/group/ordered builds.
    cond_build_mu: [std::sync::Mutex<()>; SHARED_SHARDS],
    grouped_build_mu: [std::sync::Mutex<()>; SHARED_SHARDS],
    ordered_cond_mu: [std::sync::Mutex<()>; SHARED_SHARDS],
    lookup_build_mu: [std::sync::Mutex<()>; SHARED_SHARDS],
    range_build_mu: [std::sync::Mutex<()>; SHARED_SHARDS],
    sorted_nums_mu: [std::sync::Mutex<()>; SHARED_SHARDS],
    /// Lazily built once per recalculation pass and shared across all worker threads.
    sheet_index: std::sync::OnceLock<Option<std::sync::Arc<SheetNameIndex>>>,
    name_index: std::sync::OnceLock<Option<std::sync::Arc<NameIndex>>>,
    static_name_ranges: std::sync::OnceLock<std::sync::Arc<Vec<Option<StaticNameRange>>>>,
}

impl Default for SharedCalcCaches {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| std::sync::RwLock::new(SharedCacheShard::default())),
            ext_bounds: std::sync::RwLock::new(FxHashMap::default()),
            cond_build_mu: std::array::from_fn(|_| std::sync::Mutex::new(())),
            grouped_build_mu: std::array::from_fn(|_| std::sync::Mutex::new(())),
            ordered_cond_mu: std::array::from_fn(|_| std::sync::Mutex::new(())),
            lookup_build_mu: std::array::from_fn(|_| std::sync::Mutex::new(())),
            range_build_mu: std::array::from_fn(|_| std::sync::Mutex::new(())),
            sorted_nums_mu: std::array::from_fn(|_| std::sync::Mutex::new(())),
            sheet_index: std::sync::OnceLock::new(),
            name_index: std::sync::OnceLock::new(),
            static_name_ranges: std::sync::OnceLock::new(),
        }
    }
}

impl SharedCalcCaches {
    #[inline]
    fn shard_idx<T: std::hash::Hash>(key: &T) -> usize {
        (fxhash::fx_hash_one(key) as usize) & (SHARED_SHARDS - 1)
    }

    #[inline]
    fn shard_of<T: std::hash::Hash>(&self, key: &T) -> &std::sync::RwLock<SharedCacheShard> {
        &self.shards[Self::shard_idx(key)]
    }

    #[inline]
    fn sheet_index_for(&self, wb: &Workbook) -> Option<std::sync::Arc<SheetNameIndex>> {
        self.sheet_index
            .get_or_init(|| SheetNameIndex::build_if_needed(wb).map(std::sync::Arc::new))
            .clone()
    }

    #[inline]
    fn name_index_for(&self, wb: &Workbook) -> Option<std::sync::Arc<NameIndex>> {
        self.name_index
            .get_or_init(|| NameIndex::build_if_needed(wb).map(std::sync::Arc::new))
            .clone()
    }

    #[inline]
    fn static_name_ranges_for(&self, wb: &Workbook) -> std::sync::Arc<Vec<Option<StaticNameRange>>> {
        self.static_name_ranges
            .get_or_init(|| std::sync::Arc::new(build_static_name_ranges(wb)))
            .clone()
    }

    fn get_shared_cond_col(
        &self,
        rk: RangeKey,
    ) -> Option<Option<std::sync::Arc<lookup_cache::SharedCondColumn>>> {
        self.shard_of(&rk).read().ok()?.shared_cond_cols.get(&rk).cloned()
    }

    fn put_shared_cond_col(
        &self,
        rk: RangeKey,
        col: Option<std::sync::Arc<lookup_cache::SharedCondColumn>>,
    ) {
        if let Ok(mut g) = self.shard_of(&rk).write() {
            if g.shared_cond_cols.len() >= 128 && !g.shared_cond_cols.contains_key(&rk) {
                g.shared_cond_cols.clear();
            }
            g.shared_cond_cols.insert(rk, col);
        }
    }

    fn get_sorted_nums(&self, rk: RangeKey) -> Option<Option<std::sync::Arc<Vec<f64>>>> {
        self.shard_of(&rk).read().ok()?.sorted_nums.get(&rk).cloned()
    }

    fn put_sorted_nums(&self, rk: RangeKey, nums: Option<std::sync::Arc<Vec<f64>>>) {
        if let Ok(mut g) = self.shard_of(&rk).write() {
            if g.sorted_nums.len() >= 64 && !g.sorted_nums.contains_key(&rk) {
                g.sorted_nums.clear();
            }
            g.sorted_nums.entry(rk).or_insert(nums);
        }
    }

    fn get_range(&self, key: RangeKey) -> Option<std::sync::Arc<Vec<FValue>>> {
        self.shard_of(&key).read().ok()?.ranges.get(&key).cloned()
    }

    fn put_range(&self, key: RangeKey, vals: &std::sync::Arc<Vec<FValue>>) {
        const SHARD_VAL_CAP: usize = 1_048_576;
        if vals.len() > SHARD_VAL_CAP {
            return;
        }
        if let Ok(mut g) = self.shard_of(&key).write() {
            if g.ranges.contains_key(&key) {
                return;
            }
            if g.range_vals + vals.len() > SHARD_VAL_CAP {
                g.ranges.clear();
                g.range_vals = 0;
            }
            g.range_vals += vals.len();
            g.ranges.insert(key, vals.clone());
        }
    }

    fn get_lookup(&self, key: (RangeKey, bool)) -> Option<lookup_cache::Index> {
        self.shard_of(&key).read().ok()?.lookups.get(&key).cloned()
    }

    fn put_lookup(&self, key: (RangeKey, bool), ix: &lookup_cache::Index) {
        if let Ok(mut g) = self.shard_of(&key).write() {
            if g.lookups.len() >= 256 {
                g.lookups.clear();
            }
            g.lookups.entry(key).or_insert_with(|| ix.clone());
        }
    }

    fn get_approx(
        &self,
        key: &(RangeKey, usize, functions::LookupKind),
    ) -> Option<lookup_cache::ApproxPosResult> {
        self.shard_of(key).read().ok()?.approx.get(key).cloned()
    }

    fn put_approx(
        &self,
        key: (RangeKey, usize, functions::LookupKind),
        pos: lookup_cache::ApproxPosResult,
    ) {
        if let Ok(mut g) = self.shard_of(&key).write() {
            if g.approx.len() >= 256 {
                g.approx.clear();
            }
            g.approx.entry(key).or_insert(pos);
        }
    }

    fn get_xlookup_sorted(
        &self,
        key: &(RangeKey, usize),
    ) -> Option<lookup_cache::XLookupSortedIndex> {
        self.shard_of(key).read().ok()?.xlookup_sorted.get(key).cloned()
    }

    fn put_xlookup_sorted(
        &self,
        key: (RangeKey, usize),
        sorted: lookup_cache::XLookupSortedIndex,
    ) {
        if let Ok(mut g) = self.shard_of(&key).write() {
            if g.xlookup_sorted.len() >= 128 {
                g.xlookup_sorted.clear();
            }
            g.xlookup_sorted.entry(key).or_insert(sorted);
        }
    }

    fn get_wildcard_hit(&self, key: &(RangeKey, bool, String)) -> Option<Option<usize>> {
        self.shard_of(key).read().ok()?.wildcard_hits.get(key).copied()
    }

    fn put_wildcard_hit(&self, key: (RangeKey, bool, String), hit: Option<usize>) {
        if let Ok(mut g) = self.shard_of(&key).write() {
            if g.wildcard_hits.len() >= 512 {
                g.wildcard_hits.clear();
            }
            g.wildcard_hits.entry(key).or_insert(hit);
        }
    }

    fn get_expr_lookup(&self, key: &ExprLookupKey) -> Option<lookup_cache::Index> {
        self.shard_of(key).read().ok()?.expr_lookups.get(key).cloned()
    }

    fn put_expr_lookup(&self, key: ExprLookupKey, ix: &lookup_cache::Index) {
        if let Ok(mut g) = self.shard_of(&key).write() {
            if g.expr_lookups.len() >= 64 {
                g.expr_lookups.clear();
            }
            g.expr_lookups.entry(key).or_insert_with(|| ix.clone());
        }
    }

    fn get_grouped(
        &self,
        val_range: Option<RangeKey>,
        cond_ranges: &[RangeKey],
        numeric: &[bool],
    ) -> Option<std::sync::Arc<functions::BuiltGroups>> {
        let g = self.shard_of(&(val_range, cond_ranges)).read().ok()?;
        g.grouped
            .iter()
            .find(|((vr, cr, nm), _)| *vr == val_range && cr.as_slice() == cond_ranges && nm.as_slice() == numeric)
            .map(|(_, v)| v.clone())
    }

    fn put_grouped(
        &self,
        val_range: Option<RangeKey>,
        cond_ranges: Vec<RangeKey>,
        numeric: Vec<bool>,
        built: std::sync::Arc<functions::BuiltGroups>,
    ) {
        let shard = self.shard_of(&(val_range, cond_ranges.as_slice()));
        if let Ok(mut g) = shard.write() {
            if g.grouped.len() >= 64 {
                g.grouped.clear();
            }
            g.grouped.entry((val_range, cond_ranges, numeric)).or_insert(built);
        }
    }

    fn get_ordered(
        &self,
        val_range: Option<RangeKey>,
        cond_range: RangeKey,
        need_minmax: bool,
    ) -> Option<std::sync::Arc<conditional_index::BuiltOrdered>> {
        let k = (val_range, cond_range, need_minmax);
        self.shard_of(&k).read().ok()?.ordered.get(&k).cloned()
    }

    fn put_ordered(
        &self,
        val_range: Option<RangeKey>,
        cond_range: RangeKey,
        need_minmax: bool,
        built: std::sync::Arc<conditional_index::BuiltOrdered>,
    ) {
        let k = (val_range, cond_range, need_minmax);
        if let Ok(mut g) = self.shard_of(&k).write() {
            if g.ordered.len() >= 64 {
                g.ordered.clear();
            }
            g.ordered.entry(k).or_insert(built);
        }
    }

    fn get_cond_col(&self, rk: RangeKey) -> Option<conditional_index::ColumnIndex> {
        self.shard_of(&rk).read().ok()?.cond_cols.get(&rk).cloned()
    }

    fn put_cond_col(&self, col: &conditional_index::ColumnIndex) {
        let rk = col.range;
        if let Ok(mut g) = self.shard_of(&rk).write() {
            if let Some(existing) = g.cond_cols.get_mut(&rk) {
                if existing.shared_col.is_none() && col.shared_col.is_some() {
                    existing.shared_col = col.shared_col.clone();
                }
                if !existing.tried_numbers && col.tried_numbers {
                    existing.tried_numbers = true;
                    existing.numbers = col.numbers.clone();
                }
                if !existing.tried_text && col.tried_text {
                    existing.tried_text = true;
                    existing.text = col.text.clone();
                }
                return;
            }
            if g.cond_cols.len() >= 64 {
                g.cond_cols.clear();
            }
            g.cond_cols.insert(rk, col.clone());
        }
    }

    fn get_criteria(&self, key: &CriteriaKey) -> Option<FValue> {
        self.shard_of(key).read().ok()?.criteria.get(key).cloned()
    }

    fn put_criteria(&self, key: CriteriaKey, val: FValue) {
        let shard = self.shard_of(&key);
        if let Ok(mut g) = shard.write() {
            if g.criteria.len() >= 2048 {
                g.criteria.clear();
            }
            g.criteria.insert(key, val);
        }
    }

    fn get_ext_bounds(&self, li: usize, slot: usize) -> Option<(u32, u32)> {
        self.ext_bounds.read().ok()?.get(&(li, slot)).copied()
    }

    fn put_ext_bounds(&self, li: usize, slot: usize, b: (u32, u32)) {
        if let Ok(mut g) = self.ext_bounds.write() {
            g.insert((li, slot), b);
        }
    }

    fn get_ext_lookup(
        &self,
        key: &(usize, usize, i64, i64, i64, i64, bool),
    ) -> Option<lookup_cache::Index> {
        self.shard_of(key).read().ok()?.ext_lookups.get(key).cloned()
    }

    fn put_ext_lookup(
        &self,
        key: (usize, usize, i64, i64, i64, i64, bool),
        ix: &lookup_cache::Index,
    ) {
        if let Ok(mut g) = self.shard_of(&key).write() {
            if g.ext_lookups.len() >= 32 {
                g.ext_lookups.clear();
            }
            g.ext_lookups.entry(key).or_insert_with(|| ix.clone());
        }
    }

    fn get_ext_range(
        &self,
        key: &(usize, usize, u32, u32, u32, u32),
    ) -> Option<std::sync::Arc<Vec<FValue>>> {
        self.shard_of(key).read().ok()?.ext_ranges.get(key).cloned()
    }

    fn put_ext_range(
        &self,
        key: (usize, usize, u32, u32, u32, u32),
        vals: &std::sync::Arc<Vec<FValue>>,
    ) {
        const SHARD_VAL_CAP: usize = 1_048_576;
        if vals.len() > SHARD_VAL_CAP {
            return;
        }
        if let Ok(mut g) = self.shard_of(&key).write() {
            if g.ext_ranges.contains_key(&key) {
                return;
            }
            if g.ext_range_vals + vals.len() > SHARD_VAL_CAP {
                g.ext_ranges.clear();
                g.ext_range_vals = 0;
            }
            g.ext_range_vals += vals.len();
            g.ext_ranges.insert(key, vals.clone());
        }
    }

    /// Invalidate only entries intersecting columns modified by `cells`, allowing multi-hop
    /// dirty recalc and local convergence loops to reuse all unmodified cached columns.
    fn invalidate_cells(&self, cells: &[deps::CellKey]) {
        if cells.is_empty() {
            return;
        }
        let mut dirty_sheets: FxHashSet<usize> = FxHashSet::default();
        let mut dirty_cols: FxHashSet<(usize, u32)> = FxHashSet::default();
        for &(si, _, c) in cells {
            dirty_sheets.insert(si);
            dirty_cols.insert((si, c));
        }
        let touches_range = |rk: &RangeKey| -> bool {
            let (si, _, c1, _, c2) = *rk;
            if !dirty_sheets.contains(&si) {
                return false;
            }
            if c1 == c2 {
                c1 >= 0 && dirty_cols.contains(&(si, c1 as u32))
            } else {
                dirty_cols
                    .iter()
                    .any(|&(ds, dc)| ds == si && (dc as i64) >= c1 && (dc as i64) <= c2)
            }
        };
        for shard in &self.shards {
            if let Ok(mut g) = shard.write() {
                g.ranges.retain(|rk, _| !touches_range(rk));
                g.range_vals = g.ranges.values().map(|v| v.len()).sum();
                g.lookups.retain(|(rk, _), _| !touches_range(rk));
                g.approx.retain(|(rk, _, _), _| !touches_range(rk));
                g.xlookup_sorted.retain(|(rk, _), _| !touches_range(rk));
                g.wildcard_hits.retain(|(rk, _, _), _| !touches_range(rk));
                g.expr_lookups.retain(|terms, _| {
                    !terms.iter().any(|t| match t {
                        ExprColTerm::Col(rk) | ExprColTerm::Transformed(_, rk) => touches_range(rk),
                        ExprColTerm::Lit(_) => false,
                    })
                });
                g.shared_cond_cols.retain(|rk, _| !touches_range(rk));
                g.sorted_nums.retain(|rk, _| !touches_range(rk));
                g.cond_cols.retain(|rk, _| !touches_range(rk));
                g.grouped.retain(|(vr, crs, _), _| {
                    !vr.as_ref().is_some_and(&touches_range) && !crs.iter().any(&touches_range)
                });
                g.ordered.retain(|(vr, cr, _), _| {
                    !vr.as_ref().is_some_and(&touches_range) && !touches_range(cr)
                });
                g.criteria.clear();
            }
        }
    }

    fn clear_all(&self) {
        for shard in &self.shards {
            if let Ok(mut g) = shard.write() {
                *g = SharedCacheShard::default();
            }
        }
    }

    /// Persist converged single-column vertical `LookupMap`s (including formula key columns!)
    /// into each sheet's `SharedLookup` right after `write_back` finalizes the slabs.
    fn commit_vertical_lookups(&self, wb: &Workbook, allowed_sheets: Option<&[bool]>) {
        if wb.calc_iterate || wb.precision_as_displayed {
            return;
        }
        let mut to_commit: Vec<(RangeKey, lookup_cache::Index)> = Vec::new();
        for shard in &self.shards {
            if let Ok(g) = shard.read() {
                for (&(rk, vertical), ix) in &g.lookups {
                    if !vertical || rk.2 != rk.4 || rk.1 < 0 || rk.2 < 0 || (rk.3 - rk.1) < 255 {
                        continue;
                    }
                    if allowed_sheets.is_some_and(|sel| !sel.get(rk.0).copied().unwrap_or(false)) {
                        continue;
                    }
                    to_commit.push((rk, ix.clone()));
                }
            }
        }
        let mut spilled_cols_cache: Vec<Option<FxHashSet<u32>>> =
            if to_commit.is_empty() {
                Vec::new()
            } else {
                vec![None; wb.sheets.len()]
            };
        for (rk, ix) in to_commit {
            let Some(sheet) = wb.sheets.get(rk.0) else {
                continue;
            };
            let col = rk.2 as u32;
            // Skip columns containing spill targets so we never persist a pre-spill snapshot.
            if !sheet.spilled.is_empty() {
                let cols = spilled_cols_cache[rk.0].get_or_insert_with(|| {
                    let mut set = FxHashSet::default();
                    for cr in sheet.spilled.iter() {
                        set.insert(cr.col);
                    }
                    set
                });
                if cols.contains(&col) {
                    continue;
                }
            }
            sheet
                .shared_lookup
                .commit_vertical_after_writeback(sheet, rk, ix);
        }
    }
}

fn build_static_name_ranges(wb: &Workbook) -> Vec<Option<StaticNameRange>> {
    wb.names
        .iter()
        .map(|(_, _, def)| {
            let src = def.trim_start_matches('=');
            let parsed = compile_at(src, 0, 0).ok()?;
            let (a, b) = single_sheet_range(&parsed)?;
            if !(a.row_abs && a.col_abs && b.row_abs && b.col_abs) {
                return None;
            }
            Some(StaticNameRange {
                book: a.book.or(b.book),
                sheet: a.sheet.or(b.sheet),
                a_row: a.row,
                a_col: a.col,
                b_row: b.row,
                b_col: b.col,
            })
        })
        .collect()
}

/// Excel suppresses cancellation noise in the last addition, but not in an
/// intermediate expression. Eight units in the last place is an open boundary.
#[inline]
fn final_add(a: f64, b: f64) -> f64 {
    let result = a + b;
    if a.is_sign_negative() != b.is_sign_negative() && !(a.fract() == 0.0 && b.fract() == 0.0) {
        let exponent = a.abs().max(b.abs()).to_bits() & 0x7ff0_0000_0000_0000;
        let tolerance = f64::from_bits(exponent) * (8.0 * f64::EPSILON);
        if result.abs() < tolerance {
            return 0.0;
        }
    }
    result
}

/// Keep the last numeric addend separate: a cached prefix may later be
/// extended, and an explicit trailing zero differs from an empty cell.
#[derive(Clone, Copy, Default)]
struct ExcelSum {
    subtotal: f64,
    last: f64,
}

impl ExcelSum {
    #[inline]
    fn push(&mut self, value: f64) {
        self.subtotal += self.last;
        self.last = value;
    }

    fn extend(&mut self, values: &[f64]) {
        if let Some((&last, rest)) = values.split_last() {
            self.subtotal = rest.iter().fold(self.subtotal + self.last, |sum, x| sum + x);
            self.last = last;
        }
    }

    fn finish(self) -> f64 {
        final_add(self.subtotal, self.last)
    }
}

/// Exact-integer associative fast path over `ExcelSum`. While all values seen so far are
/// exact IEEE-754 integers with `sum(|v|) <= 2^53`, untouched 256-row slabs can be folded in O(1)
/// while preserving bit-exact `ExcelSum::finish` cancellation on the final number.
#[derive(Clone, Copy)]
struct StreamingSum {
    exact_ok: bool,
    int_sum: i128,
    int_abs_sum: u128,
    last_exact: f64,
    exact_count: usize,
    fallback: ExcelSum,
}

impl Default for StreamingSum {
    #[inline]
    fn default() -> Self {
        Self {
            exact_ok: true,
            int_sum: 0,
            int_abs_sum: 0,
            last_exact: 0.0,
            exact_count: 0,
            fallback: ExcelSum::default(),
        }
    }
}

impl StreamingSum {
    #[inline]
    fn flush_to_fallback(&mut self) {
        if self.exact_ok {
            self.exact_ok = false;
            if self.exact_count > 0 {
                self.fallback = ExcelSum {
                    subtotal: (self.int_sum - (self.last_exact as i128)) as f64,
                    last: self.last_exact,
                };
            }
        }
    }

    #[inline]
    fn push(&mut self, n: f64) {
        if self.exact_ok {
            if crate::store::is_exact_int_f64(n) {
                let iv = n as i128;
                let av = iv.unsigned_abs();
                if let Some(new_abs) = self.int_abs_sum.checked_add(av)
                    && new_abs <= crate::store::EXACT_INT_LIMIT_U128
                {
                    self.int_sum += iv;
                    self.int_abs_sum = new_abs;
                    self.last_exact = n;
                    self.exact_count += 1;
                    return;
                }
            }
            self.flush_to_fallback();
        }
        self.fallback.push(n);
    }

    #[inline]
    fn extend(&mut self, values: &[f64]) {
        self.flush_to_fallback();
        self.fallback.extend(values);
    }

    #[inline]
    fn push_slab(&mut self, agg: &crate::store::SlabAgg) -> bool {
        if self.exact_ok && agg.all_exact_int {
            if let Some(new_abs) = self.int_abs_sum.checked_add(agg.int_abs_sum)
                && new_abs <= crate::store::EXACT_INT_LIMIT_U128
            {
                self.int_sum += agg.int_sum;
                self.int_abs_sum = new_abs;
                if agg.num_count > 0 {
                    self.last_exact = agg.last_num;
                    self.exact_count += usize::from(agg.num_count);
                }
                return true;
            }
        }
        self.flush_to_fallback();
        false
    }

    #[inline]
    fn finish(mut self) -> f64 {
        self.flush_to_fallback();
        self.fallback.finish()
    }
}

#[inline]
pub(super) fn min_f64_4way(slice: &[f64]) -> f64 {
    let mut acc = [f64::INFINITY; 4];
    let mut chunks = slice.chunks_exact(4);
    for c in &mut chunks {
        acc[0] = acc[0].min(c[0]);
        acc[1] = acc[1].min(c[1]);
        acc[2] = acc[2].min(c[2]);
        acc[3] = acc[3].min(c[3]);
    }
    let mut out = acc[0].min(acc[1]).min(acc[2].min(acc[3]));
    for &x in chunks.remainder() {
        out = out.min(x);
    }
    out
}

#[inline]
pub(super) fn max_f64_4way(slice: &[f64]) -> f64 {
    let mut acc = [f64::NEG_INFINITY; 4];
    let mut chunks = slice.chunks_exact(4);
    for c in &mut chunks {
        acc[0] = acc[0].max(c[0]);
        acc[1] = acc[1].max(c[1]);
        acc[2] = acc[2].max(c[2]);
        acc[3] = acc[3].max(c[3]);
    }
    let mut out = acc[0].max(acc[1]).max(acc[2].max(acc[3]));
    for &x in chunks.remainder() {
        out = out.max(x);
    }
    out
}

#[inline]
pub(super) fn dot_f64_8way(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    let a = &a[..n];
    let b = &b[..n];
    let mut acc = [0.0f64; 8];
    let mut i = 0usize;
    while i + 8 <= n {
        acc[0] += a[i] * b[i];
        acc[1] += a[i + 1] * b[i + 1];
        acc[2] += a[i + 2] * b[i + 2];
        acc[3] += a[i + 3] * b[i + 3];
        acc[4] += a[i + 4] * b[i + 4];
        acc[5] += a[i + 5] * b[i + 5];
        acc[6] += a[i + 6] * b[i + 6];
        acc[7] += a[i + 7] * b[i + 7];
        i += 8;
    }
    let mut rem = 0.0f64;
    while i < n {
        rem += a[i] * b[i];
        i += 1;
    }
    ((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + ((acc[6] + acc[7]) + rem))
}

fn named_definition(wb: &Workbook, name: &str, si: usize, scoped: bool) -> Option<usize> {
    let mut global = None;
    for (index, (nm, scope, _)) in wb.names.iter().enumerate() {
        if !nm.eq_ignore_ascii_case(name) { continue; }
        if *scope == Some(si) { return Some(index); }
        if scope.is_none() && (!scoped || global.is_none()) { global = Some(index); }
    }
    global
}

#[derive(Clone, Copy)]
struct BatchResults<'a> {
    values: &'a [(usize, u32, u32, FValue)],
    pending: &'a [usize],
}

impl<'a> BatchResults<'a> {
    #[inline]
    fn find_ready_slot(&self, key: deps::CellKey) -> Option<usize> {
        let slot = self
            .values
            .binary_search_by_key(&key, |&(si, r, c, _)| (si, r, c))
            .ok()?;
        if !self.pending.is_empty() && self.pending.binary_search(&slot).is_ok() {
            return None;
        }
        Some(slot)
    }

    #[inline]
    fn is_ready(&self, key: deps::CellKey) -> bool {
        self.find_ready_slot(key).is_some()
    }

    #[inline]
    fn get(&self, key: deps::CellKey) -> Option<&'a FValue> {
        let slot = self.find_ready_slot(key)?;
        Some(&self.values[slot].3)
    }
}

/// A single evaluation can return a value, a local rectangle, or a reference
/// to another workbook/3-D area that cannot be used as a local rectangle.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum ReturnedRef {
    #[default]
    Value,
    Local(RangeKey),
    OtherReference,
}

/// Reference consumers inspect the selected address without reading that cell.
enum ImplicitOperand {
    Cell(usize, u32, u32),
    Value(FValue, ReturnedRef),
}

impl ReturnedRef {
    fn from_rect(rect: Option<RangeKey>) -> Self {
        rect.map_or(Self::OtherReference, Self::Local)
    }

    fn rect(self) -> Option<RangeKey> {
        match self { Self::Local(rect) => Some(rect), _ => None }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct EnvExtra {
    refs: Vec<(String, ReturnedRef)>,
    omitted: Vec<String>,
}

impl EnvExtra {
    fn reference(&self, name: &str) -> ReturnedRef {
        self.refs.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map_or(ReturnedRef::Value, |(_, result)| *result)
    }

    fn get_ref(&self, name: &str) -> Option<RangeKey> {
        self.reference(name).rect()
    }

    fn set_ref(&mut self, name: &str, result: ReturnedRef) {
        self.refs.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
        if result != ReturnedRef::Value {
            self.refs.push((name.to_ascii_uppercase(), result));
        }
    }

    fn is_omitted(&self, name: &str) -> bool {
        self.omitted.iter().any(|k| k.eq_ignore_ascii_case(name))
    }
}

pub struct Calc<'a> {
    wb: &'a Workbook,
    ctx: functions::EvalCtx,
    restore_tls: bool,
    shared: Option<&'a SharedCalcCaches>,
    parallel_values: Option<dependency_batch::ParallelValues<'a>>,
    batch_results: Option<BatchResults<'a>>,
    memo: FxHashMap<PackedCellKey, FValue>,
    memo_overflow: FxHashMap<deps::CellKey, FValue>,
    visiting: FxHashSet<PackedCellKey>,
    visiting_overflow: FxHashSet<deps::CellKey>,
    /// LET / LAMBDA 词法环境帧栈（`<= 4` 绑定内联零堆分配）
    env_stack: EvalEnvironment,
    /// 与 `env_stack` 对齐的轻量元数据栈（记录 LET 引用绑定身份与 LAMBDA 省略参数，无数据时零分配）
    env_extra: Vec<EnvExtra>,
    /// 跨表整列/大区域对齐裁剪下界（`CA-12`：如 `FILTER(Sheet1!A:A, Sheet2!A:A>0)`）
    crop_floor: Option<(u32, u32)>,
    /// 整列 GROUPBY/PIVOTBY 精确末行裁剪（仅按输入列 `col_max_row` 裁剪，排除公式自身溢出区，`P0-6`）
    crop_exact_rows: Option<u32>,
    traced_image_ids: Option<HashSet<String>>,
    /// 当前活跃 LAMBDA 调用栈槽位计数（与 Excel 1024 槽上限对齐，防自调用爆栈）
    lambda_slots: usize,
    active_names: FxHashSet<(usize, deps::CellKey, usize)>,
    named_calls: Vec<(usize, deps::CellKey, usize, Vec<FValue>)>,
    scheduling: bool,
    requested: Option<EvalFrame>,
    range_remainder: Option<RangeRemainder>,
    /// 正在求值的单元格（供 ROW()/COLUMN() 用）
    cur: (u32, u32),
    cur_sheet: usize,
    /// 当前模板 AST 的相对坐标偏移 `(dr, dc)`（避免每次求值克隆并 `relocate` AST）
    ref_offset: (i64, i64),
    has_tables: bool,
    sheet_index_map: Option<std::sync::Arc<SheetNameIndex>>,
    name_index: Option<std::sync::Arc<NameIndex>>,
    static_name_ranges: Option<std::sync::Arc<Vec<Option<StaticNameRange>>>>,
    array_index: Option<Vec<FxHashMap<CellRef, (u32, u32, u32, u32)>>>,
    /// 同一次重算的溢出稳定化阶段重放随机/时间采样，不反复生成新值。
    volatile_values: FxHashMap<VolatileKey, FValue>,
    volatile_counts: FxHashMap<deps::CellKey, usize>,
    /// 进入时外层的日期体系，Drop 时恢复
    prev_system: crate::model::DateSystem,
    /// 进入时外层的 NOW 快照，Drop 时恢复
    prev_now: Option<f64>,
    /// 区域内容缓存：同一轮重算里同一块区域只物化一次
    range_cache: FxHashMap<RangeKey, (std::sync::Arc<Vec<FValue>>, u64)>,
    /// 每张表的实际使用范围（最大行、最大列）
    bounds: FxHashMap<usize, (u32, u32)>,
    col_bounds: FxHashMap<(usize, u32), u32>,
    ext_bounds: FxHashMap<(usize, usize), (u32, u32)>,
    ext_range_cache: FxHashMap<(usize, usize, u32, u32, u32, u32), std::sync::Arc<Vec<FValue>>>,
    ext_lookup_index: FxHashMap<(usize, usize, i64, i64, i64, i64, bool), lookup_cache::Index>,
    /// 递归深度：整列引用会把循环引用放大成深递归，超过就返回错误而不是爆栈
    depth: usize,
    approx_positions: FxHashMap<(RangeKey, usize, functions::LookupKind), lookup_cache::ApproxPosResult>,
    approx_col_cache: FxHashMap<RangeKey, Option<std::sync::Arc<lookup_cache::SharedApproxCol>>>,
    xlookup_sorted_cache: FxHashMap<(RangeKey, usize), lookup_cache::XLookupSortedIndex>,
    position_count: usize,
    lookup_index: FxHashMap<(RangeKey, bool), lookup_cache::Index>,
    expr_lookup_index: FxHashMap<ExprLookupKey, lookup_cache::Index>,
    /// 增量重算的范围：不在其中的公式单元格一律用缓存值
    scope: Option<&'a std::collections::HashSet<self::deps::CellKey>>,
    pub(super) fast_scope: Option<&'a FastScope>,
    use_cached_cells: bool,
    pub(super) cancel: Option<&'a std::sync::atomic::AtomicBool>,
    pub(super) deadline: Option<std::time::Instant>,
    pub(super) aborted: bool,
    pub(super) deps_watch: Option<&'a self::deps::Deps>,
    /// 区域物化实际读取的单元格数（测试/诊断用）
    pub range_reads: usize,
    /// 区域聚合结果缓存
    agg_cache: FxHashMap<AggCacheKey, FValue>,
    /// 区域缓存已占用的值数量，防止把逐行累积的区间全缓存下来
    cache_vals: usize,
    count_indexes: functions::CountIndexes,
    cache_order: std::collections::BTreeSet<(u64, RangeKey)>,
    cache_clock: u64,
    criteria_cache: FxHashMap<CriteriaKey, FValue>,
    grouped_criteria: [functions::GroupedCriteria; 2],
    ordered_criteria: conditional_index::OrderedCriteria,
    match_indexes: conditional_index::MatchIndexes,
    cond_col_cache: FxHashMap<RangeKey, Option<std::sync::Arc<lookup_cache::SharedCondColumn>>>,
    sorted_nums_cache: FxHashMap<RangeKey, Option<std::sync::Arc<Vec<f64>>>>,
    sorted_nums_depth: u32,
    sum_prefixes: FxHashMap<PrefixKey, SumPrefixes>,
    sum_ends: FxHashMap<PrefixKey, i64>,
    prefix_values: usize,
    /// Expanding-prefix conditional (`=COUNTIF($A$2:A2, A2)` / `=SUMIF($A$2:A2, A2, $B$2:B2)`)
    /// anchor tracking (`Some(first_r2)` after first hit, `None` once confirmed expanding),
    /// formula-readiness cache, and per-key running prefix-sum cache.
    expanding_cond_ends: FxHashMap<(usize, i64, i64), Option<i64>>,
    expanding_cond_ready: FxHashMap<(usize, i64, i64, i64), bool>,
    /// Expanding/sliding exact lookup (`=XLOOKUP(A2,$A$1:A1,...)`, `=VLOOKUP(A2,$A$1:B1,2,0)`,
    /// `=MATCH(A2,$A$1:A1,0)`) column tracker: `Some((r1, r2))` after first span, `None` once confirmed varying.
    expanding_lookup_ranges: FxHashMap<(usize, i64), Option<(i64, i64)>>,
    expanding_sumif_prefixes: FxHashMap<(RangeKey, RangeKey, CritCacheKey), Vec<f64>>,
    expanding_sumif_floats: usize,
    /// Per-recalc cached pivot source column scans for `GETPIVOTDATA`.
    pivot_src_col_scans: FxHashMap<(usize, u32, u32, u32), grouped::PivotSrcColScan>,
    pub agg_hits: u64,
    pub agg_miss: u64,
}

#[derive(Clone, Debug)]
pub enum Arg {
    Val(FValue),
    Range { values: std::sync::Arc<Vec<FValue>>, rows: usize, cols: usize },
}

impl Arg {
    /// 借用形式：聚合函数用这个，避免每次调用都复制整块区域
    pub fn slice(&self) -> &[FValue] {
        match self {
            Arg::Range { values, .. } => values.as_slice(),
            Arg::Val(FValue::Array(a)) => a.data.as_slice(),
            Arg::Val(v) => std::slice::from_ref(v),
        }
    }

    /// 零拷贝二维视图：区域和数组直接借用底层切片，标量才构造单元素 Cow
    pub fn grid_slice(&self) -> (usize, usize, std::borrow::Cow<'_, [FValue]>) {
        match self {
            Arg::Range { values, rows, cols } => (*rows, *cols, std::borrow::Cow::Borrowed(values.as_slice())),
            Arg::Val(FValue::Array(a)) => (a.rows, a.cols, std::borrow::Cow::Borrowed(a.data.as_slice())),
            Arg::Val(v) => (1, 1, std::borrow::Cow::Borrowed(std::slice::from_ref(v))),
        }
    }

    pub fn values(&self) -> Vec<FValue> {
        match self {
            Arg::Val(FValue::Array(a)) => a.data.as_ref().clone(),
            Arg::Val(v) => vec![v.clone()],
            Arg::Range { values, .. } => (**values).clone(),
        }
    }
    pub fn first(&self) -> FValue {
        match self {
            Arg::Val(v) => v.scalar(),
            Arg::Range { values, .. } => values.first().cloned().unwrap_or(FValue::Empty),
        }
    }
    /// 统一成 (行, 列, 数据) 网格，供数组函数使用
    pub fn grid(&self) -> (usize, usize, Vec<FValue>) {
        match self {
            Arg::Val(FValue::Array(a)) => (a.rows, a.cols, a.data.as_ref().clone()),
            Arg::Val(v) => (1, 1, vec![v.scalar()]),
            Arg::Range { values, rows, cols } => (*rows, *cols, (**values).clone()),
        }
    }
    /// 数字序列（区域内忽略空/文本/布尔，与 SUM 一致）
    pub fn numbers(&self) -> Result<Vec<f64>, ErrKind> {
        let mut out = Vec::new();
        match self {
            Arg::Val(FValue::Array(a)) => {
                for v in a.data.iter() {
                    match v {
                        FValue::Number(n) => out.push(*n),
                        FValue::Error(e) => return Err(*e),
                        _ => {}
                    }
                }
            }
            Arg::Val(v) => {
                if v.is_error() {
                    return Err(match v {
                        FValue::Error(e) => *e,
                        _ => ErrKind::Value,
                    });
                }
                match v {
                    FValue::Number(n) => out.push(*n),
                    FValue::Bool(b) => out.push(if *b { 1.0 } else { 0.0 }),
                    FValue::Text(_) => out.push(v.to_number()?),
                    _ => {}
                }
            }
            Arg::Range { values, .. } => {
                for v in values.iter() {
                    match v {
                        FValue::Number(n) => out.push(*n),
                        FValue::Error(e) => return Err(*e),
                        _ => {}
                    }
                }
            }
        }
        Ok(out)
    }
}

impl Drop for Calc<'_> {
    fn drop(&mut self) {
        if self.restore_tls {
            functions::set_current_date_system(self.prev_system);
            functions::set_now_snapshot(self.prev_now);
        }
    }
}

enum Callback {
    Builtin(FuncName),
    Lambda(std::sync::Arc<value::LambdaVal>),
    Label(FValue),
}

fn callback_builtin(raw: &str, group: bool) -> Option<&str> {
    let stripped = raw.strip_prefix("_XLETA.").unwrap_or(raw);
    let stripped = stripped.strip_prefix("_XLFN.").unwrap_or(stripped);
    let name = stripped.strip_prefix("_XLWS.").unwrap_or(stripped);
    let known = crate::is_group_reducer(name) || name == "MODE.SNGL"
        || (!group && (FuncId::from_upper(name).is_known_builtin() || functions::listed_builtin(name)));
    known.then_some(name)
}

/// Includes legacy Analysis ToolPak functions now implemented directly by CELLAN.
pub(crate) fn supports_biff_addin_name(name: &str) -> bool {
    if name.bytes().any(|b| b.is_ascii_lowercase()) {
        return callback_builtin(&name.to_ascii_uppercase(), false).is_some();
    }
    callback_builtin(name, false).is_some()
}

impl<'a> Calc<'a> {
    pub fn new(wb: &'a Workbook) -> Self {
        let prev_system = functions::current_date_system();
        functions::set_current_date_system(wb.date_system);
        let prev_now = functions::now_snapshot();
        let snap = match prev_now {
            Some(v) => v,
            None => {
                let now = functions::now_serial_uncached_in(wb.date_system);
                functions::set_now_snapshot(Some(now));
                now
            }
        };
        let ctx = functions::EvalCtx {
            date_system: wb.date_system,
            compatibility_version: wb.compatibility_version,
            now_snapshot: Some(snap),
        };
        Self::with_ctx(wb, ctx, true, prev_system, prev_now, None, None)
    }

    /// Evaluator for read-only overlay expressions (such as conditional formatting)
    /// that reads already-computed worksheet formula caches instead of recomputing
    /// referenced formula dependency trees.
    pub fn new_cached(wb: &'a Workbook) -> Self {
        let mut calc = Self::new(wb);
        calc.use_cached_cells = true;
        calc
    }

    pub(crate) fn new_worker(
        wb: &'a Workbook,
        ctx: functions::EvalCtx,
        scope: Option<&'a HashSet<deps::CellKey>>,
        shared: Option<&'a SharedCalcCaches>,
    ) -> Self {
        Self::with_ctx(wb, ctx, false, wb.date_system, None, scope, shared)
    }

    fn with_ctx(
        wb: &'a Workbook,
        ctx: functions::EvalCtx,
        restore_tls: bool,
        prev_system: crate::model::DateSystem,
        prev_now: Option<f64>,
        scope: Option<&'a HashSet<deps::CellKey>>,
        shared: Option<&'a SharedCalcCaches>,
    ) -> Self {
        let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
        let sheet_index_map = match shared {
            Some(s) => s.sheet_index_for(wb),
            None => SheetNameIndex::build_if_needed(wb).map(std::sync::Arc::new),
        };
        let name_index = match shared {
            Some(s) => s.name_index_for(wb),
            None => NameIndex::build_if_needed(wb).map(std::sync::Arc::new),
        };
        let static_name_ranges = if wb.names.is_empty() {
            None
        } else {
            Some(match shared {
                Some(s) => s.static_name_ranges_for(wb),
                None => std::sync::Arc::new(build_static_name_ranges(wb)),
            })
        };
        Self {
            wb,
            ctx,
            restore_tls,
            shared,
            parallel_values: None,
            batch_results: None,
            memo: FxHashMap::default(),
            memo_overflow: FxHashMap::default(),
            visiting: FxHashSet::default(),
            visiting_overflow: FxHashSet::default(),
            env_stack: Vec::new(),
            env_extra: Vec::new(),
            crop_floor: None,
            crop_exact_rows: None,
            traced_image_ids: None,
            lambda_slots: 0,
            cur: (0, 0),
            ref_offset: (0, 0),
            has_tables,
            sheet_index_map,
            name_index,
            static_name_ranges,
            array_index: None,
            range_cache: FxHashMap::default(),
            bounds: FxHashMap::default(),
            col_bounds: FxHashMap::default(),
            ext_bounds: FxHashMap::default(),
            ext_range_cache: FxHashMap::default(),
            ext_lookup_index: FxHashMap::default(),
            lookup_index: FxHashMap::default(),
            expr_lookup_index: FxHashMap::default(),
            approx_positions: FxHashMap::default(),
            approx_col_cache: FxHashMap::default(),
            xlookup_sorted_cache: FxHashMap::default(),
            position_count: 0,
            scope,
            fast_scope: None,
            use_cached_cells: false,
            cancel: None,
            deadline: None,
            aborted: false,
            deps_watch: None,
            scheduling: false,
            requested: None,
            range_remainder: None,
            active_names: FxHashSet::default(),
            named_calls: Vec::new(),
            agg_cache: FxHashMap::default(),
            cache_vals: 0,
            count_indexes: Default::default(),
            depth: 0,
            range_reads: 0,
            cache_order: Default::default(),
            cache_clock: 0,
            criteria_cache: FxHashMap::default(),
            grouped_criteria: Default::default(),
            ordered_criteria: Default::default(),
            match_indexes: Default::default(),
            cond_col_cache: FxHashMap::default(),
            sorted_nums_cache: FxHashMap::default(),
            sorted_nums_depth: 0,
            sum_prefixes: FxHashMap::default(),
            sum_ends: FxHashMap::default(),
            prefix_values: 0,
            expanding_cond_ends: FxHashMap::default(),
            expanding_cond_ready: FxHashMap::default(),
            expanding_lookup_ranges: FxHashMap::default(),
            expanding_sumif_prefixes: FxHashMap::default(),
            expanding_sumif_floats: 0,
            pivot_src_col_scans: FxHashMap::default(),
            agg_hits: 0,
            agg_miss: 0,
            cur_sheet: 0,
            volatile_values: FxHashMap::default(),
            volatile_counts: FxHashMap::default(),
            prev_system,
            prev_now,
        }
    }

    #[inline]
    pub(super) fn check_abort(&mut self) -> bool {
        if self.aborted {
            return true;
        }
        if self
            .cancel
            .is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
            || self
                .deadline
                .is_some_and(|d| std::time::Instant::now() >= d)
        {
            self.aborted = true;
            return true;
        }
        false
    }

    #[inline]
    fn has_memo(&self, key: deps::CellKey) -> bool {
        let in_local = if let Some(pk) = PackedCellKey::pack(key) {
            self.memo.contains_key(&pk)
        } else {
            self.memo_overflow.contains_key(&key)
        };
        in_local || self.batch_results.is_some_and(|br| br.is_ready(key))
    }

    #[inline]
    fn get_memo(&self, key: deps::CellKey) -> Option<&FValue> {
        let local = if let Some(pk) = PackedCellKey::pack(key) {
            self.memo.get(&pk)
        } else {
            self.memo_overflow.get(&key)
        };
        local.or_else(|| self.batch_results.and_then(|br| br.get(key)))
    }

    #[inline]
    pub(super) fn insert_memo(&mut self, key: deps::CellKey, val: FValue) {
        if let Some(pk) = PackedCellKey::pack(key) {
            self.memo.insert(pk, val);
        } else {
            self.memo_overflow.insert(key, val);
        }
    }

    #[inline]
    fn remove_memo(&mut self, key: deps::CellKey) {
        if let Some(pk) = PackedCellKey::pack(key) {
            self.memo.remove(&pk);
        } else {
            self.memo_overflow.remove(&key);
        }
    }

    #[inline]
    pub(super) fn trim_memo_if_large(&mut self) {
        if self.memo.len() >= 4096 {
            self.memo.clear();
            if !self.memo_overflow.is_empty() {
                self.memo_overflow.clear();
            }
        }
    }

    #[inline]
    fn has_visiting(&self, key: deps::CellKey) -> bool {
        if let Some(pk) = PackedCellKey::pack(key) {
            self.visiting.contains(&pk)
        } else {
            self.visiting_overflow.contains(&key)
        }
    }

    #[inline]
    fn insert_visiting(&mut self, key: deps::CellKey) -> bool {
        if let Some(pk) = PackedCellKey::pack(key) {
            self.visiting.insert(pk)
        } else {
            self.visiting_overflow.insert(key)
        }
    }

    #[inline]
    fn remove_visiting(&mut self, key: deps::CellKey) {
        if let Some(pk) = PackedCellKey::pack(key) {
            self.visiting.remove(&pk);
        } else {
            self.visiting_overflow.remove(&key);
        }
    }

    #[inline]
    fn clear_visiting(&mut self) {
        self.visiting.clear();
        if !self.visiting_overflow.is_empty() {
            self.visiting_overflow.clear();
        }
    }

    #[inline]
    fn in_scope(&self, key: deps::CellKey) -> bool {
        if self.use_cached_cells {
            false
        } else if let Some(fs) = self.fast_scope {
            fs.contains(key)
        } else if let Some(s) = self.scope {
            s.contains(&key)
        } else {
            true
        }
    }

    #[inline]
    fn outside_scope(&self, key: deps::CellKey) -> bool {
        !self.in_scope(key)
    }

    #[inline]
    fn r_row(&self, r: &RefExpr) -> i64 {
        if r.row_abs { r.row } else { r.row + self.ref_offset.0 }
    }

    #[inline]
    fn r_col(&self, r: &RefExpr) -> i64 {
        if r.col_abs { r.col } else { r.col + self.ref_offset.1 }
    }

    #[inline]
    pub(super) fn eval_node_shifted(&mut self, node: &Node, si: usize, dr: i64, dc: i64) -> FValue {
        let prev = self.ref_offset;
        self.ref_offset = (dr, dc);
        let out = self.eval_node(node, si);
        self.ref_offset = prev;
        out
    }

    #[inline]
    pub(super) fn reset_partial(&mut self, key: deps::CellKey) {
        self.requested = None;
        self.range_remainder = None;
        self.clear_visiting();
        self.active_names.clear();
        self.named_calls.clear();
        self.lambda_slots = 0;
        self.env_stack.clear();
        self.env_extra.clear();
        self.crop_floor = None;
        self.crop_exact_rows = None;
        self.remove_memo(key);
    }

    /// 本次求值实际读取的区域单元格数；用于验证整行/整列没有逐格扫全表。
    pub fn range_reads(&self) -> usize {
        self.range_reads
    }

    /// Resolve computed WPS image IDs in the same cell and LET/LAMBDA environment as recalculation.
    pub(crate) fn collect_image_ids(&mut self, si: usize, row: u32, col: u32, ids: &mut HashSet<String>) {
        self.traced_image_ids = Some(std::mem::take(ids));
        self.cell_value(si, row, col);
        *ids = self.traced_image_ids.take().unwrap_or_default();
    }

    fn sheet_index(&self, name: Option<&str>, cur: usize) -> Result<usize, ErrKind> {
        match name {
            None => Ok(cur),
            Some(n) => {
                if let Some(ref idx) = self.sheet_index_map {
                    idx.find(n).ok_or(ErrKind::Ref)
                } else {
                    self.wb
                        .sheets
                        .iter()
                        .position(|s| s.name.eq_ignore_ascii_case(n))
                        .ok_or(ErrKind::Ref)
                }
            }
        }
    }

    /// 三维引用包含的 sheet 下标（按当前表标签顺序，含首尾）。
    fn three_d_indices(&self, r: &RefExpr) -> Result<Vec<usize>, ErrKind> {
        let start = r.sheet.as_deref().ok_or(ErrKind::Ref)?;
        let end = r.sheet2.as_deref().ok_or(ErrKind::Ref)?;
        let a = self.sheet_index(Some(start), 0)?;
        let b = self.sheet_index(Some(end), 0)?;
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        Ok((lo..=hi).collect())
    }

    fn ext_sheet_bounds(&mut self, li: usize, slot: usize) -> (u32, u32) {
        if let Some(&b) = self.ext_bounds.get(&(li, slot)) {
            return b;
        }
        if let Some(shared) = self.shared
            && let Some(b) = shared.get_ext_bounds(li, slot)
        {
            self.ext_bounds.insert((li, slot), b);
            return b;
        }
        let link = &self.wb.links[li];
        if let Some(sh) = self.wb.sheets.first()
            && let Some(b) = sh.shared_lookup.get_ext_bounds(&link.cache.0, slot)
        {
            self.ext_bounds.insert((li, slot), b);
            if let Some(shared) = self.shared {
                shared.put_ext_bounds(li, slot, b);
            }
            return b;
        }
        let mut max_r = 0u32;
        let mut max_c = 0u32;
        for &(_, r, c) in link
            .cache
            .range((slot, 0, 0)..=(slot, u32::MAX, u32::MAX))
            .map(|(k, _)| k)
        {
            max_r = max_r.max(r);
            max_c = max_c.max(c);
        }
        let b = (max_r, max_c);
        self.ext_bounds.insert((li, slot), b);
        if let Some(sh) = self.wb.sheets.first() {
            sh.shared_lookup.put_ext_bounds(&link.cache.0, slot, b);
        }
        if let Some(shared) = self.shared {
            shared.put_ext_bounds(li, slot, b);
        }
        b
    }

    /// 外部引用单格（已解偏移坐标）：从 links 的缓存里取；没有缓存（链接没解析过）就是 #REF!
    fn link_cell_at(&self, book: Option<&str>, sheet: Option<&str>, row: i64, col: i64) -> FValue {
        if row < 0 || col < 0 {
            return FValue::Error(ErrKind::Ref);
        }
        let Some(li) = crate::xlinks::resolve_book(self.wb, book.unwrap_or("")) else {
            return FValue::Error(ErrKind::Ref);
        };
        let link = &self.wb.links[li];
        if link.cache.is_empty() && !link.refreshed {
            return FValue::Error(ErrKind::Ref);
        }
        let Some(slot) = crate::xlinks::sheet_slot(link, sheet) else {
            return FValue::Error(ErrKind::Ref);
        };
        match link.cache.get(&(slot, row as u32, col as u32)) {
            Some(v) => to_fvalue(v),
            None => FValue::Empty,
        }
    }

    /// 外部引用单格：从 links 的缓存里取；没有缓存（链接没解析过）就是 #REF!
    fn link_cell(&self, r: &RefExpr) -> FValue {
        self.link_cell_at(r.book.as_deref(), r.sheet.as_deref(), self.r_row(r), self.r_col(r))
    }

    /// 外部引用区域（已解偏移坐标）：按缓存矩形取，缺的格当空（带 O(log K) BTreeMap 切片与缓存）
    fn link_range_coords(
        &mut self,
        book: Option<&str>,
        sheet: Option<&str>,
        ar: i64,
        ac: i64,
        br: i64,
        bc: i64,
    ) -> Result<Arg, ErrKind> {
        let Some(li) = crate::xlinks::resolve_book(self.wb, book.unwrap_or("")) else {
            return Err(ErrKind::Ref);
        };
        if self.wb.links[li].cache.is_empty() && !self.wb.links[li].refreshed {
            return Err(ErrKind::Ref);
        }
        let Some(slot) = crate::xlinks::sheet_slot(&self.wb.links[li], sheet) else {
            return Err(ErrKind::Ref);
        };
        let r1 = ar.min(br).max(0) as u32;
        let c1 = ac.min(bc).max(0) as u32;
        let mut r2 = ar.max(br).max(0) as u32;
        let mut c2 = ac.max(bc).max(0) as u32;
        let full_cols = c1 == 0 && c2 == 16_383;
        let full_rows = r1 == 0 && r2 == 1_048_575;
        let huge = (r2 as u64 - r1 as u64 + 1) * (c2 as u64 - c1 as u64 + 1) > 200_000;
        if full_cols || full_rows || huge {
            let (max_r, max_c) = self.ext_sheet_bounds(li, slot);
            if full_rows || huge {
                r2 = r2.min(max_r);
            }
            if full_cols || huge {
                c2 = c2.min(max_c);
            }
            if r1 > r2 || c1 > c2 {
                return Ok(Arg::Range {
                    values: std::sync::Arc::new(Vec::new()),
                    rows: 0,
                    cols: 0,
                });
            }
        }
        let rows = (r2 - r1 + 1) as usize;
        let cols = (c2 - c1 + 1) as usize;
        let total = checked_array_len(rows, cols, MAX_ARRAY_CELLS)?;
        let ekey = (li, slot, r1, c1, r2, c2);
        if let Some(cached) = self.ext_range_cache.get(&ekey) {
            return Ok(Arg::Range {
                values: cached.clone(),
                rows,
                cols,
            });
        }
        if let Some(shared) = self.shared
            && let Some(cached) = shared.get_ext_range(&ekey)
        {
            if self.ext_range_cache.len() >= 16 {
                self.ext_range_cache.clear();
            }
            self.ext_range_cache.insert(ekey, cached.clone());
            return Ok(Arg::Range {
                values: cached,
                rows,
                cols,
            });
        }
        let link = &self.wb.links[li];
        let mut vals = vec![FValue::Empty; total];
        for (&(_, r, c), v) in link.cache.range((slot, r1, c1)..=(slot, r2, c2)) {
            if c >= c1 && c <= c2 {
                vals[(r - r1) as usize * cols + (c - c1) as usize] = to_fvalue(v);
            }
        }
        let arc_vals = std::sync::Arc::new(vals);
        if rows * cols <= 1_000_000 {
            if let Some(shared) = self.shared {
                shared.put_ext_range(ekey, &arc_vals);
            }
            if self.ext_range_cache.len() >= 16 {
                self.ext_range_cache.clear();
            }
            self.ext_range_cache.insert(ekey, arc_vals.clone());
        }
        Ok(Arg::Range {
            values: arc_vals,
            rows,
            cols,
        })
    }

    /// 外部引用区域：按缓存矩形取，缺的格当空
    fn link_range(&mut self, a: &RefExpr, b: &RefExpr) -> Result<Arg, ErrKind> {
        self.link_range_coords(
            a.book.as_deref().or(b.book.as_deref()),
            a.sheet.as_deref().or(b.sheet.as_deref()),
            self.r_row(a),
            self.r_col(a),
            self.r_row(b),
            self.r_col(b),
        )
    }

    /// 外部工作簿三维区间 `[1]First:Third!A1` 的 `sheetId` 范围（按 `link.sheets` 顺序）。
    fn link_three_d_slots(
        &self,
        link: &crate::xlinks::ExternalBook,
        r: &RefExpr,
    ) -> Result<Vec<usize>, ErrKind> {
        let start = r.sheet.as_deref().ok_or(ErrKind::Ref)?.trim().trim_matches('\'');
        let end = r.sheet2.as_deref().ok_or(ErrKind::Ref)?.trim().trim_matches('\'');
        let a = link
            .sheets
            .iter()
            .position(|s| s.eq_ignore_ascii_case(start))
            .ok_or(ErrKind::Ref)?;
        let b = link
            .sheets
            .iter()
            .position(|s| s.eq_ignore_ascii_case(end))
            .ok_or(ErrKind::Ref)?;
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        Ok((lo..=hi).collect())
    }

    /// 外部工作簿三维单格 `[1]First:Third!A1` → 纵向数组，供 SUM / AVERAGE / MAX / MIN 等聚合函数统一消费。
    fn link_three_d_cell(&self, r: &RefExpr) -> FValue {
        let row = self.r_row(r);
        let col = self.r_col(r);
        if row < 0 || col < 0 {
            return FValue::Error(ErrKind::Ref);
        }
        let Some(li) = crate::xlinks::resolve_book(self.wb, r.book.as_deref().unwrap_or("")) else {
            return FValue::Error(ErrKind::Ref);
        };
        let link = &self.wb.links[li];
        if link.cache.is_empty() && !link.refreshed {
            return FValue::Error(ErrKind::Ref);
        }
        let slots = match self.link_three_d_slots(link, r) {
            Ok(v) => v,
            Err(e) => return FValue::Error(e),
        };
        let mut vals = Vec::with_capacity(slots.len());
        for slot in slots {
            let v = match link.cache.get(&(slot, row as u32, col as u32)) {
                Some(v) => to_fvalue(v),
                None => FValue::Empty,
            };
            vals.push(v);
        }
        FValue::Array(std::sync::Arc::new(value::Array::new(vals.len().max(1), 1, vals)))
    }

    /// 外部工作簿三维区域 `[1]First:Third!A1:B2` → 纵向拼接的多表二维网格。
    fn link_three_d_range(&mut self, a: &RefExpr, b: &RefExpr) -> Result<FValue, ErrKind> {
        let book = a.book.as_deref().or(b.book.as_deref()).unwrap_or("");
        let Some(li) = crate::xlinks::resolve_book(self.wb, book) else {
            return Err(ErrKind::Ref);
        };
        if self.wb.links[li].cache.is_empty() && !self.wb.links[li].refreshed {
            return Err(ErrKind::Ref);
        }
        let rep = if a.sheet2.is_some() { a } else { b };
        let slots = self.link_three_d_slots(&self.wb.links[li], rep)?;
        let (ar, ac) = (self.r_row(a), self.r_col(a));
        let (br, bc) = (self.r_row(b), self.r_col(b));
        let r1 = ar.min(br).max(0) as u32;
        let c1 = ac.min(bc).max(0) as u32;
        let mut r2 = ar.max(br).max(0) as u32;
        let mut c2 = ac.max(bc).max(0) as u32;
        let full_cols = c1 == 0 && c2 == 16_383;
        let full_rows = r1 == 0 && r2 == 1_048_575;
        let huge = (r2 as u64 - r1 as u64 + 1) * (c2 as u64 - c1 as u64 + 1) > 200_000;
        if full_cols || full_rows || huge {
            let mut max_r = 0u32;
            let mut max_c = 0u32;
            for &s in &slots {
                let (sr, sc) = self.ext_sheet_bounds(li, s);
                max_r = max_r.max(sr);
                max_c = max_c.max(sc);
            }
            if full_rows || huge {
                r2 = r2.min(max_r);
            }
            if full_cols || huge {
                c2 = c2.min(max_c);
            }
            if r1 > r2 || c1 > c2 {
                return Ok(FValue::Array(std::sync::Arc::new(value::Array::new(1, 1, vec![FValue::Empty]))));
            }
        }
        let rows_per = (r2 - r1 + 1) as usize;
        let cols = (c2 - c1 + 1) as usize;
        let link = &self.wb.links[li];
        let mut vals = vec![FValue::Empty; slots.len() * rows_per * cols];
        for (idx, &slot) in slots.iter().enumerate() {
            let sheet_base = idx * rows_per * cols;
            for (&(_, r, c), v) in link.cache.range((slot, r1, c1)..=(slot, r2, c2)) {
                if c >= c1 && c <= c2 {
                    vals[sheet_base + (r - r1) as usize * cols + (c - c1) as usize] = to_fvalue(v);
                }
            }
        }
        Ok(FValue::Array(std::sync::Arc::new(value::Array::new(
            (slots.len() * rows_per).max(1),
            cols.max(1),
            vals,
        ))))
    }

    fn defined_name_index(&self, name: &str, si: usize, scoped: bool) -> Option<usize> {
        if let Some(ref ix) = self.name_index {
            ix.find(name, si, scoped)
        } else {
            named_definition(self.wb, name, si, scoped)
        }
    }

    fn eval_defined_name(&mut self, name: &str, si: usize, scoped: bool, reference: Option<&mut ReturnedRef>) -> FValue {
        if let Some(index) = self.defined_name_index(name, si, scoped) {
            return self.eval_definition(index, si, reference);
        }
        if !scoped
            && self.has_tables
            && let Some((t_si, (r1, c1, r2, c2))) = crate::table::find_table_data_range(self.wb, name)
        {
            if let Some(marker) = reference { *marker = ReturnedRef::Local((t_si, r1.into(), c1.into(), r2.into(), c2.into())); }
            return match self.range_values_coords(t_si, r1 as i64, c1 as i64, r2 as i64, c2 as i64) {
                Ok(Arg::Range { values, rows, cols }) => {
                    if rows == 1 && cols == 1 {
                        values.first().cloned().unwrap_or(FValue::Empty)
                    } else if rows == 0 || cols == 0 {
                        FValue::Error(ErrKind::Ref)
                    } else {
                        FValue::Array(std::sync::Arc::new(value::Array::from_shared(rows, cols, values)))
                    }
                }
                Ok(Arg::Val(v)) => v,
                Err(e) => FValue::Error(e),
            };
        }
        FValue::Error(ErrKind::Name)
    }

    fn eval_definition(&mut self, index: usize, si: usize, reference: Option<&mut ReturnedRef>) -> FValue {
        let key = (index, (self.cur_sheet, self.cur.0, self.cur.1), si);
        if self.active_names.len() >= 32 || !self.active_names.insert(key) { return FValue::Error(ErrKind::Name); }
        let body = self.wb.names[index].2.trim_start_matches('=');
        let expanded = if self.has_tables && body.contains('[') {
            crate::table::expand_structured_at(self.wb, si, Some(self.cur.0), Some(self.cur.1), body)
        } else {
            None
        };
        // DA-10: Lexical scoping — LET/LAMBDA locals must never leak into workbook Defined Names.
        let saved_env = std::mem::take(&mut self.env_stack);
        let saved_extra = std::mem::take(&mut self.env_extra);
        let prev_off = self.ref_offset;
        self.ref_offset = (0, 0);
        let value = compiled::with_shifted(expanded.as_deref().unwrap_or(body), self.cur.0, self.cur.1, |node, dr, dc| {
            self.ref_offset = (dr, dc);
            self.eval_return_node(node, si, reference)
        }).unwrap_or(FValue::Error(ErrKind::Name));
        self.ref_offset = prev_off;
        self.env_stack = saved_env;
        self.env_extra = saved_extra;
        self.active_names.remove(&key);
        value
    }

    fn call_named_lambda_omitted(
        &mut self,
        name: &str,
        si: usize,
        scoped: bool,
        args: &[Arg],
        omitted: &[bool],
    ) -> FValue {
        let Some(index) = self.defined_name_index(name, si, scoped) else {
            return FValue::Error(ErrKind::Name);
        };
        let values: Vec<_> = args.iter().map(|arg| match arg {
            Arg::Val(v) => v.clone(),
            Arg::Range { rows: 1, cols: 1, .. } => arg.first(),
            Arg::Range { rows, cols, values } => FValue::Array(std::sync::Arc::new(
                value::Array::from_shared(*rows, *cols, values.clone()),
            )),
        }).collect();
        let cell = (self.cur_sheet, self.cur.0, self.cur.1);
        let frame_slots = |arity: usize| arity + 2;
        let slots = self.named_calls.iter().map(|(_, _, _, args)| frame_slots(args.len())).sum::<usize>();
        if slots + frame_slots(values.len()) > 1024 || self.named_calls.iter().any(|(i, at, sheet, v)|
            (*i, *at, *sheet) == (index, cell, si) && v == &values) {
            return FValue::Error(ErrKind::Num);
        }
        self.named_calls.push((index, cell, si, values.clone()));
        let caller = std::mem::take(&mut self.env_stack);
        let caller_extra = std::mem::take(&mut self.env_extra);
        let result = stacker::maybe_grow(256 * 1024, 2 * 1024 * 1024, || {
            match self.eval_definition(index, si, None) {
                FValue::Lambda(lambda) => {
                    self.apply_lambda_val_extra(&lambda, values, omitted, &[], si)
                }
                FValue::Error(e) => FValue::Error(e),
                _ => FValue::Error(ErrKind::Value),
            }
        });
        self.env_stack = caller;
        self.env_extra = caller_extra;
        self.named_calls.pop();
        result
    }

    fn eval_ext_defined_name(
        &mut self,
        li: usize,
        sheet: Option<&str>,
        name: &str,
        si: usize,
        reference: Option<&mut ReturnedRef>,
    ) -> FValue {
        if self.depth >= 200 {
            return FValue::Error(ErrKind::Ref);
        }
        let Some(link) = self.wb.links.get(li) else {
            return FValue::Error(ErrKind::Ref);
        };
        let want_slot = sheet.and_then(|sh| crate::xlinks::sheet_slot(link, Some(sh)));
        if sheet.is_some() && want_slot.is_none() {
            return FValue::Error(ErrKind::Ref);
        }
        let found = if let Some(slot) = want_slot {
            link.defined_names
                .iter()
                .find(|(nm, s, _)| nm.eq_ignore_ascii_case(name) && *s == Some(slot))
                .or_else(|| {
                    link.defined_names
                        .iter()
                        .find(|(nm, s, _)| nm.eq_ignore_ascii_case(name) && s.is_none())
                })
        } else {
            link.defined_names
                .iter()
                .find(|(nm, s, _)| nm.eq_ignore_ascii_case(name) && s.is_none())
        };
        let Some((_, _, refers)) = found.cloned() else {
            return FValue::Error(ErrKind::Name);
        };
        let body = refers.trim().trim_start_matches('=');
        if body.is_empty() {
            return FValue::Error(ErrKind::Name);
        }
        let Ok(mut node) = parse_normalized(body) else {
            return FValue::Error(ErrKind::Value);
        };
        let book_str = (li + 1).to_string();
        let default_sh = sheet.or_else(|| {
            self.wb
                .links
                .get(li)
                .and_then(|l| l.sheets.first().map(|s| s.as_str()))
        });
        qualify_ext_node(&mut node, &book_str, default_sh);
        let prev_off = self.ref_offset;
        self.ref_offset = (0, 0);
        self.depth += 1;
        let out = self.eval_return_node(&node, si, reference);
        self.depth -= 1;
        self.ref_offset = prev_off;
        out
    }

    pub fn cell_value(&mut self, si: usize, r: u32, c: u32) -> FValue {
        if self.scheduling {
            return self.cell_value_inner(si, r, c, false);
        }
        if self.depth >= 2 {
            return self.evaluate_stack((si, r, c));
        }
        self.depth += 1;
        let out = self.cell_value_inner(si, r, c, true);
        self.depth -= 1;
        // In parallel DAG wave evaluation, all upstream values live in `parallel_values`;
        // bounding worker-local `memo` avoids 100k+ entry growth & cache thrashing across threads.
        if self.depth == 0
            && self.parallel_values.is_some()
            && self.requested.is_none()
            && self.memo.len() >= 4096
        {
            self.memo.clear();
            if !self.memo_overflow.is_empty() {
                self.memo_overflow.clear();
            }
        }
        out
    }

    fn evaluate_stack(&mut self, root: deps::CellKey) -> FValue {
        self.scheduling = true;
        let (si, r, c) = root;
        let ready = self.cell_value_inner(si, r, c, false);
        let Some(frame) = self.requested.take() else {
            self.scheduling = false;
            return ready;
        };
        let outer = std::mem::take(&mut self.env_stack);
        let outer_extra = std::mem::take(&mut self.env_extra);
        let mut stack = vec![(frame, None::<(RangeRemainder, EvalEnvironment)>)];
        let result = loop {
            let ((key, env), remainder) = stack.last_mut().unwrap();
            if let Some((cells, bindings)) = remainder {
                let next = cells.find(|key| {
                    let (si, row, col) = *key;
                    !self.has_memo(*key)
                        && !self.has_visiting(*key)
                        && !self.parallel_values.is_some_and(|pv| pv.is_ready(*key))
                        && self.wb.sheets[si].get(row, col).is_some_and(|c| {
                            c.formula.is_some()
                                && (self.in_scope(*key) || callable_cache_candidate(&c.value))
                        })
                });
                if let Some(key) = next {
                    let frame = (key, bindings.clone());
                    stack.push((frame, None));
                    continue;
                }
                *remainder = None;
            }
            self.remove_visiting(*key);
            self.env_stack = std::mem::take(env);
            self.env_extra = vec![EnvExtra::default(); self.env_stack.len()];
            let (si, r, c) = *key;
            let value = self.cell_value_inner(si, r, c, true);
            *env = std::mem::take(&mut self.env_stack);
            self.env_extra.clear();
            if let Some(dependency) = self.requested.take() {
                self.insert_visiting(*key);
                *remainder = self.range_remainder.take().map(|cells| (cells, dependency.1.clone()));
                stack.push((dependency, None));
                continue;
            }
            stack.pop();
            if stack.is_empty() { break value; }
        };
        self.env_stack = outer;
        self.env_extra = outer_extra;
        self.scheduling = false;
        result
    }

    pub(super) fn cell_value_inner(&mut self, si: usize, r: u32, c: u32, evaluate: bool) -> FValue {
        if self.requested.is_some() { return FValue::Error(ErrKind::Ref); }
        if self.check_abort() { return FValue::Error(ErrKind::Value); }
        let key = (si, r, c);
        if (!self.memo.is_empty() || !self.memo_overflow.is_empty())
            && let Some(v) = self.get_memo(key)
        {
            return v.clone();
        }
        let cell = match self.wb.sheets.get(si).and_then(|s| s.get_view(r, c)) {
            None => return FValue::Empty,
            Some(crate::store::CellView::Number(n)) => return FValue::Number(n),
            Some(crate::store::CellView::Value(v)) => return to_fvalue(v),
            Some(crate::store::CellView::Cell(c)) => c,
        };
        let Some(f_arc) = cell.formula.as_ref() else {
            return to_fvalue(&cell.value);
        };
        if let Some(pv) = self.parallel_values
            && let Some(fv) = pv.get(key)
        {
            return fv.clone();
        }
        if let Some(br) = self.batch_results
            && let Some(fv) = br.get(key)
        {
            return fv.clone();
        }
        let outside_scope = self.outside_scope(key);
        if outside_scope && !callable_cache_candidate(&cell.value) {
            return to_fvalue(&cell.value);
        }
        if !self.insert_visiting(key) {
            CYCLE_CELLS.with(|cells| {
                cells.borrow_mut().insert(key);
            });
            if self.wb.calc_iterate {
                let prev = to_fvalue(&cell.value);
                return match prev {
                    FValue::Error(_) | FValue::Empty => FValue::number(0.0),
                    v => v,
                };
            }
            return FValue::Error(ErrKind::Circular);
        }
        if !evaluate {
            self.remove_visiting(key);
            self.requested = Some((key, self.env_stack.clone()));
            return FValue::Error(ErrKind::Ref);
        }
        let expanded = if self.has_tables && f_arc.contains('[') {
            let raw = f_arc.strip_prefix('=').unwrap_or(f_arc);
            crate::table::expand_structured_at(self.wb, si, Some(r), Some(c), raw)
        } else {
            None
        };
        let previous = (self.cur_sheet, self.cur, self.ref_offset);
        self.cur_sheet = si;
        self.cur = (r, c);
        self.ref_offset = (0, 0);
        if !self.volatile_counts.is_empty() {
            self.volatile_counts.remove(&key);
        }
        if let Some(dw) = self.deps_watch {
            dw.clear_dynamic_watch(key);
        }
        let eval_dispatch = |this: &mut Self, node: &Node, dr: i64, dc: i64, kind: compiled::ScalarKind| {
            let fast = if this.env_stack.is_empty() {
                match kind {
                    compiled::ScalarKind::SameSheet => {
                        compiled::eval_projected_scalar(node, dr, dc, &mut |_, row, col| {
                            Some(this.cell_value(si, row, col))
                        })
                    }
                    compiled::ScalarKind::CrossSheet => {
                        compiled::eval_projected_scalar(node, dr, dc, &mut |sh_opt, row, col| {
                            let target_si = match sh_opt {
                                Some(n) => this.sheet_index(Some(n), si).ok()?,
                                None => si,
                            };
                            Some(this.cell_value(target_si, row, col))
                        })
                    }
                    compiled::ScalarKind::None => None,
                }
            } else {
                None
            };
            fast.unwrap_or_else(|| this.eval_node_shifted(node, si, dr, dc))
        };
        let mut v = if let Some(ref exp) = expanded {
            compiled::with_eval_str(exp, r, c, |node, dr, dc, kind| {
                eval_dispatch(self, node, dr, dc, kind)
            })
            .unwrap_or_else(FValue::Error)
        } else {
            compiled::with_eval_arc(f_arc, r, c, |node, dr, dc, kind| {
                eval_dispatch(self, node, dr, dc, kind)
            })
            .unwrap_or_else(FValue::Error)
        };
        if outside_scope && !matches!(v, FValue::Lambda(_)) {
            v = to_fvalue(&cell.value);
        }
        let anchor = CellRef::new(r, c);
        let is_legacy_cse = self.array_anchor_rect(si, anchor).is_some();
        if !is_legacy_cse
            && let FValue::Array(a) = &v
            && array_blocked(self.wb, si, r, c, a, true)
        {
            v = FValue::Error(ErrKind::Spill);
        }
        // Excel 公式单元格结果边界：顶层公式单元格或溢出数组中的 Empty 物化为 0（表达式内部保留 Empty，`DA-9`）
        if !outside_scope {
            match &mut v {
                FValue::Empty => v = FValue::Number(0.0),
                FValue::Array(a) if a.data.iter().any(|x| matches!(x, FValue::Empty)) => {
                    let data = a
                        .data
                        .iter()
                        .map(|x| match x {
                            FValue::Empty => FValue::Number(0.0),
                            other => other.clone(),
                        })
                        .collect();
                    v = FValue::Array(std::sync::Arc::new(value::Array::new(a.rows, a.cols, data)));
                }
                _ => {}
            }
        }
        if self.wb.precision_as_displayed {
            let round = |r, c, n| {
                let style = self.wb.sheets[si].style_of(r, c);
                crate::style::displayed_precision(n, &self.wb.styles.get(style).format)
            };
            match &mut v {
                FValue::Number(n) => *n = round(r, c, *n),
                FValue::Array(a) if a.cols > 0 => {
                    let cols = a.cols;
                    for (i, v) in std::sync::Arc::make_mut(&mut std::sync::Arc::make_mut(a).data).iter_mut().enumerate() {
                        if let FValue::Number(n) = v {
                            *n = round(r + (i / cols) as u32, c + (i % cols) as u32, *n);
                        }
                    }
                }
                _ => {}
            }
        }
        (self.cur_sheet, self.cur, self.ref_offset) = previous;
        self.remove_visiting(key);
        if self.requested.is_none() && !self.aborted {
            if let Some(dw) = self.deps_watch {
                dw.mark_dynamic_evaluated(key);
            }
            self.insert_memo(key, v.clone());
        }
        v
    }

    fn array_anchor_rect(&mut self, si: usize, anchor: CellRef) -> Option<(u32, u32, u32, u32)> {
        let sh = self.wb.sheets.get(si)?;
        if sh.arrays.is_empty() {
            return None;
        }
        if sh.arrays.len() <= 8 {
            return sh.arrays.iter().find(|(a, _)| *a == anchor).map(|(_, r)| *r);
        }
        let wb = self.wb;
        let idx = self.array_index.get_or_insert_with(|| {
            wb.sheets
                .iter()
                .map(|s| {
                    let mut m = FxHashMap::with_capacity_and_hasher(s.arrays.len(), FxBuildHasher);
                    for &(a, rect) in &s.arrays {
                        m.entry(a).or_insert(rect);
                    }
                    m
                })
                .collect()
        });
        idx.get(si).and_then(|m| m.get(&anchor).copied())
    }

    fn materialized_spill(&mut self, si: usize, r: u32, c: u32) -> Option<value::Array> {
        let sh = self.wb.sheets.get(si)?;
        let anchor = CellRef::new(r, c);
        if let Some(&(rows, cols)) = sh.spill_shapes.get(&anchor) {
            if rows == 0 || cols == 0 { return None; }
            let rows_u = rows as usize;
            let cols_u = cols as usize;
            checked_array_len(rows_u, cols_u, MAX_ARRAY_CELLS).ok()?;
            let r_end = r.checked_add(rows - 1)?;
            let c_end = c.checked_add(cols - 1)?;
            if r_end >= 1_048_576 || c_end >= 16_384 {
                return None;
            }
            let data = (0..rows)
                .flat_map(|rr| (0..cols).map(move |cc| to_fvalue(&sh.value(r + rr, c + cc))))
                .collect();
            return Some(value::Array::new(rows_u, cols_u, data));
        }
        if let Some((r1, c1, r2, c2)) = self.array_anchor_rect(si, anchor) {
            let sh = &self.wb.sheets[si];
            if r1 > r2 || c1 > c2 || r2 >= 1_048_576 || c2 >= 16_384 {
                return None;
            }
            let rows = (r2 - r1 + 1) as usize;
            let cols = (c2 - c1 + 1) as usize;
            checked_array_len(rows, cols, MAX_ARRAY_CELLS).ok()?;
            let data = (r1..=r2)
                .flat_map(|rr| (c1..=c2).map(move |cc| to_fvalue(&sh.value(rr, cc))))
                .collect();
            return Some(value::Array::new(rows, cols, data));
        }
        None
    }

    fn is_dynamic_spill_formula(&self, si: usize, r: u32, c: u32) -> bool {
        self.wb
            .sheets
            .get(si)
            .and_then(|sh| sh.formula_of(r, c))
            .is_some_and(crate::formula_needs_dynamic_meta)
    }

    fn spill_value(&mut self, si: usize, r: u32, c: u32) -> FValue {
        if self.wb.sheets.get(si).is_none() {
            return FValue::Error(ErrKind::Ref);
        }
        let key = (si, r, c);
        if self.outside_scope(key) {
            if let Some(a) = self.materialized_spill(si, r, c) {
                return FValue::Array(std::sync::Arc::new(a));
            }
            if is_cached_spill_error(&self.wb.sheets[si].value(r, c)) {
                return FValue::Error(ErrKind::Spill);
            }
            if self.is_dynamic_spill_formula(si, r, c) {
                return to_fvalue(&self.wb.sheets[si].value(r, c));
            }
            return FValue::Error(ErrKind::Ref);
        }
        match self.cell_value(si, r, c) {
            FValue::Array(a) => {
                let anchor = CellRef::new(r, c);
                if self.array_anchor_rect(si, anchor).is_none()
                    && array_blocked(self.wb, si, r, c, &a, true)
                {
                    FValue::Error(ErrKind::Spill)
                } else {
                    FValue::Array(a)
                }
            }
            FValue::Error(e) => FValue::Error(e),
            other if self.is_dynamic_spill_formula(si, r, c) => other,
            _ => FValue::Error(ErrKind::Ref),
        }
    }

    fn implicit_value(&mut self, n: &Node, si: usize, reference: Option<&mut ReturnedRef>) -> FValue {
        let (value, origin) = match self.implicit_operand(n, si) {
            Ok(ImplicitOperand::Cell(sheet, row, col)) => (
                self.cell_value(sheet, row, col).scalar(),
                ReturnedRef::Local((sheet, row.into(), col.into(), row.into(), col.into())),
            ),
            Ok(ImplicitOperand::Value(value, origin)) => (value, origin),
            Err(error) => return FValue::Error(error),
        };
        if let Some(marker) = reference { *marker = origin; }
        value
    }

    fn implicit_reference(&mut self, n: &Node, si: usize) -> Result<RangeKey, ErrKind> {
        match self.implicit_operand(n, si)? {
            ImplicitOperand::Cell(sheet, row, col) => Ok((sheet, row.into(), col.into(), row.into(), col.into())),
            ImplicitOperand::Value(..) => Err(ErrKind::Value),
        }
    }

    fn implicit_operand(&mut self, n: &Node, si: usize) -> Result<ImplicitOperand, ErrKind> {
        if let Node::Range(a, b) = n
            && (a.book.is_some() || b.book.is_some())
        {
            let value = match self.range_values(a, b, si) {
                Ok(Arg::Range { values, .. }) => values.first().cloned().unwrap_or(FValue::Empty),
                Ok(Arg::Val(v)) => v.scalar(),
                Err(e) => FValue::Error(e),
            };
            return Ok(ImplicitOperand::Value(value, ReturnedRef::OtherReference));
        }
        let static_area = matches!(n, Node::Ref(_) | Node::Range(..) | Node::Spill(_) | Node::DynRange(..) | Node::Intersect(..))
            || self.resolve_range_node(n, si).is_some();
        if !static_area {
            let mut origin = ReturnedRef::Value;
            let v = self.eval_return_node(n, si, Some(&mut origin));
            if let ReturnedRef::Local((idx,r1,c1,r2,c2)) = origin {
                if let Some(dw) = self.deps_watch {
                    dw.record_dynamic_watch((self.cur_sheet, self.cur.0, self.cur.1), idx, r1, c1, r2, c2);
                }
                return self.implicit_rect(idx,r1,c1,r2,c2);
            }
            return Ok(ImplicitOperand::Value(v.scalar(), origin));
        }
        match self.resolve_node_rect(n, si) {
            Ok((idx, r1, c1, r2, c2)) => {
                if !matches!(n, Node::Ref(_) | Node::Range(..))
                    && let Some(dw) = self.deps_watch
                {
                    dw.record_dynamic_watch((self.cur_sheet, self.cur.0, self.cur.1), idx, r1, c1, r2, c2);
                }
                self.implicit_rect(idx, r1, c1, r2, c2)
            }
            Err(e) => Err(e),
        }
    }

    fn implicit_rect(&self, idx: usize, r1: i64, c1: i64, r2: i64, c2: i64) -> Result<ImplicitOperand, ErrKind> {
        if r1 < 0 || c1 < 0 || r1 > r2 || c1 > c2 || r2 > 1_048_575 || c2 > 16_383 {
            return Err(ErrKind::Value);
        }
        let (fr, fc) = (self.cur.0 as i64, self.cur.1 as i64);
        let target = if r1 == r2 && c1 == c2 {
            Some((r1 as u32, c1 as u32))
        } else if r1 == r2 {
            if fc >= c1 && fc <= c2 {
                Some((r1 as u32, fc as u32))
            } else {
                None
            }
        } else if c1 == c2 {
            if fr >= r1 && fr <= r2 {
                Some((fr as u32, c1 as u32))
            } else {
                None
            }
        } else if fr >= r1 && fr <= r2 && fc >= c1 && fc <= c2 {
            Some((fr as u32, fc as u32))
        } else {
            None
        };
        target.map(|(r, c)| ImplicitOperand::Cell(idx, r, c)).ok_or(ErrKind::Value)
    }

    fn materialize_single_col_pages(&mut self, key: RangeKey, length: usize) -> Option<Vec<FValue>> {
        let (si, r1_i, c1_i, r2_i, c2_i) = key;
        if c1_i != c2_i || r1_i < 0 || c1_i < 0 || r2_i < r1_i {
            return None;
        }
        let sheet = self.wb.sheets.get(si)?;
        let (r1, r2, col) = (r1_i as u32, r2_i as u32, c1_i as u32);
        let pages = sheet.cf_pages((r1, col, r2, col));
        let mut check_cursor = self.parallel_values.map(|pv| pv.col_cursor(si, col, r1));
        for p in &pages {
            let crate::store::ColSlab::Mixed(cs) = p.cells.as_ref() else {
                continue; // O(1) skip: Numbers and Values slabs never contain formulas!
            };
            if !cs.has_formula_in(p.start, p.end) {
                continue;
            }
            if cs
                .try_for_each_occupied_in(p.start, p.end, |ro, cell| {
                    if cell.formula.is_some() {
                        let abs_row = p.page * crate::store::PAGE_ROWS + ro as u32;
                        let k = (si, abs_row, col);
                        if self.has_memo(k) {
                            return Ok(());
                        }
                        if check_cursor.as_mut().is_some_and(|cur| cur.get(abs_row).is_some()) {
                            return Ok(());
                        }
                        let out_of_scope_valid = self.outside_scope(k)
                            && !callable_cache_candidate(&cell.value);
                        if !out_of_scope_valid {
                            return Err(());
                        }
                    }
                    Ok(())
                })
                .is_err()
            {
                return None;
            }
        }
        let mut values = vec![FValue::Empty; length];
        let mut fill_cursor = self.parallel_values.map(|pv| pv.col_cursor(si, col, r1));
        for (pi, p) in pages.iter().enumerate() {
            if (pi & 31) == 31 && self.check_abort() {
                return None;
            }
            let page_base = p.page * crate::store::PAGE_ROWS;
            match p.cells.as_ref() {
                crate::store::ColSlab::Numbers(ns) => {
                    let span = p.end - p.start;
                    let dst_base = (page_base + p.start as u32 - r1) as usize;
                    if crate::store::NumberSlab::all_present_in(&ns.present, p.start, span) {
                        for (i, &n) in ns.values[p.start..p.end].iter().enumerate() {
                            values[dst_base + i] = FValue::Number(n);
                        }
                    } else {
                        for ro in p.start..p.end {
                            if (ns.present[ro / 64] & (1u64 << (ro % 64))) != 0 {
                                let idx = (page_base + ro as u32 - r1) as usize;
                                values[idx] = FValue::Number(ns.values[ro]);
                            }
                        }
                    }
                }
                crate::store::ColSlab::Values(vs) => {
                    vs.for_each_occupied_in(p.start, p.end, |ro, v| {
                        let idx = (page_base + ro as u32 - r1) as usize;
                        values[idx] = to_fvalue(v);
                    });
                }
                crate::store::ColSlab::Mixed(cs) => {
                    cs.for_each_occupied_in(p.start, p.end, |ro, cell| {
                        let abs_row = page_base + ro as u32;
                        let idx = (abs_row - r1) as usize;
                        let fv = if cell.formula.is_some() {
                            let k = (si, abs_row, col);
                            if let Some(m) = self.get_memo(k) {
                                m.scalar()
                            } else if let Some(val) =
                                fill_cursor.as_mut().and_then(|cur| cur.get(abs_row))
                            {
                                val.scalar()
                            } else {
                                to_fvalue(&cell.value)
                            }
                        } else {
                            to_fvalue(&cell.value)
                        };
                        values[idx] = fv;
                    });
                }
            }
        }
        self.range_reads += length;
        Some(values)
    }

    fn materialize_range(&mut self, key: RangeKey, length: usize) -> Result<std::sync::Arc<Vec<FValue>>, ErrKind> {
        if self.requested.is_some() { return Err(ErrKind::Ref); }
        if length > MAX_ARRAY_CELLS { return Err(ErrKind::Num); }
        if let Some(values) = self.cache_get(key) { return Ok(values); }
        if let Some(shared) = self.shared
            && let Some(values) = shared.get_range(key)
        {
            return Ok(self.cache_put(key, values));
        }
        if length >= 64 && key.2 == key.4 {
            // Leaf-only single-flight lock for large single-column materializations (`>= 256` rows)
            // prevents 24 workers evaluating `SUMPRODUCT` / array formulas over the same column
            // from simultaneously allocating and populating duplicate `Vec<FValue>` buffers.
            // `materialize_single_col_pages` never calls `cell_value` or other `*_build_mu` locks.
            let _sf = if length >= 256 {
                self.shared.map(|s| {
                    s.range_build_mu[SharedCalcCaches::shard_idx(&key)]
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                })
            } else {
                None
            };
            if _sf.is_some()
                && let Some(shared) = self.shared
                && let Some(values) = shared.get_range(key)
            {
                drop(_sf);
                return Ok(self.cache_put(key, values));
            }
            if let Some(values) = self.materialize_single_col_pages(key, length) {
                let arc = std::sync::Arc::new(values);
                if let Some(shared) = self.shared {
                    shared.put_range(key, &arc);
                }
                drop(_sf);
                return Ok(self.cache_put(key, arc));
            }
        }
        if self.aborted {
            return Err(ErrKind::Value);
        }
        let mut values = Vec::with_capacity(length);
        let (si, r1, c1, r2, c2) = key;
        let mut step = 0usize;
        for row in r1..=r2 {
            for col in c1..=c2 {
                if (step & 8191) == 8191 && self.check_abort() {
                    return Err(ErrKind::Value);
                }
                step += 1;
                self.range_reads += 1;
                values.push(self.cell_value(si, row as u32, col as u32).scalar());
                if self.aborted {
                    return Err(ErrKind::Value);
                }
                if self.requested.is_some() {
                    self.range_remainder = Some(RangeRemainder { range: key, offsets: values.len()..length });
                    return Err(ErrKind::Ref);
                }
            }
        }
        let arc = std::sync::Arc::new(values);
        if !self.aborted {
            if let Some(shared) = self.shared {
                shared.put_range(key, &arc);
            }
            return Ok(self.cache_put(key, arc));
        }
        Ok(arc)
    }

    fn collect_full_axis_bounds(&mut self, nodes: &[Node], si: usize) -> Option<(u32, u32)> {
        fn visit(
            this: &mut Calc<'_>,
            node: &Node,
            si: usize,
            first_sheet: &mut Option<usize>,
            multi_sheet: &mut bool,
            max_r: &mut u32,
            max_c: &mut u32,
        ) {
            match node {
                Node::Range(a, b)
                    if a.book.is_none()
                        && b.book.is_none()
                        && a.sheet2.is_none()
                        && b.sheet2.is_none() =>
                {
                    let (ar, ac) = (this.r_row(a), this.r_col(a));
                    let (br, bc) = (this.r_row(b), this.r_col(b));
                    let (r1, c1) = (ar.min(br).max(0), ac.min(bc).max(0));
                    let (r2, c2) = (ar.max(br).max(0), ac.max(bc).max(0));
                    let full_rows = r1 == 0 && r2 == 1_048_575;
                    let full_cols = c1 == 0 && c2 == 16_383;
                    let span_r = r2 - r1 + 1;
                    let span_c = c2 - c1 + 1;
                    let area = span_r.saturating_mul(span_c);
                    let huge = span_r > 200_000
                        || (span_c > 256 && area > 200_000)
                        || (span_r > 256 && area > 4_000_000);
                    if (full_rows || full_cols || huge)
                        && let Ok(sidx) = this.sheet_index(a.sheet.as_deref().or(b.sheet.as_deref()), si)
                    {
                        if let Some(prev) = *first_sheet {
                            if prev != sidx {
                                *multi_sheet = true;
                            }
                        } else {
                            *first_sheet = Some(sidx);
                        }
                        let (sr, sc) = this.sheet_bounds(sidx);
                        *max_r = (*max_r).max(sr);
                        *max_c = (*max_c).max(sc);
                    }
                }
                Node::Unary(_, inner) | Node::Percent(inner) | Node::Implicit(inner) => {
                    visit(this, inner, si, first_sheet, multi_sheet, max_r, max_c);
                }
                Node::Binary(_, l, r) | Node::DynRange(l, r) | Node::Intersect(l, r) => {
                    visit(this, l, si, first_sheet, multi_sheet, max_r, max_c);
                    visit(this, r, si, first_sheet, multi_sheet, max_r, max_c);
                }
                Node::Func(_, args) | Node::Union(args) => {
                    for a in args {
                        visit(this, a, si, first_sheet, multi_sheet, max_r, max_c);
                    }
                }
                _ => {}
            }
        }
        let mut first_sheet = None;
        let mut multi_sheet = false;
        let mut max_r = 0u32;
        let mut max_c = 0u32;
        for n in nodes {
            visit(self, n, si, &mut first_sheet, &mut multi_sheet, &mut max_r, &mut max_c);
        }
        multi_sheet.then_some((max_r, max_c))
    }

    /// 统计节点树中所有会触发整列/整行/超大区裁剪的区域在各工作表上的最大使用行列边界（用于 `SUMPRODUCT` 空白尾行补算）。
    fn collect_cropped_axis_bounds(&mut self, nodes: &[Node], si: usize) -> (bool, bool, u32, u32) {
        fn visit(
            this: &mut Calc<'_>,
            node: &Node,
            si: usize,
            has_row_crop: &mut bool,
            has_col_crop: &mut bool,
            max_r: &mut u32,
            max_c: &mut u32,
        ) {
            match node {
                Node::Range(a, b)
                    if a.book.is_none()
                        && b.book.is_none()
                        && a.sheet2.is_none()
                        && b.sheet2.is_none() =>
                {
                    let (ar, ac) = (this.r_row(a), this.r_col(a));
                    let (br, bc) = (this.r_row(b), this.r_col(b));
                    let (r1, c1) = (ar.min(br).max(0), ac.min(bc).max(0));
                    let (r2, c2) = (ar.max(br).max(0), ac.max(bc).max(0));
                    let full_rows = r1 == 0 && r2 == 1_048_575;
                    let full_cols = c1 == 0 && c2 == 16_383;
                    let span_r = r2 - r1 + 1;
                    let span_c = c2 - c1 + 1;
                    let area = span_r.saturating_mul(span_c);
                    let row_crop = full_rows || span_r > 200_000 || (span_r > 256 && area > 4_000_000);
                    let col_crop = full_cols || (span_c > 256 && area > 200_000);
                    if (row_crop || col_crop)
                        && let Ok(sidx) = this.sheet_index(a.sheet.as_deref().or(b.sheet.as_deref()), si)
                    {
                        *has_row_crop |= row_crop;
                        *has_col_crop |= col_crop;
                        let (sr, sc) = this.sheet_bounds(sidx);
                        *max_r = (*max_r).max(sr);
                        *max_c = (*max_c).max(sc);
                    }
                }
                Node::Name(_) | Node::ScopedName { .. } => {
                    if let Some(rr) = this.resolve_range_node(node, si)
                        && !rr.is_ext()
                        && !rr.is_3d()
                        && let Ok(sidx) = this.sheet_index(rr.sheet.as_deref(), si)
                    {
                        let (r1, c1, r2, c2) = (rr.r1().max(0), rr.c1().max(0), rr.r2().max(0), rr.c2().max(0));
                        let full_rows = r1 == 0 && r2 == 1_048_575;
                        let full_cols = c1 == 0 && c2 == 16_383;
                        let span_r = r2 - r1 + 1;
                        let span_c = c2 - c1 + 1;
                        let area = span_r.saturating_mul(span_c);
                        let row_crop = full_rows || span_r > 200_000 || (span_r > 256 && area > 4_000_000);
                        let col_crop = full_cols || (span_c > 256 && area > 200_000);
                        if row_crop || col_crop {
                            *has_row_crop |= row_crop;
                            *has_col_crop |= col_crop;
                            let (sr, sc) = this.sheet_bounds(sidx);
                            *max_r = (*max_r).max(sr);
                            *max_c = (*max_c).max(sc);
                        }
                    }
                }
                Node::Unary(_, inner) | Node::Percent(inner) | Node::Implicit(inner) => {
                    visit(this, inner, si, has_row_crop, has_col_crop, max_r, max_c);
                }
                Node::Binary(_, l, r) | Node::DynRange(l, r) | Node::Intersect(l, r) => {
                    visit(this, l, si, has_row_crop, has_col_crop, max_r, max_c);
                    visit(this, r, si, has_row_crop, has_col_crop, max_r, max_c);
                }
                Node::Func(_, args) | Node::Union(args) => {
                    for a in args {
                        visit(this, a, si, has_row_crop, has_col_crop, max_r, max_c);
                    }
                }
                _ => {}
            }
        }
        let (mut hr, mut hc, mut mr, mut mc) = (false, false, 0u32, 0u32);
        for n in nodes {
            visit(self, n, si, &mut hr, &mut hc, &mut mr, &mut mc);
        }
        (hr, hc, mr, mc)
    }

    /// 推导表达式未裁剪的原始行列维度（用于 `SUMPRODUCT` / `GROUPBY` 形状预校验，防止整列裁剪掩盖维度失配，`P0-3`/`P0-6`）。
    fn node_uncropped_dims(&self, node: &Node, si: usize) -> Option<(usize, usize)> {
        match node {
            Node::Number(_) | Node::Text(_) | Node::Bool(_) | Node::Empty => Some((1, 1)),
            Node::Err(_) => None,
            Node::Array(r, c, _) => Some((*r, *c)),
            Node::Range(..) | Node::Ref(_) | Node::Name(_) | Node::ScopedName { .. } => {
                let rr = self.resolve_range_node(node, si)?;
                if rr.is_3d() {
                    return None;
                }
                let (r1, c1, r2, c2) = (rr.r1(), rr.c1(), rr.r2(), rr.c2());
                if r1 < 0 || c1 < 0 || r2 < r1 || c2 < c1 {
                    return None;
                }
                Some(((r2 - r1 + 1) as usize, (c2 - c1 + 1) as usize))
            }
            Node::Unary(_, inner) | Node::Percent(inner) => self.node_uncropped_dims(inner, si),
            Node::Binary(_, l, r) => {
                let ld = self.node_uncropped_dims(l, si)?;
                let rd = self.node_uncropped_dims(r, si)?;
                broadcast_dims(ld, rd)
            }
            Node::Func(f, args) if f.id() == FuncId::If && (2..=3).contains(&args.len()) => {
                let cond = self.node_uncropped_dims(&args[0], si)?;
                if cond == (1, 1) { return None; }
                args[1..].iter().try_fold(cond, |shape, branch| {
                    broadcast_dims(shape, self.node_uncropped_dims(branch, si)?)
                })
            }
            Node::Func(f, args)
                if supports_scalar_array_lift(f.id())
                    || supports_extra_scalar_array_lift(f.as_str()) =>
            {
                let mut shape = (1usize, 1usize);
                for a in args {
                    let d = self.node_uncropped_dims(a, si)?;
                    shape = broadcast_dims(shape, d)?;
                }
                Some(shape)
            }
            _ => None,
        }
    }

    fn node_has_position_or_nondet(node: &Node) -> bool {
        match node {
            Node::Func(f, args) => {
                let id = f.id();
                id.is_position_or_layout()
                    || id.is_nondeterministic_volatile()
                    || id.is_volatile_ref()
                    || args.iter().any(Self::node_has_position_or_nondet)
            }
            Node::Unary(_, inner) | Node::Percent(inner) | Node::Implicit(inner) => {
                Self::node_has_position_or_nondet(inner)
            }
            Node::Binary(_, l, r) | Node::DynRange(l, r) | Node::Intersect(l, r) => {
                Self::node_has_position_or_nondet(l) || Self::node_has_position_or_nondet(r)
            }
            Node::Union(items) => items.iter().any(Self::node_has_position_or_nondet),
            _ => false,
        }
    }

    fn range_values_coords(&mut self, si: usize, ar: i64, ac: i64, br: i64, bc: i64) -> Result<Arg, ErrKind> {
        let (r1, c1) = (ar.min(br).max(0) as u32, ac.min(bc).max(0) as u32);
        let (mut r2, mut c2) = (ar.max(br).max(0) as u32, ac.max(bc).max(0) as u32);
        let (raw_max_r, raw_max_c) = self.sheet_bounds(si);
        let (max_r, max_c) = match self.crop_floor {
            Some((fr, fc)) => (raw_max_r.max(fr).min(1_048_575), raw_max_c.max(fc).min(16_383)),
            None => (raw_max_r, raw_max_c),
        };
        let full_cols = c1 == 0 && c2 == 16_383;
        let full_rows = r1 == 0 && r2 == 1_048_575;
        if full_cols {
            c2 = c2.min(max_c);
        }
        if full_rows {
            let row_cap = self.crop_exact_rows.unwrap_or(max_r);
            r2 = r2.min(row_cap);
        }
        if r1 > r2 || c1 > c2 {
            return Ok(Arg::Range {
                values: std::sync::Arc::new(Vec::new()),
                rows: 0,
                cols: 0,
            });
        }
        let span_r = r2 as u64 - r1 as u64 + 1;
        let span_c = c2 as u64 - c1 as u64 + 1;
        let area = span_r.saturating_mul(span_c);
        // P0-5: 按轴独立裁剪——避免多列有限区（如 V2:Z50000）与单列条件（V2:V50000）不对称裁剪，
        // 且绝不裁掉有限显式多列区域（如 V2:Z1048576）的空白尾列。
        let crop_rows = span_r > 200_000 || (span_r > 256 && area > 4_000_000);
        let crop_cols = span_c > 256 && area > 200_000;
        if crop_rows || crop_cols {
            if crop_rows {
                r2 = r2.min(self.crop_exact_rows.unwrap_or(max_r));
            }
            if crop_cols {
                c2 = c2.min(max_c);
            }
            let outside_other_axis = self.crop_floor.is_none()
                && self.crop_exact_rows.is_none()
                && ((crop_rows && c1 > max_c) || (crop_cols && r1 > max_r));
            if r1 > r2 || c1 > c2 || outside_other_axis {
                return Ok(Arg::Range {
                    values: std::sync::Arc::new(Vec::new()),
                    rows: 0,
                    cols: 0,
                });
            }
        }
        let rows = (r2 - r1 + 1) as usize;
        let cols = (c2 - c1 + 1) as usize;
        let total = checked_array_len(rows, cols, MAX_ARRAY_CELLS)?;
        let key = (si, r1 as i64, c1 as i64, r2 as i64, c2 as i64);
        let values = self.materialize_range(key, total)?;
        Ok(Arg::Range { values, rows, cols })
    }

    fn range_values_resolved(&mut self, rr: &ResolvedRange<'_>, cur: usize) -> Result<Arg, ErrKind> {
        if rr.is_ext() {
            return self.link_range_coords(
                rr.book.as_deref(),
                rr.sheet.as_deref(),
                rr.a_row,
                rr.a_col,
                rr.b_row,
                rr.b_col,
            );
        }
        let si = self.sheet_index(rr.sheet.as_deref(), cur)?;
        self.range_values_coords(si, rr.a_row, rr.a_col, rr.b_row, rr.b_col)
    }

    fn range_values(&mut self, a: &RefExpr, b: &RefExpr, cur: usize) -> Result<Arg, ErrKind> {
        if a.book.is_some() || b.book.is_some() {
            return self.link_range(a, b);
        }
        let si = self.sheet_index(a.sheet.as_deref(), cur)?;
        self.range_values_coords(si, self.r_row(a), self.r_col(a), self.r_row(b), self.r_col(b))
    }

    fn resolve_range_node<'n>(&self, node: &'n Node, si: usize) -> Option<ResolvedRange<'n>> {
        match node {
            Node::Range(a, b) if a.sheet2.is_none() && b.sheet2.is_none() => Some(ResolvedRange {
                book: a.book.as_deref().or(b.book.as_deref()).map(Cow::Borrowed),
                sheet: a.sheet.as_deref().or(b.sheet.as_deref()).map(Cow::Borrowed),
                sheet2: None,
                a_row: self.r_row(a),
                a_col: self.r_col(a),
                b_row: self.r_row(b),
                b_col: self.r_col(b),
                a_row_abs: a.row_abs,
                a_col_abs: a.col_abs,
                b_row_abs: b.row_abs,
                b_col_abs: b.col_abs,
            }),
            Node::Ref(a) if a.sheet2.is_none() => {
                let ar = self.r_row(a);
                let ac = self.r_col(a);
                Some(ResolvedRange {
                    book: a.book.as_deref().map(Cow::Borrowed),
                    sheet: a.sheet.as_deref().map(Cow::Borrowed),
                    sheet2: None,
                    a_row: ar,
                    a_col: ac,
                    b_row: ar,
                    b_col: ac,
                    a_row_abs: a.row_abs,
                    a_col_abs: a.col_abs,
                    b_row_abs: a.row_abs,
                    b_col_abs: a.col_abs,
                })
            }
            Node::Name(n) if !self.env_stack.iter().rev().any(|env| env.contains_key(n)) => {
                if let Some(idx) = self.defined_name_index(n, si, false) {
                    if let Some(sr) = self
                        .static_name_ranges
                        .as_ref()
                        .and_then(|v| v.get(idx))
                        .and_then(|o| o.as_ref())
                    {
                        return Some(ResolvedRange {
                            book: sr.book.as_deref().map(|s| Cow::Owned(s.to_owned())),
                            sheet: sr.sheet.as_deref().map(|s| Cow::Owned(s.to_owned())),
                            sheet2: None,
                            a_row: sr.a_row,
                            a_col: sr.a_col,
                            b_row: sr.b_row,
                            b_col: sr.b_col,
                            a_row_abs: true,
                            a_col_abs: true,
                            b_row_abs: true,
                            b_col_abs: true,
                        });
                    }
                    let src = self.wb.names[idx].2.trim_start_matches('=');
                    let parsed = compile_at(src, self.cur.0, self.cur.1).ok()?;
                    let (a, b) = single_sheet_range(&parsed)?;
                    return Some(ResolvedRange {
                        book: a.book.or(b.book).map(Cow::Owned),
                        sheet: a.sheet.or(b.sheet).map(Cow::Owned),
                        sheet2: None,
                        a_row: a.row,
                        a_col: a.col,
                        b_row: b.row,
                        b_col: b.col,
                        a_row_abs: a.row_abs,
                        a_col_abs: a.col_abs,
                        b_row_abs: b.row_abs,
                        b_col_abs: b.col_abs,
                    });
                }
                if self.has_tables
                    && let Some((t_si, (r1, c1, r2, c2))) =
                        crate::table::find_table_data_range(self.wb, n)
                {
                    let sheet = self.wb.sheets.get(t_si)?.name.clone();
                    return Some(ResolvedRange {
                        book: None,
                        sheet: Some(Cow::Owned(sheet)),
                        sheet2: None,
                        a_row: r1 as i64,
                        a_col: c1 as i64,
                        b_row: r2 as i64,
                        b_col: c2 as i64,
                        a_row_abs: true,
                        a_col_abs: true,
                        b_row_abs: true,
                        b_col_abs: true,
                    });
                }
                None
            }
            Node::ScopedName {
                book: None,
                sheet: Some(sh),
                name,
            } => {
                let target = self.sheet_index(Some(sh), si).ok()?;
                self.defined_name_index(name, target, true).and_then(|idx| {
                    if let Some(sr) = self
                        .static_name_ranges
                        .as_ref()
                        .and_then(|v| v.get(idx))
                        .and_then(|o| o.as_ref())
                    {
                        let sheet = sr
                            .sheet
                            .clone()
                            .unwrap_or_else(|| self.wb.sheets[target].name.clone());
                        return Some(ResolvedRange {
                            book: sr.book.clone().map(Cow::Owned),
                            sheet: Some(Cow::Owned(sheet)),
                            sheet2: None,
                            a_row: sr.a_row,
                            a_col: sr.a_col,
                            b_row: sr.b_row,
                            b_col: sr.b_col,
                            a_row_abs: true,
                            a_col_abs: true,
                            b_row_abs: true,
                            b_col_abs: true,
                        });
                    }
                    let src = self.wb.names[idx].2.trim_start_matches('=');
                    let parsed = compile_at(src, self.cur.0, self.cur.1).ok()?;
                    let (a, b) = single_sheet_range(&parsed)?;
                    let sheet = a
                        .sheet
                        .or(b.sheet)
                        .unwrap_or_else(|| self.wb.sheets[target].name.clone());
                    Some(ResolvedRange {
                        book: a.book.or(b.book).map(Cow::Owned),
                        sheet: Some(Cow::Owned(sheet)),
                        sheet2: None,
                        a_row: a.row,
                        a_col: a.col,
                        b_row: b.row,
                        b_col: b.col,
                        a_row_abs: a.row_abs,
                        a_col_abs: a.col_abs,
                        b_row_abs: b.row_abs,
                        b_col_abs: b.col_abs,
                    })
                })
            }
            _ => None,
        }
    }

    fn sumif_amount_node_shifted(&self, args: &[Node]) -> Option<Node> {
        let [criteria, _, amounts] = args else { return None };
        let (height, width) = match criteria {
            Node::Range(a, b) => (
                (self.r_row(a) - self.r_row(b)).abs(),
                (self.r_col(a) - self.r_col(b)).abs(),
            ),
            Node::Ref(_) => (0, 0),
            _ => return None,
        };
        let start = match amounts {
            Node::Ref(a) => RefExpr {
                row: self.r_row(a),
                col: self.r_col(a),
                row_abs: true,
                col_abs: true,
                ..a.clone()
            },
            Node::Range(a, b) => RefExpr {
                row: self.r_row(a).min(self.r_row(b)),
                col: self.r_col(a).min(self.r_col(b)),
                row_abs: true,
                col_abs: true,
                ..a.clone()
            },
            _ => return None,
        };
        let end = RefExpr {
            row: (start.row + height).min(1_048_575),
            col: (start.col + width).min(16_383),
            row_abs: true,
            col_abs: true,
            ..start.clone()
        };
        Some(Node::Range(start, end))
    }

    fn resolve_sumif_amount<'n>(&self, args: &'n [Node], si: usize) -> Option<ResolvedRange<'n>> {
        let [criteria, _, amounts] = args else { return None };
        let criteria = self.resolve_range_node(criteria, si)?;
        let height = criteria.r2() - criteria.r1();
        let width = criteria.c2() - criteria.c1();
        let base = self.resolve_range_node(amounts, si)?;
        let r1 = base.r1();
        let c1 = base.c1();
        let r2 = (r1 + height).min(1_048_575);
        let c2 = (c1 + width).min(16_383);
        Some(ResolvedRange {
            book: base.book,
            sheet: base.sheet,
            sheet2: base.sheet2,
            a_row: r1,
            a_col: c1,
            b_row: r2,
            b_col: c2,
            a_row_abs: true,
            a_col_abs: true,
            b_row_abs: true,
            b_col_abs: true,
        })
    }

    pub fn eval_node_at(&mut self, node: &Node, si: usize, at: (u32, u32)) -> FValue {
        let prev_cur = self.cur;
        let prev_sheet = self.cur_sheet;
        self.cur = at;
        self.cur_sheet = si;
        let out = self.eval_node(node, si);
        self.cur = prev_cur;
        self.cur_sheet = prev_sheet;
        out
    }

    pub fn eval_node(&mut self, node: &Node, si: usize) -> FValue {
        self.eval_return_node(node, si, None)
    }

    /// Some aggregations coerce a literal but ignore the same text or boolean in a reference.
    /// Carry that distinction through the selected branch without evaluating it a second time.
    fn eval_return_node(&mut self, node: &Node, si: usize, mut reference: Option<&mut ReturnedRef>) -> FValue {
        if let Some(marker) = reference.as_deref_mut() {
            *marker = match node {
                Node::Ref(_) | Node::Range(..) => ReturnedRef::from_rect(self.resolve_node_rect(node, si).ok()),
                _ => ReturnedRef::Value,
            };
        }
        if self.requested.is_some() { return FValue::Error(ErrKind::Ref); }
        match node {
            Node::Empty => FValue::Empty,
            Node::Name(n) => {
                if let Some((frame, value)) = self.env_stack.iter().enumerate().rev()
                    .find_map(|(i, env)| env.get(n).map(|value| (i, value)))
                {
                    if let Some(marker) = reference {
                        *marker = self.env_extra.get(frame).map_or(ReturnedRef::Value, |env| env.reference(n));
                    }
                    return value.clone();
                }
                self.eval_defined_name(n, si, false, reference)
            }
            Node::ScopedName { book, sheet, name } => {
                if let Some(bk) = book.as_deref() {
                    let Some(li) = crate::xlinks::resolve_book(self.wb, bk) else {
                        return FValue::Error(ErrKind::Ref);
                    };
                    return self.eval_ext_defined_name(li, sheet.as_deref(), name, si, reference);
                }
                if let Some(sh) = sheet.as_deref() {
                    if let Ok(si2) = self.sheet_index(Some(sh), si) {
                        return self.eval_defined_name(name, si2, true, reference);
                    }
                    if let Some(li) = crate::xlinks::resolve_book(self.wb, sh) {
                        return self.eval_ext_defined_name(li, None, name, si, reference);
                    }
                }
                FValue::Error(ErrKind::Name)
            }
            Node::Number(n) => FValue::number(*n),
            Node::Text(s) => FValue::text(s.clone()),
            Node::Bool(b) => FValue::Bool(*b),
            Node::Err(e) => FValue::Error(*e),
            Node::Implicit(e) => self.implicit_value(e, si, reference),
            Node::Ref(r) => {
                if r.sheet2.is_some() {
                    if r.book.is_some() {
                        return self.link_three_d_cell(r);
                    }
                    let idxs = match self.three_d_indices(r) {
                        Ok(v) => v,
                        Err(e) => return FValue::Error(e),
                    };
                    let row = self.r_row(r).max(0) as u32;
                    let col = self.r_col(r).max(0) as u32;
                    let mut vals = Vec::with_capacity(idxs.len());
                    for idx in idxs {
                        vals.push(self.cell_value(idx, row, col).scalar());
                    }
                    return FValue::Array(std::sync::Arc::new(value::Array::new(vals.len(), 1, vals)));
                }
                if r.book.is_some() {
                    return self.link_cell(r);
                }
                let row = self.r_row(r);
                let col = self.r_col(r);
                match self.sheet_index(r.sheet.as_deref(), si) {
                    Ok(idx) if row >= 0 && col >= 0 => {
                        self.cell_value(idx, row as u32, col as u32).scalar()
                    }
                    _ => FValue::Error(ErrKind::Ref),
                }
            }
            Node::Spill(r) => {
                if r.book.is_some() {
                    return FValue::Error(ErrKind::Ref);
                }
                let row = self.r_row(r);
                let col = self.r_col(r);
                match self.sheet_index(r.sheet.as_deref(), si) {
                    Ok(idx) if row >= 0 && col >= 0 => {
                        let v = self.spill_value(idx, row as u32, col as u32);
                        if let Some(marker) = reference {
                            let (rows, cols) = match &v {
                                FValue::Array(a) => (a.rows, a.cols),
                                FValue::Error(_) => return v,
                                _ => (1, 1),
                            };
                            *marker = ReturnedRef::Local((idx, row, col, row + rows as i64 - 1, col + cols as i64 - 1));
                        }
                        v
                    }
                    _ => FValue::Error(ErrKind::Ref),
                }
            }
            Node::Range(a, b) => {
                if a.sheet2.is_some() || b.sheet2.is_some() {
                    if a.book.is_some() || b.book.is_some() {
                        return match self.link_three_d_range(a, b) {
                            Ok(v) => v,
                            Err(e) => FValue::Error(e),
                        };
                    }
                    let rep = if a.sheet2.is_some() { a } else { b };
                    let idxs = match self.three_d_indices(rep) {
                        Ok(v) => v,
                        Err(e) => return FValue::Error(e),
                    };
                    let (ar, ac) = (self.r_row(a), self.r_col(a));
                    let (br, bc) = (self.r_row(b), self.r_col(b));
                    let mut slices: Vec<(usize, usize, Vec<FValue>)> = Vec::with_capacity(idxs.len());
                    let mut total_rows = 0usize;
                    let mut max_cols = 0usize;
                    for idx in idxs {
                        match self.range_values_coords(idx, ar, ac, br, bc) {
                            Ok(Arg::Range { values, rows: rr, cols: cc }) => {
                                if rr > 0 && cc > 0 {
                                    total_rows += rr;
                                    max_cols = max_cols.max(cc);
                                    slices.push((rr, cc, (*values).clone()));
                                }
                            }
                            Ok(Arg::Val(v)) => {
                                total_rows += 1;
                                max_cols = max_cols.max(1);
                                slices.push((1, 1, vec![v.scalar()]));
                            }
                            Err(e) => return FValue::Error(e),
                        }
                    }
                    if total_rows == 0 || max_cols == 0 {
                        return FValue::Array(std::sync::Arc::new(value::Array::new(
                            1,
                            1,
                            vec![FValue::Empty],
                        )));
                    }
                    let Ok(total_len) = checked_array_len(total_rows, max_cols, MAX_ARRAY_CELLS) else {
                        return FValue::Error(ErrKind::Num);
                    };
                    let mut vals = Vec::with_capacity(total_len);
                    for (rr, cc, slice) in slices {
                        for r in 0..rr {
                            let row_start = r * cc;
                            vals.extend_from_slice(&slice[row_start..row_start + cc]);
                            if cc < max_cols {
                                vals.resize(vals.len() + (max_cols - cc), FValue::Empty);
                            }
                        }
                    }
                    FValue::Array(std::sync::Arc::new(value::Array::new(total_rows, max_cols, vals)))
                } else {
                    match self.range_values(a, b, si) {
                        Ok(Arg::Range { values, rows, cols }) => {
                            if rows == 1 && cols == 1 {
                                values.first().cloned().unwrap_or(FValue::Empty)
                            } else {
                                FValue::Array(std::sync::Arc::new(value::Array::from_shared(
                                    rows,
                                    cols,
                                    values,
                                )))
                            }
                        }
                        Ok(_) => FValue::Error(ErrKind::Value),
                        Err(e) => FValue::Error(e),
                    }
                }
            }
            Node::DynRange(a, b) => {
                let (idx, r1, c1, r2, c2) = match self.resolve_node_rect(node, si) {
                    Ok(v) => v,
                    Err(e) => return FValue::Error(e),
                };
                if let Some(marker) = reference { *marker = ReturnedRef::Local((idx, r1, c1, r2, c2)); }
                if let Some(dw) = self.deps_watch {
                    dw.record_dynamic_watch((self.cur_sheet, self.cur.0, self.cur.1), idx, r1, c1, r2, c2);
                }
                let _ = (a, b);
                match self.range_values_coords(idx, r1, c1, r2, c2) {
                    Ok(Arg::Range { values, rows, cols }) => {
                        if rows == 1 && cols == 1 {
                            values.first().cloned().unwrap_or(FValue::Empty)
                        } else {
                            FValue::Array(std::sync::Arc::new(value::Array::from_shared(rows, cols, values)))
                        }
                    }
                    Ok(Arg::Val(v)) => v,
                    Err(e) => FValue::Error(e),
                }
            }
            Node::Intersect(a, b) => {
                let (idx, r1, c1, r2, c2) = match self.resolve_node_rect(node, si) {
                    Ok(v) => v,
                    Err(e) => return FValue::Error(e),
                };
                if let Some(marker) = reference { *marker = ReturnedRef::Local((idx, r1, c1, r2, c2)); }
                if let Some(dw) = self.deps_watch {
                    dw.record_dynamic_watch((self.cur_sheet, self.cur.0, self.cur.1), idx, r1, c1, r2, c2);
                }
                let _ = (a, b);
                match self.range_values_coords(idx, r1, c1, r2, c2) {
                    Ok(Arg::Range { values, rows, cols }) => {
                        if rows == 1 && cols == 1 {
                            values.first().cloned().unwrap_or(FValue::Empty)
                        } else {
                            FValue::Array(std::sync::Arc::new(value::Array::from_shared(rows, cols, values)))
                        }
                    }
                    Ok(Arg::Val(v)) => v,
                    Err(e) => FValue::Error(e),
                }
            }
            Node::Union(_) => FValue::Error(ErrKind::Value),
            Node::Unary(neg, e) => {
                self.eval_numeric_unary(e, si, |n| if *neg { -n } else { n })
            }
            Node::Percent(e) => {
                self.eval_numeric_unary(e, si, |n| n / 100.0)
            }
            Node::Binary(op, l, r) => self.eval_binary(*op, l, r, si),
            Node::Array(rows, cols, data) => {
                FValue::Array(std::sync::Arc::new(value::Array::new(*rows, *cols, data.iter().map(to_fvalue).collect())))
            }
            Node::Func(name, nodes) => self.eval_func(name, nodes, si, reference),
        }
    }

    fn bind_let_value(&mut self, name: &str, input: &Node, si: usize) {
        let mut reference = ReturnedRef::Value;
        let value = self.eval_return_node(input, si, Some(&mut reference));
        // LET retains the shape of an explicit one-cell area.
        let value = if matches!(input, Node::Range(..)) && !matches!(value, FValue::Array(_)) && reference.rect().is_some() {
            FValue::Array(std::sync::Arc::new(value::Array::new(1, 1, vec![value])))
        } else { value };
        std::sync::Arc::make_mut(self.env_stack.last_mut().unwrap()).insert(name, value);
        self.env_extra.last_mut().unwrap().set_ref(name, reference);
    }

    fn eval_func(&mut self, name: &FuncName, nodes: &[Node], si: usize, reference: Option<&mut ReturnedRef>) -> FValue {
        // LET / LAMBDA 局部绑定为 LAMBDA 时，优先遮蔽所有内置函数（含 special forms，`DA-30`）
        if !self.env_stack.is_empty()
            && let Some(FValue::Lambda(lam)) = self
                .env_stack
                .iter()
                .rev()
                .find_map(|m| m.get(name.as_str()).cloned())
        {
            return self.call_lambda_nodes(&lam, nodes, si);
        }
        if matches!(name.as_str(), "IMAGE" | "DISPIMG") {
            let args = nodes.iter().map(|n| self.eval_node(n, si)).collect::<Vec<_>>();
            if let Some(FValue::Error(e)) = args.iter().find(|v| matches!(v, FValue::Error(_))) {
                return FValue::Error(*e);
            }
            let Some(spec) = crate::cell_images::spec_from_args(name.as_str() == "IMAGE", &args) else {
                return FValue::Error(ErrKind::Value);
            };
            let alt = if spec.remote { spec.alt } else {
                let Some(asset) = self.wb.cell_images.get(&spec.source) else { return FValue::Error(ErrKind::Ref) };
                if let Some(ids) = &mut self.traced_image_ids {
                    ids.insert(spec.source);
                }
                asset.alt.clone()
            };
            return FValue::Text(if alt.is_empty() { "图片".into() } else { alt.into() });
        }

        let id = name.id();
        match name.as_str() {
            "GETPIVOTDATA" => return self.get_pivot_data(nodes,si),
            "GROUPBY" | "PIVOTBY" => return self.grouped_formula(nodes,si,name.as_str()=="PIVOTBY")
                .unwrap_or_else(FValue::Error),
            "UNIQUE" if !nodes.is_empty() => {
                // 整列/整行 UNIQUE(A:A) 不受公式所在行影响，稳定保留空尾（至少 2 行空尾以区分 exactly_once，`CA-12`）
                if let Some(rr) = self.resolve_range_node(&nodes[0], si)
                    && !rr.is_ext()
                    && !rr.is_3d()
                    && let Ok(sidx) = self.sheet_index(rr.sheet.as_deref(), si)
                {
                    let (r1, c1, r2, c2) = (rr.r1(), rr.c1(), rr.r2(), rr.c2());
                    let full_col = r1 == 0 && r2 == 1_048_575 && c1 >= 0 && c2 >= c1;
                    let full_row = c1 == 0 && c2 == 16_383 && r1 >= 0 && r2 >= r1;
                    if full_col || full_row {
                        let (eff_r2, eff_c2) = if full_col {
                            let mut max_col_r = 0u32;
                            for c in c1..=c2 {
                                max_col_r = max_col_r.max(self.col_max_row(sidx, c as u32));
                            }
                            ((max_col_r as i64 + 2).min(1_048_575), c2)
                        } else {
                            let (_, max_c) = self.sheet_bounds(sidx);
                            (r2, (max_c as i64 + 2).min(16_383))
                        };
                        let rows = (eff_r2 - r1 + 1) as usize;
                        let cols = (eff_c2 - c1 + 1) as usize;
                        if let Ok(total) = checked_array_len(rows, cols, MAX_ARRAY_CELLS)
                            && let Ok(values) =
                                self.materialize_range((sidx, r1, c1, eff_r2, eff_c2), total)
                        {
                            let mut args = Vec::with_capacity(nodes.len());
                            args.push(Arg::Range { values, rows, cols });
                            if nodes.len() > 1 {
                                args.extend(self.function_args(id, &nodes[1..], si));
                            }
                            if self.requested.is_some() {
                                return FValue::Error(ErrKind::Ref);
                            }
                            return functions::call_id_in(self.ctx, id, "UNIQUE", &args);
                        }
                    }
                }
            }
            "FILTER" | "SORTBY" if nodes.len() >= 2 => {
                if name.as_str() == "FILTER" && nodes.len() <= 3
                    && !self.env_stack.iter().any(|env| env.contains_key("FILTER"))
                {
                    if let Some(value) = self.filter_large_reference(id, nodes, si) {
                        return value;
                    }
                    if let Some((mut args, dims)) = self.compact_array_args(id, &nodes[..2], si) {
                        args.extend(self.function_args(id, &nodes[2..], si));
                        if self.requested.is_some() { return FValue::Error(ErrKind::Ref); }
                        return array::filter(&args, dims[0], dims[1]).unwrap_or_else(FValue::Error);
                    }
                }

                if name.as_str() == "FILTER" {
                    let (row_crop, col_crop, _, _) = self.collect_cropped_axis_bounds(&nodes[..2], si);
                    if row_crop || col_crop {
                        // A layout-dependent or shape-changing input cannot be extrapolated.
                        let floor = self.crop_floor.replace((1_048_575, 16_383));
                        let out = self.eval_func_generic(name, nodes, si);
                        self.crop_floor = floor;
                        return out;
                    }
                }
                if let Some((fr, fc)) = self.collect_full_axis_bounds(nodes, si) {
                    let prev = self.crop_floor;
                    self.crop_floor = Some(match prev {
                        Some((pr, pc)) => (pr.max(fr), pc.max(fc)),
                        None => (fr, fc),
                    });
                    let out = self.eval_func_generic(name, nodes, si);
                    self.crop_floor = prev;
                    return out;
                }
            }
            _ => {}
        }
        match id {
            FuncId::If => {
                if !(2..=3).contains(&nodes.len()) {
                    return FValue::Error(ErrKind::Value);
                }
                let prev_floor = self.crop_floor;
                if let Some((fr, fc)) = self.collect_full_axis_bounds(nodes, si) {
                    self.crop_floor = Some(match prev_floor {
                        Some((pr, pc)) => (pr.max(fr), pc.max(fc)),
                        None => (fr, fc),
                    });
                }
                let out = (|| {
                    let cond = self.eval_node(&nodes[0], si);
                    if let FValue::Array(ref ca) = cond
                        && (ca.rows > 1 || ca.cols > 1)
                    {
                        // P2-4: array IF materializes omitted branch (`Node::Empty`) as 0,
                        // while scalar IF keeps omitted branch `Empty` inside expressions.
                        let tv = if matches!(nodes[1], Node::Empty) {
                            Arg::Val(FValue::Number(0.0))
                        } else {
                            self.operand_block(&nodes[1], si)
                        };
                        let fv = if nodes.len() >= 3 {
                            if matches!(nodes[2], Node::Empty) {
                                Arg::Val(FValue::Number(0.0))
                            } else {
                                self.operand_block(&nodes[2], si)
                            }
                        } else {
                            Arg::Val(FValue::Bool(false))
                        };
                        let (tr, tc) = functions::range_dims(&tv);
                        let (fr, fc) = functions::range_dims(&fv);
                        let Some((r1, c1)) = broadcast_dims((ca.rows, ca.cols), (tr, tc)) else {
                            return FValue::Error(ErrKind::Value);
                        };
                        let Some((rows, cols)) = broadcast_dims((r1, c1), (fr, fc)) else {
                            return FValue::Error(ErrKind::Value);
                        };
                        if let Err(e) = checked_array_len(rows, cols, MAX_ARRAY_CELLS) {
                            return FValue::Error(e);
                        }
                        let ts = tv.slice();
                        let fs = fv.slice();
                        let mut out = Vec::with_capacity(rows * cols);
                        for i in 0..rows {
                            for j in 0..cols {
                                let cv = broadcast_get(&ca.data, ca.rows, ca.cols, i, j);
                                let val = match cv.to_bool() {
                                    Ok(true) => broadcast_get(ts, tr, tc, i, j),
                                    Ok(false) => broadcast_get(fs, fr, fc, i, j),
                                    Err(e) => FValue::Error(e),
                                };
                                out.push(val);
                            }
                        }
                        return FValue::Array(std::sync::Arc::new(value::Array::new(
                            rows, cols, out,
                        )));
                    }
                    match cond.scalar().to_bool() {
                        Ok(true) => self.eval_return_node(&nodes[1], si, reference),
                        Ok(false) => {
                            if nodes.len() >= 3 {
                                self.eval_return_node(&nodes[2], si, reference)
                            } else {
                                FValue::Bool(false)
                            }
                        }
                        Err(e) => FValue::Error(e),
                    }
                })();
                self.crop_floor = prev_floor;
                out
            }
            FuncId::IfError | FuncId::IfNa if nodes.len() >= 2 => {
                let na_only = id == FuncId::IfNa;
                let matches_err = |v: &FValue| {
                    if na_only {
                        matches!(v, FValue::Error(ErrKind::Na))
                    } else {
                        v.is_error()
                    }
                };
                let v = self.operand_block(&nodes[0], si);
                let (vr, vc) = functions::range_dims(&v);
                if vr == 1 && vc == 1 {
                    let sv = v.first();
                    return if matches_err(&sv) {
                        self.eval_node(&nodes[1], si)
                    } else {
                        sv
                    };
                }
                // 数组形态始终与 fallback 联合广播输出形状（修复 IFERROR({1;2},{10,20}) -> 2×2，`TDF-27`）
                let vs = v.slice();
                let fb = self.operand_block(&nodes[1], si);
                let (fr, fc) = functions::range_dims(&fb);
                let Some((rows, cols)) = broadcast_dims((vr, vc), (fr, fc)) else {
                    return FValue::Error(ErrKind::Value);
                };
                if rows.saturating_mul(cols) > 1_000_000 {
                    return FValue::Error(ErrKind::Value);
                }
                let fbs = fb.slice();
                let mut out = Vec::with_capacity(rows * cols);
                for i in 0..rows {
                    for j in 0..cols {
                        let elem = broadcast_get(vs, vr, vc, i, j);
                        if matches_err(&elem) {
                            out.push(broadcast_get(fbs, fr, fc, i, j));
                        } else {
                            out.push(elem);
                        }
                    }
                }
                FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, out)))
            }
            // Excel serializes the explicit @ operator as _xlfn.SINGLE.
            FuncId::Single => match nodes {
                [arg] => self.implicit_value(arg, si, reference),
                _ => FValue::Error(ErrKind::Value),
            },
            // LET(x, 1, y, x+1, y*2)：使用内联小帧（<= 4 绑定零堆分配），校验奇数参数与合法名，保留引用身份（`DA-21`）
            FuncId::Let => {
                if nodes.len() < 3 || nodes.len().is_multiple_of(2) {
                    return FValue::Error(ErrKind::Value);
                }
                self.env_stack.push(std::sync::Arc::new(value::EnvFrame::new_small()));
                self.env_extra.push(EnvExtra::default());
                let mut i = 0;
                let mut valid = true;
                while i + 2 < nodes.len() {
                    if let Node::Name(nm) = &nodes[i] {
                        self.bind_let_value(nm.as_str(), &nodes[i + 1], si);
                    } else {
                        valid = false;
                        break;
                    }
                    i += 2;
                }
                let out = if valid {
                    self.eval_return_node(nodes.last().unwrap(), si, reference)
                } else {
                    FValue::Error(ErrKind::Value)
                };
                self.env_stack.pop();
                self.env_extra.pop();
                out
            }
            FuncId::IsRef => match nodes.first() {
                Some(n) => FValue::Bool(self.node_is_valid_ref(n, si)),
                None => FValue::Error(ErrKind::Value),
            },
            FuncId::IsFormula | FuncId::FormulaText => {
                let Some(arg) = nodes.first() else {
                    return FValue::Error(ErrKind::Value);
                };
                if nodes.len() != 1 || is_3d_ref_node(arg) {
                    return FValue::Error(ErrKind::Value);
                }
                if let Node::Err(e) = arg {
                    return FValue::Error(*e);
                }
                if matches!(
                    arg,
                    Node::Number(_)
                        | Node::Text(_)
                        | Node::Bool(_)
                        | Node::Array(..)
                        | Node::Unary(..)
                        | Node::Percent(_)
                        | Node::Binary(..)
                        | Node::Empty
                        | Node::Union(_)
                ) {
                    return FValue::Error(ErrKind::Value);
                }
                // 外部工作簿引用验证有效性（无效表/簿 -> #REF!，有效则无公式文本 -> #N/A / FALSE）
                if let Node::Ref(re) = arg
                    && let Some(book) = re.book.as_deref()
                {
                    let Some(li) = crate::xlinks::resolve_book(self.wb, book) else {
                        return FValue::Error(ErrKind::Ref);
                    };
                    if crate::xlinks::sheet_slot(&self.wb.links[li], re.sheet.as_deref()).is_none()
                        || self.r_row(re) < 0
                        || self.r_col(re) < 0
                    {
                        return FValue::Error(ErrKind::Ref);
                    }
                    return if id == FuncId::FormulaText {
                        FValue::Error(ErrKind::Na)
                    } else {
                        FValue::Bool(false)
                    };
                }
                let (idx, r1, c1, r2, c2) = match self.resolve_node_rect(arg, si) {
                    Ok(rect) => rect,
                    Err(ErrKind::Ref)
                        if matches!(arg, Node::Func(f, _) if !matches!(
                            f.id(),
                            FuncId::Indirect
                                | FuncId::Offset
                                | FuncId::Index
                                | FuncId::Choose
                                | FuncId::XLookup
                                | FuncId::If
                                | FuncId::Ifs
                                | FuncId::Switch
                                | FuncId::Let
                        )) || matches!(arg, Node::Name(n) if self.env_stack.iter().rev().any(|m| m.contains_key(n))) =>
                    {
                        return FValue::Error(ErrKind::Value);
                    }
                    Err(e) => return FValue::Error(e),
                };
                if !matches!(arg, Node::Ref(_) | Node::Range(..))
                    && let Some(dw) = self.deps_watch
                {
                    dw.record_dynamic_watch((self.cur_sheet, self.cur.0, self.cur.1), idx, r1, c1, r2, c2);
                }
                if r1 == r2 && c1 == c2 {
                    let formula = self.wb.sheets[idx].formula_of(r1 as u32, c1 as u32);
                    match formula {
                        Some(f) if id == FuncId::FormulaText => {
                            FValue::Text(format!("={}", crate::normalize_formula(f.trim_start_matches('='))).into())
                        }
                        Some(_) => FValue::Bool(true),
                        None if id == FuncId::FormulaText => FValue::Error(ErrKind::Na),
                        None => FValue::Bool(false),
                    }
                } else {
                    let rows = (r2 - r1 + 1).max(0) as usize;
                    let cols = (c2 - c1 + 1).max(0) as usize;
                    let Ok(total) = checked_array_len(rows, cols, 1_000_000) else {
                        return FValue::Error(ErrKind::Value);
                    };
                    let mut out = Vec::with_capacity(total);
                    for r in r1..=r2 {
                        for c in c1..=c2 {
                            let formula = self.wb.sheets[idx].formula_of(r as u32, c as u32);
                            out.push(match formula {
                                Some(f) if id == FuncId::FormulaText => {
                                    FValue::Text(format!("={}", crate::normalize_formula(f.trim_start_matches('='))).into())
                                }
                                Some(_) => FValue::Bool(true),
                                None if id == FuncId::FormulaText => FValue::Error(ErrKind::Na),
                                None => FValue::Bool(false),
                            });
                        }
                    }
                    FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, out)))
                }
            }
            FuncId::Sheet => {
                match nodes.first() {
                    None | Some(Node::Empty) => FValue::number((si + 1) as f64),
                    Some(arg) => {
                        if nodes.len() > 1 {
                            return FValue::Error(ErrKind::Value);
                        }
                        if is_3d_ref_node(arg) {
                            return FValue::Error(ErrKind::Value);
                        }
                        if let Node::Ref(re) | Node::Range(re, _) = arg
                            && let Some(book) = re.book.as_deref()
                        {
                            let Some(li) = crate::xlinks::resolve_book(self.wb, book) else {
                                return FValue::Error(ErrKind::Ref);
                            };
                            let link = &self.wb.links[li];
                            let Some(slot) = crate::xlinks::sheet_slot(link, re.sheet.as_deref()) else {
                                return FValue::Error(ErrKind::Ref);
                            };
                            return FValue::number((slot + 1) as f64);
                        }
                        match self.resolve_node_rect(arg, si) {
                            Ok((idx, r1, c1, r2, c2)) => {
                                if !matches!(arg, Node::Ref(_) | Node::Range(..))
                                    && let Some(dw) = self.deps_watch
                                {
                                    dw.record_dynamic_watch(
                                        (self.cur_sheet, self.cur.0, self.cur.1),
                                        idx,
                                        r1,
                                        c1,
                                        r2,
                                        c2,
                                    );
                                }
                                FValue::number((idx + 1) as f64)
                            }
                            Err(e)
                                if matches!(
                                    arg,
                                    Node::Ref(_)
                                        | Node::Range(..)
                                        | Node::Spill(_)
                                        | Node::DynRange(..)
                                        | Node::Intersect(..)
                                ) =>
                            {
                                FValue::Error(e)
                            }
                            Err(_) => {
                                let v = self.eval_node(arg, si).scalar();
                                match v {
                                    FValue::Error(e) => FValue::Error(e),
                                    FValue::Empty => FValue::Error(ErrKind::Na),
                                    other => match other.to_text() {
                                        Ok(s) => self
                                            .wb
                                            .sheets
                                            .iter()
                                            .position(|sh| sh.name.eq_ignore_ascii_case(&s))
                                            .map(|idx| FValue::number((idx + 1) as f64))
                                            .unwrap_or(FValue::Error(ErrKind::Na)),
                                        Err(e) => FValue::Error(e),
                                    },
                                }
                            }
                        }
                    }
                }
            }
            FuncId::Sheets => {
                if nodes.is_empty() {
                    return FValue::number(self.wb.sheets.len() as f64);
                }
                if nodes.len() > 1 {
                    return FValue::Error(ErrKind::Value);
                }
                match nodes.first() {
                    Some(Node::Ref(re)) => {
                        if re.sheet2.is_some() {
                            if let Some(book) = re.book.as_deref() {
                                let Some(li) = crate::xlinks::resolve_book(self.wb, book) else {
                                    return FValue::Error(ErrKind::Ref);
                                };
                                return match self.link_three_d_slots(&self.wb.links[li], re) {
                                    Ok(slots) => FValue::number(slots.len() as f64),
                                    Err(e) => FValue::Error(e),
                                };
                            }
                            return match self.three_d_indices(re) {
                                Ok(idxs) => FValue::number(idxs.len() as f64),
                                Err(e) => FValue::Error(e),
                            };
                        }
                        if let Some(book) = re.book.as_deref() {
                            let Some(li) = crate::xlinks::resolve_book(self.wb, book) else {
                                return FValue::Error(ErrKind::Ref);
                            };
                            return match crate::xlinks::sheet_slot(&self.wb.links[li], re.sheet.as_deref()) {
                                Some(_) => FValue::number(1.0),
                                None => FValue::Error(ErrKind::Ref),
                            };
                        }
                        match self.sheet_index(re.sheet.as_deref(), si) {
                            Ok(_) => FValue::number(1.0),
                            Err(e) => FValue::Error(e),
                        }
                    }
                    Some(Node::Range(a, b)) => {
                        if a.sheet2.is_some() || b.sheet2.is_some() {
                            let rep = if a.sheet2.is_some() { a } else { b };
                            if let Some(book) = rep.book.as_deref() {
                                let Some(li) = crate::xlinks::resolve_book(self.wb, book) else {
                                    return FValue::Error(ErrKind::Ref);
                                };
                                return match self.link_three_d_slots(&self.wb.links[li], rep) {
                                    Ok(slots) => FValue::number(slots.len() as f64),
                                    Err(e) => FValue::Error(e),
                                };
                            }
                            return match self.three_d_indices(rep) {
                                Ok(idxs) => FValue::number(idxs.len() as f64),
                                Err(e) => FValue::Error(e),
                            };
                        }
                        if let Some(book) = a.book.as_deref().or(b.book.as_deref()) {
                            let Some(li) = crate::xlinks::resolve_book(self.wb, book) else {
                                return FValue::Error(ErrKind::Ref);
                            };
                            let sh = a.sheet.as_deref().or(b.sheet.as_deref());
                            return match crate::xlinks::sheet_slot(&self.wb.links[li], sh) {
                                Some(_) => FValue::number(1.0),
                                None => FValue::Error(ErrKind::Ref),
                            };
                        }
                        match self.sheet_index(a.sheet.as_deref(), si) {
                            Ok(_) => FValue::number(1.0),
                            Err(e) => FValue::Error(e),
                        }
                    }
                    Some(arg) => {
                        if let Node::Err(e) = arg {
                            return FValue::Error(*e);
                        }
                        match self.resolve_node_rect(arg, si) {
                            Ok((idx, r1, c1, r2, c2)) => {
                                if let Some(dw) = self.deps_watch {
                                    dw.record_dynamic_watch(
                                        (self.cur_sheet, self.cur.0, self.cur.1),
                                        idx,
                                        r1,
                                        c1,
                                        r2,
                                        c2,
                                    );
                                }
                                FValue::number(1.0)
                            }
                            Err(e)
                                if matches!(
                                    arg,
                                    Node::Spill(_)
                                        | Node::DynRange(..)
                                        | Node::Intersect(..)
                                        | Node::Name(_)
                                        | Node::ScopedName { .. }
                                        | Node::Func(..)
                                ) =>
                            {
                                if matches!(arg, Node::Func(f, _) if !matches!(
                                    f.id(),
                                    FuncId::Indirect
                                        | FuncId::Offset
                                        | FuncId::Index
                                        | FuncId::Choose
                                        | FuncId::XLookup
                                        | FuncId::If
                                        | FuncId::Ifs
                                        | FuncId::Switch
                                        | FuncId::Let
                                )) {
                                    FValue::Error(ErrKind::Value)
                                } else {
                                    FValue::Error(e)
                                }
                            }
                            Err(_) => FValue::Error(ErrKind::Value),
                        }
                    }
                    None => FValue::Error(ErrKind::Value),
                }
            }
            // ============ LAMBDA 家族（支持内联 LAMBDA、LET 绑定、命名 LAMBDA 及 eta-reduced 内置函数；保留完整二维形状，校验嵌套数组 `#CALC!` 与参数个数）
            FuncId::Map | FuncId::Reduce | FuncId::Scan | FuncId::ByRow | FuncId::ByCol | FuncId::MakeArray => {
                let expected_params = match id {
                    FuncId::Map => {
                        if nodes.len() < 2 {
                            return FValue::Error(ErrKind::Value);
                        }
                        nodes.len() - 1
                    }
                    FuncId::Reduce | FuncId::Scan | FuncId::MakeArray => {
                        if nodes.len() != 3 {
                            return FValue::Error(ErrKind::Value);
                        }
                        2
                    }
                    FuncId::ByRow | FuncId::ByCol => {
                        if nodes.len() != 2 {
                            return FValue::Error(ErrKind::Value);
                        }
                        1
                    }
                    _ => unreachable!(),
                };
                let callback = match self.resolve_callback(nodes.last().unwrap(), si, false) {
                    Ok(callback) => callback,
                    Err(e) => return FValue::Error(e),
                };
                if matches!(&callback, Callback::Label(_))
                    || matches!(&callback, Callback::Lambda(l) if l.params.len() != expected_params) {
                    return FValue::Error(ErrKind::Value);
                }

                let unbox_nested = |v: FValue| -> Result<FValue, ErrKind> {
                    let mut cur = v;
                    while let FValue::Array(a) = cur {
                        if a.rows == 1 && a.cols == 1 {
                            cur = a.get(0, 0);
                        } else {
                            return Err(ErrKind::Calc);
                        }
                    }
                    Ok(cur)
                };

                match id {
                    FuncId::Map => {
                        let input_nodes = &nodes[..nodes.len() - 1];
                        let blocks: Vec<Arg> = input_nodes
                            .iter()
                            .map(|n| self.operand_block(n, si))
                            .collect();
                        let dims: Vec<(usize, usize)> =
                            blocks.iter().map(functions::range_dims).collect();
                        let mut shape = (1usize, 1usize);
                        for &d in &dims {
                            let Some(next) = broadcast_dims(shape, d) else {
                                return FValue::Error(ErrKind::Value);
                            };
                            shape = next;
                        }
                        let (rows, cols) = shape;
                        if rows == 0 || cols == 0 || rows.saturating_mul(cols) > 1_000_000 {
                            return FValue::Error(ErrKind::Value);
                        }
                        let mut out = Vec::with_capacity(rows * cols);
                        for r in 0..rows {
                            for c in 0..cols {
                                let mut call_vals = Vec::with_capacity(blocks.len());
                                for (blk, &(br, bc)) in blocks.iter().zip(&dims) {
                                    call_vals.push(broadcast_get(blk.slice(), br, bc, r, c));
                                }
                                let v = self.apply_callback(&callback, call_vals, si);
                                match unbox_nested(v) {
                                    Ok(cell) => out.push(cell),
                                    Err(e) => return FValue::Error(e),
                                }
                            }
                        }
                        FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, out)))
                    }
                    FuncId::Reduce => {
                        let mut acc = self.eval_node(&nodes[0], si);
                        let input = self.operand_block(&nodes[1], si);
                        let vals = input.slice();
                        for v in vals {
                            acc = self.apply_callback(&callback, vec![acc, v.clone()], si);
                        }
                        acc
                    }
                    FuncId::Scan => {
                        let init = self.eval_node(&nodes[0], si);
                        let input = self.operand_block(&nodes[1], si);
                        let (rows, cols) = functions::range_dims(&input);
                        let vals = input.slice();
                        let mut acc = init;
                        let mut out = Vec::with_capacity(vals.len());
                        for v in vals {
                            let step = self.apply_callback(&callback, vec![acc, v.clone()], si);
                            match unbox_nested(step) {
                                Ok(cell) => {
                                    acc = cell.clone();
                                    out.push(cell);
                                }
                                Err(e) => return FValue::Error(e),
                            }
                        }
                        FValue::Array(std::sync::Arc::new(value::Array::new(
                            rows.max(1),
                            cols.max(1),
                            out,
                        )))
                    }
                    FuncId::MakeArray => {
                        let rows_f = match self.eval_node(&nodes[0], si).to_number() {
                            Ok(v) => v,
                            Err(e) => return FValue::Error(e),
                        };
                        let cols_f = match self.eval_node(&nodes[1], si).to_number() {
                            Ok(v) => v,
                            Err(e) => return FValue::Error(e),
                        };
                        if !rows_f.is_finite()
                            || !cols_f.is_finite()
                            || rows_f < 1.0
                            || cols_f < 1.0
                            || rows_f > MAX_ARRAY_ROWS as f64
                            || cols_f > MAX_ARRAY_COLS as f64
                        {
                            return FValue::Error(ErrKind::Value);
                        }
                        let rows = rows_f.trunc() as usize;
                        let cols = cols_f.trunc() as usize;
                        let Some(total) = rows.checked_mul(cols).filter(|&n| n > 0 && n <= 1_000_000) else {
                            return FValue::Error(ErrKind::Value);
                        };
                        let mut data = Vec::with_capacity(total);
                        for r in 0..rows {
                            for c in 0..cols {
                                let cv = vec![
                                    FValue::number((r + 1) as f64),
                                    FValue::number((c + 1) as f64),
                                ];
                                let step = self.apply_callback(&callback, cv, si);
                                match unbox_nested(step) {
                                    Ok(cell) => data.push(cell),
                                    Err(e) => return FValue::Error(e),
                                }
                            }
                        }
                        FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, data)))
                    }
                    FuncId::ByRow => {
                        let (rows, cols, data) = self.grid_of(&nodes[0], si);
                        if rows == 0 || cols == 0 {
                            return data.first().cloned().unwrap_or(FValue::Error(ErrKind::Value));
                        }
                        if matches!(&nodes[0], Node::Spill(_)) && data.len() == 1 {
                            if let FValue::Error(e) = data[0] {
                                return FValue::Error(e);
                            }
                        }
                        let mut out = Vec::with_capacity(rows);
                        for r in 0..rows {
                            let row: Vec<FValue> = (0..cols).map(|c| data[r * cols + c].clone()).collect();
                            let arg = FValue::Array(std::sync::Arc::new(value::Array::new(1, cols, row)));
                            let step = self.apply_callback(&callback, vec![arg], si);
                            match unbox_nested(step) {
                                Ok(cell) => out.push(cell),
                                Err(e) => return FValue::Error(e),
                            }
                        }
                        FValue::Array(std::sync::Arc::new(value::Array::new(rows.max(1), 1, out)))
                    }
                    _ => {
                        let (rows, cols, data) = self.grid_of(&nodes[0], si);
                        if rows == 0 || cols == 0 {
                            return data.first().cloned().unwrap_or(FValue::Error(ErrKind::Value));
                        }
                        if matches!(&nodes[0], Node::Spill(_)) && data.len() == 1 {
                            if let FValue::Error(e) = data[0] {
                                return FValue::Error(e);
                            }
                        }
                        let mut out = Vec::with_capacity(cols);
                        for c in 0..cols {
                            let col: Vec<FValue> = (0..rows).map(|r| data[r * cols + c].clone()).collect();
                            let arg = FValue::Array(std::sync::Arc::new(value::Array::new(rows, 1, col)));
                            let step = self.apply_callback(&callback, vec![arg], si);
                            match unbox_nested(step) {
                                Ok(cell) => out.push(cell),
                                Err(e) => return FValue::Error(e),
                            }
                        }
                        FValue::Array(std::sync::Arc::new(value::Array::new(1, cols.max(1), out)))
                    }
                }
            }
            FuncId::Lambda => {
                if nodes.is_empty() || nodes.len() > 254 {
                    return FValue::Error(ErrKind::Value);
                }
                let mut params: Vec<std::sync::Arc<str>> = Vec::with_capacity(nodes.len() - 1);
                let mut required = 0;
                for p in &nodes[..nodes.len() - 1] {
                    let Node::Name(n) = p else {
                        return FValue::Error(ErrKind::Value);
                    };
                    let name = if let Some(name) = crate::lambda_optional::unprefix(n, "_xlop.") {
                        let plain = crate::lambda_optional::unprefix(name, "_xlpm.").unwrap_or(name);
                        if plain.is_empty() || plain.contains('.') || plain.eq_ignore_ascii_case("TRUE")
                            || plain.eq_ignore_ascii_case("FALSE") || parse_a1(plain).is_some()
                        { return FValue::Error(ErrKind::Value); }
                        name
                    } else {
                        if required != params.len() { return FValue::Error(ErrKind::Value); }
                        required += 1;
                        n.as_str()
                    };
                    if params.iter().any(|prev| prev.eq_ignore_ascii_case(name)) {
                        return FValue::Error(ErrKind::Value);
                    }
                    params.push(name.into());
                }
                let mut body = nodes[nodes.len() - 1].clone();
                if self.ref_offset != (0, 0) {
                    compiled::relocate(&mut body, self.ref_offset.0, self.ref_offset.1);
                }
                FValue::Lambda(std::sync::Arc::new(crate::formula::value::LambdaVal {
                    params,
                    required,
                    env_extra: self.env_extra.clone(),
                    body,
                    env: self.env_stack.clone(),
                }))
            }
            FuncId::InternalBinChain if !nodes.is_empty() && nodes.len() % 2 == 1 => {
                let mut acc = self.operand_block(&nodes[0], si);
                for pair in nodes[1..].chunks_exact(2) {
                    let Some(op) = binop_from_node(&pair[0]) else {
                        return FValue::Error(ErrKind::Value);
                    };
                    let rhs_node = &pair[1];
                    if let Arg::Val(ref lv) = acc
                        && !matches!(lv, FValue::Array(_))
                        && matches!(
                            rhs_node,
                            Node::Ref(_) | Node::Number(_) | Node::Text(_) | Node::Bool(_) | Node::Empty
                        )
                    {
                        let rv = self.eval_node(rhs_node, si);
                        if !matches!(rv, FValue::Array(_)) {
                            acc = Arg::Val(bin_scalar(op, lv, &rv));
                            continue;
                        }
                        acc = Arg::Val(apply_binary_args(op, &acc, &Arg::Val(rv)));
                        continue;
                    }
                    let right = self.operand_block(rhs_node, si);
                    acc = Arg::Val(apply_binary_args(op, &acc, &right));
                }
                match acc {
                    Arg::Val(v) => v,
                    Arg::Range { values, rows, cols } => {
                        if rows == 1 && cols == 1 {
                            values.first().cloned().unwrap_or(FValue::Empty)
                        } else {
                            FValue::Array(std::sync::Arc::new(value::Array::new(
                                rows,
                                cols,
                                (*values).clone(),
                            )))
                        }
                    }
                }
            }
            FuncId::InternalCall if !nodes.is_empty() => {
                if let Node::ScopedName { book: None, sheet: Some(sheet), name: scoped_name } = &nodes[0] {
                    let Ok(target) = self.sheet_index(Some(sheet), si) else { return FValue::Error(ErrKind::Ref); };
                    let omitted: Vec<bool> = nodes[1..].iter().map(|n| matches!(n, Node::Empty)).collect();
                    let args = self.function_args(FuncId::Other, &nodes[1..], si);
                    if self.requested.is_some() { return FValue::Error(ErrKind::Ref); }
                    return self.call_named_lambda_omitted(scoped_name, target, true, &args, &omitted);
                }
                let target = self.eval_node(&nodes[0], si);
                match target {
                    FValue::Lambda(l) => self.call_lambda_nodes(&l, &nodes[1..], si),
                    _ => FValue::Error(ErrKind::Value),
                }
            }
            FuncId::IsOmitted => {
                if nodes.len() != 1 {
                    return FValue::Error(ErrKind::Value);
                }
                match nodes.first() {
                    Some(Node::Name(n)) => {
                        let is_om = self
                            .env_stack
                            .iter()
                            .rposition(|m| m.contains_key(n))
                            .and_then(|fi| self.env_extra.get(fi))
                            .is_some_and(|ex| ex.is_omitted(n));
                        FValue::Bool(is_om)
                    }
                    _ => FValue::Bool(false),
                }
            }
            FuncId::Cell => {
                let info = match nodes.first() {
                    Some(n) => match self.eval_node(n, si).scalar().to_text() {
                        Ok(s) => s.to_lowercase(),
                        Err(e) => return FValue::Error(e),
                    },
                    None => return FValue::Error(ErrKind::Value),
                };
                let (idx, r, c) = match nodes.get(1) {
                    None | Some(Node::Empty) => (si, self.cur.0, self.cur.1),
                    Some(arg) => {
                        if is_3d_ref_node(arg) {
                            return FValue::Error(ErrKind::Value);
                        }
                        match self.resolve_node_rect(arg, si) {
                            Ok((sidx, r1, c1, r2, c2)) => {
                                if !matches!(arg, Node::Ref(_) | Node::Range(..))
                                    && let Some(dw) = self.deps_watch
                                {
                                    dw.record_dynamic_watch(
                                        (self.cur_sheet, self.cur.0, self.cur.1),
                                        sidx,
                                        r1,
                                        c1,
                                        r2,
                                        c2,
                                    );
                                }
                                (sidx, r1 as u32, c1 as u32)
                            }
                            Err(e)
                                if matches!(
                                    arg,
                                    Node::Ref(_)
                                        | Node::Range(..)
                                        | Node::Spill(_)
                                        | Node::DynRange(..)
                                        | Node::Intersect(..)
                                        | Node::Name(_)
                                        | Node::ScopedName { .. }
                                        | Node::Func(..)
                                ) =>
                            {
                                return FValue::Error(e);
                            }
                            Err(_) => return FValue::Error(ErrKind::Value),
                        }
                    }
                };
                match info.as_str() {
                    "address" => {
                        let base = format!("${}${}", crate::model::col_label(c), r + 1);
                        let full = if idx != si {
                            format!(
                                "{}!{}",
                                format_sheet_name_for_ref(&self.wb.sheets[idx].name),
                                base
                            )
                        } else {
                            base
                        };
                        FValue::Text(full.into())
                    }
                    "row" => FValue::number((r + 1) as f64),
                    "col" => FValue::number((c + 1) as f64),
                    "contents" => self.cell_value(idx, r, c).scalar(),
                    "type" => match self.cell_value(idx, r, c).scalar() {
                        FValue::Empty => FValue::Text("b".into()),
                        FValue::Text(_) => FValue::Text("l".into()),
                        _ => FValue::Text("v".into()),
                    },
                    "width" => FValue::number(8.0),
                    "prefix" => FValue::Text("".into()),
                    "format" => {
                        let fmt = &self.wb.styles.get(self.wb.sheets[idx].style_of(r, c)).format;
                        let code = if fmt.is_empty() || fmt.eq_ignore_ascii_case("General") {
                            "G"
                        } else {
                            fmt.as_str()
                        };
                        FValue::Text(code.into())
                    }
                    "protect" => {
                        let locked = self.wb.styles.get(self.wb.sheets[idx].style_of(r, c)).locked;
                        FValue::number(if locked { 1.0 } else { 0.0 })
                    }
                    "parentheses" => FValue::number(0.0),
                    "color" => FValue::number(0.0),
                    "filename" => match self.wb.path.as_deref() {
                        Some(path) => FValue::Text(
                            format_excel_cell_filename(path, &self.wb.sheets[idx].name).into(),
                        ),
                        None => FValue::Text("".into()),
                    },
                    _ => FValue::Error(ErrKind::Value),
                }
            }
            FuncId::Areas => {
                if nodes.len() != 1 {
                    return FValue::Error(ErrKind::Value);
                }
                match self.count_areas(&nodes[0], si) {
                    Ok(n) => FValue::number(n as f64),
                    Err(e) => FValue::Error(e),
                }
            }
            FuncId::Info => {
                let kind = match nodes.first() {
                    Some(n) => match self.eval_node(n, si).scalar().to_text() {
                        Ok(s) => s.to_lowercase(),
                        Err(e) => return FValue::Error(e),
                    },
                    None => return FValue::Error(ErrKind::Value),
                };
                match kind.as_str() {
                    "numfile" => FValue::number(self.wb.sheets.len() as f64),
                    "release" => FValue::Text("16.0".into()),
                    "system" => FValue::Text("pcdos".into()),
                    "osversion" => FValue::Text("Windows (32-bit) NT 10.00".into()),
                    "recalc" => FValue::Text("Automatic".into()),
                    "directory" => match self.wb.path.as_deref() {
                        Some(path) => FValue::Text(format_excel_directory(path).into()),
                        None => FValue::Text("".into()),
                    },
                    "memavail" | "memused" | "totmem" => FValue::Text("".into()),
                    _ => FValue::Error(ErrKind::Value),
                }
            }
            FuncId::Row | FuncId::Column => {
                match nodes.first() {
                    None | Some(Node::Empty) => {
                        let v = if id == FuncId::Row { self.cur.0 + 1 } else { self.cur.1 + 1 };
                        FValue::number(v as f64)
                    }
                    Some(n) => {
                        if is_3d_ref_node(n) {
                            return FValue::Error(ErrKind::Value);
                        }
                        let emit_axis = |r1: i64, c1: i64, r2: i64, c2: i64| -> FValue {
                            if id == FuncId::Row {
                                if r1 == r2 {
                                    FValue::number((r1 + 1) as f64)
                                } else {
                                    let count = (r2 - r1 + 1).max(0) as usize;
                                    match checked_array_len(count, 1, MAX_ARRAY_CELLS) {
                                        Ok(total) => {
                                            let data = (0..total)
                                                .map(|off| FValue::number((r1 + off as i64 + 1) as f64))
                                                .collect();
                                            FValue::Array(std::sync::Arc::new(value::Array::new(
                                                total, 1, data,
                                            )))
                                        }
                                        Err(e) => FValue::Error(e),
                                    }
                                }
                            } else if c1 == c2 {
                                FValue::number((c1 + 1) as f64)
                            } else {
                                let count = (c2 - c1 + 1).max(0) as usize;
                                match checked_array_len(1, count, MAX_ARRAY_CELLS) {
                                    Ok(total) => {
                                        let data = (0..total)
                                            .map(|off| FValue::number((c1 + off as i64 + 1) as f64))
                                            .collect();
                                        FValue::Array(std::sync::Arc::new(value::Array::new(
                                            1, total, data,
                                        )))
                                    }
                                    Err(e) => FValue::Error(e),
                                }
                            }
                        };
                        if let Some(rr) = self.resolve_range_node(n, si)
                            && rr.is_ext()
                        {
                            let book = rr.book.as_deref().unwrap_or("");
                            let Some(li) = crate::xlinks::resolve_book(self.wb, book) else {
                                return FValue::Error(ErrKind::Ref);
                            };
                            if crate::xlinks::sheet_slot(&self.wb.links[li], rr.sheet.as_deref()).is_none()
                                || rr.r1() < 0
                                || rr.c1() < 0
                                || rr.r2() < rr.r1()
                                || rr.c2() < rr.c1()
                            {
                                return FValue::Error(ErrKind::Ref);
                            }
                            return emit_axis(rr.r1(), rr.c1(), rr.r2(), rr.c2());
                        }
                        if matches!(
                            n,
                            Node::Number(_)
                                | Node::Text(_)
                                | Node::Bool(_)
                                | Node::Array(..)
                                | Node::Unary(..)
                                | Node::Percent(_)
                                | Node::Binary(..)
                        ) {
                            return FValue::Error(ErrKind::Value);
                        }
                        match self.resolve_node_rect(n, si) {
                            Ok((idx, r1, c1, r2, c2)) => {
                                if !matches!(n, Node::Ref(_) | Node::Range(..))
                                    && let Some(dw) = self.deps_watch
                                {
                                    dw.record_dynamic_watch(
                                        (self.cur_sheet, self.cur.0, self.cur.1),
                                        idx,
                                        r1,
                                        c1,
                                        r2,
                                        c2,
                                    );
                                }
                                emit_axis(r1, c1, r2, c2)
                            }
                            // A LET/LAMBDA binding can contain an ordinary value. ROW and
                            // COLUMN reject that value just as they reject a scalar literal.
                            Err(ErrKind::Ref) if matches!(n, Node::Name(name)
                                if self.env_stack.iter().rposition(|env| env.contains_key(name))
                                    .and_then(|i| self.env_extra.get(i))
                                    .is_some_and(|env| env.reference(name) == ReturnedRef::Value)) => {
                                FValue::Error(ErrKind::Value)
                            }
                            Err(e) => FValue::Error(e),
                        }
                    }
                }
            }
            FuncId::Rows | FuncId::Columns => {
                let Some(arg) = nodes.first() else {
                    return FValue::Error(ErrKind::Value);
                };
                if nodes.len() != 1 || is_3d_ref_node(arg) {
                    return FValue::Error(ErrKind::Value);
                }
                if let Some(rr) = self.resolve_range_node(arg, si)
                    && rr.is_ext()
                {
                    let book = rr.book.as_deref().unwrap_or("");
                    let Some(li) = crate::xlinks::resolve_book(self.wb, book) else {
                        return FValue::Error(ErrKind::Ref);
                    };
                    if crate::xlinks::sheet_slot(&self.wb.links[li], rr.sheet.as_deref()).is_none()
                        || rr.r1() < 0
                        || rr.c1() < 0
                        || rr.r2() < rr.r1()
                        || rr.c2() < rr.c1()
                    {
                        return FValue::Error(ErrKind::Ref);
                    }
                    let count = if id == FuncId::Rows {
                        rr.r2() - rr.r1() + 1
                    } else {
                        rr.c2() - rr.c1() + 1
                    };
                    return FValue::number(count as f64);
                }
                match self.resolve_node_rect(arg, si) {
                    Ok((idx, r1, c1, r2, c2)) => {
                        if !matches!(arg, Node::Ref(_) | Node::Range(..))
                            && let Some(dw) = self.deps_watch
                        {
                            dw.record_dynamic_watch(
                                (self.cur_sheet, self.cur.0, self.cur.1),
                                idx,
                                r1,
                                c1,
                                r2,
                                c2,
                            );
                        }
                        let count = if id == FuncId::Rows {
                            (r2 - r1 + 1).max(0)
                        } else {
                            (c2 - c1 + 1).max(0)
                        };
                        FValue::number(count as f64)
                    }
                    Err(e)
                        if matches!(
                            arg,
                            Node::Ref(_)
                                | Node::Range(..)
                                | Node::Spill(_)
                                | Node::DynRange(..)
                                | Node::Intersect(..)
                        ) =>
                    {
                        FValue::Error(e)
                    }
                    Err(_) => match self.eval_node(arg, si) {
                        FValue::Error(err) => FValue::Error(err),
                        FValue::Array(a) => FValue::number(if id == FuncId::Rows {
                            a.rows as f64
                        } else {
                            a.cols as f64
                        }),
                        _ => FValue::number(1.0),
                    },
                }
            }
            FuncId::Indirect => {
                let txt = match nodes.first() {
                    Some(n) => match self.eval_node(n, si).to_text() {
                        Ok(s) => s,
                        Err(e) => return FValue::Error(e),
                    },
                    None => return FValue::Error(ErrKind::Ref),
                };
                let a1_style = match nodes.get(1) {
                    Some(n) if !matches!(n, Node::Empty) => match self.eval_node(n, si).to_bool() {
                        Ok(b) => b,
                        Err(e) => return FValue::Error(e),
                    },
                    _ => true,
                };
                let explicit_range = txt.contains(':');
                match self.resolve_indirect_rect(&txt, a1_style, si) {
                    Ok((idx, r1, c1, r2, c2)) => {
                        if let Some(r) = reference { *r = ReturnedRef::Local((idx, r1, c1, r2, c2)); }
                        if let Some(dw) = self.deps_watch {
                            dw.record_dynamic_watch((self.cur_sheet, self.cur.0, self.cur.1), idx, r1, c1, r2, c2);
                        }
                        if r1 == r2 && c1 == c2 && !explicit_range {
                            self.cell_value(idx, r1 as u32, c1 as u32).scalar()
                        } else {
                            match self.range_values_coords(idx, r1, c1, r2, c2) {
                                Ok(Arg::Range { values, rows, cols }) => FValue::Array(
                                    std::sync::Arc::new(value::Array::from_shared(rows, cols, values)),
                                ),
                                Ok(Arg::Val(v)) => v,
                                Err(e) => FValue::Error(e),
                            }
                        }
                    }
                    Err(e) => FValue::Error(e),
                }
            }
            FuncId::Offset if nodes.len() >= 3 => {
                let (idx, base_r, base_c, base_h, base_w) = match self.resolve_node_rect(&nodes[0], si) {
                    Ok((sidx, r1, c1, r2, c2)) => (sidx, r1, c1, r2 - r1 + 1, c2 - c1 + 1),
                    Err(e) => return FValue::Error(e),
                };
                let dr_f = match self.eval_node(&nodes[1], si).to_number() {
                    Ok(v) if v.is_finite() => v.trunc(),
                    Ok(_) => return FValue::Error(ErrKind::Ref),
                    Err(e) => return FValue::Error(e),
                };
                let dc_f = match self.eval_node(&nodes[2], si).to_number() {
                    Ok(v) if v.is_finite() => v.trunc(),
                    Ok(_) => return FValue::Error(ErrKind::Ref),
                    Err(e) => return FValue::Error(e),
                };
                if dr_f.abs() > 2_000_000.0 || dc_f.abs() > 2_000_000.0 {
                    return FValue::Error(ErrKind::Ref);
                }
                let dr = dr_f as i64;
                let dc = dc_f as i64;
                let h = match nodes.get(3) {
                    Some(n) if !matches!(n, Node::Empty) => match self.eval_node(n, si).to_number() {
                        Ok(v) if v.is_finite() && v.trunc().abs() <= 2_000_000.0 => v.trunc() as i64,
                        Ok(_) => return FValue::Error(ErrKind::Ref),
                        Err(e) => return FValue::Error(e),
                    },
                    _ => base_h,
                };
                let w = match nodes.get(4) {
                    Some(n) if !matches!(n, Node::Empty) => match self.eval_node(n, si).to_number() {
                        Ok(v) if v.is_finite() && v.trunc().abs() <= 2_000_000.0 => v.trunc() as i64,
                        Ok(_) => return FValue::Error(ErrKind::Ref),
                        Err(e) => return FValue::Error(e),
                    },
                    _ => base_w,
                };
                let (Some(r0), Some(c0)) = (base_r.checked_add(dr), base_c.checked_add(dc)) else {
                    return FValue::Error(ErrKind::Ref);
                };
                if r0 < 0 || c0 < 0 || h == 0 || w == 0 {
                    return FValue::Error(ErrKind::Ref);
                }
                let (r1, r2) = if h > 0 {
                    let Some(end) = r0.checked_add(h).and_then(|v| v.checked_sub(1)) else {
                        return FValue::Error(ErrKind::Ref);
                    };
                    (r0, end)
                } else {
                    let Some(start) = r0.checked_add(h).and_then(|v| v.checked_add(1)) else {
                        return FValue::Error(ErrKind::Ref);
                    };
                    (start, r0)
                };
                let (c1, c2) = if w > 0 {
                    let Some(end) = c0.checked_add(w).and_then(|v| v.checked_sub(1)) else {
                        return FValue::Error(ErrKind::Ref);
                    };
                    (c0, end)
                } else {
                    let Some(start) = c0.checked_add(w).and_then(|v| v.checked_add(1)) else {
                        return FValue::Error(ErrKind::Ref);
                    };
                    (start, c0)
                };
                if r1 < 0 || c1 < 0 || r2 > 1_048_575 || c2 > 16_383 {
                    return FValue::Error(ErrKind::Ref);
                }
                if let Some(r) = reference { *r = ReturnedRef::Local((idx, r1, c1, r2, c2)); }
                if let Some(dw) = self.deps_watch {
                    dw.record_dynamic_watch((self.cur_sheet, self.cur.0, self.cur.1), idx, r1, c1, r2, c2);
                }
                let has_explicit_size = nodes.get(3).is_some_and(|n| !matches!(n, Node::Empty))
                    || nodes.get(4).is_some_and(|n| !matches!(n, Node::Empty));
                if r1 == r2 && c1 == c2 && !has_explicit_size && base_h == 1 && base_w == 1 {
                    self.cell_value(idx, r1 as u32, c1 as u32).scalar()
                } else {
                    match self.range_values_coords(idx, r1, c1, r2, c2) {
                        Ok(Arg::Range { values, rows, cols }) => FValue::Array(
                            std::sync::Arc::new(value::Array::from_shared(rows, cols, values)),
                        ),
                        Err(e) => FValue::Error(e),
                        _ => FValue::Error(ErrKind::Ref),
                    }
                }
            }
            FuncId::Address if nodes.len() >= 2 => {
                let eval_one_addr = |row_v: &FValue,
                                     col_v: &FValue,
                                     abs_v: Option<&FValue>,
                                     a1_v: Option<&FValue>,
                                     sheet_v: Option<&FValue>|
                 -> FValue {
                    let row_f = match row_v.to_number() {
                        Ok(v) => v.floor(),
                        Err(e) => return FValue::Error(e),
                    };
                    let col_f = match col_v.to_number() {
                        Ok(v) => v.floor(),
                        Err(e) => return FValue::Error(e),
                    };
                    let abs = match abs_v {
                        Some(v) => match v.to_number() {
                            Ok(n) if n.is_finite() => n.trunc() as i32,
                            Ok(_) => return FValue::Error(ErrKind::Value),
                            Err(e) => return FValue::Error(e),
                        },
                        None => 1,
                    };
                    let a1_style = match a1_v {
                        Some(v) => match v.to_bool() {
                            Ok(b) => b,
                            Err(e) => return FValue::Error(e),
                        },
                        None => true,
                    };
                    let sheet = match sheet_v {
                        Some(v) => match v.to_text() {
                            Ok(s) => s,
                            Err(e) => return FValue::Error(e),
                        },
                        None => String::new(),
                    };
                    if !(1..=4).contains(&abs) {
                        return FValue::Error(ErrKind::Value);
                    }
                    let row_abs = matches!(abs, 1 | 2);
                    let col_abs = matches!(abs, 1 | 3);
                    let valid = |v: f64, max: u32, absolute: bool| {
                        let limit = f64::from(max);
                        if a1_style || absolute {
                            (1.0..=limit).contains(&v)
                        } else {
                            (-limit < v) && (v < limit)
                        }
                    };
                    if !valid(row_f, 1_048_576, row_abs) || !valid(col_f, 16_384, col_abs) {
                        return FValue::Error(ErrKind::Value);
                    }
                    let row = row_f as i32;
                    let col = col_f as i32;
                    let body = if a1_style {
                        let label = crate::model::col_label(col as u32 - 1);
                        let c = if col_abs { "$" } else { "" };
                        let r = if row_abs { "$" } else { "" };
                        format!("{c}{label}{r}{row}")
                    } else {
                        let component = |axis, value, absolute| {
                            if absolute { format!("{axis}{value}") }
                            else if value == 0 { format!("{axis}") }
                            else { format!("{axis}[{value}]") }
                        };
                        format!("{}{}", component('R', row, row_abs), component('C', col, col_abs))
                    };
                    FValue::Text(if sheet.is_empty() {
                        body.into()
                    } else {
                        format!("{}!{}", format_sheet_name_for_ref(&sheet), body).into()
                    })
                };

                let row_blk = self.operand_block(&nodes[0], si);
                let col_blk = self.operand_block(&nodes[1], si);
                let abs_blk = nodes
                    .get(2)
                    .filter(|n| !matches!(n, Node::Empty))
                    .map(|n| self.operand_block(n, si));
                let a1_blk = nodes
                    .get(3)
                    .filter(|n| !matches!(n, Node::Empty))
                    .map(|n| self.operand_block(n, si));
                let sh_blk = nodes
                    .get(4)
                    .filter(|n| !matches!(n, Node::Empty))
                    .map(|n| self.operand_block(n, si));
                let d_row = functions::range_dims(&row_blk);
                let d_col = functions::range_dims(&col_blk);
                let d_abs = abs_blk.as_ref().map_or((1, 1), functions::range_dims);
                let d_a1 = a1_blk.as_ref().map_or((1, 1), functions::range_dims);
                let d_sh = sh_blk.as_ref().map_or((1, 1), functions::range_dims);
                let is_lifted = d_row.0 > 1
                    || d_row.1 > 1
                    || d_col.0 > 1
                    || d_col.1 > 1
                    || d_abs.0 > 1
                    || d_abs.1 > 1
                    || d_a1.0 > 1
                    || d_a1.1 > 1
                    || d_sh.0 > 1
                    || d_sh.1 > 1;
                if !is_lifted {
                    eval_one_addr(
                        &row_blk.first(),
                        &col_blk.first(),
                        abs_blk.as_ref().map(Arg::first).as_ref(),
                        a1_blk.as_ref().map(Arg::first).as_ref(),
                        sh_blk.as_ref().map(Arg::first).as_ref(),
                    )
                } else {
                    let mut shape = (1usize, 1usize);
                    for d in [d_row, d_col, d_abs, d_a1, d_sh] {
                        let Some(next) = broadcast_dims(shape, d) else {
                            return FValue::Error(ErrKind::Value);
                        };
                        shape = next;
                    }
                    let (rows, cols) = shape;
                    if rows.saturating_mul(cols) > 1_000_000 {
                        return FValue::Error(ErrKind::Value);
                    }
                    let mut out = Vec::with_capacity(rows * cols);
                    for r in 0..rows {
                        for c in 0..cols {
                            let rv = broadcast_get(row_blk.slice(), d_row.0, d_row.1, r, c);
                            let cv = broadcast_get(col_blk.slice(), d_col.0, d_col.1, r, c);
                            let abv = abs_blk
                                .as_ref()
                                .map(|b| broadcast_get(b.slice(), d_abs.0, d_abs.1, r, c));
                            let a1v = a1_blk
                                .as_ref()
                                .map(|b| broadcast_get(b.slice(), d_a1.0, d_a1.1, r, c));
                            let shv = sh_blk
                                .as_ref()
                                .map(|b| broadcast_get(b.slice(), d_sh.0, d_sh.1, r, c));
                            out.push(eval_one_addr(
                                &rv,
                                &cv,
                                abv.as_ref(),
                                a1v.as_ref(),
                                shv.as_ref(),
                            ));
                        }
                    }
                    FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, out)))
                }
            }
            FuncId::Ifs => {
                if nodes.len() < 2 || !nodes.len().is_multiple_of(2) {
                    return FValue::Error(ErrKind::Value);
                }
                let mut i = 0;
                while i + 1 < nodes.len() {
                    let cv = self.eval_node(&nodes[i], si);
                    if let FValue::Array(ref ca) = cv
                        && (ca.rows > 1 || ca.cols > 1)
                    {
                        let pair_count = (nodes.len() - i) / 2;
                        let mut cond_blks = Vec::with_capacity(pair_count);
                        let mut val_blks = Vec::with_capacity(pair_count);
                        let mut shape = (ca.rows, ca.cols);
                        for p in 0..pair_count {
                            let cblk = if p == 0 {
                                Arg::Val(FValue::Array(ca.clone()))
                            } else {
                                self.operand_block(&nodes[i + p * 2], si)
                            };
                            let vblk = self.operand_block(&nodes[i + p * 2 + 1], si);
                            let Some(s1) = broadcast_dims(shape, functions::range_dims(&cblk)) else {
                                return FValue::Error(ErrKind::Value);
                            };
                            let Some(s2) = broadcast_dims(s1, functions::range_dims(&vblk)) else {
                                return FValue::Error(ErrKind::Value);
                            };
                            shape = s2;
                            cond_blks.push(cblk);
                            val_blks.push(vblk);
                        }
                        let (rows, cols) = shape;
                        if rows.saturating_mul(cols) > 1_000_000 {
                            return FValue::Error(ErrKind::Value);
                        }
                        let cdims: Vec<_> = cond_blks.iter().map(functions::range_dims).collect();
                        let vdims: Vec<_> = val_blks.iter().map(functions::range_dims).collect();
                        let mut out = Vec::with_capacity(rows * cols);
                        for r in 0..rows {
                            for c in 0..cols {
                                let mut picked = FValue::Error(ErrKind::Na);
                                for p in 0..pair_count {
                                    let cell_c = broadcast_get(
                                        cond_blks[p].slice(),
                                        cdims[p].0,
                                        cdims[p].1,
                                        r,
                                        c,
                                    );
                                    match cell_c.to_bool() {
                                        Ok(true) => {
                                            picked = broadcast_get(
                                                val_blks[p].slice(),
                                                vdims[p].0,
                                                vdims[p].1,
                                                r,
                                                c,
                                            );
                                            break;
                                        }
                                        Ok(false) => {}
                                        Err(e) => {
                                            picked = FValue::Error(e);
                                            break;
                                        }
                                    }
                                }
                                out.push(picked);
                            }
                        }
                        return FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, out)));
                    }
                    match cv.scalar().to_bool() {
                        Ok(true) => return self.eval_return_node(&nodes[i + 1], si, reference),
                        Ok(false) => i += 2,
                        Err(e) => return FValue::Error(e),
                    }
                }
                FValue::Error(ErrKind::Na)
            }
            FuncId::Switch => {
                if nodes.len() < 3 {
                    return FValue::Error(ErrKind::Value);
                }
                let expr_val = self.eval_node(&nodes[0], si);
                let has_default = nodes.len().is_multiple_of(2);
                let pair_end = if has_default { nodes.len() - 1 } else { nodes.len() };
                let expr_arr = match &expr_val {
                    FValue::Array(a) if a.rows > 1 || a.cols > 1 => Some(a.clone()),
                    _ => None,
                };
                if expr_arr.is_none() {
                    let target = expr_val.scalar();
                    if let FValue::Error(e) = target {
                        return FValue::Error(e);
                    }
                    let mut i = 1;
                    let mut lifted_at: Option<(usize, Arg)> = None;
                    while i + 1 < nodes.len() {
                        let case_v = self.eval_node(&nodes[i], si);
                        if matches!(&case_v, FValue::Array(a) if a.rows > 1 || a.cols > 1) {
                            lifted_at = Some((i, Arg::Val(case_v)));
                            break;
                        }
                        if let Ok(std::cmp::Ordering::Equal) = target.compare(&case_v.scalar()) {
                            return self.eval_return_node(&nodes[i + 1], si, reference);
                        }
                        i += 2;
                    }
                    if let Some((start_i, first_case)) = lifted_at {
                        let pair_count = (pair_end - start_i) / 2;
                        let mut case_blks = Vec::with_capacity(pair_count);
                        let mut res_blks = Vec::with_capacity(pair_count);
                        let mut shape = (1usize, 1usize);
                        for p in 0..pair_count {
                            let cblk = if p == 0 {
                                first_case.clone()
                            } else {
                                self.operand_block(&nodes[start_i + p * 2], si)
                            };
                            let rblk = self.operand_block(&nodes[start_i + p * 2 + 1], si);
                            let Some(s1) = broadcast_dims(shape, functions::range_dims(&cblk)) else {
                                return FValue::Error(ErrKind::Value);
                            };
                            let Some(s2) = broadcast_dims(s1, functions::range_dims(&rblk)) else {
                                return FValue::Error(ErrKind::Value);
                            };
                            shape = s2;
                            case_blks.push(cblk);
                            res_blks.push(rblk);
                        }
                        let def_blk = if has_default {
                            let d = self.operand_block(nodes.last().unwrap(), si);
                            let Some(s) = broadcast_dims(shape, functions::range_dims(&d)) else {
                                return FValue::Error(ErrKind::Value);
                            };
                            shape = s;
                            Some(d)
                        } else {
                            None
                        };
                        let (rows, cols) = shape;
                        if rows.saturating_mul(cols) > 1_000_000 {
                            return FValue::Error(ErrKind::Value);
                        }
                        let cdims: Vec<_> = case_blks.iter().map(functions::range_dims).collect();
                        let rdims: Vec<_> = res_blks.iter().map(functions::range_dims).collect();
                        let ddims = def_blk.as_ref().map(functions::range_dims);
                        let mut out = Vec::with_capacity(rows * cols);
                        for r in 0..rows {
                            for c in 0..cols {
                                let mut picked: Option<FValue> = None;
                                for p in 0..pair_count {
                                    let cv = broadcast_get(
                                        case_blks[p].slice(),
                                        cdims[p].0,
                                        cdims[p].1,
                                        r,
                                        c,
                                    );
                                    if let Ok(std::cmp::Ordering::Equal) = target.compare(&cv) {
                                        picked = Some(broadcast_get(
                                            res_blks[p].slice(),
                                            rdims[p].0,
                                            rdims[p].1,
                                            r,
                                            c,
                                        ));
                                        break;
                                    }
                                }
                                out.push(picked.unwrap_or_else(|| match (&def_blk, ddims) {
                                    (Some(db), Some((dr, dc))) => {
                                        broadcast_get(db.slice(), dr, dc, r, c)
                                    }
                                    _ => FValue::Error(ErrKind::Na),
                                }));
                            }
                        }
                        return FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, out)));
                    }
                    return if has_default {
                        self.eval_return_node(nodes.last().unwrap(), si, reference)
                    } else {
                        FValue::Error(ErrKind::Na)
                    };
                }
                let ea = expr_arr.unwrap();
                let pair_count = (pair_end - 1) / 2;
                let mut case_blks = Vec::with_capacity(pair_count);
                let mut res_blks = Vec::with_capacity(pair_count);
                let mut shape = (ea.rows, ea.cols);
                for p in 0..pair_count {
                    let cblk = self.operand_block(&nodes[1 + p * 2], si);
                    let rblk = self.operand_block(&nodes[2 + p * 2], si);
                    let Some(s1) = broadcast_dims(shape, functions::range_dims(&cblk)) else {
                        return FValue::Error(ErrKind::Value);
                    };
                    let Some(s2) = broadcast_dims(s1, functions::range_dims(&rblk)) else {
                        return FValue::Error(ErrKind::Value);
                    };
                    shape = s2;
                    case_blks.push(cblk);
                    res_blks.push(rblk);
                }
                let def_blk = if has_default {
                    let d = self.operand_block(nodes.last().unwrap(), si);
                    let Some(s) = broadcast_dims(shape, functions::range_dims(&d)) else {
                        return FValue::Error(ErrKind::Value);
                    };
                    shape = s;
                    Some(d)
                } else {
                    None
                };
                let (rows, cols) = shape;
                if rows.saturating_mul(cols) > 1_000_000 {
                    return FValue::Error(ErrKind::Value);
                }
                let cdims: Vec<_> = case_blks.iter().map(functions::range_dims).collect();
                let rdims: Vec<_> = res_blks.iter().map(functions::range_dims).collect();
                let ddims = def_blk.as_ref().map(functions::range_dims);
                let mut out = Vec::with_capacity(rows * cols);
                for r in 0..rows {
                    for c in 0..cols {
                        let ev = broadcast_get(&ea.data, ea.rows, ea.cols, r, c);
                        if let FValue::Error(e) = ev {
                            out.push(FValue::Error(e));
                            continue;
                        }
                        let mut picked: Option<FValue> = None;
                        for p in 0..pair_count {
                            let cv = broadcast_get(
                                case_blks[p].slice(),
                                cdims[p].0,
                                cdims[p].1,
                                r,
                                c,
                            );
                            if let Ok(std::cmp::Ordering::Equal) = ev.compare(&cv) {
                                picked = Some(broadcast_get(
                                    res_blks[p].slice(),
                                    rdims[p].0,
                                    rdims[p].1,
                                    r,
                                    c,
                                ));
                                break;
                            }
                        }
                        out.push(picked.unwrap_or_else(|| match (&def_blk, ddims) {
                            (Some(db), Some((dr, dc))) => broadcast_get(db.slice(), dr, dc, r, c),
                            _ => FValue::Error(ErrKind::Na),
                        }));
                    }
                }
                FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, out)))
            }
            FuncId::Choose => {
                if nodes.len() < 2 {
                    return FValue::Error(ErrKind::Value);
                }
                let n_choices = nodes.len() - 1;
                let parse_idx = |v: &FValue| -> Result<usize, ErrKind> {
                    let n = v.to_number()?;
                    if !n.is_finite() {
                        return Err(ErrKind::Value);
                    }
                    let k = n.trunc();
                    if k < 1.0 || k > n_choices as f64 {
                        return Err(ErrKind::Value);
                    }
                    Ok(k as usize)
                };
                let idx_val = self.eval_node(&nodes[0], si);
                if let FValue::Array(ref ia) = idx_val
                    && (ia.rows > 1 || ia.cols > 1)
                {
                    // 仅惰性求值被索引数组实际引用的分支，再广播所有参与维度（LR-4 / LR-29）
                    let mut cache: Vec<Option<Arg>> = vec![None; nodes.len()];
                    let mut shape = (ia.rows, ia.cols);
                    for v in ia.data.iter() {
                        if let Ok(k) = parse_idx(v)
                            && cache[k].is_none()
                        {
                            let blk = self.operand_block(&nodes[k], si);
                            let Some(next) = broadcast_dims(shape, functions::range_dims(&blk))
                            else {
                                return FValue::Error(ErrKind::Value);
                            };
                            shape = next;
                            cache[k] = Some(blk);
                        }
                    }
                    let (rows, cols) = shape;
                    if rows.saturating_mul(cols) > 1_000_000 {
                        return FValue::Error(ErrKind::Value);
                    }
                    let mut out = Vec::with_capacity(rows * cols);
                    for r in 0..rows {
                        for c in 0..cols {
                            let iv = broadcast_get(&ia.data, ia.rows, ia.cols, r, c);
                            match parse_idx(&iv) {
                                Ok(k) => {
                                    let blk = cache[k].as_ref().unwrap();
                                    let (br, bc) = functions::range_dims(blk);
                                    out.push(broadcast_get(blk.slice(), br, bc, r, c));
                                }
                                Err(e) => out.push(FValue::Error(e)),
                            }
                        }
                    }
                    return FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, out)));
                }
                let k = match parse_idx(&idx_val.scalar()) {
                    Ok(k) => k,
                    Err(e) => return FValue::Error(e),
                };
                self.eval_return_node(&nodes[k], si, reference)
            }
            // ============ INDEX O(1) / 单行单列 / 多区联合 area_num 快速路径
            FuncId::Index => {
                if !(2..=4).contains(&nodes.len()) {
                    return FValue::Error(ErrKind::Value);
                }
                if is_3d_ref_node(&nodes[0]) {
                    return FValue::Error(ErrKind::Value);
                }
                let mut areas = Vec::new();
                collect_union_areas(&nodes[0], &mut areas);
                if areas.is_empty() {
                    return FValue::Error(ErrKind::Ref);
                }
                let area_idx = if nodes.len() == 4 {
                    if matches!(nodes[3], Node::Empty) {
                        return FValue::Error(ErrKind::Value);
                    }
                    let n = match self.eval_node(&nodes[3], si).scalar().to_number() {
                        Ok(n) => n,
                        Err(e) => return FValue::Error(e),
                    };
                    if !n.is_finite() || n.trunc() < 1.0 {
                        return FValue::Error(ErrKind::Value);
                    }
                    let k = n.trunc() as usize;
                    if k > areas.len() {
                        return FValue::Error(ErrKind::Ref);
                    }
                    k - 1
                } else {
                    0
                };
                let chosen = areas[area_idx];
                if is_3d_ref_node(chosen) {
                    return FValue::Error(ErrKind::Value);
                }
                match self.lookup_input(chosen, si) {
                    Err(e) => FValue::Error(e),
                    Ok(LookupInput::Reference(rr)) => {
                        self.eval_index_fast(&rr, &nodes[..nodes.len().min(3)], si, reference)
                    }
                    Ok(LookupInput::Value(value)) => {
                        let mut args = vec![value];
                        args.extend(self.function_args(id, &nodes[1..nodes.len().min(3)], si));
                        functions::call_id_in(self.ctx, id, name.as_str(), &args)
                    }
                }
            }
            // ============ XLOOKUP / XMATCH 统一引擎（支持标量/数组键、全序近似、整列空尾、惰性 if_not_found 与 O(1) 缓存）
            FuncId::XLookup => self.eval_xlookup(nodes, si, reference),
            FuncId::XMatch => self.eval_xmatch(nodes, si),
            // ============ 查找函数快速路径：零 `RefExpr`/`String` 克隆（支持数组提升与精确空白语义）
            FuncId::VLookup | FuncId::HLookup | FuncId::Match if nodes.len() >= 2 => {
                if is_3d_ref_node(&nodes[1]) {
                    return FValue::Error(ErrKind::Value);
                }
                let key_val = self.eval_node(&nodes[0], si);
                if let FValue::Error(e) = key_val {
                    return FValue::Error(e);
                }
                // P2-7a: 与 INDEX/XLOOKUP 对齐，支持 INDIRECT("1:2") / OFFSET / IF 等动态引用返回走快速未裁剪路径
                let resolved = self.resolve_range_node(&nodes[1], si).or_else(|| {
                    let (idx, r1, c1, r2, c2) = self.resolve_node_rect(&nodes[1], si).ok()?;
                    if !matches!(&nodes[1], Node::Ref(_) | Node::Range(..))
                        && let Some(dw) = self.deps_watch
                    {
                        dw.record_dynamic_watch(
                            (self.cur_sheet, self.cur.0, self.cur.1),
                            idx,
                            r1,
                            c1,
                            r2,
                            c2,
                        );
                    }
                    let sh = self.wb.sheets.get(idx).map(|s| Cow::Owned(s.name.clone()));
                    Some(ResolvedRange {
                        book: None,
                        sheet: sh,
                        sheet2: None,
                        a_row: r1,
                        a_col: c1,
                        b_row: r2,
                        b_col: c2,
                        a_row_abs: true,
                        a_col_abs: true,
                        b_row_abs: true,
                        b_col_abs: true,
                    })
                });
                let Some(lr) = resolved else {
                    if id == FuncId::VLookup
                        && let Some(v) =
                            self.try_eval_vlookup_virtual_table(&key_val, &nodes[1], nodes, si)
                    {
                        return v;
                    }
                    if id == FuncId::Match {
                        if let Some(v) =
                            self.try_eval_match_expr_concat(&key_val, &nodes[1], nodes, si)
                        {
                            return v;
                        }
                        if let Some(v) =
                            self.try_eval_match_bool_mul(&key_val, &nodes[1], nodes, si)
                        {
                            return v;
                        }
                    }
                    return self.call_generic_id(id, name.as_str(), nodes, si);
                };
                self.eval_lookup_fast(id, key_val, lr, nodes, si)
            }
            // ============ LOOKUP 向量/数组快路径（复用持久化 SharedApproxCol，免二维矩阵物化）
            FuncId::Lookup if (2..=3).contains(&nodes.len()) => {
                if let Some(v) = self.try_eval_lookup_vec_fast(nodes, si) {
                    return v;
                }
                self.call_generic_id(id, name.as_str(), nodes, si)
            }
            // ============ SUMPRODUCT 列式零拷贝切片点积快路径（含未裁剪形状校验、空白尾行补算与标量错误优先，`CA-12`/`P0-3`/`P2-6a`）
            FuncId::SumProduct if !nodes.is_empty() => {
                let prev_floor = self.crop_floor;
                let (has_row_crop, has_col_crop, crop_mr, crop_mc) =
                    self.collect_cropped_axis_bounds(nodes, si);
                let multi_floor = self.collect_full_axis_bounds(nodes, si);
                let out = if let Some(v) = self.try_sparse_sumproduct(nodes, si) {
                    v
                } else if nodes.len() >= 2
                    && {
                        if let Some((fr, fc)) = multi_floor {
                            self.crop_floor = Some(match prev_floor {
                                Some((pr, pc)) => (pr.max(fr), pc.max(fc)),
                                None => (fr, fc),
                            });
                        }
                        true
                    }
                    && let Some(v) = self.try_stream_sumproduct(nodes, si)
                {
                    v
                } else if {
                    self.crop_floor = prev_floor;
                    true
                } && let Some(v) = self.try_chunked_sumproduct(nodes, si)
                {
                    v
                } else {
                    // 非流式路径：若存在整列/整行/超大区裁剪，将裁剪下界推至 max_used + 1，
                    // 确保最后一行/列是所有引用表上 100% 空白的原型行/列，以 O(used) 精确补算被裁掉的空白尾。
                    let mut floor = multi_floor;
                    if has_row_crop || has_col_crop {
                        let fr = if has_row_crop {
                            crop_mr.saturating_add(1).min(1_048_575)
                        } else {
                            0
                        };
                        let fc = if has_col_crop {
                            crop_mc.saturating_add(1).min(16_383)
                        } else {
                            0
                        };
                        floor = Some(match floor {
                            Some((er, ec)) => (er.max(fr), ec.max(fc)),
                            None => (fr, fc),
                        });
                    }
                    if let Some((fr, fc)) = floor {
                        self.crop_floor = Some(match prev_floor {
                            Some((pr, pc)) => (pr.max(fr), pc.max(fc)),
                            None => (fr, fc),
                        });
                    }
                    let args = if has_row_crop || has_col_crop {
                        if let Some((args, _)) = self.compact_array_args(id, nodes, si) {
                            args
                        } else {
                            // Element values or shape may depend on position: evaluate the actual extent.
                            self.crop_floor = Some((1_048_575, 16_383));
                            self.function_args(id, nodes, si)
                        }
                    } else {
                        self.function_args(id, nodes, si)
                    };
                    if self.requested.is_some() {
                        FValue::Error(ErrKind::Ref)
                    } else if let Some(err) = args.iter().find_map(|a| match a {
                        Arg::Val(FValue::Error(e)) => Some(*e),
                        _ => None,
                    }) {
                        FValue::Error(err)
                    } else {
                        let mut dims_ok = true;
                        let mut first_eff: Option<(usize, usize)> = None;
                        let mut first_mat: Option<(usize, usize)> = None;
                        for (node, a) in nodes.iter().zip(&args) {
                            let md = functions::range_dims(a);
                            let ed = self.node_uncropped_dims(node, si).unwrap_or(md);
                            if let Some(prev) = first_eff {
                                if ed != prev {
                                    dims_ok = false;
                                    break;
                                }
                            } else {
                                first_eff = Some(ed);
                            }
                            if let Some(prev) = first_mat {
                                if md != prev {
                                    dims_ok = false;
                                    break;
                                }
                            } else {
                                first_mat = Some(md);
                            }
                        }
                        if !dims_ok {
                            FValue::Error(ErrKind::Value)
                        } else {
                            let base = functions::call_id_in(self.ctx, id, name.as_str(), &args);
                            if let (&FValue::Number(mut sum), Some((er, ec)), Some((mr, mc))) =
                                (&base, first_eff, first_mat)
                                && (er > mr || ec > mc)
                                && mr >= 1
                                && mc >= 1
                                && !nodes.iter().any(Self::node_has_position_or_nondet)
                            {
                                let prod_at = |r: usize, c: usize| -> Result<f64, ErrKind> {
                                    let mut p = 1.0f64;
                                    for a in &args {
                                        match functions::range_get(a, r, c) {
                                            FValue::Number(n) => p *= n,
                                            FValue::Error(e) => return Err(e),
                                            _ => p = 0.0,
                                        }
                                    }
                                    Ok(p)
                                };
                                let mut tail_err = None;
                                if er > mr && ec == mc {
                                    let tail_rows = (er - mr) as f64;
                                    let mut row_sum = 0.0f64;
                                    for c in 0..mc {
                                        match prod_at(mr - 1, c) {
                                            Ok(p) => row_sum += p,
                                            Err(e) => {
                                                tail_err = Some(e);
                                                break;
                                            }
                                        }
                                    }
                                    sum += row_sum * tail_rows;
                                } else if ec > mc && er == mr {
                                    let tail_cols = (ec - mc) as f64;
                                    let mut col_sum = 0.0f64;
                                    for r in 0..mr {
                                        match prod_at(r, mc - 1) {
                                            Ok(p) => col_sum += p,
                                            Err(e) => {
                                                tail_err = Some(e);
                                                break;
                                            }
                                        }
                                    }
                                    sum += col_sum * tail_cols;
                                } else if er > mr && ec > mc {
                                    let tail_rows = (er - mr) as f64;
                                    let tail_cols = (ec - mc) as f64;
                                    let mut row_sum = 0.0f64;
                                    let mut col_sum = 0.0f64;
                                    for c in 0..mc {
                                        match prod_at(mr - 1, c) {
                                            Ok(p) => row_sum += p,
                                            Err(e) => {
                                                tail_err = Some(e);
                                                break;
                                            }
                                        }
                                    }
                                    if tail_err.is_none() {
                                        for r in 0..mr {
                                            match prod_at(r, mc - 1) {
                                                Ok(p) => col_sum += p,
                                                Err(e) => {
                                                    tail_err = Some(e);
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    if tail_err.is_none() {
                                        match prod_at(mr - 1, mc - 1) {
                                            Ok(corner) => {
                                                sum += row_sum * tail_rows
                                                    + col_sum * tail_cols
                                                    + corner * tail_rows * tail_cols;
                                            }
                                            Err(e) => tail_err = Some(e),
                                        }
                                    }
                                }
                                if let Some(e) = tail_err {
                                    FValue::Error(e)
                                } else {
                                    FValue::number(sum)
                                }
                            } else {
                                base
                            }
                        }
                    }
                };
                self.crop_floor = prev_floor;
                out
            }
            // ============ 区域聚合缓存 + 零物化流式 COUNTIF / 单列及二维/多参聚合
            FuncId::Sum
            | FuncId::SumIf
            | FuncId::CountBlank
            | FuncId::CountIf
            | FuncId::Count
            | FuncId::CountA
            | FuncId::Average
            | FuncId::Max
            | FuncId::Min
                if !nodes.is_empty() =>
            {
                let simple = matches!(
                    id,
                    FuncId::Sum
                        | FuncId::Count
                        | FuncId::CountA
                        | FuncId::Average
                        | FuncId::Max
                        | FuncId::Min
                );
                if simple && nodes.len() > 1 {
                    if let Some(streamed) = self.try_stream_multi_arg_agg(id, nodes, si) {
                        return streamed;
                    }
                    return self.call_generic_id(id, name.as_str(), nodes, si);
                }
                let ok_arity = if simple || id == FuncId::CountBlank { nodes.len() == 1 } else { nodes.len() >= 2 };
                if ok_arity {
                    if matches!(id, FuncId::SumIf | FuncId::CountIf | FuncId::CountBlank)
                        && (is_3d_ref_node(&nodes[0])
                            || nodes.get(2).is_some_and(is_3d_ref_node))
                    {
                        return FValue::Error(ErrKind::Value);
                    }
                    if let Some(rr) = self.resolve_range_node(&nodes[0], si) {
                        if rr.is_3d() {
                            if matches!(id, FuncId::SumIf | FuncId::CountIf | FuncId::CountBlank) {
                                return FValue::Error(ErrKind::Value);
                            }
                            return self.call_generic_id(id, name.as_str(), nodes, si);
                        }
                        if rr.is_ext() {
                            return self.call_generic_id(id, name.as_str(), nodes, si);
                        }
                        let si2 = match self.sheet_index(rr.sheet.as_deref(), si) {
                            Ok(i) => i,
                            Err(e) => return FValue::Error(e),
                        };
                        if simple
                            && matches!(nodes[0], Node::Range(..))
                            && let Some((key, end)) = self.prefix_range_resolved(si2, &rr)
                        {
                            let start = profile_enabled().then(std::time::Instant::now);
                            let result = self.prefix_agg(id, key, end);
                            if let Some(t) = start { prof_record("AGG#prefix", t.elapsed().as_secs_f64()); }
                            return result;
                        }
                        let sum_spec = if id == FuncId::SumIf && nodes.len() >= 3 {
                            match self.resolve_sumif_amount(nodes, si) {
                                Some(sr) if sr.is_3d() => return FValue::Error(ErrKind::Value),
                                Some(sr) if !sr.is_ext() => {
                                    match self.sheet_index(sr.sheet.as_deref(), si) {
                                        Ok(sidx) => {
                                            if let Some(watch) = self.deps_watch {
                                                watch.record_dynamic_watch((self.cur_sheet, self.cur.0, self.cur.1),
                                                    sidx, sr.r1(), sr.c1(), sr.r2(), sr.c2());
                                            }
                                            Some((sidx, sr.r1(), sr.c1(), sr.r2(), sr.c2()))
                                        }
                                        Err(e) => return FValue::Error(e),
                                    }
                                }
                                _ => return self.sparse_computed_if(id, nodes, si)
                                    .unwrap_or_else(|| self.call_generic_id(id, name.as_str(), nodes, si)),
                            }
                        } else {
                            None
                        };
                        if matches!(id, FuncId::SumIf | FuncId::CountIf) {
                            let crit_val = self.eval_node(&nodes[1], si);
                            if self.requested.is_some() {
                                return FValue::Error(ErrKind::Ref);
                            }
                            if let FValue::Array(ref arr) = crit_val
                                && (arr.rows > 1 || arr.cols > 1)
                            {
                                let Ok(total) = checked_array_len(arr.rows, arr.cols, 1_000_000) else {
                                    return FValue::Error(ErrKind::Value);
                                };
                                let range_tuple = (si2, rr.r1(), rr.c1(), rr.r2(), rr.c2());
                                let area_i64 = (rr.r2() - rr.r1() + 1)
                                    .saturating_mul(rr.c2() - rr.c1() + 1);
                                if (area_i64 > 200_000 || (rr.c1() == 0 && rr.c2() == 16_383))
                                    && let Ok(area) = usize::try_from(area_i64)
                                {
                                    let tuples: Vec<Option<Vec<conditional_index::CondCrit>>> = arr
                                        .data
                                        .iter()
                                        .take(total)
                                        .map(|v| Some(vec![conditional_index::CondCrit::from_fvalue(v)]))
                                        .collect();
                                    let (func_code, amt) = if id == FuncId::CountIf {
                                        (1u8, None)
                                    } else {
                                        (0u8, Some(sum_spec.unwrap_or(range_tuple)))
                                    };
                                    if let Some(res) = self.scan_sparse_ifs_many_typed(
                                        func_code,
                                        amt,
                                        &[range_tuple],
                                        &tuples,
                                        area,
                                    ) {
                                        return FValue::Array(std::sync::Arc::new(
                                            value::Array::new(arr.rows, arr.cols, res),
                                        ));
                                    }
                                }
                                let mut out = Vec::with_capacity(total);
                                for elem in arr.data.iter().take(total) {
                                    out.push(self.eval_single_if_scalar(
                                        id,
                                        name.as_str(),
                                        si2,
                                        &rr,
                                        sum_spec,
                                        elem,
                                    ));
                                    if self.requested.is_some() {
                                        return FValue::Error(ErrKind::Ref);
                                    }
                                }
                                return FValue::Array(std::sync::Arc::new(value::Array::new(
                                    arr.rows, arr.cols, out,
                                )));
                            }
                            return self.eval_single_if_scalar(
                                id,
                                name.as_str(),
                                si2,
                                &rr,
                                sum_spec,
                                &crit_val.scalar(),
                            );
                        }
                        if id == FuncId::CountBlank {
                            return self.eval_single_if_scalar(
                                id,
                                name.as_str(),
                                si2,
                                &rr,
                                None,
                                &FValue::Text("".into()),
                            );
                        }
                        let range_tuple = (si2, rr.r1(), rr.c1(), rr.r2(), rr.c2());
                        let key = AggCacheKey {
                            range: range_tuple,
                            sum_range: None,
                            func: match id {
                                FuncId::Sum => 1u8,
                                FuncId::CountA => 4,
                                FuncId::Average => 5,
                                FuncId::Max => 6,
                                FuncId::Min => 7,
                                _ => 8,
                            },
                            crit: CritCacheKey::None,
                        };
                        if let Some(v) = self.agg_cache.get(&key) {
                            self.agg_hits += 1;
                            return v.clone();
                        }
                        self.agg_miss += 1;
                        let t0 = profile_enabled().then(std::time::Instant::now);
                        if let Some(streamed) = self.try_stream_single_col_agg(
                            id,
                            si2,
                            rr.r1(),
                            rr.c1(),
                            rr.r2(),
                            rr.c2(),
                        ) {
                            if let Some(start) = t0 {
                                prof_record(&format!("{name}#agg"), start.elapsed().as_secs_f64());
                            }
                            if self.requested.is_none() {
                                self.agg_cache.insert(key, streamed.clone());
                            }
                            return streamed;
                        }
                        let (rows, cols, data) =
                            self.cached_grid_coords(si2, rr.r1(), rr.c1(), rr.r2(), rr.c2());
                        let range = Arg::Range { values: data, rows, cols };
                        let out = functions::call_id_in(self.ctx, id, name.as_str(), &[range]);
                        if let Some(start) = t0 {
                            prof_record(&format!("{name}#agg"), start.elapsed().as_secs_f64());
                        }
                        if self.requested.is_none() {
                            self.agg_cache.insert(key, out.clone());
                        }
                        return out;
                    } else if matches!(id, FuncId::CountBlank | FuncId::CountIf | FuncId::SumIf)
                        && let Some(value) = self.sparse_computed_if(id, nodes, si)
                    {
                        return value;
                    }
                }
                self.call_generic_id(id, name.as_str(), nodes, si)
            }
            _ => self.eval_func_generic(name, nodes, si),
        }
    }

    fn eval_single_if_scalar(
        &mut self,
        id: FuncId,
        name: &str,
        si2: usize,
        rr: &ResolvedRange<'_>,
        sum_spec: Option<RangeKey>,
        crit_val: &FValue,
    ) -> FValue {
        let range_tuple = (si2, rr.r1(), rr.c1(), rr.r2(), rr.c2());
        if let Err(e) = functions::check_legacy_key(crit_val) { return FValue::Error(e); }
        let crit_key = if id == FuncId::CountBlank {
            CritCacheKey::BlankStr
        } else {
            CritCacheKey::from_fvalue(crit_val)
        };
        let key = AggCacheKey {
            range: range_tuple,
            sum_range: sum_spec,
            func: match id {
                FuncId::SumIf => 2,
                _ => 3,
            },
            crit: crit_key,
        };
        if let Some(v) = self.agg_cache.get(&key) {
            self.agg_hits += 1;
            return v.clone();
        }
        self.agg_miss += 1;
        let t0 = profile_enabled().then(std::time::Instant::now);
        let cond_crit = if id == FuncId::CountBlank {
            conditional_index::CondCrit::parse_str("")
        } else {
            conditional_index::CondCrit::from_fvalue(crit_val)
        };
        if let Some(value) = self.sparse_single_if_typed(id, range_tuple, sum_spec, &cond_crit) {
            if self.requested.is_none() && !self.aborted {
                self.agg_cache.insert(key, value.clone());
            }
            return value;
        }
        if let Some(value) =
            self.try_eval_expanding_single_if(id, si2, rr, sum_spec, &cond_crit, &key.crit)
        {
            if let Some(start) = t0 {
                prof_record(&format!("{name}#expand"), start.elapsed().as_secs_f64());
            }
            if self.requested.is_none() && !self.aborted {
                self.agg_cache.insert(key, value.clone());
            }
            return value;
        }
        let c = if id == FuncId::CountBlank {
            functions::Crit::parse("")
        } else {
            functions::Crit::from_fvalue(crit_val)
        };
        let out = match id {
            FuncId::CountIf | FuncId::CountBlank => {
                let full_gk = self.grid_key_coords(si2, rr.r1(), rr.c1(), rr.r2(), rr.c2());
                let gk = full_gk.map(|mut g| {
                    if g.2 == g.4 && (g.3 - g.1) >= 255 && !cond_crit.matches_empty() {
                        let cm = self.col_max_row(si2, g.2 as u32);
                        g.3 = aligned_col_end_row(g.1, cm, g.3);
                    }
                    g
                });
                // P1-1: route single-column COUNTIF/COUNTBLANK (>= 256 rows) through persistent/pass-cached
                // `SharedCondColumn` (O(log N) sorted_nums / O(1) collated_text_rows & typed_dict) BEFORE
                // falling back to scanning or `Vec<FValue>` materialization!
                if let Some(gk_val) = gk
                    && let Some(fast_count) =
                        self.try_eval_countif_cond_col(gk_val, &cond_crit, id == FuncId::CountBlank)
                {
                    fast_count
                } else if self.requested.is_none()
                    && let Some(ix) = gk
                        .and_then(|g| self.count_indexes.lookup_ready(g, &c))
                        .or_else(|| {
                            full_gk
                                .filter(|fg| Some(*fg) != gk)
                                .and_then(|fg| self.count_indexes.lookup_ready(fg, &c))
                        })
                {
                    FValue::number(ix.count(&c) as f64)
                } else if (c.num.is_none() || !c.indexable())
                    && let Some(gk) = gk
                    && let Some(streamed) = self.try_stream_single_col_countif(si2, gk, &c)
                {
                    streamed
                } else {
                    let (_, _, data) =
                        self.cached_grid_coords(si2, rr.r1(), rr.c1(), rr.r2(), rr.c2());
                    // P0-4: 缓存键必须与实际加载的 `data` 行区间 (`full_gk`) 严格一致，严禁写入缩小的 `gk`。
                    let idx_key = full_gk.unwrap_or(key.range);
                    let index = self
                        .requested
                        .is_none()
                        .then(|| self.count_indexes.get(idx_key, &data, &c))
                        .flatten();
                    let n = index.map_or_else(
                        || data.iter().filter(|v| c.matches(v)).count(),
                        |index| index.count(&c),
                    );
                    FValue::number(n as f64)
                }
            }
            _ => {
                // SUMIF: route through persistent SharedCondColumn + OrderedCriteria / sorted_nums / typed_dict first!
                if let Some(fast_sumif) =
                    self.try_eval_sumif_cond_col(range_tuple, sum_spec, &cond_crit)
                {
                    if let Some(start) = t0 {
                        prof_record(&format!("{name}#agg"), start.elapsed().as_secs_f64());
                    }
                    if self.requested.is_none() {
                        self.agg_cache.insert(key, fast_sumif.clone());
                    }
                    return fast_sumif;
                }
                let gk = self.grid_key_coords(si2, rr.r1(), rr.c1(), rr.r2(), rr.c2());
                // Fast zero-materialization path for text criteria on pure-numeric columns:
                if self.requested.is_none()
                    && c.num.is_none()
                    && c.indexable()
                    && let Some(gk_val) = gk
                {
                    if self.count_indexes.lookup_ready(gk_val, &c).is_none() {
                        let _ = self.try_stream_single_col_countif(si2, gk_val, &c);
                    }
                    if let Some(ix) = self.count_indexes.lookup_ready(gk_val, &c)
                        && ix.count(&c) == 0
                    {
                        if let Some(start) = t0 {
                            prof_record(&format!("{name}#agg"), start.elapsed().as_secs_f64());
                        }
                        self.agg_cache.insert(key, FValue::number(0.0));
                        return FValue::number(0.0);
                    }
                }
                let (_, cols, data) =
                    self.cached_grid_coords(si2, rr.r1(), rr.c1(), rr.r2(), rr.c2());
                let amounts = sum_spec.map(|(sidx, sr1, sc1, sr2, sc2)| {
                    self.cached_grid_coords(sidx, sr1, sc1, sr2, sc2)
                });
                let mut t = 0.0;
                let mut add = |i: usize| {
                    let amount = match &amounts {
                        Some((amount_rows, amount_cols, values)) => {
                            let (row, col) = (i / cols, i % cols);
                            if row >= *amount_rows || col >= *amount_cols {
                                return Ok(());
                            }
                            &values[row * amount_cols + col]
                        }
                        None => &data[i],
                    };
                    match amount {
                        FValue::Number(n) => t += n,
                        FValue::Error(e) => return Err(*e),
                        _ => {}
                    }
                    Ok(())
                };
                let idx_key = gk.unwrap_or(key.range);
                let index = self
                    .requested
                    .is_none()
                    .then(|| self.count_indexes.get(idx_key, &data, &c))
                    .flatten();
                let sum = if let Some(mut rows) = index.and_then(|ix| ix.rows(&c)) {
                    rows.try_for_each(&mut add)
                } else {
                    (0..data.len()).filter(|&i| c.matches(&data[i])).try_for_each(add)
                };
                sum.map(|()| FValue::number(t)).unwrap_or_else(FValue::Error)
            }
        };
        if let Some(start) = t0 {
            prof_record(&format!("{name}#agg"), start.elapsed().as_secs_f64());
        }
        if self.requested.is_none() {
            self.agg_cache.insert(key, out.clone());
        }
        out
    }

    fn eval_func_generic(&mut self, name: &FuncName, nodes: &[Node], si: usize) -> FValue {
        let id = name.id();
        // 名字被 LET 绑定成函数时优先当函数调用
        let bound = if self.env_stack.is_empty() {
            None
        } else {
            self.env_stack
                .iter()
                .rev()
                .find_map(|m| m.get(name.as_str()).cloned())
        };
        if let Some(FValue::Lambda(lam)) = bound {
            return self.call_lambda_nodes(&lam, nodes, si);
        }
        if bound.is_none()
            && matches!(
                id,
                FuncId::SumIfs
                    | FuncId::CountIfs
                    | FuncId::AverageIf
                    | FuncId::AverageIfs
                    | FuncId::MinIfs
                    | FuncId::MaxIfs
            )
        {
            let t0 = profile_enabled().then(std::time::Instant::now);
            if let Some(fast) = self.try_eval_criteria_lazy(id, name.as_str(), nodes, si) {
                if let Some(start) = t0 {
                    prof_record(name.as_str(), start.elapsed().as_secs_f64());
                }
                return fast;
            }
            if id != FuncId::AverageIf {
                return self.call_generic_id(id, name.as_str(), nodes, si);
            }
        }
        if bound.is_none()
            && (matches!(
                id,
                FuncId::Rank
                    | FuncId::RankEq
                    | FuncId::Large
                    | FuncId::Small
                    | FuncId::Percentile
                    | FuncId::PercentileInc
                    | FuncId::Quartile
                    | FuncId::QuartileInc
                    | FuncId::Median
                    | FuncId::Aggregate
            ) || matches!(
                name.as_str(),
                "RANK.AVG"
                    | "PERCENTILE.EXC"
                    | "QUARTILE.EXC"
                    | "PERCENTRANK"
                    | "PERCENTRANK.INC"
                    | "PERCENTRANK.EXC"
                    | "FREQUENCY"
            ))
        {
            if let Some(fast) = self.try_eval_sorted_stat(id, name.as_str(), nodes, si) {
                return fast;
            }
        }
        if bound.is_none()
            && matches!(id, FuncId::Subtotal | FuncId::Aggregate)
            && let Some(fast) = self.try_stream_subtotal_or_aggregate(id, nodes, si)
        {
            return fast;
        }
        if bound.is_none()
            && nodes.len() == 3
            && matches!(
                name.as_str(),
                "DSUM"
                    | "DAVERAGE"
                    | "DCOUNT"
                    | "DCOUNTA"
                    | "DGET"
                    | "DMAX"
                    | "DMIN"
                    | "DPRODUCT"
                    | "DSTDEV"
                    | "DSTDEVP"
                    | "DVAR"
                    | "DVARP"
            )
            && let Some(db_res) = self.try_eval_db_with_formula_criteria(name.as_str(), nodes, si)
        {
            return db_res;
        }
        let mut args = self.function_args_named(id, name.as_str(), nodes, si);
        if self.requested.is_some() { return FValue::Error(ErrKind::Ref); }
        // The first evaluation has no spill_shapes entry. Check the resolved
        // dimensions before allocating the array, even when nested in SUM.
        if self.deadline.is_some() && name.as_str() == "SEQUENCE"
            && array::sequence_shape(&args).is_ok_and(|(_, _, n)| n > INTERACTIVE_SPILL_CELLS)
        {
            self.aborted = true;
            return FValue::Error(ErrKind::Ref);
        }
        if matches!(name.as_str(), "TEXTBEFORE" | "TEXTAFTER") {
            // A trailing comma omits the fallback. A supplied empty cell is a
            // real argument, both here and in the occurrence position.
            if matches!(nodes.get(5), Some(Node::Empty)) { args.truncate(5); }
            if !matches!(nodes.get(2), None | Some(Node::Empty))
                && let Some(arg @ Arg::Val(FValue::Empty)) = args.get_mut(2)
            {
                *arg = Arg::Val(FValue::Number(0.0));
            }
        }
        let t0 = profile_enabled().then(std::time::Instant::now);
        let should_lift = if matches!(id, FuncId::N | FuncId::T) {
            // Excel: N(A1:A3) / T(A1:A2) 对区域引用返回标量，仅对内存数组常量 `{1;2;3}` 提升（`TDF-27`）
            args.iter()
                .any(|a| matches!(a, Arg::Val(FValue::Array(arr)) if arr.rows > 1 || arr.cols > 1))
        } else {
            (supports_scalar_array_lift(id) || supports_extra_scalar_array_lift(name.as_str()))
                && args.iter().any(|a| {
                    let (r, c) = functions::range_dims(a);
                    r > 1 || c > 1
                })
        };
        let out = if id.is_nondeterministic_volatile() {
            let cell = (self.cur_sheet, self.cur.0, self.cur.1);
            let count = self.volatile_counts.entry(cell).or_default();
            let seq = *count;
            *count += 1;
            let key = VolatileKey {
                cell,
                seq,
                func: id,
                args: args.iter().map(VolatileArgKey::from_arg).collect(),
            };
            if let Some(value) = self.volatile_values.get(&key) {
                value.clone()
            } else {
                let value = functions::call_id_in(self.ctx, id, name.as_str(), &args);
                self.volatile_values.insert(key, value.clone());
                value
            }
        } else if should_lift {
            let mut shape = (1usize, 1usize);
            let mut valid = true;
            for a in &args {
                let d = functions::range_dims(a);
                if let Some(next) = broadcast_dims(shape, d) {
                    shape = next;
                } else {
                    valid = false;
                    break;
                }
            }
            let (rows, cols) = shape;
            if !valid || rows == 0 || cols == 0 || rows.saturating_mul(cols) > 1_000_000 {
                FValue::Error(ErrKind::Value)
            } else {
                let dims: Vec<(usize, usize)> = args.iter().map(functions::range_dims).collect();
                let mut cell_args: Vec<Arg> = Vec::with_capacity(args.len());
                let mut out_data = Vec::with_capacity(rows * cols);
                for i in 0..rows {
                    for j in 0..cols {
                        cell_args.clear();
                        for (a, &(ar, ac)) in args.iter().zip(&dims) {
                            let v = broadcast_get(a.slice(), ar, ac, i, j);
                            cell_args.push(Arg::Val(v));
                        }
                        let res = functions::call_id_in(
                            self.ctx,
                            id,
                            name.as_str(),
                            &cell_args,
                        );
                        out_data.push(match res {
                            FValue::Array(sub) if sub.rows > 1 || sub.cols > 1 => {
                                FValue::Error(ErrKind::Calc)
                            }
                            FValue::Array(sub) => sub.data.first().cloned().unwrap_or(FValue::Empty),
                            other => other,
                        });
                    }
                }
                FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, out_data)))
            }
        } else if name.eq_ignore_ascii_case("TABLE") {
            // 动态模拟运算表 `{=TABLE(row_in, col_in)}` 由 `eval_data_tables_in_workbook` 统一求值；
            // 普通求值阶段保留当前缓存值，避免闪现 `#NAME?`。
            self.wb
                .sheets
                .get(self.cur_sheet)
                .map(|sh| to_fvalue(&sh.value(self.cur.0, self.cur.1)))
                .unwrap_or(FValue::Empty)
        } else {
            functions::call_by_id_in(self.ctx, id, name.as_str(), &args, &mut || {
                if bound.is_some() {
                    FValue::Error(ErrKind::Value)
                } else {
                    let omitted: Vec<bool> =
                        nodes.iter().map(|n| matches!(n, Node::Empty)).collect();
                    self.call_named_lambda_omitted(name.as_str(), si, false, &args, &omitted)
                }
            })
        };
        if let Some(start) = t0 { prof_record(name.as_str(), start.elapsed().as_secs_f64()); }
        out
    }

    fn eval_index_fast(&mut self, rr: &ResolvedRange<'_>, nodes: &[Node], si: usize, reference: Option<&mut ReturnedRef>) -> FValue {
        let r1 = rr.r1();
        let c1 = rr.c1();
        let r2 = rr.r2();
        let c2 = rr.c2();
        if r1 < 0 || c1 < 0 || r2 < r1 || c2 < c1 {
            return FValue::Error(ErrKind::Ref);
        }
        let raw_rows = (r2 - r1 + 1) as usize;
        let raw_cols = (c2 - c1 + 1) as usize;
        let book = rr.book.as_deref();
        let sheet = rr.sheet.as_deref();
        let has_col = nodes.len() > 2;
        let row_val = self.eval_node(&nodes[1], si);
        let col_val = if has_col {
            Some(self.eval_node(&nodes[2], si))
        } else {
            None
        };

        let read_single = |this: &mut Self, tr: i64, tc: i64| -> FValue {
            if book.is_some() {
                this.link_cell_at(book, sheet, tr, tc)
            } else {
                match this.sheet_index(sheet, si) {
                    Ok(idx) => this.cell_value(idx, tr as u32, tc as u32).scalar(),
                    Err(e) => FValue::Error(e),
                }
            }
        };

        let row_arr = match &row_val {
            FValue::Array(a) if a.rows > 1 || a.cols > 1 => Some(a.clone()),
            _ => None,
        };
        let col_arr = match &col_val {
            Some(FValue::Array(a)) if a.rows > 1 || a.cols > 1 => Some(a.clone()),
            _ => None,
        };
        if row_arr.is_some() || col_arr.is_some() {
            let rd = row_arr.as_ref().map_or((1, 1), |a| (a.rows, a.cols));
            let cd = col_arr.as_ref().map_or((1, 1), |a| (a.rows, a.cols));
            let Some((out_r, out_c)) = broadcast_dims(rd, cd) else {
                return FValue::Error(ErrKind::Value);
            };
            if out_r.saturating_mul(out_c) > 1_000_000 {
                return FValue::Error(ErrKind::Value);
            }
            let r_scalar = row_val.scalar();
            let c_scalar = col_val.as_ref().map(FValue::scalar);
            let mut out = Vec::with_capacity(out_r * out_c);
            for i in 0..out_r {
                for j in 0..out_c {
                    let rv = match &row_arr {
                        Some(a) => broadcast_get(&a.data, a.rows, a.cols, i, j),
                        None => r_scalar.clone(),
                    };
                    let cv_opt = match (&col_arr, &c_scalar) {
                        (Some(a), _) => Some(broadcast_get(&a.data, a.rows, a.cols, i, j)),
                        (None, Some(s)) => Some(s.clone()),
                        (None, None) => None,
                    };
                    let row_raw = match rv.to_number() {
                        Ok(v) if v >= 0.0 && v.is_finite() => v,
                        Ok(_) => {
                            out.push(FValue::Error(ErrKind::Value));
                            continue;
                        }
                        Err(e) => {
                            out.push(FValue::Error(e));
                            continue;
                        }
                    };
                    let row = row_raw.trunc() as usize;
                    let col = if let Some(cv) = cv_opt {
                        match cv.to_number() {
                            Ok(v) if v >= 0.0 && v.is_finite() => v.trunc() as usize,
                            Ok(_) => {
                                out.push(FValue::Error(ErrKind::Value));
                                continue;
                            }
                            Err(e) => {
                                out.push(FValue::Error(e));
                                continue;
                            }
                        }
                    } else {
                        0
                    };
                    if !has_col && raw_rows > 1 && raw_cols > 1 {
                        out.push(FValue::Error(ErrKind::Ref));
                        continue;
                    }
                    if !has_col && raw_rows == 1 && raw_cols > 1 {
                        if row == 0 {
                            out.push(read_single(self, r1, c1));
                        } else if row > raw_cols {
                            out.push(FValue::Error(ErrKind::Ref));
                        } else {
                            out.push(read_single(self, r1, c1 + (row - 1) as i64));
                        }
                        continue;
                    }
                    if row == 0 {
                        let target_c = if has_col {
                            if col == 0 {
                                0
                            } else if col > raw_cols {
                                out.push(FValue::Error(ErrKind::Ref));
                                continue;
                            } else {
                                col - 1
                            }
                        } else {
                            0
                        };
                        out.push(read_single(self, r1, c1 + target_c as i64));
                        continue;
                    }
                    if has_col && col == 0 {
                        if row > raw_rows {
                            out.push(FValue::Error(ErrKind::Ref));
                        } else {
                            out.push(read_single(self, r1 + (row - 1) as i64, c1));
                        }
                        continue;
                    }
                    let target_c = if has_col { col - 1 } else { 0 };
                    if row > raw_rows || target_c >= raw_cols {
                        out.push(FValue::Error(ErrKind::Ref));
                    } else {
                        out.push(read_single(
                            self,
                            r1 + (row - 1) as i64,
                            c1 + target_c as i64,
                        ));
                    }
                }
            }
            return FValue::Array(std::sync::Arc::new(value::Array::new(out_r, out_c, out)));
        }

        let row_raw = match row_val.scalar().to_number() {
            Ok(v) => v,
            Err(e) => return FValue::Error(e),
        };
        if row_raw < 0.0 || !row_raw.is_finite() {
            return FValue::Error(ErrKind::Value);
        }
        let row = row_raw.trunc() as usize;
        let col = if let Some(cv) = col_val {
            match cv.scalar().to_number() {
                Ok(v) if v >= 0.0 && v.is_finite() => v.trunc() as usize,
                Ok(_) => return FValue::Error(ErrKind::Value),
                Err(e) => return FValue::Error(e),
            }
        } else {
            0
        };
        if !has_col && raw_rows > 1 && raw_cols > 1 {
            return FValue::Error(ErrKind::Ref);
        }
        let read_slice = |this: &mut Self, sr1: i64, sc1: i64, sr2: i64, sc2: i64| -> FValue {
            let res = if book.is_some() {
                this.link_range_coords(book, sheet, sr1, sc1, sr2, sc2)
            } else {
                match this.sheet_index(sheet, si) {
                    Ok(idx) => this.range_values_coords(idx, sr1, sc1, sr2, sc2),
                    Err(e) => Err(e),
                }
            };
            match res {
                Ok(Arg::Range { values, rows, cols }) => {
                    if rows <= 1 && cols <= 1 {
                        values.first().cloned().unwrap_or(FValue::Empty)
                    } else {
                        FValue::Array(std::sync::Arc::new(value::Array::from_shared(
                            rows, cols, values,
                        )))
                    }
                }
                Ok(Arg::Val(v)) => v,
                Err(e) => FValue::Error(e),
            }
        };

        let horizontal_vector = !has_col && raw_rows == 1 && raw_cols > 1;
        let whole_vector = horizontal_vector && row == 0;
        let (row, col) = if horizontal_vector {
            (1, row)
        } else {
            (row, if has_col { col } else { 1 })
        };
        if row > raw_rows || col > raw_cols { return FValue::Error(ErrKind::Ref); }
        let span = |first, last, index: usize| {
            if index == 0 { (first, last) } else {
                let at = first + (index - 1) as i64;
                (at, at)
            }
        };
        let (sr1, sr2) = span(r1, r2, row);
        let (sc1, sc2) = span(c1, c2, col);
        if let Some(marker) = reference {
            *marker = ReturnedRef::from_rect(if book.is_none() {
                self.sheet_index(sheet, si).ok().map(|idx| (idx, sr1, sc1, sr2, sc2))
            } else { None });
        }
        if sr1 == sr2 && sc1 == sc2 {
            read_single(self, sr1, sc1)
        } else if whole_vector {
            match self.range_values_resolved(rr, si) {
                Ok(Arg::Range { values, rows, cols }) => FValue::Array(std::sync::Arc::new(
                    value::Array::from_shared(rows, cols, values),
                )),
                Ok(Arg::Val(v)) => v,
                Err(e) => FValue::Error(e),
            }
        } else {
            read_slice(self, sr1, sc1, sr2, sc2)
        }
    }

    fn eval_lookup_fast(
        &mut self,
        id: FuncId,
        key_val: FValue,
        lr: ResolvedRange<'_>,
        nodes: &[Node],
        si: usize,
    ) -> FValue {
        let is_ext = lr.is_ext();
        let ext_target = if is_ext {
            let book = lr.book.as_deref().unwrap_or("");
            let Some(li) = crate::xlinks::resolve_book(self.wb, book) else {
                return FValue::Error(ErrKind::Ref);
            };
            if self.wb.links[li].cache.is_empty() && !self.wb.links[li].refreshed {
                return FValue::Error(ErrKind::Ref);
            }
            let Some(slot) = crate::xlinks::sheet_slot(&self.wb.links[li], lr.sheet.as_deref()) else {
                return FValue::Error(ErrKind::Ref);
            };
            Some((li, slot))
        } else {
            None
        };
        let idx = if !is_ext {
            match self.sheet_index(lr.sheet.as_deref(), si) {
                Ok(i) => i,
                Err(e) => return FValue::Error(e),
            }
        } else {
            0
        };
        let (lr1, lc1, lr2, lc2) = (lr.r1(), lr.c1(), lr.r2(), lr.c2());
        if lr1 < 0 || lc1 < 0 || lr2 < lr1 || lc2 < lc1 {
            return FValue::Error(ErrKind::Ref);
        }

        if id == FuncId::VLookup || id == FuncId::HLookup {
            if nodes.len() < 3 || nodes.len() > 4 {
                return FValue::Error(ErrKind::Value);
            }
            let vertical = id == FuncId::VLookup;
            let (col_idx_val, ci_is_ref) = match &nodes[2] {
                Node::Number(n) => (FValue::Number(*n), false),
                node => {
                    let mut ci_ref = ReturnedRef::Value;
                    let v = self.eval_return_node(node, si, Some(&mut ci_ref));
                    (v, ci_ref != ReturnedRef::Value)
                }
            };
            let approx_val = match nodes.get(3) {
                None => FValue::Bool(true),
                Some(Node::Bool(b)) => FValue::Bool(*b),
                Some(Node::Number(n)) => FValue::Number(*n),
                Some(n) => self.eval_node(n, si),
            };
            let (r1, c1) = (lr1, lc1);
            // 先按未裁剪矩形计算列/行上限（修复 VLOOKUP(k, 1:2, 5, FALSE) / HLOOKUP(k, A:B, 5, FALSE) `LR-10`）
            let limit = if vertical {
                (lc2 - c1 + 1) as usize
            } else {
                (lr2 - r1 + 1) as usize
            };
            let (max_r, max_c) = if let Some((li, slot)) = ext_target {
                self.ext_sheet_bounds(li, slot)
            } else {
                self.sheet_bounds(idx)
            };
            let (sr1, sc1, mut sr2, mut sc2) = if vertical {
                let mut eff_sr2 = lr2;
                if (r1 == 0 && eff_sr2 == 1_048_575)
                    || (eff_sr2 - r1 + 1).saturating_mul(lc2 - c1 + 1) > 200_000
                {
                    eff_sr2 = eff_sr2.min(max_r as i64).max(r1);
                }
                (r1, c1, eff_sr2, c1)
            } else {
                let mut eff_sc2 = lc2;
                if (c1 == 0 && eff_sc2 == 16_383)
                    || (lr2 - r1 + 1).saturating_mul(eff_sc2 - c1 + 1) > 200_000
                {
                    eff_sc2 = eff_sc2.min(max_c as i64).max(c1);
                }
                (r1, c1, r1, eff_sc2)
            };
            if vertical && ext_target.is_none() && (sr2 - sr1) >= 256 && c1 >= 0 {
                let cm = self.col_max_row(idx, c1 as u32);
                sr2 = aligned_col_end_row(sr1, cm, sr2);
            }
            if !vertical && ext_target.is_none() && (sc2 - sc1) >= 256 && r1 >= 0 {
                sc2 = sc2.min(max_c as i64).max(sc1);
            }

            let mut exact_hash: Option<std::sync::Arc<lookup_cache::LookupMap>> = None;
            let mut search_grid: Option<(usize, usize, std::sync::Arc<Vec<FValue>>)> = None;

            let mut run_one = |this: &mut Self, k: &FValue, ci_v: &FValue, ap_v: &FValue| -> FValue {
                if let Err(e) = functions::check_legacy_key(k) { return FValue::Error(e); }
                if let FValue::Error(e) = k {
                    return FValue::Error(*e);
                }
                if let FValue::Error(e) = ci_v {
                    return FValue::Error(*e);
                }
                let col_idx_res: Result<f64, ErrKind> = match ci_v.to_number() {
                    Ok(v) => Ok(v),
                    Err(_) if ci_is_ref => Err(ErrKind::Ref),
                    Err(e) => return FValue::Error(e),
                };
                let approx = match ap_v.to_bool() {
                    Ok(b) => b,
                    Err(e) => return FValue::Error(e),
                };
                let eff_key = if matches!(k, FValue::Empty) {
                    Cow::Owned(FValue::number(0.0))
                } else {
                    Cow::Borrowed(k)
                };
                let has_wildcard =
                    matches!(eff_key.as_ref(), FValue::Text(t) if functions::is_wildcard(t));
                let best = if approx {
                    if vertical
                        && ext_target.is_none()
                        && sc1 == sc2
                        && let Some(hit) = this.approximate_match_vertical_fast(
                            idx,
                            sr1,
                            sc1,
                            sr2,
                            eff_key.as_ref(),
                            true,
                        )
                    {
                        hit
                    } else {
                        let (s_rows, s_cols, data) = if let Some(ref g) = search_grid {
                            g.clone()
                        } else {
                            let built = if ext_target.is_some() {
                                match this.link_range_coords(
                                    lr.book.as_deref(),
                                    lr.sheet.as_deref(),
                                    sr1,
                                    sc1,
                                    sr2,
                                    sc2,
                                ) {
                                    Ok(Arg::Range { values, rows, cols }) => (rows, cols, values),
                                    _ => return FValue::Error(ErrKind::Ref),
                                }
                            } else {
                                this.cached_grid_coords(idx, sr1, sc1, sr2, sc2)
                            };
                            search_grid = Some(built.clone());
                            built
                        };
                        let n = if vertical { s_rows } else { s_cols };
                        if n == 0 {
                            return FValue::Error(ErrKind::Na);
                        }
                        if ext_target.is_some() {
                            functions::approximate_match(&data, n, 1, eff_key.as_ref(), true)
                        } else {
                            this.approximate_match(
                                (idx, sr1, sc1, sr2, sc2),
                                &data,
                                n,
                                1,
                                eff_key.as_ref(),
                                true,
                            )
                        }
                    }
                } else if has_wildcard {
                    let FValue::Text(pat) = eff_key.as_ref() else {
                        unreachable!()
                    };
                    if let Some(lit) = functions::unescape_wildcard_if_literal(pat) {
                        if exact_hash.is_none() {
                            let built = if let Some((li, slot)) = ext_target {
                                this.ext_lookup_hash_coords(li, slot, sr1, sc1, sr2, sc2, vertical)
                            } else {
                                this.lookup_hash_coords(idx, sr1, sc1, sr2, sc2, vertical)
                            };
                            exact_hash = Some(built);
                        }
                        exact_hash.as_ref().unwrap().get_first_text_str(&lit)
                    } else {
                        match this.find_wildcard_fast(
                            idx,
                            sr1,
                            sc1,
                            sr2,
                            sc2,
                            vertical,
                            ext_target,
                            &lr,
                            &mut exact_hash,
                            &mut search_grid,
                            pat,
                            false,
                        ) {
                            Ok(hit) => hit,
                            Err(e) => return FValue::Error(e),
                        }
                    }
                } else {
                    if vertical
                        && ext_target.is_none()
                        && sc1 == sc2
                        && exact_hash.is_none()
                        && let Some(hit) = this.try_expanding_exact_lookup(
                            idx,
                            sr1,
                            sc1,
                            sr2,
                            eff_key.as_ref(),
                            true,
                            false,
                        )
                    {
                        hit
                    } else {
                        if exact_hash.is_none() {
                            let built = if let Some((li, slot)) = ext_target {
                                this.ext_lookup_hash_coords(li, slot, sr1, sc1, sr2, sc2, vertical)
                            } else {
                                this.lookup_hash_coords(idx, sr1, sc1, sr2, sc2, vertical)
                            };
                            exact_hash = Some(built);
                        }
                        exact_hash.as_ref().unwrap().get_first_legacy(eff_key.as_ref())
                    }
                };
                match best {
                    Some(i) => {
                        let col_idx_f = match col_idx_res {
                            Ok(v) => v,
                            Err(e) => return FValue::Error(e),
                        };
                        if !col_idx_f.is_finite() || col_idx_f.trunc() < 1.0 {
                            return FValue::Error(ErrKind::Value);
                        }
                        let col_idx = col_idx_f.trunc() as usize;
                        if col_idx > limit {
                            return FValue::Error(ErrKind::Ref);
                        }
                        let (tr, tc) = if vertical {
                            (r1 + i as i64, c1 + col_idx as i64 - 1)
                        } else {
                            (r1 + col_idx as i64 - 1, c1 + i as i64)
                        };
                        if let Some((li, slot)) = ext_target {
                            match this.wb.links[li].cache.get(&(slot, tr as u32, tc as u32)) {
                                Some(v) => to_fvalue(v),
                                None => FValue::Empty,
                            }
                        } else {
                            this.cell_value(idx, tr as u32, tc as u32).scalar()
                        }
                    }
                    None => FValue::Error(ErrKind::Na),
                }
            };

            let key_arr = match &key_val {
                FValue::Array(a) if a.rows > 1 || a.cols > 1 => Some(a.clone()),
                _ => None,
            };
            let ci_arr = match &col_idx_val {
                FValue::Array(a) if a.rows > 1 || a.cols > 1 => Some(a.clone()),
                _ => None,
            };
            let ap_arr = match &approx_val {
                FValue::Array(a) if a.rows > 1 || a.cols > 1 => Some(a.clone()),
                _ => None,
            };
            if key_arr.is_none() && ci_arr.is_none() && ap_arr.is_none() {
                return run_one(self, &key_val.scalar(), &col_idx_val.scalar(), &approx_val.scalar());
            }
            let kd = key_arr.as_ref().map_or((1, 1), |a| (a.rows, a.cols));
            let cd = ci_arr.as_ref().map_or((1, 1), |a| (a.rows, a.cols));
            let ad = ap_arr.as_ref().map_or((1, 1), |a| (a.rows, a.cols));
            let Some(s1) = broadcast_dims(kd, cd) else {
                return FValue::Error(ErrKind::Value);
            };
            let Some((out_r, out_c)) = broadcast_dims(s1, ad) else {
                return FValue::Error(ErrKind::Value);
            };
            if out_r.saturating_mul(out_c) > 1_000_000 {
                return FValue::Error(ErrKind::Value);
            }
            let ks = key_val.scalar();
            let cs = col_idx_val.scalar();
            let aps = approx_val.scalar();
            let mut out = Vec::with_capacity(out_r * out_c);
            for r in 0..out_r {
                for c in 0..out_c {
                    let kv = match &key_arr {
                        Some(a) => broadcast_get(&a.data, a.rows, a.cols, r, c),
                        None => ks.clone(),
                    };
                    let civ = match &ci_arr {
                        Some(a) => broadcast_get(&a.data, a.rows, a.cols, r, c),
                        None => cs.clone(),
                    };
                    let apv = match &ap_arr {
                        Some(a) => broadcast_get(&a.data, a.rows, a.cols, r, c),
                        None => aps.clone(),
                    };
                    out.push(run_one(self, &kv, &civ, &apv));
                }
            }
            return FValue::Array(std::sync::Arc::new(value::Array::new(out_r, out_c, out)));
        }

        // FuncId::Match
        if nodes.len() > 3 {
            return FValue::Error(ErrKind::Value);
        }
        let mode_val = match nodes.get(2) {
            Some(n) => self.eval_node(n, si),
            None => FValue::number(1.0),
        };
        let raw_rows = (lr2 - lr1 + 1).max(0) as usize;
        let raw_cols = (lc2 - lc1 + 1).max(0) as usize;
        if raw_rows == 0 || raw_cols == 0 {
            return FValue::Error(ErrKind::Ref);
        }
        let is_2d = raw_rows > 1 && raw_cols > 1;
        let vertical = !(raw_rows == 1 && raw_cols > 1);
        let mut eff_lr2 = lr2;
        let mut eff_lc2 = lc2;
        if !is_2d && ext_target.is_none() {
            let (max_r, max_c) = self.sheet_bounds(idx);
            if vertical {
                if (lr1 == 0 && eff_lr2 == 1_048_575)
                    || (eff_lr2 - lr1 + 1).saturating_mul(lc2 - lc1 + 1) > 200_000
                {
                    eff_lr2 = eff_lr2.min(max_r as i64).max(lr1);
                }
                if lc1 == lc2 && lc1 >= 0 && (eff_lr2 - lr1) >= 256 {
                    let cm = self.col_max_row(idx, lc1 as u32);
                    eff_lr2 = aligned_col_end_row(lr1, cm, eff_lr2);
                }
            } else if lc1 == 0 && eff_lc2 == 16_383 {
                eff_lc2 = eff_lc2.min(max_c as i64).max(lc1);
            }
        }

        let mut exact_hash: Option<std::sync::Arc<lookup_cache::LookupMap>> = None;
        let mut search_grid: Option<(usize, usize, std::sync::Arc<Vec<FValue>>)> = None;

        let mut run_match = |this: &mut Self, k: &FValue, mv: &FValue| -> FValue {
            if let Err(e) = functions::check_legacy_key(k) { return FValue::Error(e); }
            if let FValue::Error(e) = k {
                return FValue::Error(*e);
            }
            let mode = match mv.to_number() {
                Ok(v) if v.is_finite() => v,
                Ok(_) => return FValue::Error(ErrKind::Value),
                Err(e) => return FValue::Error(e),
            };
            if is_2d {
                return FValue::Error(ErrKind::Na);
            }
            let eff_key = if matches!(k, FValue::Empty) {
                Cow::Owned(FValue::number(0.0))
            } else {
                Cow::Borrowed(k)
            };
            let has_wildcard =
                matches!(eff_key.as_ref(), FValue::Text(t) if functions::is_wildcard(t));
            if mode == 0.0 && !has_wildcard {
                if vertical
                    && ext_target.is_none()
                    && lc1 == eff_lc2
                    && exact_hash.is_none()
                    && let Some(hit) = this.try_expanding_exact_lookup(
                        idx,
                        lr1,
                        lc1,
                        eff_lr2,
                        eff_key.as_ref(),
                        true,
                        false,
                    )
                {
                    return hit
                        .map(|i| FValue::number((i + 1) as f64))
                        .unwrap_or(FValue::Error(ErrKind::Na));
                }
                if exact_hash.is_none() {
                    let built = if let Some((li, slot)) = ext_target {
                        this.ext_lookup_hash_coords(li, slot, lr1, lc1, lr2, lc2, vertical)
                    } else {
                        if this.grid_key_coords(idx, lr1, lc1, eff_lr2, eff_lc2).is_none() {
                            return FValue::Error(ErrKind::Ref);
                        }
                        this.lookup_hash_coords(idx, lr1, lc1, eff_lr2, eff_lc2, vertical)
                    };
                    exact_hash = Some(built);
                }
                return exact_hash
                    .as_ref()
                    .unwrap()
                    .get_first_legacy(eff_key.as_ref())
                    .map(|i| FValue::number((i + 1) as f64))
                    .unwrap_or(FValue::Error(ErrKind::Na));
            }
            if mode == 0.0 && has_wildcard {
                let FValue::Text(pat) = eff_key.as_ref() else {
                    unreachable!()
                };
                if let Some(lit) = functions::unescape_wildcard_if_literal(pat) {
                    if exact_hash.is_none() {
                        let built = if let Some((li, slot)) = ext_target {
                            this.ext_lookup_hash_coords(li, slot, lr1, lc1, lr2, lc2, vertical)
                        } else {
                            if this.grid_key_coords(idx, lr1, lc1, eff_lr2, eff_lc2).is_none() {
                                return FValue::Error(ErrKind::Ref);
                            }
                            this.lookup_hash_coords(idx, lr1, lc1, eff_lr2, eff_lc2, vertical)
                        };
                        exact_hash = Some(built);
                    }
                    return exact_hash
                        .as_ref()
                        .unwrap()
                        .get_first_text_str(&lit)
                        .map(|i| FValue::number((i + 1) as f64))
                        .unwrap_or(FValue::Error(ErrKind::Na));
                }
                let hit = match this.find_wildcard_fast(
                    idx,
                    lr1,
                    lc1,
                    eff_lr2,
                    eff_lc2,
                    vertical,
                    ext_target,
                    &lr,
                    &mut exact_hash,
                    &mut search_grid,
                    pat,
                    false,
                ) {
                    Ok(h) => h,
                    Err(e) => return FValue::Error(e),
                };
                return hit
                    .map(|i| FValue::number((i + 1) as f64))
                    .unwrap_or(FValue::Error(ErrKind::Na));
            }
            if vertical
                && ext_target.is_none()
                && lc1 == eff_lc2
                && let Some(hit) = this.approximate_match_vertical_fast(
                    idx,
                    lr1,
                    lc1,
                    eff_lr2,
                    eff_key.as_ref(),
                    mode > 0.0,
                )
            {
                return hit
                    .map(|i| FValue::number((i + 1) as f64))
                    .unwrap_or(FValue::Error(ErrKind::Na));
            }
            let (rows, cols, data) = if let Some(ref g) = search_grid {
                g.clone()
            } else {
                let built = if ext_target.is_some() {
                    match this.link_range_coords(
                        lr.book.as_deref(),
                        lr.sheet.as_deref(),
                        lr1,
                        lc1,
                        lr2,
                        lc2,
                    ) {
                        Ok(Arg::Range { values, rows, cols }) => (rows, cols, values),
                        _ => return FValue::Error(ErrKind::Ref),
                    }
                } else {
                    this.cached_grid_coords(idx, lr1, lc1, eff_lr2, eff_lc2)
                };
                search_grid = Some(built.clone());
                built
            };
            if rows == 0 || cols == 0 {
                return FValue::Error(ErrKind::Na);
            }
            let n = if vertical { rows } else { cols };
            let stride = if vertical { cols } else { 1 };
            let hit = if ext_target.is_none() {
                this.approximate_match(
                    (idx, lr1, lc1, eff_lr2, eff_lc2),
                    &data,
                    n,
                    stride,
                    eff_key.as_ref(),
                    mode > 0.0,
                )
            } else {
                functions::approximate_match(&data, n, stride, eff_key.as_ref(), mode > 0.0)
            };
            hit.map(|i| FValue::number((i + 1) as f64))
                .unwrap_or(FValue::Error(ErrKind::Na))
        };

        let key_arr = match &key_val {
            FValue::Array(a) if a.rows > 1 || a.cols > 1 => Some(a.clone()),
            _ => None,
        };
        let mode_arr = match &mode_val {
            FValue::Array(a) if a.rows > 1 || a.cols > 1 => Some(a.clone()),
            _ => None,
        };
        if key_arr.is_none() && mode_arr.is_none() {
            return run_match(self, &key_val.scalar(), &mode_val.scalar());
        }
        let kd = key_arr.as_ref().map_or((1, 1), |a| (a.rows, a.cols));
        let md = mode_arr.as_ref().map_or((1, 1), |a| (a.rows, a.cols));
        let Some((out_r, out_c)) = broadcast_dims(kd, md) else {
            return FValue::Error(ErrKind::Value);
        };
        if out_r.saturating_mul(out_c) > 1_000_000 {
            return FValue::Error(ErrKind::Value);
        }
        let ks = key_val.scalar();
        let ms = mode_val.scalar();
        let mut out = Vec::with_capacity(out_r * out_c);
        for r in 0..out_r {
            for c in 0..out_c {
                let kv = match &key_arr {
                    Some(a) => broadcast_get(&a.data, a.rows, a.cols, r, c),
                    None => ks.clone(),
                };
                let mv = match &mode_arr {
                    Some(a) => broadcast_get(&a.data, a.rows, a.cols, r, c),
                    None => ms.clone(),
                };
                out.push(run_match(self, &kv, &mv));
            }
        }
        FValue::Array(std::sync::Arc::new(value::Array::new(out_r, out_c, out)))
    }

    fn parse_xlookup_modes(
        &mut self,
        match_node: Option<&Node>,
        search_node: Option<&Node>,
        si: usize,
    ) -> Result<(i64, i64), ErrKind> {
        let match_mode = match match_node {
            Some(n) if !matches!(n, Node::Empty) => self.eval_node(n, si).to_number()?.trunc() as i64,
            _ => 0,
        };
        let search_mode = match search_node {
            Some(n) if !matches!(n, Node::Empty) => self.eval_node(n, si).to_number()?.trunc() as i64,
            _ => 1,
        };
        if !matches!(match_mode, -1..=2)
            || !matches!(search_mode, -2 | -1 | 1 | 2)
            || (match_mode == 2 && search_mode.abs() == 2)
        {
            return Err(ErrKind::Value);
        }
        Ok((match_mode, search_mode))
    }

    /// Evaluate a lookup input exactly once. Resolving a computed expression
    /// speculatively and then evaluating it as a value would reroll RAND in IF.
    fn lookup_input<'n>(&mut self, node: &'n Node, si: usize) -> Result<LookupInput<'n>, ErrKind> {
        if let Some(range) = self.resolve_range_node(node, si) {
            return Ok(LookupInput::Reference(range));
        }
        let rect = match node {
            Node::Spill(_) | Node::DynRange(..) | Node::Intersect(..) => self.resolve_node_rect(node, si)?,
            Node::Func(f, _) if matches!(f.id(), FuncId::Offset | FuncId::Indirect)
                && !self.env_stack.iter().any(|env| env.contains_key(f.as_str())) => {
                self.resolve_node_rect(node, si)?
            }
            _ => {
                let mut origin = ReturnedRef::Value;
                let value = self.eval_return_node(node, si, Some(&mut origin));
                let Some(rect) = origin.rect() else {
                    return Ok(LookupInput::Value(Arg::Val(value)));
                };
                rect
            }
        };
        let (idx, r1, c1, r2, c2) = rect;
        if let Some(dw) = self.deps_watch {
            dw.record_dynamic_watch((self.cur_sheet, self.cur.0, self.cur.1), idx, r1, c1, r2, c2);
        }
        Ok(LookupInput::Reference(ResolvedRange {
            book: None, sheet: self.wb.sheets.get(idx).map(|s| Cow::Owned(s.name.clone())), sheet2: None,
            a_row: r1, a_col: c1, b_row: r2, b_col: c2,
            a_row_abs: true, a_col_abs: true, b_row_abs: true, b_col_abs: true,
        }))
    }

    fn prepare_xlookup_source<'n>(
        &mut self,
        node: &'n Node,
        si: usize,
        has_empty_key: bool,
        match_mode: i64,
        search_mode: i64,
        bool_mul_key: Option<bool>,
    ) -> Result<XLookupSource<'n>, ErrKind> {
        if is_3d_ref_node(node) {
            return Err(ErrKind::Value);
        }
        if matches!(match_mode, 0 | 2)
            && (search_mode == 1 || search_mode == -1)
            && matches!(node, Node::Binary(BinOp::Concat, ..) | Node::Func(..))
            && let Some((terms, orig_len, eff_len)) = self.try_extract_concat_lookup_terms(node, si)
        {
            if self.requested.is_some() {
                return Err(ErrKind::Ref);
            }
            let hash = self.build_expr_concat_lookup_index(&terms, eff_len);
            if self.requested.is_some() {
                return Err(ErrKind::Ref);
            }
            return Ok(XLookupSource::ExprConcat(XLookupExprConcatSource {
                orig_len,
                eff_len,
                hash,
            }));
        }
        if self.requested.is_some() {
            return Err(ErrKind::Ref);
        }
        if match_mode == 0
            && (search_mode == 1 || search_mode == -1)
            && let Some(want_numeric_01) = bool_mul_key
            && let Some(bm) = self.try_extract_bool_mul_preds(node, si)
        {
            if self.requested.is_some() {
                return Err(ErrKind::Ref);
            }
            if bm.is_numeric_01 == want_numeric_01 {
                return Ok(XLookupSource::BoolMul(bm));
            }
        }
        if self.requested.is_some() {
            return Err(ErrKind::Ref);
        }
        let input = self.lookup_input(node, si)?;
        if let LookupInput::Reference(lr) = input {
            let is_ext = lr.is_ext();
            let ext_target = if is_ext {
                let book = lr.book.as_deref().unwrap_or("");
                let Some(li) = crate::xlinks::resolve_book(self.wb, book) else {
                    return Err(ErrKind::Ref);
                };
                if self.wb.links[li].cache.is_empty() && !self.wb.links[li].refreshed {
                    return Err(ErrKind::Ref);
                }
                let Some(slot) = crate::xlinks::sheet_slot(&self.wb.links[li], lr.sheet.as_deref()) else {
                    return Err(ErrKind::Ref);
                };
                Some((li, slot))
            } else {
                None
            };
            let idx = if !is_ext {
                self.sheet_index(lr.sheet.as_deref(), si)?
            } else {
                0
            };
            let (lr1, lc1, lr2, lc2) = (lr.r1(), lr.c1(), lr.r2(), lr.c2());
            if lr1 < 0 || lc1 < 0 || lr2 < lr1 || lc2 < lc1 {
                return Err(ErrKind::Ref);
            }
            let raw_rows = (lr2 - lr1 + 1) as usize;
            let raw_cols = (lc2 - lc1 + 1) as usize;
            if raw_rows == 0 || raw_cols == 0 {
                return Err(ErrKind::Ref);
            }
            if raw_rows > 1 && raw_cols > 1 {
                return Err(ErrKind::Value);
            }
            let vertical = !(raw_rows == 1 && raw_cols > 1);
            let orig_len = if vertical { raw_rows } else { raw_cols };
            let mut eff_lr2 = lr2;
            let mut eff_lc2 = lc2;
            let full_rows = lr1 == 0 && lr2 == 1_048_575;
            let full_cols = lc1 == 0 && lc2 == 16_383;
            let huge = (lr2 - lr1 + 1).saturating_mul(lc2 - lc1 + 1) > 200_000;
            if let Some((li, slot)) = ext_target {
                if full_rows || full_cols || huge {
                    let (max_r, max_c) = self.ext_sheet_bounds(li, slot);
                    if full_rows || huge {
                        eff_lr2 = eff_lr2.min(max_r as i64).max(lr1);
                    }
                    if full_cols || huge {
                        eff_lc2 = eff_lc2.min(max_c as i64).max(lc1);
                    }
                }
            } else {
                if full_rows || full_cols || huge {
                    let (max_r, max_c) = self.sheet_bounds(idx);
                    if full_rows || huge {
                        eff_lr2 = eff_lr2.min(max_r as i64).max(lr1);
                    }
                    if full_cols || huge {
                        eff_lc2 = eff_lc2.min(max_c as i64).max(lc1);
                    }
                }
                if vertical
                    && lc1 == lc2
                    && lc1 >= 0
                    && !(has_empty_key && match_mode != 0)
                    && !(match_mode == 1 && search_mode == -1)
                    && (eff_lr2 - lr1) >= 256
                {
                    let cm = self.col_max_row(idx, lc1 as u32);
                    eff_lr2 = aligned_col_end_row(lr1, cm, eff_lr2);
                }
            }
            let eff_len = if vertical {
                (eff_lr2 - lr1 + 1).max(0) as usize
            } else {
                (eff_lc2 - lc1 + 1).max(0) as usize
            };
            return Ok(XLookupSource::Range(XLookupRangeSource {
                idx,
                ext_target,
                book: lr.book,
                sheet: lr.sheet,
                lr1,
                lc1,
                eff_lr2,
                eff_lc2,
                raw_rows,
                raw_cols,
                vertical,
                orig_len,
                eff_len,
                hash: None,
                grid: None,
                approx_pos: None,
                xlookup_sorted: None,
            }));
        }

        let LookupInput::Value(blk) = input else { unreachable!() };
        if let Arg::Val(FValue::Error(e)) = blk {
            return Err(e);
        }
        let (rows, cols) = functions::range_dims(&blk);
        if rows == 0 || cols == 0 {
            return Err(ErrKind::Ref);
        }
        if rows > 1 && cols > 1 {
            return Err(ErrKind::Value);
        }
        let data = match blk {
            Arg::Range { values, .. } => values,
            Arg::Val(FValue::Array(a)) => a.data.clone(),
            Arg::Val(v) => std::sync::Arc::new(vec![v]),
        };
        let vertical = !(rows == 1 && cols > 1);
        Ok(XLookupSource::Block(XLookupBlockSource {
            data,
            rows,
            cols,
            vertical,
            hash: None,
            approx_pos: None,
        }))
    }

    fn xlookup_find_one(
        &mut self,
        src: &mut XLookupSource<'_>,
        key: &FValue,
        match_mode: i64,
        search_mode: i64,
        multi_key: bool,
    ) -> Result<Option<usize>, ErrKind> {
        match src {
            XLookupSource::Range(r) => {
                let cropped = r.eff_len < r.orig_len;
                if cropped && matches!(key, FValue::Empty) {
                    if search_mode == -1 || search_mode == -2 {
                        return Ok(Some(r.orig_len - 1));
                    }
                    if search_mode == 1 {
                        let ix = if let Some(ref ix) = r.hash {
                            ix.clone()
                        } else {
                            let built = if let Some((li, slot)) = r.ext_target {
                                self.ext_lookup_hash_coords(
                                    li, slot, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2, r.vertical,
                                )
                            } else if self.grid_key_coords(r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2).is_none() {
                                return Ok(Some(0));
                            } else {
                                self.lookup_hash_coords(
                                    r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2, r.vertical,
                                )
                            };
                            r.hash = Some(built.clone());
                            built
                        };
                        return Ok(ix.get_first(&lookup_cache::LookupKey::Empty).or(Some(r.eff_len)));
                    }
                }

                if match_mode == 0 && (search_mode == 1 || search_mode == -1) {
                    if r.vertical
                        && r.ext_target.is_none()
                        && r.lc1 == r.eff_lc2
                        && r.hash.is_none()
                        && let Some(hit) = self.try_expanding_exact_lookup(
                            r.idx,
                            r.lr1,
                            r.lc1,
                            r.eff_lr2,
                            key,
                            false,
                            search_mode == -1,
                        )
                    {
                        return Ok(hit);
                    }
                    if r.hash.is_none() {
                        let built = if let Some((li, slot)) = r.ext_target {
                            self.ext_lookup_hash_coords(
                                li, slot, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2, r.vertical,
                            )
                        } else if self.grid_key_coords(r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2).is_none() {
                            return Ok(None);
                        } else {
                            self.lookup_hash_coords(
                                r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2, r.vertical,
                            )
                        };
                        r.hash = Some(built);
                    }
                    let ix = r.hash.as_ref().unwrap();
                    return Ok(if search_mode == -1 {
                        ix.get_last_fvalue(key)
                    } else {
                        ix.get_first_fvalue(key)
                    });
                }

                // Wildcard XLOOKUP/XMATCH (`match_mode == 2`, `search_mode = 1/-1`)
                if match_mode == 2 && (search_mode == 1 || search_mode == -1) {
                    let reverse = search_mode == -1;
                    match key {
                        FValue::Text(pat) => {
                            if let Some(lit) = functions::unescape_wildcard_if_literal(pat) {
                                if r.hash.is_none() {
                                    let built = if let Some((li, slot)) = r.ext_target {
                                        self.ext_lookup_hash_coords(
                                            li, slot, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2, r.vertical,
                                        )
                                    } else if self.grid_key_coords(r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2).is_none() {
                                        return Ok(None);
                                    } else {
                                        self.lookup_hash_coords(
                                            r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2, r.vertical,
                                        )
                                    };
                                    r.hash = Some(built);
                                }
                                let ix = r.hash.as_ref().unwrap();
                                return Ok(if reverse {
                                    ix.get_last_text_str(&lit)
                                } else {
                                    ix.get_first_text_str(&lit)
                                });
                            }
                            if r.ext_target.is_none() && r.eff_len >= 64 {
                                let rk = (r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2);
                                let pat_low = pat.to_ascii_lowercase();
                                let wkey = (rk, reverse, pat_low);
                                if let Some(shared) = self.shared
                                    && let Some(hit) = shared.get_wildcard_hit(&wkey)
                                {
                                    return Ok(hit);
                                }
                                if r.hash.is_none()
                                    && self.grid_key_coords(r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2).is_some()
                                {
                                    r.hash = Some(self.lookup_hash_coords(
                                        r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2, r.vertical,
                                    ));
                                }
                                if let Some(ref ix) = r.hash {
                                    let hit = ix.find_wildcard(pat, reverse);
                                    if let Some(shared) = self.shared {
                                        shared.put_wildcard_hit(wkey, hit);
                                    }
                                    return Ok(hit);
                                }
                            }
                        }
                        _ => {
                            if r.hash.is_none() {
                                let built = if let Some((li, slot)) = r.ext_target {
                                    self.ext_lookup_hash_coords(
                                        li, slot, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2, r.vertical,
                                    )
                                } else if self.grid_key_coords(r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2).is_none() {
                                    return Ok(None);
                                } else {
                                    self.lookup_hash_coords(
                                        r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2, r.vertical,
                                    )
                                };
                                r.hash = Some(built);
                            }
                            let ix = r.hash.as_ref().unwrap();
                            return Ok(if reverse {
                                ix.get_last_fvalue(key)
                            } else {
                                ix.get_first_fvalue(key)
                            });
                        }
                    }
                }

                // Persistent `SharedApproxCol` fast path for vertical single-column ranges:
                // handles `match_mode = -1/1` (`search_mode = 1/-1`) in O(log N) AND `search_mode = 2/-2`
                // without per-recalc `cached_grid_coords` materialization!
                if r.vertical
                    && r.ext_target.is_none()
                    && r.lc1 == r.eff_lc2
                    && (match_mode == -1 || match_mode == 1 || search_mode.abs() == 2)
                    && let Some(sc) = self.get_shared_approx_col(r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2)
                {
                    if cropped && matches!(key, FValue::Empty) && search_mode == 2 {
                        let (pos, _) = sc.positions_for_kind(functions::LookupKind::AnyNonError);
                        let exact = functions::xlookup_search(
                            &sc.data,
                            sc.len,
                            1,
                            functions::XLookupPositions::from_precomputed(
                                pos.as_deref().map(Vec::as_slice),
                            ),
                            key,
                            0,
                            2,
                        )?;
                        return Ok(exact.or(Some(r.eff_len)));
                    }
                    let mut hit = if search_mode.abs() == 2 {
                        let (pos, _) = sc.positions_for_kind(functions::LookupKind::AnyNonError);
                        functions::xlookup_search(
                            &sc.data,
                            sc.len,
                            1,
                            functions::XLookupPositions::from_precomputed(
                                pos.as_deref().map(Vec::as_slice),
                            ),
                            key,
                            match_mode,
                            search_mode,
                        )?
                    } else {
                        functions::xlookup_search_sorted_approx(
                            sc.xlookup_sorted(),
                            key,
                            match_mode,
                            search_mode,
                        )?
                    };
                    if cropped && match_mode == 1 && !matches!(key, FValue::Empty) {
                        if search_mode == -1 {
                            let hit_is_empty = hit.is_none()
                                || hit.is_some_and(|i| matches!(sc.data.get(i), Some(FValue::Empty)));
                            if hit_is_empty {
                                hit = Some(r.orig_len - 1);
                            }
                        } else if hit.is_none() {
                            hit = match search_mode {
                                1 | 2 => Some(r.eff_len),
                                _ => None,
                            };
                        }
                    }
                    return Ok(hit);
                }

                let (rows, cols, data) = if let Some(ref g) = r.grid {
                    g.clone()
                } else {
                    let built = if r.ext_target.is_some() {
                        match self.link_range_coords(
                            r.book.as_deref(),
                            r.sheet.as_deref(),
                            r.lr1,
                            r.lc1,
                            r.eff_lr2,
                            r.eff_lc2,
                        ) {
                            Ok(Arg::Range { values, rows, cols }) => (rows, cols, values),
                            _ => return Err(ErrKind::Ref),
                        }
                    } else {
                        self.cached_grid_coords(r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2)
                    };
                    r.grid = Some(built.clone());
                    built
                };
                if rows == 0 || cols == 0 {
                    if cropped && (matches!(key, FValue::Empty) || match_mode == 1) {
                        return Ok(Some(if search_mode == -1 { r.orig_len - 1 } else { 0 }));
                    }
                    return Ok(None);
                }
                let n = if r.vertical { rows } else { cols };
                let stride = if r.vertical { cols } else { 1 };
                let pos_arc = if search_mode.abs() == 2 {
                    let cached_pos = if let Some(ref cached) = r.approx_pos {
                        cached.0.clone()
                    } else {
                        let built = if r.ext_target.is_none() {
                            self.get_or_build_approx_positions_kind(
                                (r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2),
                                &data,
                                n,
                                stride,
                                functions::LookupKind::AnyNonError,
                            )
                        } else {
                            let (p, d) = functions::LookupKind::AnyNonError
                                .positions_with_desc_sorted(&data, n, stride);
                            (p.map(std::sync::Arc::new), d)
                        };
                        let p = built.0.clone();
                        r.approx_pos = Some(built);
                        p
                    };
                    Some(cached_pos)
                } else {
                    None
                };
                let x_pos = match &pos_arc {
                    Some(p) => functions::XLookupPositions::from_precomputed(
                        p.as_deref().map(Vec::as_slice),
                    ),
                    None => functions::XLookupPositions::Uncomputed,
                };

                if cropped && matches!(key, FValue::Empty) && search_mode == 2 {
                    let exact = functions::xlookup_search(
                        &data,
                        n,
                        stride,
                        x_pos,
                        key,
                        0,
                        2,
                    )?;
                    return Ok(exact.or(Some(r.eff_len)));
                }

                let mut hit = if (match_mode == -1 || match_mode == 1)
                    && (search_mode == 1 || search_mode == -1)
                    && r.ext_target.is_none()
                    && n >= 64
                {
                    let sorted = if let Some(ref s) = r.xlookup_sorted {
                        s.clone()
                    } else {
                        let built = self.get_or_build_xlookup_sorted(
                            (r.idx, r.lr1, r.lc1, r.eff_lr2, r.eff_lc2),
                            &data,
                            n,
                            stride,
                        );
                        r.xlookup_sorted = Some(built.clone());
                        built
                    };
                    functions::xlookup_search_sorted_approx(&sorted, key, match_mode, search_mode)?
                } else {
                    functions::xlookup_search(
                        &data,
                        n,
                        stride,
                        x_pos,
                        key,
                        match_mode,
                        search_mode,
                    )?
                };
                if cropped && match_mode == 1 && !matches!(key, FValue::Empty) {
                    if search_mode == -1 {
                        let hit_is_empty = hit.is_none()
                            || hit.is_some_and(|i| matches!(data.get(i * stride), Some(FValue::Empty)));
                        if hit_is_empty {
                            hit = Some(r.orig_len - 1);
                        }
                    } else if hit.is_none() {
                        hit = match search_mode {
                            1 | 2 => Some(r.eff_len),
                            _ => None,
                        };
                    }
                }
                Ok(hit)
            }
            XLookupSource::Block(b) => {
                let n = if b.vertical { b.rows } else { b.cols };
                if n == 0 {
                    return Ok(None);
                }
                if multi_key && match_mode == 0 && (search_mode == 1 || search_mode == -1) && n >= 32 {
                    if b.hash.is_none() {
                        let mut map = lookup_cache::LookupMap::with_capacity(n);
                        for (i, v) in b.data.iter().take(n).enumerate() {
                            map.insert_next(lookup_cache::LookupKey::from_fvalue(v), i as u32);
                        }
                        b.hash = Some(std::sync::Arc::new(map));
                    }
                    let ix = b.hash.as_ref().unwrap();
                    return Ok(if search_mode == -1 {
                        ix.get_last_fvalue(key)
                    } else {
                        ix.get_first_fvalue(key)
                    });
                }
                let x_pos = if search_mode.abs() == 2 {
                    if b.approx_pos.is_none() {
                        b.approx_pos = Some(functions::LookupKind::AnyNonError.positions(&b.data, n, 1));
                    }
                    functions::XLookupPositions::from_precomputed(
                        b.approx_pos.as_ref().and_then(|p| p.as_deref()),
                    )
                } else {
                    functions::XLookupPositions::Uncomputed
                };
                functions::xlookup_search(&b.data, n, 1, x_pos, key, match_mode, search_mode)
            }
            XLookupSource::ExprConcat(e) => {
                let reverse = search_mode == -1;
                let mut hit = if match_mode == 2 {
                    match key {
                        FValue::Text(pat) => {
                            if let Some(lit) = functions::unescape_wildcard_if_literal(pat) {
                                if reverse {
                                    e.hash.get_last_text_str(&lit)
                                } else {
                                    e.hash.get_first_text_str(&lit)
                                }
                            } else {
                                e.hash.find_wildcard(pat, reverse)
                            }
                        }
                        _ => {
                            if reverse {
                                e.hash.get_last_fvalue(key)
                            } else {
                                e.hash.get_first_fvalue(key)
                            }
                        }
                    }
                } else if reverse {
                    e.hash.get_last_fvalue(key)
                } else {
                    e.hash.get_first_fvalue(key)
                };
                if reverse && e.eff_len < e.orig_len && hit == Some(e.eff_len - 1) {
                    hit = Some(e.orig_len - 1);
                }
                Ok(hit)
            }
            XLookupSource::BoolMul(bm) => self.eval_bool_mul_find(bm, search_mode == -1),
        }
    }

    fn eval_xmatch(&mut self, nodes: &[Node], si: usize) -> FValue {
        if !(2..=4).contains(&nodes.len()) {
            return FValue::Error(ErrKind::Value);
        }
        if is_3d_ref_node(&nodes[1]) {
            return FValue::Error(ErrKind::Value);
        }
        let mm_val = match nodes.get(2) {
            Some(n) if !matches!(n, Node::Empty) => self.eval_node(n, si),
            _ => FValue::number(0.0),
        };
        let sm_val = match nodes.get(3) {
            Some(n) if !matches!(n, Node::Empty) => self.eval_node(n, si),
            _ => FValue::number(1.0),
        };
        let parse_modes = |mv: &FValue, sv: &FValue| -> Result<(i64, i64), ErrKind> {
            let mm_f = mv.to_number()?;
            let sm_f = sv.to_number()?;
            if !mm_f.is_finite() || !sm_f.is_finite() {
                return Err(ErrKind::Value);
            }
            let mm = mm_f.trunc() as i64;
            let sm = sm_f.trunc() as i64;
            if !matches!(mm, -1..=2) || !matches!(sm, -2 | -1 | 1 | 2) || (mm == 2 && sm.abs() == 2)
            {
                return Err(ErrKind::Value);
            }
            Ok((mm, sm))
        };
        let key_val = self.eval_node(&nodes[0], si);
        let key_arr = match &key_val {
            FValue::Array(a) if a.rows > 1 || a.cols > 1 => Some(a.clone()),
            _ => None,
        };
        let mm_arr = match &mm_val {
            FValue::Array(a) if a.rows > 1 || a.cols > 1 => Some(a.clone()),
            _ => None,
        };
        let sm_arr = match &sm_val {
            FValue::Array(a) if a.rows > 1 || a.cols > 1 => Some(a.clone()),
            _ => None,
        };

        if key_arr.is_some() || mm_arr.is_some() || sm_arr.is_some() {
            let kd = key_arr.as_ref().map_or((1, 1), |a| (a.rows, a.cols));
            let md = mm_arr.as_ref().map_or((1, 1), |a| (a.rows, a.cols));
            let sd = sm_arr.as_ref().map_or((1, 1), |a| (a.rows, a.cols));
            let Some(s1) = broadcast_dims(kd, md) else {
                return FValue::Error(ErrKind::Value);
            };
            let Some((rows, cols)) = broadcast_dims(s1, sd) else {
                return FValue::Error(ErrKind::Value);
            };
            let Ok(total) = checked_array_len(rows, cols, MAX_ARRAY_CELLS) else {
                return FValue::Error(ErrKind::Num);
            };
            let has_empty_key = match &key_arr {
                Some(a) => a.data.iter().any(|v| matches!(v, FValue::Empty)),
                None => matches!(key_val.scalar(), FValue::Empty),
            };
            let maybe_rev_next = mm_arr.is_some()
                || sm_arr.is_some()
                || matches!(parse_modes(&mm_val.scalar(), &sm_val.scalar()), Ok((1, -1)));
            let (prep_mm, prep_sm) = if maybe_rev_next { (1, -1) } else { (0, 1) };
            let mut src = match self.prepare_xlookup_source(
                &nodes[1],
                si,
                has_empty_key,
                prep_mm,
                prep_sm,
                None,
            ) {
                Ok(s) => s,
                Err(e) => return FValue::Error(e),
            };
            let ks = key_val.scalar();
            let ms = mm_val.scalar();
            let ss = sm_val.scalar();
            let mut out = Vec::with_capacity(total);
            for r in 0..rows {
                for c in 0..cols {
                    let k = match &key_arr {
                        Some(a) => broadcast_get(&a.data, a.rows, a.cols, r, c),
                        None => ks.clone(),
                    };
                    if let FValue::Error(e) = k {
                        out.push(FValue::Error(e));
                        continue;
                    }
                    let mv = match &mm_arr {
                        Some(a) => broadcast_get(&a.data, a.rows, a.cols, r, c),
                        None => ms.clone(),
                    };
                    let sv = match &sm_arr {
                        Some(a) => broadcast_get(&a.data, a.rows, a.cols, r, c),
                        None => ss.clone(),
                    };
                    let (mm, sm) = match parse_modes(&mv, &sv) {
                        Ok(p) => p,
                        Err(e) => {
                            out.push(FValue::Error(e));
                            continue;
                        }
                    };
                    match self.xlookup_find_one(&mut src, &k, mm, sm, true) {
                        Ok(Some(i)) => out.push(FValue::number((i + 1) as f64)),
                        Ok(None) => out.push(FValue::Error(ErrKind::Na)),
                        Err(e) => out.push(FValue::Error(e)),
                    }
                }
            }
            return FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, out)));
        }

        let (match_mode, search_mode) = match parse_modes(&mm_val.scalar(), &sm_val.scalar()) {
            Ok(v) => v,
            Err(e) => return FValue::Error(e),
        };
        let key = key_val.scalar();
        if let FValue::Error(e) = key {
            return FValue::Error(e);
        }
        let has_empty_key = matches!(key, FValue::Empty);
        let mut src = match self.prepare_xlookup_source(
            &nodes[1],
            si,
            has_empty_key,
            match_mode,
            search_mode,
            bool_mul_key_kind(&key),
        ) {
            Ok(s) => s,
            Err(e) => return FValue::Error(e),
        };
        match self.xlookup_find_one(&mut src, &key, match_mode, search_mode, false) {
            Ok(Some(i)) => FValue::number((i + 1) as f64),
            Ok(None) => FValue::Error(ErrKind::Na),
            Err(e) => FValue::Error(e),
        }
    }

    fn eval_xlookup(&mut self, nodes: &[Node], si: usize, reference: Option<&mut ReturnedRef>) -> FValue {
        if !(3..=6).contains(&nodes.len()) {
            return FValue::Error(ErrKind::Value);
        }
        if is_3d_ref_node(&nodes[1]) || is_3d_ref_node(&nodes[2]) {
            return FValue::Error(ErrKind::Value);
        }
        let (match_mode, search_mode) = match self.parse_xlookup_modes(nodes.get(4), nodes.get(5), si) {
            Ok(v) => v,
            Err(e) => return FValue::Error(e),
        };
        let key_val = self.eval_node(&nodes[0], si);
        let key_arr = match &key_val {
            FValue::Array(a) if a.rows > 1 || a.cols > 1 => Some(a.clone()),
            _ => None,
        };
        let scalar_key = if key_arr.is_none() {
            let k = key_val.scalar();
            if let FValue::Error(e) = k {
                return FValue::Error(e);
            }
            Some(k)
        } else {
            None
        };
        let has_empty_key = match &key_arr {
            Some(a) => a.data.iter().any(|v| matches!(v, FValue::Empty)),
            None => matches!(scalar_key, Some(FValue::Empty)),
        };

        let mut src = match self.prepare_xlookup_source(
            &nodes[1],
            si,
            has_empty_key,
            match_mode,
            search_mode,
            scalar_key.as_ref().and_then(bool_mul_key_kind),
        ) {
            Ok(s) => s,
            Err(e) => return FValue::Error(e),
        };
        let (l_rows, l_cols) = src.dims();
        let vertical = src.vertical();
        let lookup_full_col = (l_rows == 1_048_576 && l_cols == 1)
            || (l_cols == 1
                && matches!(src, XLookupSource::Block(_))
                && self.node_has_full_axis(&nodes[1], true));
        let lookup_full_row = (l_rows == 1 && l_cols == 16_384)
            || (l_rows == 1
                && matches!(src, XLookupSource::Block(_))
                && self.node_has_full_axis(&nodes[1], false));

        if key_arr.is_none()
            && reference.is_none()
            && vertical
            && let Some(spec) =
                self.try_xlookup_binary_return_spec(&nodes[2], si, l_rows, lookup_full_col)
        {
            let key = scalar_key.unwrap();
            let hit = match self.xlookup_find_one(&mut src, &key, match_mode, search_mode, false) {
                Ok(h) => h,
                Err(e) => return FValue::Error(e),
            };
            let Some(i) = hit else {
                return match nodes.get(3) {
                    Some(n) if !matches!(n, Node::Empty) => self.eval_return_node(n, si, None),
                    _ => FValue::Error(ErrKind::Na),
                };
            };
            return self.eval_xlookup_binary_return_row(&spec, i);
        }

        let check_ret_dims = |ret_rows: usize, ret_cols: usize| -> Result<bool, ErrKind> {
            let dims_ok = if l_rows == 1 && l_cols == 1 {
                ret_rows == 1 || ret_cols == 1
            } else if vertical {
                ret_rows == l_rows
            } else {
                ret_cols == l_cols
            };
            if !dims_ok {
                return Err(ErrKind::Value);
            }
            Ok(if l_rows == 1 && l_cols == 1 {
                ret_rows == 1
            } else {
                vertical
            })
        };

        let (ret_resolved, ret_dyn) = match self.lookup_input(&nodes[2], si) {
            Ok(LookupInput::Reference(rr)) => (Some(rr), None),
            Ok(LookupInput::Value(arg)) => (None, Some(arg)),
            Err(e) => return FValue::Error(e),
        };
        let mut ret_dyn_full_axis = false;
        let vertical_ret = if let Some(ref ret_r) = ret_resolved {
            let (rr1, rc1, rr2, rc2) = (ret_r.r1(), ret_r.c1(), ret_r.r2(), ret_r.c2());
            if rr1 < 0 || rc1 < 0 || rr2 < rr1 || rc2 < rc1 {
                return FValue::Error(ErrKind::Ref);
            }
            let ret_rows = (rr2 - rr1 + 1) as usize;
            let ret_cols = (rc2 - rc1 + 1) as usize;
            if lookup_full_col && rr1 == 0 && rr2 == 1_048_575 {
                true
            } else if lookup_full_row && rc1 == 0 && rc2 == 16_383 {
                false
            } else {
                match check_ret_dims(ret_rows, ret_cols) {
                    Ok(v) => v,
                    Err(e) => return FValue::Error(e),
                }
            }
        } else {
            let blk = ret_dyn.as_ref().unwrap();
            if let Arg::Val(FValue::Error(e)) = blk {
                return FValue::Error(*e);
            }
            let (ret_rows, ret_cols) = functions::range_dims(blk);
            let v = if lookup_full_col && self.node_has_full_axis(&nodes[2], true) {
                ret_dyn_full_axis = true;
                true
            } else if lookup_full_row && self.node_has_full_axis(&nodes[2], false) {
                ret_dyn_full_axis = true;
                false
            } else {
                match check_ret_dims(ret_rows, ret_cols) {
                    Ok(v) => v,
                    Err(e) => return FValue::Error(e),
                }
            };
            v
        };

        if let Some(arr) = key_arr {
            let Ok(total) = checked_array_len(arr.rows, arr.cols, MAX_ARRAY_CELLS) else {
                return FValue::Error(ErrKind::Num);
            };
            let ret_sheet_idx = if let Some(ref ret_r) = ret_resolved {
                if ret_r.is_ext() {
                    None
                } else {
                    match self.sheet_index(ret_r.sheet.as_deref(), si) {
                        Ok(s) => Some(s),
                        Err(e) => return FValue::Error(e),
                    }
                }
            } else {
                None
            };
            let mut cached_miss: Option<FValue> = None;
            let mut out = Vec::with_capacity(total);
            for k in arr.data.iter().take(total) {
                if let FValue::Error(e) = k {
                    out.push(FValue::Error(*e));
                    continue;
                }
                let hit = match self.xlookup_find_one(&mut src, k, match_mode, search_mode, true) {
                    Ok(h) => h,
                    Err(e) => {
                        out.push(FValue::Error(e));
                        continue;
                    }
                };
                match hit {
                    Some(i) => {
                        let cell_v = if let Some(ref ret_r) = ret_resolved {
                            let (rr1, rc1, rr2, rc2) = (ret_r.r1(), ret_r.c1(), ret_r.r2(), ret_r.c2());
                            let (tr, tc) = if vertical_ret {
                                (rr1 + i as i64, rc1)
                            } else {
                                (rr1, rc1 + i as i64)
                            };
                            if tr > rr2 || tc > rc2 {
                                FValue::Error(ErrKind::Ref)
                            } else if ret_r.is_ext() {
                                self.link_cell_at(ret_r.book.as_deref(), ret_r.sheet.as_deref(), tr, tc)
                            } else {
                                self.cell_value(ret_sheet_idx.unwrap(), tr as u32, tc as u32).scalar()
                            }
                        } else {
                            let ret = ret_dyn.as_ref().unwrap();
                            let (r_rows, r_cols) = functions::range_dims(ret);
                            if vertical_ret {
                                if ret_dyn_full_axis && i >= r_rows {
                                    FValue::Empty
                                } else {
                                    functions::range_get(ret, i, 0)
                                }
                            } else if ret_dyn_full_axis && i >= r_cols {
                                FValue::Empty
                            } else {
                                functions::range_get(ret, 0, i)
                            }
                        };
                        out.push(cell_v);
                    }
                    None => {
                        let miss = cached_miss.get_or_insert_with(|| match nodes.get(3) {
                            Some(n) if !matches!(n, Node::Empty) => {
                                let v = self.eval_node(n, si);
                                match &v {
                                    FValue::Array(a) if a.rows > 1 || a.cols > 1 => {
                                        FValue::Error(ErrKind::Value)
                                    }
                                    _ => v.scalar(),
                                }
                            }
                            _ => FValue::Error(ErrKind::Na),
                        });
                        out.push(miss.clone());
                    }
                }
            }
            return FValue::Array(std::sync::Arc::new(value::Array::new(arr.rows, arr.cols, out)));
        }

        let key = scalar_key.unwrap();
        let hit = match self.xlookup_find_one(&mut src, &key, match_mode, search_mode, false) {
            Ok(h) => h,
            Err(e) => return FValue::Error(e),
        };
        let Some(i) = hit else {
            return match nodes.get(3) {
                Some(n) if !matches!(n, Node::Empty) => self.eval_return_node(n, si, reference),
                _ => FValue::Error(ErrKind::Na),
            };
        };

        if let Some(ret_r) = ret_resolved {
            let (rr1, rc1, rr2, rc2) = (ret_r.r1(), ret_r.c1(), ret_r.r2(), ret_r.c2());
            let ret_ext = ret_r.is_ext();
            if let Some(marker) = reference {
                *marker = ReturnedRef::from_rect(if ret_ext { None } else {
                    self.sheet_index(ret_r.sheet.as_deref(), si).ok().map(|idx| {
                        if vertical_ret { (idx, rr1 + i as i64, rc1, rr1 + i as i64, rc2) }
                        else { (idx, rr1, rc1 + i as i64, rr2, rc1 + i as i64) }
                    })
                });
            }
            if vertical_ret {
                let tr = rr1 + i as i64;
                if tr > rr2 {
                    return FValue::Error(ErrKind::Ref);
                }
                if rc1 == rc2 {
                    if ret_ext {
                        return self.link_cell_at(ret_r.book.as_deref(), ret_r.sheet.as_deref(), tr, rc1);
                    }
                    let ridx = match self.sheet_index(ret_r.sheet.as_deref(), si) {
                        Ok(s) => s,
                        Err(e) => return FValue::Error(e),
                    };
                    return self.cell_value(ridx, tr as u32, rc1 as u32).scalar();
                }
                if !ret_ext && (rc2 - rc1) <= 32 {
                    let ridx = match self.sheet_index(ret_r.sheet.as_deref(), si) {
                        Ok(s) => s,
                        Err(e) => return FValue::Error(e),
                    };
                    let cols = (rc2 - rc1 + 1) as usize;
                    let mut vals = Vec::with_capacity(cols);
                    for col in rc1..=rc2 {
                        vals.push(self.cell_value(ridx, tr as u32, col as u32).scalar());
                    }
                    self.range_reads += cols;
                    return FValue::Array(std::sync::Arc::new(value::Array::new(1, cols, vals)));
                }
                let res = if ret_ext {
                    self.link_range_coords(ret_r.book.as_deref(), ret_r.sheet.as_deref(), tr, rc1, tr, rc2)
                } else {
                    match self.sheet_index(ret_r.sheet.as_deref(), si) {
                        Ok(ridx) => self.range_values_coords(ridx, tr, rc1, tr, rc2),
                        Err(e) => Err(e),
                    }
                };
                return match res {
                    Ok(Arg::Range { values, rows, cols }) => {
                        if rows <= 1 && cols <= 1 {
                            values.first().cloned().unwrap_or(FValue::Empty)
                        } else {
                            FValue::Array(std::sync::Arc::new(value::Array::from_shared(
                                rows, cols, values,
                            )))
                        }
                    }
                    Ok(Arg::Val(v)) => v,
                    Err(e) => FValue::Error(e),
                };
            } else {
                let tc = rc1 + i as i64;
                if tc > rc2 {
                    return FValue::Error(ErrKind::Ref);
                }
                if rr1 == rr2 {
                    if ret_ext {
                        return self.link_cell_at(ret_r.book.as_deref(), ret_r.sheet.as_deref(), rr1, tc);
                    }
                    let ridx = match self.sheet_index(ret_r.sheet.as_deref(), si) {
                        Ok(s) => s,
                        Err(e) => return FValue::Error(e),
                    };
                    return self.cell_value(ridx, rr1 as u32, tc as u32).scalar();
                }
                if !ret_ext && (rr2 - rr1) <= 32 {
                    let ridx = match self.sheet_index(ret_r.sheet.as_deref(), si) {
                        Ok(s) => s,
                        Err(e) => return FValue::Error(e),
                    };
                    let rows = (rr2 - rr1 + 1) as usize;
                    let mut vals = Vec::with_capacity(rows);
                    for row in rr1..=rr2 {
                        vals.push(self.cell_value(ridx, row as u32, tc as u32).scalar());
                    }
                    self.range_reads += rows;
                    return FValue::Array(std::sync::Arc::new(value::Array::new(rows, 1, vals)));
                }
                let res = if ret_ext {
                    self.link_range_coords(ret_r.book.as_deref(), ret_r.sheet.as_deref(), rr1, tc, rr2, tc)
                } else {
                    match self.sheet_index(ret_r.sheet.as_deref(), si) {
                        Ok(ridx) => self.range_values_coords(ridx, rr1, tc, rr2, tc),
                        Err(e) => Err(e),
                    }
                };
                return match res {
                    Ok(Arg::Range { values, rows, cols }) => {
                        if rows <= 1 && cols <= 1 {
                            values.first().cloned().unwrap_or(FValue::Empty)
                        } else {
                            FValue::Array(std::sync::Arc::new(value::Array::from_shared(
                                rows, cols, values,
                            )))
                        }
                    }
                    Ok(Arg::Val(v)) => v,
                    Err(e) => FValue::Error(e),
                };
            }
        }

        let ret = ret_dyn.unwrap();
        let (rows, cols) = functions::range_dims(&ret);
        if vertical_ret {
            if ret_dyn_full_axis && i >= rows {
                if cols <= 1 {
                    FValue::Empty
                } else {
                    FValue::Array(std::sync::Arc::new(value::Array::new(
                        1,
                        cols,
                        vec![FValue::Empty; cols],
                    )))
                }
            } else if cols <= 1 {
                functions::range_get(&ret, i, 0)
            } else {
                let row_data = (0..cols).map(|c| functions::range_get(&ret, i, c)).collect();
                FValue::Array(std::sync::Arc::new(value::Array::new(1, cols, row_data)))
            }
        } else if ret_dyn_full_axis && i >= cols {
            if rows <= 1 {
                FValue::Empty
            } else {
                FValue::Array(std::sync::Arc::new(value::Array::new(
                    rows,
                    1,
                    vec![FValue::Empty; rows],
                )))
            }
        } else if rows <= 1 {
            functions::range_get(&ret, 0, i)
        } else {
            let col_data = (0..rows).map(|r| functions::range_get(&ret, r, i)).collect();
            FValue::Array(std::sync::Arc::new(value::Array::new(rows, 1, col_data)))
        }
    }

    fn node_has_full_axis(&self, node: &Node, check_col: bool) -> bool {
        match node {
            Node::Range(a, b) if a.sheet2.is_none() && b.sheet2.is_none() => {
                let (ar, ac) = (self.r_row(a), self.r_col(a));
                let (br, bc) = (self.r_row(b), self.r_col(b));
                if check_col {
                    ar.min(br) == 0 && ar.max(br) == 1_048_575
                } else {
                    ac.min(bc) == 0 && ac.max(bc) == 16_383
                }
            }
            Node::Unary(_, inner) | Node::Percent(inner) | Node::Implicit(inner) => {
                self.node_has_full_axis(inner, check_col)
            }
            Node::Binary(_, l, r) => {
                self.node_has_full_axis(l, check_col) || self.node_has_full_axis(r, check_col)
            }
            Node::Func(f, args)
                if supports_scalar_array_lift(f.id())
                    || supports_extra_scalar_array_lift(f.as_str())
                    || matches!(
                        f.id(),
                        FuncId::If | FuncId::IfError | FuncId::IfNa | FuncId::Ifs | FuncId::Switch
                    ) =>
            {
                args.iter().any(|a| self.node_has_full_axis(a, check_col))
            }
            _ => false,
        }
    }

    fn resolve_xlookup_rect(
        &mut self,
        fargs: &[Node],
        si: usize,
    ) -> Result<(usize, i64, i64, i64, i64), ErrKind> {
        if !(3..=6).contains(&fargs.len()) {
            return Err(ErrKind::Value);
        }
        if is_3d_ref_node(&fargs[1]) || is_3d_ref_node(&fargs[2]) {
            return Err(ErrKind::Value);
        }
        let (match_mode, search_mode) =
            self.parse_xlookup_modes(fargs.get(4), fargs.get(5), si)?;
        let key_val = self.eval_node(&fargs[0], si);
        if matches!(&key_val, FValue::Array(a) if a.rows > 1 || a.cols > 1) {
            return Err(ErrKind::Ref);
        }
        let key = key_val.scalar();
        if let FValue::Error(e) = key {
            return Err(e);
        }
        let has_empty_key = matches!(key, FValue::Empty);
        let mut src = self.prepare_xlookup_source(
            &fargs[1],
            si,
            has_empty_key,
            match_mode,
            search_mode,
            bool_mul_key_kind(&key),
        )?;
        let (l_rows, l_cols) = src.dims();
        let vertical = src.vertical();
        let lookup_full_col = (l_rows == 1_048_576 && l_cols == 1)
            || (l_cols == 1
                && matches!(src, XLookupSource::Block(_))
                && self.node_has_full_axis(&fargs[1], true));
        let lookup_full_row = (l_rows == 1 && l_cols == 16_384)
            || (l_rows == 1
                && matches!(src, XLookupSource::Block(_))
                && self.node_has_full_axis(&fargs[1], false));
        // 先校验 return_array 维度与引用合法性，再查找（修复未命中时漏报 #VALUE! `LR-29`）
        let (ridx, rr1, rc1, rr2, rc2) = self.resolve_node_rect(&fargs[2], si)?;
        let ret_rows = (rr2 - rr1 + 1).max(0) as usize;
        let ret_cols = (rc2 - rc1 + 1).max(0) as usize;
        let vertical_ret = if lookup_full_col && rr1 == 0 && rr2 == 1_048_575 {
            true
        } else if lookup_full_row && rc1 == 0 && rc2 == 16_383 {
            false
        } else {
            let dims_ok = if l_rows == 1 && l_cols == 1 {
                ret_rows == 1 || ret_cols == 1
            } else if vertical {
                ret_rows == l_rows
            } else {
                ret_cols == l_cols
            };
            if !dims_ok {
                return Err(ErrKind::Value);
            }
            if l_rows == 1 && l_cols == 1 {
                ret_rows == 1
            } else {
                vertical
            }
        };
        let hit = self.xlookup_find_one(&mut src, &key, match_mode, search_mode, false)?;
        let Some(i) = hit else {
            return match fargs.get(3) {
                Some(n) if !matches!(n, Node::Empty) => self.resolve_node_rect(n, si),
                _ => Err(ErrKind::Na),
            };
        };
        if vertical_ret {
            let tr = rr1 + i as i64;
            if tr > rr2 {
                return Err(ErrKind::Ref);
            }
            Ok((ridx, tr, rc1, tr, rc2))
        } else {
            let tc = rc1 + i as i64;
            if tc > rc2 {
                return Err(ErrKind::Ref);
            }
            Ok((ridx, rr1, tc, rr2, tc))
        }
    }

    fn stream_rect_into_agg(
        &mut self,
        id: FuncId,
        si: usize,
        r1: u32,
        c1: u32,
        r2: u32,
        c2: u32,
        sum: &mut StreamingSum,
        num_count: &mut usize,
        non_empty: &mut usize,
        min_v: &mut f64,
        max_v: &mut f64,
        earliest_err: &mut Option<((u32, u32), ErrKind)>,
        reads: &mut usize,
    ) -> bool {
        if si >= self.wb.sheets.len() {
            return false;
        }
        let ignore_err = matches!(id, FuncId::Count | FuncId::CountA);
        let need_sum = matches!(id, FuncId::Sum | FuncId::Average);
        // Excel sums a rectangle in row order. Column batching can change both
        // the running total and which number gets the final cancellation rule.
        if c1 != c2 && need_sum {
            let sheet = &self.wb.sheets[si];
            for (i, (pos, view)) in sheet.iter_rect_views((r1, c1, r2, c2)).enumerate() {
                if i % 8192 == 8191 && self.check_abort() {
                    return false;
                }
                let value = match view {
                    crate::store::CellView::Number(n) => FValue::Number(n),
                    crate::store::CellView::Value(v) => to_fvalue(v),
                    crate::store::CellView::Cell(cell) if cell.formula.is_none() => {
                        to_fvalue(&cell.value)
                    }
                    crate::store::CellView::Cell(cell)
                        if self.outside_scope((si, pos.row, pos.col))
                            && !callable_cache_candidate(&cell.value) =>
                    {
                        to_fvalue(&cell.value)
                    }
                    _ => self.cell_value(si, pos.row, pos.col).scalar(),
                };
                if self.requested.is_some() || self.aborted {
                    return false;
                }
                match value {
                    FValue::Number(n) => {
                        sum.push(n);
                        *num_count += 1;
                    }
                    FValue::Error(e) => {
                        *earliest_err = Some(((pos.row, pos.col), e));
                        break;
                    }
                    _ => {}
                }
            }
            *reads += ((r2 - r1 + 1) as usize) * ((c2 - c1 + 1) as usize);
            return true;
        }
        let rows_per_col = (r2 - r1 + 1) as usize;
        let has_scope =
            self.use_cached_cells || self.fast_scope.is_some() || self.scope.is_some();
        for col in c1..=c2 {
            // In incremental recalc (`has_scope`), collect ONLY the dirty rows in this column
            // and pre-evaluate any un-memoized dirty formulas directly, avoiding both a full
            // 200k-cell Pass 1 scan AND any fallback to `cached_grid_coords`!
            let mut owned_dirty_rows: Vec<u32> = Vec::new();
            let dirty_rows: &[u32] = if self.use_cached_cells {
                &[]
            } else if let Some(fs) = self.fast_scope {
                fs.dirty_rows_in_col(si, col, r1, r2)
            } else if let Some(scope) = self.scope {
                owned_dirty_rows.extend(
                    scope
                        .iter()
                        .filter(|&&(s, r, c)| s == si && c == col && r >= r1 && r <= r2)
                        .map(|&(_, r, _)| r),
                );
                owned_dirty_rows.sort_unstable();
                &owned_dirty_rows
            } else {
                &[]
            };

            if has_scope && !dirty_rows.is_empty() {
                for &abs_row in dirty_rows {
                    let k = (si, abs_row, col);
                    if self.wb.sheets[si].formula_arc_of(abs_row, col).is_none() {
                        continue;
                    }
                    if self.has_memo(k)
                        || self.parallel_values.is_some_and(|pv| pv.get(k).is_some())
                        || self.batch_results.is_some_and(|br| br.get(k).is_some())
                    {
                        continue;
                    }
                    if self.has_visiting(k) {
                        return false;
                    }
                    let _ = self.cell_value(si, abs_row, col);
                    if self.requested.is_some() || self.aborted || !self.has_memo(k) {
                        return false;
                    }
                }
            }

            let pages = self.wb.sheets[si].cf_pages((r1, col, r2, col));
            if !has_scope {
                let mut check_cursor = self.parallel_values.map(|pv| pv.col_cursor(si, col, r1));
                for p in &pages {
                    let crate::store::ColSlab::Mixed(cs) = p.cells.as_ref() else {
                        continue;
                    };
                    if !cs.has_formula_in(p.start, p.end) {
                        continue;
                    }
                    if cs
                        .try_for_each_occupied_in(p.start, p.end, |ro, cell| {
                            if cell.formula.is_some() {
                                let abs_row = p.page * crate::store::PAGE_ROWS + ro as u32;
                                let k = (si, abs_row, col);
                                if self.has_memo(k)
                                    || check_cursor
                                        .as_mut()
                                        .is_some_and(|cur| cur.get(abs_row).is_some())
                                    || self.batch_results.is_some_and(|br| br.get(k).is_some())
                                {
                                    return Ok(());
                                }
                                return Err(());
                            }
                            Ok(())
                        })
                        .is_err()
                    {
                        return false;
                    }
                }
            }

            let mut agg_cursor = self.parallel_values.map(|pv| pv.col_cursor(si, col, r1));
            let mut dirty_idx = 0usize;
            for (pi, p) in pages.iter().enumerate() {
                if (pi & 31) == 31 && self.check_abort() {
                    return false;
                }
                let page_base = p.page * crate::store::PAGE_ROWS;
                let lo_abs = page_base + p.start as u32;
                let hi_abs = page_base + p.end as u32;
                while dirty_idx < dirty_rows.len() && dirty_rows[dirty_idx] < lo_abs {
                    dirty_idx += 1;
                }
                let page_has_dirty =
                    dirty_idx < dirty_rows.len() && dirty_rows[dirty_idx] < hi_abs;
                let full_slab = p.start == 0 && p.end == p.cells.len();
                let is_mixed_with_formulas = matches!(
                    p.cells.as_ref(),
                    crate::store::ColSlab::Mixed(cs) if cs.has_formulas()
                );
                let slab_uses_cached_only =
                    !is_mixed_with_formulas || (has_scope && !page_has_dirty);

                if full_slab
                    && slab_uses_cached_only
                    && let Some(agg) = p.cells.agg_summary()
                {
                    if agg.has_callable_cache {
                        return false;
                    }
                    let can_fold_slab = if !need_sum {
                        true
                    } else if !ignore_err && agg.first_err.is_some() {
                        // Error will terminate/override numeric sum; safe to fold stats and record error.
                        true
                    } else {
                        sum.push_slab(agg)
                    };
                    if can_fold_slab {
                        if !ignore_err
                            && let Some((err_ro, e)) = agg.first_err
                        {
                            let pos = (page_base + u32::from(err_ro), col);
                            if earliest_err.is_none_or(|(prev, _)| pos < prev) {
                                *earliest_err = Some((pos, e));
                            }
                        }
                        *non_empty += usize::from(agg.non_empty);
                        *num_count += usize::from(agg.num_count);
                        if agg.min_v < *min_v {
                            *min_v = agg.min_v;
                        }
                        if agg.max_v > *max_v {
                            *max_v = agg.max_v;
                        }
                        continue;
                    }
                }

                match p.cells.as_ref() {
                    crate::store::ColSlab::Numbers(ns) => {
                        let span = p.end - p.start;
                        if id == FuncId::CountA {
                            *non_empty +=
                                crate::store::NumberSlab::present_count_in(&ns.present, p.start, span);
                        } else if id == FuncId::Count {
                            *num_count +=
                                crate::store::NumberSlab::present_count_in(&ns.present, p.start, span);
                        } else if crate::store::NumberSlab::all_present_in(&ns.present, p.start, span)
                        {
                            *non_empty += span;
                            *num_count += span;
                            let slice = &ns.values[p.start..p.end];
                            match id {
                                FuncId::Sum | FuncId::Average => {
                                    if sum.exact_ok {
                                        for &n in slice {
                                            sum.push(n);
                                        }
                                    } else {
                                        sum.extend(slice);
                                    }
                                }
                                FuncId::Max => {
                                    *max_v = (*max_v).max(max_f64_4way(slice));
                                }
                                _ => {
                                    *min_v = (*min_v).min(min_f64_4way(slice));
                                }
                            }
                        } else {
                            for ro in p.start..p.end {
                                if (ns.present[ro / 64] & (1u64 << (ro % 64))) != 0 {
                                    let n = ns.values[ro];
                                    *non_empty += 1;
                                    *num_count += 1;
                                    sum.push(n);
                                    *min_v = (*min_v).min(n);
                                    *max_v = (*max_v).max(n);
                                }
                            }
                        }
                    }
                    crate::store::ColSlab::Values(vs) => {
                        vs.for_each_occupied_in(p.start, p.end, |ro, val| {
                            match val {
                                crate::Value::Empty => {}
                                crate::Value::Number(n) => {
                                    *non_empty += 1;
                                    *num_count += 1;
                                    sum.push(*n);
                                    *min_v = (*min_v).min(*n);
                                    *max_v = (*max_v).max(*n);
                                }
                                crate::Value::Error(e) => {
                                    if id == FuncId::CountA {
                                        *non_empty += 1;
                                    } else if !ignore_err {
                                        let pos = (page_base + ro as u32, col);
                                        if earliest_err.is_none_or(|(prev, _)| pos < prev) {
                                            *earliest_err = Some((pos, *e));
                                        }
                                    }
                                }
                                _ => {
                                    *non_empty += 1;
                                }
                            }
                        });
                    }
                    crate::store::ColSlab::Mixed(cs) => {
                        if slab_uses_cached_only {
                            // Clean slab (no dirty/memo/parallel overrides): zero hash lookups!
                            if cs
                                .try_for_each_occupied_in(p.start, p.end, |ro, cell| {
                                    if cell.formula.is_some() && callable_cache_candidate(&cell.value) {
                                        return Err(());
                                    }
                                    match &cell.value {
                                        crate::Value::Empty => {}
                                        crate::Value::Number(n) => {
                                            *non_empty += 1;
                                            *num_count += 1;
                                            sum.push(*n);
                                            *min_v = (*min_v).min(*n);
                                            *max_v = (*max_v).max(*n);
                                        }
                                        crate::Value::Error(e) => {
                                            if id == FuncId::CountA {
                                                *non_empty += 1;
                                            } else if !ignore_err {
                                                let pos = (page_base + ro as u32, col);
                                                if earliest_err.is_none_or(|(prev, _)| pos < prev) {
                                                    *earliest_err = Some((pos, *e));
                                                }
                                            }
                                        }
                                        _ => {
                                            *non_empty += 1;
                                        }
                                    }
                                    Ok(())
                                })
                                .is_err()
                            {
                                return false;
                            }
                        } else {
                            if cs
                                .try_for_each_occupied_in(p.start, p.end, |ro, cell| {
                                    let abs_row = page_base + ro as u32;
                                    if cell.formula.is_none() {
                                        match &cell.value {
                                            crate::Value::Empty => {}
                                            crate::Value::Number(n) => {
                                                *non_empty += 1;
                                                *num_count += 1;
                                                sum.push(*n);
                                                *min_v = (*min_v).min(*n);
                                                *max_v = (*max_v).max(*n);
                                            }
                                            crate::Value::Error(e) => {
                                                if id == FuncId::CountA {
                                                    *non_empty += 1;
                                                } else if !ignore_err {
                                                    let pos = (abs_row, col);
                                                    if earliest_err.is_none_or(|(prev, _)| pos < prev) {
                                                        *earliest_err = Some((pos, *e));
                                                    }
                                                }
                                            }
                                            _ => {
                                                *non_empty += 1;
                                            }
                                        }
                                    } else {
                                        let k = (si, abs_row, col);
                                        let fv = if let Some(m) = self.get_memo(k) {
                                            m.scalar()
                                        } else if let Some(val) =
                                            agg_cursor.as_mut().and_then(|cur| cur.get(abs_row))
                                        {
                                            val.scalar()
                                        } else if let Some(val) =
                                            self.batch_results.and_then(|br| br.get(k))
                                        {
                                            val.scalar()
                                        } else {
                                            if callable_cache_candidate(&cell.value) {
                                                return Err(());
                                            }
                                            to_fvalue(&cell.value)
                                        };
                                        match fv {
                                            FValue::Empty => {}
                                            FValue::Number(n) => {
                                                *non_empty += 1;
                                                *num_count += 1;
                                                sum.push(n);
                                                *min_v = (*min_v).min(n);
                                                *max_v = (*max_v).max(n);
                                            }
                                            FValue::Error(e) => {
                                                if id == FuncId::CountA {
                                                    *non_empty += 1;
                                                } else if !ignore_err {
                                                    let pos = (abs_row, col);
                                                    if earliest_err.is_none_or(|(prev, _)| pos < prev) {
                                                        *earliest_err = Some((pos, e));
                                                    }
                                                }
                                            }
                                            _ => {
                                                *non_empty += 1;
                                            }
                                        }
                                    }
                                    Ok(())
                                })
                                .is_err()
                            {
                                return false;
                            }
                        }
                    }
                }
            }
            *reads += rows_per_col;
        }
        true
    }

    fn finish_streamed_agg(
        id: FuncId,
        sum: StreamingSum,
        num_count: usize,
        non_empty: usize,
        min_v: f64,
        max_v: f64,
        earliest_err: Option<((u32, u32), ErrKind)>,
    ) -> FValue {
        if let Some((_, e)) = earliest_err {
            return FValue::Error(e);
        }
        match id {
            FuncId::Sum => FValue::number(sum.finish()),
            FuncId::Count => FValue::number(num_count as f64),
            FuncId::CountA => FValue::number(non_empty as f64),
            FuncId::Average => {
                if num_count == 0 {
                    FValue::Error(ErrKind::Div0)
                } else {
                    FValue::number(sum.finish() / num_count as f64)
                }
            }
            FuncId::Max => FValue::number(if num_count > 0 { max_v } else { 0.0 }),
            _ => FValue::number(if num_count > 0 { min_v } else { 0.0 }),
        }
    }

    fn try_stream_single_col_agg(
        &mut self,
        id: FuncId,
        si: usize,
        ar: i64,
        ac: i64,
        br: i64,
        bc: i64,
    ) -> Option<FValue> {
        if self.requested.is_some() {
            return None;
        }
        let gk = self.grid_key_coords(si, ar, ac, br, bc)?;
        let (_, r1_i, c1_i, r2_i, c2_i) = gk;
        if r1_i < 0 || c1_i < 0 || r2_i < r1_i || c2_i < c1_i {
            return None;
        }
        let rows = (r2_i - r1_i + 1) as usize;
        let cols = (c2_i - c1_i + 1) as usize;
        let area = rows.saturating_mul(cols);
        if area < 64
            || (cols == 1
                && (self.range_cache.contains_key(&gk)
                    || self.shared.is_some_and(|s| s.get_range(gk).is_some())))
        {
            return None;
        }
        let mut sum = StreamingSum::default();
        let mut num_count = 0usize;
        let mut non_empty = 0usize;
        let mut min_v = f64::INFINITY;
        let mut max_v = f64::NEG_INFINITY;
        let mut earliest_err = None;
        let mut reads = 0usize;
        if !self.stream_rect_into_agg(
            id,
            si,
            r1_i as u32,
            c1_i as u32,
            r2_i as u32,
            c2_i as u32,
            &mut sum,
            &mut num_count,
            &mut non_empty,
            &mut min_v,
            &mut max_v,
            &mut earliest_err,
            &mut reads,
        ) {
            if self.requested.is_some() {
                return Some(FValue::Error(ErrKind::Ref));
            }
            return None;
        }
        self.range_reads += reads;
        Some(Self::finish_streamed_agg(
            id,
            sum,
            num_count,
            non_empty,
            min_v,
            max_v,
            earliest_err,
        ))
    }

    fn try_stream_multi_arg_agg(
        &mut self,
        id: FuncId,
        nodes: &[Node],
        si: usize,
    ) -> Option<FValue> {
        // Evaluating arbitrary expressions speculatively would lose reference
        // identity and might execute a volatile branch twice on fallback.
        if self.requested.is_some() || nodes.iter().any(|n| !matches!(n,
            Node::Range(..) | Node::Ref(_) | Node::Number(_) | Node::Text(_) |
            Node::Bool(_) | Node::Err(_) | Node::Empty
        )) {
            return None;
        }
        let mut sum = StreamingSum::default();
        let mut num_count = 0usize;
        let mut non_empty = 0usize;
        let mut min_v = f64::INFINITY;
        let mut max_v = f64::NEG_INFINITY;
        let mut reads = 0usize;
        let ignore_err = matches!(id, FuncId::Count | FuncId::CountA);
        let mut saw_large_range = false;

        for node in nodes {
            if let Some(rr) = self.resolve_range_node(node, si) {
                if rr.is_3d() || rr.is_ext() {
                    return None;
                }
                let Ok(si2) = self.sheet_index(rr.sheet.as_deref(), si) else {
                    return Some(FValue::Error(ErrKind::Ref));
                };
                let gk = self.grid_key_coords(si2, rr.r1(), rr.c1(), rr.r2(), rr.c2())?;
                let (_, r1_i, c1_i, r2_i, c2_i) = gk;
                if r1_i < 0 || c1_i < 0 || r2_i < r1_i || c2_i < c1_i {
                    return None;
                }
                let area = ((r2_i - r1_i + 1) as usize).saturating_mul((c2_i - c1_i + 1) as usize);
                saw_large_range |= area >= 64;
                let mut arg_err = None;
                if !self.stream_rect_into_agg(
                    id,
                    si2,
                    r1_i as u32,
                    c1_i as u32,
                    r2_i as u32,
                    c2_i as u32,
                    &mut sum,
                    &mut num_count,
                    &mut non_empty,
                    &mut min_v,
                    &mut max_v,
                    &mut arg_err,
                    &mut reads,
                ) {
                    if self.requested.is_some() {
                        return Some(FValue::Error(ErrKind::Ref));
                    }
                    return None;
                }
                if let Some((_, e)) = arg_err {
                    self.range_reads += reads;
                    return Some(FValue::Error(e));
                }
            } else {
                // Only accept scalar literal/expression arguments when at least one range arg exists;
                // bail to generic on arrays/lambdas so semantics stay 100% identical.
                if matches!(node, Node::Empty) {
                    if matches!(id, FuncId::Sum | FuncId::Average) {
                        sum.push(0.0);
                        num_count += 1;
                    }
                    if id == FuncId::CountA {
                        non_empty += 1;
                    }
                    continue;
                }
                let v = self.eval_node(node, si);
                if self.requested.is_some() {
                    return None;
                }
                if matches!(v, FValue::Array(_) | FValue::Lambda(_)) {
                    return None;
                }
                match v {
                    FValue::Empty => {
                        if id == FuncId::CountA {
                            non_empty += 1;
                        }
                    }
                    FValue::Number(n) => {
                        non_empty += 1;
                        num_count += 1;
                        sum.push(n);
                        min_v = min_v.min(n);
                        max_v = max_v.max(n);
                    }
                    FValue::Bool(b) => {
                        non_empty += 1;
                        if id == FuncId::Count {
                            num_count += 1;
                        } else if matches!(
                            id,
                            FuncId::Sum | FuncId::Average | FuncId::Max | FuncId::Min
                        ) {
                            let n = if b { 1.0 } else { 0.0 };
                            num_count += 1;
                            sum.push(n);
                            min_v = min_v.min(n);
                            max_v = max_v.max(n);
                        }
                    }
                    FValue::Text(_) => {
                        non_empty += 1;
                        if id == FuncId::Count {
                            if v.to_number().is_ok() {
                                num_count += 1;
                            }
                        } else if matches!(
                            id,
                            FuncId::Sum | FuncId::Average | FuncId::Max | FuncId::Min
                        ) {
                            match v.to_number() {
                                Ok(n) => {
                                    num_count += 1;
                                    sum.push(n);
                                    min_v = min_v.min(n);
                                    max_v = max_v.max(n);
                                }
                                Err(e) => {
                                    self.range_reads += reads;
                                    return Some(FValue::Error(e));
                                }
                            }
                        }
                    }
                    FValue::Error(e) => {
                        if id == FuncId::CountA {
                            non_empty += 1;
                        } else if !ignore_err {
                            self.range_reads += reads;
                            return Some(FValue::Error(e));
                        }
                    }
                    FValue::Array(_) | FValue::Lambda(_) => unreachable!(),
                }
            }
        }
        if !saw_large_range {
            return None;
        }
        self.range_reads += reads;
        Some(Self::finish_streamed_agg(
            id, sum, num_count, non_empty, min_v, max_v, None,
        ))
    }

    fn try_stream_sumproduct(&mut self, nodes: &[Node], si: usize) -> Option<FValue> {
        if self.requested.is_some() {
            return None;
        }
        let mut cols_spec: Vec<(usize, u32, u32, u32)> = Vec::with_capacity(nodes.len());
        let mut raw_dims: Option<(usize, usize)> = None;
        let mut rows_len: Option<usize> = None;
        for node in nodes {
            let rr = self.resolve_range_node(node, si)?;
            if rr.is_3d() || rr.is_ext() {
                return None;
            }
            let (rr1, rc1, rr2, rc2) = (rr.r1(), rr.c1(), rr.r2(), rr.c2());
            if rr1 < 0 || rc1 < 0 || rr2 < rr1 || rc2 < rc1 {
                return None;
            }
            let raw = ((rr2 - rr1 + 1) as usize, (rc2 - rc1 + 1) as usize);
            if let Some(prev) = raw_dims {
                if prev != raw {
                    return Some(FValue::Error(ErrKind::Value));
                }
            } else {
                raw_dims = Some(raw);
            }
            let si2 = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
            let gk = self.grid_key_coords(si2, rr1, rc1, rr2, rc2)?;
            let (_, r1_i, c1_i, r2_i, c2_i) = gk;
            if c1_i != c2_i || r1_i < 0 || c1_i < 0 || r2_i < r1_i {
                return None;
            }
            let len = (r2_i - r1_i + 1) as usize;
            if let Some(prev) = rows_len {
                if prev != len {
                    return None;
                }
            } else {
                if len < 128 {
                    return None;
                }
                rows_len = Some(len);
            }
            cols_spec.push((si2, r1_i as u32, r2_i as u32, c1_i as u32));
        }
        let len = rows_len?;
        let (_, base_r1, base_r2, _) = cols_spec[0];
        if cols_spec.iter().any(|&(_, r1, r2, _)| r1 != base_r1 || r2 != base_r2) {
            return None;
        }
        // Verify no unready formulas in any column
        for &(si2, r1, r2, col) in &cols_spec {
            let sheet = self.wb.sheets.get(si2)?;
            for p in sheet.cf_pages((r1, col, r2, col)) {
                if let crate::store::ColSlab::Mixed(cs) = p.cells.as_ref()
                    && cs.has_formula_in(p.start, p.end)
                {
                    if cs
                        .try_for_each_occupied_in(p.start, p.end, |ro, cell| {
                            if cell.formula.is_some() {
                                let k = (si2, p.page * crate::store::PAGE_ROWS + ro as u32, col);
                                if !self.has_memo(k)
                                    && !self.parallel_values.is_some_and(|pv| pv.is_ready(k))
                                    && !(self.outside_scope(k) && !callable_cache_candidate(&cell.value))
                                {
                                    return Err(());
                                }
                            }
                            Ok(())
                        })
                        .is_err()
                    {
                        return None;
                    }
                }
            }
        }
        let p_start = base_r1 / crate::store::PAGE_ROWS;
        let p_end = base_r2 / crate::store::PAGE_ROWS;
        let mut total = 0.0f64;
        let mut page_slabs: Vec<Option<&crate::store::ColSlab>> = Vec::with_capacity(cols_spec.len());
        let mut num_slabs: Vec<&crate::store::NumberSlab> = Vec::with_capacity(cols_spec.len());

        // Helper closure-style scan for any error in `[s_off..e_off)` of a single slab when another
        // column on this page is missing (all zeros), tracking earliest `(ro, arg_idx, err)`.
        for pi in p_start..=p_end {
            if ((pi - p_start) & 31) == 31 && self.check_abort() {
                return None;
            }
            let page_base = pi * crate::store::PAGE_ROWS;
            let s_off = base_r1.saturating_sub(page_base) as usize;
            let e_off = ((base_r2 - page_base) as usize + 1).min(crate::store::PAGE_ROWS as usize);
            let span = e_off - s_off;

            page_slabs.clear();
            let mut any_none = false;
            let mut all_numbers = true;
            for &(si2, _, _, col) in &cols_spec {
                let slab = self.wb.sheets[si2]
                    .cells()
                    .page(pi)
                    .and_then(|p| p.cols.get(col))
                    .map(std::sync::Arc::as_ref);
                if slab.is_none() {
                    any_none = true;
                    all_numbers = false;
                } else if !matches!(slab, Some(crate::store::ColSlab::Numbers(_))) {
                    all_numbers = false;
                }
                page_slabs.push(slab);
            }

            if any_none {
                // Even if one column has no page here (all 0), propagate the earliest error in row-major,
                // left-to-right argument order (`CA-5`).
                let mut earliest_err: Option<(usize, usize, ErrKind)> = None;
                for (arg_idx, (&(present_si, _, _, present_col), &slab_opt)) in
                    cols_spec.iter().zip(&page_slabs).enumerate()
                {
                    let Some(slab) = slab_opt else {
                        continue;
                    };
                    match slab {
                        crate::store::ColSlab::Numbers(_) => {}
                        crate::store::ColSlab::Values(vs) => {
                            if vs.dict_text().is_none() {
                                let _ = vs.try_for_each_occupied_in(s_off, e_off, |ro, v| {
                                    if let crate::Value::Error(e) = v {
                                        if earliest_err.is_none_or(|(er, ea, _)| (ro, arg_idx) < (er, ea)) {
                                            earliest_err = Some((ro, arg_idx, *e));
                                        }
                                        return Err(());
                                    }
                                    Ok(())
                                });
                            }
                        }
                        crate::store::ColSlab::Mixed(cs) => {
                            let _ = cs.try_for_each_occupied_in(s_off, e_off, |ro, cell| {
                                let err_opt = if cell.formula.is_some() {
                                    let abs_r = page_base + ro as u32;
                                    let k = (present_si, abs_r, present_col);
                                    let fv = if let Some(m) = self.get_memo(k) {
                                        m.scalar()
                                    } else if let Some(pv) = self.parallel_values
                                        && let Some(val) = pv.get(k)
                                    {
                                        val.scalar()
                                    } else {
                                        to_fvalue(&cell.value)
                                    };
                                    if let FValue::Error(e) = fv {
                                        Some(e)
                                    } else {
                                        None
                                    }
                                } else if let crate::Value::Error(e) = &cell.value {
                                    Some(*e)
                                } else {
                                    None
                                };
                                if let Some(e) = err_opt {
                                    if earliest_err.is_none_or(|(er, ea, _)| (ro, arg_idx) < (er, ea)) {
                                        earliest_err = Some((ro, arg_idx, e));
                                    }
                                    return Err(());
                                }
                                Ok(())
                            });
                        }
                    }
                }
                if let Some((_, _, e)) = earliest_err {
                    return Some(FValue::Error(e));
                }
                continue;
            }

            if all_numbers {
                num_slabs.clear();
                let mut all_dense = true;
                for slab in &page_slabs {
                    let Some(crate::store::ColSlab::Numbers(ns)) = slab else {
                        unreachable!();
                    };
                    if all_dense && !crate::store::NumberSlab::all_present_in(&ns.present, s_off, span) {
                        all_dense = false;
                    }
                    num_slabs.push(ns);
                }
                if all_dense {
                    match num_slabs.as_slice() {
                        [n0, n1] => {
                            total += dot_f64_8way(&n0.values[s_off..e_off], &n1.values[s_off..e_off]);
                        }
                        [n0, n1, n2] => {
                            let (a, b, c) = (
                                &n0.values[s_off..e_off],
                                &n1.values[s_off..e_off],
                                &n2.values[s_off..e_off],
                            );
                            let mut s = 0.0f64;
                            for i in 0..span {
                                s += a[i] * b[i] * c[i];
                            }
                            total += s;
                        }
                        many => {
                            for ro in s_off..e_off {
                                let mut prod = many[0].values[ro];
                                for ns in &many[1..] {
                                    prod *= ns.values[ro];
                                }
                                total += prod;
                            }
                        }
                    }
                    continue;
                }
                // Sparse Numbers fast path: intersect `present` bitmasks across all columns!
                let start_w = s_off >> 6;
                let end_w = (e_off - 1) >> 6;
                for w in start_w..=end_w {
                    let mut mask = !0u64;
                    if w == start_w {
                        mask &= !0u64 << (s_off & 63);
                    }
                    if w == end_w && ((e_off - 1) & 63) < 63 {
                        mask &= (1u64 << (((e_off - 1) & 63) + 1)) - 1;
                    }
                    for ns in &num_slabs {
                        mask &= ns.present[w];
                    }
                    while mask != 0 {
                        let tz = mask.trailing_zeros() as usize;
                        mask &= mask - 1;
                        let ro = (w << 6) + tz;
                        let mut prod = num_slabs[0].values[ro];
                        for ns in &num_slabs[1..] {
                            prod *= ns.values[ro];
                        }
                        total += prod;
                    }
                }
                continue;
            }

            // Mixed/Values slabs: read directly from already-fetched `page_slabs` without `get_view`.
            for ro in s_off..e_off {
                let abs_r = page_base + ro as u32;
                let bit_w = ro >> 6;
                let bit_m = 1u64 << (ro & 63);
                let mut prod = 1.0f64;
                for (&(si2, _, _, col), &slab_opt) in cols_spec.iter().zip(&page_slabs) {
                    let Some(slab) = slab_opt else {
                        prod = 0.0;
                        continue;
                    };
                    let v_num = match slab {
                        crate::store::ColSlab::Numbers(ns) => {
                            if (ns.present[bit_w] & bit_m) != 0 {
                                ns.values[ro]
                            } else {
                                0.0
                            }
                        }
                        crate::store::ColSlab::Values(vs) => {
                            if vs.dict_text().is_some() || (vs.present[bit_w] & bit_m) == 0 {
                                0.0
                            } else {
                                match vs.get_val(ro) {
                                    Some(crate::Value::Error(e)) => return Some(FValue::Error(*e)),
                                    Some(crate::Value::Number(n)) => *n,
                                    _ => 0.0,
                                }
                            }
                        }
                        crate::store::ColSlab::Mixed(cs) => match cs.get_cell(ro) {
                            None => 0.0,
                            Some(cell) => {
                                if cell.formula.is_some() {
                                    let k = (si2, abs_r, col);
                                    let fv = if let Some(m) = self.get_memo(k) {
                                        m.scalar()
                                    } else if let Some(pv) = self.parallel_values
                                        && let Some(val) = pv.get(k)
                                    {
                                        val.scalar()
                                    } else {
                                        to_fvalue(&cell.value)
                                    };
                                    match fv {
                                        FValue::Error(e) => return Some(FValue::Error(e)),
                                        FValue::Number(n) => n,
                                        _ => 0.0,
                                    }
                                } else {
                                    match &cell.value {
                                        crate::Value::Error(e) => return Some(FValue::Error(*e)),
                                        crate::Value::Number(n) => *n,
                                        _ => 0.0,
                                    }
                                }
                            }
                        },
                    };
                    prod *= v_num;
                }
                total += prod;
            }
        }
        self.range_reads += len * cols_spec.len();
        Some(FValue::number(total))
    }

    fn visible_row_intervals(
        sheet: &crate::model::Sheet,
        r1: u32,
        r2: u32,
        skip_filtered: bool,
        skip_manual: bool,
    ) -> Vec<(u32, u32)> {
        let use_f = skip_filtered && sheet.hidden_rows.intersects_range(r1, r2);
        let use_u = skip_manual && sheet.hidden_rows_user.intersects_range(r1, r2);
        match (use_f, use_u) {
            (false, false) => vec![(r1, r2)],
            (true, false) => sheet.hidden_rows.complement_in(r1, r2),
            (false, true) => sheet.hidden_rows_user.complement_in(r1, r2),
            (true, true) => {
                let fa = sheet.hidden_rows.complement_in(r1, r2);
                let fb = sheet.hidden_rows_user.complement_in(r1, r2);
                let mut out = Vec::with_capacity(fa.len().min(fb.len()));
                let (mut i, mut j) = (0usize, 0usize);
                while i < fa.len() && j < fb.len() {
                    let lo = fa[i].0.max(fb[j].0);
                    let hi = fa[i].1.min(fb[j].1);
                    if lo <= hi {
                        out.push((lo, hi));
                    }
                    if fa[i].1 < fb[j].1 {
                        i += 1;
                    } else {
                        j += 1;
                    }
                }
                out
            }
        }
    }

    /// Zero-materialization `ColSlab` streaming for `SUBTOTAL` (codes 1..=6, 9, 101..=106, 109)
    /// and `AGGREGATE` (codes 1..=6, 9) using `HiddenIndices::complement_in` visible row intervals
    /// and O(1) `agg_summary()` page summaries on clean non-formula slabs.
    fn try_stream_subtotal_or_aggregate(
        &mut self,
        id: FuncId,
        nodes: &[Node],
        si: usize,
    ) -> Option<FValue> {
        if self.requested.is_some() {
            return None;
        }
        let is_aggregate = id == FuncId::Aggregate;
        let ref_start = if is_aggregate { 2 } else { 1 };
        if nodes.len() <= ref_start {
            return None;
        }
        // Only handle static references/ranges/unions before evaluating code/option args so we never
        // evaluate volatile/side-effecting expressions twice on fallback.
        let mut ref_parts: Vec<&Node> = Vec::with_capacity(nodes.len() - ref_start);
        for n in &nodes[ref_start..] {
            if matches!(n, Node::Union(_)) {
                collect_union_areas(n, &mut ref_parts);
            } else {
                ref_parts.push(n);
            }
        }
        if ref_parts.is_empty()
            || ref_parts.iter().any(|p| {
                !matches!(
                    p,
                    Node::Range(..) | Node::Ref(_) | Node::Name(_) | Node::ScopedName { .. }
                ) || is_3d_ref_node(p)
            })
        {
            return None;
        }
        // Pre-resolve every reference rectangle cleanly before evaluating numeric control args.
        let mut rects: Vec<(usize, u32, u32, u32, u32)> = Vec::with_capacity(ref_parts.len());
        let mut watch_rects: Vec<(usize, i64, i64, i64, i64)> = Vec::new();
        let mut total_cells = 0usize;
        for &part in &ref_parts {
            let rr = self.resolve_range_node(part, si)?;
            if rr.is_3d() || rr.is_ext() || rr.r1() < 0 || rr.c1() < 0 || rr.r2() < rr.r1() || rr.c2() < rr.c1() {
                return None;
            }
            let src_si = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
            let (r1, c1, r2, c2) = (rr.r1() as u32, rr.c1() as u32, rr.r2() as u32, rr.c2() as u32);
            if !matches!(part, Node::Ref(_) | Node::Range(_, _)) {
                watch_rects.push((src_si, rr.r1(), rr.c1(), rr.r2(), rr.c2()));
            }
            total_cells = total_cells.saturating_add(
                ((r2 - r1) as usize + 1).saturating_mul((c2 - c1) as usize + 1),
            );
            rects.push((src_si, r1, c1, r2, c2));
        }
        if total_cells < 64 {
            return None;
        }
        if let Some(watch) = self.deps_watch {
            for (src_si, wr1, wc1, wr2, wc2) in watch_rects {
                watch.record_dynamic_watch((self.cur_sheet, self.cur.0, self.cur.1), src_si, wr1, wc1, wr2, wc2);
            }
        }

        // Evaluate function code (and option for AGGREGATE).
        let fn_val = self.eval_node(&nodes[0], si);
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        if matches!(fn_val, FValue::Array(_) | FValue::Error(_)) {
            return None;
        }
        let fn_num = match fn_val.to_number() {
            Ok(x) if x.is_finite() => x.trunc() as i64,
            _ => return None,
        };
        let (base, skip_filtered, skip_manual, skip_nested, ignore_errors) = if is_aggregate {
            if !(1..=13).contains(&fn_num) {
                return None;
            }
            let opt_val = self.eval_node(&nodes[1], si);
            if self.requested.is_some() {
                return Some(FValue::Error(ErrKind::Ref));
            }
            if matches!(opt_val, FValue::Array(_) | FValue::Error(_)) {
                return None;
            }
            let option = match opt_val.to_number() {
                Ok(x) if x.is_finite() => x.trunc() as i64,
                _ => return None,
            };
            if !(0..=7).contains(&option) {
                return None;
            }
            let skip_hidden = matches!(option, 1 | 3 | 5 | 7);
            let skip_nested = option < 4;
            let ignore_errors = matches!(option, 2 | 3 | 6 | 7);
            (fn_num, skip_hidden, skip_hidden, skip_nested, ignore_errors)
        } else {
            if !((1..=11).contains(&fn_num) || (101..=111).contains(&fn_num)) {
                return None;
            }
            (fn_num % 100, true, fn_num >= 100, true, false)
        };

        let mapped_id = match base {
            1 => FuncId::Average,
            2 => FuncId::Count,
            3 => FuncId::CountA,
            4 => FuncId::Max,
            5 => FuncId::Min,
            6 => FuncId::Product,
            9 => FuncId::Sum,
            _ => return None,
        };

        let mut sum = StreamingSum::default();
        let mut prod = 1.0f64;
        let mut num_count = 0usize;
        let mut non_empty = 0usize;
        let mut min_v = f64::INFINITY;
        let mut max_v = f64::NEG_INFINITY;
        let mut reads = 0usize;
        let is_product = mapped_id == FuncId::Product;
        let need_sum = matches!(mapped_id, FuncId::Sum | FuncId::Average);
        let skip_err_in_agg = ignore_errors || matches!(mapped_id, FuncId::Count | FuncId::CountA);
        let count_errors_in_counta = mapped_id == FuncId::CountA && !ignore_errors;

        for (src_si, r1, c1, r2, c2) in rects {
            let Some((_, _, ur2, uc2)) = self.wb.sheets[src_si].used_bounds() else {
                continue;
            };
            if r1 > ur2 || c1 > uc2 {
                continue;
            }
            let scan_r2 = r2.min(ur2);
            let scan_c2 = c2.min(uc2);
            let intervals =
                Self::visible_row_intervals(&self.wb.sheets[src_si], r1, scan_r2, skip_filtered, skip_manual);
            if intervals.is_empty() {
                continue;
            }
            let check_nested = skip_nested && self.wb.sheets[src_si].cells().has_formulas();

            // Fast delegation to `stream_rect_into_agg` when no nested-subtotal filter, no error
            // ignoring, and not PRODUCT (gets full O(1) `agg_summary` + dirty-row pre-eval).
            if !check_nested && !ignore_errors && !is_product {
                for (va, vb) in intervals {
                    let mut arg_err = None;
                    if !self.stream_rect_into_agg(
                        mapped_id,
                        src_si,
                        va,
                        c1,
                        vb,
                        scan_c2,
                        &mut sum,
                        &mut num_count,
                        &mut non_empty,
                        &mut min_v,
                        &mut max_v,
                        &mut arg_err,
                        &mut reads,
                    ) {
                        if self.requested.is_some() {
                            return Some(FValue::Error(ErrKind::Ref));
                        }
                        return None;
                    }
                    if let Some((_, e)) = arg_err {
                        self.range_reads += reads;
                        return Some(FValue::Error(e));
                    }
                }
                continue;
            }

            // Multi-column SUM/AVERAGE/PRODUCT must preserve row-major order.
            if c1 != scan_c2 && (need_sum || is_product) {
                for (va, vb) in intervals {
                    let mut row_items: Vec<(u32, u32, FValue)> = Vec::new();
                    {
                        let sheet = &self.wb.sheets[src_si];
                        for (i, (pos, view)) in sheet.iter_rect_views((va, c1, vb, scan_c2)).enumerate() {
                            if (i & 8191) == 8191 && self.check_abort() {
                                return None;
                            }
                            let val = match view {
                                crate::store::CellView::Number(n) => FValue::Number(n),
                                crate::store::CellView::Value(v) => to_fvalue(v),
                                crate::store::CellView::Cell(cell) => {
                                    if let Some(src) = cell.formula.as_deref() {
                                        if check_nested
                                            && contains_summary(self.wb, src_si, src, pos.row, pos.col)
                                        {
                                            continue;
                                        }
                                        let k = (src_si, pos.row, pos.col);
                                        if let Some(m) = self.get_memo(k) {
                                            m.scalar()
                                        } else if let Some(pv) = self.parallel_values
                                            && let Some(v) = pv.get(k)
                                        {
                                            v.scalar()
                                        } else if let Some(br) = self.batch_results
                                            && let Some(v) = br.get(k)
                                        {
                                            v.scalar()
                                        } else if self.outside_scope(k)
                                            && !callable_cache_candidate(&cell.value)
                                        {
                                            to_fvalue(&cell.value)
                                        } else {
                                            return None;
                                        }
                                    } else {
                                        to_fvalue(&cell.value)
                                    }
                                }
                            };
                            row_items.push((pos.row, pos.col, val));
                        }
                    }
                    for (_, _, val) in row_items {
                        match val {
                            FValue::Number(n) => {
                                num_count += 1;
                                non_empty += 1;
                                if need_sum {
                                    sum.push(n);
                                } else {
                                    prod *= n;
                                }
                            }
                            FValue::Error(e) => {
                                if !ignore_errors {
                                    self.range_reads += reads;
                                    return Some(FValue::Error(e));
                                }
                            }
                            FValue::Empty => {}
                            _ => {
                                non_empty += 1;
                            }
                        }
                    }
                    reads += ((vb - va) as usize + 1) * ((scan_c2 - c1) as usize + 1);
                }
                continue;
            }

            // Single-column (or order-independent COUNT/COUNTA/MIN/MAX) columnar `ColSlab` streaming.
            let has_scope =
                self.use_cached_cells || self.fast_scope.is_some() || self.scope.is_some();
            let mut arg_earliest_err: Option<((u32, u32), ErrKind)> = None;

            for col in c1..=scan_c2 {
                let mut owned_dirty_rows: Vec<u32> = Vec::new();
                let dirty_rows: &[u32] = if self.use_cached_cells {
                    &[]
                } else if let Some(fs) = self.fast_scope {
                    fs.dirty_rows_in_col(src_si, col, r1, scan_r2)
                } else if let Some(scope) = self.scope {
                    owned_dirty_rows.extend(
                        scope
                            .iter()
                            .filter(|&&(s, r, c)| s == src_si && c == col && r >= r1 && r <= scan_r2)
                            .map(|&(_, r, _)| r),
                    );
                    owned_dirty_rows.sort_unstable();
                    &owned_dirty_rows
                } else {
                    &[]
                };
                if has_scope && !dirty_rows.is_empty() {
                    for &abs_row in dirty_rows {
                        let k = (src_si, abs_row, col);
                        let Some(src) = self.wb.sheets[src_si].formula_arc_of(abs_row, col) else {
                            continue;
                        };
                        if check_nested && contains_summary(self.wb, src_si, &src, abs_row, col) {
                            continue;
                        }
                        if self.has_memo(k)
                            || self.parallel_values.is_some_and(|pv| pv.get(k).is_some())
                            || self.batch_results.is_some_and(|br| br.get(k).is_some())
                        {
                            continue;
                        }
                        if self.has_visiting(k) {
                            return None;
                        }
                        let _ = self.cell_value(src_si, abs_row, col);
                        if self.requested.is_some() {
                            return Some(FValue::Error(ErrKind::Ref));
                        }
                        if self.aborted || !self.has_memo(k) {
                            return None;
                        }
                    }
                }

                let mut agg_cursor = self.parallel_values.map(|pv| pv.col_cursor(src_si, col, r1));
                let mut dirty_idx = 0usize;
                let mut pages_visited = 0usize;

                for &(va, vb) in &intervals {
                    let p_lo = va / crate::store::PAGE_ROWS;
                    let p_hi = vb / crate::store::PAGE_ROWS;
                    for pi in p_lo..=p_hi {
                        if (pages_visited & 31) == 31 && self.check_abort() {
                            return None;
                        }
                        pages_visited += 1;
                        let Some(page) = self.wb.sheets[src_si].cells().page(pi) else {
                            continue;
                        };
                        let Some(slab_arc) = page.cols.get(col) else {
                            continue;
                        };
                        let slab = slab_arc.as_ref();
                        let page_base = pi * crate::store::PAGE_ROWS;
                        let s_off = va.saturating_sub(page_base) as usize;
                        let e_off =
                            ((vb - page_base) as usize + 1).min(slab.len());
                        if s_off >= e_off {
                            continue;
                        }
                        let span = e_off - s_off;
                        let full_slab = s_off == 0 && e_off == slab.len();
                        let is_mixed_with_formulas = matches!(
                            slab,
                            crate::store::ColSlab::Mixed(cs) if cs.has_formula_in(s_off, e_off)
                        );
                        let lo_abs = page_base + s_off as u32;
                        let hi_abs = page_base + e_off as u32;
                        while dirty_idx < dirty_rows.len() && dirty_rows[dirty_idx] < lo_abs {
                            dirty_idx += 1;
                        }
                        let page_has_dirty =
                            dirty_idx < dirty_rows.len() && dirty_rows[dirty_idx] < hi_abs;
                        let slab_uses_cached_only =
                            !is_mixed_with_formulas || (has_scope && !page_has_dirty);

                        // O(1) `agg_summary()` fast path on full clean non-formula slabs (Numbers/Values,
                        // or formula-free Mixed), even when `check_nested == true`!
                        if full_slab
                            && !is_product
                            && !is_mixed_with_formulas
                            && let Some(agg) = slab.agg_summary()
                            && !agg.has_callable_cache
                            && (!ignore_errors || agg.first_err.is_none())
                        {
                            let can_fold = if !need_sum {
                                true
                            } else if !skip_err_in_agg && agg.first_err.is_some() {
                                true
                            } else {
                                sum.push_slab(agg)
                            };
                            if can_fold {
                                if !skip_err_in_agg
                                    && let Some((err_ro, e)) = agg.first_err
                                {
                                    let pos = (page_base + u32::from(err_ro), col);
                                    if arg_earliest_err.is_none_or(|(prev, _)| pos < prev) {
                                        arg_earliest_err = Some((pos, e));
                                    }
                                }
                                non_empty += usize::from(agg.non_empty);
                                num_count += usize::from(agg.num_count);
                                if agg.min_v < min_v {
                                    min_v = agg.min_v;
                                }
                                if agg.max_v > max_v {
                                    max_v = agg.max_v;
                                }
                                continue;
                            }
                        }

                        match slab {
                            crate::store::ColSlab::Numbers(ns) => {
                                if mapped_id == FuncId::CountA {
                                    non_empty += crate::store::NumberSlab::present_count_in(
                                        &ns.present,
                                        s_off,
                                        span,
                                    );
                                } else if mapped_id == FuncId::Count {
                                    num_count += crate::store::NumberSlab::present_count_in(
                                        &ns.present,
                                        s_off,
                                        span,
                                    );
                                } else if crate::store::NumberSlab::all_present_in(
                                    &ns.present,
                                    s_off,
                                    span,
                                ) {
                                    non_empty += span;
                                    num_count += span;
                                    let slice = &ns.values[s_off..e_off];
                                    match mapped_id {
                                        FuncId::Sum | FuncId::Average => {
                                            if sum.exact_ok {
                                                for &n in slice {
                                                    sum.push(n);
                                                }
                                            } else {
                                                sum.extend(slice);
                                            }
                                        }
                                        FuncId::Max => {
                                            max_v = max_v.max(max_f64_4way(slice));
                                        }
                                        FuncId::Min => {
                                            min_v = min_v.min(min_f64_4way(slice));
                                        }
                                        FuncId::Product => {
                                            for &n in slice {
                                                prod *= n;
                                            }
                                        }
                                        _ => {}
                                    }
                                } else {
                                    let start_w = s_off >> 6;
                                    let end_w = (e_off - 1) >> 6;
                                    for w in start_w..=end_w {
                                        let mut bits = ns.present[w];
                                        if w == start_w {
                                            bits &= !0u64 << (s_off & 63);
                                        }
                                        if w == end_w && ((e_off - 1) & 63) < 63 {
                                            bits &= (1u64 << (((e_off - 1) & 63) + 1)) - 1;
                                        }
                                        while bits != 0 {
                                            let tz = bits.trailing_zeros() as usize;
                                            bits &= bits - 1;
                                            let n = ns.values[(w << 6) + tz];
                                            non_empty += 1;
                                            num_count += 1;
                                            if need_sum {
                                                sum.push(n);
                                            } else if is_product {
                                                prod *= n;
                                            } else {
                                                min_v = min_v.min(n);
                                                max_v = max_v.max(n);
                                            }
                                        }
                                    }
                                }
                            }
                            crate::store::ColSlab::Values(vs) => {
                                if vs.dict_text().is_some() {
                                    if mapped_id == FuncId::CountA {
                                        non_empty += crate::store::NumberSlab::present_count_in(
                                            &vs.present,
                                            s_off,
                                            span,
                                        );
                                    }
                                } else {
                                    vs.for_each_occupied_in(s_off, e_off, |ro, val| match val {
                                        crate::Value::Empty => {}
                                        crate::Value::Number(n) => {
                                            non_empty += 1;
                                            num_count += 1;
                                            if need_sum {
                                                sum.push(*n);
                                            } else if is_product {
                                                prod *= *n;
                                            } else {
                                                min_v = min_v.min(*n);
                                                max_v = max_v.max(*n);
                                            }
                                        }
                                        crate::Value::Error(e) => {
                                            if count_errors_in_counta {
                                                non_empty += 1;
                                            } else if !skip_err_in_agg {
                                                let pos = (page_base + ro as u32, col);
                                                if arg_earliest_err.is_none_or(|(prev, _)| pos < prev) {
                                                    arg_earliest_err = Some((pos, *e));
                                                }
                                            }
                                        }
                                        _ => {
                                            non_empty += 1;
                                        }
                                    });
                                }
                            }
                            crate::store::ColSlab::Mixed(cs) => {
                                if cs
                                    .try_for_each_occupied_in(s_off, e_off, |ro, cell| {
                                        let abs_row = page_base + ro as u32;
                                        let fv = if let Some(src) = cell.formula.as_deref() {
                                            if check_nested
                                                && contains_summary(self.wb, src_si, src, abs_row, col)
                                            {
                                                return Ok(());
                                            }
                                            if slab_uses_cached_only {
                                                if callable_cache_candidate(&cell.value) {
                                                    return Err(());
                                                }
                                                to_fvalue(&cell.value)
                                            } else {
                                                let k = (src_si, abs_row, col);
                                                if let Some(m) = self.get_memo(k) {
                                                    m.scalar()
                                                } else if let Some(val) = agg_cursor
                                                    .as_mut()
                                                    .and_then(|cur| cur.get(abs_row))
                                                {
                                                    val.scalar()
                                                } else if let Some(br) = self.batch_results
                                                    && let Some(val) = br.get(k)
                                                {
                                                    val.scalar()
                                                } else if self.outside_scope(k)
                                                    && !callable_cache_candidate(&cell.value)
                                                {
                                                    to_fvalue(&cell.value)
                                                } else {
                                                    return Err(());
                                                }
                                            }
                                        } else {
                                            to_fvalue(&cell.value)
                                        };
                                        match fv {
                                            FValue::Empty => {}
                                            FValue::Number(n) => {
                                                non_empty += 1;
                                                num_count += 1;
                                                if need_sum {
                                                    sum.push(n);
                                                } else if is_product {
                                                    prod *= n;
                                                } else {
                                                    min_v = min_v.min(n);
                                                    max_v = max_v.max(n);
                                                }
                                            }
                                            FValue::Error(e) => {
                                                if count_errors_in_counta {
                                                    non_empty += 1;
                                                } else if !skip_err_in_agg {
                                                    let pos = (abs_row, col);
                                                    if arg_earliest_err
                                                        .is_none_or(|(prev, _)| pos < prev)
                                                    {
                                                        arg_earliest_err = Some((pos, e));
                                                    }
                                                }
                                            }
                                            _ => {
                                                non_empty += 1;
                                            }
                                        }
                                        Ok(())
                                    })
                                    .is_err()
                                {
                                    return None;
                                }
                            }
                        }
                    }
                    reads += (vb - va) as usize + 1;
                }
            }

            if let Some((_, e)) = arg_earliest_err {
                self.range_reads += reads;
                return Some(FValue::Error(e));
            }
        }

        self.range_reads += reads;
        if is_product {
            Some(FValue::number(if num_count == 0 { 0.0 } else { prod }))
        } else {
            Some(Self::finish_streamed_agg(
                mapped_id,
                sum,
                num_count,
                non_empty,
                min_v,
                max_v,
                None,
            ))
        }
    }

    /// Fast O(log K) expanding-prefix evaluator for cumulative `COUNTIF($A$2:A2, A2)`,
    /// `COUNTBLANK($A$2:A2)`, and `SUMIF($A$2:A2, A2, $B$2:B2)` formulas.
    ///
    /// Instead of building a fresh `SharedCondColumn` (or materializing a growing slice) for
    /// every row `r2 = r1, r1+1, ..., r1+N`, builds ONE `SharedCondColumn` anchored at `(si, r1, col)`
    /// up to `col_max_row`, then answers every prefix `r1..=r2` via binary search over sorted row offsets
    /// (plus lazily cached per-key running sums for `SUMIF`).
    fn try_eval_expanding_single_if(
        &mut self,
        id: FuncId,
        si: usize,
        rr: &ResolvedRange<'_>,
        sum_spec: Option<RangeKey>,
        crit: &conditional_index::CondCrit,
        crit_key: &CritCacheKey,
    ) -> Option<FValue> {
        use conditional_index::CondCritKind;
        if self.requested.is_some() || rr.a_row < 0 || rr.a_col < 0 {
            return None;
        }
        if rr.a_col != rr.b_col || rr.a_row > rr.b_row {
            return None;
        }
        let r1 = rr.a_row;
        let r2 = rr.b_row;
        let col = rr.a_col;
        let anchor_key = (si, r1, col);
        // Require at least two distinct end rows on the same `(si, r1, col)` anchor so a
        // standalone small formula like `=COUNTIF($A$2:A5, "x")` never scans a 50k-row column.
        match self.expanding_cond_ends.get(&anchor_key).copied() {
            Some(None) => {} // Already confirmed expanding!
            Some(Some(prev_r2)) if prev_r2 != r2 => {
                self.expanding_cond_ends.insert(anchor_key, None);
            }
            Some(Some(_)) => return None,
            None => {
                if self.expanding_cond_ends.len() >= 1024 {
                    self.expanding_cond_ends.clear();
                }
                self.expanding_cond_ends.insert(anchor_key, Some(r2));
                return None;
            }
        }

        // Validate sum_spec alignment when SUMIF has an explicit sum_range.
        let sum_anchor: Option<(usize, i64, i64)> = if id == FuncId::SumIf {
            match sum_spec {
                Some((s_si, sr1, sc1, sr2, sc2)) => {
                    if sc1 != sc2 || sr1 < 0 || sc1 < 0 || (sr2 - sr1) != (r2 - r1) {
                        return None;
                    }
                    Some((s_si, sr1, sc1))
                }
                None => Some((si, r1, col)),
            }
        } else {
            None
        };

        // Determine the full column end row covering all active data in the anchored column(s).
        let mut max_span = (self.col_max_row(si, col as u32) as i64 - r1).max(0);
        if let Some((s_si, sr1, sc1)) = sum_anchor
            && (s_si, sr1, sc1) != (si, r1, col)
        {
            max_span = max_span.max((self.col_max_row(s_si, sc1 as u32) as i64 - sr1).max(0));
        }
        // Only engage the full-column expanding index when the column is tall enough to pay off.
        if max_span < 64 {
            return None;
        }
        let full_r2 = (r1 + max_span).min(1_048_575);
        if !self.col_range_ready_for_expanding_cond(si, r1, full_r2, col) {
            return None;
        }
        let full_cond_gk = self.grid_key_coords(si, r1, col, full_r2, col)?;
        let full_val_gk = if let Some((s_si, sr1, sc1)) = sum_anchor {
            if (s_si, sr1, sc1) == (si, r1, col) {
                Some(full_cond_gk)
            } else {
                let full_sr2 = (sr1 + (full_cond_gk.3 - full_cond_gk.1)).min(1_048_575);
                if (full_sr2 - sr1) != (full_cond_gk.3 - full_cond_gk.1) {
                    return None;
                }
                if !self.col_range_ready_for_expanding_cond(s_si, sr1, full_sr2, sc1) {
                    return None;
                }
                Some(self.grid_key_coords(s_si, sr1, sc1, full_sr2, sc1)?)
            }
        } else {
            None
        };

        let cond_sc = self.shared_cond_col_internal(full_cond_gk)?;
        let req_len = (r2 - r1 + 1) as usize;
        let max_off = (r2 - r1) as u32;
        let tail_empty = req_len.saturating_sub(cond_sc.len);

        if matches!(id, FuncId::CountIf | FuncId::CountBlank) {
            if id == FuncId::CountBlank || matches!(crit.kind, CondCritKind::BlankOrEmptyStr) {
                if !cond_sc.has_empty && !cond_sc.has_non_num {
                    return Some(FValue::number(tail_empty as f64));
                }
                let dict = cond_sc.typed_dict()?;
                let empty_cells = dict
                    .get(&lookup_cache::CondKey::Empty)
                    .map_or(0, |v| v.partition_point(|&ro| ro <= max_off))
                    + tail_empty;
                let empty_str_key = lookup_cache::CondKey::Text("".into());
                let empty_strs = dict
                    .get(&empty_str_key)
                    .map_or(0, |v| v.partition_point(|&ro| ro <= max_off));
                return Some(FValue::number((empty_cells + empty_strs) as f64));
            }
            return match &crit.kind {
                CondCritKind::EmptyOnly => {
                    if !cond_sc.has_empty {
                        return Some(FValue::number(tail_empty as f64));
                    }
                    let dict = cond_sc.typed_dict()?;
                    let n = dict
                        .get(&lookup_cache::CondKey::Empty)
                        .map_or(0, |v| v.partition_point(|&ro| ro <= max_off))
                        + tail_empty;
                    Some(FValue::number(n as f64))
                }
                CondCritKind::NonEmpty => {
                    if !cond_sc.has_empty {
                        return Some(FValue::number(req_len.saturating_sub(tail_empty) as f64));
                    }
                    let dict = cond_sc.typed_dict()?;
                    let empty_cells = dict
                        .get(&lookup_cache::CondKey::Empty)
                        .map_or(0, |v| v.partition_point(|&ro| ro <= max_off))
                        + tail_empty;
                    Some(FValue::number(req_len.saturating_sub(empty_cells) as f64))
                }
                CondCritKind::Never => Some(FValue::number(0.0)),
                CondCritKind::Number { op, val } if matches!(*op, "=" | "<>") => {
                    if !val.is_finite()
                        || cond_sc.has_coerced_non_strict
                        || (cond_sc.has_non_num && cond_sc.has_non_coerced_text)
                    {
                        return None;
                    }
                    let sorted = cond_sc.sorted_nums()?;
                    let target = if *val == 0.0 { 0.0 } else { *val };
                    let lo = sorted.partition_point(|&(v, _)| v < target);
                    let hi = sorted.partition_point(|&(v, _)| v <= target);
                    let eq_cnt = sorted[lo..hi].partition_point(|&(_, ro)| ro <= max_off);
                    let cnt = if *op == "=" {
                        eq_cnt
                    } else {
                        req_len.saturating_sub(eq_cnt)
                    };
                    Some(FValue::number(cnt as f64))
                }
                CondCritKind::Text {
                    op: "=",
                    lower,
                    wild: false,
                } if !lower.is_empty() => {
                    if !cond_sc.has_non_num && !cond_sc.has_coerced_non_strict {
                        return Some(FValue::number(0.0));
                    }
                    let collated = cond_sc.collated_text_rows()?;
                    let n = collated
                        .get(lower)
                        .map_or(0, |rows| rows.partition_point(|&ro| ro <= max_off));
                    Some(FValue::number(n as f64))
                }
                CondCritKind::ExactBool { op: "=", val } => {
                    if !cond_sc.has_bool {
                        return Some(FValue::number(0.0));
                    }
                    let dict = cond_sc.typed_dict()?;
                    let n = dict
                        .get(&lookup_cache::CondKey::Bool(*val))
                        .map_or(0, |rows| rows.partition_point(|&ro| ro <= max_off));
                    Some(FValue::number(n as f64))
                }
                CondCritKind::ExactError { op: "=", err } => {
                    if !cond_sc.has_error {
                        return Some(FValue::number(0.0));
                    }
                    let dict = cond_sc.typed_dict()?;
                    let n = dict
                        .get(&lookup_cache::CondKey::Error(*err))
                        .map_or(0, |rows| rows.partition_point(|&ro| ro <= max_off));
                    Some(FValue::number(n as f64))
                }
                _ => None,
            };
        }

        // Expanding SUMIF for exact equality criteria (`=num`, `=text`, `=bool`, `=err`).
        let full_val_gk = full_val_gk?;
        let val_sc = if full_val_gk == full_cond_gk {
            cond_sc.clone()
        } else {
            self.shared_cond_col_internal(full_val_gk)?
        };
        if val_sc.has_error || val_sc.has_non_finite {
            return None;
        }

        // Helper to answer prefix sum for a sorted slice of matching row offsets `rows[..cnt]`.
        fn eval_rows_prefix_sum<F: FnMut(usize) -> u32>(
            this: &mut Calc<'_>,
            cond_sc: &lookup_cache::SharedCondColumn,
            val_sc: &lookup_cache::SharedCondColumn,
            full_cond_gk: RangeKey,
            full_val_gk: RangeKey,
            crit_key: &CritCacheKey,
            rows_len: usize,
            cnt: usize,
            mut row_at: F,
            check_non_empty: bool,
        ) -> FValue {
            if cnt == 0 {
                return FValue::number(0.0);
            }
            if cnt <= 32 {
                let mut sum = 0.0f64;
                for i in 0..cnt {
                    let ro = row_at(i) as usize;
                    if check_non_empty && !cond_sc.is_non_empty_at(ro) {
                        continue;
                    }
                    sum += val_sc.strict_number_at(ro);
                }
                return FValue::number(sum);
            }
            let pkey = (full_cond_gk, full_val_gk, crit_key.clone());
            if let Some(pref) = this.expanding_sumif_prefixes.get(&pkey) {
                return FValue::number(pref[cnt - 1]);
            }
            if this.expanding_sumif_floats + rows_len > 1_048_576
                || this.expanding_sumif_prefixes.len() >= 16_384
            {
                this.expanding_sumif_prefixes.clear();
                this.expanding_sumif_floats = 0;
            }
            let mut pref = Vec::with_capacity(rows_len);
            let mut acc = 0.0f64;
            for i in 0..rows_len {
                let ro = row_at(i) as usize;
                if !check_non_empty || cond_sc.is_non_empty_at(ro) {
                    acc += val_sc.strict_number_at(ro);
                }
                pref.push(acc);
            }
            let ans = pref[cnt - 1];
            this.expanding_sumif_floats += pref.len();
            this.expanding_sumif_prefixes.insert(pkey, pref);
            FValue::number(ans)
        }

        if let CondCritKind::Number { op: "=", val: target } = crit.kind
            && target.is_finite()
            && !cond_sc.has_coerced_non_strict
            && (!cond_sc.has_non_num || !cond_sc.has_non_coerced_text)
            && let Some(sorted) = cond_sc.sorted_nums()
        {
            let target = if target == 0.0 { 0.0 } else { target };
            let lo = sorted.partition_point(|&(v, _)| v < target);
            let hi = sorted.partition_point(|&(v, _)| v <= target);
            let slice = &sorted[lo..hi];
            let cnt = slice.partition_point(|&(_, ro)| ro <= max_off);
            let check_non_empty = target == 0.0 && cond_sc.has_empty;
            return Some(eval_rows_prefix_sum(
                self,
                &cond_sc,
                &val_sc,
                full_cond_gk,
                full_val_gk,
                crit_key,
                slice.len(),
                cnt,
                |i| slice[i].1,
                check_non_empty,
            ));
        }

        let typed_key = match &crit.kind {
            CondCritKind::Text {
                op: "=",
                lower,
                wild: false,
            } if !lower.is_empty() => Some(lookup_cache::CondKey::Text(lower.clone())),
            CondCritKind::ExactBool { op: "=", val } => Some(lookup_cache::CondKey::Bool(*val)),
            CondCritKind::ExactError { op: "=", err } => Some(lookup_cache::CondKey::Error(*err)),
            _ => None,
        };
        if let Some(ck) = typed_key {
            if !cond_sc.has_non_num && !cond_sc.has_coerced_non_strict && !cond_sc.has_error {
                return Some(FValue::number(0.0));
            }
            if let Some(dict) = cond_sc.typed_dict() {
                let rows = match &ck {
                    lookup_cache::CondKey::Text(text) => cond_sc.collated_text_rows()?.get(text),
                    _ => dict.get(&ck).map(std::sync::Arc::as_ref),
                };
                let Some(rows) = rows else {
                    return Some(FValue::number(0.0));
                };
                let cnt = rows.partition_point(|&ro| ro <= max_off);
                return Some(eval_rows_prefix_sum(
                    self,
                    &cond_sc,
                    &val_sc,
                    full_cond_gk,
                    full_val_gk,
                    crit_key,
                    rows.len(),
                    cnt,
                    |i| rows[i],
                    false,
                ));
            }
        }
        None
    }

    /// Returns `true` iff every cell in `(si, r1..=r2, col)` can be safely indexed up front
    /// without triggering forward-reference cycles on unevaluated in-scope formulas.
    fn col_range_ready_for_expanding_cond(&mut self, si: usize, r1: i64, r2: i64, col: i64) -> bool {
        let key = (si, r1, r2, col);
        if let Some(&ready) = self.expanding_cond_ready.get(&key) {
            return ready;
        }
        let Some(sheet) = self.wb.sheets.get(si) else {
            return false;
        };
        let mut ready = true;
        for p in sheet.cf_pages((r1 as u32, col as u32, r2 as u32, col as u32)) {
            let crate::store::ColSlab::Mixed(cs) = p.cells.as_ref() else {
                continue;
            };
            if !cs.has_formula_in(p.start, p.end) {
                continue;
            }
            let base = p.page * crate::store::PAGE_ROWS;
            if cs
                .try_for_each_occupied_in(p.start, p.end, |ro, cell| {
                    if cell.formula.is_some() {
                        let k = (si, base + ro as u32, col as u32);
                        let ok = self.has_memo(k)
                            || self.parallel_values.is_some_and(|pv| pv.is_ready(k))
                            || (self.outside_scope(k) && !callable_cache_candidate(&cell.value));
                        if !ok {
                            return Err(());
                        }
                    }
                    Ok(())
                })
                .is_err()
            {
                ready = false;
                break;
            }
        }
        if self.expanding_cond_ready.len() >= 128 {
            self.expanding_cond_ready.clear();
        }
        self.expanding_cond_ready.insert(key, ready);
        ready
    }

    /// Fast O(log k) subrange exact lookup for expanding/sliding vertical lookups such as
    /// `=XLOOKUP(A2, $A$1:A1, $B$1:B1, "NEW", 0, -1)`, `=VLOOKUP(A2, $A$1:B1, 2, FALSE)`,
    /// and `=MATCH(A2, $A$1:A1, 0)`.
    ///
    /// After observing two distinct `(r1, r2)` spans on the same `(si, col)`, promotes to a single
    /// shared full-column `LookupMap` over `0..=col_max_row` (when all formulas in the column are
    /// ready, avoiding cycles) and answers every subrange query via binary search on `Positions`.
    fn try_expanding_exact_lookup(
        &mut self,
        si: usize,
        r1: i64,
        col: i64,
        r2: i64,
        key: &FValue,
        legacy: bool,
        reverse: bool,
    ) -> Option<Option<usize>> {
        if r1 < 0 || col < 0 || r2 < r1 || r2 > 1_048_575 {
            return None;
        }
        let col_key = (si, col);
        match self.expanding_lookup_ranges.get(&col_key).copied() {
            Some(None) => {}
            Some(Some(prev)) if prev != (r1, r2) => {
                self.expanding_lookup_ranges.insert(col_key, None);
            }
            Some(Some(_)) => return None,
            None => {
                if self.expanding_lookup_ranges.len() >= 1024 {
                    self.expanding_lookup_ranges.clear();
                }
                self.expanding_lookup_ranges.insert(col_key, Some((r1, r2)));
                return None;
            }
        }
        let cm = self.col_max_row(si, col as u32) as i64;
        if cm < 64 {
            return None;
        }
        let full_r2 = cm.min(1_048_575);
        if !self.col_range_ready_for_expanding_cond(si, 0, full_r2, col) {
            return None;
        }
        let ix = self.lookup_hash_coords(si, 0, col, full_r2, col, true);
        if self.requested.is_some() || self.aborted {
            return None;
        }
        if r1 > full_r2 {
            if !legacy && matches!(key, FValue::Empty) {
                return Some(Some(if reverse { (r2 - r1) as usize } else { 0 }));
            }
            return Some(None);
        }
        let min_pos = r1 as u32;
        let max_pos = r2.min(full_r2) as u32;
        if legacy {
            return Some(
                ix.get_legacy_in_range(key, min_pos, max_pos, reverse)
                    .map(|abs| abs - r1 as usize),
            );
        }
        if matches!(key, FValue::Empty) {
            if reverse && r2 > full_r2 {
                return Some(Some((r2 - r1) as usize));
            }
            let Some((first_b, last_b)) = ix.get_empty_bounds() else {
                // Zero blank cells inside `0..=full_r2`
                if !reverse && r2 > full_r2 {
                    return Some(Some((full_r2 + 1 - r1) as usize));
                }
                return Some(None);
            };
            let fb = first_b as u32;
            let lb = last_b as u32;
            if max_pos < fb || min_pos > lb {
                if !reverse && r2 > full_r2 {
                    return Some(Some((full_r2 + 1 - r1) as usize));
                }
                return Some(None);
            }
            if !reverse && fb >= min_pos && fb <= max_pos {
                return Some(Some((fb - min_pos) as usize));
            }
            if reverse && lb >= min_pos && lb <= max_pos {
                return Some(Some((lb - min_pos) as usize));
            }
            let sh = &self.wb.sheets[si];
            let lo = min_pos.max(fb);
            let hi = max_pos.min(lb);
            if reverse {
                for row in (lo..=hi).rev() {
                    let blank = match sh.get_view(row, col as u32) {
                        None => true,
                        Some(cv) => !cv.has_formula() && matches!(cv.value().as_ref(), crate::Value::Empty),
                    };
                    if blank {
                        return Some(Some((row - min_pos) as usize));
                    }
                }
                return Some(None);
            } else {
                for row in lo..=hi {
                    let blank = match sh.get_view(row, col as u32) {
                        None => true,
                        Some(cv) => !cv.has_formula() && matches!(cv.value().as_ref(), crate::Value::Empty),
                    };
                    if blank {
                        return Some(Some((row - min_pos) as usize));
                    }
                }
                if r2 > full_r2 {
                    return Some(Some((full_r2 + 1 - r1) as usize));
                }
                return Some(None);
            }
        }
        ix.get_modern_in_range(key, min_pos, max_pos, reverse)
            .map(|hit| hit.map(|abs| abs - r1 as usize))
    }

    /// Extract concat or single-column transform terms & effective row height for
    /// `A:A&B:B`, `A1:A100&"-"&B1:B100`, `TRIM(A:A)`, `UPPER(A:A)&"-"&LEFT(B:B,3)`, etc.
    /// used by `XLOOKUP`, `XMATCH`, and `MATCH(..., 0)`.
    fn try_extract_concat_lookup_terms(
        &mut self,
        node: &Node,
        si: usize,
    ) -> Option<(Vec<ExprColTerm>, usize, usize)> {
        let mut terms = Vec::new();
        if !self.collect_concat_terms(node, si, &mut terms) {
            return None;
        }
        let ok_shape = terms.len() >= 2
            || (terms.len() == 1 && matches!(terms[0], ExprColTerm::Transformed(..)));
        if !ok_shape {
            return None;
        }
        let mut orig_len = 1usize;
        let mut has_multi_row = false;
        for t in &terms {
            if let Some((_, r1, _, r2, _)) = t.range_key() {
                let th = (r2 - r1 + 1) as usize;
                if th > 1 {
                    if has_multi_row && orig_len != th {
                        return None;
                    }
                    has_multi_row = true;
                    orig_len = th;
                }
            }
        }
        if !has_multi_row {
            return None;
        }
        let mut max_off: usize = 0;
        for t in &terms {
            if let Some((t_si, r1, c1, r2, _)) = t.range_key()
                && r2 > r1
            {
                let cm = self.col_max_row(t_si, c1 as u32) as i64;
                if cm >= r1 {
                    max_off = max_off.max((cm.min(r2) - r1) as usize);
                }
            }
        }
        // Keep 1 prototype blank row past `max_off` so blank-row keys (`""`, `"-"`, `0`) still match.
        let eff_len = (max_off + 2).min(orig_len).max(1);
        Some((terms, orig_len, eff_len))
    }

    /// Structural extraction (zero speculative eval before shape validation) for boolean
    /// multiplication lookup predicates: `(A:A=x)*(B:B=y)`, `--(A:A=x)`, `(A:A=x)*(B:B>10)`,
    /// and single comparisons `A:A=x` (used by `XLOOKUP`, `XMATCH`, `MATCH(...,0)`, `LOOKUP(1,0/...)`).
    fn try_extract_bool_mul_preds(
        &mut self,
        node: &Node,
        si: usize,
    ) -> Option<XLookupBoolMulSource> {
        struct RawPred<'n> {
            si: usize,
            r1: i64,
            r2: i64,
            col: i64,
            op: BoolPredOp,
            rhs: &'n Node,
        }

        fn resolve_local_1col(calc: &Calc<'_>, node: &Node, si: usize) -> Option<(usize, i64, i64, i64)> {
            let rr = calc.resolve_range_node(node, si)?;
            if rr.is_ext() || rr.sheet2.is_some() {
                return None;
            }
            let t_si = calc.sheet_index(rr.sheet.as_deref(), si).ok()?;
            let (r1, c1, r2, c2) = (rr.r1(), rr.c1(), rr.r2(), rr.c2());
            if r1 < 0 || c1 < 0 || c1 != c2 || r2 <= r1 {
                return None;
            }
            Some((t_si, r1, r2, c1))
        }

        fn is_multi_cell_ref(calc: &Calc<'_>, node: &Node, si: usize) -> bool {
            if let Some(rr) = calc.resolve_range_node(node, si) {
                rr.r2() > rr.r1() || rr.c2() > rr.c1()
            } else {
                false
            }
        }

        fn collect_raw<'n>(
            calc: &Calc<'_>,
            node: &'n Node,
            si: usize,
            out: &mut Vec<RawPred<'n>>,
            numeric_01: &mut bool,
        ) -> bool {
            match node {
                Node::Unary(true, inner) => {
                    if let Node::Unary(true, inner2) = inner.as_ref() {
                        *numeric_01 = true;
                        collect_raw(calc, inner2, si, out, numeric_01)
                    } else {
                        false
                    }
                }
                Node::Binary(BinOp::Mul, l, r) => {
                    *numeric_01 = true;
                    collect_raw(calc, l, si, out, numeric_01)
                        && collect_raw(calc, r, si, out, numeric_01)
                }
                Node::Func(f, items)
                    if f.id() == FuncId::InternalBinChain
                        && items.len() >= 3
                        && items.len() % 2 == 1 =>
                {
                    *numeric_01 = true;
                    if !collect_raw(calc, &items[0], si, out, numeric_01) {
                        return false;
                    }
                    let mut i = 1usize;
                    while i + 1 < items.len() {
                        if binop_from_node(&items[i]) != Some(BinOp::Mul) {
                            return false;
                        }
                        if !collect_raw(calc, &items[i + 1], si, out, numeric_01) {
                            return false;
                        }
                        i += 2;
                    }
                    true
                }
                Node::Binary(op, l, r) => {
                    let Some(pred_op) = BoolPredOp::from_binop(*op) else {
                        return false;
                    };
                    if let Some((t_si, r1, r2, col)) = resolve_local_1col(calc, l, si) {
                        if is_multi_cell_ref(calc, r, si) {
                            return false;
                        }
                        out.push(RawPred {
                            si: t_si,
                            r1,
                            r2,
                            col,
                            op: pred_op,
                            rhs: r,
                        });
                        true
                    } else if let Some((t_si, r1, r2, col)) = resolve_local_1col(calc, r, si) {
                        if is_multi_cell_ref(calc, l, si) {
                            return false;
                        }
                        out.push(RawPred {
                            si: t_si,
                            r1,
                            r2,
                            col,
                            op: pred_op.flip(),
                            rhs: l,
                        });
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            }
        }

        let mut raw = Vec::new();
        let mut is_numeric_01 = false;
        if !collect_raw(self, node, si, &mut raw, &mut is_numeric_01) || raw.is_empty() {
            return None;
        }
        let orig_len = (raw[0].r2 - raw[0].r1 + 1) as usize;
        if orig_len < 32 {
            return None;
        }
        for rp in &raw[1..] {
            if (rp.r2 - rp.r1 + 1) as usize != orig_len {
                return None;
            }
        }

        let mut preds = Vec::with_capacity(raw.len());
        let mut all_error = false;
        let mut blank_tail_matches = true;
        let mut max_off: usize = 0;
        for rp in raw {
            let rv = self.eval_node(rp.rhs, si);
            if self.requested.is_some() {
                return None;
            }
            if matches!(rv, FValue::Array(ref a) if a.rows > 1 || a.cols > 1) {
                return None;
            }
            let val = rv.scalar();
            if matches!(val, FValue::Error(_)) {
                all_error = true;
                blank_tail_matches = false;
            } else if blank_tail_matches
                && !matches!(rp.op.eval_cell(&FValue::Empty, &val), Ok(true))
            {
                blank_tail_matches = false;
            }
            let cm = self.col_max_row(rp.si, rp.col as u32) as i64;
            if cm >= rp.r1 {
                max_off = max_off.max((cm.min(rp.r2) - rp.r1) as usize);
            }
            preds.push(BoolColPred {
                si: rp.si,
                r1: rp.r1,
                col: rp.col,
                op: rp.op,
                val,
            });
        }
        let eff_len = (max_off + 1).max(256).min(orig_len);
        Some(XLookupBoolMulSource {
            orig_len,
            eff_len,
            is_numeric_01,
            all_error,
            blank_tail_matches,
            preds,
        })
    }

    /// Execute indexed multi-criteria boolean-multiplication lookup (`XLOOKUP`/`XMATCH`/`MATCH`/`LOOKUP`):
    /// selects the most selective non-empty `Eq` predicate as the hash-index driver, verifies remaining
    /// predicates directly on candidate rows, and falls back to a zero-alloc short-circuit row scan
    /// when no non-empty `Eq` driver is available.
    fn eval_bool_mul_find(
        &mut self,
        bm: &XLookupBoolMulSource,
        reverse: bool,
    ) -> Result<Option<usize>, ErrKind> {
        if bm.all_error || bm.orig_len == 0 {
            return Ok(None);
        }
        if reverse && bm.eff_len < bm.orig_len && bm.blank_tail_matches {
            return Ok(Some(bm.orig_len - 1));
        }

        // 1. Choose the most selective non-empty `Eq` predicate as candidate driver.
        let mut best_driver: Option<(usize, lookup_cache::Index, usize)> = None;
        for (idx, p) in bm.preds.iter().enumerate() {
            if p.op != BoolPredOp::Eq {
                continue;
            }
            let eff_r2 = p.r1 + bm.eff_len as i64 - 1;
            if self.grid_key_coords(p.si, p.r1, p.col, eff_r2, p.col).is_none() {
                continue;
            }
            let ix = self.lookup_hash_coords(p.si, p.r1, p.col, eff_r2, p.col, true);
            if self.requested.is_some() {
                return Err(ErrKind::Ref);
            }
            let mut buckets = Vec::new();
            let mut matches_empty = false;
            if !ix.collect_eq_positions(&p.val, &mut buckets, &mut matches_empty) || matches_empty {
                continue;
            }
            let cnt: usize = buckets.iter().map(|b| b.len()).sum();
            if cnt == 0 {
                // This predicate never matches in `0..bm.eff_len` and never matches blank tail.
                return Ok(None);
            }
            let better = best_driver.as_ref().is_none_or(|&(_, _, best_cnt)| cnt < best_cnt);
            if better {
                best_driver = Some((idx, ix, cnt));
                if cnt <= 4 {
                    break;
                }
            }
        }

        // 2. Verify candidates from the chosen `Eq` driver (zero heap allocation in the common 1-bucket case).
        if let Some((driver_idx, driver_ix, _)) = best_driver {
            let mut buckets = Vec::new();
            let mut matches_empty = false;
            let ok = driver_ix.collect_eq_positions(
                &bm.preds[driver_idx].val,
                &mut buckets,
                &mut matches_empty,
            );
            debug_assert!(ok && !matches_empty);
            let verify_row = |this: &mut Self, off: usize| -> Result<bool, ErrKind> {
                for (j, pj) in bm.preds.iter().enumerate() {
                    if j == driver_idx {
                        continue;
                    }
                    let cv = this
                        .cell_value(pj.si, (pj.r1 + off as i64) as u32, pj.col as u32)
                        .scalar();
                    if this.requested.is_some() {
                        return Err(ErrKind::Ref);
                    }
                    if !matches!(pj.op.eval_cell(&cv, &pj.val), Ok(true)) {
                        return Ok(false);
                    }
                }
                Ok(true)
            };

            if buckets.len() == 1 {
                let mut one = [0u32; 1];
                let slice = buckets[0].as_slice_or_one(&mut one);
                if reverse {
                    for (step, &off_u32) in slice.iter().rev().enumerate() {
                        if (step & 4095) == 4095 && self.check_abort() {
                            return Err(ErrKind::Ref);
                        }
                        let off = off_u32 as usize;
                        if verify_row(self, off)? {
                            return Ok(Some(off));
                        }
                    }
                } else {
                    for (step, &off_u32) in slice.iter().enumerate() {
                        if (step & 4095) == 4095 && self.check_abort() {
                            return Err(ErrKind::Ref);
                        }
                        let off = off_u32 as usize;
                        if verify_row(self, off)? {
                            return Ok(Some(off));
                        }
                    }
                }
            } else {
                let total: usize = buckets.iter().map(|b| b.len()).sum();
                let mut cands = Vec::with_capacity(total);
                let mut one = [0u32; 1];
                for b in buckets {
                    cands.extend_from_slice(b.as_slice_or_one(&mut one));
                }
                cands.sort_unstable();
                if reverse {
                    for (step, &off_u32) in cands.iter().rev().enumerate() {
                        if (step & 4095) == 4095 && self.check_abort() {
                            return Err(ErrKind::Ref);
                        }
                        let off = off_u32 as usize;
                        if verify_row(self, off)? {
                            return Ok(Some(off));
                        }
                    }
                } else {
                    for (step, &off_u32) in cands.iter().enumerate() {
                        if (step & 4095) == 4095 && self.check_abort() {
                            return Err(ErrKind::Ref);
                        }
                        let off = off_u32 as usize;
                        if verify_row(self, off)? {
                            return Ok(Some(off));
                        }
                    }
                }
            }
            return Ok(None);
        }

        // 3. No non-empty `Eq` driver (e.g., all inequalities or matching `0`/`""`/`FALSE`):
        // zero-allocation streaming row scan with short-circuiting.
        for step in 0..bm.eff_len {
            if (step & 4095) == 4095 && self.check_abort() {
                return Err(ErrKind::Ref);
            }
            let off = if reverse { bm.eff_len - 1 - step } else { step };
            let mut ok = true;
            for p in &bm.preds {
                let cv = self
                    .cell_value(p.si, (p.r1 + off as i64) as u32, p.col as u32)
                    .scalar();
                if self.requested.is_some() {
                    return Err(ErrKind::Ref);
                }
                if !matches!(p.op.eval_cell(&cv, &p.val), Ok(true)) {
                    ok = false;
                    break;
                }
            }
            if ok {
                return Ok(Some(off));
            }
        }
        if !reverse && bm.eff_len < bm.orig_len && bm.blank_tail_matches {
            return Ok(Some(bm.eff_len));
        }
        Ok(None)
    }

    /// Fast path for `MATCH(1, (A:A=x)*(B:B=y), 0)` and `MATCH(TRUE, A:A=x, 0)`.
    fn try_eval_match_bool_mul(
        &mut self,
        key_val: &FValue,
        lookup_node: &Node,
        nodes: &[Node],
        si: usize,
    ) -> Option<FValue> {
        if nodes.len() != 3 {
            return None;
        }
        if matches!(key_val, FValue::Array(a) if a.rows > 1 || a.cols > 1) {
            return None;
        }
        let key = key_val.scalar();
        let want_numeric_01 = bool_mul_key_kind(&key)?;
        let mode_val = self.eval_node(&nodes[2], si);
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        if matches!(mode_val, FValue::Array(ref a) if a.rows > 1 || a.cols > 1) {
            return None;
        }
        let mode_scalar = mode_val.scalar();
        if let FValue::Error(e) = mode_scalar {
            return Some(FValue::Error(e));
        }
        let Ok(mode_num) = mode_scalar.to_number() else {
            return None;
        };
        if mode_num != 0.0 {
            return None;
        }
        let bm = self.try_extract_bool_mul_preds(lookup_node, si)?;
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        if bm.is_numeric_01 != want_numeric_01 {
            return None;
        }
        match self.eval_bool_mul_find(&bm, false) {
            Ok(Some(i)) => Some(FValue::number((i + 1) as f64)),
            Ok(None) => Some(FValue::Error(ErrKind::Na)),
            Err(e) => Some(FValue::Error(e)),
        }
    }

    /// Structural matcher for `XLOOKUP(..., ..., Src!B:B + Src!C:C)` elementwise binary `return_array`:
    /// validates dimensions without materializing either column so only the matched row is read in O(1).
    fn try_xlookup_binary_return_spec(
        &self,
        node: &Node,
        si: usize,
        l_rows: usize,
        lookup_full_col: bool,
    ) -> Option<XLookupBinRetSpec> {
        if l_rows <= 1 {
            return None;
        }
        let Node::Binary(op, l_node, r_node) = node else {
            return None;
        };
        let classify = |n: &Node| -> Option<(XLookupBinRetSide, bool)> {
            match n {
                Node::Number(v) => Some((XLookupBinRetSide::Lit(FValue::number(*v)), false)),
                Node::Text(s) => Some((XLookupBinRetSide::Lit(FValue::Text(s.clone().into())), false)),
                Node::Bool(b) => Some((XLookupBinRetSide::Lit(FValue::Bool(*b)), false)),
                Node::Err(e) => Some((XLookupBinRetSide::Lit(FValue::Error(*e)), false)),
                _ => {
                    let rr = self.resolve_range_node(n, si)?;
                    if rr.is_ext() || rr.sheet2.is_some() {
                        return None;
                    }
                    let t_si = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
                    let (r1, c1, r2, c2) = (rr.r1(), rr.c1(), rr.r2(), rr.c2());
                    if r1 < 0 || c1 < 0 || r2 < r1 || c2 < c1 || c1 != c2 {
                        return None;
                    }
                    let rows = (r2 - r1 + 1) as usize;
                    if rows == 1 {
                        Some((XLookupBinRetSide::Cell(t_si, r1 as u32, c1 as u32), false))
                    } else if rows == l_rows || (lookup_full_col && r1 == 0 && r2 == 1_048_575) {
                        Some((XLookupBinRetSide::Col(t_si, r1, c1, r2), true))
                    } else {
                        None
                    }
                }
            }
        };
        let (left, l_col) = classify(l_node)?;
        let (right, r_col) = classify(r_node)?;
        if !l_col && !r_col {
            return None;
        }
        Some(XLookupBinRetSpec {
            op: *op,
            left,
            right,
        })
    }

    fn eval_xlookup_binary_return_row(&mut self, spec: &XLookupBinRetSpec, i: usize) -> FValue {
        let read_side = |this: &mut Self, side: &XLookupBinRetSide| -> Result<FValue, ErrKind> {
            match side {
                XLookupBinRetSide::Col(t_si, r1, c1, r2) => {
                    let tr = *r1 + i as i64;
                    if tr > *r2 {
                        return Err(ErrKind::Ref);
                    }
                    Ok(this.cell_value(*t_si, tr as u32, *c1 as u32).scalar())
                }
                XLookupBinRetSide::Cell(t_si, r, c) => Ok(this.cell_value(*t_si, *r, *c).scalar()),
                XLookupBinRetSide::Lit(v) => Ok(v.clone()),
            }
        };
        let lv = match read_side(self, &spec.left) {
            Ok(v) => v,
            Err(e) => return FValue::Error(e),
        };
        if self.requested.is_some() {
            return FValue::Error(ErrKind::Ref);
        }
        let rv = match read_side(self, &spec.right) {
            Ok(v) => v,
            Err(e) => return FValue::Error(e),
        };
        if self.requested.is_some() {
            return FValue::Error(ErrKind::Ref);
        }
        bin_scalar(spec.op, &lv, &rv)
    }

    /// Fast path for `MATCH(k, A:A&B:B, 0)` (including array-broadcast keys and wildcards),
    /// reusing `SharedCalcCaches` concat lookup indexes without materializing the column per cell.
    fn try_eval_match_expr_concat(
        &mut self,
        key_val: &FValue,
        lookup_node: &Node,
        nodes: &[Node],
        si: usize,
    ) -> Option<FValue> {
        if nodes.len() != 3 {
            return None;
        }
        if !matches!(lookup_node, Node::Binary(BinOp::Concat, ..) | Node::Func(..)) {
            return None;
        }
        let mode_val = self.eval_node(&nodes[2], si);
        if matches!(mode_val, FValue::Array(ref a) if a.rows > 1 || a.cols > 1) {
            return None;
        }
        let mode_scalar = mode_val.scalar();
        if let FValue::Error(e) = mode_scalar {
            return Some(FValue::Error(e));
        }
        let Ok(mode_num) = mode_scalar.to_number() else {
            return None;
        };
        if mode_num != 0.0 {
            return None;
        }
        let Some((terms, _orig_len, eff_len)) = self.try_extract_concat_lookup_terms(lookup_node, si) else {
            return self.requested.is_some().then_some(FValue::Error(ErrKind::Ref));
        };
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        let ix = self.build_expr_concat_lookup_index(&terms, eff_len);
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        let match_one = |k: &FValue| -> FValue {
            if let Err(e) = functions::check_legacy_key(k) {
                return FValue::Error(e);
            }
            if let FValue::Error(e) = k {
                return FValue::Error(*e);
            }
            let eff_key = if matches!(k, FValue::Empty) {
                Cow::Owned(FValue::number(0.0))
            } else {
                Cow::Borrowed(k)
            };
            let hit = match eff_key.as_ref() {
                FValue::Text(pat) if functions::is_wildcard(pat) => {
                    if let Some(lit) = functions::unescape_wildcard_if_literal(pat) {
                        ix.get_first_text_str(&lit)
                    } else {
                        ix.find_wildcard(pat, false)
                    }
                }
                other => ix.get_first_legacy(other),
            };
            hit.map(|i| FValue::number((i + 1) as f64))
                .unwrap_or(FValue::Error(ErrKind::Na))
        };
        if let FValue::Array(arr) = key_val
            && (arr.rows > 1 || arr.cols > 1)
        {
            let Ok(total) = checked_array_len(arr.rows, arr.cols, 1_000_000) else {
                return Some(FValue::Error(ErrKind::Value));
            };
            let out: Vec<FValue> = arr.data.iter().take(total).map(match_one).collect();
            return Some(FValue::Array(std::sync::Arc::new(value::Array::new(
                arr.rows, arr.cols, out,
            ))));
        }
        Some(match_one(&key_val.scalar()))
    }

    fn try_eval_sumif_cond_col(
        &mut self,
        range_tuple: RangeKey,
        sum_spec: Option<RangeKey>,
        crit: &conditional_index::CondCrit,
    ) -> Option<FValue> {
        if self.requested.is_some() {
            return None;
        }
        let mut cond_gk = self.grid_key_coords(
            range_tuple.0,
            range_tuple.1,
            range_tuple.2,
            range_tuple.3,
            range_tuple.4,
        )?;
        if cond_gk.2 != cond_gk.4 || (cond_gk.3 - cond_gk.1) < 255 {
            return None;
        }
        let mut val_gk = match sum_spec {
            Some(sr) => self.grid_key_coords(sr.0, sr.1, sr.2, sr.3, sr.4)?,
            None => cond_gk,
        };
        if val_gk.2 != val_gk.4 || (val_gk.3 - val_gk.1) != (cond_gk.3 - cond_gk.1) {
            return None;
        }
        if !crit.matches_empty() {
            let cm = self.col_max_row(cond_gk.0, cond_gk.2 as u32);
            let new_cond_r2 = aligned_col_end_row(cond_gk.1, cm, cond_gk.3);
            if new_cond_r2 < cond_gk.3 && (new_cond_r2 - cond_gk.1) >= 255 {
                let shrunk = cond_gk.3 - new_cond_r2;
                cond_gk.3 = new_cond_r2;
                val_gk.3 -= shrunk;
            }
        }
        let cond_sc = self.shared_cond_col_internal(cond_gk)?;
        let val_sc = if val_gk == cond_gk {
            cond_sc.clone()
        } else {
            self.shared_cond_col_internal(val_gk)?
        };
        if val_sc.has_error || val_sc.has_non_finite {
            return None;
        }

        // 1. Numeric inequality (<, <=, >, >=, <>) via O(log N) OrderedCriteria prefix sum!
        if crit.numeric_bounds().is_some()
            && !cond_sc.has_coerced_non_strict
            && !val_sc.has_coerced_non_strict
        {
            let mut ordered = std::mem::take(&mut self.ordered_criteria);
            let shared_ref = self.shared;
            let cond_clone = cond_sc.clone();
            let val_clone = val_sc.clone();
            let res = ordered.query_typed_lazy(
                0,
                Some(val_gk),
                cond_gk,
                crit,
                false,
                &mut |vr, cr| shared_ref.and_then(|s| s.get_ordered(vr, cr, false)),
                &mut |vr, cr, built| {
                    if let Some(s) = shared_ref {
                        s.put_ordered(vr, cr, false, built);
                    }
                },
                &mut |rk| rk == cond_gk || rk == val_gk,
                &mut |vr, cr, mm| {
                    if cr != cond_gk || vr != Some(val_gk) {
                        return None;
                    }
                    let _sf = shared_ref.map(|s| {
                        s.ordered_cond_mu[SharedCalcCaches::shard_idx(&(vr, cr, mm))]
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                    });
                    if let Some(s) = shared_ref
                        && let Some(hit) = s.get_ordered(vr, cr, mm)
                    {
                        return Some(hit);
                    }
                    self.wb
                        .sheets
                        .get(cond_gk.0)
                        .and_then(|sh| {
                            sh.shared_lookup.get_or_build_ordered_persistent(
                                Some(val_gk),
                                cond_gk,
                                mm,
                                &cond_clone,
                                Some(&val_clone),
                            )
                        })
                        .or_else(|| {
                            conditional_index::BuiltOrdered::build_from_cond(
                                &cond_clone,
                                Some(&val_clone),
                                mm,
                            )
                            .map(std::sync::Arc::new)
                        })
                },
                &mut |_| None,
            );
            self.ordered_criteria = ordered;
            if let Some(ans) = res {
                return Some(ans);
            }
        }

        // 2. Exact numeric equality via O(log N + K) sorted_nums (15 significant decimal digits)
        // Cross-bucket #99 (`P0-2`): bail to CountIndex when non-numeric text cells exist so formatted
        // numeric/date text (`"1,000"`, `"12.5%"`, `"2024-01-15"`) still matches numeric `=` criteria.
        if let conditional_index::CondCritKind::Number { op: "=", val: target } = crit.kind
            && target.is_finite()
            && !cond_sc.has_coerced_non_strict
            && (!cond_sc.has_non_num || !cond_sc.has_non_coerced_text)
            && let Some(sorted) = cond_sc.sorted_nums()
        {
            let target = if target == 0.0 { 0.0 } else { target };
            let lo = sorted.partition_point(|&(v, _)| v < target);
            let hi = sorted.partition_point(|&(v, _)| v <= target);
            let check_non_empty = target == 0.0 && cond_sc.has_empty;
            let mut sum = 0.0f64;
            for &(_, row_off) in &sorted[lo..hi] {
                let ro = row_off as usize;
                if check_non_empty && !cond_sc.is_non_empty_at(ro) {
                    continue;
                }
                sum += val_sc.strict_number_at(ro);
            }
            return Some(FValue::number(sum));
        }

        // 3. Exact non-empty text / typed Bool / typed Error equality via O(1 + K) persistent typed_dict!
        let typed_key = match &crit.kind {
            conditional_index::CondCritKind::Text {
                op: "=",
                lower,
                wild: false,
            } if !lower.is_empty() => Some(lookup_cache::CondKey::Text(lower.clone())),
            conditional_index::CondCritKind::ExactBool { op: "=", val } => {
                Some(lookup_cache::CondKey::Bool(*val))
            }
            conditional_index::CondCritKind::ExactError { op: "=", err } => {
                Some(lookup_cache::CondKey::Error(*err))
            }
            _ => None,
        };
        if let Some(ck) = typed_key {
            if !cond_sc.has_non_num && !cond_sc.has_coerced_non_strict && !cond_sc.has_error {
                return Some(FValue::number(0.0));
            }
            if let Some(dict) = cond_sc.typed_dict() {
                let rows = match &ck {
                    lookup_cache::CondKey::Text(text) => cond_sc.collated_text_rows()?.get(text),
                    _ => dict.get(&ck).map(std::sync::Arc::as_ref),
                };
                let Some(rows) = rows else {
                    return Some(FValue::number(0.0));
                };
                let mut sum = 0.0f64;
                for &row_off in rows.iter() {
                    sum += val_sc.strict_number_at(row_off as usize);
                }
                return Some(FValue::number(sum));
            }
        }

        None
    }

    /// P1-1: O(log N) / O(1) `COUNTIF` & `COUNTBLANK` on single-column ranges (>= 256 rows)
    /// reusing the persistent/pass-cached `SharedCondColumn` (including dirty & full-recalc overlays).
    fn try_eval_countif_cond_col(
        &mut self,
        gk: RangeKey,
        crit: &conditional_index::CondCrit,
        is_countblank: bool,
    ) -> Option<FValue> {
        use conditional_index::CondCritKind;
        let (_, r1, c1, r2, c2) = gk;
        if c1 != c2 || (r2 - r1 + 1) < 256 {
            return None;
        }
        let cond_sc = self.shared_cond_col_internal(gk)?;

        if is_countblank || matches!(crit.kind, CondCritKind::BlankOrEmptyStr) {
            if !cond_sc.has_empty && !cond_sc.has_non_num {
                return Some(FValue::number(0.0));
            }
            let dict = cond_sc.typed_dict()?;
            let empty_cells = dict.get(&lookup_cache::CondKey::Empty).map_or(0, |v| v.len());
            let empty_str_key = lookup_cache::CondKey::Text("".into());
            let empty_strs = dict.get(&empty_str_key).map_or(0, |v| v.len());
            return Some(FValue::number((empty_cells + empty_strs) as f64));
        }

        match &crit.kind {
            CondCritKind::EmptyOnly => {
                if !cond_sc.has_empty {
                    return Some(FValue::number(0.0));
                }
                let dict = cond_sc.typed_dict()?;
                let n = dict.get(&lookup_cache::CondKey::Empty).map_or(0, |v| v.len());
                Some(FValue::number(n as f64))
            }
            CondCritKind::NonEmpty => {
                if !cond_sc.has_empty {
                    return Some(FValue::number(cond_sc.len as f64));
                }
                let dict = cond_sc.typed_dict()?;
                let empty_cells = dict.get(&lookup_cache::CondKey::Empty).map_or(0, |v| v.len());
                Some(FValue::number(cond_sc.len.saturating_sub(empty_cells) as f64))
            }
            CondCritKind::Never => Some(FValue::number(0.0)),
            CondCritKind::Number { op, val } => {
                if !val.is_finite() || cond_sc.has_coerced_non_strict {
                    return None;
                }
                if matches!(*op, "=" | "<>") && cond_sc.has_non_num && cond_sc.has_non_coerced_text {
                    return None;
                }
                let sorted = cond_sc.sorted_nums()?;
                let target = if *val == 0.0 { 0.0 } else { *val };
                let lo = sorted.partition_point(|&(v, _)| v < target);
                let hi = sorted.partition_point(|&(v, _)| v <= target);
                let count = match *op {
                    "=" => hi - lo,
                    "<" => lo,
                    "<=" => hi,
                    ">" => sorted.len() - hi,
                    ">=" => sorted.len() - lo,
                    "<>" => cond_sc.len.saturating_sub(hi - lo),
                    _ => return None,
                };
                Some(FValue::number(count as f64))
            }
            CondCritKind::Text {
                op: "=",
                lower,
                wild: false,
            } if !lower.is_empty() => {
                if !cond_sc.has_non_num && !cond_sc.has_coerced_non_strict {
                    return Some(FValue::number(0.0));
                }
                let collated = cond_sc.collated_text_rows()?;
                let n = collated.get(lower).map_or(0, |rows| rows.len());
                Some(FValue::number(n as f64))
            }
            CondCritKind::Text {
                op: "=",
                lower,
                wild: true,
            } => {
                if !cond_sc.has_non_num && !cond_sc.has_coerced_non_strict {
                    return Some(FValue::number(0.0));
                }
                let dict = cond_sc.typed_dict()?;
                let mut total = 0usize;
                for (k, rows) in dict.iter() {
                    if let lookup_cache::CondKey::Text(s) = k
                        && functions::wildcard_match_ci(lower, s)
                    {
                        total += rows.len();
                    }
                }
                Some(FValue::number(total as f64))
            }
            CondCritKind::ExactBool { op: "=", val } => {
                if !cond_sc.has_bool {
                    return Some(FValue::number(0.0));
                }
                let dict = cond_sc.typed_dict()?;
                let n = dict.get(&lookup_cache::CondKey::Bool(*val)).map_or(0, |v| v.len());
                Some(FValue::number(n as f64))
            }
            CondCritKind::ExactError { op: "=", err } => {
                if !cond_sc.has_error {
                    return Some(FValue::number(0.0));
                }
                let dict = cond_sc.typed_dict()?;
                let n = dict.get(&lookup_cache::CondKey::Error(*err)).map_or(0, |v| v.len());
                Some(FValue::number(n as f64))
            }
            _ => None,
        }
    }

    /// P1-2: Cached sorted strict-finite numbers vector per `RangeKey` with sharded single-flight
    /// synchronization so concurrent workers cold-hitting the same 200k range build & sort it ONCE.
    fn get_or_build_sorted_nums(&mut self, rk: RangeKey) -> Option<std::sync::Arc<Vec<f64>>> {
        if let Some(v) = self.sorted_nums_cache.get(&rk) {
            return v.clone();
        }
        if let Some(s) = self.shared
            && let Some(v) = s.get_sorted_nums(rk)
        {
            if self.sorted_nums_cache.len() < 64 {
                self.sorted_nums_cache.insert(rk, v.clone());
            }
            return v;
        }
        let (_, r1, c1, r2, c2) = rk;
        let area = ((r2 - r1 + 1) as usize).saturating_mul((c2 - c1 + 1) as usize);
        if area < 64 || area > MAX_ARRAY_CELLS {
            return None;
        }

        // Sharded single-flight lock (only acquired at depth 0 so recursive formula eval inside
        // `materialize_range` can never self-deadlock or invert shard lock order).
        let _sf = if self.sorted_nums_depth == 0 {
            self.shared.map(|s| {
                s.sorted_nums_mu[SharedCalcCaches::shard_idx(&rk)]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
            })
        } else {
            None
        };
        if _sf.is_some()
            && let Some(s) = self.shared
            && let Some(v) = s.get_sorted_nums(rk)
        {
            if self.sorted_nums_cache.len() < 64 {
                self.sorted_nums_cache.insert(rk, v.clone());
            }
            return v;
        }

        self.sorted_nums_depth += 1;
        let built: Option<std::sync::Arc<Vec<f64>>> = (|| {
            let mut nums = if c1 == c2
                && area >= 256
                && let Some(sc) = self.shared_cond_col_internal(rk)
            {
                if sc.has_error || sc.has_non_finite {
                    return None;
                }
                let mut v = Vec::with_capacity(sc.len);
                // Sequential page scan over `SharedCondColumn::pages` (avoids building/sorting
                // `sc.sorted_nums()` and avoids 200k random-access page dereferences!).
                for page in &sc.pages {
                    let rows = page.rows_in_page as usize;
                    if !page.has_non_num {
                        v.extend_from_slice(&page.coerced_nums[..rows]);
                    } else if page.num_count > 0 {
                        let end_w = (rows - 1) >> 6;
                        for w in 0..=end_w {
                            let mut bits = page.strict_num_ok[w];
                            if w == end_w && ((rows - 1) & 63) < 63 {
                                bits &= (1u64 << (((rows - 1) & 63) + 1)) - 1;
                            }
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                v.push(page.coerced_nums[(w << 6) + tz]);
                            }
                        }
                    }
                }
                v.sort_unstable_by(f64::total_cmp);
                v
            } else {
                let data = self.materialize_range(rk, area).ok()?;
                if self.requested.is_some() || self.aborted {
                    return None;
                }
                let mut v = Vec::with_capacity(data.len().min(65_536));
                for cell in data.iter() {
                    match cell {
                        FValue::Number(n) => {
                            if !n.is_finite() {
                                return None;
                            }
                            v.push(*n);
                        }
                        FValue::Error(_) => return None,
                        _ => {}
                    }
                }
                v.sort_unstable_by(f64::total_cmp);
                v
            };
            nums.shrink_to_fit();
            Some(std::sync::Arc::new(nums))
        })();
        self.sorted_nums_depth -= 1;

        if self.requested.is_none() && !self.aborted {
            if let Some(s) = self.shared {
                s.put_sorted_nums(rk, built.clone());
            }
            if self.sorted_nums_cache.len() < 64 {
                self.sorted_nums_cache.insert(rk, built.clone());
            }
        }
        built
    }

    #[inline]
    fn eval_sorted_k_stat(sorted: &[f64], op_code: u8, k_val: &FValue) -> FValue {
        let n = sorted.len();
        let k_f = match k_val.to_number() {
            Ok(v) => v,
            Err(e) => return FValue::Error(e),
        };
        match op_code {
            // 14 = LARGE, 15 = SMALL
            14 | 15 => {
                if !k_f.is_finite() {
                    return FValue::Error(ErrKind::Num);
                }
                let k = k_f.trunc() as i64;
                if k < 1 || k as usize > n {
                    return FValue::Error(ErrKind::Num);
                }
                let idx = if op_code == 14 { n - k as usize } else { k as usize - 1 };
                FValue::number(sorted[idx])
            }
            // 16 = PERCENTILE / PERCENTILE.INC
            16 => {
                if n == 0 || !(0.0..=1.0).contains(&k_f) {
                    return FValue::Error(ErrKind::Num);
                }
                let pos = k_f * (n - 1) as f64;
                let lo = pos.floor() as usize;
                let hi = pos.ceil() as usize;
                FValue::number(sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64))
            }
            // 17 = QUARTILE / QUARTILE.INC
            17 => {
                if !k_f.is_finite() {
                    return FValue::Error(ErrKind::Num);
                }
                let q = k_f.trunc() as i64;
                if !(0..=4).contains(&q) || n == 0 {
                    return FValue::Error(ErrKind::Num);
                }
                let pos = (q as f64 / 4.0) * (n - 1) as f64;
                let lo = pos.floor() as usize;
                let hi = pos.ceil() as usize;
                FValue::number(sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64))
            }
            // 18 = PERCENTILE.EXC
            18 => {
                if n == 0 || !(k_f > 0.0 && k_f < 1.0) {
                    return FValue::Error(ErrKind::Num);
                }
                let pos = k_f * (n + 1) as f64 - 1.0;
                if pos < 0.0 || pos > (n - 1) as f64 {
                    return FValue::Error(ErrKind::Num);
                }
                let lo = pos.floor() as usize;
                let hi = pos.ceil() as usize;
                FValue::number(sorted[lo] + (sorted[hi.min(n - 1)] - sorted[lo]) * (pos - lo as f64))
            }
            // 19 = QUARTILE.EXC
            19 => {
                if !k_f.is_finite() {
                    return FValue::Error(ErrKind::Num);
                }
                let q = k_f.trunc() as i64;
                if !(1..=3).contains(&q) || n == 0 {
                    return FValue::Error(ErrKind::Num);
                }
                let pos = (q as f64 / 4.0) * (n + 1) as f64 - 1.0;
                if pos < 0.0 || pos > (n - 1) as f64 {
                    return FValue::Error(ErrKind::Num);
                }
                let lo = pos.floor() as usize;
                let hi = pos.ceil() as usize;
                FValue::number(sorted[lo] + (sorted[hi.min(n - 1)] - sorted[lo]) * (pos - lo as f64))
            }
            _ => FValue::Error(ErrKind::Value),
        }
    }

    fn try_eval_sorted_stat(
        &mut self,
        id: FuncId,
        name: &str,
        nodes: &[Node],
        si: usize,
    ) -> Option<FValue> {
        // 1. Single-range MEDIAN(range) -> O(1) on cached sorted_nums.
        if id == FuncId::Median {
            if nodes.len() != 1 {
                return None;
            }
            let rr = self.resolve_range_node(&nodes[0], si)?;
            if rr.is_3d() || rr.is_ext() {
                return None;
            }
            let target_si = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
            let gk = self.grid_key_coords(target_si, rr.r1(), rr.c1(), rr.r2(), rr.c2())?;
            let area = ((gk.3 - gk.1 + 1) as usize).saturating_mul((gk.4 - gk.2 + 1) as usize);
            if area < 64 {
                return None;
            }
            let Some(sorted) = self.get_or_build_sorted_nums(gk) else {
                return if self.requested.is_some() {
                    Some(FValue::Error(ErrKind::Ref))
                } else {
                    None
                };
            };
            let n = sorted.len();
            if n == 0 {
                return Some(FValue::Error(ErrKind::Num));
            }
            let mid = n / 2;
            let med = if n % 2 == 1 {
                sorted[mid]
            } else {
                (sorted[mid - 1] + sorted[mid]) / 2.0
            };
            return Some(FValue::number(med));
        }

        // 2. FREQUENCY(data_range, bins_array) -> O(B log N) via `partition_point` on cached sorted_nums.
        if name == "FREQUENCY" {
            if nodes.len() != 2 {
                return None;
            }
            let rr = self.resolve_range_node(&nodes[0], si)?;
            if rr.is_3d() || rr.is_ext() {
                return None;
            }
            let target_si = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
            let gk = self.grid_key_coords(target_si, rr.r1(), rr.c1(), rr.r2(), rr.c2())?;
            let area = ((gk.3 - gk.1 + 1) as usize).saturating_mul((gk.4 - gk.2 + 1) as usize);
            if area < 64 {
                return None;
            }
            let Some(sorted) = self.get_or_build_sorted_nums(gk) else {
                return if self.requested.is_some() {
                    Some(FValue::Error(ErrKind::Ref))
                } else {
                    None
                };
            };
            let bins_arg = self.operand_block(&nodes[1], si);
            if self.requested.is_some() {
                return Some(FValue::Error(ErrKind::Ref));
            }
            let bins_slice = bins_arg.slice();
            let mut bins = Vec::with_capacity(bins_slice.len());
            for v in bins_slice {
                match v {
                    FValue::Error(e) => return Some(FValue::Error(*e)),
                    FValue::Number(n) => {
                        if n.is_nan() {
                            return None;
                        }
                        bins.push(*n);
                    }
                    _ => bins.push(0.0),
                }
            }
            let mut order: Vec<usize> = (0..bins.len()).collect();
            order.sort_by(|&i, &j| bins[i].total_cmp(&bins[j]));
            let mut counts = vec![0f64; bins.len() + 1];
            let mut prev_hi = 0usize;
            for &idx in &order {
                let b = bins[idx];
                let hi = sorted.partition_point(|&x| x <= b);
                counts[idx] = (hi - prev_hi) as f64;
                prev_hi = hi;
            }
            counts[bins.len()] = (sorted.len() - prev_hi) as f64;
            let vals: Vec<FValue> = counts.into_iter().map(FValue::number).collect();
            return Some(FValue::Array(std::sync::Arc::new(value::Array::new(
                vals.len(),
                1,
                vals,
            ))));
        }

        // 3. AGGREGATE(12 | 14..=19, options, range, [k]) when no hidden rows / nested subtotals interfere.
        if id == FuncId::Aggregate {
            if !(3..=4).contains(&nodes.len()) {
                return None;
            }
            if !matches!(
                &nodes[2],
                Node::Range(..) | Node::Ref(_) | Node::Name(_) | Node::ScopedName { .. }
            ) || is_3d_ref_node(&nodes[2])
            {
                return None;
            }
            let rr = self.resolve_range_node(&nodes[2], si)?;
            if rr.is_3d() || rr.is_ext() || rr.r1() < 0 || rr.c1() < 0 || rr.r2() < rr.r1() || rr.c2() < rr.c1() {
                return None;
            }
            let target_si = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
            let gk = self.grid_key_coords(target_si, rr.r1(), rr.c1(), rr.r2(), rr.c2())?;
            let area = ((gk.3 - gk.1 + 1) as usize).saturating_mul((gk.4 - gk.2 + 1) as usize);
            if area < 64 {
                return None;
            }
            let fn_val = self.eval_node(&nodes[0], si);
            if self.requested.is_some() {
                return Some(FValue::Error(ErrKind::Ref));
            }
            if matches!(fn_val, FValue::Array(_) | FValue::Error(_)) {
                return None;
            }
            let fn_num = match fn_val.to_number() {
                Ok(x) if x.is_finite() => x.trunc() as i64,
                _ => return None,
            };
            let is_median = fn_num == 12 && nodes.len() == 3;
            let is_k_stat = (14..=19).contains(&fn_num) && nodes.len() == 4;
            if !is_median && !is_k_stat {
                return None;
            }
            let opt_val = self.eval_node(&nodes[1], si);
            if self.requested.is_some() {
                return Some(FValue::Error(ErrKind::Ref));
            }
            if matches!(opt_val, FValue::Array(_) | FValue::Error(_)) {
                return None;
            }
            let option = match opt_val.to_number() {
                Ok(x) if x.is_finite() => x.trunc() as i64,
                _ => return None,
            };
            if !(0..=7).contains(&option) {
                return None;
            }
            let skip_hidden = matches!(option, 1 | 3 | 5 | 7);
            let skip_nested = option < 4;
            let (r1_u, c1_u, r2_u, c2_u) = (gk.1 as u32, gk.2 as u32, gk.3 as u32, gk.4 as u32);
            let sheet = &self.wb.sheets[target_si];
            if skip_hidden
                && (sheet.hidden_rows.intersects_range(r1_u, r2_u)
                    || sheet.hidden_rows_user.intersects_range(r1_u, r2_u))
            {
                return None;
            }
            if skip_nested && sheet.cells().has_formulas() {
                let has_formula_in_rect = (c1_u..=c2_u).any(|col| {
                    let p_lo = r1_u / crate::store::PAGE_ROWS;
                    let p_hi = r2_u / crate::store::PAGE_ROWS;
                    (p_lo..=p_hi).any(|pi| {
                        sheet
                            .cells()
                            .page(pi)
                            .and_then(|p| p.cols.get(col))
                            .is_some_and(|slab| match slab.as_ref() {
                                crate::store::ColSlab::Mixed(cs) => {
                                    let base = pi * crate::store::PAGE_ROWS;
                                    let s_off = r1_u.saturating_sub(base) as usize;
                                    let e_off = ((r2_u - base) as usize + 1).min(cs.len());
                                    s_off < e_off && cs.has_formula_in(s_off, e_off)
                                }
                                _ => false,
                            })
                    })
                });
                if has_formula_in_rect {
                    return None;
                }
            }
            if !matches!(&nodes[2], Node::Ref(_) | Node::Range(_, _))
                && let Some(watch) = self.deps_watch
            {
                watch.record_dynamic_watch(
                    (self.cur_sheet, self.cur.0, self.cur.1),
                    target_si,
                    rr.r1(),
                    rr.c1(),
                    rr.r2(),
                    rr.c2(),
                );
            }
            let Some(sorted) = self.get_or_build_sorted_nums(gk) else {
                return if self.requested.is_some() {
                    Some(FValue::Error(ErrKind::Ref))
                } else {
                    None
                };
            };
            if is_median {
                let n = sorted.len();
                if n == 0 {
                    return Some(FValue::Error(ErrKind::Num));
                }
                let mid = n / 2;
                let med = if n % 2 == 1 {
                    sorted[mid]
                } else {
                    (sorted[mid - 1] + sorted[mid]) / 2.0
                };
                return Some(FValue::number(med));
            }
            // Match `function_args_named` line 14225 for AGGREGATE's 4th argument `k`.
            let k_node = &nodes[3];
            let k_val = if matches!(k_node, Node::Ref(_) | Node::Range(_, _)) {
                let kv = self.implicit_value(k_node, si, None);
                if self.requested.is_some() {
                    return Some(FValue::Error(ErrKind::Ref));
                }
                if kv.is_error() {
                    FValue::Error(ErrKind::Value)
                } else {
                    kv
                }
            } else {
                let kv = self.eval_node(k_node, si);
                if self.requested.is_some() {
                    return Some(FValue::Error(ErrKind::Ref));
                }
                kv
            };
            let op_code = fn_num as u8;
            return Some(match k_val {
                FValue::Array(arr) => {
                    if arr.rows * arr.cols <= 1 {
                        Self::eval_sorted_k_stat(&sorted, op_code, &arr.get(0, 0))
                    } else {
                        let out = arr
                            .data
                            .iter()
                            .map(|kv| Self::eval_sorted_k_stat(&sorted, op_code, kv))
                            .collect();
                        FValue::Array(std::sync::Arc::new(value::Array::new(
                            arr.rows, arr.cols, out,
                        )))
                    }
                }
                scalar => Self::eval_sorted_k_stat(&sorted, op_code, &scalar),
            });
        }

        // 4. PERCENTRANK / PERCENTRANK.INC / PERCENTRANK.EXC -> O(log N) via `partition_point`.
        let is_pctrank_inc = matches!(name, "PERCENTRANK" | "PERCENTRANK.INC");
        let is_pctrank_exc = name == "PERCENTRANK.EXC";
        if is_pctrank_inc || is_pctrank_exc {
            if !(2..=3).contains(&nodes.len()) {
                return None;
            }
            let rr = self.resolve_range_node(&nodes[0], si)?;
            if rr.is_3d() || rr.is_ext() {
                return None;
            }
            let target_si = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
            let gk = self.grid_key_coords(target_si, rr.r1(), rr.c1(), rr.r2(), rr.c2())?;
            let area = ((gk.3 - gk.1 + 1) as usize).saturating_mul((gk.4 - gk.2 + 1) as usize);
            if area < 64 {
                return None;
            }
            let x_val = self.eval_node(&nodes[1], si);
            if self.requested.is_some() {
                return Some(FValue::Error(ErrKind::Ref));
            }
            if matches!(x_val, FValue::Array(_)) {
                return None;
            }
            let sig_val = if let Some(sig_node) = nodes.get(2) {
                if matches!(sig_node, Node::Empty) {
                    None
                } else {
                    let sv = self.eval_node(sig_node, si);
                    if self.requested.is_some() {
                        return Some(FValue::Error(ErrKind::Ref));
                    }
                    if matches!(sv, FValue::Array(_)) {
                        return None;
                    }
                    Some(sv)
                }
            } else {
                None
            };
            let Some(sorted) = self.get_or_build_sorted_nums(gk) else {
                return if self.requested.is_some() {
                    Some(FValue::Error(ErrKind::Ref))
                } else {
                    None
                };
            };
            let x = match x_val.to_number() {
                Ok(n) => n,
                Err(e) => return Some(FValue::Error(e)),
            };
            let sig = match sig_val {
                None | Some(FValue::Empty) => 3i64,
                Some(s) => match s.to_number() {
                    Ok(n) => n.trunc() as i64,
                    Err(e) => return Some(FValue::Error(e)),
                },
            };
            if sig < 1 {
                return Some(FValue::Error(ErrKind::Num));
            }
            if sorted.is_empty() || x < sorted[0] || x > *sorted.last().unwrap() {
                return Some(FValue::Error(ErrKind::Na));
            }
            let lo = sorted.partition_point(|&y| y < x);
            let frac = if is_pctrank_inc {
                if sorted.len() == 1 {
                    1.0
                } else if sorted.get(lo).is_some_and(|&y| y == x) {
                    lo as f64 / (sorted.len() - 1) as f64
                } else {
                    let k = lo - 1;
                    let lo_v = sorted[k];
                    let hi_v = sorted[k + 1];
                    (k as f64 + (x - lo_v) / (hi_v - lo_v)) / (sorted.len() - 1) as f64
                }
            } else {
                let n = sorted.len() as f64;
                if sorted.get(lo).is_some_and(|&y| y == x) {
                    (lo as f64 + 1.0) / (n + 1.0)
                } else {
                    let k = lo - 1;
                    let lo_v = sorted[k];
                    let hi_v = sorted[k + 1];
                    (k as f64 + 1.0 + (x - lo_v) / (hi_v - lo_v)) / (n + 1.0)
                }
            };
            let scale = 10f64.powi(sig.min(15) as i32);
            return Some(FValue::number(
                functions::round_sig15(frac * scale).trunc() / scale,
            ));
        }

        // 5. RANK / RANK.EQ / RANK.AVG / LARGE / SMALL / PERCENTILE(.INC/.EXC) / QUARTILE(.INC/.EXC)
        let is_rank_avg = name == "RANK.AVG";
        let is_rank = matches!(id, FuncId::Rank | FuncId::RankEq) || is_rank_avg;
        let range_arg_idx = if is_rank { 1 } else { 0 };
        if nodes.len() < 2 || (is_rank && nodes.len() > 3) || (!is_rank && nodes.len() != 2) {
            return None;
        }
        let rr = self.resolve_range_node(nodes.get(range_arg_idx)?, si)?;
        if rr.is_3d() || rr.is_ext() {
            return None;
        }
        let target_si = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
        let gk = self.grid_key_coords(target_si, rr.r1(), rr.c1(), rr.r2(), rr.c2())?;
        let area = ((gk.3 - gk.1 + 1) as usize).saturating_mul((gk.4 - gk.2 + 1) as usize);
        if area < 64 {
            return None;
        }
        if is_rank {
            let x_val = self.eval_node(&nodes[0], si);
            if self.requested.is_some() {
                return Some(FValue::Error(ErrKind::Ref));
            }
            if matches!(x_val, FValue::Array(_)) {
                return None;
            }
            let ord_val = if let Some(ord_node) = nodes.get(2) {
                let ov = self.eval_node(ord_node, si);
                if self.requested.is_some() {
                    return Some(FValue::Error(ErrKind::Ref));
                }
                if matches!(ov, FValue::Array(_)) {
                    return None;
                }
                Some(ov)
            } else {
                None
            };
            // Match `functions::rank` / `extra::rank_avg` error priority strictly:
            // (1) ref range errors, (2) x error/coercion, (3) order error/coercion.
            let Some(sorted) = self.get_or_build_sorted_nums(gk) else {
                return if self.requested.is_some() {
                    Some(FValue::Error(ErrKind::Ref))
                } else {
                    None
                };
            };
            let x = match x_val.to_number() {
                Ok(n) => n,
                Err(e) => return Some(FValue::Error(e)),
            };
            let asc = match ord_val {
                None | Some(FValue::Empty) => false,
                Some(other) => match other.to_number() {
                    Ok(n) => n != 0.0,
                    Err(e) => return Some(FValue::Error(e)),
                },
            };
            let n = sorted.len();
            if is_rank_avg {
                let lo = sorted.partition_point(|&y| y < x);
                let hi = sorted.partition_point(|&y| y <= x);
                if lo == hi {
                    return Some(FValue::Error(ErrKind::Na));
                }
                let avg = if asc {
                    (lo + 1 + hi) as f64 / 2.0
                } else {
                    (2 * n - hi - lo + 1) as f64 / 2.0
                };
                return Some(FValue::number(avg));
            }
            if asc {
                let lo = sorted.partition_point(|&y| y < x);
                if sorted.get(lo).is_some_and(|&y| y == x) {
                    return Some(FValue::number((lo + 1) as f64));
                }
                return Some(FValue::Error(ErrKind::Na));
            }
            let hi = sorted.partition_point(|&y| y <= x);
            if hi > 0 && sorted[hi - 1] == x {
                return Some(FValue::number((n - hi + 1) as f64));
            }
            return Some(FValue::Error(ErrKind::Na));
        }

        // LARGE / SMALL / PERCENTILE(.INC/.EXC) / QUARTILE(.INC/.EXC)
        let op_code = match (id, name) {
            (FuncId::Large, _) => 14u8,
            (FuncId::Small, _) => 15u8,
            (FuncId::Percentile | FuncId::PercentileInc, _) => 16u8,
            (FuncId::Quartile | FuncId::QuartileInc, _) => 17u8,
            (_, "PERCENTILE.EXC") => 18u8,
            (_, "QUARTILE.EXC") => 19u8,
            _ => return None,
        };
        let k_val = self.eval_node(&nodes[1], si);
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        if matches!(k_val, FValue::Array(_)) {
            return None;
        }
        let Some(sorted) = self.get_or_build_sorted_nums(gk) else {
            return if self.requested.is_some() {
                Some(FValue::Error(ErrKind::Ref))
            } else {
                None
            };
        };
        Some(Self::eval_sorted_k_stat(&sorted, op_code, &k_val))
    }

    /// Zero-materialization single-column page streaming for `COUNTIF` (and `SUMIF` text pre-index).
    /// Avoids allocating `Vec<FValue>` for 200k-row numeric columns when evaluating text criteria,
    /// while populating `count_indexes` so subsequent queries finish in O(1).
    fn try_stream_single_col_countif(
        &mut self,
        si: usize,
        gk: RangeKey,
        crit: &functions::Crit,
    ) -> Option<FValue> {
        if self.requested.is_some() {
            return None;
        }
        let (_, r1_i, c1_i, r2_i, c2_i) = gk;
        if c1_i != c2_i || r1_i < 0 || c1_i < 0 || r2_i < r1_i {
            return None;
        }
        let len = (r2_i - r1_i + 1) as usize;
        if len < 256
            || self.range_cache.contains_key(&gk)
            || self.shared.is_some_and(|s| s.get_range(gk).is_some())
        {
            return None;
        }
        let sheet = self.wb.sheets.get(si)?;
        let (r1, r2, col) = (r1_i as u32, r2_i as u32, c1_i as u32);
        let pages = sheet.cf_pages((r1, col, r2, col));
        let build_text_index = crit.indexable() && crit.num.is_none() && len <= 2_097_152;
        let skip_numbers_fast = crit.num.is_none() && crit.op == "=";
        let numbers_const_match = crit.num.is_none().then(|| crit.matches_number(0.0));

        // Ultra-fast single-thread O(pages) POPCNT path when ALL slabs are `ColSlab::Numbers`
        // and the criterion is a text/non-numeric criterion (`numbers_const_match.is_some()`):
        // counts 200k numeric rows via hardware POPCNT without loading a single f64 or spawning threads!
        if let Some(match_all_nums) = numbers_const_match
            && pages.iter().all(|p| p.cells.is_numbers())
        {
            let mut total_non_blank = 0usize;
            for p in &pages {
                if let crate::store::ColSlab::Numbers(ns) = p.cells.as_ref() {
                    total_non_blank += crate::store::NumberSlab::present_count_in(
                        &ns.present,
                        p.start,
                        p.end - p.start,
                    );
                }
            }
            let mut total_count = if match_all_nums { total_non_blank } else { 0 };
            let blank_rows = len - total_non_blank;
            if crit.matches(&FValue::Empty) {
                total_count += blank_rows;
            }
            if build_text_index {
                self.count_indexes
                    .insert_streamed_text(gk, 0, FxHashMap::default(), blank_rows);
            }
            self.range_reads += len;
            return Some(FValue::number(total_count as f64));
        }

        // Multi-core parallel page scan for large single-column scans (>= 16k rows) when no
        // per-Calc memo/parallel_values/scope lookups are needed (e.g. 200k numeric column scan).
        if pages.len() >= 64
            && self.memo.is_empty()
            && self.memo_overflow.is_empty()
            && self.batch_results.is_none()
            && self.parallel_values.is_none()
            && self.scope.is_none()
        {
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
            let workers = pool::max_workers().min(pages.len() / 32).clamp(1, 8);
            if workers >= 2 {
                struct WorkerOut {
                    count: usize,
                    non_blank_seen: usize,
                    empty_value_seen: usize,
                    text_entries: usize,
                    text_overflow: bool,
                    text_map: FxHashMap<String, Vec<usize>>,
                }
                let aborted = AtomicBool::new(false);
                let next_chunk = AtomicUsize::new(0);
                const PAGE_CHUNK: usize = 32;
                let num_chunks = pages.len().div_ceil(PAGE_CHUNK);
                let outputs: Vec<std::sync::Mutex<Option<WorkerOut>>> = (0..num_chunks)
                    .map(|_| std::sync::Mutex::new(None))
                    .collect();
                let pages_slice = pages.as_slice();

                let cancel_flag = self.cancel;
                let deadline_opt = self.deadline;
                pool::run_parallel(workers, |_| {
                    loop {
                        if aborted.load(Ordering::Relaxed) {
                            return;
                        }
                        if cancel_flag.is_some_and(|c| c.load(Ordering::Relaxed))
                            || deadline_opt.is_some_and(|d| std::time::Instant::now() >= d)
                        {
                            aborted.store(true, Ordering::Relaxed);
                            return;
                        }
                        let ci = next_chunk.fetch_add(1, Ordering::Relaxed);
                        if ci >= num_chunks {
                            break;
                        }
                        let ps = ci * PAGE_CHUNK;
                        let pe = (ps + PAGE_CHUNK).min(pages_slice.len());
                        let mut count = 0usize;
                        let mut non_blank_seen = 0usize;
                        let mut empty_value_seen = 0usize;
                        let mut text_map: FxHashMap<String, Vec<usize>> = FxHashMap::default();
                        let mut text_entries = 0usize;
                        let mut text_overflow = false;

                        for p in &pages_slice[ps..pe] {
                            let page_base = p.page * crate::store::PAGE_ROWS;
                            match p.cells.as_ref() {
                                crate::store::ColSlab::Numbers(ns) => {
                                    let span = p.end - p.start;
                                    if let Some(m) = numbers_const_match {
                                        let cnt = crate::store::NumberSlab::present_count_in(
                                            &ns.present,
                                            p.start,
                                            span,
                                        );
                                        non_blank_seen += cnt;
                                        if m {
                                            count += cnt;
                                        }
                                    } else if crate::store::NumberSlab::all_present_in(
                                        &ns.present,
                                        p.start,
                                        span,
                                    ) {
                                        non_blank_seen += span;
                                        for &n in &ns.values[p.start..p.end] {
                                            if crit.matches_number(n) {
                                                count += 1;
                                            }
                                        }
                                    } else {
                                        for ro in p.start..p.end {
                                            if (ns.present[ro / 64] & (1u64 << (ro % 64))) != 0 {
                                                non_blank_seen += 1;
                                                if crit.matches_number(ns.values[ro]) {
                                                    count += 1;
                                                }
                                            }
                                        }
                                    }
                                }
                                crate::store::ColSlab::Values(vs) => {
                                    vs.for_each_occupied_in(p.start, p.end, |ro, val| {
                                        match val {
                                            crate::Value::Empty => return,
                                            crate::Value::Number(_) if skip_numbers_fast => {
                                                non_blank_seen += 1;
                                                return;
                                            }
                                            _ => {}
                                        }
                                        non_blank_seen += 1;
                                        if crit.matches_value(val) {
                                            count += 1;
                                        }
                                        if build_text_index && !text_overflow {
                                            match val {
                                                crate::Value::Number(_)
                                                | crate::Value::Error(_)
                                                | crate::Value::Bool(_) => {}
                                                crate::Value::Empty => empty_value_seen += 1,
                                                crate::Value::Text(s) => {
                                                    let row_off = (page_base + ro as u32 - r1) as usize;
                                                    let key_s = if s.is_ascii() {
                                                        s.to_ascii_lowercase()
                                                    } else {
                                                        s.to_lowercase()
                                                    };
                                                    text_map.entry(key_s).or_default().push(row_off);
                                                    text_entries += 1;
                                                    if text_entries > 2_097_152 {
                                                        text_overflow = true;
                                                    }
                                                }
                                            }
                                        }
                                    });
                                }
                                crate::store::ColSlab::Mixed(cs) => {
                                    if cs
                                        .try_for_each_occupied_in(p.start, p.end, |ro, cell| {
                                            if cell.formula.is_none() {
                                                match &cell.value {
                                                    crate::Value::Empty => return Ok(()),
                                                    crate::Value::Number(_) if skip_numbers_fast => {
                                                        non_blank_seen += 1;
                                                        return Ok(());
                                                    }
                                                    _ => {}
                                                }
                                                non_blank_seen += 1;
                                                if crit.matches_value(&cell.value) {
                                                    count += 1;
                                                }
                                                if build_text_index && !text_overflow {
                                                    match &cell.value {
                                                        crate::Value::Number(_)
                                                        | crate::Value::Error(_)
                                                        | crate::Value::Bool(_) => {}
                                                        crate::Value::Empty => empty_value_seen += 1,
                                                        crate::Value::Text(s) => {
                                                            let row_off = (page_base + ro as u32 - r1) as usize;
                                                            let key_s = if s.is_ascii() {
                                                                s.to_ascii_lowercase()
                                                            } else {
                                                                s.to_lowercase()
                                                            };
                                                            text_map.entry(key_s).or_default().push(row_off);
                                                            text_entries += 1;
                                                            if text_entries > 2_097_152 {
                                                                text_overflow = true;
                                                            }
                                                        }
                                                    }
                                                }
                                                Ok(())
                                            } else {
                                                // Formula cell with no memo/scope -> abort parallel stream and fall back
                                                aborted.store(true, Ordering::Relaxed);
                                                Err(())
                                            }
                                        })
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                            }
                        }

                        *outputs[ci].lock().unwrap() = Some(WorkerOut {
                            count,
                            non_blank_seen,
                            empty_value_seen,
                            text_entries,
                            text_overflow,
                            text_map,
                        });
                    }
                });

                if aborted.load(Ordering::Relaxed) {
                    let _ = self.check_abort();
                    return None;
                }
                let mut total_count = 0usize;
                let mut total_non_blank = 0usize;
                let mut total_empty_val = 0usize;
                let mut total_text_entries = 0usize;
                let mut any_overflow = false;
                let mut merged_text: FxHashMap<String, Vec<usize>> = FxHashMap::default();
                for slot in outputs {
                    let Some(w) = slot.into_inner().unwrap() else {
                        return None;
                    };
                    total_count += w.count;
                    total_non_blank += w.non_blank_seen;
                    total_empty_val += w.empty_value_seen;
                    total_text_entries += w.text_entries;
                    any_overflow |= w.text_overflow || total_text_entries > 2_097_152;
                    if build_text_index && !any_overflow && !w.text_map.is_empty() {
                        for (k, mut rows_v) in w.text_map {
                            match merged_text.entry(k) {
                                std::collections::hash_map::Entry::Vacant(v) => {
                                    v.insert(rows_v);
                                }
                                std::collections::hash_map::Entry::Occupied(mut o) => {
                                    o.get_mut().append(&mut rows_v);
                                }
                            }
                        }
                    }
                }
                let blank_rows = len - total_non_blank;
                if crit.matches(&FValue::Empty) {
                    total_count += blank_rows;
                }
                if build_text_index && !any_overflow {
                    self.count_indexes.insert_streamed_text(
                        gk,
                        total_text_entries,
                        merged_text,
                        blank_rows + total_empty_val,
                    );
                }
                self.range_reads += len;
                return Some(FValue::number(total_count as f64));
            }
        }

        let mut count = 0usize;
        let mut non_blank_seen = 0usize;
        let mut empty_value_seen = 0usize;
        let mut text_map: FxHashMap<String, Vec<usize>> = FxHashMap::default();
        let mut text_entries = 0usize;
        let mut text_overflow = false;

        let mut pv_cursor = self.parallel_values.map(|pv| pv.col_cursor(si, col, r1));
        for (pi, p) in pages.iter().enumerate() {
            if (pi & 31) == 31 && self.check_abort() {
                return None;
            }
            let page_base = p.page * crate::store::PAGE_ROWS;
            match p.cells.as_ref() {
                crate::store::ColSlab::Numbers(ns) => {
                    let span = p.end - p.start;
                    if let Some(m) = numbers_const_match {
                        let cnt = crate::store::NumberSlab::present_count_in(
                            &ns.present,
                            p.start,
                            span,
                        );
                        non_blank_seen += cnt;
                        if m {
                            count += cnt;
                        }
                    } else if crate::store::NumberSlab::all_present_in(&ns.present, p.start, span) {
                        non_blank_seen += span;
                        for &n in &ns.values[p.start..p.end] {
                            if crit.matches_number(n) {
                                count += 1;
                            }
                        }
                    } else {
                        for ro in p.start..p.end {
                            if (ns.present[ro / 64] & (1u64 << (ro % 64))) != 0 {
                                non_blank_seen += 1;
                                if crit.matches_number(ns.values[ro]) {
                                    count += 1;
                                }
                            }
                        }
                    }
                }
                crate::store::ColSlab::Values(vs) => {
                    vs.for_each_occupied_in(p.start, p.end, |ro, val| {
                        non_blank_seen += 1;
                        if skip_numbers_fast && matches!(val, crate::Value::Number(_)) {
                            return;
                        }
                        if crit.matches_value(val) {
                            count += 1;
                        }
                        if build_text_index && !text_overflow {
                            match val {
                                crate::Value::Number(_)
                                | crate::Value::Error(_)
                                | crate::Value::Bool(_) => {}
                                crate::Value::Empty => empty_value_seen += 1,
                                crate::Value::Text(s) => {
                                    let row_off = (page_base + ro as u32 - r1) as usize;
                                    let key_s = if s.is_ascii() {
                                        s.to_ascii_lowercase()
                                    } else {
                                        s.to_lowercase()
                                    };
                                    text_map.entry(key_s).or_default().push(row_off);
                                    text_entries += 1;
                                    if text_entries > 2_097_152 {
                                        text_overflow = true;
                                    }
                                }
                            }
                        }
                    });
                }
                crate::store::ColSlab::Mixed(cs) => {
                    if cs
                        .try_for_each_occupied_in(p.start, p.end, |ro, cell| {
                            non_blank_seen += 1;
                            if cell.formula.is_none() {
                                if skip_numbers_fast && matches!(cell.value, crate::Value::Number(_)) {
                                    return Ok(());
                                }
                                if crit.matches_value(&cell.value) {
                                    count += 1;
                                }
                                if build_text_index && !text_overflow {
                                    match &cell.value {
                                        crate::Value::Number(_)
                                        | crate::Value::Error(_)
                                        | crate::Value::Bool(_) => {}
                                        crate::Value::Empty => empty_value_seen += 1,
                                        crate::Value::Text(s) => {
                                            let row_off = (page_base + ro as u32 - r1) as usize;
                                            let key_s = if s.is_ascii() {
                                                s.to_ascii_lowercase()
                                            } else {
                                                s.to_lowercase()
                                            };
                                            text_map.entry(key_s).or_default().push(row_off);
                                            text_entries += 1;
                                            if text_entries > 2_097_152 {
                                                text_overflow = true;
                                            }
                                        }
                                    }
                                }
                            } else {
                                let abs_row = page_base + ro as u32;
                                let k = (si, abs_row, col);
                                let fv = if let Some(m) = self.get_memo(k) {
                                    m.scalar()
                                } else if let Some(val) =
                                    pv_cursor.as_mut().and_then(|cur| cur.get(abs_row))
                                {
                                    val.scalar()
                                } else if self.outside_scope(k) && !callable_cache_candidate(&cell.value) {
                                    to_fvalue(&cell.value)
                                } else {
                                    return Err(());
                                };
                                if crit.matches(&fv) {
                                    count += 1;
                                }
                                if build_text_index && !text_overflow {
                                    match fv {
                                        FValue::Number(_)
                                        | FValue::Array(_)
                                        | FValue::Lambda(_)
                                        | FValue::Error(_)
                                        | FValue::Bool(_) => {}
                                        FValue::Empty => empty_value_seen += 1,
                                        FValue::Text(s) => {
                                            let row_off = (abs_row - r1) as usize;
                                            let key_s = if s.is_ascii() {
                                                s.to_ascii_lowercase()
                                            } else {
                                                s.to_lowercase()
                                            };
                                            text_map.entry(key_s).or_default().push(row_off);
                                            text_entries += 1;
                                            if text_entries > 2_097_152 {
                                                text_overflow = true;
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(())
                        })
                        .is_err()
                    {
                        return None;
                    }
                }
            }
        }

        let blank_rows = len - non_blank_seen;
        if crit.matches(&FValue::Empty) {
            count += blank_rows;
        }
        if build_text_index && !text_overflow {
            self.count_indexes.insert_streamed_text(
                gk,
                text_entries,
                text_map,
                blank_rows + empty_value_seen,
            );
        }
        self.range_reads += len;
        Some(FValue::number(count as f64))
    }

    fn shared_cond_col_internal(&mut self, rk: RangeKey) -> Option<std::sync::Arc<lookup_cache::SharedCondColumn>> {
        let (si_c, r1_c, c1_c, r2_c, c2_c) = rk;
        if c1_c != c2_c || (r2_c - r1_c + 1) < 256 || self.check_abort() {
            return None;
        }
        // 1. O(1) zero-lock per-Calc cache (both positive hits and structurally ineligible `None`).
        if let Some(hit) = self.cond_col_cache.get(&rk) {
            return hit.clone();
        }
        // 2. O(1) pass-local shared cache across concurrent workers (critical for dirty/formula overlays!).
        if let Some(s) = self.shared
            && let Some(hit) = s.get_shared_cond_col(rk)
        {
            if self.cond_col_cache.len() < 128 {
                self.cond_col_cache.insert(rk, hit.clone());
            }
            return hit;
        }
        // 3. Sharded single-flight lock so concurrent workers never build the same column twice.
        let _sf = self.shared.map(|s| {
            s.cond_build_mu[SharedCalcCaches::shard_idx(&rk)]
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        });
        if let Some(s) = self.shared
            && let Some(hit) = s.get_shared_cond_col(rk)
        {
            if self.cond_col_cache.len() < 128 {
                self.cond_col_cache.insert(rk, hit.clone());
            }
            return hit;
        }

        let sheet = self.wb.sheets.get(si_c)?;
        let col_u32 = c1_c as u32;
        let has_scope = self.scope.is_some() || self.fast_scope.is_some();
        let has_stable_overlay_src =
            has_scope || self.parallel_values.is_some() || self.batch_results.is_some();
        let has_overlay_src =
            has_stable_overlay_src || !self.memo.is_empty() || !self.memo_overflow.is_empty();
        let overlay_all_formulas = !has_scope && has_overlay_src;
        let cursor = std::cell::RefCell::new(
            self.parallel_values
                .map(|pv| pv.col_cursor(si_c, col_u32, r1_c as u32)),
        );
        let overlay_cb = |abs_row: u32| -> Option<crate::Value> {
            let k = (si_c, abs_row, col_u32);
            if let Some(m) = self.get_memo(k) {
                return Some(from_fvalue(&m.scalar()));
            }
            if let Some(cur) = cursor.borrow_mut().as_mut()
                && let Some(v) = cur.get(abs_row)
            {
                return Some(from_fvalue(&v.scalar()));
            }
            None
        };
        let eval_scope = lookup_cache::LookupEvalScope {
            scope: self.scope,
            fast_scope: self.fast_scope,
            overlay: has_overlay_src.then_some(&overlay_cb as &dyn Fn(u32) -> Option<crate::Value>),
            overlay_all_formulas,
            trust_formula_caches: self.use_cached_cells,
            cancel: self.cancel,
            deadline: self.deadline,
        };
        match sheet
            .shared_lookup
            .get_or_build_cond_column_status(sheet, rk, &eval_scope)
        {
            lookup_cache::CondBuildResult::Ready(sc, reads) => {
                self.range_reads += reads;
                if self.check_abort() {
                    return None;
                }
                if let Some(s) = self.shared {
                    s.put_shared_cond_col(rk, Some(sc.clone()));
                }
                if self.cond_col_cache.len() < 128 {
                    self.cond_col_cache.insert(rk, Some(sc.clone()));
                }
                Some(sc)
            }
            lookup_cache::CondBuildResult::Ineligible => {
                if has_stable_overlay_src && !self.check_abort() {
                    if let Some(s) = self.shared {
                        s.put_shared_cond_col(rk, None);
                    }
                    if self.cond_col_cache.len() < 128 {
                        self.cond_col_cache.insert(rk, None);
                    }
                }
                None
            }
            lookup_cache::CondBuildResult::Aborted => {
                self.aborted = true;
                None
            }
            lookup_cache::CondBuildResult::Unready => None,
        }
    }

    fn try_eval_criteria_lazy(&mut self, id: FuncId, name: &str, nodes: &[Node], si: usize) -> Option<FValue> {
        if self.check_abort() {
            return Some(FValue::Error(ErrKind::Value));
        }
        let function = match id {
            FuncId::SumIfs => 0u8,
            FuncId::CountIfs => 1,
            FuncId::AverageIf => 2,
            FuncId::AverageIfs => 3,
            FuncId::MinIfs => 4,
            FuncId::MaxIfs => 5,
            _ => return None,
        };
        let valid_arity = match function {
            1 => nodes.len() >= 2 && nodes.len().is_multiple_of(2),
            2 => (2..=3).contains(&nodes.len()),
            _ => nodes.len() >= 3 && nodes.len() % 2 == 1,
        };
        if !valid_arity {
            return None;
        }
        let mut raw_ranges: Vec<RangeKey> = Vec::with_capacity(nodes.len() / 2 + 1);
        let mut raw_criteria: Vec<FValue> = Vec::with_capacity(nodes.len() / 2);
        for (i, node) in nodes.iter().enumerate() {
            let is_crit = match function {
                1 => i % 2 == 1,
                2 => i == 1,
                _ => i > 0 && i.is_multiple_of(2),
            };
            if is_crit {
                let cv = self.eval_node(node, si);
                if self.requested.is_some() {
                    return Some(FValue::Error(ErrKind::Ref));
                }
                if self.aborted {
                    return Some(FValue::Error(ErrKind::Value));
                }
                raw_criteria.push(cv);
            } else {
                if is_3d_ref_node(node) {
                    return Some(FValue::Error(ErrKind::Value));
                }
                raw_ranges.push(self.ifs_range_key(node, si)?);
            }
        }
        if id == FuncId::AverageIf && let [criteria, amounts] = raw_ranges.as_mut_slice() {
            self.align_amount_anchor(criteria, amounts);
        }
        let skipped = match self.align_ifs_ranges(&mut raw_ranges) {
            Ok(n) => n,
            Err(e) => return Some(FValue::Error(e)),
        };

        fn split_ranges(function: u8, ranges: &[RangeKey]) -> Option<(Option<RangeKey>, &[RangeKey])> {
            match function {
                1 => Some((None, ranges)),
                2 => Some((ranges.get(1).copied().or_else(|| ranges.first().copied()), ranges.get(..1)?)),
                _ => Some((Some(*ranges.first()?), ranges.get(1..)?)),
            }
        }

        // 0. Array criteria lifting (`CA-1`): broadcast all criteria arrays and reuse one ColumnIndex batch!
        match conditional_index::broadcast_criteria_tuples(&raw_criteria) {
            Err(e) => return Some(FValue::Error(e)),
            Ok(Some((out_r, out_c, tuples))) => {
                // Safe per-column trimming only when NO tuple's criterion for that column matches Empty.
                if raw_ranges.iter().all(|r| r.2 == r.4 && r.2 >= 0) {
                    let first_len = raw_ranges.first().map(|r| r.3 - r.1).unwrap_or(0);
                    if first_len >= 511 && raw_ranges.iter().all(|r| r.3 - r.1 == first_len) {
                        let cond_slice: &[RangeKey] = match function {
                            1 => &raw_ranges,
                            2 => raw_ranges.get(..1).unwrap_or(&[]),
                            _ => raw_ranges.get(1..).unwrap_or(&[]),
                        };
                        let mut min_cap_off: Option<i64> = None;
                        for (ci, crk) in cond_slice.iter().enumerate() {
                            let any_matches_empty = tuples
                                .iter()
                                .flatten()
                                .any(|cs| cs.get(ci).is_some_and(conditional_index::CondCrit::matches_empty));
                            if !any_matches_empty {
                                let cm = self.col_max_row(crk.0, crk.2 as u32);
                                let cap_off = aligned_col_end_row(crk.1, cm, crk.3) - crk.1;
                                min_cap_off = Some(match min_cap_off {
                                    Some(prev) => prev.min(cap_off),
                                    None => cap_off,
                                });
                            }
                        }
                        if let Some(cap_off) = min_cap_off
                            && cap_off >= 255
                            && cap_off < first_len
                        {
                            for rk in &mut raw_ranges {
                                rk.3 = rk.1 + cap_off;
                            }
                        }
                    }
                }
                let (amounts, conditions) = split_ranges(function, &raw_ranges)?;
                let &(_, r1, c1, r2, c2) = raw_ranges.first()?;
                let area = ((r2 - r1 + 1) * (c2 - c1 + 1)) as usize;
                let batch = if (c2 > c1 && area > 200_000)
                    || (id == FuncId::AverageIf && (area > 200_000 || (c1 == 0 && c2 == 16_383)))
                {
                    self.scan_sparse_ifs_many_typed(function, amounts, conditions, &tuples, area)
                } else {
                    let all_single_cols_256 = raw_ranges
                        .iter()
                        .all(|r| r.2 == r.4 && (r.3 - r.1 + 1) >= 256);
                    let mut resolved_cond_cols: Vec<(
                        RangeKey,
                        std::sync::Arc<lookup_cache::SharedCondColumn>,
                    )> = Vec::new();
                    if all_single_cols_256 {
                        let mut ok = true;
                        for &rk in &raw_ranges {
                            if let Some((_, sc)) = resolved_cond_cols.iter().find(|(k, _)| *k == rk) {
                                let sc_clone = sc.clone();
                                resolved_cond_cols.push((rk, sc_clone));
                            } else if let Some(sc) = self.shared_cond_col_internal(rk) {
                                if let Some(s) = self.shared
                                    && s.get_cond_col(rk).is_none()
                                {
                                    s.put_cond_col(&conditional_index::ColumnIndex::from_shared(
                                        rk,
                                        sc.clone(),
                                    ));
                                }
                                resolved_cond_cols.push((rk, sc));
                            } else {
                                ok = false;
                                break;
                            }
                        }
                        if !ok {
                            resolved_cond_cols.clear();
                        }
                    }
                    if self.aborted {
                        return Some(FValue::Error(ErrKind::Value));
                    }
                    if all_single_cols_256 {
                        let mut match_ix = std::mem::take(&mut self.match_indexes);
                        let shared_ref = self.shared;
                        let pre_cols = &resolved_cond_cols;
                        let res = match_ix.lookup_many_typed_lazy(
                            function,
                            amounts,
                            conditions,
                            &tuples,
                            &mut |rk| {
                                if let Some(s) = shared_ref
                                    && let Some(col) = s.get_cond_col(rk)
                                {
                                    return Some(col);
                                }
                                if let Some((_, sc)) = pre_cols.iter().find(|(k, _)| *k == rk) {
                                    let ci = conditional_index::ColumnIndex::from_shared(
                                        rk,
                                        sc.clone(),
                                    );
                                    if let Some(s) = shared_ref {
                                        s.put_cond_col(&ci);
                                    }
                                    return Some(ci);
                                }
                                None
                            },
                            &mut |col| {
                                if let Some(s) = shared_ref {
                                    s.put_cond_col(col);
                                }
                            },
                            self,
                        );
                        self.match_indexes = match_ix;
                        res
                    } else {
                        None
                    }
                };
                if self.requested.is_some() {
                    return Some(FValue::Error(ErrKind::Ref));
                }
                if self.aborted {
                    return Some(FValue::Error(ErrKind::Value));
                }
                if let Some(mut vals) = batch {
                    if skipped > 0 && id == FuncId::CountIfs {
                        for (v, t_opt) in vals.iter_mut().zip(tuples.iter()) {
                            if let (FValue::Number(n), Some(cs)) = (v, t_opt)
                                && cs.iter().all(conditional_index::CondCrit::matches_empty)
                            {
                                *n += skipped as f64;
                            }
                        }
                    }
                    return Some(FValue::Array(std::sync::Arc::new(value::Array::new(
                        out_r, out_c, vals,
                    ))));
                }
                // Fallback (< 256 rows): materialize ranges once, delegate array lifting to functions.rs
                let mat_amounts = if function == 2 {
                    raw_ranges.get(1).copied()
                } else {
                    amounts
                };
                let args = match self.materialize_ifs_args_typed(
                    function,
                    mat_amounts,
                    conditions,
                    &raw_criteria,
                ) {
                    Ok(a) => a,
                    Err(e) => return Some(FValue::Error(e)),
                };
                if self.requested.is_some() {
                    return Some(FValue::Error(ErrKind::Ref));
                }
                if self.aborted {
                    return Some(FValue::Error(ErrKind::Value));
                }
                let mut res = functions::call_id_in(self.ctx, id, name, &args);
                if skipped > 0 && id == FuncId::CountIfs {
                    if let FValue::Array(arr) = res {
                        let mut data = arr.data.as_ref().clone();
                        for (v, t_opt) in data.iter_mut().zip(tuples.iter()) {
                            if let (FValue::Number(n), Some(cs)) = (v, t_opt)
                                && cs.iter().all(conditional_index::CondCrit::matches_empty)
                            {
                                *n += skipped as f64;
                            }
                        }
                        res = FValue::Array(std::sync::Arc::new(value::Array::new(
                            arr.rows, arr.cols, data,
                        )));
                    }
                }
                return Some(res);
            }
            Ok(None) => {}
        }

        let scalar_criteria: Vec<FValue> = raw_criteria.into_iter().map(|v| v.scalar()).collect();
        if scalar_criteria.iter().any(|v| functions::check_legacy_key(v).is_err()) {
            return Some(FValue::Error(ErrKind::Value));
        }
        let crits: Vec<conditional_index::CondCrit> = scalar_criteria
            .iter()
            .map(conditional_index::CondCrit::from_fvalue)
            .collect();
        let mut key = CriteriaKey {
            function,
            ranges: raw_ranges,
            criteria: scalar_criteria.iter().map(crit_cache_key).collect(),
        };

        // Cached answers describe the materialized rectangle. Different logical
        // ranges can share it, but COUNTIFS must also count matching blank tails.
        let count_blanks = skipped > 0
            && id == FuncId::CountIfs
            && crits.iter().all(conditional_index::CondCrit::matches_empty);
        let with_blank_tail = |value: FValue| match value {
            FValue::Number(n) if count_blanks => FValue::number(n + skipped as f64),
            value => value,
        };
        // Per-column used-row trimming: if at least one condition column cannot match Empty,
        // no row beyond that column's last occupied row can ever satisfy all conditions!
        if key.ranges.iter().all(|r| r.2 == r.4 && r.2 >= 0) {
            let first_len = key.ranges.first().map(|r| r.3 - r.1).unwrap_or(0);
            if first_len >= 511 && key.ranges.iter().all(|r| r.3 - r.1 == first_len) {
                let cond_slice: &[RangeKey] = match function {
                    1 => &key.ranges,
                    2 => key.ranges.get(..1).unwrap_or(&[]),
                    _ => key.ranges.get(1..).unwrap_or(&[]),
                };
                if cond_slice.len() == crits.len() {
                    let mut min_cap_off: Option<i64> = None;
                    for (crk, crit) in cond_slice.iter().zip(crits.iter()) {
                        if !crit.matches_empty() {
                            let cm = self.col_max_row(crk.0, crk.2 as u32);
                            let cap_off = aligned_col_end_row(crk.1, cm, crk.3) - crk.1;
                            min_cap_off = Some(match min_cap_off {
                                Some(prev) => prev.min(cap_off),
                                None => cap_off,
                            });
                        }
                    }
                    if let Some(cap_off) = min_cap_off
                        && cap_off >= 255
                        && cap_off < first_len
                    {
                        for rk in &mut key.ranges {
                            rk.3 = rk.1 + cap_off;
                        }
                    }
                }
            }
        }
        if let Some(v) = self.criteria_cache.get(&key) {
            self.agg_hits += 1;
            return Some(with_blank_tail(v.clone()));
        }
        if let Some(shared) = self.shared
            && let Some(v) = shared.get_criteria(&key)
        {
            if self.criteria_cache.len() >= 16_384 {
                self.criteria_cache.clear();
            }
            self.criteria_cache.insert(key, v.clone());
            self.agg_hits += 1;
            return Some(with_blank_tail(v));
        }

        let sparse_average = if id == FuncId::AverageIf {
            self.sparse_single_if_typed(
                id,
                key.ranges[0],
                key.ranges.get(1).copied(),
                &crits[0],
            )
        } else {
            None
        };

        let (amounts, conditions) = split_ranges(function, &key.ranges)?;
        let &(_, r1, c1, r2, c2) = key.ranges.first()?;
        let area = ((r2 - r1 + 1) * (c2 - c1 + 1)) as usize;

        // Fast zero-alloc check for exact-equality `GroupedCriteria` BEFORE touching `SharedCondColumn`!
        let mut grouped_numeric_buf = [false; 8];
        let mut grouped_numeric_vec: Vec<bool> = Vec::new();
        let grouped_eligible = sparse_average.is_none()
            && !(c2 > c1 && area > 200_000)
            && !(conditions.len() == 1 && crits[0].numeric_bounds().is_some())
            && key.ranges.iter().all(|r| functions::range_cell_len(*r) >= 256)
            && crits.len() == conditions.len()
            && {
                let mut ok = true;
                for (i, cc) in crits.iter().enumerate() {
                    let is_num = match &cc.kind {
                        conditional_index::CondCritKind::Number { op: "=", val }
                            if val.is_finite() =>
                        {
                            true
                        }
                        conditional_index::CondCritKind::Text {
                            op: "=",
                            lower,
                            wild: false,
                        } if !lower.is_empty() => false,
                        _ => {
                            ok = false;
                            break;
                        }
                    };
                    if crits.len() <= 8 {
                        grouped_numeric_buf[i] = is_num;
                    } else {
                        grouped_numeric_vec.push(is_num);
                    }
                }
                ok
            };
        let grouped_numeric: &[bool] = if crits.len() <= 8 {
            &grouped_numeric_buf[..crits.len()]
        } else {
            &grouped_numeric_vec
        };

        let mut ans: Option<FValue> = None;
        let mut grouped_already_attempted = false;
        if grouped_eligible {
            let group_slot = usize::from(key.function == 1);
            if let Some(local_res) = self.grouped_criteria[group_slot].try_answer_cached_typed(
                function,
                amounts,
                conditions,
                grouped_numeric,
                &crits,
            ) {
                ans = local_res;
                grouped_already_attempted = true;
            } else if let Some(s) = self.shared
                && let Some(hit) = s.get_grouped(amounts, conditions, grouped_numeric)
            {
                ans = hit.answer_typed(function, &crits);
                self.grouped_criteria[group_slot].cache_shared_entry(
                    amounts,
                    conditions,
                    grouped_numeric,
                    hit,
                );
                grouped_already_attempted = true;
            }
        }

        // Lazily resolve single-column `SharedCondColumn`s ONLY on fast-path miss!
        // `shared_cond_col_internal` hits per-Calc `cond_col_cache` -> `SharedCalcCaches::shared_cond_cols`
        // -> sharded single-flight `cond_build_mu`, so each dirty/formula column builds at most ONCE!
        let all_single_cols_256 = key
            .ranges
            .iter()
            .all(|r| r.2 == r.4 && (r.3 - r.1 + 1) >= 256);
        let mut resolved_cond_cols: Vec<(RangeKey, std::sync::Arc<lookup_cache::SharedCondColumn>)> =
            Vec::new();
        if ans.is_none()
            && all_single_cols_256
            && sparse_average.is_none()
            && !(c2 > c1 && area > 200_000)
        {
            let mut ok = true;
            for &rk in &key.ranges {
                if let Some((_, sc)) = resolved_cond_cols.iter().find(|(k, _)| *k == rk) {
                    let sc_clone = sc.clone();
                    resolved_cond_cols.push((rk, sc_clone));
                } else if let Some(sc) = self.shared_cond_col_internal(rk) {
                    if let Some(s) = self.shared
                        && s.get_cond_col(rk).is_none()
                    {
                        s.put_cond_col(&conditional_index::ColumnIndex::from_shared(rk, sc.clone()));
                    }
                    resolved_cond_cols.push((rk, sc));
                } else {
                    ok = false;
                    break;
                }
            }
            if !ok {
                resolved_cond_cols.clear();
            }
        }
        if self.aborted {
            return Some(FValue::Error(ErrKind::Value));
        }

        // 1. OrderedCriteria (<, <=, >, >=, <>) via typed `query_typed_lazy`
        if ans.is_none() {
            ans = if sparse_average.is_some() {
                sparse_average
            } else if c2 > c1 && area > 200_000 {
                self.scan_sparse_ifs_typed(function, amounts, conditions, &crits, area)
            } else if conditions.len() == 1 && crits[0].numeric_bounds().is_some() {
                let mut ordered = std::mem::take(&mut self.ordered_criteria);
                let shared_ref = self.shared;
                let wb_ref = self.wb;
                let need_mm = matches!(key.function, 4 | 5);
                let pre_cols = &resolved_cond_cols;
                let res = ordered.query_typed_lazy(
                    function,
                    amounts,
                    conditions[0],
                    &crits[0],
                    false,
                    &mut |vr, cr| shared_ref.and_then(|s| s.get_ordered(vr, cr, need_mm)),
                    &mut |vr, cr, built| {
                        if let Some(s) = shared_ref {
                            s.put_ordered(vr, cr, need_mm, built);
                        }
                    },
                    &mut |rk| {
                        rk.2 == rk.4
                            && wb_ref
                                .sheets
                                .get(rk.0)
                                .is_some_and(|sh| sh.shared_lookup.has_cond_column(rk))
                    },
                    &mut |vr, cr, mm| {
                        let _sf = shared_ref.map(|s| {
                            s.ordered_cond_mu[SharedCalcCaches::shard_idx(&(vr, cr, mm))]
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                        });
                        if let Some(s) = shared_ref
                            && let Some(hit) = s.get_ordered(vr, cr, mm)
                        {
                            return Some(hit);
                        }
                        let cond_sc = pre_cols.iter().find(|(k, _)| *k == cr).map(|(_, c)| c)?;
                        let val_sc = match vr {
                            Some(v) => Some(pre_cols.iter().find(|(k, _)| *k == v).map(|(_, c)| c)?),
                            None => None,
                        };
                        wb_ref
                            .sheets
                            .get(cr.0)
                            .and_then(|sh| {
                                sh.shared_lookup.get_or_build_ordered_persistent(
                                    vr,
                                    cr,
                                    mm,
                                    cond_sc,
                                    val_sc,
                                )
                            })
                            .or_else(|| {
                                conditional_index::BuiltOrdered::build_from_cond(
                                    cond_sc,
                                    val_sc.map(std::sync::Arc::as_ref),
                                    mm,
                                )
                                .map(std::sync::Arc::new)
                            })
                    },
                    &mut |rk| {
                        let len = ((rk.3 - rk.1 + 1) as usize).saturating_mul((rk.4 - rk.2 + 1) as usize);
                        self.materialize_range(rk, len).ok()
                    },
                );
                self.ordered_criteria = ordered;
                res
            } else {
                None
            };
        }
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        if self.aborted {
            return Some(FValue::Error(ErrKind::Value));
        }

        // 2. GroupedCriteria (multi-column exact equality group-by hash table, direct typed zero-roundtrip!)
        // Cross-bucket #99: bail on numeric criteria whose condition column contains non-coerced text
        // (formatted numbers/dates) checked in O(1) via `SharedCondColumn::has_non_coerced_text`.
        let grouped_safe_for_formatted_text = !crits.iter().enumerate().any(|(ci, cc)| {
            matches!(cc.kind, conditional_index::CondCritKind::Number { op: "=", .. })
                && conditions.get(ci).is_some_and(|rk| {
                    resolved_cond_cols
                        .iter()
                        .find(|(k, _)| *k == *rk)
                        .is_some_and(|(_, sc)| sc.has_non_num && sc.has_non_coerced_text)
                })
        });
        if ans.is_none()
            && grouped_eligible
            && !grouped_already_attempted
            && grouped_safe_for_formatted_text
        {
            let group_slot = usize::from(key.function == 1);
            let mut grouped = std::mem::take(&mut self.grouped_criteria[group_slot]);
            let shared_ref = self.shared;
            let wb_ref = self.wb;
            let cancel_ref = self.cancel;
            let deadline_ref = self.deadline;
            let pre_cols = &resolved_cond_cols;
            let res = grouped.lookup_typed_lazy(
                function,
                amounts,
                conditions,
                &crits,
                &mut |vr, cr, nm| {
                    if let Some(hit) = shared_ref.and_then(|s| s.get_grouped(vr, cr, nm)) {
                        return Some(hit);
                    }
                    if !pre_cols.is_empty() {
                        let mut c_scs = Vec::with_capacity(cr.len());
                        for &rk in cr {
                            c_scs.push(pre_cols.iter().find(|(k, _)| *k == rk)?.1.clone());
                        }
                        let v_sc = match vr {
                            Some(v) => Some(pre_cols.iter().find(|(k, _)| *k == v)?.1.clone()),
                            None => None,
                        };
                        let sh_idx = cr.first()?.0;
                        if let Some(hit) = wb_ref.sheets.get(sh_idx).and_then(|sh| {
                            sh.shared_lookup
                                .get_grouped_persistent(vr, cr, nm, &c_scs, v_sc.as_ref())
                        }) {
                            if let Some(s) = shared_ref {
                                s.put_grouped(vr, cr.to_vec(), nm.to_vec(), hit.clone());
                            }
                            return Some(hit);
                        }
                    }
                    None
                },
                &mut |vr, cr, nm, built| {
                    if let Some(s) = shared_ref {
                        s.put_grouped(vr, cr, nm, built);
                    }
                },
                &mut |vr, cr, nm, limit| {
                    if pre_cols.is_empty() {
                        return None;
                    }
                    let _sf = shared_ref.map(|s| {
                        s.grouped_build_mu[SharedCalcCaches::shard_idx(&(vr, cr))]
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                    });
                    if let Some(s) = shared_ref
                        && let Some(hit) = s.get_grouped(vr, cr, nm)
                    {
                        return Some(hit);
                    }
                    let mut c_scs = Vec::with_capacity(cr.len());
                    for &rk in cr {
                        c_scs.push(pre_cols.iter().find(|(k, _)| *k == rk)?.1.clone());
                    }
                    let v_sc = match vr {
                        Some(v) => Some(pre_cols.iter().find(|(k, _)| *k == v)?.1.clone()),
                        None => None,
                    };
                    if let Some(&first_cr) = cr.first()
                        && let Some(hit) = wb_ref.sheets.get(first_cr.0).and_then(|sh| {
                            sh.shared_lookup
                                .get_grouped_persistent(vr, cr, nm, &c_scs, v_sc.as_ref())
                        })
                    {
                        if let Some(s) = shared_ref {
                            s.put_grouped(vr, cr.to_vec(), nm.to_vec(), hit.clone());
                        }
                        return Some(hit);
                    }
                    let built = std::sync::Arc::new(functions::BuiltGroups::build_from_cond_cols(
                        &c_scs,
                        v_sc.as_deref(),
                        nm,
                        limit,
                        cancel_ref,
                        deadline_ref,
                    )?);
                    if let Some(&first_cr) = cr.first()
                        && let Some(sh) = wb_ref.sheets.get(first_cr.0)
                    {
                        sh.shared_lookup.put_grouped_persistent(
                            vr,
                            cr.to_vec(),
                            nm.to_vec(),
                            c_scs,
                            v_sc,
                            built.clone(),
                        );
                    }
                    Some(built)
                },
                &mut |rk| {
                    let len = ((rk.3 - rk.1 + 1) as usize).saturating_mul((rk.4 - rk.2 + 1) as usize);
                    self.materialize_range(rk, len).ok()
                },
            );
            self.grouped_criteria[group_slot] = grouped;
            ans = res;
        }
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        if self.aborted {
            return Some(FValue::Error(ErrKind::Value));
        }

        // 3. MatchIndexes (typed `lookup_typed_lazy` with persistent 256-row page cache)
        if ans.is_none() {
            let mut match_ix = std::mem::take(&mut self.match_indexes);
            let shared_ref = self.shared;
            let pre_cols = &resolved_cond_cols;
            let res = match_ix.lookup_typed_lazy(
                function,
                amounts,
                conditions,
                &crits,
                &mut |rk| {
                    if let Some(s) = shared_ref
                        && let Some(col) = s.get_cond_col(rk)
                    {
                        return Some(col);
                    }
                    if let Some((_, sc)) = pre_cols.iter().find(|(k, _)| *k == rk) {
                        let ci = conditional_index::ColumnIndex::from_shared(rk, sc.clone());
                        if let Some(s) = shared_ref {
                            s.put_cond_col(&ci);
                        }
                        return Some(ci);
                    }
                    None
                },
                &mut |col| {
                    if let Some(s) = shared_ref {
                        s.put_cond_col(col);
                    }
                },
                self,
            );
            self.match_indexes = match_ix;
            ans = res;
        }
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        if self.aborted {
            return Some(FValue::Error(ErrKind::Value));
        }

        // 4. Fallback for < 256-row ranges: materialize only this query's columns with raw typed criteria
        let out = match ans {
            Some(v) => v,
            None => {
                let mat_amounts = if function == 2 {
                    key.ranges.get(1).copied()
                } else {
                    amounts
                };
                let args = match self.materialize_ifs_args_typed(
                    function,
                    mat_amounts,
                    conditions,
                    &scalar_criteria,
                ) {
                    Ok(args) => args,
                    Err(e) => return Some(FValue::Error(e)),
                };
                if self.requested.is_some() {
                    return Some(FValue::Error(ErrKind::Ref));
                }
                if self.aborted {
                    return Some(FValue::Error(ErrKind::Value));
                }
                functions::call_id_in(self.ctx, id, name, &args)
            }
        };
        if self.requested.is_none() && !self.aborted {
            if let Some(s) = self.shared {
                s.put_criteria(key.clone(), out.clone());
            }
            if self.criteria_cache.len() >= 16_384 {
                self.criteria_cache.clear();
            }
            self.criteria_cache.insert(key, out.clone());
            self.agg_miss += 1;
        }
        Some(with_blank_tail(out))
    }

    fn cache_get(&mut self, key: RangeKey) -> Option<std::sync::Arc<Vec<FValue>>> {
        let (values, last) = self.range_cache.get_mut(&key)?;
        self.cache_order.remove(&(*last, key));
        self.cache_clock += 1;
        *last = self.cache_clock;
        self.cache_order.insert((*last, key));
        Some(values.clone())
    }

    fn cache_put(&mut self, key: RangeKey, vals: std::sync::Arc<Vec<FValue>>) -> std::sync::Arc<Vec<FValue>> {
        const LIMIT: usize = 4_000_000;
        if self.requested.is_some() || vals.len() > LIMIT { return vals; }
        if let Some(existing) = self.cache_get(key) { return existing; }
        while self.cache_vals + vals.len() > LIMIT {
            let Some((_, oldest)) = self.cache_order.pop_first() else { break };
            self.cache_vals -= self.range_cache.remove(&oldest).unwrap().0.len();
        }
        self.cache_clock += 1;
        self.cache_vals += vals.len();
        self.cache_order.insert((self.cache_clock, key));
        self.range_cache.insert(key, (vals.clone(), self.cache_clock));
        vals
    }

    fn prefix_range_resolved(&mut self, si: usize, rr: &ResolvedRange<'_>) -> Option<(PrefixKey, i64)> {
        if rr.a_row < 0 || rr.a_col < 0 { return None; }
        let (vertical, start, end, anchored) = if rr.a_col == rr.b_col && rr.a_row <= rr.b_row {
            (true, rr.a_row, rr.b_row, rr.a_row_abs && !rr.b_row_abs)
        } else if rr.a_row == rr.b_row && rr.a_col <= rr.b_col {
            (false, rr.a_col, rr.b_col, rr.a_col_abs && !rr.b_col_abs)
        } else {
            return None;
        };
        let key = (si, rr.a_row, rr.a_col, vertical);
        let defer_single_large_in_scope =
            self.scope.is_some() && vertical && (end - start >= 256);
        if (!anchored || defer_single_large_in_scope) && !self.sum_prefixes.contains_key(&key) {
            if self.sum_ends.len() >= 1024 { self.sum_ends.clear(); }
            let previous = self.sum_ends.insert(key, end);
            if previous.is_none_or(|last| last == end) { return None; }
        }
        let whole_axis = if vertical { 1_048_575 } else { 16_383 };
        if (start == 0 && end == whole_axis) || end - start >= 200_000 {
            let (max_row, max_col) = self.sheet_bounds(si);
            if (vertical && rr.a_col > i64::from(max_col)) || (!vertical && rr.a_row > i64::from(max_row)) {
                return None;
            }
            return Some((key, end.min(i64::from(if vertical { max_row } else { max_col }))));
        }
        Some((key, end))
    }

    fn prefix_agg(&mut self, id: FuncId, key: PrefixKey, end: i64) -> FValue {
        let (si, row, col, vertical) = key;
        let start = if vertical { row } else { col };
        if end < start {
            return match id {
                FuncId::Average => FValue::Error(ErrKind::Div0),
                _ => FValue::number(0.0),
            };
        }
        let range = if vertical { (si, row, col, end, col) } else { (si, row, col, row, end) };
        let length = (end - start + 1) as usize;
        let mut prefix = self.sum_prefixes.remove(&key).unwrap_or_default();
        self.prefix_values -= prefix.len();
        let mut stats = prefix.last().copied().unwrap_or_default();
        let mut cells = RangeRemainder { range, offsets: prefix.len()..length };
        while let Some((si, r, c)) = cells.next() {
            self.range_reads += 1;
            let value = self.cell_value(si, r, c).scalar();
            if self.requested.is_some() {
                self.range_remainder = Some(cells);
                return FValue::Error(ErrKind::Ref);
            }
            match value {
                FValue::Empty => {}
                FValue::Number(v) => {
                    stats.non_empty += 1;
                    stats.num_count += 1;
                    stats.sum.push(v);
                    if v < stats.min {
                        stats.min = v;
                    }
                    if v > stats.max {
                        stats.max = v;
                    }
                }
                FValue::Error(e) => {
                    stats.non_empty += 1;
                    if stats.first_err.is_none() {
                        stats.first_err = Some(e);
                    }
                }
                _ => {
                    stats.non_empty += 1;
                }
            }
            prefix.push(stats);
        }
        let result = prefix[length - 1];
        if self.prefix_values + prefix.len() > 1_048_576 {
            self.sum_prefixes.clear();
            self.prefix_values = 0;
        }
        if let Some(nested) = self.sum_prefixes.insert(key, prefix) {
            self.prefix_values -= nested.len();
        }
        self.prefix_values += self.sum_prefixes[&key].len();
        match id {
            FuncId::Count => FValue::number(result.num_count as f64),
            FuncId::CountA => FValue::number(result.non_empty as f64),
            FuncId::Sum => match result.first_err {
                Some(e) => FValue::Error(e),
                None => FValue::number(result.sum.finish()),
            },
            FuncId::Average => match result.first_err {
                Some(e) => FValue::Error(e),
                None if result.num_count == 0 => FValue::Error(ErrKind::Div0),
                None => FValue::number(result.sum.finish() / result.num_count as f64),
            },
            FuncId::Max => match result.first_err {
                Some(e) => FValue::Error(e),
                None if result.num_count == 0 => FValue::number(0.0),
                None => FValue::number(result.max),
            },
            FuncId::Min => match result.first_err {
                Some(e) => FValue::Error(e),
                None if result.num_count == 0 => FValue::number(0.0),
                None => FValue::number(result.min),
            },
            _ => FValue::Error(ErrKind::Value),
        }
    }

    /// 表的实际使用范围（通过 Store 页索引 O(pages) 获取，避免全表逐格遍历或 A:A 展开 104 万格）
    fn sheet_bounds(&mut self, si: usize) -> (u32, u32) {
        if let Some(b) = self.bounds.get(&si) {
            return *b;
        }
        let b = self
            .wb
            .sheets
            .get(si)
            .and_then(|sheet| sheet.used_bounds())
            .map(|(_, _, mr, mc)| (mr, mc))
            .unwrap_or((0, 0));
        self.bounds.insert(si, b);
        b
    }

    /// 单列精确非空末行（通过 Store `page_bits` + `prev_occupied_before` O(1) 位图获取并缓存）
    fn col_max_row(&mut self, si: usize, col: u32) -> u32 {
        if let Some(&r) = self.col_bounds.get(&(si, col)) {
            return r;
        }
        let (sheet_max_r, _) = self.sheet_bounds(si);
        let r = self
            .wb
            .sheets
            .get(si)
            .and_then(|sheet| sheet.next_occupied_in_col(col, sheet_max_r.saturating_add(1), false))
            .unwrap_or(0);
        self.col_bounds.insert((si, col), r);
        r
    }

    fn get_shared_approx_col(
        &mut self,
        si: usize,
        r1: i64,
        c1: i64,
        r2: i64,
        c2: i64,
    ) -> Option<std::sync::Arc<lookup_cache::SharedApproxCol>> {
        if c1 != c2
            || r1 < 0
            || c1 < 0
            || r2 < r1
            || (r2 - r1) < 255
            || self.wb.precision_as_displayed
            || self.requested.is_some()
        {
            return None;
        }
        let rk = (si, r1, c1, r2, c2);
        if let Some(cached) = self.approx_col_cache.get(&rk) {
            return cached.clone();
        }
        let has_scope = self.scope.is_some() || self.fast_scope.is_some();
        let has_overlay_src = has_scope
            || self.parallel_values.is_some()
            || self.batch_results.is_some()
            || !self.memo.is_empty()
            || !self.memo_overflow.is_empty();
        let overlay_all_formulas = !has_scope && has_overlay_src;
        let eval_scope = lookup_cache::LookupEvalScope {
            scope: self.scope,
            fast_scope: self.fast_scope,
            overlay: None,
            overlay_all_formulas,
            trust_formula_caches: self.use_cached_cells,
            cancel: self.cancel,
            deadline: self.deadline,
        };
        let sheet = &self.wb.sheets[si];
        let res = sheet.shared_lookup.get_or_build_approx_col(sheet, rk, &eval_scope);
        match res {
            Some((col, reads)) => {
                self.range_reads += reads;
                if self.approx_col_cache.len() >= 128 {
                    self.approx_col_cache.clear();
                }
                self.approx_col_cache.insert(rk, Some(col.clone()));
                Some(col)
            }
            None => {
                if self.approx_col_cache.len() < 128 {
                    self.approx_col_cache.insert(rk, None);
                }
                None
            }
        }
    }

    fn approximate_match_vertical_fast(
        &mut self,
        si: usize,
        r1: i64,
        c1: i64,
        r2: i64,
        key: &FValue,
        ascending: bool,
    ) -> Option<Option<usize>> {
        let sc = self.get_shared_approx_col(si, r1, c1, r2, c1)?;
        let Some(kind) = functions::LookupKind::of(key) else {
            return Some(None);
        };
        let (pos, is_desc_sorted) = sc.positions_for_kind(kind);
        Some(functions::search_sorted_fast(
            &sc.data,
            sc.len,
            1,
            pos.as_deref().map(Vec::as_slice),
            key,
            ascending,
            *is_desc_sorted,
        ))
    }

    fn get_or_build_approx_positions(
        &mut self,
        range: RangeKey,
        data: &[FValue],
        n: usize,
        stride: usize,
        key: &FValue,
    ) -> Option<lookup_cache::ApproxPosResult> {
        let kind = functions::LookupKind::of(key)?;
        Some(self.get_or_build_approx_positions_kind(range, data, n, stride, kind))
    }

    fn get_or_build_approx_positions_kind(
        &mut self,
        range: RangeKey,
        data: &[FValue],
        n: usize,
        stride: usize,
        kind: functions::LookupKind,
    ) -> lookup_cache::ApproxPosResult {
        const MAX_POSITIONS: usize = 1_048_576;
        let index = (range, stride, kind);
        if let Some(pos) = self.approx_positions.get(&index) {
            return pos.clone();
        }
        if let Some(shared) = self.shared
            && let Some(pos) = shared.get_approx(&index)
        {
            if self.approx_positions.len() < 4096 {
                self.approx_positions.insert(index, pos.clone());
            }
            return pos;
        }
        let _sf = self.shared.map(|s| {
            s.lookup_build_mu[SharedCalcCaches::shard_idx(&index)]
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        });
        if let Some(shared) = self.shared
            && let Some(pos) = shared.get_approx(&index)
        {
            if self.approx_positions.len() < 4096 {
                self.approx_positions.insert(index, pos.clone());
            }
            return pos;
        }
        let (raw_pos, is_desc_sorted) = kind.positions_with_desc_sorted(data, n, stride);
        let pos: lookup_cache::ApproxPosResult = (raw_pos.map(std::sync::Arc::new), is_desc_sorted);
        let count = pos.0.as_ref().map_or(0, |v| v.len());
        if count <= MAX_POSITIONS && self.requested.is_none() {
            if let Some(shared) = self.shared {
                shared.put_approx(index, pos.clone());
            }
            if self.position_count + count > MAX_POSITIONS || self.approx_positions.len() >= 4096 {
                self.approx_positions.clear();
                self.position_count = 0;
            }
            self.position_count += count;
            self.approx_positions.insert(index, pos.clone());
        }
        pos
    }

    fn get_or_build_xlookup_sorted(
        &mut self,
        range: RangeKey,
        data: &[FValue],
        n: usize,
        stride: usize,
    ) -> lookup_cache::XLookupSortedIndex {
        let key = (range, stride);
        if let Some(s) = self.xlookup_sorted_cache.get(&key) {
            return s.clone();
        }
        if let Some(shared) = self.shared
            && let Some(s) = shared.get_xlookup_sorted(&key)
        {
            if self.xlookup_sorted_cache.len() < 256 {
                self.xlookup_sorted_cache.insert(key, s.clone());
            }
            return s;
        }
        let _sf = self.shared.map(|s| {
            s.lookup_build_mu[SharedCalcCaches::shard_idx(&key)]
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        });
        if let Some(shared) = self.shared
            && let Some(s) = shared.get_xlookup_sorted(&key)
        {
            if self.xlookup_sorted_cache.len() < 256 {
                self.xlookup_sorted_cache.insert(key, s.clone());
            }
            return s;
        }
        let built = std::sync::Arc::new(functions::xlookup_build_sorted_index(data, n, stride));
        if self.requested.is_none() && !self.aborted {
            if let Some(shared) = self.shared {
                shared.put_xlookup_sorted(key, built.clone());
            }
            if self.xlookup_sorted_cache.len() >= 256 {
                self.xlookup_sorted_cache.clear();
            }
            self.xlookup_sorted_cache.insert(key, built.clone());
        }
        built
    }

    fn approximate_match(
        &mut self, range: RangeKey, data: &[FValue], n: usize, stride: usize, key: &FValue, ascending: bool,
    ) -> Option<usize> {
        let (pos, is_desc_sorted) = self.get_or_build_approx_positions(range, data, n, stride, key)?;
        functions::search_sorted_fast(
            data,
            n,
            stride,
            pos.as_deref().map(Vec::as_slice),
            key,
            ascending,
            is_desc_sorted,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn find_wildcard_fast(
        &mut self,
        idx: usize,
        sr1: i64,
        sc1: i64,
        sr2: i64,
        sc2: i64,
        vertical: bool,
        ext_target: Option<(usize, usize)>,
        lr: &ResolvedRange<'_>,
        exact_hash: &mut Option<lookup_cache::Index>,
        search_grid: &mut Option<(usize, usize, std::sync::Arc<Vec<FValue>>)>,
        pat: &str,
        reverse: bool,
    ) -> Result<Option<usize>, ErrKind> {
        let rk = (idx, sr1, sc1, sr2, sc2);
        let cache_key = (ext_target.is_none()).then(|| (rk, reverse, pat.to_ascii_lowercase()));
        if let Some(ref ck) = cache_key
            && let Some(shared) = self.shared
            && let Some(hit) = shared.get_wildcard_hit(ck)
        {
            return Ok(hit);
        }
        let span = if vertical {
            (sr2 - sr1 + 1).max(0) as usize
        } else {
            (sc2 - sc1 + 1).max(0) as usize
        };
        if ext_target.is_none() && span >= 64 && self.grid_key_coords(idx, sr1, sc1, sr2, sc2).is_some() {
            if exact_hash.is_none() {
                *exact_hash = Some(self.lookup_hash_coords(idx, sr1, sc1, sr2, sc2, vertical));
            }
            if let Some(ix) = exact_hash.as_ref() {
                let hit = ix.find_wildcard(pat, reverse);
                if let Some(ck) = cache_key
                    && let Some(shared) = self.shared
                {
                    shared.put_wildcard_hit(ck, hit);
                }
                return Ok(hit);
            }
        }
        let (s_rows, s_cols, data) = if let Some(g) = search_grid.as_ref() {
            g.clone()
        } else {
            let built = if ext_target.is_some() {
                match self.link_range_coords(
                    lr.book.as_deref(),
                    lr.sheet.as_deref(),
                    sr1,
                    sc1,
                    sr2,
                    sc2,
                ) {
                    Ok(Arg::Range { values, rows, cols }) => (rows, cols, values),
                    _ => return Err(ErrKind::Ref),
                }
            } else {
                self.cached_grid_coords(idx, sr1, sc1, sr2, sc2)
            };
            *search_grid = Some(built.clone());
            built
        };
        let n = if vertical { s_rows } else { s_cols };
        let stride = if vertical { s_cols.max(1) } else { 1 };
        let hit = if reverse {
            (0..n).rev().find(|&i| {
                matches!(
                    data.get(i * stride),
                    Some(FValue::Text(a)) if functions::wildcard_match_ci(pat, a)
                )
            })
        } else {
            (0..n).find(|&i| {
                matches!(
                    data.get(i * stride),
                    Some(FValue::Text(a)) if functions::wildcard_match_ci(pat, a)
                )
            })
        };
        if let Some(ck) = cache_key
            && let Some(shared) = self.shared
        {
            shared.put_wildcard_hit(ck, hit);
        }
        Ok(hit)
    }

    /// Extract a flat sequence of concat / single-column transform terms from `A:A&B:B`,
    /// `A1:A100&"-"&B1:B100`, `TRIM(A:A)`, `UPPER(A:A)&"-"&LEFT(B:B,3)`, etc.
    /// (including parser-flattened `InternalBinChain` of `BinOp::Concat`).
    fn collect_concat_terms<'n>(&mut self, node: &'n Node, si: usize, out: &mut Vec<ExprColTerm>) -> bool {
        match node {
            Node::Binary(BinOp::Concat, l, r) => {
                self.collect_concat_terms(l, si, out) && self.collect_concat_terms(r, si, out)
            }
            Node::Func(f, items) if f.id() == FuncId::InternalBinChain && items.len() >= 3 && items.len() % 2 == 1 => {
                if !self.collect_concat_terms(&items[0], si, out) {
                    return false;
                }
                let mut i = 1usize;
                while i + 1 < items.len() {
                    if binop_from_node(&items[i]) != Some(BinOp::Concat) {
                        return false;
                    }
                    if !self.collect_concat_terms(&items[i + 1], si, out) {
                        return false;
                    }
                    i += 2;
                }
                true
            }
            Node::Func(f, items) if !items.is_empty() => {
                if self.env_stack.iter().any(|env| env.contains_key(f.as_str())) {
                    return false;
                }
                let Some(rr) = self.resolve_range_node(&items[0], si) else {
                    return false;
                };
                if rr.is_ext() || rr.sheet2.is_some() {
                    return false;
                }
                let Ok(t_si) = self.sheet_index(rr.sheet.as_deref(), si) else {
                    return false;
                };
                let (r1, c1, r2, c2) = (rr.r1(), rr.c1(), rr.r2(), rr.c2());
                if r1 < 0 || c1 < 0 || r2 < r1 || c1 != c2 {
                    return false;
                }
                let rk = (t_si, r1, c1, r2, c2);
                let op = match (f.id(), f.as_str(), items.len()) {
                    (FuncId::Trim, _, 1) => ColTransformOp::Trim,
                    (FuncId::Other, "CLEAN", 1) => ColTransformOp::Clean,
                    (FuncId::Upper, _, 1) => ColTransformOp::Upper,
                    (FuncId::Lower, _, 1) => ColTransformOp::Lower,
                    (FuncId::Value, _, 1) => ColTransformOp::Value,
                    (FuncId::Text, _, 2) => {
                        let fv = self.eval_node(&items[1], si);
                        if self.requested.is_some()
                            || matches!(fv, FValue::Array(ref a) if a.rows > 1 || a.cols > 1)
                        {
                            return false;
                        }
                        let Ok(fmt) = fv.scalar().to_text() else {
                            return false;
                        };
                        ColTransformOp::Text(fmt)
                    }
                    (FuncId::Left, _, 1) => ColTransformOp::Left(1),
                    (FuncId::Right, _, 1) => ColTransformOp::Right(1),
                    (FuncId::Left | FuncId::Right, _, 2) => {
                        let nv = self.eval_node(&items[1], si);
                        if self.requested.is_some()
                            || matches!(nv, FValue::Array(ref a) if a.rows > 1 || a.cols > 1)
                        {
                            return false;
                        }
                        let Ok(nf) = nv.scalar().to_number() else {
                            return false;
                        };
                        if !nf.is_finite() || nf < 0.0 || nf > 1_000_000.0 {
                            return false;
                        }
                        let n = nf as usize;
                        if f.id() == FuncId::Left {
                            ColTransformOp::Left(n)
                        } else {
                            ColTransformOp::Right(n)
                        }
                    }
                    (FuncId::Mid, _, 3) => {
                        let sv = self.eval_node(&items[1], si);
                        if self.requested.is_some()
                            || matches!(sv, FValue::Array(ref a) if a.rows > 1 || a.cols > 1)
                        {
                            return false;
                        }
                        let Ok(sf) = sv.scalar().to_number() else {
                            return false;
                        };
                        if !sf.is_finite() || sf < 1.0 || sf > 1_000_000.0 {
                            return false;
                        }
                        let nv = self.eval_node(&items[2], si);
                        if self.requested.is_some()
                            || matches!(nv, FValue::Array(ref a) if a.rows > 1 || a.cols > 1)
                        {
                            return false;
                        }
                        let Ok(nf) = nv.scalar().to_number() else {
                            return false;
                        };
                        if !nf.is_finite() || nf < 0.0 || nf > 1_000_000.0 {
                            return false;
                        }
                        ColTransformOp::Mid(sf as usize, nf as usize)
                    }
                    _ => return false,
                };
                out.push(ExprColTerm::Transformed(op, rk));
                true
            }
            Node::Text(s) => {
                out.push(ExprColTerm::Lit(s.to_string()));
                true
            }
            Node::Number(n) => {
                out.push(ExprColTerm::Lit(format_concat_number(*n)));
                true
            }
            Node::Bool(b) => {
                out.push(ExprColTerm::Lit(if *b { "TRUE".into() } else { "FALSE".into() }));
                true
            }
            _ => {
                let Some(rr) = self.resolve_range_node(node, si) else {
                    return false;
                };
                if rr.is_ext() || rr.sheet2.is_some() {
                    return false;
                }
                let Ok(t_si) = self.sheet_index(rr.sheet.as_deref(), si) else {
                    return false;
                };
                let (r1, c1, r2, c2) = (rr.r1(), rr.c1(), rr.r2(), rr.c2());
                if r1 < 0 || c1 < 0 || r2 < r1 || c1 != c2 {
                    return false;
                }
                out.push(ExprColTerm::Col((t_si, r1, c1, r2, c2)));
                true
            }
        }
    }

    fn build_expr_concat_lookup_index(
        &mut self,
        terms: &[ExprColTerm],
        eff_rows: usize,
    ) -> lookup_cache::Index {
        // Crop each multi-row column term to `eff_rows` (preserving 1-row scalar broadcast terms).
        let mut key: ExprLookupKey = Vec::with_capacity(terms.len());
        for t in terms {
            match t {
                ExprColTerm::Lit(s) => key.push(ExprColTerm::Lit(s.clone())),
                ExprColTerm::Col((t_si, r1, c1, r2, c2)) => {
                    let h = (*r2 - *r1 + 1) as usize;
                    let er2 = if h == 1 {
                        *r1
                    } else {
                        (*r1 + eff_rows as i64 - 1).min(*r2)
                    };
                    key.push(ExprColTerm::Col((*t_si, *r1, *c1, er2, *c2)));
                }
                ExprColTerm::Transformed(op, (t_si, r1, c1, r2, c2)) => {
                    let h = (*r2 - *r1 + 1) as usize;
                    let er2 = if h == 1 {
                        *r1
                    } else {
                        (*r1 + eff_rows as i64 - 1).min(*r2)
                    };
                    key.push(ExprColTerm::Transformed(op.clone(), (*t_si, *r1, *c1, er2, *c2)));
                }
            }
        }
        if let Some(ix) = self.expr_lookup_index.get(&key) {
            return ix.clone();
        }
        if let Some(shared) = self.shared
            && let Some(ix) = shared.get_expr_lookup(&key)
        {
            if self.expr_lookup_index.len() < 64 {
                self.expr_lookup_index.insert(key, ix.clone());
            }
            return ix;
        }
        let _sf = self.shared.map(|s| {
            s.lookup_build_mu[SharedCalcCaches::shard_idx(&key)]
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        });
        if let Some(shared) = self.shared
            && let Some(ix) = shared.get_expr_lookup(&key)
        {
            if self.expr_lookup_index.len() < 64 {
                self.expr_lookup_index.insert(key, ix.clone());
            }
            return ix;
        }

        // Single-term wrapped column (e.g. `TRIM(A:A)`, `VALUE(A:A)`, `LEFT(A:A,3)`):
        // preserve native `FValue` type directly in `LookupMap` (so `VALUE(...)` matches numbers!).
        if key.len() == 1
            && let ExprColTerm::Transformed(op, (t_si, r1, c1, er2, _)) = &key[0]
        {
            let (_, _, data) = self.cached_grid_coords(*t_si, *r1, *c1, *er2, *c1);
            if self.requested.is_some() {
                return lookup_cache::Index::default();
            }
            let (num_cap, text_cap) = if matches!(op, ColTransformOp::Value) {
                (eff_rows, 0)
            } else {
                (0, eff_rows)
            };
            let mut map = lookup_cache::LookupMap::with_typed_capacity(num_cap, text_cap);
            for i in 0..eff_rows {
                if (i & 4095) == 4095 && self.check_abort() {
                    return lookup_cache::Index::default();
                }
                let v = data.get(i).unwrap_or(&FValue::Empty);
                let tv = op.apply(self.ctx, v);
                map.insert_next(lookup_cache::LookupKey::from_fvalue(&tv), i as u32);
            }
            let index = std::sync::Arc::new(map);
            if self.requested.is_none() && !self.aborted {
                if let Some(shared) = self.shared {
                    shared.put_expr_lookup(key.clone(), &index);
                }
                if self.expr_lookup_index.len() >= 64 {
                    self.expr_lookup_index.clear();
                }
                self.expr_lookup_index.insert(key, index.clone());
            }
            return index;
        }

        enum LoadedTerm {
            Lit(String),
            Scalar(Result<String, ErrKind>),
            Col(std::sync::Arc<Vec<FValue>>),
            TransformedCol(ColTransformOp, std::sync::Arc<Vec<FValue>>),
        }
        let mut loaded = Vec::with_capacity(key.len());
        for t in &key {
            match t {
                ExprColTerm::Lit(s) => loaded.push(LoadedTerm::Lit(s.clone())),
                ExprColTerm::Col((t_si, r1, c1, er2, _)) => {
                    if *er2 == *r1 {
                        let v = self.cell_value(*t_si, *r1 as u32, *c1 as u32).scalar();
                        loaded.push(LoadedTerm::Scalar(
                            concat_operand_text(&v).map(|ct| ct.as_ref().to_owned()),
                        ));
                    } else {
                        let (_, _, data) = self.cached_grid_coords(*t_si, *r1, *c1, *er2, *c1);
                        loaded.push(LoadedTerm::Col(data));
                    }
                }
                ExprColTerm::Transformed(op, (t_si, r1, c1, er2, _)) => {
                    if *er2 == *r1 {
                        let v = self.cell_value(*t_si, *r1 as u32, *c1 as u32).scalar();
                        let tv = op.apply(self.ctx, &v);
                        loaded.push(LoadedTerm::Scalar(
                            concat_operand_text(&tv).map(|ct| ct.as_ref().to_owned()),
                        ));
                    } else {
                        let (_, _, data) = self.cached_grid_coords(*t_si, *r1, *c1, *er2, *c1);
                        loaded.push(LoadedTerm::TransformedCol(op.clone(), data));
                    }
                }
            }
        }
        if self.requested.is_some() {
            return lookup_cache::Index::default();
        }
        let mut map = lookup_cache::LookupMap::with_typed_capacity(0, eff_rows);
        let mut buf = String::with_capacity(32);
        for i in 0..eff_rows {
            if (i & 4095) == 4095 && self.check_abort() {
                return lookup_cache::Index::default();
            }
            buf.clear();
            let mut row_err: Option<ErrKind> = None;
            for lt in &loaded {
                match lt {
                    LoadedTerm::Lit(s) => buf.push_str(s),
                    LoadedTerm::Scalar(Ok(s)) => buf.push_str(s),
                    LoadedTerm::Scalar(Err(e)) => {
                        row_err = Some(*e);
                        break;
                    }
                    LoadedTerm::Col(data) => {
                        let v = data.get(i).unwrap_or(&FValue::Empty);
                        match concat_operand_text(v) {
                            Ok(ct) => buf.push_str(ct.as_ref()),
                            Err(e) => {
                                row_err = Some(e);
                                break;
                            }
                        }
                    }
                    LoadedTerm::TransformedCol(op, data) => {
                        let v = data.get(i).unwrap_or(&FValue::Empty);
                        let tv = op.apply(self.ctx, v);
                        match concat_operand_text(&tv) {
                            Ok(ct) => buf.push_str(ct.as_ref()),
                            Err(e) => {
                                row_err = Some(e);
                                break;
                            }
                        }
                    }
                }
            }
            let lk = match row_err {
                Some(e) => lookup_cache::LookupKey::Error(e as u8),
                None => lookup_cache::LookupKey::Text(lookup_cache::lowercase_str_to_arc(&buf)),
            };
            map.insert_next(lk, i as u32);
        }
        let index = std::sync::Arc::new(map);
        if self.requested.is_none() && !self.aborted {
            if let Some(shared) = self.shared {
                shared.put_expr_lookup(key.clone(), &index);
            }
            if self.expr_lookup_index.len() >= 64 {
                self.expr_lookup_index.clear();
            }
            self.expr_lookup_index.insert(key, index.clone());
        }
        index
    }

    /// Fast path for reverse/multi-key `VLOOKUP` with expression-constructed `table_array`:
    /// - `VLOOKUP(k, IF({1,0}, B:B, A:A), 2, 0)`
    /// - `VLOOKUP(k1&k2, IF({1,0}, A:A&B:B, C:C), 2, 0)`
    /// - `VLOOKUP(k, CHOOSE({1,2}, B:B, A:A), 2, 0)`
    /// - `VLOOKUP(k, HSTACK(B:B, A:A), 2, 0)`
    /// Avoids materializing a full 2D matrix per formula and caches the virtual key index!
    fn try_eval_vlookup_virtual_table(
        &mut self,
        key_val: &FValue,
        table_node: &Node,
        nodes: &[Node],
        si: usize,
    ) -> Option<FValue> {
        if nodes.len() < 3 || nodes.len() > 4 {
            return None;
        }
        let Node::Func(f, fargs) = table_node else {
            return None;
        };
        if self.env_stack.iter().any(|env| env.contains_key(f.as_str())) {
            return None;
        }

        // Map virtual table column slots -> source AST nodes + optional column offset inside multi-col HSTACK arg.
        let mut col_nodes: Vec<(&Node, i64)> = Vec::new();
        let broadcast_single_row: bool;
        let stripped = f.as_str().strip_prefix("_XLFN.").unwrap_or(f.as_str());
        match f.id() {
            FuncId::If if fargs.len() == 3 => {
                let Node::Array(ar, ac, vals) = &fargs[0] else {
                    return None;
                };
                if *ar != 1 || *ac < 2 || vals.len() != *ac {
                    return None;
                }
                for v in vals {
                    let cond = match v {
                        crate::Value::Number(n) => *n != 0.0,
                        crate::Value::Bool(b) => *b,
                        _ => return None,
                    };
                    col_nodes.push((if cond { &fargs[1] } else { &fargs[2] }, 0));
                }
                broadcast_single_row = true;
            }
            FuncId::Choose if fargs.len() >= 3 => {
                let Node::Array(ar, ac, vals) = &fargs[0] else {
                    return None;
                };
                if *ar != 1 || *ac < 2 || vals.len() != *ac {
                    return None;
                }
                for v in vals {
                    let crate::Value::Number(n) = v else {
                        return None;
                    };
                    if !n.is_finite() || n.trunc() < 1.0 {
                        return None;
                    }
                    let idx = n.trunc() as usize;
                    if idx >= fargs.len() {
                        return None;
                    }
                    col_nodes.push((&fargs[idx], 0));
                }
                broadcast_single_row = true;
            }
            _ if stripped == "HSTACK" && fargs.len() >= 2 => {
                for arg in fargs {
                    if let Some(rr) = self.resolve_range_node(arg, si) {
                        if rr.is_ext() || rr.sheet2.is_some() {
                            return None;
                        }
                        let w = (rr.c2() - rr.c1() + 1).max(0);
                        if w <= 0 || w > 1024 {
                            return None;
                        }
                        for off in 0..w {
                            col_nodes.push((arg, off));
                        }
                    } else {
                        // Allow a 1-col concat expression in HSTACK too.
                        let mut probe = Vec::new();
                        if self.collect_concat_terms(arg, si, &mut probe)
                            && probe.iter().any(|t| t.range_key().is_some())
                        {
                            col_nodes.push((arg, 0));
                        } else {
                            return None;
                        }
                    }
                }
                broadcast_single_row = false;
            }
            _ => return None,
        }
        if col_nodes.is_empty() {
            return None;
        }

        // Validate every column in the virtual table is a clean static range or concat of 1-col ranges,
        // and determine `virtual_rows`.
        let mut virtual_rows: usize = 1;
        let mut col_heights: Vec<usize> = Vec::with_capacity(col_nodes.len());
        let mut resolved_cols: Vec<Option<RangeKey>> = Vec::with_capacity(col_nodes.len());
        let mut key_concat_terms: Option<Vec<ExprColTerm>> = None;

        for (ci, &(cnode, coff)) in col_nodes.iter().enumerate() {
            if let Some(rr) = self.resolve_range_node(cnode, si) {
                if rr.is_ext() || rr.sheet2.is_some() {
                    return None;
                }
                let t_si = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
                let (r1, c1, r2, c2) = (rr.r1(), rr.c1(), rr.r2(), rr.c2());
                if r1 < 0 || c1 < 0 || r2 < r1 || c2 < c1 {
                    return None;
                }
                // For IF/CHOOSE, each branch must be single-column (multi-column branches have
                // column-wise alignment semantics handled by generic path).
                if broadcast_single_row && c1 != c2 {
                    return None;
                }
                let h = (r2 - r1 + 1) as usize;
                virtual_rows = virtual_rows.max(h);
                col_heights.push(h);
                resolved_cols.push(Some((t_si, r1, c1 + coff, r2, c1 + coff)));
            } else if ci == 0 {
                let mut terms = Vec::new();
                if !self.collect_concat_terms(cnode, si, &mut terms) {
                    return None;
                }
                let mut h = 1usize;
                let mut has_col = false;
                for t in &terms {
                    if let Some((_, r1, _, r2, _)) = t.range_key() {
                        has_col = true;
                        let th = (r2 - r1 + 1) as usize;
                        if h > 1 && th > 1 && h != th {
                            return None;
                        }
                        h = h.max(th);
                    }
                }
                if !has_col {
                    return None;
                }
                virtual_rows = virtual_rows.max(h);
                col_heights.push(h);
                resolved_cols.push(None);
                key_concat_terms = Some(terms);
            } else {
                // Non-key column is an expression (not a static range) -> only safe if we don't return it?
                // Fall back to generic evaluator for full fidelity.
                return None;
            }
        }

        // For IF/CHOOSE, every column must have height == virtual_rows or 1 (otherwise #N/A padding applies).
        if broadcast_single_row && col_heights.iter().any(|&h| h != virtual_rows && h != 1) {
            return None;
        }
        // Key column height must match `virtual_rows` (if 1-row key broadcast over N rows, generic handles it).
        if col_heights[0] != virtual_rows {
            return None;
        }

        // Evaluate scalar `col_idx` and `approx` arguments once.
        let mut ci_ref = ReturnedRef::Value;
        let col_idx_val = self.eval_return_node(&nodes[2], si, Some(&mut ci_ref));
        if matches!(col_idx_val, FValue::Array(ref a) if a.rows > 1 || a.cols > 1) {
            return None;
        }
        let approx_val = match nodes.get(3) {
            Some(n) => self.eval_node(n, si),
            None => FValue::Bool(true),
        };
        if matches!(approx_val, FValue::Array(ref a) if a.rows > 1 || a.cols > 1) {
            return None;
        }
        let approx_scalar = approx_val.scalar();
        let approx = match approx_scalar.to_bool() {
            Ok(b) => b,
            Err(e) => return Some(FValue::Error(e)),
        };
        // Concat virtual key columns only accelerate exact match (`approx == false`).
        if approx && key_concat_terms.is_some() {
            return None;
        }
        let ci_is_ref = ci_ref != ReturnedRef::Value;
        let ci_scalar = col_idx_val.scalar();
        if let FValue::Error(e) = ci_scalar {
            return Some(FValue::Error(e));
        }
        let col_idx_res: Result<f64, ErrKind> = match ci_scalar.to_number() {
            Ok(v) => Ok(v),
            Err(_) if ci_is_ref => Err(ErrKind::Ref),
            Err(e) => return Some(FValue::Error(e)),
        };
        let total_cols = col_nodes.len();

        // Pre-validate return column index if valid (note: Excel still checks lookup match BEFORE
        // `#REF!` / `#VALUE!` on col_idx only after finding a match, matching `eval_lookup_fast`).
        let target_ret_col: Option<(RangeKey, usize)> = col_idx_res.ok().and_then(|f| {
            if !f.is_finite() || f.trunc() < 1.0 {
                return None;
            }
            let cidx = f.trunc() as usize;
            if cidx > total_cols {
                return None;
            }
            resolved_cols[cidx - 1].map(|rk| (rk, col_heights[cidx - 1]))
        });

        let mut exact_hash: Option<lookup_cache::Index> = None;
        let mut concat_eff_rows: Option<usize> = None;

        let mut run_one = |this: &mut Self, k: &FValue| -> FValue {
            if let Err(e) = functions::check_legacy_key(k) {
                return FValue::Error(e);
            }
            if let FValue::Error(e) = k {
                return FValue::Error(*e);
            }
            let eff_key = if matches!(k, FValue::Empty) {
                Cow::Owned(FValue::number(0.0))
            } else {
                Cow::Borrowed(k)
            };
            let has_wildcard =
                matches!(eff_key.as_ref(), FValue::Text(t) if functions::is_wildcard(t));

            let best: Option<usize> = if let Some(ref terms) = key_concat_terms {
                // Concat key column (`A:A&B:B` / `A:A&"-"&B:B`), exact match only.
                let eff_rows = *concat_eff_rows.get_or_insert_with(|| {
                    let mut max_off: usize = 0;
                    for t in terms {
                        if let Some((t_si, r1, c1, r2, _)) = t.range_key()
                            && r2 > r1
                        {
                            let cm = this.col_max_row(t_si, c1 as u32) as i64;
                            if cm >= r1 {
                                max_off = max_off.max((cm.min(r2) - r1) as usize);
                            }
                        }
                    }
                    if let Some(((r_si, rr1, rc1, rr2, _), rh)) = target_ret_col
                        && rh > 1
                    {
                        let cm = this.col_max_row(r_si, rc1 as u32) as i64;
                        if cm >= rr1 {
                            max_off = max_off.max((cm.min(rr2) - rr1) as usize);
                        }
                    }
                    // Include 1 prototype blank row past `max_off` so `""` or `"-"` finds the first blank row!
                    (max_off + 2).min(virtual_rows).max(1)
                });
                if exact_hash.is_none() {
                    exact_hash = Some(this.build_expr_concat_lookup_index(terms, eff_rows));
                }
                let ix = exact_hash.as_ref().unwrap();
                if has_wildcard {
                    let FValue::Text(pat) = eff_key.as_ref() else {
                        unreachable!()
                    };
                    if let Some(lit) = functions::unescape_wildcard_if_literal(pat) {
                        ix.get_first_text_str(&lit)
                    } else {
                        ix.find_wildcard(pat, false)
                    }
                } else {
                    ix.get_first_legacy(eff_key.as_ref())
                }
            } else {
                // Single static key column (e.g. `B:B` in `IF({1,0}, B:B, A:A)` or `CHOOSE({1,2}, B:B, A:A)`).
                let (k_si, kr1, kc1, kr2, _) = resolved_cols[0].unwrap();
                let mut eff_kr2 = kr2;
                let (max_r, _) = this.sheet_bounds(k_si);
                if (kr1 == 0 && eff_kr2 == 1_048_575) || (eff_kr2 - kr1 + 1) > 200_000 {
                    eff_kr2 = eff_kr2.min(max_r as i64).max(kr1);
                }
                if (eff_kr2 - kr1) >= 256 {
                    let cm = this.col_max_row(k_si, kc1 as u32);
                    eff_kr2 = aligned_col_end_row(kr1, cm, eff_kr2);
                }
                if approx {
                    if let Some(hit) = this.approximate_match_vertical_fast(
                        k_si,
                        kr1,
                        kc1,
                        eff_kr2,
                        eff_key.as_ref(),
                        true,
                    ) {
                        hit
                    } else {
                        let (s_rows, _, data) = this.cached_grid_coords(k_si, kr1, kc1, eff_kr2, kc1);
                        if s_rows == 0 {
                            None
                        } else {
                            this.approximate_match(
                                (k_si, kr1, kc1, eff_kr2, kc1),
                                &data,
                                s_rows,
                                1,
                                eff_key.as_ref(),
                                true,
                            )
                        }
                    }
                } else if has_wildcard {
                    let FValue::Text(pat) = eff_key.as_ref() else {
                        unreachable!()
                    };
                    if let Some(lit) = functions::unescape_wildcard_if_literal(pat) {
                        if exact_hash.is_none() {
                            exact_hash = Some(this.lookup_hash_coords(k_si, kr1, kc1, eff_kr2, kc1, true));
                        }
                        exact_hash.as_ref().unwrap().get_first_text_str(&lit)
                    } else {
                        let dummy_lr = ResolvedRange {
                            book: None,
                            sheet: None,
                            sheet2: None,
                            a_row: kr1,
                            a_col: kc1,
                            b_row: eff_kr2,
                            b_col: kc1,
                            a_row_abs: true,
                            a_col_abs: true,
                            b_row_abs: true,
                            b_col_abs: true,
                        };
                        let mut sg = None;
                        match this.find_wildcard_fast(
                            k_si,
                            kr1,
                            kc1,
                            eff_kr2,
                            kc1,
                            true,
                            None,
                            &dummy_lr,
                            &mut exact_hash,
                            &mut sg,
                            pat,
                            false,
                        ) {
                            Ok(h) => h,
                            Err(e) => return FValue::Error(e),
                        }
                    }
                } else {
                    if exact_hash.is_none() {
                        exact_hash = Some(this.lookup_hash_coords(k_si, kr1, kc1, eff_kr2, kc1, true));
                    }
                    exact_hash.as_ref().unwrap().get_first_legacy(eff_key.as_ref())
                }
            };

            let Some(i) = best else {
                return FValue::Error(ErrKind::Na);
            };
            let col_idx_f = match col_idx_res {
                Ok(v) => v,
                Err(e) => return FValue::Error(e),
            };
            if !col_idx_f.is_finite() || col_idx_f.trunc() < 1.0 {
                return FValue::Error(ErrKind::Value);
            }
            let col_idx = col_idx_f.trunc() as usize;
            if col_idx > total_cols {
                return FValue::Error(ErrKind::Ref);
            }
            let Some(((r_si, rr1, rc1, _, _), rh)) = target_ret_col else {
                return FValue::Error(ErrKind::Ref);
            };
            if i >= rh {
                if broadcast_single_row && rh == 1 {
                    return this.cell_value(r_si, rr1 as u32, rc1 as u32).scalar();
                }
                return FValue::Error(ErrKind::Na);
            }
            this.cell_value(r_si, (rr1 + i as i64) as u32, rc1 as u32).scalar()
        };

        let key_arr = match key_val {
            FValue::Array(a) if a.rows > 1 || a.cols > 1 => Some(a.clone()),
            _ => None,
        };
        let Some(arr) = key_arr else {
            return Some(run_one(self, &key_val.scalar()));
        };
        if arr.rows.saturating_mul(arr.cols) > 1_000_000 {
            return Some(FValue::Error(ErrKind::Value));
        }
        let mut out = Vec::with_capacity(arr.rows * arr.cols);
        for v in arr.data.iter() {
            out.push(run_one(self, v));
        }
        Some(FValue::Array(std::sync::Arc::new(value::Array::new(
            arr.rows, arr.cols, out,
        ))))
    }

    /// Fast path for `LOOKUP(1, 0/((A:A=x)*(B:B=y)), C:C)` and `LOOKUP(2, 1/((A:A=x)*(B:B=y)), C:C)`:
    /// returns the LAST matching row using the indexed boolean-multiplication lookup engine without
    /// materializing the division error vector per formula.
    fn try_eval_lookup_div_bool_mul(
        &mut self,
        nodes: &[Node],
        num_node: &Node,
        den_node: &Node,
        si: usize,
    ) -> Option<FValue> {
        let rr = self.resolve_range_node(&nodes[2], si)?;
        if rr.is_ext() || rr.sheet2.is_some() {
            return None;
        }
        let r_si = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
        let (rr1, rc1, rr2, rc2) = (rr.r1(), rr.c1(), rr.r2(), rr.c2());
        if rr1 < 0 || rc1 < 0 || rr2 < rr1 || rc2 < rc1 {
            return None;
        }
        let r_rows = (rr2 - rr1 + 1) as usize;
        let r_cols = (rc2 - rc1 + 1) as usize;
        if r_rows > 1 && r_cols > 1 {
            return None;
        }
        let r_vert = !(r_rows == 1 && r_cols > 1);
        let r_len = if r_vert { r_rows } else { r_cols };

        let bm = self.try_extract_bool_mul_preds(den_node, si)?;
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }

        let num_val = self.eval_node(num_node, si);
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        if matches!(num_val, FValue::Array(ref a) if a.rows > 1 || a.cols > 1) {
            return None;
        }
        let Ok(num) = num_val.scalar().to_number() else {
            return None;
        };
        if !num.is_finite() {
            return None;
        }

        let key_val = self.eval_node(&nodes[0], si);
        if self.requested.is_some() {
            return Some(FValue::Error(ErrKind::Ref));
        }
        if matches!(&key_val, FValue::Array(a) if a.rows > 1 || a.cols > 1) {
            return None;
        }
        let key = key_val.scalar();
        if let FValue::Error(e) = key {
            return Some(FValue::Error(e));
        }
        let FValue::Number(kv) = key else {
            return None;
        };
        if !kv.is_finite() {
            return None;
        }
        if kv < num {
            return Some(FValue::Error(ErrKind::Na));
        }
        let hit = match self.eval_bool_mul_find(&bm, true) {
            Ok(h) => h,
            Err(e) => return Some(FValue::Error(e)),
        };
        let Some(i) = hit else {
            return Some(FValue::Error(ErrKind::Na));
        };
        if i >= r_len {
            return Some(FValue::Error(ErrKind::Na));
        }
        let (tr, tc) = if r_vert {
            (rr1 + i as i64, rc1)
        } else {
            (rr1, rc1 + i as i64)
        };
        Some(self.cell_value(r_si, tr as u32, tc as u32).scalar())
    }

    /// Fast path for `LOOKUP(key, lookup_range [, result_range])` avoiding 2D matrix materialization
    /// and reusing persistent `SharedApproxCol` across recalc passes!
    fn try_eval_lookup_vec_fast(&mut self, nodes: &[Node], si: usize) -> Option<FValue> {
        if !(2..=3).contains(&nodes.len()) || is_3d_ref_node(&nodes[1]) {
            return None;
        }
        if nodes.len() == 3 && is_3d_ref_node(&nodes[2]) {
            return None;
        }
        if nodes.len() == 3
            && let Node::Binary(BinOp::Div, num_node, den_node) = &nodes[1]
            && let Some(v) = self.try_eval_lookup_div_bool_mul(nodes, num_node, den_node, si)
        {
            return Some(v);
        }
        let lr = self.resolve_range_node(&nodes[1], si)?;
        if lr.is_ext() || lr.sheet2.is_some() {
            return None;
        }
        let l_si = self.sheet_index(lr.sheet.as_deref(), si).ok()?;
        let (lr1, lc1, lr2, lc2) = (lr.r1(), lr.c1(), lr.r2(), lr.c2());
        if lr1 < 0 || lc1 < 0 || lr2 < lr1 || lc2 < lc1 {
            return None;
        }
        let raw_rows = (lr2 - lr1 + 1) as usize;
        let raw_cols = (lc2 - lc1 + 1) as usize;

        // Resolve optional 3rd argument (`result_vector`): require local 1D range for direct cell read.
        let res_vec: Option<(usize, i64, i64, bool, usize)> = if let Some(rn) = nodes.get(2) {
            if raw_rows > 1 && raw_cols > 1 {
                return Some(FValue::Error(ErrKind::Na));
            }
            let rr = self.resolve_range_node(rn, si)?;
            if rr.is_ext() || rr.sheet2.is_some() {
                return None;
            }
            let r_si = self.sheet_index(rr.sheet.as_deref(), si).ok()?;
            let (rr1, rc1, rr2, rc2) = (rr.r1(), rr.c1(), rr.r2(), rr.c2());
            if rr1 < 0 || rc1 < 0 || rr2 < rr1 || rc2 < rc1 {
                return None;
            }
            let r_rows = (rr2 - rr1 + 1) as usize;
            let r_cols = (rc2 - rc1 + 1) as usize;
            if r_rows > 1 && r_cols > 1 {
                return None;
            }
            let r_vert = !(r_rows == 1 && r_cols > 1);
            let r_len = if r_vert { r_rows } else { r_cols };
            Some((r_si, rr1, rc1, r_vert, r_len))
        } else {
            None
        };

        let key_val = self.eval_node(&nodes[0], si);
        if let FValue::Error(e) = key_val {
            return Some(FValue::Error(e));
        }

        // Determine lookup axis:
        // - 3-arg: 1D lookup vector (`vertical = !(raw_rows == 1 && raw_cols > 1)`)
        // - 2-arg: `by_col = raw_rows >= raw_cols` (search first col, return last col; else first row -> last row)
        let vertical = if res_vec.is_some() {
            !(raw_rows == 1 && raw_cols > 1)
        } else {
            raw_rows >= raw_cols
        };
        let (max_r, max_c) = self.sheet_bounds(l_si);
        let (sr1, sc1, sr2, sc2) = if vertical {
            let mut eff_r2 = lr2;
            if (lr1 == 0 && eff_r2 == 1_048_575)
                || (eff_r2 - lr1 + 1).saturating_mul(lc2 - lc1 + 1) > 200_000
            {
                eff_r2 = eff_r2.min(max_r as i64).max(lr1);
            }
            if (eff_r2 - lr1) >= 256 {
                let cm = self.col_max_row(l_si, lc1 as u32);
                eff_r2 = aligned_col_end_row(lr1, cm, eff_r2);
            }
            (lr1, lc1, eff_r2, lc1)
        } else {
            let mut eff_c2 = lc2;
            if (lc1 == 0 && eff_c2 == 16_383)
                || (lr2 - lr1 + 1).saturating_mul(eff_c2 - lc1 + 1) > 200_000
            {
                eff_c2 = eff_c2.min(max_c as i64).max(lc1);
            }
            (lr1, lc1, lr1, eff_c2)
        };

        let mut search_grid: Option<(usize, usize, std::sync::Arc<Vec<FValue>>)> = None;
        let mut run_one = |this: &mut Self, k: &FValue| -> FValue {
            if let FValue::Error(e) = k {
                return FValue::Error(*e);
            }
            let hit = if vertical
                && let Some(h) = this.approximate_match_vertical_fast(l_si, sr1, sc1, sr2, k, true)
            {
                h
            } else {
                let (rows, cols, data) = if let Some(ref g) = search_grid {
                    g.clone()
                } else {
                    let built = this.cached_grid_coords(l_si, sr1, sc1, sr2, sc2);
                    search_grid = Some(built.clone());
                    built
                };
                let n = if vertical { rows } else { cols };
                if n == 0 {
                    None
                } else {
                    this.approximate_match((l_si, sr1, sc1, sr2, sc2), &data, n, 1, k, true)
                }
            };
            let Some(i) = hit else {
                return FValue::Error(ErrKind::Na);
            };
            if let Some((r_si, rr1, rc1, r_vert, r_len)) = res_vec {
                if i >= r_len {
                    return FValue::Error(ErrKind::Na);
                }
                let (tr, tc) = if r_vert {
                    (rr1 + i as i64, rc1)
                } else {
                    (rr1, rc1 + i as i64)
                };
                this.cell_value(r_si, tr as u32, tc as u32).scalar()
            } else if vertical {
                this.cell_value(l_si, (lr1 + i as i64) as u32, lc2 as u32).scalar()
            } else {
                this.cell_value(l_si, lr2 as u32, (lc1 + i as i64) as u32).scalar()
            }
        };

        let key_arr = match &key_val {
            FValue::Array(a) if a.rows > 1 || a.cols > 1 => Some(a.clone()),
            _ => None,
        };
        let Some(arr) = key_arr else {
            return Some(run_one(self, &key_val.scalar()));
        };
        if arr.rows.saturating_mul(arr.cols) > 1_000_000 {
            return Some(FValue::Error(ErrKind::Value));
        }
        let mut out = Vec::with_capacity(arr.rows * arr.cols);
        for v in arr.data.iter() {
            out.push(run_one(self, v));
        }
        Some(FValue::Array(std::sync::Arc::new(value::Array::new(
            arr.rows, arr.cols, out,
        ))))
    }

    /// 精确匹配索引：零格式化 LookupKey → 首/末行下标（支持 256 行页级增量更新）
    fn lookup_hash_coords(
        &mut self,
        si: usize,
        ar: i64,
        ac: i64,
        br: i64,
        bc: i64,
        vertical: bool,
    ) -> lookup_cache::Index {
        let Some(key) = self.grid_key_coords(si, ar, ac, br, bc) else { return Default::default(); };
        let local = (key, vertical);
        if let Some(ix) = self.lookup_index.get(&local) {
            return ix.clone();
        }
        if let Some(shared) = self.shared
            && let Some(ix) = shared.get_lookup(local)
        {
            self.lookup_index.insert(local, ix.clone());
            return ix;
        }
        let sheet = &self.wb.sheets[si];
        let span = if vertical { key.3 - key.1 } else { key.4 - key.2 };
        if vertical && key.2 == key.4 && span >= 255 {
            // Pass-local sharded single-flight lock: prevents all N worker threads from
            // serially rebuilding the same transient formula-column vertical lookup overlay.
            // Released BEFORE any `cached_grid_coords` fallback to keep the lock DAG strictly acyclic.
            let _sf = self.shared.map(|s| {
                s.lookup_build_mu[SharedCalcCaches::shard_idx(&local)]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
            });
            if let Some(shared) = self.shared
                && let Some(ix) = shared.get_lookup(local)
            {
                self.lookup_index.insert(local, ix.clone());
                return ix;
            }
            let col_u32 = key.2 as u32;
            let has_scope = self.scope.is_some() || self.fast_scope.is_some();
            let has_overlay_src = has_scope
                || self.parallel_values.is_some()
                || self.batch_results.is_some()
                || !self.memo.is_empty()
                || !self.memo_overflow.is_empty();
            let overlay_all_formulas = !has_scope && has_overlay_src;
            let cursor = std::cell::RefCell::new(
                self.parallel_values
                    .map(|pv| pv.col_cursor(si, col_u32, key.1 as u32)),
            );
            let overlay_cb = |abs_row: u32| -> Option<crate::Value> {
                let k = (si, abs_row, col_u32);
                if let Some(m) = self.get_memo(k) {
                    return Some(from_fvalue(&m.scalar()));
                }
                if let Some(cur) = cursor.borrow_mut().as_mut()
                    && let Some(v) = cur.get(abs_row)
                {
                    return Some(from_fvalue(&v.scalar()));
                }
                None
            };
            let eval_scope = lookup_cache::LookupEvalScope {
                scope: self.scope,
                fast_scope: self.fast_scope,
                overlay: has_overlay_src
                    .then_some(&overlay_cb as &dyn Fn(u32) -> Option<crate::Value>),
                overlay_all_formulas,
                trust_formula_caches: self.use_cached_cells,
                cancel: self.cancel,
                deadline: self.deadline,
            };
            match sheet
                .shared_lookup
                .get_or_build_vertical_status(sheet, key, &eval_scope)
            {
                lookup_cache::VerticalBuildResult::Ready(ix, reads) => {
                    self.range_reads += reads;
                    if !self.check_abort() {
                        if let Some(shared) = self.shared {
                            shared.put_lookup(local, &ix);
                        }
                        self.lookup_index.insert(local, ix.clone());
                    }
                    return ix;
                }
                lookup_cache::VerticalBuildResult::Aborted => {
                    self.aborted = true;
                    return lookup_cache::Index::default();
                }
                lookup_cache::VerticalBuildResult::Ineligible => {}
            }
        }
        if !vertical && span >= 255 && let Some(ix) = sheet.shared_lookup.get(sheet, local) {
            if let Some(shared) = self.shared {
                shared.put_lookup(local, &ix);
            }
            self.lookup_index.insert(local, ix.clone());
            return ix;
        }
        let (rows, cols, data) = self.cached_grid_coords(si, ar, ac, br, bc);
        let count = if vertical { rows } else { cols };
        let mut map = lookup_cache::LookupMap::with_capacity(count);
        for i in 0..count {
            let v = if vertical {
                data.get(i * cols.max(1))
            } else {
                data.get(i)
            };
            if let Some(v) = v {
                map.insert_next(lookup_cache::LookupKey::from_fvalue(v), i as u32);
            }
        }
        let index = std::sync::Arc::new(map);
        if self.requested.is_none() && !self.aborted {
            if !vertical && count >= 256 {
                let sheet = &self.wb.sheets[si];
                let (_, r1, c1, _, _) = key;
                let rect = (
                    r1 as u32,
                    c1 as u32,
                    r1 as u32,
                    c1 as u32 + cols.saturating_sub(1) as u32,
                );
                if !sheet.iter_rect(rect).any(|(_, c)| c.formula.is_some()) {
                    sheet.shared_lookup.insert(sheet, local, index.clone());
                }
            }
            if let Some(shared) = self.shared {
                shared.put_lookup(local, &index);
            }
            self.lookup_index.insert(local, index.clone());
        }
        index
    }

    fn ext_lookup_hash_coords(
        &mut self,
        li: usize,
        slot: usize,
        ar: i64,
        ac: i64,
        br: i64,
        bc: i64,
        vertical: bool,
    ) -> lookup_cache::Index {
        let r1 = ar.min(br).max(0) as u32;
        let c1 = ac.min(bc).max(0) as u32;
        let mut r2 = ar.max(br).max(0) as u32;
        let mut c2 = ac.max(bc).max(0) as u32;
        let full_cols = c1 == 0 && c2 == 16_383;
        let full_rows = r1 == 0 && r2 == 1_048_575;
        let huge = (r2 as u64 - r1 as u64 + 1) * (c2 as u64 - c1 as u64 + 1) > 200_000;
        if full_cols || full_rows || huge {
            let (max_r, max_c) = self.ext_sheet_bounds(li, slot);
            if full_rows || huge {
                r2 = r2.min(max_r);
            }
            if full_cols || huge {
                c2 = c2.min(max_c);
            }
            if r1 > r2 || c1 > c2 {
                return std::sync::Arc::new(lookup_cache::LookupMap::default());
            }
        }
        let ekey = (li, slot, r1 as i64, c1 as i64, r2 as i64, c2 as i64, vertical);
        if let Some(ix) = self.ext_lookup_index.get(&ekey) {
            return ix.clone();
        }
        if let Some(shared) = self.shared
            && let Some(ix) = shared.get_ext_lookup(&ekey)
        {
            self.ext_lookup_index.insert(ekey, ix.clone());
            return ix;
        }
        let link = &self.wb.links[li];
        let pkey: lookup_cache::ExtLookupCacheKey =
            (slot, r1 as i64, c1 as i64, r2 as i64, c2 as i64, vertical);
        if let Some(sh) = self.wb.sheets.first()
            && let Some(ix) = sh.shared_lookup.get_ext_lookup(&link.cache.0, pkey)
        {
            if let Some(shared) = self.shared {
                shared.put_ext_lookup(ekey, &ix);
            }
            self.ext_lookup_index.insert(ekey, ix.clone());
            return ix;
        }
        let _sf = self.shared.map(|s| {
            s.lookup_build_mu[SharedCalcCaches::shard_idx(&ekey)]
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        });
        if let Some(shared) = self.shared
            && let Some(ix) = shared.get_ext_lookup(&ekey)
        {
            self.ext_lookup_index.insert(ekey, ix.clone());
            return ix;
        }
        if let Some(sh) = self.wb.sheets.first()
            && let Some(ix) = sh.shared_lookup.get_ext_lookup(&link.cache.0, pkey)
        {
            if let Some(shared) = self.shared {
                shared.put_ext_lookup(ekey, &ix);
            }
            self.ext_lookup_index.insert(ekey, ix.clone());
            return ix;
        }
        let mut map = lookup_cache::LookupMap::default();
        let mut first_blank: Option<u32> = None;
        let mut last_blank: Option<u32> = None;
        if vertical {
            let mut next_expected = r1;
            for (&(_, r, c), v) in link.cache.range((slot, r1, c1)..=(slot, r2, c1)) {
                if c != c1 {
                    continue;
                }
                if r > next_expected {
                    let fb = next_expected - r1;
                    let lb = r - 1 - r1;
                    first_blank.get_or_insert(fb);
                    last_blank = Some(lb);
                }
                if v.is_empty() {
                    let off = r - r1;
                    first_blank.get_or_insert(off);
                    last_blank = Some(off);
                } else {
                    map.insert_next(lookup_cache::LookupKey::from_value(v), r - r1);
                }
                next_expected = r.saturating_add(1);
            }
            if next_expected <= r2 {
                first_blank.get_or_insert(next_expected - r1);
                last_blank = Some(r2 - r1);
            }
        } else {
            for c in c1..=c2 {
                let off = c - c1;
                match link.cache.get(&(slot, r1, c)) {
                    Some(v) if !v.is_empty() => {
                        map.insert_next(lookup_cache::LookupKey::from_value(v), off);
                    }
                    _ => {
                        first_blank.get_or_insert(off);
                        last_blank = Some(off);
                    }
                }
            }
        }
        if let (Some(fb), Some(lb)) = (first_blank, last_blank) {
            map.insert_next(lookup_cache::LookupKey::Empty, fb);
            if lb != fb {
                map.insert_next(lookup_cache::LookupKey::Empty, lb);
            }
        }
        let ix = std::sync::Arc::new(map);
        if self.requested.is_none() && !self.aborted {
            if let Some(sh) = self.wb.sheets.first() {
                sh.shared_lookup.put_ext_lookup(&link.cache.0, pkey, ix.clone());
            }
            if let Some(shared) = self.shared {
                shared.put_ext_lookup(ekey, &ix);
            }
            self.ext_lookup_index.insert(ekey, ix.clone());
        }
        ix
    }

    /// 同一轮重算里，同一块区域只物化一次
    fn cached_grid_coords(
        &mut self,
        si: usize,
        ar: i64,
        ac: i64,
        br: i64,
        bc: i64,
    ) -> (usize, usize, std::sync::Arc<Vec<FValue>>) {
        let Some(key) = self.grid_key_coords(si, ar, ac, br, bc) else { return (0, 0, Default::default()); };
        let (_, r1, c1, r2, c2) = key;
        let rows = (r2 - r1 + 1) as usize;
        let cols = (c2 - c1 + 1) as usize;
        let Ok(total) = checked_array_len(rows, cols, MAX_ARRAY_CELLS) else {
            return (0, 0, Default::default());
        };
        match self.materialize_range(key, total) {
            Ok(values) => (rows, cols, values),
            Err(_) => (0, 0, Default::default()),
        }
    }

    fn grid_key_coords(&mut self, si: usize, ar: i64, ac: i64, br: i64, bc: i64) -> Option<RangeKey> {
        let (raw_max_r, raw_max_c) = self.sheet_bounds(si);
        let (max_r, max_c) = match self.crop_floor {
            Some((fr, fc)) => (raw_max_r.max(fr).min(1_048_575), raw_max_c.max(fc).min(16_383)),
            None => (raw_max_r, raw_max_c),
        };
        let r1 = ar.min(br);
        let c1 = ac.min(bc);
        let mut r2 = ar.max(br);
        let mut c2 = ac.max(bc);
        let full_cols = c1 == 0 && c2 == 16_383;
        let full_rows = r1 == 0 && r2 == 1_048_575;
        if full_cols {
            c2 = c2.min(max_c as i64);
        }
        if full_rows {
            let row_cap = self.crop_exact_rows.unwrap_or(max_r) as i64;
            r2 = r2.min(row_cap);
        }
        if r2 < r1 || c2 < c1 {
            return None;
        }
        let span_r = r2 - r1 + 1;
        let span_c = c2 - c1 + 1;
        let area = span_r.saturating_mul(span_c);
        let crop_rows = span_r > 200_000 || (span_r > 256 && area > 4_000_000);
        let crop_cols = span_c > 256 && area > 200_000;
        if crop_rows {
            r2 = r2.min(self.crop_exact_rows.unwrap_or(max_r) as i64);
        }
        if crop_cols {
            c2 = c2.min(max_c as i64);
        }
        let outside_other_axis = self.crop_floor.is_none()
            && self.crop_exact_rows.is_none()
            && ((crop_rows && c1 > max_c as i64) || (crop_cols && r1 > max_r as i64));
        (r2 >= r1 && c2 >= c1 && !outside_other_axis).then_some((si, r1, c1, r2, c2))
    }

    fn summary_argument(
        &mut self,
        part: &Node,
        si: usize,
        skip_filtered: bool,
        skip_manual: bool,
        skip_nested: bool,
        require_ref: bool,
    ) -> Result<Arg, ErrKind> {
        if let Node::Err(e) = part {
            return Err(*e);
        }
        if matches!(part, Node::Ref(r) if r.sheet2.is_some())
            || matches!(part, Node::Range(a,b) if a.sheet2.is_some() || b.sheet2.is_some())
        {
            return Err(ErrKind::Value);
        }
        let Ok((source, r1, c1, r2, c2)) = self.resolve_node_rect(part, si) else {
            return match self.resolve_range_node(part, si) {
                Some(range) => self.range_values_resolved(&range, si),
                None if require_ref => Err(ErrKind::Value),
                None => Ok(Arg::Val(self.eval_node(part, si))),
            };
        };
        if !matches!(part, Node::Ref(_) | Node::Range(_, _)) && let Some(watch) = self.deps_watch {
            watch.record_dynamic_watch((self.cur_sheet, self.cur.0, self.cur.1), source, r1, c1, r2, c2);
        }
        let (r1_u, c1_u, r2_u, c2_u) = (r1 as u32, c1 as u32, r2 as u32, c2 as u32);
        let sheet = &self.wb.sheets[source];
        let has_hidden = (skip_filtered && sheet.hidden_rows.intersects_range(r1_u, r2_u))
            || (skip_manual && sheet.hidden_rows_user.intersects_range(r1_u, r2_u));
        let check_nested = skip_nested && sheet.cells().has_formulas();
        if !has_hidden && !check_nested {
            return self.range_values_coords(source, r1, c1, r2, c2);
        }
        if has_hidden {
            let Some((_, _, ur2, uc2)) = sheet.used_bounds() else {
                return Ok(Arg::Range { rows: 0, cols: 1, values: Vec::new().into() });
            };
            if r1_u > ur2 || c1_u > uc2 {
                return Ok(Arg::Range { rows: 0, cols: 1, values: Vec::new().into() });
            }
            let scan_r2 = r2_u.min(ur2);
            let scan_c2 = c2_u.min(uc2);
            let intervals =
                Self::visible_row_intervals(sheet, r1_u, scan_r2, skip_filtered, skip_manual);
            if intervals.is_empty() {
                return Ok(Arg::Range { rows: 0, cols: 1, values: Vec::new().into() });
            }
            let est_rows: usize = intervals.iter().map(|&(a, b)| (b - a) as usize + 1).sum();
            let cols = (scan_c2 - c1_u) as usize + 1;
            let mut out = Vec::with_capacity(est_rows.saturating_mul(cols).min(65_536));
            for (va, vb) in intervals {
                if c1_u == scan_c2 {
                    let p_lo = va / crate::store::PAGE_ROWS;
                    let p_hi = vb / crate::store::PAGE_ROWS;
                    for pi in p_lo..=p_hi {
                        let Some(page) = self.wb.sheets[source].cells().page(pi) else {
                            continue;
                        };
                        let Some(slab) = page.cols.get(c1_u) else {
                            continue;
                        };
                        let page_base = pi * crate::store::PAGE_ROWS;
                        let s_off = va.saturating_sub(page_base) as usize;
                        let e_off = ((vb - page_base) as usize + 1).min(slab.len());
                        if s_off >= e_off {
                            continue;
                        }
                        match slab.as_ref() {
                            crate::store::ColSlab::Numbers(ns) => {
                                let start_w = s_off >> 6;
                                let end_w = (e_off - 1) >> 6;
                                for w in start_w..=end_w {
                                    let mut bits = ns.present[w];
                                    if w == start_w {
                                        bits &= !0u64 << (s_off & 63);
                                    }
                                    if w == end_w && ((e_off - 1) & 63) < 63 {
                                        bits &= (1u64 << (((e_off - 1) & 63) + 1)) - 1;
                                    }
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros() as usize;
                                        bits &= bits - 1;
                                        out.push(FValue::Number(ns.values[(w << 6) + tz]));
                                    }
                                }
                            }
                            crate::store::ColSlab::Values(vs) => {
                                vs.for_each_occupied_in(s_off, e_off, |_, v| {
                                    out.push(to_fvalue(v));
                                });
                            }
                            crate::store::ColSlab::Mixed(cs) => {
                                let has_f = cs.has_formula_in(s_off, e_off);
                                let mut pending_rows: Vec<(u32, bool)> = Vec::new();
                                cs.for_each_occupied_in(s_off, e_off, |ro, cell| {
                                    let abs_row = page_base + ro as u32;
                                    if let Some(src) = cell.formula.as_deref() {
                                        if check_nested
                                            && contains_summary(self.wb, source, src, abs_row, c1_u)
                                        {
                                            return;
                                        }
                                        pending_rows.push((abs_row, true));
                                    } else {
                                        pending_rows.push((abs_row, false));
                                    }
                                });
                                if !has_f {
                                    for (abs_row, _) in pending_rows {
                                        let v = self.wb.sheets[source].value_ref(abs_row, c1_u);
                                        out.push(to_fvalue(v.as_ref()));
                                    }
                                } else {
                                    for (abs_row, is_f) in pending_rows {
                                        if is_f {
                                            let v = self.cell_value(source, abs_row, c1_u).scalar();
                                            if self.requested.is_some() {
                                                return Err(ErrKind::Ref);
                                            }
                                            out.push(v);
                                        } else {
                                            let v = self.wb.sheets[source].value_ref(abs_row, c1_u);
                                            out.push(to_fvalue(v.as_ref()));
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else {
                    let mut coords: Vec<(u32, u32, bool)> = Vec::new();
                    for (pos, view) in self.wb.sheets[source].iter_rect_views((va, c1_u, vb, scan_c2)) {
                        if let crate::store::CellView::Cell(cell) = view
                            && let Some(src) = cell.formula.as_deref()
                        {
                            if check_nested
                                && contains_summary(self.wb, source, src, pos.row, pos.col)
                            {
                                continue;
                            }
                            coords.push((pos.row, pos.col, true));
                        } else {
                            coords.push((pos.row, pos.col, false));
                        }
                    }
                    for (row, col, is_f) in coords {
                        if is_f {
                            let v = self.cell_value(source, row, col).scalar();
                            if self.requested.is_some() {
                                return Err(ErrKind::Ref);
                            }
                            out.push(v);
                        } else {
                            let v = self.wb.sheets[source].value_ref(row, col);
                            out.push(to_fvalue(v.as_ref()));
                        }
                    }
                }
            }
            self.range_reads += est_rows.saturating_mul(cols);
            return Ok(Arg::Range { rows: out.len(), cols: 1, values: out.into() });
        }

        // No hidden rows in range, but `check_nested == true` (sheet has formulas).
        let arg = self.range_values_coords(source, r1, c1, r2, c2)?;
        let Arg::Range { ref values, rows, cols } = arg else { return Ok(arg) };
        let sheet = &self.wb.sheets[source];
        // Fast pre-check: if no Mixed slab in this rect has formulas at all, skip per-cell scan!
        let has_any_formula_in_rect = (c1_u..=c1_u + (cols as u32).saturating_sub(1)).any(|col| {
            let p_lo = r1_u / crate::store::PAGE_ROWS;
            let p_hi = (r1_u + (rows as u32).saturating_sub(1)) / crate::store::PAGE_ROWS;
            (p_lo..=p_hi).any(|pi| {
                sheet
                    .cells()
                    .page(pi)
                    .and_then(|p| p.cols.get(col))
                    .is_some_and(|slab| match slab.as_ref() {
                        crate::store::ColSlab::Mixed(cs) => {
                            let base = pi * crate::store::PAGE_ROWS;
                            let s_off = r1_u.saturating_sub(base) as usize;
                            let e_off = ((r1_u + rows as u32).saturating_sub(base) as usize).min(cs.len());
                            s_off < e_off && cs.has_formula_in(s_off, e_off)
                        }
                        _ => false,
                    })
            })
        });
        if !has_any_formula_in_rect {
            return Ok(arg);
        }
        let mut out: Option<Vec<FValue>> = None;
        for i in 0..rows {
            let row = r1_u + i as u32;
            for j in 0..cols {
                let col = c1_u + j as u32;
                let index = i * cols + j;
                if sheet
                    .formula_of(row, col)
                    .is_some_and(|src| contains_summary(self.wb, source, src, row, col))
                {
                    out.get_or_insert_with(|| values[..index].to_vec());
                } else if let Some(out) = &mut out {
                    out.push(values[index].clone());
                }
            }
        }
        Ok(match out {
            Some(out) => Arg::Range { rows: out.len(), cols: 1, values: out.into() },
            None => arg,
        })
    }

    fn function_args(&mut self, id: FuncId, nodes: &[Node], si: usize) -> Vec<Arg> {
        self.function_args_named(id, id.as_str(), nodes, si)
    }

    fn function_args_named(&mut self, id: FuncId, name: &str, nodes: &[Node], si: usize) -> Vec<Arg> {
        let mut args: Vec<Arg> = Vec::with_capacity(nodes.len());
        let amounts = if matches!(id, FuncId::SumIf | FuncId::AverageIf) { self.sumif_amount_node_shifted(nodes) } else { None };
        for (i, n) in nodes.iter().enumerate() {
            let n = if i == 2 { amounts.as_ref().unwrap_or(n) } else { n };
            let visibility = match id {
                FuncId::Subtotal if i > 0 => {
                    let skip_manual = args[0].first().to_number().unwrap_or_default() >= 100.0;
                    Some((true, skip_manual, true, true))
                }
                FuncId::Aggregate if i == 2 || (i > 2 && args[0].first().to_number().is_ok_and(|f| f < 14.0)) => {
                    let option = args[1].first().to_number().unwrap_or_default() as i64;
                    let skip_hidden = matches!(option, 1 | 3 | 5 | 7);
                    Some((skip_hidden, skip_hidden, option < 4, false))
                }
                _ => None,
            };
            if let Some((filtered, manual, nested, require_ref)) = visibility {
                if matches!(n, Node::Union(_)) {
                    let mut parts = Vec::new();
                    collect_union_areas(n, &mut parts);
                    let mut combined = Vec::new();
                    let mut union_err = None;
                    for part in parts {
                        match self.summary_argument(part, si, filtered, manual, nested, require_ref) {
                            Ok(arg) => combined.extend_from_slice(arg.slice()),
                            Err(e) => {
                                union_err = Some(e);
                                break;
                            }
                        }
                    }
                    if let Some(e) = union_err {
                        args.push(Arg::Val(FValue::Error(e)));
                    } else {
                        let rows = combined.len();
                        args.push(Arg::Range {
                            values: std::sync::Arc::new(combined),
                            rows,
                            cols: usize::from(rows > 0),
                        });
                    }
                } else {
                    let arg = self.summary_argument(n, si, filtered, manual, nested, require_ref)
                        .unwrap_or_else(|e| Arg::Val(FValue::Error(e)));
                    args.push(arg);
                }
                continue;
            }
            if id == FuncId::Aggregate && i == 3 && matches!(n, Node::Ref(_) | Node::Range(_, _)) {
                let k = self.implicit_value(n, si, None);
                args.push(Arg::Val(if k.is_error() { FValue::Error(ErrKind::Value) } else { k }));
                continue;
            }
            if matches!(n, Node::Union(_))
                && id != FuncId::Areas
                && id != FuncId::Index
            {
                let mut parts = Vec::new();
                collect_union_areas(n, &mut parts);
                let mut combined = Vec::new();
                let mut union_err = None;
                for part in parts {
                    match part {
                        Node::Range(a, b) if a.sheet2.is_none() && b.sheet2.is_none() => {
                            match self.range_values(a, b, si) {
                                Ok(arg) => combined.extend_from_slice(arg.slice()),
                                Err(e) => {
                                    union_err = Some(e);
                                    break;
                                }
                            }
                        }
                        _ => {
                            let v = self.eval_node(part, si);
                            match v {
                                FValue::Array(a) => combined.extend_from_slice(&a.data),
                                other => combined.push(other),
                            }
                        }
                    }
                }
                if let Some(e) = union_err {
                    args.push(Arg::Val(FValue::Error(e)));
                } else {
                    let rows = combined.len();
                    args.push(Arg::Range {
                        values: std::sync::Arc::new(combined),
                        rows,
                        cols: usize::from(rows > 0),
                    });
                }
                continue;
            }
            if let Node::Range(a, b) = n && a.sheet2.is_none() && b.sheet2.is_none() {
                args.push(self.range_values(a, b, si).unwrap_or_else(|e| Arg::Val(FValue::Error(e))));
            } else if id.preserves_scalar_reference_name(name) {
                let mut reference = ReturnedRef::Value;
                let value = self.eval_return_node(n, si, Some(&mut reference));
                if reference != ReturnedRef::Value && !matches!(value, FValue::Array(_)) {
                    args.push(Arg::Range { values: vec![value].into(), rows: 1, cols: 1 });
                } else {
                    args.push(Arg::Val(value));
                }
            } else {
                args.push(Arg::Val(self.eval_node(n, si)));
            }
        }
        args
    }

    fn call_generic_id(&mut self, id: FuncId, name: &str, nodes: &[Node], si: usize) -> FValue {
        if matches!(id, FuncId::SumIfs | FuncId::CountIfs | FuncId::AverageIfs | FuncId::MinIfs | FuncId::MaxIfs) {
            return match self.mixed_ifs_args(id, nodes, si) {
                Ok(args) => functions::call_id_in(self.ctx, id, name, &args),
                Err(e) => FValue::Error(e),
            };
        }
        let args = self.function_args_named(id, name, nodes, si);
        functions::call_id_in(self.ctx, id, name, &args)
    }

    #[cfg(test)]
    fn call_generic(&mut self, name: &str, nodes: &[Node], si: usize) -> FValue {
        self.call_generic_id(FuncId::from_upper(name), name, nodes, si)
    }

    fn grid_of(&mut self, n: &Node, si: usize) -> (usize, usize, std::sync::Arc<Vec<FValue>>) {
        match n {
            Node::Ref(re) => {
                if re.sheet2.is_some() || re.book.is_some() {
                    return match self.eval_node(n, si) {
                        FValue::Array(a) => (a.rows, a.cols, a.data.clone()),
                        FValue::Error(e) => (1, 1, vec![FValue::Error(e)].into()),
                        v => (1, 1, vec![v].into()),
                    };
                }
                match self.sheet_index(re.sheet.as_deref(), si) {
                    Ok(idx) => {
                        let r = self.r_row(re).max(0) as u32;
                        let c = self.r_col(re).max(0) as u32;
                        let v = self.cell_value(idx, r, c).scalar();
                        (1, 1, vec![v].into())
                    }
                    Err(_) => (0, 0, vec![].into()),
                }
            }
            Node::Spill(re) => {
                if re.book.is_some() {
                    return (1, 1, vec![FValue::Error(ErrKind::Ref)].into());
                }
                match self.sheet_index(re.sheet.as_deref(), si) {
                    Ok(idx) => {
                        let r = self.r_row(re).max(0) as u32;
                        let c = self.r_col(re).max(0) as u32;
                        match self.spill_value(idx, r, c) {
                            FValue::Array(a) => (a.rows, a.cols, a.data.clone()),
                            FValue::Error(e) => (1, 1, vec![FValue::Error(e)].into()),
                            _ => (1, 1, vec![FValue::Error(ErrKind::Ref)].into()),
                        }
                    }
                    Err(_) => (1, 1, vec![FValue::Error(ErrKind::Ref)].into()),
                }
            }
            Node::Range(a, b) => {
                if a.sheet2.is_some() || b.sheet2.is_some() || a.book.is_some() || b.book.is_some() {
                    return match self.eval_node(n, si) {
                        FValue::Array(a) => (a.rows, a.cols, a.data.clone()),
                        FValue::Error(e) => (0, 0, vec![FValue::Error(e)].into()),
                        _ => (0, 0, vec![].into()),
                    };
                }
                match self.range_values(a, b, si) {
                    Ok(Arg::Range { values, rows, cols }) => (rows, cols, values),
                    _ => (0, 0, vec![].into()),
                }
            }
            _ => match self.eval_node(n, si) {
                FValue::Array(a) => (a.rows, a.cols, a.data.clone()),
                FValue::Error(e) => (0, 0, vec![FValue::Error(e)].into()),
                v => (1, 1, vec![v].into()),
            },
        }
    }

    /// 应用一等公民 lambda（`<= 4` 参数使用内联栈帧，零 HashMap 堆分配）
    fn apply_lambda_val(
        &mut self,
        lam: &crate::formula::value::LambdaVal,
        vals: Vec<FValue>,
        si: usize,
    ) -> FValue {
        // MAP/BYROW/REDUCE and the other helpers require their exact callback signature.
        if vals.len() != lam.params.len() { return FValue::Error(ErrKind::Value); }
        self.apply_lambda_val_extra(lam, vals, &[], &[], si)
    }

    fn call_lambda_nodes(&mut self, lam: &value::LambdaVal, nodes: &[Node], si: usize) -> FValue {
        if !(lam.required..=lam.params.len()).contains(&nodes.len()) {
            return FValue::Error(ErrKind::Value);
        }
        let mut vals = Vec::with_capacity(nodes.len());
        let mut omitted = Vec::with_capacity(nodes.len());
        let mut refs = Vec::with_capacity(nodes.len());
        for node in nodes {
            let mut origin = ReturnedRef::Value;
            let empty = matches!(node, Node::Empty);
            let value = if empty { FValue::Empty } else { self.eval_return_node(node, si, Some(&mut origin)) };
            vals.push(value);
            omitted.push(empty);
            refs.push(origin);
        }
        self.apply_lambda_val_extra(lam, vals, &omitted, &refs, si)
    }

    fn apply_lambda_val_extra(
        &mut self,
        lam: &crate::formula::value::LambdaVal,
        vals: Vec<FValue>,
        omitted_flags: &[bool],
        arg_refs: &[ReturnedRef],
        si: usize,
    ) -> FValue {
        if !(lam.required..=lam.params.len()).contains(&vals.len()) {
            return FValue::Error(ErrKind::Value);
        }
        let needed = lam.params.len().saturating_add(2);
        if self.lambda_slots.saturating_add(needed) > MAX_LAMBDA_SLOTS {
            return FValue::Error(ErrKind::Num);
        }
        let mut frame = value::EnvFrame::with_capacity(lam.params.len());
        let mut extra = EnvExtra::default();
        let passed = vals.len();
        let mut vals = vals.into_iter();
        for (i, p) in lam.params.iter().enumerate() {
            frame.insert_arc(p.clone(), vals.next().unwrap_or(FValue::Empty));
            if i >= passed || omitted_flags.get(i).copied().unwrap_or(false) {
                extra.omitted.push(p.to_ascii_uppercase());
            } else if let Some(reference) = arg_refs.get(i) {
                extra.set_ref(p, *reference);
            }
        }
        let mut next_env = Vec::with_capacity(lam.env.len() + 1);
        next_env.extend(lam.env.iter().cloned());
        next_env.push(std::sync::Arc::new(frame));
        let mut next_extra = lam.env_extra.clone();
        next_extra.push(extra);
        let saved_env = std::mem::replace(&mut self.env_stack, next_env);
        let saved_extra = std::mem::replace(&mut self.env_extra, next_extra);
        let prev_off = self.ref_offset;
        self.ref_offset = (0, 0);
        self.lambda_slots += needed;
        let out = stacker::maybe_grow(256 * 1024, 2 * 1024 * 1024, || {
            self.eval_node(&lam.body, si)
        });
        self.lambda_slots -= needed;
        self.ref_offset = prev_off;
        self.env_stack = saved_env;
        self.env_extra = saved_extra;
        out
    }

    fn resolve_callback(&mut self, node: &Node, si: usize, group: bool) -> Result<Callback, ErrKind> {
        let value = if let Node::Name(raw) = node {
            let builtin = || callback_builtin(raw, group)
                .map(|name| Callback::Builtin(FuncName::from_upper(name))).ok_or(ErrKind::Name);
            // The parser uppercases names. OOXML distinguishes an explicit
            // built-in, a lexical parameter, and an ordinary defined name.
            if raw.starts_with("_XLETA.") {
                return builtin();
            }
            if let Some(local) = self.env_stack.iter().rev().find_map(|frame| frame.get(raw)) {
                local.clone()
            } else if raw.starts_with("_XLPM.") {
                return Err(ErrKind::Name);
            } else if let Some(index) = self.defined_name_index(raw, si, false) {
                self.eval_definition(index, si, None)
            } else {
                return builtin();
            }
        } else {
            self.eval_node(node, si)
        };
        match value {
            FValue::Lambda(lambda) => Ok(Callback::Lambda(lambda)),
            FValue::Error(e) => Err(e),
            scalar => Ok(Callback::Label(scalar)),
        }
    }

    fn apply_callback(&mut self, callback: &Callback, vals: Vec<FValue>, si: usize) -> FValue {
        match callback {
            Callback::Label(_) => FValue::Error(ErrKind::Value),
            Callback::Lambda(lambda) => self.apply_lambda_val(lambda, vals, si),
            Callback::Builtin(name) => {
                let args: Vec<Arg> = vals.into_iter().map(|v| match v {
                    FValue::Array(a) => Arg::Range { rows: a.rows, cols: a.cols, values: a.data.clone() },
                    scalar => Arg::Val(scalar),
                }).collect();
                functions::call_id_in(self.ctx, name.id(), name.as_str(), &args)
            }
        }
    }

    /// 二元运算的操作数一律当成二维块：区域/数组保留 rows×cols，标量是 1×1。
    /// 旧实现直接摊平成 Vec，长度相等就按 1×n 输出，纵向数组会被写成横的。
    fn operand_block(&mut self, n: &Node, si: usize) -> Arg {
        if let Node::Range(a, b) = n {
            if a.sheet2.is_none() && b.sheet2.is_none() {
                if let Ok(range @ Arg::Range { .. }) = self.range_values(a, b, si) {
                    return range;
                }
            }
        }
        Arg::Val(self.eval_node(n, si))
    }

    fn eval_numeric_unary(&mut self, n: &Node, si: usize, op: impl Fn(f64) -> f64) -> FValue {
        let arg = self.operand_block(n, si);
        let (rows, cols) = functions::range_dims(&arg);
        if arg.slice().is_empty() { return FValue::Error(ErrKind::Value); }
        let apply = |v: &FValue| v.to_number().map(|x| FValue::number(op(x))).unwrap_or_else(FValue::Error);
        if rows == 1 && cols == 1 {
            return arg.slice().first().map(apply).unwrap_or(FValue::Error(ErrKind::Value));
        }
        let out = arg.slice().iter().map(apply).collect();
        FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, out)))
    }

    fn eval_binary(&mut self, op: BinOp, l: &Node, r: &Node, si: usize) -> FValue {
        if matches!(
            l,
            Node::Ref(_) | Node::Number(_) | Node::Text(_) | Node::Bool(_) | Node::Empty
        ) && matches!(
            r,
            Node::Ref(_) | Node::Number(_) | Node::Text(_) | Node::Bool(_) | Node::Empty
        ) {
            let lv = self.eval_node(l, si);
            let rv = self.eval_node(r, si);
            if !matches!(lv, FValue::Array(_)) && !matches!(rv, FValue::Array(_)) {
                return bin_scalar(op, &lv, &rv);
            }
            let (left, right) = (Arg::Val(lv), Arg::Val(rv));
            let (lr, lc) = functions::range_dims(&left);
            let (rr, rc) = functions::range_dims(&right);
            let (lv, rv) = (left.slice(), right.slice());
            if lv.is_empty() || rv.is_empty() {
                return FValue::Error(ErrKind::Value);
            }
            let Some((rows, cols)) = broadcast_dims((lr, lc), (rr, rc)) else {
                return FValue::Error(ErrKind::Value);
            };
            let total = match checked_array_len(rows, cols, MAX_ARRAY_CELLS) {
                Ok(n) => n,
                Err(e) => return FValue::Error(e),
            };
            let mut out = Vec::with_capacity(total);
            for i in 0..rows {
                for j in 0..cols {
                    let le = broadcast_get(lv, lr, lc, i, j);
                    let re = broadcast_get(rv, rr, rc, i, j);
                    out.push(bin_scalar(op, &le, &re));
                }
            }
            return FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, out)));
        }
        let prev_floor = self.crop_floor;
        if matches!(
            l,
            Node::Range(..) | Node::Binary(..) | Node::Unary(..) | Node::Percent(..) | Node::Func(..)
        ) && matches!(
            r,
            Node::Range(..) | Node::Binary(..) | Node::Unary(..) | Node::Percent(..) | Node::Func(..)
        ) {
            let pair = [l.clone(), r.clone()];
            if let Some((fr, fc)) = self.collect_full_axis_bounds(&pair, si) {
                self.crop_floor = Some(match prev_floor {
                    Some((pr, pc)) => (pr.max(fr), pc.max(fc)),
                    None => (fr, fc),
                });
            }
        }
        let left = self.operand_block(l, si);
        let right = self.operand_block(r, si);
        self.crop_floor = prev_floor;
        apply_binary_args(op, &left, &right)
    }

    fn validate_ext_or_3d_ref(&self, re: &RefExpr) -> Result<(), ErrKind> {
        if self.r_row(re) < 0 || self.r_col(re) < 0 {
            return Err(ErrKind::Ref);
        }
        if let Some(book) = re.book.as_deref() {
            let li = crate::xlinks::resolve_book(self.wb, book).ok_or(ErrKind::Ref)?;
            if re.sheet2.is_some() {
                self.link_three_d_slots(&self.wb.links[li], re)?;
            } else if crate::xlinks::sheet_slot(&self.wb.links[li], re.sheet.as_deref()).is_none() {
                return Err(ErrKind::Ref);
            }
            return Ok(());
        }
        if re.sheet2.is_some() {
            self.three_d_indices(re)?;
        }
        Ok(())
    }

    fn node_is_valid_ref(&mut self, node: &Node, si: usize) -> bool {
        match node {
            Node::Union(items) => {
                !items.is_empty() && items.iter().all(|item| self.node_is_valid_ref(item, si))
            }
            Node::Ref(re) if re.book.is_some() || re.sheet2.is_some() => {
                self.validate_ext_or_3d_ref(re).is_ok()
            }
            Node::Range(a, b)
                if a.book.is_some()
                    || b.book.is_some()
                    || a.sheet2.is_some()
                    || b.sheet2.is_some() =>
            {
                let rep = if a.book.is_some() || a.sheet2.is_some() { a } else { b };
                self.r_row(a) >= 0
                    && self.r_col(a) >= 0
                    && self.r_row(b) >= 0
                    && self.r_col(b) >= 0
                    && self.validate_ext_or_3d_ref(rep).is_ok()
            }
            Node::Name(n) if !self.env_stack.iter().rev().any(|e| e.contains_key(n)) => {
                if let Some(idx) = self.defined_name_index(n, si, false) {
                    let key = (idx, (self.cur_sheet, self.cur.0, self.cur.1), si);
                    if self.active_names.len() >= 32 || !self.active_names.insert(key) {
                        return false;
                    }
                    let src = self.wb.names[idx].2.trim_start_matches('=').to_string();
                    let ok = compile_at(&src, self.cur.0, self.cur.1).is_ok_and(|parsed| {
                        let prev_off = self.ref_offset;
                        let saved_env = std::mem::take(&mut self.env_stack);
                        let saved_extra = std::mem::take(&mut self.env_extra);
                        self.ref_offset = (0, 0);
                        let r = self.node_is_valid_ref(&parsed, si);
                        self.ref_offset = prev_off;
                        self.env_stack = saved_env;
                        self.env_extra = saved_extra;
                        r
                    });
                    self.active_names.remove(&key);
                    ok
                } else {
                    self.has_tables && crate::table::find_table_data_range(self.wb, n).is_some()
                }
            }
            Node::ScopedName {
                book: None,
                sheet: Some(sh),
                name,
            } => {
                let Ok(target) = self.sheet_index(Some(sh), si) else {
                    return false;
                };
                let Some(idx) = self.defined_name_index(name, target, true) else {
                    return false;
                };
                let key = (idx, (self.cur_sheet, self.cur.0, self.cur.1), target);
                if self.active_names.len() >= 32 || !self.active_names.insert(key) {
                    return false;
                }
                let src = self.wb.names[idx].2.trim_start_matches('=').to_string();
                let ok = compile_at(&src, self.cur.0, self.cur.1).is_ok_and(|parsed| {
                    let prev_off = self.ref_offset;
                    let saved_env = std::mem::take(&mut self.env_stack);
                    let saved_extra = std::mem::take(&mut self.env_extra);
                    self.ref_offset = (0, 0);
                    let r = self.node_is_valid_ref(&parsed, target);
                    self.ref_offset = prev_off;
                    self.env_stack = saved_env;
                    self.env_extra = saved_extra;
                    r
                });
                self.active_names.remove(&key);
                ok
            }
            _ => self.resolve_node_rect(node, si).is_ok(),
        }
    }

    fn count_areas(&mut self, node: &Node, si: usize) -> Result<usize, ErrKind> {
        match node {
            Node::Union(items) => {
                if items.is_empty() {
                    return Err(ErrKind::Value);
                }
                let mut total = 0usize;
                for item in items {
                    total += self.count_areas(item, si)?;
                }
                Ok(total)
            }
            Node::Err(e) => Err(*e),
            Node::Number(_)
            | Node::Text(_)
            | Node::Bool(_)
            | Node::Array(..)
            | Node::Unary(..)
            | Node::Percent(_)
            | Node::Binary(..)
            | Node::Empty => Err(ErrKind::Value),
            Node::Ref(re) if re.book.is_some() || re.sheet2.is_some() => {
                self.validate_ext_or_3d_ref(re)?;
                Ok(1)
            }
            Node::Range(a, b)
                if a.book.is_some()
                    || b.book.is_some()
                    || a.sheet2.is_some()
                    || b.sheet2.is_some() =>
            {
                if self.r_row(a) < 0 || self.r_col(a) < 0 || self.r_row(b) < 0 || self.r_col(b) < 0
                {
                    return Err(ErrKind::Ref);
                }
                let rep = if a.book.is_some() || a.sheet2.is_some() { a } else { b };
                self.validate_ext_or_3d_ref(rep)?;
                Ok(1)
            }
            Node::Name(n) if !self.env_stack.iter().rev().any(|e| e.contains_key(n)) => {
                if let Some(idx) = self.defined_name_index(n, si, false) {
                    let key = (idx, (self.cur_sheet, self.cur.0, self.cur.1), si);
                    if self.active_names.len() >= 32 || !self.active_names.insert(key) {
                        return Err(ErrKind::Name);
                    }
                    let src = self.wb.names[idx].2.trim_start_matches('=').to_string();
                    let res = compile_at(&src, self.cur.0, self.cur.1).and_then(|parsed| {
                        let prev_off = self.ref_offset;
                        let saved_env = std::mem::take(&mut self.env_stack);
                        let saved_extra = std::mem::take(&mut self.env_extra);
                        self.ref_offset = (0, 0);
                        let r = self.count_areas(&parsed, si);
                        self.ref_offset = prev_off;
                        self.env_stack = saved_env;
                        self.env_extra = saved_extra;
                        r
                    });
                    self.active_names.remove(&key);
                    res
                } else if self.has_tables
                    && crate::table::find_table_data_range(self.wb, n).is_some()
                {
                    Ok(1)
                } else {
                    Err(ErrKind::Name)
                }
            }
            Node::ScopedName {
                book: None,
                sheet: Some(sh),
                name,
            } => {
                let target = self.sheet_index(Some(sh), si)?;
                let Some(idx) = self.defined_name_index(name, target, true) else {
                    return Err(ErrKind::Name);
                };
                let key = (idx, (self.cur_sheet, self.cur.0, self.cur.1), target);
                if self.active_names.len() >= 32 || !self.active_names.insert(key) {
                    return Err(ErrKind::Name);
                }
                let src = self.wb.names[idx].2.trim_start_matches('=').to_string();
                let res = compile_at(&src, self.cur.0, self.cur.1).and_then(|parsed| {
                    let prev_off = self.ref_offset;
                    let saved_env = std::mem::take(&mut self.env_stack);
                    let saved_extra = std::mem::take(&mut self.env_extra);
                    self.ref_offset = (0, 0);
                    let r = self.count_areas(&parsed, target);
                    self.ref_offset = prev_off;
                    self.env_stack = saved_env;
                    self.env_extra = saved_extra;
                    r
                });
                self.active_names.remove(&key);
                res
            }
            _ => match self.resolve_node_rect(node, si) {
                Ok(_) => Ok(1),
                Err(ErrKind::Ref)
                    if matches!(node, Node::Func(f, _) if !matches!(
                        f.id(),
                        FuncId::Indirect
                            | FuncId::Offset
                            | FuncId::Index
                            | FuncId::Choose
                            | FuncId::XLookup
                            | FuncId::If
                            | FuncId::Ifs
                            | FuncId::Switch
                            | FuncId::Let
                    )) || matches!(node, Node::Name(n) if self.env_stack.iter().rev().any(|m| m.contains_key(n))) =>
                {
                    Err(ErrKind::Value)
                }
                Err(e) => Err(e),
            },
        }
    }

    /// 把任意产生引用的表达式节点解析成 `(sheet_idx, r1, c1, r2, c2)`（支持 `Ref`/`Range`/`Spill`/`Name`/`DynRange`/`Intersect`/`INDEX`/`OFFSET`/`INDIRECT`/`CHOOSE`/`IF`/`IFS`/`SWITCH`/`LET`/`XLOOKUP`）
    fn resolve_node_rect(
        &mut self,
        node: &Node,
        si: usize,
    ) -> Result<(usize, i64, i64, i64, i64), ErrKind> {
        match node {
            Node::Implicit(arg) => self.implicit_reference(arg, si),
            Node::Func(f, args) if f.id() == FuncId::Single => {
                // Locally bound functions take precedence in eval_func as well.
                if matches!(self.env_stack.iter().rev().find_map(|env| env.get(f.as_str())), Some(FValue::Lambda(_))) {
                    let mut origin = ReturnedRef::Value;
                    self.eval_return_node(node, si, Some(&mut origin));
                    return origin.rect().ok_or(ErrKind::Value);
                }
                match args.as_slice() {
                    [arg] => self.implicit_reference(arg, si),
                    _ => Err(ErrKind::Value),
                }
            }
            Node::Ref(re) if re.book.is_none() && re.sheet2.is_none() => {
                let idx = self.sheet_index(re.sheet.as_deref(), si)?;
                let r = self.r_row(re);
                let c = self.r_col(re);
                if r < 0 || c < 0 {
                    return Err(ErrKind::Ref);
                }
                Ok((idx, r, c, r, c))
            }
            Node::Range(a, b)
                if a.book.is_none() && b.book.is_none() && a.sheet2.is_none() && b.sheet2.is_none() =>
            {
                let idx = self.sheet_index(a.sheet.as_deref().or(b.sheet.as_deref()), si)?;
                let (ar, ac) = (self.r_row(a), self.r_col(a));
                let (br, bc) = (self.r_row(b), self.r_col(b));
                if ar < 0 || ac < 0 || br < 0 || bc < 0 {
                    return Err(ErrKind::Ref);
                }
                Ok((idx, ar.min(br), ac.min(bc), ar.max(br), ac.max(bc)))
            }
            Node::Spill(re) if re.book.is_none() && re.sheet2.is_none() => {
                let idx = self.sheet_index(re.sheet.as_deref(), si)?;
                let r = self.r_row(re);
                let c = self.r_col(re);
                if r < 0 || c < 0 {
                    return Err(ErrKind::Ref);
                }
                let anchor = crate::CellRef::new(r as u32, c as u32);
                let key = (idx, r as u32, c as u32);
                if self.outside_scope(key) {
                    if let Some(&(rows, cols)) = self.wb.sheets[idx].spill_shapes.get(&anchor) {
                        if rows > 0 && cols > 0 {
                            return Ok((idx, r, c, r + rows as i64 - 1, c + cols as i64 - 1));
                        }
                        return Err(ErrKind::Spill);
                    }
                    if let Some((r1, c1, r2, c2)) = self.array_anchor_rect(idx, anchor) {
                        return Ok((idx, r1 as i64, c1 as i64, r2 as i64, c2 as i64));
                    }
                    if is_cached_spill_error(&self.wb.sheets[idx].value(r as u32, c as u32)) {
                        return Err(ErrKind::Spill);
                    }
                    if self.is_dynamic_spill_formula(idx, r as u32, c as u32) {
                        return Ok((idx, r, c, r, c));
                    }
                    return Err(ErrKind::Ref);
                }
                match self.cell_value(idx, r as u32, c as u32) {
                    FValue::Array(a) if a.rows > 0 && a.cols > 0 => {
                        if let Some((r1, c1, r2, c2)) = self.array_anchor_rect(idx, anchor) {
                            Ok((idx, r1 as i64, c1 as i64, r2 as i64, c2 as i64))
                        } else if array_blocked(self.wb, idx, r as u32, c as u32, &a, true) {
                            Err(ErrKind::Spill)
                        } else {
                            Ok((idx, r, c, r + a.rows as i64 - 1, c + a.cols as i64 - 1))
                        }
                    }
                    FValue::Error(e) => Err(e),
                    _ if self.is_dynamic_spill_formula(idx, r as u32, c as u32) => {
                        Ok((idx, r, c, r, c))
                    }
                    _ => Err(ErrKind::Ref),
                }
            }
            Node::Name(n) => {
                if let Some(fi) = self.env_stack.iter().rposition(|e| e.contains_key(n)) {
                    return self
                        .env_extra
                        .get(fi)
                        .and_then(|ex| ex.get_ref(n))
                        .ok_or(ErrKind::Ref);
                }
                if let Some(idx) = self.defined_name_index(n, si, false) {
                    let key = (idx, (self.cur_sheet, self.cur.0, self.cur.1), si);
                    if self.active_names.len() >= 32 || !self.active_names.insert(key) {
                        return Err(ErrKind::Name);
                    }
                    let src = self.wb.names[idx].2.trim_start_matches('=').to_string();
                    let res = compile_at(&src, self.cur.0, self.cur.1).and_then(|parsed| {
                        let prev_off = self.ref_offset;
                        let saved_env = std::mem::take(&mut self.env_stack);
                        let saved_extra = std::mem::take(&mut self.env_extra);
                        self.ref_offset = (0, 0);
                        let r = self.resolve_node_rect(&parsed, si);
                        self.ref_offset = prev_off;
                        self.env_stack = saved_env;
                        self.env_extra = saved_extra;
                        r
                    });
                    self.active_names.remove(&key);
                    return res;
                }
                if self.has_tables
                    && let Some((ti, (r1, c1, r2, c2))) =
                        crate::table::find_table_data_range(self.wb, n)
                {
                    return Ok((ti, r1 as i64, c1 as i64, r2 as i64, c2 as i64));
                }
                Err(ErrKind::Name)
            }
            Node::ScopedName {
                book: None,
                sheet: Some(sh),
                name,
            } => {
                let target = self.sheet_index(Some(sh), si)?;
                let Some(idx) = self.defined_name_index(name, target, true) else {
                    return Err(ErrKind::Name);
                };
                let key = (idx, (self.cur_sheet, self.cur.0, self.cur.1), target);
                if self.active_names.len() >= 32 || !self.active_names.insert(key) {
                    return Err(ErrKind::Name);
                }
                let src = self.wb.names[idx].2.trim_start_matches('=').to_string();
                let res = compile_at(&src, self.cur.0, self.cur.1).and_then(|parsed| {
                    let prev_off = self.ref_offset;
                    let saved_env = std::mem::take(&mut self.env_stack);
                    let saved_extra = std::mem::take(&mut self.env_extra);
                    self.ref_offset = (0, 0);
                    let r = self.resolve_node_rect(&parsed, target);
                    self.ref_offset = prev_off;
                    self.env_stack = saved_env;
                    self.env_extra = saved_extra;
                    r
                });
                self.active_names.remove(&key);
                res
            }
            Node::DynRange(a, b) => {
                let (s1, r1a, c1a, r2a, c2a) = self.resolve_node_rect(a, si)?;
                let (s2, r1b, c1b, r2b, c2b) = self.resolve_node_rect(b, si)?;
                if s1 != s2 {
                    return Err(ErrKind::Ref);
                }
                Ok((s1, r1a.min(r1b), c1a.min(c1b), r2a.max(r2b), c2a.max(c2b)))
            }
            Node::Intersect(a, b) => {
                let (s1, r1a, c1a, r2a, c2a) = self.resolve_node_rect(a, si)?;
                let (s2, r1b, c1b, r2b, c2b) = self.resolve_node_rect(b, si)?;
                if s1 != s2 {
                    return Err(ErrKind::Null);
                }
                let r1 = r1a.max(r1b);
                let c1 = c1a.max(c1b);
                let r2 = r2a.min(r2b);
                let c2 = c2a.min(c2b);
                if r1 > r2 || c1 > c2 {
                    return Err(ErrKind::Null);
                }
                Ok((s1, r1, c1, r2, c2))
            }
            Node::Func(fname, fargs) => match fname.id() {
                FuncId::Index if (2..=4).contains(&fargs.len()) => {
                    let mut areas = Vec::new();
                    collect_union_areas(&fargs[0], &mut areas);
                    if areas.is_empty() {
                        return Err(ErrKind::Ref);
                    }
                    let area_idx = if fargs.len() >= 4 {
                        if matches!(fargs[3], Node::Empty) {
                            return Err(ErrKind::Value);
                        }
                        let n = self.eval_node(&fargs[3], si).scalar().to_number()?;
                        if !n.is_finite() || n.trunc() < 1.0 {
                            return Err(ErrKind::Value);
                        }
                        let k = n.trunc() as usize;
                        if k > areas.len() {
                            return Err(ErrKind::Ref);
                        }
                        k - 1
                    } else {
                        0
                    };
                    let base_node = areas[area_idx];
                    let (idx, br1, bc1, br2, bc2) = self.resolve_node_rect(base_node, si)?;
                    let nrows = br2 - br1 + 1;
                    let ncols = bc2 - bc1 + 1;
                    let row_v = self.eval_node(&fargs[1], si);
                    if matches!(&row_v, FValue::Array(a) if a.rows > 1 || a.cols > 1) {
                        return Err(ErrKind::Ref);
                    }
                    let row_f = row_v.scalar().to_number()?;
                    if !row_f.is_finite() || row_f < 0.0 {
                        return Err(ErrKind::Value);
                    }
                    let row_i = row_f.trunc() as i64;
                    let has_col = fargs.len() >= 3;
                    let col_i = if has_col {
                        let col_v = self.eval_node(&fargs[2], si);
                        if matches!(&col_v, FValue::Array(a) if a.rows > 1 || a.cols > 1) {
                            return Err(ErrKind::Ref);
                        }
                        let col_f = col_v.scalar().to_number()?;
                        if !col_f.is_finite() || col_f < 0.0 {
                            return Err(ErrKind::Value);
                        }
                        col_f.trunc() as i64
                    } else {
                        0
                    };
                    if !has_col && nrows > 1 && ncols > 1 {
                        return Err(ErrKind::Ref);
                    }
                    if !has_col && nrows == 1 && ncols > 1 {
                        if row_i == 0 {
                            return Ok((idx, br1, bc1, br2, bc2));
                        }
                        if row_i > ncols {
                            return Err(ErrKind::Ref);
                        }
                        return Ok((idx, br1, bc1 + row_i - 1, br1, bc1 + row_i - 1));
                    }
                    let (r1, r2) = if row_i == 0 {
                        (br1, br2)
                    } else if row_i > nrows {
                        return Err(ErrKind::Ref);
                    } else {
                        (br1 + row_i - 1, br1 + row_i - 1)
                    };
                    let (c1, c2) = if !has_col && ncols == 1 {
                        (bc1, bc1)
                    } else if col_i == 0 {
                        (bc1, bc2)
                    } else if col_i > ncols {
                        return Err(ErrKind::Ref);
                    } else {
                        (bc1 + col_i - 1, bc1 + col_i - 1)
                    };
                    Ok((idx, r1, c1, r2, c2))
                }
                FuncId::Offset if fargs.len() >= 3 => {
                    let (idx, br1, bc1, br2, bc2) = self.resolve_node_rect(&fargs[0], si)?;
                    let base_h = br2 - br1 + 1;
                    let base_w = bc2 - bc1 + 1;
                    let to_offset_i64 = |v: f64| -> Result<i64, ErrKind> {
                        if !v.is_finite() {
                            return Err(ErrKind::Ref);
                        }
                        let t = v.trunc();
                        if !(-2_000_000.0..=2_000_000.0).contains(&t) {
                            return Err(ErrKind::Ref);
                        }
                        Ok(t as i64)
                    };
                    let dr = to_offset_i64(self.eval_node(&fargs[1], si).to_number()?)?;
                    let dc = to_offset_i64(self.eval_node(&fargs[2], si).to_number()?)?;
                    let h = match fargs.get(3) {
                        Some(n) if !matches!(n, Node::Empty) => {
                            to_offset_i64(self.eval_node(n, si).to_number()?)?
                        }
                        _ => base_h,
                    };
                    let w = match fargs.get(4) {
                        Some(n) if !matches!(n, Node::Empty) => {
                            to_offset_i64(self.eval_node(n, si).to_number()?)?
                        }
                        _ => base_w,
                    };
                    if h == 0 || w == 0 {
                        return Err(ErrKind::Ref);
                    }
                    let r0 = br1.checked_add(dr).ok_or(ErrKind::Ref)?;
                    let c0 = bc1.checked_add(dc).ok_or(ErrKind::Ref)?;
                    let (r1, r2) = if h > 0 {
                        (r0, r0.checked_add(h - 1).ok_or(ErrKind::Ref)?)
                    } else {
                        (r0.checked_add(h + 1).ok_or(ErrKind::Ref)?, r0)
                    };
                    let (c1, c2) = if w > 0 {
                        (c0, c0.checked_add(w - 1).ok_or(ErrKind::Ref)?)
                    } else {
                        (c0.checked_add(w + 1).ok_or(ErrKind::Ref)?, c0)
                    };
                    if r1 < 0 || c1 < 0 || r2 > 1_048_575 || c2 > 16_383 {
                        return Err(ErrKind::Ref);
                    }
                    Ok((idx, r1, c1, r2, c2))
                }
                FuncId::Indirect if !fargs.is_empty() => {
                    let txt = self.eval_node(&fargs[0], si).to_text()?;
                    let a1_style = match fargs.get(1) {
                        Some(n) if !matches!(n, Node::Empty) => self.eval_node(n, si).to_bool()?,
                        _ => true,
                    };
                    self.resolve_indirect_rect(&txt, a1_style, si)
                }
                FuncId::Choose if fargs.len() >= 2 => {
                    let k_v = self.eval_node(&fargs[0], si);
                    if matches!(&k_v, FValue::Array(a) if a.rows > 1 || a.cols > 1) {
                        return Err(ErrKind::Ref);
                    }
                    let k_f = k_v.scalar().to_number()?;
                    if !k_f.is_finite() {
                        return Err(ErrKind::Value);
                    }
                    let k_t = k_f.trunc();
                    if k_t < 1.0 || k_t > (fargs.len() - 1) as f64 {
                        return Err(ErrKind::Value);
                    }
                    self.resolve_node_rect(&fargs[k_t as usize], si)
                }
                FuncId::If if fargs.len() >= 2 => {
                    let cond = self.eval_node(&fargs[0], si);
                    if matches!(&cond, FValue::Array(a) if a.rows > 1 || a.cols > 1) {
                        return Err(ErrKind::Ref);
                    }
                    if cond.scalar().to_bool()? {
                        self.resolve_node_rect(&fargs[1], si)
                    } else if let Some(fb) = fargs.get(2) {
                        self.resolve_node_rect(fb, si)
                    } else {
                        Err(ErrKind::Ref)
                    }
                }
                FuncId::Ifs if fargs.len() >= 2 && fargs.len().is_multiple_of(2) => {
                    let mut i = 0;
                    while i + 1 < fargs.len() {
                        let cond = self.eval_node(&fargs[i], si);
                        if matches!(&cond, FValue::Array(a) if a.rows > 1 || a.cols > 1) {
                            return Err(ErrKind::Ref);
                        }
                        if cond.scalar().to_bool()? {
                            return self.resolve_node_rect(&fargs[i + 1], si);
                        }
                        i += 2;
                    }
                    Err(ErrKind::Na)
                }
                FuncId::Switch if fargs.len() >= 3 => {
                    let expr = self.eval_node(&fargs[0], si);
                    if matches!(&expr, FValue::Array(a) if a.rows > 1 || a.cols > 1) {
                        return Err(ErrKind::Ref);
                    }
                    let target = expr.scalar();
                    if let FValue::Error(e) = target {
                        return Err(e);
                    }
                    let mut i = 1;
                    while i + 1 < fargs.len() {
                        let cv = self.eval_node(&fargs[i], si);
                        if matches!(&cv, FValue::Array(a) if a.rows > 1 || a.cols > 1) {
                            return Err(ErrKind::Ref);
                        }
                        if let Ok(std::cmp::Ordering::Equal) = target.compare(&cv.scalar()) {
                            return self.resolve_node_rect(&fargs[i + 1], si);
                        }
                        i += 2;
                    }
                    if fargs.len().is_multiple_of(2) {
                        self.resolve_node_rect(fargs.last().unwrap(), si)
                    } else {
                        Err(ErrKind::Na)
                    }
                }
                FuncId::Let if fargs.len() >= 3 && fargs.len() % 2 == 1 => {
                    self.env_stack.push(std::sync::Arc::new(value::EnvFrame::new_small()));
                    self.env_extra.push(EnvExtra::default());
                    let mut i = 0;
                    let mut ok = true;
                    while i + 2 < fargs.len() {
                        if let Node::Name(nm) = &fargs[i] {
                            self.bind_let_value(nm.as_str(), &fargs[i + 1], si);
                        } else {
                            ok = false;
                            break;
                        }
                        i += 2;
                    }
                    let out = if ok {
                        self.resolve_node_rect(fargs.last().unwrap(), si)
                    } else {
                        Err(ErrKind::Value)
                    };
                    self.env_stack.pop();
                    self.env_extra.pop();
                    out
                }
                FuncId::XLookup => self.resolve_xlookup_rect(fargs, si),
                _ => Err(ErrKind::Ref),
            },
            _ => Err(ErrKind::Ref),
        }
    }

    /// 解析 `INDIRECT(ref_text, [a1])`：支持 A1、R1C1、溢出引用 (`A1#`)、含 `!`/`'` 的引号表名、整列/整行、命名区域与结构化表格引用
    fn resolve_indirect_rect(
        &mut self,
        txt: &str,
        a1_style: bool,
        si: usize,
    ) -> Result<(usize, i64, i64, i64, i64), ErrKind> {
        let trimmed = txt.trim();
        if trimmed.is_empty() {
            return Err(ErrKind::Ref);
        }
        // 1. 尝试结构化表格引用（如 `Sales[Amount]`、`销售表[金额]`）
        if a1_style
            && self.has_tables
            && trimmed.contains('[')
            && let Some(expanded) =
                crate::table::expand_structured_at(self.wb, si, Some(self.cur.0), Some(self.cur.1), trimmed)
            && expanded != trimmed
        {
            return self.resolve_indirect_rect(&expanded, true, si);
        }
        let cur_r = self.cur.0 as i64;
        let cur_c = self.cur.1 as i64;
        // 2. 尝试工作簿/工作表命名区域与裸表名（同时支持 A1 与 R1C1 模式，`LR-18`）
        if !trimmed.contains(':') {
            if let Some((sh_clean, nm_raw)) = split_indirect_sheet_bang(trimmed) {
                let nm = nm_raw.trim();
                let looks_cell = if a1_style {
                    parse_a1(nm).is_some() || nm.ends_with('#')
                } else {
                    parse_r1c1_atom(nm, cur_r, cur_c).is_ok()
                };
                if !looks_cell
                    && let Ok(target) = self.sheet_index(Some(&sh_clean), si)
                    && self.defined_name_index(nm, target, true).is_some()
                {
                    let node = Node::ScopedName {
                        book: None,
                        sheet: Some(sh_clean),
                        name: nm.into(),
                    };
                    return self.resolve_node_rect(&node, si);
                }
            } else {
                let looks_cell = if a1_style {
                    parse_a1(trimmed).is_some() || trimmed.ends_with('#')
                } else {
                    parse_r1c1_atom(trimmed, cur_r, cur_c).is_ok()
                };
                if !looks_cell {
                    if self.defined_name_index(trimmed, si, false).is_some() {
                        return self.resolve_node_rect(&Node::Name(trimmed.into()), si);
                    }
                    if self.has_tables
                        && let Some((ti, (r1, c1, r2, c2))) =
                            crate::table::find_table_data_range(self.wb, trimmed)
                    {
                        return Ok((ti, r1 as i64, c1 as i64, r2 as i64, c2 as i64));
                    }
                }
            }
        }
        let (sheet, rest) = match split_indirect_sheet_bang(trimmed) {
            Some((sh, r)) => (Some(sh), r.trim()),
            None => (None, trimmed),
        };
        let idx = self.sheet_index(sheet.as_deref(), si)?;
        if !a1_style {
            // R1C1 语法：`R2C3`、`R[1]C[-1]`、`RC`、`R1C1:R3C4`、`R2:R5`、`C1:C3`、`R1C1#`
            if let Some(base) = rest.strip_suffix('#') {
                let (r1, c1, r2, c2) = parse_r1c1_atom(base.trim(), cur_r, cur_c)?;
                if r1 != r2 || c1 != c2 {
                    return Err(ErrKind::Ref);
                }
                let node = Node::Spill(RefExpr {
                    book: None,
                    sheet,
                    sheet2: None,
                    row: r1,
                    col: c1,
                    row_abs: true,
                    col_abs: true,
                });
                let prev_off = self.ref_offset;
                self.ref_offset = (0, 0);
                let res = self.resolve_node_rect(&node, si);
                self.ref_offset = prev_off;
                return res;
            }
            if let Some((a, b)) = rest.split_once(':') {
                let (ra1, ca1, ra2, ca2) = parse_r1c1_atom(a.trim(), cur_r, cur_c)?;
                let (rb1, cb1, rb2, cb2) = parse_r1c1_atom(b.trim(), cur_r, cur_c)?;
                return Ok((
                    idx,
                    ra1.min(rb1),
                    ca1.min(cb1),
                    ra2.max(rb2),
                    ca2.max(cb2),
                ));
            }
            let (r1, c1, r2, c2) = parse_r1c1_atom(rest, cur_r, cur_c)?;
            return Ok((idx, r1, c1, r2, c2));
        }
        // A1 语法：支持单格、溢出引用 (`A1#`)、区域、整列 (`A:C`)、整行 (`1:5`)
        if let Some(base) = rest.strip_suffix('#') {
            let re = parse_a1(base.trim()).ok_or(ErrKind::Ref)?;
            if re.row < 0 || re.col < 0 {
                return Err(ErrKind::Ref);
            }
            let node = Node::Spill(RefExpr {
                book: None,
                sheet,
                sheet2: None,
                row: re.row,
                col: re.col,
                row_abs: true,
                col_abs: true,
            });
            let prev_off = self.ref_offset;
            self.ref_offset = (0, 0);
            let res = self.resolve_node_rect(&node, si);
            self.ref_offset = prev_off;
            return res;
        }
        if let Some((a, b)) = rest.split_once(':') {
            let a = a.trim();
            let b = b.trim();
            if let (Some(ra), Some(rb)) = (parse_a1(a), parse_a1(b)) {
                return Ok((
                    idx,
                    ra.row.min(rb.row),
                    ra.col.min(rb.col),
                    ra.row.max(rb.row),
                    ra.col.max(rb.col),
                ));
            }
            // 整列：`A:C` / `$B:$D`
            if let (Some(ca), Some(cb)) = (parse_col_only(a), parse_col_only(b)) {
                return Ok((idx, 0, ca.min(cb), 1_048_575, ca.max(cb)));
            }
            // 整行：`1:5` / `$2:$2`
            if let (Some(ra), Some(rb)) = (parse_row_only(a), parse_row_only(b)) {
                return Ok((idx, ra.min(rb), 0, ra.max(rb), 16_383));
            }
            return Err(ErrKind::Ref);
        }
        let re = parse_a1(rest).ok_or(ErrKind::Ref)?;
        if re.row < 0 || re.col < 0 {
            return Err(ErrKind::Ref);
        }
        Ok((idx, re.row, re.col, re.row, re.col))
    }

    /// 数据库函数（`DSUM`/`DGET`/`DCOUNT` 等）支持公式条件列：
    /// 当条件区域某列的表头为空或不在数据库列头中且条件格包含公式（如 `=B2>100`）时，
    /// 按行偏移 `(db_row - 1, 0)` 逐行求值该公式判断行是否命中。
    fn try_eval_db_with_formula_criteria(
        &mut self,
        name: &str,
        nodes: &[Node],
        si: usize,
    ) -> Option<FValue> {
        let (db_si, dr1, dc1, dr2, dc2) = self.resolve_node_rect(&nodes[0], si).ok()?;
        let (cr_si, cr1, cc1, cr2, cc2) = self.resolve_node_rect(&nodes[2], si).ok()?;
        let drows = (dr2 - dr1 + 1) as usize;
        let dcols = (dc2 - dc1 + 1) as usize;
        let crows = (cr2 - cr1 + 1) as usize;
        let ccols = (cc2 - cc1 + 1) as usize;
        if drows < 2 || crows < 2 || dcols == 0 || ccols == 0 {
            return None;
        }
        // 检查条件区域是否存在「非匹配表头 + 公式条件格」
        let db_headers: Vec<String> = (0..dcols)
            .map(|c| self.cell_value(db_si, dr1 as u32, (dc1 + c as i64) as u32).display())
            .collect();
        enum CritCol {
            Header(usize),
            Formula,
        }
        let mut col_kinds = Vec::with_capacity(ccols);
        let mut has_formula_col = false;
        for cc in 0..ccols {
            let hdr = self.cell_value(cr_si, cr1 as u32, (cc1 + cc as i64) as u32).display();
            if !hdr.is_empty()
                && let Some(dc) = db_headers.iter().position(|h| h.eq_ignore_ascii_case(&hdr))
            {
                col_kinds.push(CritCol::Header(dc));
            } else {
                // 检查该条件列数据行中是否有公式
                let any_f = (1..crows).any(|cr| {
                    self.wb.sheets[cr_si]
                        .formula_of((cr1 + cr as i64) as u32, (cc1 + cc as i64) as u32)
                        .is_some()
                });
                if any_f {
                    has_formula_col = true;
                    col_kinds.push(CritCol::Formula);
                } else {
                    return None;
                }
            }
        }
        if !has_formula_col {
            return None;
        }
        // 解析字段参数（`DCOUNT`/`DCOUNTA` 允许省略 field，`CA-18`）
        let field_idx: Option<usize> = if matches!(nodes[1], Node::Empty) {
            if matches!(name, "DCOUNT" | "DCOUNTA") {
                None
            } else {
                return Some(FValue::Error(ErrKind::Value));
            }
        } else {
            let field_v = self.eval_node(&nodes[1], si).scalar();
            match field_v {
                FValue::Number(n) => {
                    if !n.is_finite() || n.trunc() < 1.0 || n.trunc() as usize > dcols {
                        return Some(FValue::Error(ErrKind::Value));
                    }
                    Some(n.trunc() as usize - 1)
                }
                FValue::Text(s) => match db_headers.iter().position(|h| h.eq_ignore_ascii_case(&s)) {
                    Some(i) => Some(i),
                    None => return Some(FValue::Error(ErrKind::Value)),
                },
                FValue::Error(e) => return Some(FValue::Error(e)),
                _ => return Some(FValue::Error(ErrKind::Value)),
            }
        };

        // 逐行过滤
        let mut matched_rows = 0usize;
        let mut vals: Vec<FValue> = Vec::new();
        for r in 1..drows {
            let mut matched_any_row = false;
            for cr in 1..crows {
                let mut all_ok = true;
                for (cc, kind) in col_kinds.iter().enumerate() {
                    let crit_r = (cr1 + cr as i64) as u32;
                    let crit_c = (cc1 + cc as i64) as u32;
                    match kind {
                        CritCol::Header(dc) => {
                            let cond = self.cell_value(cr_si, crit_r, crit_c).scalar();
                            if matches!(cond, FValue::Empty) {
                                continue;
                            }
                            let target = self
                                .cell_value(db_si, (dr1 + r as i64) as u32, (dc1 + *dc as i64) as u32)
                                .scalar();
                            if !extra::match_db_criteria(&target, &cond) {
                                all_ok = false;
                                break;
                            }
                        }
                        CritCol::Formula => {
                            let Some(f_str) = self.wb.sheets[cr_si].formula_of(crit_r, crit_c).map(str::to_owned) else {
                                continue;
                            };
                            let raw = f_str.strip_prefix('=').unwrap_or(&f_str);
                            let Ok(parsed) = compile_at(raw, crit_r, crit_c) else {
                                all_ok = false;
                                break;
                            };
                            let shift_r = (r as i64) - 1;
                            let prev = (self.cur_sheet, self.cur, self.ref_offset);
                            self.cur_sheet = cr_si;
                            self.cur = (crit_r, crit_c);
                            self.ref_offset = (shift_r, 0);
                            let res = self.eval_node(&parsed, cr_si).scalar();
                            (self.cur_sheet, self.cur, self.ref_offset) = prev;
                            if !res.to_bool().unwrap_or(false) {
                                all_ok = false;
                                break;
                            }
                        }
                    }
                }
                if all_ok {
                    matched_any_row = true;
                    break;
                }
            }
            if matched_any_row {
                matched_rows += 1;
                if let Some(fi) = field_idx {
                    vals.push(
                        self.cell_value(db_si, (dr1 + r as i64) as u32, (dc1 + fi as i64) as u32)
                            .scalar(),
                    );
                }
            }
        }

        let res = match name {
            "DCOUNT" => Ok(FValue::number(if field_idx.is_none() {
                matched_rows as f64
            } else {
                vals.iter().filter(|v| matches!(v, FValue::Number(_))).count() as f64
            })),
            "DCOUNTA" => Ok(FValue::number(if field_idx.is_none() {
                matched_rows as f64
            } else {
                vals.iter().filter(|v| !matches!(v, FValue::Empty)).count() as f64
            })),
            "DGET" => {
                if vals.is_empty() {
                    Err(ErrKind::Value)
                } else if vals.len() > 1 {
                    Err(ErrKind::Num)
                } else {
                    Ok(vals[0].clone())
                }
            }
            _ => {
                if let Some(FValue::Error(e)) = vals.iter().find(|v| matches!(v, FValue::Error(_))) {
                    return Some(FValue::Error(*e));
                }
                let nums: Vec<f64> = vals
                    .iter()
                    .filter_map(|v| match v {
                        FValue::Number(n) => Some(*n),
                        _ => None,
                    })
                    .collect();
                match name {
                    "DSUM" => Ok(FValue::number(nums.iter().sum())),
                    "DPRODUCT" => Ok(FValue::number(if nums.is_empty() { 0.0 } else { nums.iter().product() })),
                    "DAVERAGE" => {
                        if nums.is_empty() {
                            Err(ErrKind::Div0)
                        } else {
                            Ok(FValue::number(nums.iter().sum::<f64>() / nums.len() as f64))
                        }
                    }
                    "DMAX" => Ok(FValue::number(nums.iter().copied().fold(f64::NEG_INFINITY, f64::max)).scalar()),
                    "DMIN" => Ok(FValue::number(nums.iter().copied().fold(f64::INFINITY, f64::min)).scalar()),
                    "DSTDEV" | "DSTDEVP" | "DVAR" | "DVARP" => {
                        let sample = name == "DSTDEV" || name == "DVAR";
                        functions::std_dev(&nums, sample).map(|sd| {
                            FValue::number(if name.starts_with("DVAR") { sd * sd } else { sd })
                        })
                    }
                    _ => Err(ErrKind::Name),
                }
            }
        };
        Some(res.unwrap_or_else(FValue::Error))
    }
}

fn parse_col_only(s: &str) -> Option<i64> {
    let t = s.trim().trim_start_matches('$');
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let mut col = 0i64;
    for b in t.bytes() {
        col = col * 26 + (b.to_ascii_uppercase() - b'A' + 1) as i64;
    }
    let c = col - 1;
    (0..16_384).contains(&c).then_some(c)
}

fn parse_row_only(s: &str) -> Option<i64> {
    let t = s.trim().trim_start_matches('$');
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let r = t.parse::<i64>().ok()? - 1;
    (0..1_048_576).contains(&r).then_some(r)
}

fn parse_r1c1_atom(s: &str, cur_r: i64, cur_c: i64) -> Result<(i64, i64, i64, i64), ErrKind> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut has_r = false;
    let mut r_val = cur_r;
    if i < bytes.len() && bytes[i].eq_ignore_ascii_case(&b'R') {
        has_r = true;
        i += 1;
        if i < bytes.len() && bytes[i] == b'[' {
            let end = s[i..].find(']').ok_or(ErrKind::Ref)? + i;
            let off: i64 = s[i + 1..end].parse().map_err(|_| ErrKind::Ref)?;
            r_val = cur_r + off;
            i = end + 1;
        } else {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i > start {
                r_val = s[start..i].parse::<i64>().map_err(|_| ErrKind::Ref)? - 1;
            }
        }
    }
    let mut has_c = false;
    let mut c_val = cur_c;
    if i < bytes.len() && bytes[i].eq_ignore_ascii_case(&b'C') {
        has_c = true;
        i += 1;
        if i < bytes.len() && bytes[i] == b'[' {
            let end = s[i..].find(']').ok_or(ErrKind::Ref)? + i;
            let off: i64 = s[i + 1..end].parse().map_err(|_| ErrKind::Ref)?;
            c_val = cur_c + off;
            i = end + 1;
        } else {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i > start {
                c_val = s[start..i].parse::<i64>().map_err(|_| ErrKind::Ref)? - 1;
            }
        }
    }
    if i != bytes.len() || (!has_r && !has_c) {
        return Err(ErrKind::Ref);
    }
    let (r1, r2) = if has_r {
        if !(0..1_048_576).contains(&r_val) {
            return Err(ErrKind::Ref);
        }
        (r_val, r_val)
    } else {
        (0, 1_048_575)
    };
    let (c1, c2) = if has_c {
        if !(0..16_384).contains(&c_val) {
            return Err(ErrKind::Ref);
        }
        (c_val, c_val)
    } else {
        (0, 16_383)
    };
    Ok((r1, c1, r2, c2))
}

impl conditional_index::CriteriaDataSource for Calc<'_> {
    #[inline]
    fn load_col(&mut self, rk: RangeKey) -> Option<std::sync::Arc<Vec<FValue>>> {
        let len = ((rk.3 - rk.1 + 1) as usize).saturating_mul((rk.4 - rk.2 + 1) as usize);
        self.materialize_range(rk, len).ok()
    }

    #[inline]
    fn shared_cond_col(&mut self, rk: RangeKey) -> Option<std::sync::Arc<lookup_cache::SharedCondColumn>> {
        self.shared_cond_col_internal(rk)
    }

    #[inline]
    fn probe_cell(&mut self, rk: RangeKey, row_offset: usize) -> Option<FValue> {
        let (si_p, r1_p, c1_p, r2_p, c2_p) = rk;
        let cols_p = (c2_p - c1_p + 1).max(1) as usize;
        let r = r1_p + (row_off_div(row_offset, cols_p)) as i64;
        let c = c1_p + (row_offset % cols_p) as i64;
        if r > r2_p || c > c2_p || r < 0 || c < 0 {
            return None;
        }
        let v = self.cell_value(si_p, r as u32, c as u32).scalar();
        if self.requested.is_some() {
            None
        } else {
            Some(v)
        }
    }
}

/// Excel 动态数组广播维度：输出为 `(max(a.0, b.0), max(a.1, b.1))`；
/// 维度为 1 的轴重复填充，维度 > 1 且越界的槽位由 `broadcast_get` 填 `#N/A`。
#[inline]
fn broadcast_dims(a: (usize, usize), b: (usize, usize)) -> Option<(usize, usize)> {
    if a.0 == 0 || a.1 == 0 || b.0 == 0 || b.1 == 0 {
        return None;
    }
    Some((a.0.max(b.0), a.1.max(b.1)))
}

#[inline]
fn broadcast_get<'a>(slice: &'a [FValue], rows: usize, cols: usize, r: usize, c: usize) -> FValue {
    let rr = if rows == 1 {
        0
    } else if r < rows {
        r
    } else {
        return FValue::Error(ErrKind::Na);
    };
    let cc = if cols == 1 {
        0
    } else if c < cols {
        c
    } else {
        return FValue::Error(ErrKind::Na);
    };
    slice.get(rr * cols + cc).cloned().unwrap_or(FValue::Error(ErrKind::Na))
}

#[inline]
fn is_3d_ref_node(node: &Node) -> bool {
    match node {
        Node::Ref(r) => r.sheet2.is_some(),
        Node::Range(a, b) => a.sheet2.is_some() || b.sheet2.is_some(),
        _ => false,
    }
}

fn collect_union_areas<'a>(node: &'a Node, out: &mut Vec<&'a Node>) {
    match node {
        Node::Union(items) => {
            for item in items {
                collect_union_areas(item, out);
            }
        }
        other => out.push(other),
    }
}

fn format_sheet_name_for_ref(sheet: &str) -> String {
    let is_r1c1 = {
        let b = sheet.as_bytes();
        if b.is_empty() {
            false
        } else if b[0].eq_ignore_ascii_case(&b'R') {
            let mut i = 1;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i == b.len() {
                true
            } else if b[i].eq_ignore_ascii_case(&b'C') {
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                i == b.len()
            } else {
                false
            }
        } else if b[0].eq_ignore_ascii_case(&b'C') {
            let mut i = 1;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            i == b.len()
        } else {
            false
        }
    };
    let plain = !sheet.is_empty()
        && !sheet.chars().next().is_some_and(|c| c.is_ascii_digit() || c == '.')
        && sheet
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.' || c > '\u{7f}')
        && !sheet.eq_ignore_ascii_case("TRUE")
        && !sheet.eq_ignore_ascii_case("FALSE")
        && parse_a1(sheet).is_none()
        && !is_r1c1;
    if plain {
        sheet.to_string()
    } else {
        format!("'{}'", sheet.replace('\'', "''"))
    }
}

/// 拆分 `INDIRECT` 文本中的表名前缀（支持引号内含 `!` 和 `''` 转义，如 `'Q1!Sales'!A1` / `'Bob''s'!A1`）。
fn split_indirect_sheet_bang(s: &str) -> Option<(String, &str)> {
    let bytes = s.as_bytes();
    if bytes.first() == Some(&b'\'') {
        let mut i = 1usize;
        let mut sheet = String::new();
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    sheet.push('\'');
                    i += 2;
                    continue;
                }
                if i + 1 < bytes.len() && bytes[i + 1] == b'!' {
                    return Some((sheet, &s[i + 2..]));
                }
                return None;
            }
            let ch = s[i..].chars().next()?;
            sheet.push(ch);
            i += ch.len_utf8();
        }
        None
    } else {
        let (sh, rest) = s.split_once('!')?;
        Some((sh.trim().to_string(), rest))
    }
}

fn crit_cache_key(v: &FValue) -> String {
    match v {
        FValue::Empty => "\x00E".to_string(),
        FValue::Number(n) => {
            let x = if *n == 0.0 { 0.0 } else { *n };
            format!("\x00N:{:016x}", x.to_bits())
        }
        FValue::Bool(true) => "\x00B:1".to_string(),
        FValue::Bool(false) => "\x00B:0".to_string(),
        FValue::Error(e) => format!("\x00X:{}", e.text()),
        FValue::Text(s) => format!("\x00T:{s}"),
        _ => "\x00O".to_string(),
    }
}

#[inline]
const fn supports_scalar_array_lift(id: FuncId) -> bool {
    matches!(
        id,
        FuncId::Abs
            | FuncId::Sign
            | FuncId::Int
            | FuncId::Trunc
            | FuncId::Round
            | FuncId::RoundUp
            | FuncId::RoundDown
            | FuncId::Mod
            | FuncId::Quotient
            | FuncId::Power
            | FuncId::Sqrt
            | FuncId::SqrtPi
            | FuncId::Exp
            | FuncId::Ln
            | FuncId::Log10
            | FuncId::Log
            | FuncId::Sin
            | FuncId::Cos
            | FuncId::Tan
            | FuncId::Asin
            | FuncId::Acos
            | FuncId::Atan
            | FuncId::Atan2
            | FuncId::Sinh
            | FuncId::Cosh
            | FuncId::Tanh
            | FuncId::Degrees
            | FuncId::Radians
            | FuncId::Fact
            | FuncId::Combin
            | FuncId::Ceiling
            | FuncId::CeilingMath
            | FuncId::Floor
            | FuncId::FloorMath
            | FuncId::MRound
            | FuncId::Even
            | FuncId::Odd
            | FuncId::Len
            | FuncId::Left
            | FuncId::Right
            | FuncId::Mid
            | FuncId::Lower
            | FuncId::Upper
            | FuncId::Proper
            | FuncId::Trim
            | FuncId::Rept
            | FuncId::Substitute
            | FuncId::Replace
            | FuncId::Find
            | FuncId::Search
            | FuncId::Exact
            | FuncId::Char
            | FuncId::Code
            | FuncId::Value
            | FuncId::Text
            | FuncId::Date
            | FuncId::Time
            | FuncId::Year
            | FuncId::Month
            | FuncId::Day
            | FuncId::Hour
            | FuncId::Minute
            | FuncId::Second
            | FuncId::Weekday
            | FuncId::EDate
            | FuncId::EOMonth
            | FuncId::Days
            | FuncId::DateDif
            | FuncId::WeekNum
            | FuncId::YearFrac
            | FuncId::Pmt
            | FuncId::Fv
            | FuncId::Pv
            | FuncId::Nper
            | FuncId::Ipmt
            | FuncId::Ppmt
            | FuncId::Sln
            | FuncId::Syd
            | FuncId::Not
            | FuncId::IsBlank
            | FuncId::IsNumber
            | FuncId::IsText
            | FuncId::IsNonText
            | FuncId::IsLogical
            | FuncId::IsEven
            | FuncId::IsOdd
            | FuncId::IsError
            | FuncId::IsErr
            | FuncId::IsNa
            | FuncId::ErrorType
    )
}

#[inline]
fn supports_extra_scalar_array_lift(name: &str) -> bool {
    matches!(
        name,
        "ACOSH"
            | "ASINH"
            | "ATANH"
            | "ACOT"
            | "ACOTH"
            | "COT"
            | "COTH"
            | "CSC"
            | "CSCH"
            | "SEC"
            | "SECH"
            | "CLEAN"
            | "ASC"
            | "DOLLAR"
            | "RMB"
            | "FIXED"
            | "NUMBERVALUE"
            | "DAYS360"
            | "DATEVALUE"
            | "TIMEVALUE"
            | "ISOWEEKNUM"
            | "UNICHAR"
            | "UNICODE"
            | "ROMAN"
            | "ARABIC"
            | "BASE"
            | "DECIMAL"
            | "DELTA"
            | "GESTEP"
            | "ERF"
            | "ERF.PRECISE"
            | "ERFC"
            | "ERFC.PRECISE"
            | "GAMMA"
            | "GAUSS"
            | "PHI"
            | "REGEXTEST"
            | "REGEXEXTRACT"
            | "REGEXREPLACE"
            | "LENB"
            | "LEFTB"
            | "RIGHTB"
            | "MIDB"
            | "FINDB"
            | "SEARCHB"
            | "REPLACEB"
            | "DBCS"
            | "WIDECHAR"
            | "JIS"
            | "BAHTTEXT"
            | "DATESTRING"
            | "NUMBERSTRING"
            | "HYPERLINK"
            | "ACCRINT"
            | "ACCRINTM"
            | "RATE"
            | "CUMIPMT"
            | "CUMPRINC"
            | "DB"
            | "DDB"
            | "VDB"
            | "EFFECT"
            | "NOMINAL"
            | "PRICE"
            | "YIELD"
            | "DURATION"
            | "MDURATION"
            | "CEILING.PRECISE"
            | "ISO.CEILING"
            | "FLOOR.PRECISE"
            | "FACTDOUBLE"
            | "COMBINA"
            | "PERMUT"
            | "PERMUTATIONA"
            | "BITAND"
            | "BITOR"
            | "BITXOR"
            | "BITLSHIFT"
            | "BITRSHIFT"
            | "NORM.DIST"
            | "NORMDIST"
            | "NORM.S.DIST"
            | "NORMSDIST"
            | "NORM.INV"
            | "NORMINV"
            | "NORM.S.INV"
            | "NORMSINV"
            | "BINOM.DIST"
            | "BINOMDIST"
            | "POISSON.DIST"
            | "POISSON"
            | "EXPON.DIST"
            | "EXPONDIST"
            | "GAMMA.DIST"
            | "GAMMADIST"
            | "GAMMA.INV"
            | "GAMMAINV"
            | "CHISQ.DIST"
            | "CHISQ.DIST.RT"
            | "CHIDIST"
            | "CHISQ.INV"
            | "CHISQ.INV.RT"
            | "CHIINV"
            | "T.DIST"
            | "T.DIST.2T"
            | "T.DIST.RT"
            | "TDIST"
            | "T.INV"
            | "T.INV.2T"
            | "TINV"
            | "F.DIST"
            | "F.DIST.RT"
            | "FDIST"
            | "F.INV"
            | "F.INV.RT"
            | "FINV"
            | "BETA.DIST"
            | "BETADIST"
            | "BETA.INV"
            | "BETAINV"
            | "WEIBULL.DIST"
            | "WEIBULL"
            | "LOGNORM.DIST"
            | "LOGNORMDIST"
            | "LOGNORM.INV"
            | "LOGINV"
            | "NEGBINOM.DIST"
            | "NEGBINOMDIST"
            | "HYPGEOM.DIST"
            | "HYPGEOMDIST"
    )
}

#[inline]
fn aligned_col_end_row(r1: i64, max_r: u32, orig_r2: i64) -> i64 {
    i64::from(max_r).max(r1 + 255).min(orig_r2)
}

#[inline]
fn row_off_div(off: usize, cols: usize) -> usize {
    off / cols
}

fn apply_binary_args(op: BinOp, left: &Arg, right: &Arg) -> FValue {
    let (lr, lc) = functions::range_dims(left);
    let (rr, rc) = functions::range_dims(right);
    let (lv, rv) = (left.slice(), right.slice());
    if lv.is_empty() || rv.is_empty() {
        return FValue::Error(ErrKind::Value);
    }
    if lr.checked_mul(lc).is_none_or(|n| lv.len() < n)
        || rr.checked_mul(rc).is_none_or(|n| rv.len() < n)
    {
        return FValue::Error(ErrKind::Value);
    }
    if lr == 1 && lc == 1 && rr == 1 && rc == 1 {
        return bin_scalar(op, &lv[0], &rv[0]);
    }
    // Excel 动态数组广播：输出为 `(max(lr, rr), max(lc, rc))`，长度 1 的轴重复，其余越界槽位填 `#N/A`（`DA-4`）
    let Some((rows, cols)) = broadcast_dims((lr, lc), (rr, rc)) else {
        return FValue::Error(ErrKind::Value);
    };
    let total = match checked_array_len(rows, cols, MAX_ARRAY_CELLS) {
        Ok(n) => n,
        Err(e) => return FValue::Error(e),
    };
    let mut out = Vec::with_capacity(total);
    for i in 0..rows {
        for j in 0..cols {
            let le = broadcast_get(lv, lr, lc, i, j);
            let re = broadcast_get(rv, rr, rc, i, j);
            out.push(bin_scalar(op, &le, &re));
        }
    }
    FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, out)))
}

fn format_concat_number(n: f64) -> String {
    if n.is_nan() || n.is_infinite() {
        return "#NUM!".to_owned();
    }
    if n == 0.0 {
        return "0".to_owned();
    }
    let abs = n.abs();
    if (1e-10..1e15).contains(&abs) {
        return crate::model::format_number(n);
    }
    // Excel formula number-to-text emits up to 15 significant digits in fixed notation
    // when the unsigned string fits within 20 characters (e.g. 1E-12 -> "0.000000000001",
    // 1E19 -> "10000000000000000000", while 1E-19 -> "1E-19" and 1E20 -> "1E+20").
    let scientific = format!("{:.14e}", abs);
    if let Some((mant, exp_s)) = scientific.split_once('e') {
        let mant = mant.trim_end_matches('0').trim_end_matches('.');
        let exp: i32 = exp_s.parse().unwrap_or(0);
        let digits = mant.replace('.', "");
        let decimal = exp + 1;
        let width = if decimal <= 0 {
            2 - decimal + digits.len() as i32
        } else if decimal < digits.len() as i32 {
            digits.len() as i32 + 1
        } else {
            decimal
        };
        if width <= 20 {
            let mut out = String::with_capacity(width as usize + usize::from(n.is_sign_negative()));
            if n.is_sign_negative() {
                out.push('-');
            }
            if decimal <= 0 {
                out.push_str("0.");
                for _ in 0..(-decimal) {
                    out.push('0');
                }
                out.push_str(&digits);
            } else if decimal < digits.len() as i32 {
                let split = decimal as usize;
                out.push_str(&digits[..split]);
                out.push('.');
                out.push_str(&digits[split..]);
            } else {
                out.push_str(&digits);
                for _ in 0..(decimal - digits.len() as i32) {
                    out.push('0');
                }
            }
            return out;
        }
    }
    crate::model::format_number(n)
}

#[inline]
fn concat_operand_text(v: &FValue) -> Result<crate::model::CellText, ErrKind> {
    match v {
        FValue::Array(a) => concat_operand_text(&a.get(0, 0)),
        FValue::Number(n) => Ok(format_concat_number(*n).into()),
        other => other.cell_text(),
    }
}

fn bin_scalar(op: BinOp, lv: &FValue, rv: &FValue) -> FValue {
    if let FValue::Error(e) = lv {
        return FValue::Error(*e);
    }
    if let FValue::Error(e) = rv {
        return FValue::Error(*e);
    }

    match op {
        BinOp::Concat => {
            match (concat_operand_text(lv), concat_operand_text(rv)) {
                (Ok(a), Ok(b)) => FValue::Text(a.concat(&b)),
                (Err(e), _) | (_, Err(e)) => FValue::Error(e),
            }
        }
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
            use std::cmp::Ordering::*;
            let ord = match lv.compare(rv) {
                Ok(o) => o,
                Err(e) => return FValue::Error(e),
            };
            let res = match op {
                BinOp::Eq => ord == Equal,
                BinOp::Ne => ord != Equal,
                BinOp::Lt => ord == Less,
                BinOp::Le => ord != Greater,
                BinOp::Gt => ord == Greater,
                _ => ord != Less,
            };
            FValue::Bool(res)
        }
        _ => {
            let a = match lv.to_number() {
                Ok(n) => n,
                Err(e) => return FValue::Error(e),
            };
            let b = match rv.to_number() {
                Ok(n) => n,
                Err(e) => return FValue::Error(e),
            };
            match op {
                BinOp::Add => FValue::number(a + b),
                BinOp::Sub => FValue::number(a - b),
                BinOp::FinalAdd => FValue::number(final_add(a, b)),
                BinOp::FinalSub => FValue::number(final_add(a, -b)),
                BinOp::Mul => FValue::number(a * b),
                BinOp::Div => {
                    if b == 0.0 {
                        FValue::Error(ErrKind::Div0)
                    } else {
                        FValue::number(a / b)
                    }
                }
                BinOp::Pow => {
                    if a == 0.0 {
                        if b == 0.0 {
                            FValue::Error(ErrKind::Num)
                        } else if b < 0.0 {
                            FValue::Error(ErrKind::Div0)
                        } else {
                            FValue::number(0.0)
                        }
                    } else if a < 0.0 && b.fract() != 0.0 {
                        // Excel evaluates (-a)^(1/n) for odd integer n (e.g. (-8)^(1/3) = -2)
                        // as a real root, while returning #NUM! for even roots or non-unit numerators.
                        let inv = 1.0 / b;
                        if inv.is_finite() && inv.abs() < 9_007_199_254_740_992.0 {
                            let n = inv.round();
                            if (n as i64) % 2 != 0 && (inv - n).abs() <= 1e-12 * n.abs() {
                                return FValue::number(-((-a).powf(b)));
                            }
                        }
                        FValue::Error(ErrKind::Num)
                    } else {
                        FValue::number(a.powf(b))
                    }
                }
                _ => FValue::Error(ErrKind::Value),
            }
        }
    }
}

pub fn to_fvalue(v: &crate::model::Value) -> FValue {
    use crate::model::Value as V;
    match v {
        V::Empty => FValue::Empty,
        V::Number(n) => FValue::Number(*n),
        V::Text(s) => FValue::Text(s.clone()),
        V::Bool(b) => FValue::Bool(*b),
        V::Error(e) => FValue::Error(*e),
    }
}

pub fn from_fvalue(v: &FValue) -> crate::model::Value {
    use crate::model::Value as V;
    match v {
        FValue::Empty => V::Empty,
        FValue::Number(n) => V::Number(*n),
        FValue::Text(s) => V::Text(s.clone()),
        FValue::Bool(b) => V::Bool(*b),
        FValue::Error(e) => V::Error(*e),
        FValue::Array(a) => from_fvalue(&a.get(0, 0)),
        // 未调用的 LAMBDA 落盘为标准错误值 #CALC!（`DA-21`）
        FValue::Lambda(_) => V::Error(ErrKind::Calc),
    }
}

/// 将公式单元格/溢出单元格结果落盘为 `Value`：与 Excel 一致，公式结果的 `Empty` 物化为 `0`（`DA-9`）。
#[inline]
fn store_formula_fvalue(v: &FValue) -> crate::model::Value {
    match v {
        FValue::Empty => crate::model::Value::Number(0.0),
        FValue::Array(a) => store_formula_fvalue(&a.get(0, 0)),
        other => from_fvalue(other),
    }
}

fn callable_cache_candidate(value: &crate::Value) -> bool {
    matches!(value, crate::Value::Error(ErrKind::Calc))
        || matches!(value, crate::Value::Text(text) if text.as_ref() == "#CALC!")
}

thread_local! {
    static FN_PROF: std::cell::RefCell<HashMap<String, (u64, f64)>> =
        std::cell::RefCell::new(HashMap::new());
}

fn profile_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("SC_PROFILE").is_some())
}

pub fn prof_reset() {
    FN_PROF.with(|p| p.borrow_mut().clear());
}

pub fn prof_record(name: &str, secs: f64) {
    FN_PROF.with(|p| {
        let mut m = p.borrow_mut();
        let e = m.entry(name.to_string()).or_insert((0, 0.0));
        e.0 += 1;
        e.1 += secs;
    });
}

pub fn prof_dump() -> Vec<(String, u64, f64)> {
    FN_PROF.with(|p| {
        let m = p.borrow();
        let mut v: Vec<(String, u64, f64)> = m.iter().map(|(k, (c, t))| (k.clone(), *c, *t)).collect();
        v.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap());
        v
    })
}

/// 供条件格式解析 DATE(y,m,d) 用
pub fn date_to_serial_pub(y: i32, m: u32, d: u32) -> Option<f64> {
    functions::date_to_serial(y, m, d)
}

/// 供样式模块格式化日期
// 日期体系相关的公开入口（model/style/pivot 用）
pub use functions::{
    current_date_system, date_to_serial_in, serial_to_date_in, set_current_date_system,
    with_date_system,
};

pub fn serial_to_date_pub(serial: f64) -> Option<(i32, u32, u32)> {
    functions::serial_to_date(serial)
}

pub fn parse(src: &str) -> Result<Node, ErrKind> {
    // 整行/整列引用在这里统一展开（兼容未经过 normalize_formula 的直接调用方如条件格式/数据验证），
    // 模型/文件里的原公式保持不变，求值阶段按实际使用区裁剪。
    let rows = crate::expand_whole_rows_cow(src);
    let cols = crate::expand_whole_cols_cow(&rows);
    parse_normalized(&cols)
}

pub(crate) fn parse_normalized(src: &str) -> Result<Node, ErrKind> {
    if src.len() > MAX_FORMULA_BYTES { return Err(ErrKind::Value); }
    let source = crate::lambda_optional::encode(src);
    let toks = lex(&source)?;
    let mut p = Parser {
        toks,
        pos: 0,
        depth: 0,
    };
    let node = p.parse_expr()?;
    if p.pos != p.toks.len() {
        return Err(ErrKind::Value);
    }
    Ok(node)
}

/// 把外部工作簿定义名称展开后的 AST 节点全部绑定到 `[book]`，使其求值走外链缓存路径。
pub(crate) fn qualify_ext_node(node: &mut Node, book: &str, default_sheet: Option<&str>) {
    let bind_ref = |r: &mut RefExpr| {
        if r.book.is_none() {
            r.book = Some(book.to_string());
            if r.sheet.is_none() {
                if let Some(ds) = default_sheet {
                    r.sheet = Some(ds.to_string());
                }
            }
        }
    };
    match node {
        Node::Ref(r) | Node::Spill(r) => bind_ref(r),
        Node::Range(a, b) => {
            bind_ref(a);
            bind_ref(b);
        }
        Node::Name(n) => {
            let nm = std::mem::take(n);
            *node = Node::ScopedName {
                book: Some(book.to_string()),
                sheet: default_sheet.map(str::to_string),
                name: nm,
            };
        }
        Node::ScopedName { book: bk, .. } => {
            if bk.is_none() {
                *bk = Some(book.to_string());
            }
        }
        Node::Implicit(inner) | Node::Unary(_, inner) | Node::Percent(inner) => {
            qualify_ext_node(inner, book, default_sheet);
        }
        Node::Binary(_, l, r) => {
            qualify_ext_node(l, book, default_sheet);
            qualify_ext_node(r, book, default_sheet);
        }
        Node::Func(_, args) => {
            for a in args {
                qualify_ext_node(a, book, default_sheet);
            }
        }
        _ => {}
    }
}

/// 识别 C11 引用范围内、当前求值器尚未实现的合法组合。
///
/// 外部工作簿三维引用现已在原生公式解析与求值中完整实现，此函数保留用于兼容外部调用接口，始终返回 `None`。
pub fn unsupported_reference_combo(src: &str) -> Option<&'static str> {
    let _ = src;
    None
}

/// Early file caches can contain a text error written by an older application.
pub fn is_cached_spill_error(value: &crate::Value) -> bool {
    matches!(value, crate::Value::Error(ErrKind::Spill))
        || matches!(value, crate::Value::Text(text) if text.as_ref() == "#SPILL!")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SpillProbe {
    Footprint(u32, u32),
    NotSpillAnchor,
    Unresolved,
}

/// Probe a deterministic formula cell carrying `#SPILL!` so `Deps` can register a
/// localized `spill_watch` rectangle instead of forcing `requires_full_recalc()`.
pub(crate) fn probe_blocked_spill_shape(wb: &Workbook, key: deps::CellKey) -> SpillProbe {
    let (si, r, c) = key;
    let Some(f_arc) = wb
        .sheets
        .get(si)
        .and_then(|s| s.formula_arc_of(r, c))
    else {
        return SpillProbe::NotSpillAnchor;
    };
    let raw = f_arc.strip_prefix('=').unwrap_or(f_arc);
    // O(1) fast-reject: pure scalar formulas (`=A1+B1`, `=IF(A1>0,B1,C1)`, etc.) can never
    // produce a multi-cell spill array — skip `deps::parallel_inputs` and `Calc` allocation!
    let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
    if (!has_tables || !raw.contains('['))
        && compiled::with_eval_arc(f_arc, r, c, |_, _, _, kind| kind != compiled::ScalarKind::None)
            .unwrap_or(false)
    {
        return SpillProbe::NotSpillAnchor;
    }
    let Some(rects) = deps::parallel_inputs(wb, key, raw) else {
        return SpillProbe::Unresolved;
    };
    for rect in &rects {
        let Some(sh) = wb.sheets.get(rect.sheet) else {
            return SpillProbe::Unresolved;
        };
        let r1 = rect.r1.max(0) as u32;
        let c1 = rect.c1.max(0) as u32;
        let r2 = rect.r2.max(0) as u32;
        let c2 = rect.c2.max(0) as u32;
        if u64::from(r2.saturating_sub(r1) + 1) * u64::from(c2.saturating_sub(c1) + 1) > 65_536 {
            return SpillProbe::Unresolved;
        }
        if sh
            .iter_rect((r1, c1, r2, c2))
            .any(|(_, cell)| cell.formula.is_some() && cell.value == crate::Value::Empty)
        {
            return SpillProbe::Unresolved;
        }
    }
    let expanded = if has_tables && raw.contains('[') {
        crate::table::expand_structured_at(wb, si, Some(r), Some(c), raw)
    } else {
        None
    };
    let body = expanded.as_deref().unwrap_or(raw);
    let mut anchor_scope = HashSet::with_capacity(1);
    anchor_scope.insert(key);
    let ctx = functions::EvalCtx::from_workbook(wb);
    let mut calc = Calc::new_worker(wb, ctx, Some(&anchor_scope), None);
    calc.cur_sheet = si;
    calc.cur = (r, c);
    let val = match compiled::with_shifted(body, r, c, |node, dr, dc| calc.eval_node_shifted(node, si, dr, dc)) {
        Ok(v) => v,
        Err(_) => return SpillProbe::NotSpillAnchor,
    };
    match val {
        FValue::Array(a) if a.rows > 1 || a.cols > 1 => {
            if u64::from(a.rows as u32) * u64::from(a.cols as u32) <= 65_536 {
                SpillProbe::Footprint(a.rows as u32, a.cols as u32)
            } else {
                SpillProbe::Unresolved
            }
        }
        _ => SpillProbe::NotSpillAnchor,
    }
}

/// Disjoint coalesced per-column row intervals `[start, end]` indexing `sheet.spilled`.
/// Answers rect-overlap queries in `O(min(cols, active_cols) * log I)` and rect inserts in
/// `O(cols * log I)`, eliminating `O(A * S)` full-sheet `sheet.spilled` scans and `O(area)`
/// per-cell `HashSet` probes for large spills (e.g. `100,000 × 5`).
#[derive(Default)]
struct SpillColIndex {
    /// `col -> (start_row -> end_row)` where intervals per column are disjoint and non-adjacent.
    cols: std::collections::BTreeMap<u32, std::collections::BTreeMap<u32, u32>>,
}

impl SpillColIndex {
    fn from_spilled(spilled: &crate::model::CellSet<CellRef>) -> Self {
        if spilled.is_empty() {
            return Self::default();
        }
        let mut by_col: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
        for &cr in spilled.iter() {
            by_col.entry(cr.col).or_default().push(cr.row);
        }
        let mut cols = std::collections::BTreeMap::new();
        for (col, mut rows) in by_col {
            rows.sort_unstable();
            let mut intervals = std::collections::BTreeMap::new();
            let mut iter = rows.into_iter();
            if let Some(mut start) = iter.next() {
                let mut end = start;
                for r in iter {
                    if r <= end.saturating_add(1) {
                        end = end.max(r);
                    } else {
                        intervals.insert(start, end);
                        start = r;
                        end = r;
                    }
                }
                intervals.insert(start, end);
            }
            cols.insert(col, intervals);
        }
        Self { cols }
    }

    fn insert_col_interval(&mut self, col: u32, mut lo: u32, mut hi: u32) {
        if lo > hi {
            return;
        }
        let map = self.cols.entry(col).or_default();
        if let Some((&ps, &pe)) = map.range(..=lo).next_back()
            && pe.saturating_add(1) >= lo
        {
            if pe >= hi {
                return;
            }
            lo = ps;
            hi = hi.max(pe);
            map.remove(&ps);
        }
        let mut merge_hi = hi.saturating_add(1);
        loop {
            let Some((&ns, &ne)) = map.range(lo..=merge_hi).next() else {
                break;
            };
            map.remove(&ns);
            if ne > hi {
                hi = ne;
                merge_hi = hi.saturating_add(1);
            }
        }
        map.insert(lo, hi);
    }

    fn insert_rect_excluding_anchor(&mut self, r1: u32, c1: u32, r2: u32, c2: u32) {
        if r1 > r2 || c1 > c2 {
            return;
        }
        if r1 < r2 {
            self.insert_col_interval(c1, r1 + 1, r2);
        }
        if c1 < c2 {
            for col in (c1 + 1)..=c2 {
                self.insert_col_interval(col, r1, r2);
            }
        }
    }

    #[inline]
    fn col_overlaps(intervals: &std::collections::BTreeMap<u32, u32>, lo: u32, hi: u32) -> bool {
        lo <= hi
            && intervals
                .range(..=hi)
                .next_back()
                .is_some_and(|(_, &end)| end >= lo)
    }

    fn overlaps_rect_excluding_anchor(&self, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
        if self.cols.is_empty() || r1 > r2 || c1 > c2 {
            return false;
        }
        for (&col, intervals) in self.cols.range(c1..=c2) {
            let lo = if col == c1 {
                match r1.checked_add(1) {
                    Some(next) if next <= r2 => next,
                    _ => continue,
                }
            } else {
                r1
            };
            if Self::col_overlaps(intervals, lo, r2) {
                return true;
            }
        }
        false
    }
}

fn array_blocked(
    wb: &Workbook,
    si: usize,
    r: u32,
    c: u32,
    a: &value::Array,
    ignore_old_spills: bool,
) -> bool {
    array_blocked_with_index(wb, si, r, c, a, ignore_old_spills, None)
}

fn array_blocked_with_index(
    wb: &Workbook,
    si: usize,
    r: u32,
    c: u32,
    a: &value::Array,
    ignore_old_spills: bool,
    spill_index: Option<&SpillColIndex>,
) -> bool {
    if a.rows == 0 || a.cols == 0 {
        return false;
    }
    if r as u64 + a.rows as u64 > 1_048_576 || c as u64 + a.cols as u64 > 16_384 {
        return true;
    }
    if a.rows == 1 && a.cols == 1 {
        return false;
    }
    let sheet = &wb.sheets[si];
    let r2 = r + a.rows as u32 - 1;
    let c2 = c + a.cols as u32 - 1;
    // 动态数组溢出不能与合并单元格或 Excel Table 区域相交（`DA-26`）
    if sheet.merges.any_overlapping_rect(r, c, r2, c2) {
        return true;
    }
    if sheet
        .tables
        .iter()
        .any(|t| r <= t.range.2 && t.range.0 <= r2 && c <= t.range.3 && t.range.1 <= c2)
    {
        return true;
    }
    let anchor = CellRef::new(r, c);
    let area = a.rows.saturating_mul(a.cols);
    // Small spill footprints (e.g. 1x5 XLOOKUP rows): probe directly without allocating
    // `iter_rect` vectors or scanning the entire `sheet.spilled` set (avoids O(A^2) on batch spills).
    if area <= 64 {
        let has_spilled = !sheet.spilled.is_empty();
        if !ignore_old_spills
            && has_spilled
            && let Some(idx) = spill_index
            && idx.overlaps_rect_excluding_anchor(r, c, r2, c2)
        {
            return true;
        }
        let check_spilled_per_cell = has_spilled && (ignore_old_spills || spill_index.is_none());
        for rr in r..=r2 {
            for cc in c..=c2 {
                let key = CellRef::new(rr, cc);
                if key == anchor {
                    continue;
                }
                if check_spilled_per_cell {
                    let is_spilled = sheet.spilled.contains(&key);
                    if !ignore_old_spills && is_spilled {
                        return true;
                    }
                    if ignore_old_spills && is_spilled {
                        continue;
                    }
                }
                if let Some(cv) = sheet.get_view(rr, cc)
                    && (cv.has_formula() || !cv.value().as_ref().is_empty())
                {
                    return true;
                }
            }
        }
        return false;
    }
    if !ignore_old_spills && !sheet.spilled.is_empty() {
        if let Some(idx) = spill_index {
            if idx.overlaps_rect_excluding_anchor(r, c, r2, c2) {
                return true;
            }
        } else if area <= sheet.spilled.len() {
            for rr in r..=r2 {
                for cc in c..=c2 {
                    let key = CellRef::new(rr, cc);
                    if key != anchor && sheet.spilled.contains(&key) {
                        return true;
                    }
                }
            }
        } else if sheet
            .spilled
            .iter()
            .any(|k| *k != anchor && k.row >= r && k.row <= r2 && k.col >= c && k.col <= c2)
        {
            return true;
        }
    }
    // When `!ignore_old_spills`, all spilled cells overlapping `(r..=r2, c..=c2) \ {anchor}`
    // were already ruled out above, so we skip per-cell `sheet.spilled.contains` probes here.
    let check_spilled_in_views = ignore_old_spills && !sheet.spilled.is_empty();
    sheet.iter_rect_views((r, c, r2, c2)).any(|(key, cv)| {
        if key == anchor {
            return false;
        }
        if check_spilled_in_views && sheet.spilled.contains(&key) {
            return false;
        }
        cv.has_formula() || !cv.value().as_ref().is_empty()
    })
}

/// Zero-allocation bit-identical comparison between a computed `FValue` (under `store_formula_fvalue`
/// semantics) and an already-stored `Value`, preserving `Arc<Page>` CoW sharing, `agg_cache`,
/// and `Store::version` when recalc produces an unchanged result.
#[inline]
fn fvalue_bit_identical_to_stored(fv: &FValue, existing: &crate::model::Value) -> bool {
    use crate::model::Value as V;
    match (fv, existing) {
        (FValue::Empty, V::Number(b)) => 0.0f64.to_bits() == b.to_bits(),
        (FValue::Number(a), V::Number(b)) => a.to_bits() == b.to_bits(),
        (FValue::Text(a), V::Text(b)) => a.same_stored_value(b),
        (FValue::Bool(a), V::Bool(b)) => a == b,
        (FValue::Error(a), V::Error(b)) => a == b,
        (FValue::Lambda(_), V::Error(ErrKind::Calc)) => true,
        (FValue::Array(a), _) => fvalue_bit_identical_to_stored(&a.get(0, 0), existing),
        _ => false,
    }
}

#[inline]
fn value_bit_identical(a: &crate::model::Value, b: &crate::model::Value) -> bool {
    use crate::model::Value as V;
    match (a, b) {
        (V::Number(x), V::Number(y)) => x.to_bits() == y.to_bits(),
        (V::Text(x), V::Text(y)) => x.same_stored_value(y),
        (V::Bool(x), V::Bool(y)) => x == y,
        (V::Error(x), V::Error(y)) => x == y,
        (V::Empty, V::Empty) => true,
        _ => false,
    }
}

#[inline]
fn set_formula_cache_if_changed(sheet: &mut crate::model::Sheet, r: u32, c: u32, fv: &FValue) {
    if let Some(view) = sheet.get_view(r, c)
        && view.has_formula()
        && !fvalue_bit_identical_to_stored(fv, view.value().as_ref())
    {
        sheet.set_formula_cache(r, c, store_formula_fvalue(fv));
    }
}

#[inline]
fn set_spill_tail_if_changed_ret(
    sheet: &mut crate::model::Sheet,
    key: CellRef,
    fv: &FValue,
) -> bool {
    let unchanged = sheet.spilled.contains(&key)
        && !sheet.cleared.contains(&key)
        && sheet.get_view(key.row, key.col).is_some_and(|cv| {
            !cv.has_formula() && fvalue_bit_identical_to_stored(fv, cv.value().as_ref())
        });
    if !unchanged {
        let val = store_formula_fvalue(fv);
        sheet.set(key.row, key.col, Cell { value: val, formula: None });
        sheet.spilled.insert(key);
        true
    } else {
        false
    }
}

#[inline]
fn set_spill_tail_if_changed(
    sheet: &mut crate::model::Sheet,
    key: CellRef,
    fv: &FValue,
) {
    let _ = set_spill_tail_if_changed_ret(sheet, key, fv);
}

/// 把求值结果写回工作表（处理旧式 CSE 固定数组区域、动态数组溢出、`Empty -> 0` 落盘与 `#SPILL!`）
/// 调用方在写入数组前清空旧溢出区域，已被本批次写入的格子也属于冲突。
pub fn write_back(wb: &mut Workbook, results: Vec<(usize, u32, u32, FValue)>) {
    // P2-1: build O(1) CSE lookup map per sheet when `arrays.len() > 8` to prevent O(F*A) scan.
    let cse_maps: Vec<Option<FxHashMap<CellRef, (u32, u32, u32, u32)>>> = wb
        .sheets
        .iter()
        .map(|sh| {
            (sh.arrays.len() > 8).then(|| {
                let mut m = FxHashMap::with_capacity_and_hasher(sh.arrays.len(), fxhash::FxBuildHasher);
                for &(a, rect) in &sh.arrays {
                    if rect.0 == a.row && rect.1 == a.col && rect.2 >= rect.0 && rect.3 >= rect.1 {
                        m.entry(a).or_insert(rect);
                    }
                }
                m
            })
        })
        .collect();
    // Spatial per-column coalesced-interval spill index per sheet for O(cols * log I) overlap checks.
    // Sheets starting with empty `spilled` (e.g. `recalc_selected` after `clear_spills`) enable the
    // index immediately at O(1) cost; sheets with pre-existing spills (e.g. incremental dirty
    // `apply_dirty_results_local`) build lazily only when a large spill or repeated probes warrant it.
    let mut spill_indices: Vec<Option<SpillColIndex>> = wb
        .sheets
        .iter()
        .map(|sh| sh.spilled.is_empty().then(SpillColIndex::default))
        .collect();
    let mut small_probe_budget: Vec<usize> = vec![0; wb.sheets.len()];
    for (si, r, c, v) in results {
        let anchor = CellRef::new(r, c);
        // 旧式 CSE 数组公式（`sheet.arrays`，非 `=TABLE(...)`）：严格裁剪/按 Excel 规则重复或 `#N/A` 填充到固定矩形（`DA-26`）
        let cse_rect = if !wb.sheets[si].arrays.is_empty()
            && !wb.sheets[si]
                .formula_of(r, c)
                .is_some_and(is_table_formula)
        {
            match &cse_maps[si] {
                Some(map) => map.get(&anchor).copied(),
                None => wb.sheets[si]
                    .arrays
                    .iter()
                    .find(|&&(a, rect)| a == anchor && rect.0 == r && rect.1 == c && rect.2 >= rect.0 && rect.3 >= rect.1)
                    .map(|&(_, rect)| rect),
            }
        } else {
            None
        };
        if let Some((ar1, ac1, ar2, ac2)) = cse_rect {
            let target_rows = (ar2 - ar1 + 1) as usize;
            let target_cols = (ac2 - ac1 + 1) as usize;
            if target_rows > 1 || target_cols > 1 || matches!(v, FValue::Array(_)) {
                if target_rows > 1 || target_cols > 1 {
                    let shape = (target_rows as u32, target_cols as u32);
                    if wb.sheets[si].spill_shapes.get(&anchor) != Some(&shape) {
                        wb.sheets[si].spill_shapes.insert(anchor, shape);
                    }
                } else if !wb.sheets[si].spill_shapes.is_empty() {
                    wb.sheets[si].spill_shapes.remove(&anchor);
                }
                for i in 0..target_rows {
                    for j in 0..target_cols {
                        let key = CellRef::new(ar1 + i as u32, ac1 + j as u32);
                        match &v {
                            FValue::Array(a) => {
                                let elem = broadcast_get(&a.data, a.rows, a.cols, i, j);
                                if i == 0 && j == 0 {
                                    set_formula_cache_if_changed(&mut wb.sheets[si], key.row, key.col, &elem);
                                } else {
                                    set_spill_tail_if_changed(&mut wb.sheets[si], key, &elem);
                                }
                            }
                            other => {
                                if i == 0 && j == 0 {
                                    set_formula_cache_if_changed(&mut wb.sheets[si], key.row, key.col, other);
                                } else {
                                    set_spill_tail_if_changed(&mut wb.sheets[si], key, other);
                                }
                            }
                        }
                    }
                }
                if (target_rows > 1 || target_cols > 1)
                    && let Some(idx) = &mut spill_indices[si]
                {
                    idx.insert_rect_excluding_anchor(ar1, ac1, ar2, ac2);
                }
                continue;
            }
        }
        match v {
            FValue::Array(a) => {
                let multi_cell = a.rows > 1 || a.cols > 1;
                let area = a.rows.saturating_mul(a.cols);
                if multi_cell && spill_indices[si].is_none() {
                    if area > 64 || small_probe_budget[si].saturating_add(area) > 256 {
                        spill_indices[si] =
                            Some(SpillColIndex::from_spilled(&wb.sheets[si].spilled));
                    } else {
                        small_probe_budget[si] += area;
                    }
                }
                // 检查溢出区域是否被别的数据/合并格/表格占着
                if array_blocked_with_index(wb, si, r, c, &a, false, spill_indices[si].as_ref()) {
                    // Track the blocked anchor even when no tail cells exist.
                    // A later edit may clear the obstruction anywhere in its footprint.
                    if wb.sheets[si].spill_shapes.get(&anchor) != Some(&(0, 0)) {
                        wb.sheets[si].spill_shapes.insert(anchor, (0, 0));
                    }
                    set_formula_cache_if_changed(&mut wb.sheets[si], r, c, &FValue::Error(ErrKind::Spill));
                    continue;
                }
                let shape = (a.rows as u32, a.cols as u32);
                if wb.sheets[si].spill_shapes.get(&anchor) != Some(&shape) {
                    wb.sheets[si].spill_shapes.insert(anchor, shape);
                }
                if multi_cell && area > 64 {
                    // `array_blocked_with_index(..., false)` proved none of the `area - 1` tails
                    // are in `sheet.spilled` yet, so every tail will insert; reserve once up front.
                    wb.sheets[si].spilled.reserve(area - 1);
                }
                for i in 0..a.rows {
                    for j in 0..a.cols {
                        let key = CellRef::new(r + i as u32, c + j as u32);
                        let elem = a.get(i, j);
                        if i == 0 && j == 0 {
                            set_formula_cache_if_changed(&mut wb.sheets[si], key.row, key.col, &elem);
                        } else {
                            set_spill_tail_if_changed(&mut wb.sheets[si], key, &elem);
                        }
                    }
                }
                if multi_cell
                    && let Some(idx) = &mut spill_indices[si]
                {
                    idx.insert_rect_excluding_anchor(
                        r,
                        c,
                        r + a.rows as u32 - 1,
                        c + a.cols as u32 - 1,
                    );
                }
            }
            other => {
                if matches!(other, FValue::Error(ErrKind::Spill))
                    && !matches!(
                        probe_blocked_spill_shape(wb, (si, r, c)),
                        SpillProbe::NotSpillAnchor
                    )
                {
                    if wb.sheets[si].spill_shapes.get(&anchor) != Some(&(0, 0)) {
                        wb.sheets[si].spill_shapes.insert(anchor, (0, 0));
                    }
                } else if !wb.sheets[si].spill_shapes.is_empty() {
                    wb.sheets[si].spill_shapes.remove(&anchor);
                }
                set_formula_cache_if_changed(&mut wb.sheets[si], r, c, &other);
            }
        }
    }
}

/// 手动模式：把受影响的表记入待计算集合，供“计算工作表”逐表清理。
pub fn mark_pending(wb: &mut Workbook, deps: &deps::Deps, seeds: &[deps::CellKey]) {
    let mut sheets: std::collections::BTreeSet<usize> =
        seeds.iter().map(|(si, _, _)| *si).collect();
    if wb.sheets.iter().any(|sh| sh.removed_spill_requires_recalc) {
        sheets.extend(wb.sheets.iter().enumerate().filter(|(_, sh)| sh.has_formulas()).map(|(i, _)| i));
    } else if !deps.is_empty() {
        for (si, _, _) in deps.edit_closure(seeds) {
            sheets.insert(si);
        }
    }
    wb.calc_pending_sheets.extend(sheets);
    wb.calc_pending = !wb.calc_pending_sheets.is_empty();
}

/// 增量重算：只算受影响的公式单元格，其余用缓存值。
/// 返回实际重算的格子数。
pub fn recalc_dirty(wb: &mut Workbook, deps: &deps::Deps, seeds: &[deps::CellKey]) -> usize {
    recalc_dirty_impl(wb, deps, seeds, None, false).unwrap_or_default()
}

/// A cancelled worker snapshot must be discarded; a completed snapshot is ready to publish.
pub fn recalc_dirty_cancelable(
    wb: &mut Workbook,
    deps: &deps::Deps,
    seeds: &[deps::CellKey],
    cancel: &std::sync::atomic::AtomicBool,
) -> bool {
    recalc_dirty_impl(wb, deps, seeds, Some(cancel), false).is_some()
}

/// Reuse the recorded footprint or seed its actual owner when a materialized
/// spill has grown since this graph was built. Legacy CSE metadata mismatches
/// and ownerless tails still need the full stabilizer.
fn spill_edit_seeds<'a>(
    wb: &Workbook,
    deps: &deps::Deps,
    seeds: &'a [deps::CellKey],
    deps_ready: bool,
) -> Option<std::borrow::Cow<'a, [deps::CellKey]>> {
    if !deps_ready || (wb.calc_iterate && deps.has_uncertain_anchors()) {
        return None;
    }
    let mut augmented = std::borrow::Cow::Borrowed(seeds);
    let bounds = std::cell::OnceCell::new();
    for (si, sheet) in wb.sheets.iter().enumerate() {
        if sheet.removed_spill_requires_recalc
            || (sheet.spill_shapes.is_empty() && !sheet.spilled.is_empty())
            || (!sheet.spill_shapes.is_empty() && wb.calc_iterate)
        {
            return None;
        }
        for &(anchor, (r1, c1, r2, c2)) in &sheet.arrays {
            let single_scalar = (anchor.row, anchor.col) == (r1, c1)
                && (r1, c1) == (r2, c2)
                && !sheet.spill_shapes.contains_key(&anchor)
                && sheet.formula_of(r1, c1).is_some();
            if single_scalar {
                continue;
            }
            if (anchor.row, anchor.col) != (r1, c1)
                || r2 < r1
                || c2 < c1
                || sheet.spill_shapes.get(&anchor) != Some(&(r2 - r1 + 1, c2 - c1 + 1))
            {
                return None;
            }
        }
        for (&anchor, &(rows, cols)) in &sheet.spill_shapes {
            let key = (si, anchor.row, anchor.col);
            if sheet.formula_of(anchor.row, anchor.col).is_none() {
                return None;
            }
            let hits = |height: u32, width: u32| {
                let end_row = anchor.row.saturating_add(height.saturating_sub(1));
                let end_col = anchor.col.saturating_add(width.saturating_sub(1));
                if seeds.len().saturating_mul(sheet.spill_shapes.len()) > 100_000 {
                    let boxes = bounds.get_or_init(|| {
                        let mut boxes = HashMap::<usize, (u32, u32, u32, u32)>::new();
                        for &(s, r, c) in seeds {
                            let b = boxes.entry(s).or_insert((r, c, r, c));
                            *b = (b.0.min(r), b.1.min(c), b.2.max(r), b.3.max(c));
                        }
                        boxes
                    });
                    return boxes.get(&si).is_some_and(|&(r1, c1, r2, c2)| {
                        r2 >= anchor.row && c2 >= anchor.col && r1 <= end_row && c1 <= end_col
                    });
                }
                seeds.iter().any(|&(s, r, c)| {
                    s == si
                        && (anchor.row..=end_row).contains(&r)
                        && (anchor.col..=end_col).contains(&c)
                })
            };
            if rows == 0 || cols == 0 {
                if deps.conservatively_tracks_spill(key) || !hits(u32::MAX, u32::MAX) {
                    continue;
                }
                if seeds.len().saturating_mul(sheet.spill_shapes.len()) <= 100_000
                    && seeds.iter().all(|&(s, r, c)| {
                        s != si
                            || r < anchor.row
                            || c < anchor.col
                            || deps.spill_watch_contains(key, r, c)
                    })
                {
                    continue;
                }
                match probe_blocked_spill_shape(wb, key) {
                    SpillProbe::NotSpillAnchor => continue,
                    SpillProbe::Footprint(h, w) if !hits(h, w) || deps.covers_spill(key, h, w) => {
                        continue;
                    }
                    _ => {}
                }
            } else if deps.covers_spill(key, rows, cols) || !hits(rows, cols) {
                continue;
            }
            augmented.to_mut().push(key);
        }
    }
    Some(augmented)
}

/// Fast check: returns `true` and commits in-place if all results are scalars (with no
/// disappearing `spill_shapes`) or dynamic arrays whose shape and tail values are unchanged.
fn write_dirty_results(wb: &mut Workbook, mut results: Vec<(usize, u32, u32, FValue)>) -> bool {
    let mut stable = true;
    results.retain(|(si, r, c, value)| {
        let sh = &wb.sheets[*si];
        let old = sh.spill_shapes.get(&CellRef::new(*r, *c));
        match value {
            FValue::Array(a) if a.rows > 0 && a.cols > 0 &&
                old.is_some_and(|&(h, w)| (h as usize, w as usize) == (a.rows, a.cols)) => {
                if (a.rows, a.cols) == (1, 1) { return true; }
                stable &= (0..a.rows).all(|y| (0..a.cols).all(|x| {
                    let key = CellRef::new(*r + y as u32, *c + x as u32);
                    (y == 0 && x == 0 || sh.spilled.contains(&key))
                        && sh.get_view(key.row, key.col).is_some_and(|cv| {
                            fvalue_bit_identical_to_stored(&a.get(y, x), cv.value().as_ref())
                        })
                }));
                false
            }
            FValue::Array(_) => { stable = false; false }
            _ if old.is_some() => { stable = false; false }
            _ => true,
        }
    });
    if stable { write_back(wb, results); }
    stable
}

/// Apply dirty calculation results locally, including expanding/shrinking/unblocking/blocking
/// dynamic array spills, and return every cell key whose value or `#` spill shape changed so
/// downstream readers can be converged incrementally via `deps.closure`.
/// Returns `Err(())` only if a legacy CSE `sheet.arrays` anchor changes shape.
fn apply_dirty_results_local(
    wb: &mut Workbook,
    deps: &deps::Deps,
    results: Vec<(usize, u32, u32, FValue)>,
) -> Result<Vec<deps::CellKey>, ()> {
    let any_spill_touch = results.iter().any(|(si, r, c, v)| {
        matches!(v, FValue::Array(_))
            || (!wb.sheets[*si].spill_shapes.is_empty()
                && wb.sheets[*si].spill_shapes.contains_key(&CellRef::new(*r, *c)))
    });
    if !any_spill_touch {
        write_back(wb, results);
        return Ok(Vec::new());
    }
    let array_sets: Vec<Option<FxHashSet<CellRef>>> = wb
        .sheets
        .iter()
        .map(|sh| {
            (sh.arrays.len() > 8).then(|| sh.arrays.iter().map(|&(a, _)| a).collect())
        })
        .collect();
    for (si, r, c, v) in &results {
        let anchor = CellRef::new(*r, *c);
        let is_cse = match &array_sets[*si] {
            Some(set) => set.contains(&anchor),
            None => wb.sheets[*si].arrays.iter().any(|&(a, _)| a == anchor),
        };
        if is_cse {
            let old = wb.sheets[*si].spill_shapes.get(&anchor).copied();
            let same = match (old, v) {
                (Some((h, w)), FValue::Array(a)) => (h as usize, w as usize) == (a.rows, a.cols),
                (None, other) if !matches!(other, FValue::Array(_)) => true,
                _ => false,
            };
            if !same {
                return Err(());
            }
        }
    }
    // Fast path: when every anchor keeps its exact existing spill shape (and tail ownership
    // remains intact with no merge/table overlap), update anchors and tails in-place without
    // cloning `results`, tearing down `spill_shapes`/`spilled`, or building `before_cells`.
    let all_shapes_stable = results.iter().all(|(si, r, c, v)| {
        let sh = &wb.sheets[*si];
        let anchor = CellRef::new(*r, *c);
        let old = sh.spill_shapes.get(&anchor).copied();
        match v {
            FValue::Array(a) => {
                if a.rows == 0 || a.cols == 0 {
                    return false;
                }
                if old != Some((a.rows as u32, a.cols as u32)) {
                    return false;
                }
                if a.rows == 1 && a.cols == 1 {
                    return true;
                }
                if *r as u64 + a.rows as u64 > 1_048_576 || *c as u64 + a.cols as u64 > 16_384 {
                    return false;
                }
                let r2 = *r + a.rows as u32 - 1;
                let c2 = *c + a.cols as u32 - 1;
                if sh.merges.any_overlapping_rect(*r, *c, r2, c2) {
                    return false;
                }
                if sh
                    .tables
                    .iter()
                    .any(|t| *r <= t.range.2 && t.range.0 <= r2 && *c <= t.range.3 && t.range.1 <= c2)
                {
                    return false;
                }
                for dy in 0..a.rows as u32 {
                    for dx in 0..a.cols as u32 {
                        if dy == 0 && dx == 0 {
                            continue;
                        }
                        let tail = CellRef::new(*r + dy, *c + dx);
                        if !sh.spilled.contains(&tail)
                            || sh.get_view(tail.row, tail.col).is_some_and(|cv| cv.has_formula())
                        {
                            return false;
                        }
                    }
                }
                true
            }
            other => old.is_none() && !matches!(other, FValue::Error(ErrKind::Spill)),
        }
    });
    if all_shapes_stable {
        let edited_before: Vec<bool> = wb.sheets.iter().map(|s| s.edited).collect();
        let mut changed: Vec<deps::CellKey> = Vec::new();
        for (si, r, c, v) in results {
            let sh = &mut wb.sheets[si];
            match v {
                FValue::Array(a) => {
                    for i in 0..a.rows {
                        for j in 0..a.cols {
                            let elem = a.get(i, j);
                            if i == 0 && j == 0 {
                                set_formula_cache_if_changed(sh, r, c, &elem);
                            } else {
                                let key = CellRef::new(r + i as u32, c + j as u32);
                                if set_spill_tail_if_changed_ret(sh, key, &elem) {
                                    changed.push((si, key.row, key.col));
                                }
                            }
                        }
                    }
                }
                other => {
                    set_formula_cache_if_changed(sh, r, c, &other);
                }
            }
        }
        for (sheet, was) in wb.sheets.iter_mut().zip(&edited_before) {
            sheet.edited = *was;
        }
        if !changed.is_empty() {
            changed.sort_unstable();
            changed.dedup();
        }
        return Ok(changed);
    }

    let edited_before: Vec<bool> = wb.sheets.iter().map(|s| s.edited).collect();
    let mut before_cells: HashMap<deps::CellKey, crate::Value> = HashMap::new();
    let mut old_shapes: HashMap<deps::CellKey, Option<(u32, u32)>> = HashMap::new();
    let mut array_anchors: HashSet<deps::CellKey> = HashSet::new();

    // 1. Record old values of affected spill footprints and clear ONLY re-evaluated anchors' old tails
    for (si, r, c, v) in &results {
        let anchor = CellRef::new(*r, *c);
        let prev_shape = wb.sheets[*si].spill_shapes.remove(&anchor);
        old_shapes.insert((*si, *r, *c), prev_shape);
        if let Some((old_rows, old_cols)) = prev_shape {
            for dy in 0..old_rows {
                for dx in 0..old_cols {
                    if dy == 0 && dx == 0 {
                        continue;
                    }
                    let tail = CellRef::new(*r + dy, *c + dx);
                    if wb.sheets[*si].spilled.remove(&tail) {
                        before_cells
                            .entry((*si, tail.row, tail.col))
                            .or_insert_with(|| wb.sheets[*si].value(tail.row, tail.col));
                        wb.sheets[*si].set(tail.row, tail.col, Cell::default());
                    }
                }
            }
        }
        if let FValue::Array(a) = v {
            array_anchors.insert((*si, *r, *c));
            if *r as u64 + a.rows as u64 <= 1_048_576 && *c as u64 + a.cols as u64 <= 16_384 {
                for dy in 0..a.rows as u32 {
                    for dx in 0..a.cols as u32 {
                        if dy == 0 && dx == 0 {
                            continue;
                        }
                        let tk = (*si, *r + dy, *c + dx);
                        before_cells
                            .entry(tk)
                            .or_insert_with(|| wb.sheets[*si].value(tk.1, tk.2));
                    }
                }
            }
        }
    }

    // 2. Materialize new scalars and dynamic arrays in deterministic row-major order
    write_back(wb, results);

    for (sheet, was) in wb.sheets.iter_mut().zip(&edited_before) {
        sheet.edited = *was;
    }

    // 3. Collect changed tail cells and any anchor whose `#` spill shape or collision status changed
    let mut changed: Vec<deps::CellKey> = before_cells
        .into_iter()
        .filter_map(|(tk, old_val)| (wb.sheets[tk.0].value(tk.1, tk.2) != old_val).then_some(tk))
        .collect();

    for (akey, prev_shape) in old_shapes {
        let now_shape = wb.sheets[akey.0]
            .spill_shapes
            .get(&CellRef::new(akey.1, akey.2))
            .copied();
        if array_anchors.contains(&akey) && now_shape == Some((0, 0)) {
            changed.push(akey);
        } else if deps.has_spill_op_refs() && prev_shape != now_shape {
            changed.push(akey);
        }
    }
    changed.sort_unstable();
    changed.dedup();
    Ok(changed)
}

/// Topologically sort a dirty evaluation slice using `deps.refs` with deduplicated
/// rectangle super-nodes (`O(N + unique_ranges)`), ensuring cross-sheet formula key columns
/// (e.g. `Sheet2` formulas) evaluate BEFORE downstream `VLOOKUP`s on `Sheet1` even on serial paths.
/// Ties and cycles preserve deterministic `(sheet, row, col)` order.
fn toposort_dirty_order(order: &mut Vec<deps::CellKey>, deps: &deps::Deps) {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    let n = order.len();
    if n <= 1 {
        return;
    }
    debug_assert!(order.is_sorted());
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut indeg: Vec<u32> = vec![0; n];
    let mut rect_nodes: FxHashMap<(u32, u32, u32, u32, u32), usize> = FxHashMap::default();
    let max_edges = (n.saturating_mul(16)).max(65_536);
    let mut edges = 0usize;

    for u in 0..n {
        let Some(view) = deps.refs.get(&order[u]) else {
            continue;
        };
        for &rect in view.as_slice() {
            let rsi = rect.sheet as usize;
            if rect.r1 == rect.r2 && rect.c1 == rect.c2 {
                if let Ok(p) = order.binary_search(&(rsi, rect.r1, rect.c1))
                    && p != u
                {
                    adj[p].push(u);
                    indeg[u] += 1;
                    edges += 1;
                }
            } else {
                let rkey = (rect.sheet, rect.r1, rect.c1, rect.r2, rect.c2);
                let vid = if let Some(&existing) = rect_nodes.get(&rkey) {
                    existing
                } else {
                    let lo = order.partition_point(|&(s, r, _)| (s, r) < (rsi, rect.r1));
                    let mut matched: Vec<usize> = Vec::new();
                    let mut idx = lo;
                    while idx < n {
                        let (s, r, c) = order[idx];
                        if s != rsi || r > rect.r2 {
                            break;
                        }
                        if c >= rect.c1 && c <= rect.c2 {
                            matched.push(idx);
                            if edges + matched.len() > max_edges {
                                return;
                            }
                        }
                        idx += 1;
                    }
                    let assigned = if matched.is_empty() {
                        usize::MAX
                    } else {
                        let id = adj.len();
                        adj.push(Vec::new());
                        indeg.push(matched.len() as u32);
                        for p in matched {
                            adj[p].push(id);
                            edges += 1;
                        }
                        id
                    };
                    rect_nodes.insert(rkey, assigned);
                    assigned
                };
                if vid != usize::MAX {
                    adj[vid].push(u);
                    indeg[u] += 1;
                    edges += 1;
                }
            }
            if edges > max_edges {
                return;
            }
        }
    }

    let mut heap: BinaryHeap<Reverse<usize>> = BinaryHeap::new();
    for (i, &deg) in indeg.iter().enumerate() {
        if deg == 0 {
            heap.push(Reverse(i));
        }
    }
    let mut sorted = Vec::with_capacity(n);
    let mut visited = vec![false; n];
    while let Some(Reverse(x)) = heap.pop() {
        if x < n {
            sorted.push(order[x]);
            visited[x] = true;
        }
        for &y in &adj[x] {
            indeg[y] -= 1;
            if indeg[y] == 0 {
                heap.push(Reverse(y));
            }
        }
    }
    if sorted.len() < n {
        for i in 0..n {
            if !visited[i] {
                sorted.push(order[i]);
            }
        }
    }
    *order = sorted;
}

fn recalc_dirty_impl(
    wb: &mut Workbook,
    deps: &deps::Deps,
    seeds: &[deps::CellKey],
    cancel: Option<&std::sync::atomic::AtomicBool>,
    small_interactive: bool,
) -> Option<usize> {
    let cancelled = || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed));
    if cancelled() { return None; }
    if wb.calc_manual {
        normalize_displayed_seeds(wb, seeds);
        mark_pending(wb, deps, seeds);
        return Some(0);
    }
    if profile_enabled() {
        prof_reset();
    }
    if seeds.is_empty() {
        return Some(0);
    }
    for &(si, r, c) in seeds {
        if let Some(sheet) = wb.sheets.get_mut(si)
            && !sheet.spilled.is_empty()
        {
            sheet.spilled.remove(&CellRef::new(r, c));
        }
    }
    // TABLE reads scenario headers and the master formula implicitly.
    // The parallel evaluators operate on unformatted values. Use the cell evaluator when
    // the workbook quantizes each formula before its dependents can read the result.
    let use_dirty = !wb.precision_as_displayed && !deps.requires_full_recalc() && !has_registered_data_tables(wb);
    let Some(seeds) = use_dirty.then(|| spill_edit_seeds(wb,deps,seeds,true)).flatten() else {
        if small_interactive && wb.sheets.iter().any(|sh| sh.formula_cells().any(|(key, cell)| {
            cell.formula.as_ref().is_some_and(|src| sequence_needs_budget(sh, src, key.row, key.col))
        })) {
            return None;
        }
        let count = wb.sheets.iter().map(|s| s.formula_cells().count()).sum();
        return recalc_all_force_impl(wb, cancel, None).then_some(count);
    };
    let seeds = seeds.as_ref();
    let mut order = deps.edit_closure_vec_for_wb(wb, seeds, cancel)?;
    // 修改的公式也必须计算，不能只算它的下游。
    for &key in seeds {
        if wb
            .sheets
            .get(key.0)
            .and_then(|s| s.formula_arc_of(key.1, key.2))
            .is_some()
        {
            order.push(key);
        }
    }
    if order.is_empty() {
        wb.mark_recalc_synced();
        return Some(0);
    }
    if !order.is_sorted() {
        order.sort_unstable();
    }
    order.dedup();
    // Inspect only the dirty closure, not every formula on each keystroke.
    // Hand expensive work back to the budgeted planner before any writeback.
    if small_interactive && order.iter().any(|&(si, r, c)| {
        wb.sheets[si].formula_arc_of(r, c).is_some_and(|src| sequence_needs_budget(&wb.sheets[si], src, r, c))
    }) {
        return None;
    }
    let prev_now = functions::ensure_now_snapshot_in(wb.date_system);
    let eval_ctx = functions::EvalCtx::from_workbook(wb);

    // Ultra-fast path for width-1 sequential chains (`chain 1M`): skips building both 32 MB
    // `HashSet<CellKey>` AND `Plan::build` CSR structures completely!
    if !wb.calc_iterate
        && !profile_enabled()
        && order.len() >= 256
        && let Some(chain_batch) =
            dependency_batch::try_eval_tight_forward_chain(wb, &order, true, cancel, None)
        && chain_batch.pending.is_empty()
    {
        let total_evaluated = order.len();
        let Ok(changed_tails) = apply_dirty_results_local(wb, deps, chain_batch.values) else {
            functions::set_now_snapshot(prev_now);
            let count = wb.sheets.iter().map(|s| s.formula_cells().count()).sum();
            return recalc_all_force_impl(wb, cancel, None).then_some(count);
        };
        if changed_tails.is_empty() {
            functions::set_now_snapshot(prev_now);
            wb.mark_recalc_synced();
            return Some(total_evaluated);
        }
        // Rare spill-tail follow-up after a chain: continue from `changed_tails`
        let dirty = deps.closure_excluding_watches(&changed_tails, &order.iter().copied().collect());
        if dirty.is_empty() {
            functions::set_now_snapshot(prev_now);
            wb.mark_recalc_synced();
            return Some(total_evaluated);
        }
        order = dirty.iter().copied().collect();
        order.sort_unstable();
    }

    let mut dirty: HashSet<deps::CellKey> = order.iter().copied().collect();

    if wb.calc_iterate {
        let passes = wb.calc_max_iterations.max(1) as usize;
        // 迭代重算前先清理上一轮残留的错误值并记录初始基线，防止上次循环引用 #REF! 污染收敛
        let mut prev_nums: HashMap<deps::CellKey, f64> = HashMap::with_capacity(order.len());
        for &key in &order {
            let v = wb.sheets[key.0]
                .get(key.1, key.2)
                .map(|c| c.value.clone())
                .unwrap_or(crate::model::Value::Empty);
            match v {
                crate::model::Value::Number(n) => {
                    prev_nums.insert(key, n);
                }
                crate::model::Value::Error(_) => {
                    wb.sheets[key.0].set_formula_cache(key.1, key.2, crate::model::Value::Number(0.0));
                    prev_nums.insert(key, 0.0);
                }
                _ => {
                    prev_nums.insert(key, 0.0);
                }
            }
        }
        let mut last_count = 0usize;
        for pass in 0..passes {
            if cancelled() {
                functions::set_now_snapshot(prev_now);
                return None;
            }
            let results = {
                let mut calc = Calc::new(wb);
                calc.scope = Some(&dirty);
                let mut results = Vec::with_capacity(order.len());
                for &(si, r, c) in &order {
                    if cancelled() {
                        drop(calc);
                        functions::set_now_snapshot(prev_now);
                        return None;
                    }
                    results.push((si, r, c, calc.cell_value(si, r, c)));
                }
                results
            };
            if !write_dirty_results(wb, results) {
                functions::set_now_snapshot(prev_now);
                let count = wb.sheets.iter().map(|s| s.formula_cells().count()).sum();
                return recalc_all_force_impl(wb, cancel, None).then_some(count);
            }
            last_count = order.len();
            let mut max_delta = 0.0f64;
            for key in &order {
                let cur = wb.sheets[key.0]
                    .get(key.1, key.2)
                    .map(|c| match c.value {
                        crate::model::Value::Number(n) => n,
                        _ => 0.0,
                    })
                    .unwrap_or(0.0);
                let prev = prev_nums.get(key).copied().unwrap_or(0.0);
                max_delta = max_delta.max((cur - prev).abs());
                prev_nums.insert(*key, cur);
            }
            if pass > 0 && max_delta < wb.calc_max_change {
                break;
            }
        }
        functions::set_now_snapshot(prev_now);
        wb.mark_recalc_synced();
        return Some(last_count);
    }

    let mut total_evaluated = 0usize;
    let mut volatile_values: FxHashMap<VolatileKey, FValue> = FxHashMap::default();
    let shared_caches = SharedCalcCaches::default();
    for hop in 0..8usize {
        let parallel = if profile_enabled() {
            None
        } else {
            dependency_batch::dirty(wb, &order, &dirty, &shared_caches, eval_ctx, cancel)
        };
        if cancelled() {
            functions::set_now_snapshot(prev_now);
            return None;
        }
        let results = if let Some(mut batch) = parallel {
            #[cfg(test)]
            record_test_parallel_arrays(&batch.values, &batch.pending);
            if !batch.pending.is_empty() {
                let fast_scope = (!dirty.is_empty()).then(|| FastScope::from_std(&dirty));
                let mut pending_updates = Vec::with_capacity(batch.pending.len());
                {
                    let mut calc = Calc::new(wb);
                    calc.scope = Some(&dirty);
                    calc.fast_scope = fast_scope.as_ref();
                    calc.cancel = cancel;
                    calc.deps_watch = Some(deps);
                    calc.shared = Some(&shared_caches);
                    calc.batch_results = Some(BatchResults {
                        values: &batch.values,
                        pending: &batch.pending,
                    });
                    calc.volatile_values = std::mem::take(&mut volatile_values);
                    for &slot in &batch.pending {
                        if cancelled() || calc.aborted {
                            drop(calc);
                            functions::set_now_snapshot(prev_now);
                            return None;
                        }
                        let (si, r, c) = order[slot];
                        let v = calc.cell_value(si, r, c);
                        if calc.aborted {
                            drop(calc);
                            functions::set_now_snapshot(prev_now);
                            return None;
                        }
                        #[cfg(test)]
                        record_test_pending_serial_eval(&v);
                        pending_updates.push((slot, v));
                    }
                    volatile_values = std::mem::take(&mut calc.volatile_values);
                }
                for (slot, v) in pending_updates {
                    batch.values[slot].3 = v;
                }
            }
            batch.values
        } else {
            toposort_dirty_order(&mut order, deps);
            let fast_scope = (!dirty.is_empty()).then(|| FastScope::from_std(&dirty));
            let mut calc = Calc::new(wb);
            calc.scope = Some(&dirty);
            calc.fast_scope = fast_scope.as_ref();
            calc.cancel = cancel;
            calc.deps_watch = Some(deps);
            calc.shared = Some(&shared_caches);
            calc.volatile_values = std::mem::take(&mut volatile_values);
            let mut results = Vec::with_capacity(order.len());
            for &(si, r, c) in &order {
                if cancelled() || calc.aborted {
                    drop(calc);
                    functions::set_now_snapshot(prev_now);
                    return None;
                }
                let v = calc.cell_value(si, r, c);
                if calc.aborted {
                    drop(calc);
                    functions::set_now_snapshot(prev_now);
                    return None;
                }
                results.push((si, r, c, v));
            }
            volatile_values = std::mem::take(&mut calc.volatile_values);
            results
        };
        total_evaluated += order.len();
        let Ok(changed_tails) = apply_dirty_results_local(wb, deps, results) else {
            functions::set_now_snapshot(prev_now);
            let count = wb.sheets.iter().map(|s| s.formula_cells().count()).sum();
            return recalc_all_force_impl(wb, cancel, None).then_some(count);
        };
        if changed_tails.is_empty() {
            shared_caches.commit_vertical_lookups(wb, None);
            break;
        }
        let next_dirty = deps.closure_excluding_watches(&changed_tails, &dirty);
        if next_dirty.is_empty() {
            shared_caches.commit_vertical_lookups(wb, None);
            break;
        }
        if hop + 1 == 8 {
            functions::set_now_snapshot(prev_now);
            let count = wb.sheets.iter().map(|s| s.formula_cells().count()).sum();
            return recalc_all_force_impl(wb, cancel, None).then_some(count);
        }
        shared_caches.invalidate_cells(&order);
        shared_caches.invalidate_cells(&changed_tails);
        dirty = next_dirty;
        order = dirty.iter().copied().collect();
        order.sort_unstable();
    }
    if profile_enabled() {
        for (n, c, t) in prof_dump().into_iter().take(6) {
            eprintln!("  [edit] {n:<12} {c:>7} 次  {t:>7.3}s");
        }
    }
    functions::set_now_snapshot(prev_now);
    wb.mark_recalc_synced();
    Some(total_evaluated)
}

const INTERACTIVE_SPILL_CELLS: usize = 4096;

fn large_spill(&(rows, cols): &(u32, u32)) -> bool {
    u64::from(rows) * u64::from(cols) > INTERACTIVE_SPILL_CELLS as u64
}

// Small books normally bypass the deadline. Only dimensions known from
// literals can safely bypass it. Cached formula results may still change.
fn sequence_needs_budget(
    sh: &crate::Sheet, src: &std::sync::Arc<str>, row: u32, col: u32,
) -> bool {
    if !src.as_bytes().windows(8).any(|w| w.eq_ignore_ascii_case(b"SEQUENCE")) {
        return false;
    }
    compiled::with_shifted_arc(src, row, col, |node, dr, dc| {
        let literal = |arg: &Node| -> Option<f64> {
            match arg {
                Node::Number(n) => Some(*n),
                Node::Ref(a) if a.book.is_none() && a.sheet.is_none() && a.sheet2.is_none() => {
                    let r = u32::try_from(a.row + if a.row_abs { 0 } else { dr }).ok()?;
                    let c = u32::try_from(a.col + if a.col_abs { 0 } else { dc }).ok()?;
                    let input = sh.authored_input(r, c)?;
                    match (&input.formula, &input.value) {
                        (None, crate::Value::Number(n)) => Some(*n),
                        _ => None,
                    }
                }
                _ => None,
            }
        };
        // The enclosing formula may be IF, arithmetic or an aggregate. Keep
        // its normal immediate semantics when every SEQUENCE is known small.
        fn needs_budget(node: &Node, literal: &impl Fn(&Node) -> Option<f64>) -> bool {
            match node {
                Node::Func(name, args) if name.as_str() == "SEQUENCE" => {
                    let Some(rows) = args.first().and_then(literal) else { return true };
                    let cols = match args.get(1) {
                        None | Some(Node::Empty) => 1.0,
                        Some(arg) => match literal(arg) {
                            Some(n) => n,
                            None => return true,
                        },
                    };
                    rows.trunc() * cols.trunc() > INTERACTIVE_SPILL_CELLS as f64
                        || args.iter().skip(2).any(|arg| needs_budget(arg, literal))
                }
                Node::Func(_, args) | Node::Union(args) => args.iter().any(|n| needs_budget(n, literal)),
                Node::Unary(_, n) | Node::Implicit(n) | Node::Percent(n) => needs_budget(n, literal),
                Node::Binary(_, a, b) | Node::DynRange(a, b) | Node::Intersect(a, b) => {
                    needs_budget(a, literal) || needs_budget(b, literal)
                }
                _ => false,
            }
        }
        needs_budget(node, &literal)
    }).unwrap_or(false)
}

pub const INTERACTIVE_FRAME_BUDGET: std::time::Duration = std::time::Duration::from_millis(8);

fn eval_formula_seeds_until(
    wb: &mut Workbook,
    seeds: &[deps::CellKey],
    deadline: Option<std::time::Instant>,
    deps_watch: Option<&deps::Deps>,
) -> Result<bool, ()> {
    if wb.calc_manual || seeds.is_empty() {
        return Ok(true);
    }
    // Both the edit broadcaster and the interactive planner use this path.
    // Avoid evaluating a known large anchor once here and then again on the worker.
    if seeds.iter().any(|&(si, r, c)| {
        wb.sheets
            .get(si)
            .and_then(|sh| sh.spill_shapes.get(&CellRef::new(r, c)))
            .is_some_and(large_spill)
    }) {
        return Ok(false);
    }
    let mut formula_seeds: Vec<deps::CellKey> = seeds
        .iter()
        .copied()
        .filter(|&(si, r, c)| {
            wb.sheets
                .get(si)
                .and_then(|s| s.formula_arc_of(r, c))
                .is_some()
        })
        .collect();
    if formula_seeds.is_empty() {
        return Ok(true);
    }
    formula_seeds.sort_unstable();
    formula_seeds.dedup();
    let scope: HashSet<deps::CellKey> = formula_seeds.iter().copied().collect();
    let fast_scope = (!scope.is_empty()).then(|| FastScope::from_std(&scope));
    let mut results = Vec::with_capacity(formula_seeds.len());
    {
        let mut calc = Calc::new(wb);
        calc.scope = Some(&scope);
        calc.fast_scope = fast_scope.as_ref();
        calc.deadline = deadline;
        calc.deps_watch = deps_watch;
        for &(si, r, c) in &formula_seeds {
            if calc.check_abort() {
                return Err(());
            }
            let v = calc.cell_value(si, r, c);
            if calc.aborted {
                return Err(());
            }
            results.push((si, r, c, v));
        }
    }
    Ok(write_dirty_results(wb, results))
}

/// 仅即时计算 `seeds` 中本身带有公式的单元格（供提交编辑时在广播前毫秒级算出当前格结果）。
/// 若遇到需整表物化的动态数组溢出返回 `false`，普通标量公式写回后返回 `true`。
pub fn eval_formula_seeds_immediate(wb: &mut Workbook, seeds: &[deps::CellKey]) -> bool {
    eval_formula_seeds_until(wb, seeds, None, None).unwrap_or(false)
}

/// 带帧预算的即时公式种子求值（供 UI 主线程提交编辑时防止长区间公式阻塞渲染帧）：
/// 超时时不会把残缺中断值写回工作表，而是安全返回 `false` 交给后台线程完成。
pub fn eval_formula_seeds_budgeted(
    wb: &mut Workbook,
    seeds: &[deps::CellKey],
    budget: std::time::Duration,
) -> bool {
    let deadline = std::time::Instant::now() + budget;
    eval_formula_seeds_until(wb, seeds, Some(deadline), None).unwrap_or(false)
}

/// Evaluate formula cells in `seeds` up to an explicit shared `deadline` (optionally recording
/// dynamic runtime watches in `deps_watch`). Intended to pair with
/// `recalc_interactive_plan_with_deadline(..., deadline, true)` so pre-broadcast seed evaluation
/// and follow-up interactive recalculation share a single 8ms UI frame budget.
pub fn eval_formula_seeds_until_deadline(
    wb: &mut Workbook,
    seeds: &[deps::CellKey],
    deadline: std::time::Instant,
    deps_watch: Option<&deps::Deps>,
) -> bool {
    eval_formula_seeds_until(wb, seeds, Some(deadline), deps_watch).unwrap_or(false)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InteractiveRecalc {
    Complete,
    BackgroundDirty,
    BackgroundFull,
}

pub fn recalc_interactive(
    wb: &mut Workbook,
    deps: &deps::Deps,
    seeds: &[deps::CellKey],
    deps_ready: bool,
) -> bool {
    recalc_interactive_plan(wb, deps, seeds, deps_ready) == InteractiveRecalc::Complete
}

/// Determine the smallest safe follow-up job for an interactive edit within an 8ms UI frame budget.
pub fn recalc_interactive_plan(
    wb: &mut Workbook,
    deps: &deps::Deps,
    seeds: &[deps::CellKey],
    deps_ready: bool,
) -> InteractiveRecalc {
    recalc_interactive_plan_with_deadline(
        wb,
        deps,
        seeds,
        deps_ready,
        std::time::Instant::now() + INTERACTIVE_FRAME_BUDGET,
        false,
    )
}

/// Evaluate visible dirty formula cells inside `viewport = (sheet_idx, r1, r2, c1, c2)`
/// (plus their upstream dirty ancestors in topological order) within `deadline` when the full
/// dirty closure exceeds the synchronous interactive cap (`96`). Only pure scalar cells whose
/// upstream dependencies are guaranteed finalized are written back; the caller still returns
/// `BackgroundDirty` so all off-screen cells converge asynchronously.
fn eval_viewport_priority_subset(
    wb: &mut Workbook,
    deps: &deps::Deps,
    seeds: &[deps::CellKey],
    deadline: std::time::Instant,
    viewport: (usize, u32, u32, u32, u32),
) {
    let (v_si, vr1, vr2_raw, vc1, vc2_raw) = viewport;
    if v_si >= wb.sheets.len() || vr1 > vr2_raw || vc1 > vc2_raw || std::time::Instant::now() >= deadline {
        return;
    }
    let vr2 = vr2_raw.min(vr1.saturating_add(256));
    let vc2 = vc2_raw.min(vc1.saturating_add(64));

    let is_safe_scalar_cell = |wb: &Workbook, key: deps::CellKey| -> bool {
        let Some(sh) = wb.sheets.get(key.0) else {
            return false;
        };
        let anchor = CellRef::new(key.1, key.2);
        if sh.spill_shapes.contains_key(&anchor) || sh.arrays.iter().any(|&(a, _)| a == anchor) {
            return false;
        }
        sh.formula_arc_of(key.1, key.2)
            .is_some_and(|src| !sequence_needs_budget(sh, src, key.1, key.2))
    };

    // Case A: closure <= 4096 — extract exact visible dirty cells + all their dirty ancestors.
    if let Some(full_dirty) = deps.edit_closure_limited_for_wb(wb, seeds, 4096) {
        if std::time::Instant::now() >= deadline {
            return;
        }
        let mut visible: Vec<deps::CellKey> = Vec::new();
        for &k in &full_dirty {
            if k.0 == v_si && k.1 >= vr1 && k.1 <= vr2 && k.2 >= vc1 && k.2 <= vc2 {
                visible.push(k);
                if visible.len() >= 256 {
                    break;
                }
            }
        }
        if visible.is_empty() {
            return;
        }
        let mut full_vec: Vec<deps::CellKey> = full_dirty.iter().copied().collect();
        full_vec.sort_unstable();

        let mut subset: HashSet<deps::CellKey> = HashSet::with_capacity(visible.len() * 2);
        let mut queue: std::collections::VecDeque<deps::CellKey> = std::collections::VecDeque::new();
        for k in visible {
            if subset.insert(k) {
                queue.push_back(k);
            }
        }
        const SUBSET_CAP: usize = 512;
        while let Some(cur) = queue.pop_front() {
            if let Some(view) = deps.refs.get(&cur) {
                for &rect in view.as_slice() {
                    let rsi = rect.sheet as usize;
                    if rect.r1 == rect.r2 && rect.c1 == rect.c2 {
                        let up = (rsi, rect.r1, rect.c1);
                        if full_dirty.contains(&up) && subset.insert(up) {
                            if subset.len() > SUBSET_CAP {
                                return;
                            }
                            queue.push_back(up);
                        }
                    } else {
                        let lo = full_vec.partition_point(|&(s, r, _)| (s, r) < (rsi, rect.r1));
                        let mut idx = lo;
                        while idx < full_vec.len() {
                            let up @ (s, r, c) = full_vec[idx];
                            if s != rsi || r > rect.r2 {
                                break;
                            }
                            if c >= rect.c1 && c <= rect.c2 && subset.insert(up) {
                                if subset.len() > SUBSET_CAP {
                                    return;
                                }
                                queue.push_back(up);
                            }
                            idx += 1;
                        }
                    }
                }
            }
        }
        if subset.iter().any(|&k| !is_safe_scalar_cell(wb, k)) {
            return;
        }
        let mut sub_order: Vec<deps::CellKey> = subset.iter().copied().collect();
        sub_order.sort_unstable();
        toposort_dirty_order(&mut sub_order, deps);
        let shared_caches = SharedCalcCaches::default();
        let fast_scope = FastScope::from_std(&subset);
        let mut results = Vec::with_capacity(sub_order.len());
        {
            let mut calc = Calc::new(wb);
            calc.scope = Some(&subset);
            calc.fast_scope = Some(&fast_scope);
            calc.deadline = Some(deadline);
            calc.deps_watch = Some(deps);
            calc.shared = Some(&shared_caches);
            for &(si, r, c) in &sub_order {
                if calc.check_abort() {
                    break;
                }
                let v = calc.cell_value(si, r, c);
                if calc.aborted || matches!(v, FValue::Array(_)) {
                    break;
                }
                results.push((si, r, c, v));
            }
        }
        if !results.is_empty() {
            let _ = write_dirty_results(wb, results);
        }
        return;
    }

    // Case B: huge dirty closure (> 4096, e.g. 50,000 VLOOKUPs on a Data table).
    // Evaluate visible scalar cells whose upstream refs directly hit `seeds` AND contain
    // zero unevaluated intermediate dirty formulas (plus 1-hop visible dependents like `E2=D2*2`).
    if std::time::Instant::now() >= deadline {
        return;
    }
    let seed_set: FxHashSet<deps::CellKey> = seeds.iter().copied().collect();
    let dyn_set: FxHashSet<deps::CellKey> = deps.dynamic_cells().collect();
    let mut visible_formulas: Vec<deps::CellKey> = Vec::new();
    for (cr, view) in wb.sheets[v_si].iter_rect_views((vr1, vc1, vr2, vc2)) {
        if !view.has_formula() {
            continue;
        }
        let k = (v_si, cr.row, cr.col);
        if dyn_set.contains(&k) || !is_safe_scalar_cell(wb, k) {
            continue;
        }
        visible_formulas.push(k);
        if visible_formulas.len() >= 256 {
            break;
        }
    }
    if visible_formulas.is_empty() {
        return;
    }
    let rect_contains_seed = |rect: deps::CompactRect| -> bool {
        seeds.iter().any(|&(s, r, c)| {
            s == rect.sheet as usize && r >= rect.r1 && r <= rect.r2 && c >= rect.c1 && c <= rect.c2
        })
    };

    // Analyze whether a referenced sheet `rsi` is clean (0 dirty formulas) or has a small
    // exact 1-hop dirty formula set (`<= 64`, e.g. editing `Source!B5` dirtying `Source!A5=B5&"-"&C5`),
    // so sheets containing formula key columns still allow instant viewport refresh when clean
    // (e.g. editing `Report!E1` or `Source!D5`) or when only <= 64 upstream key cells are dirty!
    let mut sheet_dirty_cache: FxHashMap<usize, Option<Vec<deps::CellKey>>> = FxHashMap::default();
    let mut analyze_sheet_dirty = |rsi: usize| -> Option<Vec<deps::CellKey>> {
        if let Some(cached) = sheet_dirty_cache.get(&rsi) {
            return cached.clone();
        }
        let Some(sh) = wb.sheets.get(rsi) else {
            sheet_dirty_cache.insert(rsi, None);
            return None;
        };
        if !sh.has_formulas() {
            sheet_dirty_cache.insert(rsi, Some(Vec::new()));
            return Some(Vec::new());
        }
        if dyn_set.iter().any(|&(s, _, _)| s == rsi) {
            sheet_dirty_cache.insert(rsi, None);
            return None;
        }
        let has_seed_on_sheet = seeds.iter().any(|&(s, _, _)| s == rsi);
        let mut direct_dirty: Vec<deps::CellKey> = Vec::new();
        let mut scanned = 0usize;
        for (cr, _) in sh.formula_cells() {
            scanned += 1;
            if scanned > 50_000
                || ((scanned & 511) == 0 && std::time::Instant::now() >= deadline)
            {
                sheet_dirty_cache.insert(rsi, None);
                return None;
            }
            let k = (rsi, cr.row, cr.col);
            let Some(view) = deps.refs.get(&k) else {
                sheet_dirty_cache.insert(rsi, None);
                return None;
            };
            let mut touches_seed = false;
            for &rect in view.as_slice() {
                let target_si = rect.sheet as usize;
                if target_si != rsi {
                    // Only allow cross-sheet refs on `rsi` if target sheet has no formulas and no seeds.
                    let target_clean = wb.sheets.get(target_si).is_some_and(|s| !s.has_formulas())
                        && !seeds.iter().any(|&(ss, _, _)| ss == target_si);
                    if !target_clean {
                        sheet_dirty_cache.insert(rsi, None);
                        return None;
                    }
                } else if has_seed_on_sheet && rect_contains_seed(rect) {
                    touches_seed = true;
                }
            }
            if touches_seed && !seed_set.contains(&k) {
                if !is_safe_scalar_cell(wb, k) || direct_dirty.len() >= 64 {
                    sheet_dirty_cache.insert(rsi, None);
                    return None;
                }
                direct_dirty.push(k);
            }
        }
        if !direct_dirty.is_empty() {
            // Confirm no second-hop formula on `rsi` depends on `direct_dirty`.
            let dd_set: FxHashSet<deps::CellKey> = direct_dirty.iter().copied().collect();
            let mut checked = 0usize;
            for (cr, _) in sh.formula_cells() {
                checked += 1;
                if (checked & 511) == 0 && std::time::Instant::now() >= deadline {
                    sheet_dirty_cache.insert(rsi, None);
                    return None;
                }
                let k = (rsi, cr.row, cr.col);
                if dd_set.contains(&k) {
                    continue;
                }
                if let Some(view) = deps.refs.get(&k) {
                    for &rect in view.as_slice() {
                        if rect.sheet as usize == rsi
                            && direct_dirty.iter().any(|&(_, dr, dc)| {
                                dr >= rect.r1 && dr <= rect.r2 && dc >= rect.c1 && dc <= rect.c2
                            })
                        {
                            sheet_dirty_cache.insert(rsi, None);
                            return None;
                        }
                    }
                }
            }
        }
        sheet_dirty_cache.insert(rsi, Some(direct_dirty.clone()));
        Some(direct_dirty)
    };

    let mut pre_eval_set: FxHashSet<deps::CellKey> = FxHashSet::default();
    let mut layer0: Vec<deps::CellKey> = Vec::new();
    let mut rest: Vec<deps::CellKey> = Vec::new();
    for &k in &visible_formulas {
        if std::time::Instant::now() >= deadline {
            break;
        }
        let Some(view) = deps.refs.get(&k) else {
            continue;
        };
        let mut hits_seed = false;
        let mut all_clean = true;
        let mut needed_pre: Vec<deps::CellKey> = Vec::new();
        for &rect in view.as_slice() {
            if rect_contains_seed(rect) {
                hits_seed = true;
            }
            let rsi = rect.sheet as usize;
            let Some(sh) = wb.sheets.get(rsi) else {
                all_clean = false;
                break;
            };
            if !sh.has_formulas() {
                continue;
            }
            if rect.r1 == rect.r2 && rect.c1 == rect.c2 {
                let target = (rsi, rect.r1, rect.c1);
                if seed_set.contains(&target) || sh.formula_arc_of(rect.r1, rect.c1).is_none() {
                    continue;
                }
                if rsi != v_si
                    && let Some(sd) = analyze_sheet_dirty(rsi)
                {
                    if sd.contains(&target) {
                        hits_seed = true;
                        needed_pre.push(target);
                    }
                    continue;
                }
                all_clean = false;
                break;
            }
            if rsi != v_si
                && let Some(sd) = analyze_sheet_dirty(rsi)
            {
                for &dk in &sd {
                    if dk.1 >= rect.r1 && dk.1 <= rect.r2 && dk.2 >= rect.c1 && dk.2 <= rect.c2 {
                        hits_seed = true;
                        needed_pre.push(dk);
                    }
                }
                continue;
            }
            all_clean = false;
            break;
        }
        if hits_seed && all_clean {
            pre_eval_set.extend(needed_pre);
            layer0.push(k);
        } else {
            rest.push(k);
        }
    }
    if layer0.is_empty() {
        return;
    }
    let layer0_set: FxHashSet<deps::CellKey> = layer0.iter().copied().collect();
    let mut layer1: Vec<deps::CellKey> = Vec::new();
    for &k in &rest {
        if std::time::Instant::now() >= deadline {
            break;
        }
        let Some(view) = deps.refs.get(&k) else {
            continue;
        };
        let mut hits_l0 = false;
        let mut all_ok = true;
        let mut needed_pre: Vec<deps::CellKey> = Vec::new();
        for &rect in view.as_slice() {
            let rsi = rect.sheet as usize;
            if rect.r1 == rect.r2
                && rect.c1 == rect.c2
                && layer0_set.contains(&(rsi, rect.r1, rect.c1))
            {
                hits_l0 = true;
                continue;
            }
            let Some(sh) = wb.sheets.get(rsi) else {
                all_ok = false;
                break;
            };
            if !sh.has_formulas() {
                continue;
            }
            if rect.r1 == rect.r2 && rect.c1 == rect.c2 {
                let target = (rsi, rect.r1, rect.c1);
                if seed_set.contains(&target) || sh.formula_arc_of(rect.r1, rect.c1).is_none() {
                    continue;
                }
            }
            if rsi != v_si
                && let Some(sd) = analyze_sheet_dirty(rsi)
            {
                for &dk in &sd {
                    if dk.1 >= rect.r1 && dk.1 <= rect.r2 && dk.2 >= rect.c1 && dk.2 <= rect.c2 {
                        needed_pre.push(dk);
                    }
                }
                continue;
            }
            all_ok = false;
            break;
        }
        if hits_l0 && all_ok {
            pre_eval_set.extend(needed_pre);
            layer1.push(k);
        }
    }

    let mut eval_order: Vec<deps::CellKey> = pre_eval_set.into_iter().collect();
    eval_order.sort_unstable();
    eval_order.extend(layer0);
    eval_order.extend(layer1);
    let scope_set: HashSet<deps::CellKey> = eval_order.iter().copied().collect();
    let fast_scope = FastScope::from_std(&scope_set);
    let shared_caches = SharedCalcCaches::default();
    let mut results = Vec::with_capacity(eval_order.len());
    {
        let mut calc = Calc::new(wb);
        calc.scope = Some(&scope_set);
        calc.fast_scope = Some(&fast_scope);
        calc.deadline = Some(deadline);
        calc.deps_watch = Some(deps);
        calc.shared = Some(&shared_caches);
        for &(si, r, c) in &eval_order {
            if calc.check_abort() {
                break;
            }
            let v = calc.cell_value(si, r, c);
            if calc.aborted || matches!(v, FValue::Array(_)) {
                break;
            }
            results.push((si, r, c, v));
        }
    }
    if !results.is_empty() {
        let _ = write_dirty_results(wb, results);
    }
}

/// Determine the smallest safe follow-up job for an interactive edit within a caller-supplied
/// `deadline`. Set `seeds_already_evaluated = true` only when the caller has already run
/// `eval_formula_seeds_until_deadline(wb, seeds, deadline, deps_ready.then_some(deps))` and it
/// returned `true`, avoiding redundant seed evaluation and bounding total UI-thread work to one budget.
pub fn recalc_interactive_plan_with_deadline(
    wb: &mut Workbook,
    deps: &deps::Deps,
    seeds: &[deps::CellKey],
    deps_ready: bool,
    deadline: std::time::Instant,
    seeds_already_evaluated: bool,
) -> InteractiveRecalc {
    recalc_interactive_plan_inner(
        wb,
        deps,
        seeds,
        deps_ready,
        deadline,
        seeds_already_evaluated,
        None,
    )
}

/// Interactive recalculation planner with optional visible `viewport = Some((sheet_idx, r1, r2, c1, c2))`:
/// when the dirty closure exceeds the synchronous cap (`96`) and `allow_background` (`deps_ready`) is true,
/// prioritizes evaluating visible dirty cells (and their upstream prerequisites) within `deadline`
/// before returning `InteractiveRecalc::BackgroundDirty` for off-screen cells.
pub fn recalc_interactive_plan_with_viewport(
    wb: &mut Workbook,
    deps: &deps::Deps,
    seeds: &[deps::CellKey],
    allow_background: bool,
    deadline: Option<std::time::Instant>,
    viewport: Option<(usize, u32, u32, u32, u32)>,
) -> InteractiveRecalc {
    recalc_interactive_plan_inner(
        wb,
        deps,
        seeds,
        allow_background,
        deadline.unwrap_or_else(|| std::time::Instant::now() + INTERACTIVE_FRAME_BUDGET),
        false,
        viewport,
    )
}

pub fn recalc_interactive_plan_with_deadline_and_viewport(
    wb: &mut Workbook,
    deps: &deps::Deps,
    seeds: &[deps::CellKey],
    deps_ready: bool,
    deadline: std::time::Instant,
    seeds_already_evaluated: bool,
    viewport: Option<(usize, u32, u32, u32, u32)>,
) -> InteractiveRecalc {
    recalc_interactive_plan_inner(
        wb,
        deps,
        seeds,
        deps_ready,
        deadline,
        seeds_already_evaluated,
        viewport,
    )
}

fn recalc_interactive_plan_inner(
    wb: &mut Workbook,
    deps: &deps::Deps,
    seeds: &[deps::CellKey],
    deps_ready: bool,
    deadline: std::time::Instant,
    seeds_already_evaluated: bool,
    viewport: Option<(usize, u32, u32, u32, u32)>,
) -> InteractiveRecalc {
    use InteractiveRecalc::*;
    if wb.calc_manual {
        normalize_displayed_seeds(wb, seeds);
        mark_pending(wb, deps, seeds);
        return Complete;
    }
    if seeds.is_empty() {
        return Complete;
    }
    let total_cells: usize = wb.sheets.iter().map(|s| s.len()).sum();
    // Blank spill tails consume calculation time without increasing Sheet::len().
    if deps_ready
        && total_cells <= 1_200
        && !wb.sheets.iter().any(|sh| sh.spill_shapes.values().any(large_spill))
        && recalc_dirty_impl(wb, deps, seeds, None, true).is_some()
    {
        return Complete;
    }
    if wb.precision_as_displayed || has_registered_data_tables(wb) {
        return BackgroundFull;
    }
    let spill_seeds = spill_edit_seeds(wb, deps, seeds, deps_ready);
    for &(si, r, c) in seeds {
        if let Some(sheet) = wb.sheets.get_mut(si)
            && !sheet.spilled.is_empty()
        {
            sheet.spilled.remove(&CellRef::new(r, c));
        }
    }
    let can_bg_dirty =
        deps_ready && !deps.requires_full_recalc() && spill_seeds.is_some() && !wb.calc_iterate;
    if can_bg_dirty && matches!(spill_seeds, Some(std::borrow::Cow::Owned(_))) { return BackgroundDirty; }
    if seeds_already_evaluated {
        if std::time::Instant::now() >= deadline {
            return if can_bg_dirty { BackgroundDirty } else { BackgroundFull };
        }
    } else {
        match eval_formula_seeds_until(
            wb,
            seeds,
            Some(deadline),
            deps_ready.then_some(deps),
        ) {
            Ok(true) => {}
            Ok(false) => {
                let any_cse_or_large_spill = seeds.iter().any(|&(si, r, c)| {
                    let anchor = CellRef::new(r, c);
                    wb.sheets.get(si).is_some_and(|sh| {
                        sh.arrays.iter().any(|&(a, _)| a == anchor)
                            || sh.spill_shapes.get(&anchor).is_some_and(large_spill)
                    })
                });
                return if can_bg_dirty && !any_cse_or_large_spill {
                    BackgroundDirty
                } else {
                    BackgroundFull
                };
            }
            Err(()) => return if can_bg_dirty { BackgroundDirty } else { BackgroundFull },
        }
    }
    if !can_bg_dirty {
        return BackgroundFull;
    }
    let Some(dirty) = deps.edit_closure_limited_for_wb(wb, seeds, 96) else {
        if let Some(vp) = viewport {
            eval_viewport_priority_subset(wb, deps, seeds, deadline, vp);
        }
        return BackgroundDirty;
    };
    // Large materialized arrays can take longer than a frame to compare.
    let mut has_tail = false;
    for &(s, r, c) in &dirty {
        if let Some(shape) = wb
            .sheets
            .get(s)
            .and_then(|sh| sh.spill_shapes.get(&CellRef::new(r, c)))
        {
            if large_spill(shape) {
                return BackgroundDirty;
            }
            has_tail |= shape.0 > 1 || shape.1 > 1;
        }
    }
    if dirty.is_empty() {
        return Complete;
    }
    // Single leaf formula with zero downstream dependents: scalar result was already evaluated and
    // written back above (either in `eval_formula_seeds_until` or by the caller), so skip a 2nd pass
    // unless it is a dynamic-reference cell (`OFFSET`/`INDIRECT`) that must record `deps_watch`.
    if seeds.len() == 1 && dirty.len() == 1 && !has_tail {
        let seed = seeds[0];
        if dirty.contains(&seed) && !deps.dynamic_cells().any(|k| k == seed) {
            let anchor = CellRef::new(seed.1, seed.2);
            let is_plain_scalar_seed = wb.sheets.get(seed.0).is_some_and(|sh| {
                sh.formula_arc_of(seed.1, seed.2).is_some()
                    && !sh.arrays.iter().any(|&(a, _)| a == anchor)
                    && !sh.spill_shapes.contains_key(&anchor)
            });
            if is_plain_scalar_seed {
                wb.mark_recalc_synced();
                return Complete;
            }
        }
    }
    let mut order: Vec<deps::CellKey> = dirty.iter().copied().collect();
    order.sort_unstable();
    toposort_dirty_order(&mut order, deps);
    let fast_scope = (!dirty.is_empty()).then(|| FastScope::from_std(&dirty));
    let shared_caches = SharedCalcCaches::default();
    let mut results = Vec::with_capacity(order.len());
    let mut timed_out = false;
    {
        let mut calc = Calc::new(wb);
        calc.scope = Some(&dirty);
        calc.fast_scope = fast_scope.as_ref();
        calc.deadline = Some(deadline);
        calc.deps_watch = Some(deps);
        calc.shared = Some(&shared_caches);
        for &(si, r, c) in &order {
            if calc.check_abort() {
                timed_out = true;
                break;
            }
            let v = calc.cell_value(si, r, c);
            if calc.aborted {
                timed_out = true;
                break;
            }
            results.push((si, r, c, v));
        }
    }
    if timed_out && has_tail {
        return BackgroundDirty;
    }
    if write_dirty_results(wb, results.clone()) {
        if !timed_out {
            shared_caches.commit_vertical_lookups(wb, None);
            return Complete;
        }
        return BackgroundDirty;
    }
    if timed_out || std::time::Instant::now() >= deadline {
        return BackgroundDirty;
    }
    // Check if any new array in `results` exceeds the interactive spill limit or legacy CSE
    let array_sets: Vec<Option<FxHashSet<CellRef>>> = wb
        .sheets
        .iter()
        .map(|sh| (sh.arrays.len() > 8).then(|| sh.arrays.iter().map(|&(a, _)| a).collect()))
        .collect();
    let mut prospective = Vec::new();
    for (si, r, c, v) in &results {
        let anchor = CellRef::new(*r, *c);
        let is_cse = match &array_sets[*si] {
            Some(set) => set.contains(&anchor),
            None => wb.sheets[*si].arrays.iter().any(|&(a, _)| a == anchor),
        };
        if is_cse {
            return BackgroundFull;
        }
        if let Some(&(oh, ow)) = wb.sheets[*si].spill_shapes.get(&anchor) {
            for dy in 0..oh {
                for dx in 0..ow {
                    prospective.push((*si, *r + dy, *c + dx));
                }
            }
        }
        if let FValue::Array(a) = v {
            if large_spill(&(a.rows as u32, a.cols as u32)) {
                return BackgroundDirty;
            }
            for dy in 0..a.rows as u32 {
                for dx in 0..a.cols as u32 {
                    prospective.push((*si, *r + dy, *c + dx));
                }
            }
        }
    }
    if deps.edit_closure_limited_for_wb(wb, &prospective, 96).is_none()
        || std::time::Instant::now() >= deadline
    {
        return BackgroundDirty;
    }
    let Ok(changed_tails) = apply_dirty_results_local(wb, deps, results) else {
        return BackgroundFull;
    };
    if !changed_tails.is_empty() {
        let next_dirty = deps.closure_excluding_watches(&changed_tails, &dirty);
        if !next_dirty.is_empty() {
            if next_dirty.len() > 96 || std::time::Instant::now() >= deadline {
                return BackgroundFull;
            }
            shared_caches.invalidate_cells(&order);
            shared_caches.invalidate_cells(&changed_tails);
            let mut next_order: Vec<deps::CellKey> = next_dirty.iter().copied().collect();
            next_order.sort_unstable();
            toposort_dirty_order(&mut next_order, deps);
            let next_fast_scope = (!next_dirty.is_empty()).then(|| FastScope::from_std(&next_dirty));
            let mut follow_results = Vec::with_capacity(next_order.len());
            {
                let mut calc = Calc::new(wb);
                calc.scope = Some(&next_dirty);
                calc.fast_scope = next_fast_scope.as_ref();
                calc.deadline = Some(deadline);
                calc.deps_watch = Some(deps);
                calc.shared = Some(&shared_caches);
                for &(si, r, c) in &next_order {
                    if calc.check_abort() {
                        return BackgroundFull;
                    }
                    let v = calc.cell_value(si, r, c);
                    if calc.aborted {
                        return BackgroundFull;
                    }
                    follow_results.push((si, r, c, v));
                }
            }
            let Ok(more_changed) = apply_dirty_results_local(wb, deps, follow_results) else {
                return BackgroundFull;
            };
            if !more_changed.is_empty() {
                return BackgroundFull;
            }
        }
    }
    shared_caches.commit_vertical_lookups(wb, None);
    wb.mark_recalc_synced();
    Complete
}

fn clear_spills(wb: &mut Workbook, selected: Option<&[bool]>) {
    for (_,sheet) in wb.sheets.iter_mut().enumerate().filter(|(i,_)| selected.is_none_or(|s| s[*i])) {
        // `Sheet::set` 会把被用户覆盖的格子从 spilled 里摘掉，
        // 所以这里剩下的键一定还是上次溢出写的值，可以安全清掉。
        sheet.spill_shapes.clear();
        let old: Vec<CellRef> = sheet.spilled.drain().collect();
        for key in old {
            // set(empty) 同时记录 cleared，保存时才能删除缩小后的旧尾部。
            sheet.set(key.row, key.col, Cell::default());
        }
    }
}

fn spill_values(wb: &Workbook, selected: Option<&[bool]>) -> HashMap<deps::CellKey, crate::Value> {
    wb.sheets.iter().enumerate().filter(|(i,_)| selected.is_none_or(|s| s[*i])).flat_map(|(si, sheet)| {
        sheet.spilled.iter().map(move |key| ((si, key.row, key.col), sheet.value(key.row, key.col)))
    }).collect()
}

fn normalize_displayed_seeds(wb: &mut Workbook, seeds: &[deps::CellKey]) {
    if !wb.precision_as_displayed { return; }
    for &(si, r, c) in seeds {
        let Some(sh) = wb.sheets.get_mut(si) else { continue };
        let Some(cell) = sh.get_view(r, c) else { continue };
        if cell.has_formula() { continue; }
        if let Some(n) = cell.as_f64() {
            let rounded = crate::style::displayed_precision(n, &wb.styles.get(sh.style_of(r,c)).format);
            if n != rounded { sh.set(r, c, Cell { value: crate::Value::Number(rounded), formula: None }); }
        }
    }
}

/// Normalize stored inputs once before evaluation so scalar and bulk range reads agree.
pub fn normalize_displayed_inputs(wb: &mut Workbook) {
    if !wb.precision_as_displayed { return; }
    for sh in &mut wb.sheets {
        let updates: Vec<_> = sh.iter_views().filter_map(|(key, cell)| {
            if cell.has_formula() { return None; }
            let n = cell.as_f64()?;
            let style = wb.styles.get(sh.style_of(key.row, key.col));
            let rounded = crate::style::displayed_precision(n, &style.format);
            (n != rounded).then_some((key, rounded))
        }).collect();
        for (key, rounded) in updates {
            sh.set(key.row, key.col, Cell { value: crate::Value::Number(rounded), formula: None });
        }
    }
}

/// 全量计算后物化数组，再计算读取溢出格的公式，直到溢出内容稳定。
/// 非收敛的溢出循环显式记为循环引用，避免把尚未稳定的数字当成结果。
pub fn recalc_all(wb: &mut Workbook) {
    if wb.calc_manual {
        normalize_displayed_inputs(wb);
        wb.calc_pending_sheets = wb.sheets.iter().enumerate()
            .filter(|(_, s)| s.has_formulas())
            .map(|(i, _)| i)
            .collect();
        wb.calc_pending = !wb.calc_pending_sheets.is_empty();
        return;
    }
    recalc_all_force(wb);
}

/// 强制执行全量计算（F9 / 计算全部 / 切回自动模式）。
pub fn recalc_all_force(wb: &mut Workbook) {
    let _ = recalc_all_force_impl(wb, None, None);
}

/// 全量计算的实现：可在公式循环里检查取消标志并把进度写进两个原子计数。
/// 返回 `false` 表示被取消，并标 `calc_pending`。调用方应丢弃取消的工作快照：
/// 多遍计算可能已经物化了前一遍的溢出区或迭代值。
pub fn recalc_all_force_impl(
    wb: &mut Workbook,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    progress: Option<(&std::sync::atomic::AtomicUsize, &std::sync::atomic::AtomicUsize)>,
) -> bool {
    recalc_selected(wb,None,cancel,progress)
}

fn recalc_selected(
    wb: &mut Workbook, selected: Option<&[bool]>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    progress: Option<(&std::sync::atomic::AtomicUsize, &std::sync::atomic::AtomicUsize)>,
) -> bool {
    use std::sync::atomic::Ordering;
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        wb.calc_pending = true;
        if let Some((done, total)) = progress {
            done.store(0, Ordering::Relaxed);
            total.store(wb.sheets.iter().map(|s| s.formula_cells().count()).sum(), Ordering::Relaxed);
        }
        return false;
    }
    normalize_displayed_inputs(wb);
    if profile_enabled() { prof_reset(); }
    let prev_now = functions::ensure_now_snapshot_in(wb.date_system);
    let eval_ctx = functions::EvalCtx::from_workbook(wb);
    // 重算不是用户编辑：记下 edited，写回后再恢复。否则未改过的表
    // （尤其是动态数组表）会被当成 dirty，保存时整表重写，_xlfn 前缀
    // 和溢出缓存都会丢，Excel 打不开/结果不对。
    let edited_before: Vec<bool> = wb.sheets.iter().map(|s| s.edited).collect();
    let mark_cancelled = |wb: &mut Workbook| {
        wb.calc_pending = true;
        for (sheet, was) in wb.sheets.iter_mut().zip(&edited_before) { sheet.edited = *was; }
        functions::set_now_snapshot(prev_now);
        false
    };
    wb.calc_pending = false;
    wb.calc_pending_sheets.clear();
    let phase = std::env::var("SC_PHASE").is_ok();
    let t_all = std::time::Instant::now();
    let mut t_phase = std::time::Instant::now();
    macro_rules! mark {
        ($name:expr) => {
            if phase {
                eprintln!("  [phase] {:<12} {:.2}s", $name, t_phase.elapsed().as_secs_f64());
                t_phase = std::time::Instant::now();
            }
        };
    }
    // 文件里带 t="array" ref 的公式，覆盖区域里存的是上次的结果值；
    // 先把这些格子登记成溢出区，否则重算时会被自己上次的结果挡住（#SPILL!）
    for (_, sheet) in wb.sheets.iter_mut().enumerate().filter(|(i, _)| selected.is_none_or(|s| s[*i])) {
        let mut mark_spilled = Vec::new();
        for &(anchor, (r1, c1, r2, c2)) in &sheet.arrays {
            for (k, view) in sheet.iter_rect_views((r1, c1, r2, c2)) {
                if k != anchor && !view.has_formula() {
                    mark_spilled.push(k);
                }
            }
        }
        sheet.spilled.extend(mark_spilled);
    }
    // 先清掉上一轮的溢出单元格
    clear_spills(wb,selected);

    mark!("清溢出");
    // Recalculation changes values and spill tails, not formula text. Preserve row-major
    // order for intersecting spills while skipping pages that cannot contain formulas.
    let mut has_table_formulas = false;
    let mut formulas: Vec<_> = Vec::new();
    for (si, sh) in wb
        .sheets
        .iter()
        .enumerate()
        .filter(|(i, _)| selected.is_none_or(|s| s[*i]))
    {
        for (k, cell) in sh.formula_cells() {
            if !has_table_formulas && cell.formula.as_deref().is_some_and(is_table_formula) {
                has_table_formulas = true;
            }
            formulas.push((si, k.row, k.col));
        }
    }
    formulas.sort_unstable();
    let scope: Option<HashSet<_>> = selected.map(|_| formulas.iter().copied().collect());
    let formula_count = formulas.len();
    // 无环的溢出依赖链每遍至少推进一个公式；再多一遍确认稳定。
    // 迭代计算：环上按上一轮值反复推进，最多 calc_max_iterations 遍（Excel 默认 100）
    let passes = if wb.calc_iterate {
        (wb.calc_max_iterations.max(2)) as usize
    } else {
        formula_count.saturating_add(1).max(2)
    };
    let force_two = std::env::var("SC_TWOPASS").is_ok();
    let mut volatile_values: FxHashMap<VolatileKey, FValue> = FxHashMap::default();
    let mut previous_arrays: HashMap<deps::CellKey, FValue> = HashMap::new();
    let mut cached_graph: Option<deps::Deps> = None;
    let mut pass_done = 0usize;
    // 迭代模式：记录环上格子每遍的数值，用来判收敛
    let mut prev_nums: HashMap<deps::CellKey, f64> = HashMap::new();
    let shared_caches = SharedCalcCaches::default();
    for _pass in 0..passes {
        if _pass > 0 {
            shared_caches.clear_all();
        }
        pass_done += 1;
        let before_spills = spill_values(wb,selected);
        mark!("收集公式");
        if let Some((done, total)) = progress {
            total.store(formulas.len(), Ordering::Relaxed);
            done.store(0, Ordering::Relaxed);
        }
        let parallel = if !wb.precision_as_displayed && !wb.calc_iterate && !profile_enabled() {
            let done = progress.map(|p| p.0);
            let independent = scalar_batch::evaluate_in(
                wb,
                &formulas,
                scope.as_ref(),
                Some(&shared_caches),
                eval_ctx,
                cancel,
                done,
            );
            dependency_batch::evaluate(
                wb,
                &formulas,
                independent,
                scope.as_ref(),
                &shared_caches,
                eval_ctx,
                cancel,
                done,
            )
        } else { None };
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return mark_cancelled(wb);
        }
        let (mut results, pending) = match parallel {
            Some(batch) => {
                #[cfg(test)]
                record_test_parallel_arrays(&batch.values, &batch.pending);
                (batch.values, Some(batch.pending))
            }
            None => (Vec::with_capacity(formulas.len()), None),
        };
        let remaining = pending.as_ref().map_or(formulas.len(), Vec::len);
        if remaining > 0 {
            let mut pending_updates: Vec<(usize, FValue)> = if pending.is_some() {
                Vec::with_capacity(remaining)
            } else {
                Vec::new()
            };
            let mut seq_results: Vec<(usize, u32, u32, FValue)> = if pending.is_none() {
                Vec::with_capacity(formulas.len())
            } else {
                Vec::new()
            };
            {
                let mut calc = Calc::new(wb);
                calc.scope = scope.as_ref();
                calc.cancel = cancel;
                calc.shared = Some(&shared_caches);
                if let Some(ref pend_vec) = pending {
                    // Sequential formulas may refer to any parallel batch result, even across sheets.
                    // Borrow the sorted parallel batch slice directly via O(log N) lookup instead of
                    // cloning up to 1M scalar values into `Calc::memo` FxHashMap!
                    calc.batch_results = Some(BatchResults {
                        values: &results,
                        pending: pend_vec,
                    });
                }
                calc.volatile_values = std::mem::take(&mut volatile_values);
                let profile = profile_enabled();
                let mut slow: Vec<(f64, usize, u32, u32, String)> = Vec::new();
                for i in 0..remaining {
                    let slot = pending.as_ref().map_or(i, |indices| indices[i]);
                    let (si, r, c) = formulas[slot];
                    if let Some(flag) = cancel {
                        // 每 256 个公式查一次，取消时立刻放弃本轮（尚未写回）
                        if i % 256 == 0 && flag.load(Ordering::Relaxed) {
                            drop(calc);
                            return mark_cancelled(wb);
                        }
                    }
                    if let Some((done, _)) = progress {
                        done.store(formulas.len() - remaining + i, Ordering::Relaxed);
                    }
                    let t0 = profile.then(std::time::Instant::now);
                    let v = calc.cell_value(si, r, c);
                    if calc.aborted {
                        drop(calc);
                        return mark_cancelled(wb);
                    }
                    if let Some(start) = t0 {
                        slow.push((
                            start.elapsed().as_secs_f64(),
                            si,
                            r,
                            c,
                            wb.sheets[si]
                                .get(r, c)
                                .and_then(|x| x.formula.as_deref().map(|f| f.to_string()))
                                .unwrap_or_default(),
                        ));
                    }
                    if pending.is_some() {
                        #[cfg(test)]
                        record_test_pending_serial_eval(&v);
                        pending_updates.push((slot, v));
                    } else {
                        seq_results.push((si, r, c, v));
                    }
                }
                if profile {
                    for (n, c, t) in prof_dump().into_iter().take(15) {
                        eprintln!("  [fn] {n:<12} {c:>8} 次  {t:>8.2}s");
                    }
                    slow.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
                    let total: f64 = slow.iter().map(|x| x.0).sum();
                    eprintln!(
                        "[profile] 公式数 {} 总耗时 {:.2}s  聚合缓存命中 {} 未命中 {}",
                        slow.len(),
                        total,
                        calc.agg_hits,
                        calc.agg_miss
                    );
                    for (d, si, r, c, f) in slow.iter().take(12) {
                        eprintln!(
                            "  {:>7.3}s  {}!R{}C{}  {}",
                            d,
                            si,
                            r + 1,
                            c + 1,
                            f.chars().take(90).collect::<String>().as_str()
                        );
                    }
                }
                volatile_values = std::mem::take(&mut calc.volatile_values);
            }
            if pending.is_some() {
                for (slot, v) in pending_updates {
                    results[slot].3 = v;
                }
            } else {
                results = seq_results;
            }
        }

        mark!("求值");
        let arrays: HashMap<deps::CellKey, FValue> = results.iter()
            .filter(|(_, _, _, v)| matches!(v, FValue::Array(_)))
            .map(|(si, r, c, v)| ((*si, *r, *c), v.clone())).collect();
        let final_results = (_pass + 1 == passes).then(|| results.clone());
        // A cancellation can arrive while worker results are collected into source order.
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return mark_cancelled(wb);
        }
        clear_spills(wb,selected);
        write_back(wb, results);
        mark!("写回");
        if std::env::var("SC_CHECKSUM").is_ok() {
            let mut sum = 0.0f64;
            let mut cnt = 0usize;
            for sh in wb.sheets.iter() {
                for (_, cell) in sh.iter() {
                    if let crate::model::Value::Number(n) = cell.value {
                        sum += n;
                        cnt += 1;
                    }
                }
            }
            eprintln!("[checksum] pass {} 数值格 {} 合计 {:.6}", _pass + 1, cnt, sum);
        }
        let after_spills = spill_values(wb,selected);
        // 普通模式：溢出块稳定即停。迭代模式不能在这里停——环上格子没有溢出，
        // 一停就只跑一遍，永远到不了不动点。
        if !wb.calc_iterate && before_spills == after_spills && (!force_two || _pass > 0) {
            shared_caches.commit_vertical_lookups(wb, selected);
            break;
        }
        // Pass-0 溢出单遍局部收敛优化：若工作簿存在动态数组溢出但没有任何公式（或仅有极少数纯标量公式）
        // 引用了新物化的溢出尾格，直接跳过全簿 Pass 1 重算，避免 10 万条无关公式翻倍执行！
        if !wb.calc_iterate && !force_two && _pass == 0 && final_results.is_none() {
            let mut changed_after_wb: Vec<deps::CellKey> = before_spills
                .keys()
                .chain(after_spills.keys())
                .filter(|k| before_spills.get(*k) != after_spills.get(*k))
                .copied()
                .collect();
            for &akey in arrays.keys() {
                if wb.sheets[akey.0]
                    .spill_shapes
                    .get(&CellRef::new(akey.1, akey.2))
                    == Some(&(0, 0))
                {
                    changed_after_wb.push(akey);
                }
            }
            changed_after_wb.sort_unstable();
            changed_after_wb.dedup();
            if cached_graph.is_none()
                && !deps::any_formula_depends_on_sorted(wb, selected, &formulas, &changed_after_wb)
            {
                shared_caches.commit_vertical_lookups(wb, selected);
                break;
            }
            let graph = cached_graph.get_or_insert_with(|| deps::Deps::build_filtered(wb, selected));
            let mut local_seeds = changed_after_wb.clone();
            local_seeds.extend(graph.dynamic_cells());
            let mut affected = graph.closure(&local_seeds);
            affected.extend(graph.dynamic_cells());
            if let Some(ref sc) = scope {
                affected.retain(|k| sc.contains(k));
            }
            if affected.is_empty() {
                shared_caches.commit_vertical_lookups(wb, selected);
                break;
            }
            if affected.len() * 2 < formulas.len() {
                shared_caches.invalidate_cells(&changed_after_wb);
                let mut local_converged = false;
                for local_hop in 0..8usize {
                    let mut sub_order: Vec<deps::CellKey> = affected.iter().copied().collect();
                    sub_order.sort_unstable();
                    let sub_parallel = if profile_enabled() {
                        None
                    } else {
                        dependency_batch::dirty(
                            wb,
                            &sub_order,
                            &affected,
                            &shared_caches,
                            eval_ctx,
                            cancel,
                        )
                    };
                    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                        return mark_cancelled(wb);
                    }
                    let fast_scope = (!affected.is_empty()).then(|| FastScope::from_std(&affected));
                    let sub_results = if let Some(mut batch) = sub_parallel {
                        #[cfg(test)]
                        record_test_parallel_arrays(&batch.values, &batch.pending);
                        if !batch.pending.is_empty() {
                            let mut pending_updates = Vec::with_capacity(batch.pending.len());
                            {
                                let mut calc = Calc::new(wb);
                                calc.scope = Some(&affected);
                                calc.fast_scope = fast_scope.as_ref();
                                calc.cancel = cancel;
                                calc.shared = Some(&shared_caches);
                                calc.batch_results = Some(BatchResults {
                                    values: &batch.values,
                                    pending: &batch.pending,
                                });
                                calc.volatile_values = std::mem::take(&mut volatile_values);
                                for &slot in &batch.pending {
                                    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                                        drop(calc);
                                        return mark_cancelled(wb);
                                    }
                                    let (si, r, c) = sub_order[slot];
                                    let v = calc.cell_value(si, r, c);
                                    if calc.aborted {
                                        drop(calc);
                                        return mark_cancelled(wb);
                                    }
                                    #[cfg(test)]
                                    record_test_pending_serial_eval(&v);
                                    pending_updates.push((slot, v));
                                }
                                volatile_values = std::mem::take(&mut calc.volatile_values);
                            }
                            for (slot, v) in pending_updates {
                                batch.values[slot].3 = v;
                            }
                        }
                        batch.values
                    } else {
                        toposort_dirty_order(&mut sub_order, graph);
                        let mut calc = Calc::new(wb);
                        calc.scope = Some(&affected);
                        calc.fast_scope = fast_scope.as_ref();
                        calc.cancel = cancel;
                        calc.shared = Some(&shared_caches);
                        calc.volatile_values = std::mem::take(&mut volatile_values);
                        let mut sub_results = Vec::with_capacity(sub_order.len());
                        for &(si, r, c) in &sub_order {
                            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                                drop(calc);
                                return mark_cancelled(wb);
                            }
                            let v = calc.cell_value(si, r, c);
                            if calc.aborted {
                                drop(calc);
                                return mark_cancelled(wb);
                            }
                            sub_results.push((si, r, c, v));
                        }
                        volatile_values = std::mem::take(&mut calc.volatile_values);
                        sub_results
                    };

                    let mut old_shapes: Vec<(deps::CellKey, Option<(u32, u32)>)> = Vec::new();
                    let mut array_footprints: Vec<(usize, u32, u32, u32, u32)> = Vec::new();
                    for (si, r, c, v) in &sub_results {
                        let anchor = CellRef::new(*r, *c);
                        let prev = wb.sheets[*si].spill_shapes.get(&anchor).copied();
                        if prev.is_some() || matches!(v, FValue::Array(_)) {
                            old_shapes.push(((*si, *r, *c), prev));
                        }
                        if let FValue::Array(a) = v
                            && a.rows > 0
                            && a.cols > 0
                            && (a.rows > 1 || a.cols > 1)
                        {
                            array_footprints.push((*si, *r, *c, a.rows as u32, a.cols as u32));
                        }
                    }

                    let Ok(changed_tails) = apply_dirty_results_local(wb, graph, sub_results)
                    else {
                        break;
                    };

                    // Guard 1: if any re-evaluated array was blocked by another anchor's spill tail,
                    // fall back to full Pass 1 for exact global row-major spill priority.
                    let mut spill_conflict = false;
                    for &(si, r, c, rows, cols) in &array_footprints {
                        if wb.sheets[si].spill_shapes.get(&CellRef::new(r, c)) == Some(&(0, 0))
                            && (r as u64 + rows as u64) <= 1_048_576
                            && (c as u64 + cols as u64) <= 16_384
                        {
                            let r2 = r + rows - 1;
                            let c2 = c + cols - 1;
                            let anchor = CellRef::new(r, c);
                            let sh_spilled = &wb.sheets[si].spilled;
                            if !sh_spilled.is_empty() {
                                let area = (rows as usize).saturating_mul(cols as usize);
                                if area <= sh_spilled.len() {
                                    'scan: for rr in r..=r2 {
                                        for cc in c..=c2 {
                                            let key = CellRef::new(rr, cc);
                                            if key != anchor && sh_spilled.contains(&key) {
                                                spill_conflict = true;
                                                break 'scan;
                                            }
                                        }
                                    }
                                } else if sh_spilled.iter().any(|k| {
                                    *k != anchor
                                        && k.row >= r
                                        && k.row <= r2
                                        && k.col >= c
                                        && k.col <= c2
                                }) {
                                    spill_conflict = true;
                                }
                            }
                            if spill_conflict {
                                break;
                            }
                        }
                    }
                    if spill_conflict {
                        break;
                    }

                    // Guard 2: refresh changed spill shapes in `graph`, and bail out to full Pass 1
                    // if a shrinking/vanishing spill might unblock another `(0, 0)` anchor on the sheet.
                    let mut refreshed_anchors: Vec<deps::CellKey> = Vec::new();
                    let mut might_unblock = false;
                    for (akey, prev_shape) in old_shapes {
                        let anchor = CellRef::new(akey.1, akey.2);
                        let now_shape = wb.sheets[akey.0].spill_shapes.get(&anchor).copied();
                        if prev_shape != now_shape {
                            refreshed_anchors.push(akey);
                            if let Some((pr, pc)) = prev_shape
                                && pr > 0
                                && pc > 0
                                && (pr > 1 || pc > 1)
                                && now_shape.is_none_or(|(nr, nc)| nr < pr || nc < pc)
                                && wb.sheets[akey.0]
                                    .spill_shapes
                                    .iter()
                                    .any(|(&other, &sh)| other != anchor && sh == (0, 0))
                            {
                                might_unblock = true;
                            }
                        }
                    }
                    if !refreshed_anchors.is_empty() {
                        graph.refresh_spills(wb, refreshed_anchors);
                    }
                    if might_unblock {
                        break;
                    }

                    if changed_tails.is_empty() {
                        local_converged = true;
                        break;
                    }
                    shared_caches.invalidate_cells(&sub_order);
                    shared_caches.invalidate_cells(&changed_tails);
                    let mut next_seeds = changed_tails;
                    next_seeds.extend(graph.dynamic_cells());
                    let mut next_affected = graph.closure(&next_seeds);
                    next_affected.extend(graph.dynamic_cells());
                    if let Some(ref sc) = scope {
                        next_affected.retain(|k| sc.contains(k));
                    }
                    if next_affected.is_empty() {
                        local_converged = true;
                        break;
                    }
                    if local_hop + 1 == 8 || next_affected.len() * 2 >= formulas.len() {
                        break;
                    }
                    affected = next_affected;
                }
                if local_converged {
                    shared_caches.commit_vertical_lookups(wb, selected);
                    break;
                }
            }
        }
        if let Some(mut final_results) = final_results {
            let mut unstable: HashSet<deps::CellKey> = before_spills.keys().chain(after_spills.keys())
                .filter(|key| before_spills.get(key) != after_spills.get(key)).copied().collect();
            let changing_arrays: HashSet<deps::CellKey> = previous_arrays.keys().chain(arrays.keys())
                .filter(|key| previous_arrays.get(key) != arrays.get(key)).copied().collect();
            unstable.extend(changing_arrays.iter().copied());
            let graph = match cached_graph.as_mut() {
                Some(g) => {
                    g.refresh_spills(wb, changing_arrays.iter().copied());
                    g
                }
                None => cached_graph.insert(deps::Deps::build_filtered(wb, selected)),
            };
            // 无法静态解析的动态引用保守视为受影响，普通独立公式保留结果。
            unstable.extend(graph.dynamic_cells());
            let mut affected = graph.closure(&unstable.iter().copied().collect::<Vec<_>>());
            affected.extend(changing_arrays);
            affected.extend(graph.dynamic_cells());
            clear_spills(wb,selected);
            for (si, r, c, value) in &mut final_results {
                let key = (*si, *r, *c);
                // 迭代计算时环上格子每遍都在变，它们不属于「不稳定」，而是收敛过程本身；
                // 这里只清理溢出/动态引用牵连的格子，否则收敛值会被改回 #REF!
                if affected.contains(&key) && !wb.calc_iterate {
                    *value = FValue::Error(ErrKind::Circular);
                    CYCLE_CELLS.with(|cells| { cells.borrow_mut().insert(key); });
                }
            }
            write_back(wb, final_results);
        }
        previous_arrays = arrays;
        if wb.calc_iterate {
            let mut max_delta = 0.0f64;
            let cycle_now: Vec<deps::CellKey> =
                CYCLE_CELLS.with(|cells| cells.borrow().iter().copied().collect());
            for key in cycle_now {
                let cur = wb.sheets[key.0]
                    .get(key.1, key.2)
                    .map(|c| match c.value {
                        crate::model::Value::Number(n) => n,
                        _ => 0.0,
                    })
                    .unwrap_or(0.0);
                let prev = prev_nums.get(&key).copied().unwrap_or(0.0);
                max_delta = max_delta.max((cur - prev).abs());
                prev_nums.insert(key, cur);
            }
            if _pass > 0 && max_delta < wb.calc_max_change {
                break;
            }
        }
    }
    // 动态模拟运算表 `{=TABLE(row_in, col_in)}` 原生实时求值：修改输入或源公式后自动重算结果表！
    // P2-1: skip unconditional 1.46M-cell post-recalc scan when no `=TABLE(...)` formula exists!
    if has_table_formulas && eval_data_tables_cancellable(wb, selected, cancel).is_none() {
        return mark_cancelled(wb);
    }
    mark!("结束");
    let _ = t_phase;
    if phase {
        eprintln!("[recalc] 总耗时 {:.2}s（{} 遍）", t_all.elapsed().as_secs_f64(), pass_done);
    }
    if let Some((done, total)) = progress {
        let n = total.load(Ordering::Relaxed);
        done.store(n, Ordering::Relaxed);
    }
    for (sheet, was) in wb.sheets.iter_mut().zip(edited_before.iter()) {
        sheet.edited = *was;
    }
    functions::set_now_snapshot(prev_now);
    if selected.is_none() {
        for sheet in &mut wb.sheets {
            sheet.spill_tail_overwritten = false;
            sheet.removed_spill_requires_recalc = false;
        }
        wb.mark_recalc_synced();
    }
    true
}

/// 快速判断公式文本是否为动态模拟运算表 `=TABLE(...)` / `{=TABLE(...)}`。
pub fn is_table_formula(f: &str) -> bool {
    let s = f.trim();
    let s = s.strip_prefix('{').and_then(|x| x.strip_suffix('}')).unwrap_or(s).trim();
    let s = s.strip_prefix('=').unwrap_or(s).trim();
    s.len() >= 7
        && s.as_bytes().get(..6).is_some_and(|b| b.eq_ignore_ascii_case(b"TABLE("))
        && s.ends_with(')')
}

/// 解析 `=TABLE(row_in, col_in)` 的输入单元格引用。
pub fn parse_table_formula(f: &str) -> Option<(Option<(u32, u32)>, Option<(u32, u32)>)> {
    let s = f.trim();
    let s = s.strip_prefix('{').and_then(|x| x.strip_suffix('}')).unwrap_or(s).trim();
    let s = s.strip_prefix('=').unwrap_or(s).trim();
    if s.len() < 7
        || !s.as_bytes().get(..6).is_some_and(|b| b.eq_ignore_ascii_case(b"TABLE("))
        || !s.ends_with(')')
    {
        return None;
    }
    let inner = &s[6..s.len() - 1];
    let (lhs, rhs) = match inner.split_once(',') {
        Some((a, b)) => (a.trim(), b.trim()),
        None => (inner.trim(), ""),
    };
    let parse_ref = |tok: &str| -> Option<Option<(u32, u32)>> {
        if tok.is_empty() {
            return Some(None);
        }
        let clean: String = tok.chars().filter(|&ch| ch != '$').collect();
        let bytes = clean.as_bytes();
        let mut i = 0usize;
        let mut col = 0u32;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            col = col.checked_mul(26)?.checked_add((bytes[i].to_ascii_uppercase() - b'A') as u32 + 1)?;
            i += 1;
        }
        if i == 0 || i >= bytes.len() || col == 0 || col > 16_384 {
            return None;
        }
        let row: u32 = clean[i..].parse().ok()?;
        if row == 0 || row > 1_048_576 {
            return None;
        }
        Some(Some((row - 1, col - 1)))
    };
    let row_in = parse_ref(lhs)?;
    let col_in = parse_ref(rhs)?;
    if row_in.is_none() && col_in.is_none() {
        return None;
    }
    Some((row_in, col_in))
}

fn has_registered_data_tables(wb: &Workbook) -> bool {
    wb.sheets.iter().any(|sh| sh.arrays.iter().any(|(anchor, _)| {
        sh.formula_of(anchor.row, anchor.col).is_some_and(is_table_formula)
    }))
}

/// 扫描并动态重算工作簿内所有 `{=TABLE(row_in, col_in)}` 模拟运算表区域。
/// 返回值发生变化的单元格列表，便于调用方刷新下游依赖。
pub fn eval_data_tables_in_workbook(
    wb: &mut Workbook,
    selected: Option<&[bool]>,
) -> Vec<deps::CellKey> {
    eval_data_tables_cancellable(wb, selected, None).unwrap_or_default()
}

fn eval_data_tables_cancellable(
    wb: &mut Workbook,
    selected: Option<&[bool]>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Option<Vec<deps::CellKey>> {
    let mut all_changed = Vec::new();
    let mut graph = None;
    let mut pass = 0;
    loop {
        let (changed, table_count) = eval_data_table_pass(wb, selected, cancel)?;
        if changed.is_empty() {
            break;
        }
        let g = graph.get_or_insert_with(|| deps::Deps::build_filtered(wb, selected));
        let downstream = g.closure(&changed);
        if !downstream.is_empty() {
            let mut down_order: Vec<deps::CellKey> = downstream.iter().copied().collect();
            down_order.sort_unstable();
            let mut calc = Calc::new(wb);
            calc.scope = Some(&downstream);
            let mut down_res = Vec::with_capacity(down_order.len());
            for &(si, r, c) in &down_order {
                let v = calc.cell_value(si, r, c);
                down_res.push((si, r, c, v));
            }
            drop(calc);
            write_back(wb, down_res);
        }
        all_changed.extend(changed);
        pass += 1;
        // The master or scenario headers can depend on other TABLE results.
        // An acyclic chain settles within one pass per table in any storage order.
        if pass >= table_count { break; }
    }
    all_changed.sort_unstable();
    all_changed.dedup();
    Some(all_changed)
}

fn eval_data_table_pass(
    wb: &mut Workbook,
    selected: Option<&[bool]>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Option<(Vec<deps::CellKey>, usize)> {
    let mut table_count = 0;
    let cancelled = || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed));
    type TableSpec = (Option<(u32, u32)>, Option<(u32, u32)>);
    let mut changed: Vec<deps::CellKey> = Vec::new();
    let n_sheets = wb.sheets.len();
    for si in 0..n_sheets {
        if let Some(mask) = selected
            && !mask.get(si).copied().unwrap_or(false)
        {
            continue;
        }
        // 1) 优先收集 `sheet.arrays` 中登记的 TABLE 区域，再补扫未登记的相邻 `=TABLE(...)` 单元格。
        let mut blocks: Vec<((u32, u32), TableSpec, Vec<(u32, u32)>)> = Vec::new();
        let mut covered: HashSet<(u32, u32)> = HashSet::new();
        {
            let sh = &wb.sheets[si];
            for &(anchor, (r1, c1, r2, c2)) in &sh.arrays {
                if let Some(f) = sh.formula_of(anchor.row, anchor.col)
                    && let Some(spec) = parse_table_formula(f)
                {
                    let points: Vec<_> = sh.iter_rect_views((r1, c1, r2, c2))
                        .filter(|(_, cell)| cell.formula().is_some_and(is_table_formula))
                        .map(|(p, _)| (p.row, p.col))
                        .collect();
                    covered.extend(points.iter().copied());
                    blocks.push(((r1, c1), spec, points));
                }
            }
            // 扫描散落未在 sheet.arrays 登记的 `=TABLE(...)` 单元格并按签名聚合矩形
            let mut loose: HashMap<TableSpec, Vec<(u32, u32)>> = HashMap::new();
            for (cr, cell) in sh.formula_cells() {
                let (r, c) = (cr.row, cr.col);
                if covered.contains(&(r, c)) {
                    continue;
                }
                if let Some(f) = cell.formula.as_deref()
                    && let Some(spec) = parse_table_formula(f)
                {
                    loose.entry(spec).or_default().push((r, c));
                }
            }
            for (spec, pts) in loose {
                // 按连通分量（4 邻域）分组，防止同表两个独立运算表误合并
                let pt_set: HashSet<(u32, u32)> = pts.iter().copied().collect();
                let mut seen: HashSet<(u32, u32)> = HashSet::new();
                for start in pts {
                    if !seen.insert(start) {
                        continue;
                    }
                    let mut stack = vec![start];
                    let (mut r1, mut c1) = start;
                    let mut points = Vec::new();
                    while let Some((cr, cc)) = stack.pop() {
                        r1 = r1.min(cr);
                        c1 = c1.min(cc);
                        points.push((cr, cc));
                        for (nr, nc) in [
                            (cr.wrapping_sub(1), cc),
                            (cr + 1, cc),
                            (cr, cc.wrapping_sub(1)),
                            (cr, cc + 1),
                        ] {
                            if pt_set.contains(&(nr, nc)) && seen.insert((nr, nc)) {
                                stack.push((nr, nc));
                            }
                        }
                    }
                    blocks.push(((r1, c1), spec, points));
                }
            }
        }
        table_count += blocks.len();
        for ((r1, c1), (row_in, col_in), mut points) in blocks {
            if r1 == 0 || c1 == 0 {
                continue;
            }
            // Set scenario inputs on a snapshot so cancellation or normal evaluation
            // preserves the original formulas and metadata on the input cells.
            let mut scenario = wb.clone();
            let mut computed = Vec::new();
            match (row_in, col_in) {
                (Some((rr, rc)), Some((cr, cc))) => {
                    for (r, c) in points {
                        if cancelled() { return None; }
                        scenario.sheets[si].set(rr, rc, Cell {
                            value: wb.sheets[si].value(r1 - 1, c), formula: None,
                        });
                        scenario.sheets[si].set(cr, cc, Cell {
                            value: wb.sheets[si].value(r, c1 - 1), formula: None,
                        });
                        let mut calc = Calc::new(&scenario);
                        computed.push((r, c, from_fvalue(&calc.cell_value(si, r1 - 1, c1 - 1))));
                    }
                }
                (None, Some(input)) | (Some(input), None) => {
                    // Each row (column) shares an input in a column (row) data table.
                    let column_table = col_in.is_some();
                    let axis = |&(r, c): &(u32, u32)| if column_table { r } else { c };
                    points.sort_unstable_by_key(axis);
                    for group in points.chunk_by(|a, b| axis(a) == axis(b)) {
                        if cancelled() { return None; }
                        let (row, col) = group[0];
                        let value = if column_table {
                            wb.sheets[si].value(row, c1 - 1)
                        } else {
                            wb.sheets[si].value(r1 - 1, col)
                        };
                        scenario.sheets[si].set(input.0, input.1, Cell { value, formula: None });
                        let mut calc = Calc::new(&scenario);
                        for &(r, c) in group {
                            let (mr, mc) = if column_table { (r1 - 1, c) } else { (r, c1 - 1) };
                            computed.push((r, c, from_fvalue(&calc.cell_value(si, mr, mc))));
                        }
                    }
                }
                (None, None) => continue,
            }
            for (r, c, value) in computed {
                let unchanged = wb.sheets[si]
                    .get_view(r, c)
                    .is_some_and(|cv| value_bit_identical(cv.value().as_ref(), &value));
                if !unchanged {
                    wb.sheets[si].set_formula_cache(r, c, value);
                    changed.push((si, r, c));
                }
            }
        }
    }
    Some((changed, table_count))
}

/// 求单个单元格的值（测试与 UI 用）
pub fn eval_cell(wb: &Workbook, si: usize, r: u32, c: u32) -> FValue {
    let mut calc = Calc::new(wb);
    calc.cell_value(si, r, c)
}

/// Resolve a validation formula after its relative references have been shifted
/// for the target cell. Keep whole-row/column references sparse in the caller.
pub(crate) fn validation_reference(wb: &Workbook, si: usize, at: (u32, u32), formula: &str) -> Option<deps::Rect> {
    let node = compile_at(formula, at.0, at.1).ok()?;
    let mut calc = Calc::new(wb);
    calc.cur = at;
    calc.cur_sheet = si;
    let (sheet, r1, c1, r2, c2) = calc.resolve_node_rect(&node, si).ok()?;
    Some(deps::Rect { sheet, r1, c1, r2, c2 })
}

/// 直接求一段公式文本（测试用）
pub fn eval_formula(wb: &Workbook, si: usize, formula: &str) -> FValue {
    let raw = formula.strip_prefix('=').unwrap_or(formula);
    let expanded = crate::table::expand_structured(wb, si, raw);
    match compile_at(expanded.as_deref().unwrap_or(raw), 0, 0) {
        Ok(node) => {
            let mut calc = Calc::new(wb);
            calc.eval_node(&node, si)
        }
        Err(e) => FValue::Error(e),
    }
}

/// 与 `eval_formula` 相同，但返回区域物化实际读取的格数，供性能回归使用。
pub fn eval_formula_reads(wb: &Workbook, si: usize, formula: &str) -> (FValue, usize) {
    let raw = formula.strip_prefix('=').unwrap_or(formula);
    let expanded = crate::table::expand_structured(wb, si, raw);
    match compile_at(expanded.as_deref().unwrap_or(raw), 0, 0) {
        Ok(node) => {
            let mut calc = Calc::new(wb);
            let v = calc.eval_node(&node, si);
            let reads = calc.range_reads();
            (v, reads)
        }
        Err(e) => (FValue::Error(e), 0),
    }
}

pub fn set_formula(sheet: &mut Sheet, r: u32, c: u32, formula: &str, cached: FValue) {
    let cell = Cell {
        value: from_fvalue(&cached),
        formula: Some(if formula.starts_with('=') {
            formula.into()
        } else {
            format!("={formula}").into()
        }),
    };
    sheet.set(r, c, cell);
}

/// 只强制重算某张工作表：手动模式下“计算工作表”用。
/// 走 `formula_cells()` 稀疏页位图 + 多核 `recalc_selected`，不把其它表的无关易失函数拉进来。
pub fn recalc_sheet(wb: &mut Workbook, sheet: usize) -> usize {
    recalc_sheet_with_progress(wb, sheet, None, None).unwrap_or(0)
}

/// 可取消、带实时进度的单表重算（消除前置 `formula_cells().count()` 重复扫描）。
pub fn recalc_sheet_with_progress(
    wb: &mut Workbook,
    sheet: usize,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    progress: Option<(&std::sync::atomic::AtomicUsize, &std::sync::atomic::AtomicUsize)>,
) -> Option<usize> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    if sheet >= wb.sheets.len() {
        return Some(0);
    }
    let local_done = AtomicUsize::new(0);
    let local_total = AtomicUsize::new(0);
    let eff_progress = Some(progress.unwrap_or((&local_done, &local_total)));
    let mut pending_sheets = std::mem::take(&mut wb.calc_pending_sheets);
    let mut mask = vec![false; wb.sheets.len()];
    mask[sheet] = true;
    let completed = recalc_selected(wb, Some(&mask), cancel, eff_progress);
    if completed {
        pending_sheets.remove(&sheet);
    } else {
        pending_sheets.insert(sheet);
    }
    wb.calc_pending_sheets = pending_sheets;
    wb.calc_pending = !wb.calc_pending_sheets.is_empty();
    completed.then(|| eff_progress.unwrap().1.load(Ordering::Relaxed))
}

#[cfg(test)]
thread_local! {
    static TEST_PARALLEL_ARRAYS_ADOPTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_PENDING_SERIAL_EVALS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_PENDING_SERIAL_ARRAYS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn record_test_parallel_arrays(values: &[(usize, u32, u32, FValue)], pending: &[usize]) {
    let mut adopted = 0usize;
    let mut pend_it = pending.iter().copied().peekable();
    for (slot, (_, _, _, v)) in values.iter().enumerate() {
        if pend_it.next_if_eq(&slot).is_some() {
            continue;
        }
        if matches!(v, FValue::Array(_)) {
            adopted += 1;
        }
    }
    if adopted > 0 {
        TEST_PARALLEL_ARRAYS_ADOPTED.with(|c| c.set(c.get() + adopted));
    }
}

#[cfg(test)]
fn record_test_pending_serial_eval(v: &FValue) {
    TEST_PENDING_SERIAL_EVALS.with(|c| c.set(c.get() + 1));
    if matches!(v, FValue::Array(_)) {
        TEST_PENDING_SERIAL_ARRAYS.with(|c| c.set(c.get() + 1));
    }
}

#[cfg(test)]
pub(super) fn reset_test_sched_array_stats() {
    TEST_PARALLEL_ARRAYS_ADOPTED.with(|c| c.set(0));
    TEST_PENDING_SERIAL_EVALS.with(|c| c.set(0));
    TEST_PENDING_SERIAL_ARRAYS.with(|c| c.set(0));
}

#[cfg(test)]
pub(super) fn test_sched_array_stats() -> (usize, usize, usize) {
    (
        TEST_PARALLEL_ARRAYS_ADOPTED.with(|c| c.get()),
        TEST_PENDING_SERIAL_EVALS.with(|c| c.get()),
        TEST_PENDING_SERIAL_ARRAYS.with(|c| c.get()),
    )
}

#[cfg(test)]
mod calc_mode_tests {
    use super::*;
    use crate::model::{Cell, Sheet, Workbook};

    fn book() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: crate::Value::Number(1.0), formula: None });
        wb.sheets[0].set(0, 1, Cell {
            value: crate::Value::Empty,
            formula: Some("=A1*2".into()),
        });
        wb
    }

    #[test]
    fn manual_mode_keeps_cached_values_until_forced() {
        let mut wb = book();
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(0, 1), crate::Value::Number(2.0));
        wb.calc_manual = true;
        wb.sheets[0].set(0, 0, Cell { value: crate::Value::Number(5.0), formula: None });
        let deps = deps::Deps::build(&wb);
        assert_eq!(recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]), 0);
        assert_eq!(wb.sheets[0].value(0, 1), crate::Value::Number(2.0), "手动模式保留旧值");
        assert!(wb.calc_pending, "必须标记待计算");
        recalc_all(&mut wb);
        assert_eq!(wb.sheets[0].value(0, 1), crate::Value::Number(2.0), "recalc_all 在手动模式也不能偷算");
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(0, 1), crate::Value::Number(10.0));
        assert!(!wb.calc_pending);
    }

    #[test]
    fn calculate_sheet_does_not_touch_unrelated_volatile_formula() {
        let mut wb = book();
        let mut other = Sheet::new("另一表");
        other.set(0, 0, Cell {
            value: crate::Value::Number(999.0),
            formula: Some("=RAND()".into()),
        });
        wb.sheets.push(other);
        let n = recalc_sheet(&mut wb, 0);
        assert!(n >= 1, "至少算到第一张表的公式（依赖格可能一并计算）");
        assert_eq!(wb.sheets[0].value(0, 1), crate::Value::Number(2.0));
        assert_eq!(wb.sheets[1].value(0, 0), crate::Value::Number(999.0), "无关易失函数不能重算");
    }

    #[test]
    fn calc_mode_roundtrips_through_xlsx_calc_pr() {
        let dir = std::env::temp_dir().join(format!("sc_calc_mode_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let manual = dir.join("manual.xlsx");
        let auto = dir.join("auto.xlsx");
        let mut wb = book();
        wb.calc_manual = true;
        wb.calc_pending = true;
        crate::xlsx::save_atomic(&manual, &wb).unwrap();
        let (loaded, diag) = crate::xlsx::load_diag(&manual).unwrap();
        assert!(diag.is_complete(), "{:?}", diag);
        assert!(loaded.calc_manual, "保存后重开仍是手动计算");
        assert!(!loaded.calc_pending, "加载不伪造待计算状态");
        wb.calc_manual = false;
        crate::xlsx::save_atomic(&auto, &wb).unwrap();
        assert!(!crate::patch::read_calc_manual(&auto), "自动模式不写 manual");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod recalc_cancel_tests {
    use super::*;
    use crate::model::{Cell, Workbook};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    fn chain(n: u32) -> Workbook {
        let mut wb = Workbook::new_blank();
        for r in 0..n {
            wb.sheets[0].set(r, 0, Cell { value: crate::Value::Number(r as f64), formula: None });
            wb.sheets[0].set(r, 1, Cell {
                value: crate::Value::Empty,
                formula: Some(format!("=A{}+1", r + 1).into()),
            });
        }
        wb
    }

    #[test]
    fn cancel_stops_before_writeback_and_marks_pending() {
        let mut wb = chain(50_000);
        let cancel = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicUsize::new(0));
        let total = Arc::new(AtomicUsize::new(0));
        let c2 = cancel.clone();
        // 立刻取消：必须在写回之前退出，模型里的 B 列仍是空值
        c2.store(true, Ordering::Relaxed);
        let ok = recalc_all_force_impl(
            &mut wb,
            Some(&cancel),
            Some((&done, &total)),
        );
        assert!(!ok, "取消后仍报告完成");
        assert!(wb.calc_pending, "取消后没有标 calc_pending，界面不会提示需重算");
        assert!(total.load(Ordering::Relaxed) > 0, "没有写入总进度");
        let b1 = wb.sheets[0].get(0, 1).map(|c| c.value.clone());
        assert!(
            matches!(b1, Some(crate::Value::Empty) | None),
            "取消后仍写回了部分结果：{b1:?}"
        );
    }

    #[test]
    fn full_run_after_cancel_computes_everything() {
        let mut wb = chain(2_000);
        let cancel = Arc::new(AtomicBool::new(true));
        let ok = recalc_all_force_impl(&mut wb, Some(&cancel), None);
        assert!(!ok);
        // 恢复：不取消再跑一次，结果必须完全正确
        cancel.store(false, Ordering::Relaxed);
        let done = Arc::new(AtomicUsize::new(0));
        let total = Arc::new(AtomicUsize::new(0));
        let ok = recalc_all_force_impl(&mut wb, Some(&cancel), Some((&done, &total)));
        assert!(ok);
        assert_eq!(done.load(Ordering::Relaxed), total.load(Ordering::Relaxed));
        let last = wb.sheets[0].get(1_999, 1).unwrap().value.clone();
        assert_eq!(last, crate::Value::Number(2_000.0));
        assert!(!wb.calc_pending);
    }
}

#[cfg(test)]
mod calc_sheet_tests {
    use super::*;
    use crate::model::{Cell, Sheet, Workbook};

    fn f(text: &str) -> Cell {
        Cell { value: crate::Value::Empty, formula: Some(text.into()) }
    }

    #[test]
    fn recalc_does_not_mark_sheet_edited() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell {
            value: crate::Value::Empty,
            formula: Some("=1+1".into()),
        });
        wb.sheets[0].edited = false;
        recalc_all(&mut wb);
        assert!(!wb.sheets[0].edited, "重算不是用户编辑，不能标 dirty");
        assert_eq!(wb.sheets[0].value(0, 0), crate::Value::Number(2.0));
    }

    #[test]
    fn recalc_sheet_clears_shrinking_spill_tail_and_updates_dependents() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, f("=SEQUENCE(3,1)"));
        wb.sheets[0].set(0, 1, f("=A3+10"));
        let mut other = Sheet::new("易失表");
        other.set(0, 0, Cell { value: crate::Value::Number(999.0), formula: Some("=RAND()".into()) });
        wb.sheets.push(other);

        assert!(recalc_sheet(&mut wb, 0) > 0);
        assert_eq!(wb.sheets[0].value(0, 0), crate::Value::Number(1.0));
        assert_eq!(wb.sheets[0].value(1, 0), crate::Value::Number(2.0));
        assert_eq!(wb.sheets[0].value(2, 0), crate::Value::Number(3.0));
        assert_eq!(wb.sheets[0].value(0, 1), crate::Value::Number(13.0));
        assert_eq!(wb.sheets[1].value(0, 0), crate::Value::Number(999.0));
        // 同样 3 行再算一次：旧 spill 不能把自己挡住。
        recalc_sheet(&mut wb, 0);
        assert_eq!(wb.sheets[0].value(2, 0), crate::Value::Number(3.0));
        assert_eq!(wb.sheets[0].value(0, 1), crate::Value::Number(13.0));
        assert!(!matches!(wb.sheets[0].value(0, 0), crate::Value::Error(ErrKind::Spill)));

        // 缩到 2 行：旧 A3 必须清掉，B1 依赖 A3 也要跟着变。
        wb.sheets[0].set(0, 0, f("=SEQUENCE(2,1)"));
        recalc_sheet(&mut wb, 0);
        assert_eq!(wb.sheets[0].value(1, 0), crate::Value::Number(2.0));
        assert_eq!(wb.sheets[0].value(2, 0), crate::Value::Empty, "缩小的旧尾格要清空");
        assert!(!wb.sheets[0].spilled.contains(&CellRef::new(2, 0)));
        assert_eq!(wb.sheets[0].value(0, 1), crate::Value::Number(10.0));

        // 再长回 3 行：旧尾格不能挡住新溢出，也不能留 #SPILL!。
        wb.sheets[0].set(0, 0, f("=SEQUENCE(3,1)"));
        recalc_sheet(&mut wb, 0);
        assert_eq!(wb.sheets[0].value(2, 0), crate::Value::Number(3.0));
        assert_eq!(wb.sheets[0].value(0, 1), crate::Value::Number(13.0));
        assert!(!matches!(wb.sheets[0].value(0, 0), crate::Value::Error(ErrKind::Spill)));
        assert_eq!(wb.sheets[1].value(0, 0), crate::Value::Number(999.0), "无关表 RAND 不能被碰");
    }

    #[test]
    fn calculate_one_sheet_keeps_other_pending_and_old_cache() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: crate::Value::Number(1.0), formula: None });
        wb.sheets[0].set(0, 1, f("=A1*2"));
        let mut second = Sheet::new("第二表");
        second.set(0, 0, Cell { value: crate::Value::Number(10.0), formula: None });
        second.set(0, 1, f("=A1*2"));
        wb.sheets.push(second);
        recalc_all_force(&mut wb);

        wb.calc_manual = true;
        wb.sheets[0].set(0, 0, Cell { value: crate::Value::Number(5.0), formula: None });
        wb.sheets[1].set(0, 0, Cell { value: crate::Value::Number(20.0), formula: None });
        let deps = deps::Deps::build(&wb);
        assert_eq!(recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]), 0);
        assert_eq!(recalc_dirty(&mut wb, &deps, &[(1, 0, 0)]), 0);
        assert!(wb.calc_pending_sheets.contains(&0) && wb.calc_pending_sheets.contains(&1));

        recalc_sheet(&mut wb, 0);
        assert_eq!(wb.sheets[0].value(0, 1), crate::Value::Number(10.0));
        assert_eq!(wb.sheets[1].value(0, 1), crate::Value::Number(20.0), "第二表保持旧缓存");
        assert!(wb.calc_pending, "只算一张表不能清掉全簿待计算");
        assert_eq!(wb.calc_pending_sheets.iter().copied().collect::<Vec<_>>(), vec![1]);

        recalc_sheet(&mut wb, 1);
        assert_eq!(wb.sheets[1].value(0, 1), crate::Value::Number(40.0));
        assert!(!wb.calc_pending);
        assert!(wb.calc_pending_sheets.is_empty());
    }

    #[test]
    fn recalc_interactive_plan_with_deadline_shares_budget_and_defers_on_contention() {
        let mut wb = Workbook::new_blank();
        for r in 0..1_300u32 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: crate::Value::Number((r % 10) as f64),
                    formula: None,
                },
            );
            wb.sheets[0].set(
                r,
                1,
                Cell {
                    value: crate::Value::Number(1.0),
                    formula: None,
                },
            );
        }
        // Leaf formula (no dependents) + chained formula (C1 -> D1).
        wb.sheets[0].set(0, 2, f("=SUMIFS(B1:B1300,A1:A1300,3)"));
        wb.sheets[0].set(0, 3, f("=C1*2"));
        wb.sheets[0].set(1, 2, f("=SUMIFS(B1:B1300,A1:A1300,4)"));
        recalc_all_force(&mut wb);
        let deps = deps::Deps::build(&wb);
        assert_eq!(wb.sheets[0].value(0, 2), crate::Value::Number(130.0));
        assert_eq!(wb.sheets[0].value(0, 3), crate::Value::Number(260.0));
        assert_eq!(wb.sheets[0].value(1, 2), crate::Value::Number(130.0));

        // 1. Leaf formula pre-evaluated with shared deadline completes without re-evaluating.
        wb.sheets[0].set(1, 2, f("=SUMIFS(B1:B1300,A1:A1300,4)+5"));
        let mut deps_mut = deps.clone();
        deps_mut.update_cell(&wb, (0, 1, 2));
        let deadline = std::time::Instant::now() + INTERACTIVE_FRAME_BUDGET;
        let seed_ok = eval_formula_seeds_until_deadline(&mut wb, &[(0, 1, 2)], deadline, Some(&deps_mut));
        assert!(seed_ok);
        let plan = recalc_interactive_plan_with_deadline(
            &mut wb,
            &deps_mut,
            &[(0, 1, 2)],
            true,
            deadline,
            true,
        );
        assert_eq!(plan, InteractiveRecalc::Complete);
        assert_eq!(wb.sheets[0].value(1, 2), crate::Value::Number(135.0));

        // 2. Expired shared deadline defers immediately to BackgroundDirty.
        wb.sheets[0].set(0, 1, Cell { value: crate::Value::Number(10.0), formula: None });
        let expired = std::time::Instant::now() - std::time::Duration::from_millis(1);
        let plan_expired = recalc_interactive_plan_with_deadline(
            &mut wb,
            &deps_mut,
            &[(0, 0, 1)],
            true,
            expired,
            true,
        );
        assert_eq!(plan_expired, InteractiveRecalc::BackgroundDirty);

        // 3. Contended `SharedLookup::build_mu` aborts cleanly to BackgroundDirty without blocking
        //    or overwriting cached values with `#VALUE!`.
        wb.sheets[0].set(3, 0, Cell { value: crate::Value::Number(9.0), formula: None });
        let prior_c1 = wb.sheets[0].value(0, 2);
        let shared_lookup = wb.sheets[0].shared_lookup.clone();
        let _bg_guard = shared_lookup.lock_build_mu_for_test();
        let plan_contended = recalc_interactive_plan_with_deadline(
            &mut wb,
            &deps_mut,
            &[(0, 3, 0)],
            true,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
            false,
        );
        assert_eq!(plan_contended, InteractiveRecalc::BackgroundDirty);
        assert_eq!(
            wb.sheets[0].value(0, 2),
            prior_c1,
            "contended interactive abort must not write partial/error value"
        );
        drop(_bg_guard);

        // 4. Defense-in-depth: a leaf dynamic-ref cell (`INDIRECT`) must NOT skip `deps_watch`
        //    recording even when `seeds_already_evaluated = true`.
        wb.sheets[0].set(2, 2, f("=INDIRECT(\"B1\")"));
        let dyn_deadline = std::time::Instant::now() + INTERACTIVE_FRAME_BUDGET;
        assert!(eval_formula_seeds_until_deadline(&mut wb, &[(0, 2, 2)], dyn_deadline, None));
        deps_mut.update_cell(&wb, (0, 2, 2));
        let plan_dyn = recalc_interactive_plan_with_deadline(
            &mut wb,
            &deps_mut,
            &[(0, 2, 2)],
            true,
            dyn_deadline,
            true,
        );
        assert_eq!(plan_dyn, InteractiveRecalc::Complete);
        assert_eq!(wb.sheets[0].value(2, 2), crate::Value::Number(10.0));
        // Editing B1 must now invalidate the watched INDIRECT leaf cell!
        wb.sheets[0].set(0, 1, Cell { value: crate::Value::Number(77.0), formula: None });
        let plan_dyn_follow = recalc_interactive_plan_with_deadline(
            &mut wb,
            &deps_mut,
            &[(0, 0, 1)],
            true,
            std::time::Instant::now() + INTERACTIVE_FRAME_BUDGET,
            false,
        );
        assert_eq!(plan_dyn_follow, InteractiveRecalc::Complete);
        assert_eq!(wb.sheets[0].value(2, 2), crate::Value::Number(77.0));
    }

    #[test]
    fn whole_column_aggregate_incremental_matches_full_recalc_across_edge_cases() {
        let mut wb = Workbook::new_blank();
        let rows = 3_000u32;
        for r in 0..rows {
            let v = match r {
                10 => -0.0,
                500 => 0.1,
                501 => 0.2,
                502 => -0.3,
                1200 => -42.0,
                _ => ((r as u64 * 1_664_525 + 1013904223) % 10_000) as f64,
            };
            wb.sheets[0].set(r, 0, Cell { value: crate::Value::Number(v), formula: None });
            wb.sheets[0].set(r, 1, f(&format!("=A{}*2", r + 1)));
            wb.sheets[0].set(r, 2, f(&format!("=B{}+1", r + 1)));
        }
        // Include a text cell and a blank gap inside column C so ValueSlab/MixedSlab paths are covered.
        wb.sheets[0].set(2500, 2, Cell { value: crate::Value::Text("note".into()), formula: None });
        wb.sheets[0].remove(2501, 2);
        // Place aggregates at row 0 BEFORE edited rows in (si, r, c) order.
        let agg_formulas = [
            "=SUM(C1:C3000)",
            "=SUM($C$1:C3000)",
            "=AVERAGE(C1:C3000)",
            "=COUNT(C1:C3000)",
            "=COUNTA(C1:C3000)",
            "=MIN(C1:C3000)",
            "=MAX(C1:C3000)",
            "=SUM(C1:C1500,C1501:C3000)",
        ];
        for (i, src) in agg_formulas.iter().enumerate() {
            wb.sheets[0].set(0, 5 + i as u32, f(src));
        }
        recalc_all(&mut wb);
        let mut deps = deps::Deps::build(&wb);

        let assert_parity = |wb: &Workbook, label: &str| {
            let mut full = wb.clone();
            recalc_all_force(&mut full);
            for i in 0..agg_formulas.len() {
                let c = 5 + i as u32;
                let got = wb.sheets[0].value(0, c);
                let exp = full.sheets[0].value(0, c);
                match (&got, &exp) {
                    (crate::Value::Number(a), crate::Value::Number(b)) => {
                        assert_eq!(
                            a.to_bits(),
                            b.to_bits(),
                            "{label} formula {}: got {a:?} ({:#x}), expected {b:?} ({:#x})",
                            agg_formulas[i],
                            a.to_bits(),
                            b.to_bits(),
                        );
                    }
                    _ => assert_eq!(got, exp, "{label} formula {}", agg_formulas[i]),
                }
            }
        };

        // 1. Edit a single cell in the middle (row 1000 > row 0) -> populates and reuses SlabAgg.
        for &(row, val) in &[(1000u32, 77.0), (1000, -123.5), (10, -0.0), (2000, 9_007_199_254_740_990.0)] {
            wb.sheets[0].set(row, 0, Cell { value: crate::Value::Number(val), formula: None });
            let plan = recalc_interactive_plan(&mut wb, &deps, &[(0, row, 0)], true);
            assert_eq!(plan, InteractiveRecalc::Complete, "edit ({row}, 0) = {val}");
            assert_parity(&wb, &format!("edit({row},{val})"));
        }

        // 2. Introduce a formula error mid-range and then clear it back to a number.
        wb.sheets[0].set(777, 1, f("=1/0"));
        deps.update_cell(&wb, (0, 777, 1));
        assert_eq!(recalc_interactive_plan(&mut wb, &deps, &[(0, 777, 1)], true), InteractiveRecalc::Complete);
        assert_eq!(wb.sheets[0].value(0, 5), crate::Value::Error(ErrKind::Div0));
        assert_parity(&wb, "mid-range error");

        wb.sheets[0].set(777, 1, f("=A778*2"));
        deps.update_cell(&wb, (0, 777, 1));
        assert_eq!(recalc_interactive_plan(&mut wb, &deps, &[(0, 777, 1)], true), InteractiveRecalc::Complete);
        assert_parity(&wb, "after clearing mid-range error");

        // 3. Direct circular reference inside the summed column must not panic or hang.
        wb.sheets[0].set(10, 5, f("=SUM(F1:F20)"));
        deps.update_cell(&wb, (0, 10, 5));
        let _ = recalc_interactive_plan(&mut wb, &deps, &[(0, 10, 5)], true);
    }

    #[test]
    fn group_a_core_eval_long_chain_subtotal_ref_pow_concat_and_lookup_order() {
        let mut wb = Workbook::new_blank();
        // 1. 4,096-term chained addition (8,192 chars, Excel max formula length) without stack overflow
        let long_add = format!("=1{}", "+1".repeat(4095));
        assert_eq!(long_add.len(), 8192);
        wb.sheets[0].set(0, 0, f(&long_add));
        // Mixed +/- long chain with cell ref at the end to verify left-to-right + deps walking
        wb.sheets[0].set(0, 1, Cell { value: crate::Value::Number(10.0), formula: None });
        let mixed_chain = format!("=1000{}+B1", "-1".repeat(400));
        wb.sheets[0].set(1, 0, f(&mixed_chain));

        // 2. SUBTOTAL(9, #REF!, ...) propagates #REF! instead of #VALUE!
        wb.sheets[0].set(2, 0, f("=SUBTOTAL(9,#REF!,#REF!)"));
        wb.sheets[0].set(2, 1, f("=SUBTOTAL(9,123)"));

        // 3. Negative base odd-root power vs even/non-unit power
        wb.sheets[0].set(3, 0, f("=(-8)^(1/3)"));
        wb.sheets[0].set(3, 1, f("=(-8)^(2/3)"));
        wb.sheets[0].set(3, 2, f("=(-1)^0.5"));
        wb.sheets[0].set(3, 3, f("=(-8)^(-1/3)"));

        // 4. OP_CONCAT tiny number formatting (1E-12 -> "0.000000000001")
        wb.sheets[0].set(4, 0, Cell { value: crate::Value::Number(1e-12), formula: None });
        wb.sheets[0].set(4, 1, Cell { value: crate::Value::Number(-0.0), formula: None });
        wb.sheets[0].set(4, 2, f("=A5&B5"));
        wb.sheets[0].set(4, 3, f("=1E+100&1E+100"));

        // 5. VLOOKUP / HLOOKUP missing key returns #N/A before col_idx range check,
        //    and cell-ref non-numeric col_idx returns #REF! on hit vs #VALUE! for direct literal.
        wb.sheets[0].set(6, 0, Cell { value: crate::Value::Text("a".into()), formula: None });
        wb.sheets[0].set(6, 1, Cell { value: crate::Value::Number(10.0), formula: None });
        wb.sheets[0].set(7, 0, Cell { value: crate::Value::Text("b".into()), formula: None });
        wb.sheets[0].set(7, 1, Cell { value: crate::Value::Number(20.0), formula: None });
        wb.sheets[0].set(6, 3, f("=\"\"")); // D7 = ""
        wb.sheets[0].set(6, 4, f("=VLOOKUP(\"miss\",A7:B8,-1,FALSE)"));
        wb.sheets[0].set(6, 5, f("=VLOOKUP(\"miss\",A7:B8,5,FALSE)"));
        wb.sheets[0].set(6, 6, f("=VLOOKUP(\"a\",A7:B8,D7,FALSE)"));
        wb.sheets[0].set(6, 7, f("=VLOOKUP(\"a\",A7:B8,\"bad\",FALSE)"));
        wb.sheets[0].set(6, 8, f("=VLOOKUP(\"a\",A7:B8,0,FALSE)"));

        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(0, 0), crate::Value::Number(4096.0));
        assert_eq!(wb.sheets[0].value(1, 0), crate::Value::Number(610.0));
        assert_eq!(wb.sheets[0].value(2, 0), crate::Value::Error(ErrKind::Ref));
        assert_eq!(wb.sheets[0].value(2, 1), crate::Value::Error(ErrKind::Value));
        match wb.sheets[0].value(3, 0) {
            crate::Value::Number(v) => assert!((v + 2.0).abs() < 1e-12, "got {v}"),
            other => panic!("expected -2, got {other:?}"),
        }
        assert_eq!(wb.sheets[0].value(3, 1), crate::Value::Error(ErrKind::Num));
        assert_eq!(wb.sheets[0].value(3, 2), crate::Value::Error(ErrKind::Num));
        match wb.sheets[0].value(3, 3) {
            crate::Value::Number(v) => assert!((v + 0.5).abs() < 1e-12, "got {v}"),
            other => panic!("expected -0.5, got {other:?}"),
        }
        assert_eq!(wb.sheets[0].value(4, 2), crate::Value::Text("0.0000000000010".into()));
        assert_eq!(wb.sheets[0].value(4, 3), crate::Value::Text("1E+1001E+100".into()));
        assert_eq!(wb.sheets[0].value(6, 4), crate::Value::Error(ErrKind::Na));
        assert_eq!(wb.sheets[0].value(6, 5), crate::Value::Error(ErrKind::Na));
        assert_eq!(wb.sheets[0].value(6, 6), crate::Value::Error(ErrKind::Ref));
        assert_eq!(wb.sheets[0].value(6, 7), crate::Value::Error(ErrKind::Value));
        assert_eq!(wb.sheets[0].value(6, 8), crate::Value::Error(ErrKind::Value));
    }

    #[test]
    fn vlookup_virtual_table_if_choose_hstack_and_concat_keys() {
        let mut wb = Workbook::new_blank();
        // A: return value, B: key1, C: key2
        for r in 0..400u32 {
            wb.sheets[0].set(r, 0, Cell { value: crate::Value::Number((r + 1) as f64 * 10.0), formula: None });
            wb.sheets[0].set(r, 1, Cell { value: crate::Value::Text(format!("K{r:03}").into()), formula: None });
            wb.sheets[0].set(r, 2, Cell { value: crate::Value::Text(format!("S{}", r % 7).into()), formula: None });
        }
        // Reverse lookup with IF({1,0}, B:B, A:A)
        wb.sheets[0].set(0, 4, f(r#"=VLOOKUP("K250",IF({1,0},B:B,A:A),2,FALSE)"#));
        // Multi-key concat lookup with IF({1,0}, B:B&"-"&C:C, A:A)
        wb.sheets[0].set(1, 4, f(r#"=VLOOKUP("K250-S5",IF({1,0},B:B&"-"&C:C,A:A),2,FALSE)"#));
        // Blank prototype row check for concat key "-"
        wb.sheets[0].set(2, 4, f(r#"=VLOOKUP("-",IF({1,0},B:B&"-"&C:C,A:A),2,FALSE)"#));
        // CHOOSE({1,2}, B:B, A:A)
        wb.sheets[0].set(3, 4, f(r#"=VLOOKUP("K100",CHOOSE({1,2},B:B,A:A),2,0)"#));
        // HSTACK(B:B, A:A)
        wb.sheets[0].set(4, 4, f(r#"=VLOOKUP("K005",HSTACK(B:B,A:A),2,0)"#));
        // Missing key -> #N/A
        wb.sheets[0].set(5, 4, f(r#"=VLOOKUP("NOPE",IF({1,0},B:B,A:A),2,0)"#));
        // Escaped tilde wildcard literal & true wildcard
        wb.sheets[0].set(10, 1, Cell { value: crate::Value::Text("foo*bar".into()), formula: None });
        wb.sheets[0].set(6, 4, f(r#"=VLOOKUP("foo~*bar",B:C,2,FALSE)"#));
        wb.sheets[0].set(7, 4, f(r#"=VLOOKUP("K39?",IF({1,0},B:B,A:A),2,0)"#));

        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(0, 4), crate::Value::Number(2510.0));
        assert_eq!(wb.sheets[0].value(1, 4), crate::Value::Number(2510.0));
        assert_eq!(wb.sheets[0].value(2, 4), crate::Value::Number(0.0));
        assert_eq!(wb.sheets[0].value(3, 4), crate::Value::Number(1010.0));
        assert_eq!(wb.sheets[0].value(4, 4), crate::Value::Number(60.0));
        assert_eq!(wb.sheets[0].value(5, 4), crate::Value::Error(ErrKind::Na));
        assert_eq!(wb.sheets[0].value(6, 4), crate::Value::Text("S3".into()));
        assert_eq!(wb.sheets[0].value(7, 4), crate::Value::Number(3910.0));
    }

    #[test]
    fn match_desc_sorted_vs_unsorted_lookup_vec_and_xlookup_approx() {
        let mut wb = Workbook::new_blank();
        // Col A: strictly descending 1000, 998, ..., 2 (500 rows) with a duplicate at row 100/101
        for r in 0..500u32 {
            let v = if r == 101 { (1000 - 100 * 2) as f64 } else { (1000 - r * 2) as f64 };
            wb.sheets[0].set(r, 0, Cell { value: crate::Value::Number(v), formula: None });
            wb.sheets[0].set(r, 1, Cell { value: crate::Value::Number(r as f64 * 10.0), formula: None });
        }
        // Col C: unsorted descending test (early-stop linear semantics from 8efdfa92!)
        for (r, v) in [100.0, 50.0, 10.0, 80.0, 60.0].into_iter().enumerate() {
            wb.sheets[0].set(r as u32, 2, Cell { value: crate::Value::Number(v), formula: None });
        }
        // Col D: ascending 0, 10, 20, ... (500 rows) for LOOKUP & XLOOKUP
        for r in 0..500u32 {
            wb.sheets[0].set(r, 3, Cell { value: crate::Value::Number(r as f64 * 10.0), formula: None });
            wb.sheets[0].set(r, 4, Cell { value: crate::Value::Number(r as f64 + 1.0), formula: None });
        }
        // MATCH(-1) on sorted descending: exact duplicate returns FIRST index (101 = 1-based row 100)
        wb.sheets[0].set(0, 6, f("=MATCH(800,A1:A500,-1)"));
        // MATCH(-1) between 800 and 796 -> smallest >= 797 is 800 at last pos 102 (row 101)!
        wb.sheets[0].set(1, 6, f("=MATCH(797,A1:A500,-1)"));
        // MATCH(-1) on unsorted [100, 50, 10, 80, 60] for 60 -> stops at 50 (<60), returns pos 1 (100)!
        wb.sheets[0].set(2, 6, f("=MATCH(60,C1:C5,-1)"));
        // LOOKUP 3-arg and 2-arg on 500-row range
        wb.sheets[0].set(3, 6, f("=LOOKUP(255,D:D,E:E)"));
        wb.sheets[0].set(4, 6, f("=LOOKUP(255,D:E)"));
        // XLOOKUP match_mode = -1 and 1 (search_mode = 1 and -1) on 500 rows
        wb.sheets[0].set(5, 6, f("=XLOOKUP(255,D1:D500,E1:E500,-99,-1,1)"));
        wb.sheets[0].set(6, 6, f("=XLOOKUP(255,D1:D500,E1:E500,-99,1,1)"));
        wb.sheets[0].set(7, 6, f("=XLOOKUP(800,A1:A500,B1:B500,-99,-1,-1)"));

        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(0, 6), crate::Value::Number(101.0));
        assert_eq!(wb.sheets[0].value(1, 6), crate::Value::Number(102.0));
        assert_eq!(wb.sheets[0].value(2, 6), crate::Value::Number(1.0));
        assert_eq!(wb.sheets[0].value(3, 6), crate::Value::Number(26.0));
        assert_eq!(wb.sheets[0].value(4, 6), crate::Value::Number(26.0));
        assert_eq!(wb.sheets[0].value(5, 6), crate::Value::Number(26.0));
        assert_eq!(wb.sheets[0].value(6, 6), crate::Value::Number(27.0));
        assert_eq!(wb.sheets[0].value(7, 6), crate::Value::Number(1010.0));
    }

    #[test]
    fn formula_key_col_persists_and_serial_cross_sheet_topo_order() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Report".into();
        wb.sheets.push(crate::Sheet::new("Data"));
        // Data!A1:A300 are formulas `="ID-"&B1`, Data!B1:B300 are numbers, Data!C1:C300 are amounts
        for r in 0..300u32 {
            wb.sheets[1].set(r, 1, Cell { value: crate::Value::Number((r + 1) as f64), formula: None });
            wb.sheets[1].set(r, 0, f(&format!(r#"="ID-"&B{}"#, r + 1)));
            wb.sheets[1].set(r, 2, Cell { value: crate::Value::Number((r + 1) as f64 * 100.0), formula: None });
        }
        // Report (sheet 0 < sheet 1!) VLOOKUPs Data!A:C -> serial eval without toposort would hit Report first!
        for r in 0..20u32 {
            wb.sheets[0].set(r, 0, f(&format!(r#"=VLOOKUP("ID-{}",Data!A:C,3,FALSE)"#, r + 1)));
        }
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(4, 0), crate::Value::Number(500.0));

        // Edit Data!B5 from 5 -> 999 (changes Data!A5 from "ID-5" -> "ID-999") and run incremental recalc!
        let deps = deps::Deps::build(&wb);
        wb.sheets[1].set(4, 1, Cell { value: crate::Value::Number(999.0), formula: None });
        recalc_dirty(&mut wb, &deps, &[(1, 4, 1)]);
        assert_eq!(wb.sheets[1].value(4, 0), crate::Value::Text("ID-999".into()));
        assert_eq!(wb.sheets[0].value(4, 0), crate::Value::Error(ErrKind::Na));
    }

    #[test]
    fn recalc_interactive_plan_with_viewport_updates_visible_cells_before_background() {
        // Case A: closure = 300 (> 96, <= 4096)
        let mut wb = Workbook::new_blank();
        for r in 0..1500u32 {
            wb.sheets[0].set(r, 4, Cell { value: crate::Value::Number(1.0), formula: None });
        }
        wb.sheets[0].set(0, 0, Cell { value: crate::Value::Number(10.0), formula: None });
        for r in 0..300u32 {
            wb.sheets[0].set(r, 1, f(&format!("=A1+{}", r)));
        }
        recalc_all_force(&mut wb);
        let deps = deps::Deps::build(&wb);
        wb.sheets[0].set(0, 0, Cell { value: crate::Value::Number(20.0), formula: None });
        let plan = recalc_interactive_plan_with_viewport(
            &mut wb,
            &deps,
            &[(0, 0, 0)],
            true,
            Some(std::time::Instant::now() + std::time::Duration::from_secs(2)),
            Some((0, 0, 15, 0, 5)),
        );
        assert_eq!(plan, InteractiveRecalc::BackgroundDirty);
        // Visible rows 0..=15 updated immediately; off-screen row 250 still awaits background dirty pass!
        assert_eq!(wb.sheets[0].value(5, 1), crate::Value::Number(25.0));
        assert_eq!(wb.sheets[0].value(250, 1), crate::Value::Number(260.0));
        recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]);
        assert_eq!(wb.sheets[0].value(250, 1), crate::Value::Number(270.0));

        // Case B: huge closure = 5000 (> 4096) on pure-data lookup sheet with visible VLOOKUP + chain!
        let mut wb2 = Workbook::new_blank();
        wb2.sheets[0].name = "Report".into();
        wb2.sheets.push(crate::Sheet::new("Data"));
        for r in 0..500u32 {
            wb2.sheets[1].set(r, 0, Cell { value: crate::Value::Number(r as f64), formula: None });
            wb2.sheets[1].set(r, 1, Cell { value: crate::Value::Number(r as f64 * 10.0), formula: None });
        }
        for r in 0..5000u32 {
            wb2.sheets[0].set(r, 0, Cell { value: crate::Value::Number((r % 500) as f64), formula: None });
            wb2.sheets[0].set(r, 1, f(&format!("=VLOOKUP(A{},Data!A:B,2,FALSE)", r + 1)));
            if r < 20 {
                wb2.sheets[0].set(r, 2, f(&format!("=B{}*2", r + 1)));
            }
        }
        recalc_all_force(&mut wb2);
        let deps2 = deps::Deps::build(&wb2);
        assert_eq!(wb2.sheets[0].value(5, 1), crate::Value::Number(50.0));
        assert_eq!(wb2.sheets[0].value(5, 2), crate::Value::Number(100.0));

        wb2.sheets[1].set(5, 1, Cell { value: crate::Value::Number(777.0), formula: None });
        let plan2 = recalc_interactive_plan_with_viewport(
            &mut wb2,
            &deps2,
            &[(1, 5, 1)],
            true,
            Some(std::time::Instant::now() + std::time::Duration::from_secs(2)),
            Some((0, 0, 19, 0, 4)),
        );
        assert_eq!(plan2, InteractiveRecalc::BackgroundDirty);
        assert_eq!(wb2.sheets[0].value(5, 1), crate::Value::Number(777.0));
        assert_eq!(wb2.sheets[0].value(5, 2), crate::Value::Number(1554.0));
        // Off-screen row 505 (also looking up key 5) still waits for BackgroundDirty, then converges!
        assert_eq!(wb2.sheets[0].value(505, 1), crate::Value::Number(50.0));
        recalc_dirty(&mut wb2, &deps2, &[(1, 5, 1)]);
        assert_eq!(wb2.sheets[0].value(505, 1), crate::Value::Number(777.0));
    }

    #[test]
    fn wave3_subtotal_and_aggregate_hidden_rows_and_nested_exclusion_parity() {
        let mut wb = Workbook::new_blank();
        let rows = 600u32;
        let mut manual_hidden = std::collections::HashSet::new();
        let mut filter_hidden = std::collections::HashSet::new();
        for r in 20..40u32 {
            filter_hidden.insert(r);
        }
        for r in 250..270u32 {
            manual_hidden.insert(r);
        }
        for r in 500..520u32 {
            filter_hidden.insert(r);
        }

        let mut vis_all_nums = Vec::new();
        let mut vis_no_manual_nums = Vec::new();
        let mut vis_all_counta_incl_err = 0usize;
        let mut vis_no_manual_counta_no_err = 0usize;
        let mut vis_no_manual_non_err_nums = Vec::new();

        {
            let sh = wb.sheet_mut(0);
            for &r in &filter_hidden {
                sh.hidden_rows.insert(r);
            }
            for &r in &manual_hidden {
                sh.hidden_rows_user.insert(r);
            }
            for r in 0..rows {
                // Row 100: nested SUBTOTAL; Row 300: nested AGGREGATE; Row 10: error; Row 11: text; Row 12: bool
                if r == 100 {
                    sh.set(r, 0, f("=SUBTOTAL(9,A1:A10)"));
                    continue;
                }
                if r == 300 {
                    sh.set(r, 0, f("=AGGREGATE(9,5,A200:A220)"));
                    continue;
                }
                if r == 10 {
                    sh.set(r, 0, Cell { value: crate::Value::Error(ErrKind::Div0), formula: None });
                    vis_all_counta_incl_err += 1;
                    continue;
                }
                if r == 11 {
                    sh.set(r, 0, Cell { value: crate::Value::Text("note".into()), formula: None });
                    vis_all_counta_incl_err += 1;
                    vis_no_manual_counta_no_err += 1;
                    continue;
                }
                if r == 12 {
                    sh.set(r, 0, Cell { value: crate::Value::Bool(true), formula: None });
                    vis_all_counta_incl_err += 1;
                    vis_no_manual_counta_no_err += 1;
                    continue;
                }
                if r == 13 {
                    // Blank row
                    continue;
                }
                let v = ((r % 31) as f64) + 1.5;
                sh.set(r, 0, Cell { value: crate::Value::Number(v), formula: None });
                if !filter_hidden.contains(&r) {
                    vis_all_nums.push(v);
                    vis_all_counta_incl_err += 1;
                    if !manual_hidden.contains(&r) {
                        vis_no_manual_nums.push(v);
                        vis_no_manual_non_err_nums.push(v);
                        vis_no_manual_counta_no_err += 1;
                    }
                }
            }
            // Col 2: pure numeric column without any formulas (fast-skip formula_of check)
            for r in 0..rows {
                sh.set(r, 2, Cell { value: crate::Value::Number((r + 1) as f64), formula: None });
            }

            // SUBTOTAL(9, ...) includes manual hidden (excludes filtered & nested), errors propagate -> #DIV/0!
            sh.set(0, 4, f("=SUBTOTAL(9,A1:A600)"));
            // SUBTOTAL(9, A15:A600) has no error: excludes filtered rows & nested SUBTOTAL/AGGREGATE
            sh.set(1, 4, f("=SUBTOTAL(9,A15:A600)"));
            // SUBTOTAL(109, A15:A600) excludes filtered + manual hidden + nested
            sh.set(2, 4, f("=SUBTOTAL(109,A15:A600)"));
            // SUBTOTAL(3, A1:A600) COUNTA counts errors, excludes filtered & nested
            sh.set(3, 4, f("=SUBTOTAL(3,A1:A600)"));
            // AGGREGATE(9, 3, A1:A600): option 3 ignores hidden (filter+manual), nested SUBTOTAL/AGGREGATE, AND errors!
            sh.set(4, 4, f("=AGGREGATE(9,3,A1:A600)"));
            // AGGREGATE(3, 3, A1:A600): COUNTA ignoring hidden + nested + errors -> must NOT count #DIV/0! at row 10!
            sh.set(5, 4, f("=AGGREGATE(3,3,A1:A600)"));
            // AGGREGATE(1, 3, A1:A600): AVERAGE ignoring hidden + nested + errors
            sh.set(6, 4, f("=AGGREGATE(1,3,A1:A600)"));
            // Pure-numeric no-formula column C: SUBTOTAL(109, C1:C600)
            sh.set(7, 4, f("=SUBTOTAL(109,C1:C600)"));
            // AGGREGATE(9, 7, A1:A600): option 7 ignores hidden + errors ONLY (INCLUDES nested SUBTOTAL/AGGREGATE!)
            sh.set(8, 4, f("=AGGREGATE(9,7,A1:A600)"));
            // AGGREGATE(14, 3, A1:A600, {1,2,3}): LARGE with array k ignoring hidden + nested + errors
            sh.set(10, 4, f("=AGGREGATE(14,3,A1:A600,{1,2,3})"));
        }

        recalc_all_force(&mut wb);
        let sh = wb.sheet(0);
        let as_num = |r: u32, c: u32| match sh.value(r, c) {
            crate::Value::Number(n) => n,
            other => panic!("({r},{c}) expected Number, got {other:?}"),
        };

        assert_eq!(sh.value(0, 4), crate::Value::Error(ErrKind::Div0));

        // Filter out rows 0..14 from vis_all_nums / vis_no_manual_nums for A15:A600 comparison
        let mut exp_a15_sum = 0.0;
        let mut exp_a15_sum109 = 0.0;
        for r in 14..rows {
            if r == 100 || r == 300 {
                continue;
            }
            let v = ((r % 31) as f64) + 1.5;
            if !filter_hidden.contains(&r) {
                exp_a15_sum += v;
                if !manual_hidden.contains(&r) {
                    exp_a15_sum109 += v;
                }
            }
        }
        assert!((as_num(1, 4) - exp_a15_sum).abs() < 1e-6);
        assert!((as_num(2, 4) - exp_a15_sum109).abs() < 1e-6);
        assert_eq!(as_num(3, 4), vis_all_counta_incl_err as f64);

        let exp_agg9: f64 = vis_no_manual_non_err_nums.iter().sum();
        assert!((as_num(4, 4) - exp_agg9).abs() < 1e-6);
        assert_eq!(as_num(5, 4), vis_no_manual_counta_no_err as f64);
        assert!(
            (as_num(6, 4) - exp_agg9 / vis_no_manual_non_err_nums.len() as f64).abs() < 1e-9
        );

        let exp_c109: f64 = (0..rows)
            .filter(|r| !filter_hidden.contains(r) && !manual_hidden.contains(r))
            .map(|r| (r + 1) as f64)
            .sum();
        assert!((as_num(7, 4) - exp_c109).abs() < 1e-6);
        // Option 7 includes nested SUBTOTAL (row 100) and nested AGGREGATE (row 300)
        let nested_100 = as_num(100, 0);
        let nested_300 = as_num(300, 0);
        assert!((as_num(8, 4) - (exp_agg9 + nested_100 + nested_300)).abs() < 1e-6);

        let mut sorted_desc = vis_no_manual_non_err_nums.clone();
        sorted_desc.sort_by(|a, b| b.total_cmp(a));
        assert!((as_num(10, 4) - sorted_desc[0]).abs() < 1e-9);
        assert!((as_num(10, 5) - sorted_desc[1]).abs() < 1e-9);
        assert!((as_num(10, 6) - sorted_desc[2]).abs() < 1e-9);
        let _ = (&vis_all_nums, &vis_no_manual_nums);
    }

    #[test]
    fn wave3_sorted_stats_single_flight_and_percentrank_frequency_parity() {
        let mut wb = Workbook::new_blank();
        let rows = 1_200u32;
        {
            let sh = wb.sheet_mut(0);
            for r in 0..rows {
                // Non-monotonic fractional distribution with duplicates
                let v = (((r * 37 + 13) % 250) as f64) * 0.5 + 1.0;
                sh.set(r, 0, Cell { value: crate::Value::Number(v), formula: None });
            }
            // Bins for FREQUENCY in B1:B5
            for (i, b) in [10.0, 25.0, 50.0, 50.0, 100.0].iter().enumerate() {
                sh.set(i as u32, 1, Cell { value: crate::Value::Number(*b), formula: None });
            }
            // Compare cached single-range formulas (col D) vs uncached expression wrappers (`+0` forces array eval -> col E)
            let pairs = [
                ("=PERCENTILE.EXC(A1:A1200,0.25)", "=PERCENTILE.EXC(A1:A1200+0,0.25)"),
                ("=PERCENTILE.EXC(A1:A1200,0.75)", "=PERCENTILE.EXC(A1:A1200+0,0.75)"),
                ("=QUARTILE.EXC(A1:A1200,1)", "=QUARTILE.EXC(A1:A1200+0,1)"),
                ("=QUARTILE.EXC(A1:A1200,3)", "=QUARTILE.EXC(A1:A1200+0,3)"),
                ("=PERCENTRANK(A1:A1200,50.5)", "=PERCENTRANK(A1:A1200+0,50.5)"),
                ("=PERCENTRANK.INC(A1:A1200,50.25,5)", "=PERCENTRANK.INC(A1:A1200+0,50.25,5)"),
                ("=PERCENTRANK.EXC(A1:A1200,50.25,4)", "=PERCENTRANK.EXC(A1:A1200+0,50.25,4)"),
                ("=PERCENTRANK.INC(A1:A1200,9999)", "=PERCENTRANK.INC(A1:A1200+0,9999)"),
                ("=MEDIAN(A1:A1200)", "=MEDIAN(A1:A1200+0)"),
                ("=AGGREGATE(12,4,A1:A1200)", "=MEDIAN(A1:A1200+0)"),
                ("=AGGREGATE(14,4,A1:A1200,5)", "=AGGREGATE(14,4,A1:A1200+0,5)"),
                ("=AGGREGATE(15,4,A1:A1200,5)", "=AGGREGATE(15,4,A1:A1200+0,5)"),
                ("=AGGREGATE(16,4,A1:A1200,0.4)", "=AGGREGATE(16,4,A1:A1200+0,0.4)"),
                ("=AGGREGATE(17,4,A1:A1200,2)", "=AGGREGATE(17,4,A1:A1200+0,2)"),
                ("=AGGREGATE(18,4,A1:A1200,0.4)", "=AGGREGATE(18,4,A1:A1200+0,0.4)"),
                ("=AGGREGATE(19,4,A1:A1200,3)", "=AGGREGATE(19,4,A1:A1200+0,3)"),
            ];
            for (i, (fast_f, ref_f)) in pairs.iter().enumerate() {
                sh.set(i as u32, 3, f(fast_f));
                sh.set(i as u32, 4, f(ref_f));
            }
            sh.set(20, 3, f("=FREQUENCY(A1:A1200,B1:B5)"));
            sh.set(20, 4, f("=FREQUENCY(A1:A1200+0,B1:B5)"));
        }

        recalc_all_force(&mut wb);
        let sh = wb.sheet(0);
        for i in 0..16u32 {
            assert_eq!(
                sh.value(i, 3),
                sh.value(i, 4),
                "sorted-stat parity mismatch at row {i}"
            );
        }
        for i in 20..26u32 {
            assert_eq!(
                sh.value(i, 3),
                sh.value(i, 4),
                "FREQUENCY parity mismatch at row {i}"
            );
        }

        // Concurrent multi-threaded single-flight test: 8 threads hit the exact same cold range simultaneously
        let shared = SharedCalcCaches::default();
        let barrier = std::sync::Barrier::new(8);
        let rk: RangeKey = (0usize, 0i64, 0i64, (rows - 1) as i64, 0i64);
        let ptrs: Vec<usize> = std::thread::scope(|s| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                handles.push(s.spawn(|| {
                    let ctx = functions::EvalCtx::from_workbook(&wb);
                    let mut calc = Calc::new_worker(&wb, ctx, None, Some(&shared));
                    barrier.wait();
                    let arc = calc
                        .get_or_build_sorted_nums(rk)
                        .expect("sorted nums must build");
                    assert_eq!(arc.len(), rows as usize);
                    std::sync::Arc::as_ptr(&arc) as usize
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(
            ptrs.windows(2).all(|w| w[0] == w[1]),
            "all concurrent workers must share the single-flight Arc<Vec<f64>>, got {ptrs:?}"
        );
    }

    #[test]
    fn wave3_recalc_writeback_preserves_cow_pages_and_version_when_unchanged() {
        // Part A: Scalar formulas across 3 pages (numbers, -0.0, error, text, bool):
        // re-running full recalc must preserve 100% of Arc<Page> pointers and Store::version.
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            for r in 0..600u32 {
                sh.set(r, 0, Cell { value: crate::Value::Number((r + 1) as f64), formula: None });
                sh.set(r, 1, f(&format!("=A{}*2", r + 1)));
            }
            sh.set(0, 2, f("=0*-1")); // -0.0 normalization parity
            sh.set(1, 2, f("=1/0")); // error parity
            sh.set(2, 2, f("=\"ok\"")); // text parity
            sh.set(3, 2, f("=TRUE")); // bool parity
            sh.set(300, 2, f("=MAX(A1,10)")); // on page 1, depends on A1
        }
        recalc_all_force(&mut wb);

        let snap = wb.sheet(0).clone();
        let ver_before = wb.sheet(0).cell_version().clone();
        let page_ptrs_before: Vec<(u32, usize)> = wb
            .sheet(0)
            .cells()
            .iter_pages()
            .map(|(pi, p)| (pi, std::sync::Arc::as_ptr(p) as usize))
            .collect();
        assert!(page_ptrs_before.len() >= 3);

        recalc_all_force(&mut wb);
        assert_eq!(
            wb.sheet(0).cell_version(),
            &ver_before,
            "unchanged recalc writeback must not bump Store::version"
        );
        let page_ptrs_after: Vec<(u32, usize)> = wb
            .sheet(0)
            .cells()
            .iter_pages()
            .map(|(pi, p)| (pi, std::sync::Arc::as_ptr(p) as usize))
            .collect();
        assert_eq!(
            page_ptrs_before, page_ptrs_after,
            "unchanged recalc writeback must preserve Arc<Page> CoW sharing"
        );
        for (pi, p_snap) in snap.cells().iter_pages() {
            let p_now = wb.sheet(0).cells().page(pi).unwrap();
            assert!(std::sync::Arc::ptr_eq(p_snap, p_now));
        }

        // Part B: recalc_dirty when input A1 changes (1 -> 2) so MAX(A1,10) on page 1 is STILL 10:
        // page 1 Arc<Page> sharing must remain intact (only page 0 mutates for A1 & B1).
        let deps = deps::Deps::build(&wb);
        wb.sheet_mut(0).set(0, 0, Cell { value: crate::Value::Number(2.0), formula: None });
        let snap_after_edit = wb.sheet(0).clone();
        recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]);
        assert_eq!(wb.sheet(0).value(0, 1), crate::Value::Number(4.0));
        assert_eq!(wb.sheet(0).value(300, 2), crate::Value::Number(10.0));
        assert!(
            std::sync::Arc::ptr_eq(
                snap_after_edit.cells().page(1).unwrap(),
                wb.sheet(0).cells().page(1).unwrap()
            ),
            "unchanged dependent formula on page 1 must preserve Arc<Page> CoW sharing on dirty recalc"
        );

        // Part C: CSE array write_back + set_spill_tail_if_changed preserve Arc<Page> & Store::version
        // when the materialized array values are bit-identical.
        wb.sheet_mut(0).set(0, 4, f("=SEQUENCE(10)"));
        wb.sheet_mut(0).arrays.push((CellRef::new(0, 4), (0, 4, 9, 4)));
        recalc_all_force(&mut wb);
        let snap_spill = wb.sheet(0).clone();
        let ver_spill = wb.sheet(0).cell_version().clone();
        let seq_arr = FValue::Array(std::sync::Arc::new(value::Array::new(
            10,
            1,
            (1..=10).map(|i| FValue::Number(i as f64)).collect(),
        )));
        write_back(&mut wb, vec![(0, 0, 4, seq_arr)]);
        assert_eq!(wb.sheet(0).cell_version(), &ver_spill);
        assert!(std::sync::Arc::ptr_eq(
            snap_spill.cells().page(0).unwrap(),
            wb.sheet(0).cells().page(0).unwrap()
        ));

        // Part D: genuine output change mutates cleanly and advances version
        wb.sheet_mut(0).set(5, 0, Cell { value: crate::Value::Number(100.0), formula: None });
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(5, 1), crate::Value::Number(200.0));
        assert_ne!(wb.sheet(0).cell_version(), &ver_before);
    }

    #[test]
    fn spill_col_index_coalescing_and_exact_overlap_semantics() {
        let mut idx = SpillColIndex::default();
        assert!(!idx.overlaps_rect_excluding_anchor(0, 0, 10, 5));

        // 10,000 consecutive 1x5 row spills coalesce to 1 interval per spilled column.
        for r in 0..10_000u32 {
            idx.insert_rect_excluding_anchor(r, 0, r, 4);
        }
        assert!(!idx.cols.contains_key(&0), "anchor-only col 0 must have no spill tails");
        for col in 1..=4u32 {
            assert_eq!(idx.cols[&col].len(), 1, "col {col} should coalesce into 1 interval");
            assert_eq!(idx.cols[&col].get(&0), Some(&9_999));
        }
        assert!(idx.overlaps_rect_excluding_anchor(0, 0, 9_999, 4));
        // (9999, 4) is the sole overlapping cell and is the excluded anchor -> false;
        // shifting anchor one row up or one col left exposes (9999, 4) as a non-anchor collision -> true.
        assert!(!idx.overlaps_rect_excluding_anchor(9_999, 4, 10_005, 6));
        assert!(idx.overlaps_rect_excluding_anchor(9_998, 4, 10_005, 6));
        assert!(idx.overlaps_rect_excluding_anchor(9_999, 3, 10_005, 6));
        assert!(!idx.overlaps_rect_excluding_anchor(10_000, 0, 10_010, 4));
        assert!(!idx.overlaps_rect_excluding_anchor(0, 5, 9_999, 9));

        // Anchor exclusion: if (r, c) itself is marked spilled but no other cell in the rect is,
        // `overlaps_rect_excluding_anchor` must return false.
        let mut anchor_only = SpillColIndex::default();
        anchor_only.insert_col_interval(3, 10, 10);
        assert!(!anchor_only.overlaps_rect_excluding_anchor(10, 3, 10, 8));
        assert!(!anchor_only.overlaps_rect_excluding_anchor(10, 3, 20, 3));
        assert!(anchor_only.overlaps_rect_excluding_anchor(9, 3, 20, 3));
        assert!(anchor_only.overlaps_rect_excluding_anchor(10, 2, 10, 5));

        // `from_spilled` merges out-of-order scattered cells into minimal disjoint intervals.
        let mut set = crate::model::CellSet::default();
        for r in [5u32, 3, 4, 10, 12, 11, 0] {
            set.insert(CellRef::new(r, 7));
        }
        set.insert(CellRef::new(2, 9));
        let built = SpillColIndex::from_spilled(&set);
        let col7: Vec<(u32, u32)> = built.cols[&7].iter().map(|(&s, &e)| (s, e)).collect();
        assert_eq!(col7, vec![(0, 0), (3, 5), (10, 12)]);
        assert!(!built.overlaps_rect_excluding_anchor(0, 7, 2, 7));
        assert!(built.overlaps_rect_excluding_anchor(0, 7, 3, 7));
        assert!(!built.overlaps_rect_excluding_anchor(6, 7, 9, 7));
        assert!(built.overlaps_rect_excluding_anchor(6, 7, 10, 7));
        assert!(built.overlaps_rect_excluding_anchor(0, 0, 2, 16_383));
    }

    #[test]
    fn large_spill_10000x5_writeback_collisions_and_incremental_update() {
        let mut wb = Workbook::new_blank();
        let rows = 10_000usize;
        let cols = 5usize;

        // 1. Multiple large 10,000x5 dynamic arrays written in a single `write_back` batch
        //    (4 non-overlapping blocks = 200,000 cells + 1 colliding block at bottom-right corner).
        let make_block = |base: f64| -> FValue {
            let data: Vec<FValue> = (0..rows * cols)
                .map(|i| FValue::Number(base + i as f64))
                .collect();
            FValue::Array(std::sync::Arc::new(value::Array::new(rows, cols, data)))
        };
        for b in 0..4u32 {
            wb.sheet_mut(0).set(0, b * 6, f("=SEQUENCE(10000,5)"));
        }
        // Colliding anchor placed at row 9999, col 3 -> overlaps block 0's tail at (9999, 4)!
        // (Actually put anchor at row 9998, col 5 so anchor is empty and tail (9999, 5) doesn't hit;
        //  to hit block 0's (9999, 4), place anchor at (9999, 5)? Wait: spills go down & right!
        //  Put a colliding anchor at (9999, 5) colliding with block 1 at (9999, 6)!)
        wb.sheet_mut(0).set(9_999, 5, f("=SEQUENCE(1,3)"));

        let mut results = Vec::new();
        for b in 0..4u32 {
            results.push((0, 0, b * 6, make_block((b * 100_000) as f64)));
        }
        // Row-major order: (9999, 5) comes after (0, 6), so (9999, 5) spilling to (9999, 5..=7)
        // must collide with block 1's already-written tail at (9999, 6) and become #SPILL!.
        results.push((
            0,
            9_999,
            5,
            FValue::Array(std::sync::Arc::new(value::Array::new(
                1,
                3,
                vec![FValue::Number(1.0), FValue::Number(2.0), FValue::Number(3.0)],
            ))),
        ));

        let t0 = std::time::Instant::now();
        write_back(&mut wb, results);
        let wb_elapsed = t0.elapsed();
        assert!(
            wb_elapsed.as_secs() < 15,
            "4x(10,000x5) write_back should avoid O(A*S) blowup, took {wb_elapsed:?}"
        );
        for b in 0..4u32 {
            assert_eq!(
                wb.sheet(0).spill_shapes.get(&CellRef::new(0, b * 6)),
                Some(&(10_000, 5))
            );
            assert_eq!(
                wb.sheet(0).value(9_999, b * 6 + 4),
                crate::Value::Number((b * 100_000) as f64 + (rows * cols - 1) as f64)
            );
            assert!(wb.sheet(0).spilled.contains(&CellRef::new(9_999, b * 6 + 4)));
        }
        assert_eq!(
            wb.sheet(0).value(9_999, 5),
            crate::Value::Error(ErrKind::Spill),
            "colliding spill must turn into #SPILL!"
        );
        assert_eq!(
            wb.sheet(0).spill_shapes.get(&CellRef::new(9_999, 5)),
            Some(&(0, 0))
        );
        // Block 1's corner tail (9999, 6) must remain intact.
        assert_eq!(
            wb.sheet(0).value(9_999, 6),
            crate::Value::Number(100_000.0 + (9_999 * 5) as f64)
        );

        // 2. Empty spilled marker (present in `sheet.spilled` with NO cell in `sheet.cells`)
        //    must still block an overlapping dynamic array when `ignore_old_spills == false`.
        let mut wb_empty_spill = Workbook::new_blank();
        wb_empty_spill.sheet_mut(0).set(0, 0, f("=SEQUENCE(200,5)"));
        wb_empty_spill.sheet_mut(0).spilled.insert(CellRef::new(150, 3));
        assert!(wb_empty_spill.sheet(0).get(150, 3).is_none());
        let arr_200x5 = FValue::Array(std::sync::Arc::new(value::Array::new(
            200,
            5,
            vec![FValue::Number(1.0); 1_000],
        )));
        write_back(&mut wb_empty_spill, vec![(0, 0, 0, arr_200x5)]);
        assert_eq!(
            wb_empty_spill.sheet(0).value(0, 0),
            crate::Value::Error(ErrKind::Spill),
            "empty cell present in sheet.spilled must still block dynamic spill"
        );

        // 3. Real end-to-end 10,000x5 dynamic array recalc + obstruction + incremental unblock/resize.
        let mut wb_dyn = Workbook::new_blank();
        wb_dyn.sheet_mut(0).set(0, 0, Cell { value: crate::Value::Number(10_000.0), formula: None });
        wb_dyn.sheet_mut(0).set(0, 1, Cell { value: crate::Value::Number(1.0), formula: None });
        wb_dyn.sheet_mut(0).set(0, 2, f("=SEQUENCE(A1,5,B1)"));
        wb_dyn.sheet_mut(0).set(0, 8, f("=SUM(C1#)"));
        recalc_all_force(&mut wb_dyn);
        assert_eq!(wb_dyn.sheet(0).spill_shapes.get(&CellRef::new(0, 2)), Some(&(10_000, 5)));
        assert_eq!(wb_dyn.sheet(0).value(9_999, 6), crate::Value::Number(50_000.0));
        assert_eq!(wb_dyn.sheet(0).value(0, 8), crate::Value::Number(1_250_025_000.0));

        let deps = deps::Deps::build_after_recalc(&wb_dyn);
        // Same-shape incremental update: B1 = 2 -> every element +1
        wb_dyn.sheet_mut(0).set(0, 1, Cell { value: crate::Value::Number(2.0), formula: None });
        recalc_dirty(&mut wb_dyn, &deps, &[(0, 0, 1)]);
        assert_eq!(wb_dyn.sheet(0).value(9_999, 6), crate::Value::Number(50_001.0));
        assert_eq!(wb_dyn.sheet(0).value(0, 8), crate::Value::Number(1_250_075_000.0));

        // Obstruction inside the 10,000x5 footprint blocks with #SPILL!, then clearing restores it.
        wb_dyn.sheet_mut(0).set(5_000, 4, Cell { value: crate::Value::Number(999.0), formula: None });
        recalc_dirty(&mut wb_dyn, &deps, &[(0, 5_000, 4)]);
        assert_eq!(wb_dyn.sheet(0).value(0, 2), crate::Value::Error(ErrKind::Spill));
        assert_eq!(wb_dyn.sheet(0).value(0, 8), crate::Value::Error(ErrKind::Spill));
        assert!(wb_dyn.sheet(0).get(9_999, 6).is_none());

        wb_dyn.sheet_mut(0).set(5_000, 4, Cell::default());
        recalc_dirty(&mut wb_dyn, &deps, &[(0, 5_000, 4)]);
        assert_eq!(wb_dyn.sheet(0).spill_shapes.get(&CellRef::new(0, 2)), Some(&(10_000, 5)));
        assert_eq!(wb_dyn.sheet(0).value(9_999, 6), crate::Value::Number(50_001.0));
        assert_eq!(wb_dyn.sheet(0).value(0, 8), crate::Value::Number(1_250_075_000.0));

        // Shrink 10,000x5 -> 500x5 incrementally and compare against fresh recalc_all_force oracle.
        wb_dyn.sheet_mut(0).set(0, 0, Cell { value: crate::Value::Number(500.0), formula: None });
        let mut oracle = wb_dyn.clone();
        recalc_all_force(&mut oracle);
        recalc_dirty(&mut wb_dyn, &deps, &[(0, 0, 0)]);
        assert_eq!(wb_dyn.sheet(0).spill_shapes, oracle.sheet(0).spill_shapes);
        assert_eq!(wb_dyn.sheet(0).spilled, oracle.sheet(0).spilled);
        assert_eq!(wb_dyn.sheet(0).value(499, 6), oracle.sheet(0).value(499, 6));
        assert_eq!(wb_dyn.sheet(0).value(0, 8), oracle.sheet(0).value(0, 8));
        assert!(wb_dyn.sheet(0).get(500, 2).is_none());
    }
}
