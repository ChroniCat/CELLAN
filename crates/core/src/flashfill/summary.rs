//! Only classify aggregates that produce the displayed result. A range in a
//! lookup, error fallback, format argument, or row-specific ratio is not a total.
use crate::{
    formula::{self, BinOp, Node, RefExpr},
    model::Sheet,
};

pub(super) fn vertical_summary_formula(sheet: &Sheet, row: u32, raw: &str) -> bool {
    // Avoid parsing whole columns of lookup and per-row formulas. Only the
    // parsed AST can establish a total, including when a string contains "SUM".
    if row < 2
        || !raw.contains(':')
        || !raw.as_bytes().windows(3).any(|s| {
            s.eq_ignore_ascii_case(b"SUM")
                || s.eq_ignore_ascii_case(b"SUB")
                || s.eq_ignore_ascii_case(b"AGG")
        })
    {
        return false;
    }
    let expr = raw.trim();
    let Ok(node) = formula::parse(expr.strip_prefix('=').unwrap_or(expr).trim()) else {
        return false;
    };
    let context = Summary {
        sheet: &sheet.name,
        row: i64::from(row),
    };
    context.amount(&node) == Some(true)
}

struct Summary<'a> {
    sheet: &'a str,
    row: i64,
}

impl Summary<'_> {
    fn above(&self, r: &RefExpr) -> bool {
        r.row < self.row
            && r.book.is_none()
            && r.sheet2.is_none()
            && r.sheet
                .as_deref()
                .is_none_or(|s| s.eq_ignore_ascii_case(self.sheet))
    }

    // Distances, not absolute coordinates, so SUMIFS can check parallel ranges.
    fn span(&self, arg: &Node) -> Option<(u64, u64)> {
        let Node::Range(a, b) = arg else { return None };
        (self.above(a) && self.above(b) && a.row != b.row)
            .then_some((a.row.abs_diff(b.row), a.col.abs_diff(b.col)))
    }

    fn criterion(&self, arg: &Node) -> bool {
        match arg {
            Node::Text(_) | Node::Bool(_) => true,
            Node::Ref(r) => r.row_abs && self.above(r),
            _ => self.amount(arg) == Some(false),
        }
    }

    // Some(true) is a total, Some(false) a numeric constant. Unknown operands
    // invalidate the expression, e.g. the current row in B5/SUM(B1:B4).
    fn amount(&self, node: &Node) -> Option<bool> {
        use BinOp::{Add, Div, FinalAdd, FinalSub, Mul, Sub};
        match node {
            Node::Number(_) => Some(false),
            Node::Implicit(n) | Node::Unary(_, n) | Node::Percent(n) => self.amount(n),
            Node::Binary(Add | Sub | FinalAdd | FinalSub | Mul | Div, left, right) => {
                Some(self.amount(left)? | self.amount(right)?)
            }
            Node::Func(name, args) => {
                let name = name
                    .as_str()
                    .strip_prefix("_XLFN.")
                    .unwrap_or(name.as_str());
                match (name, args.as_slice()) {
                    ("ABS" | "INT" | "TRUNC" | "SINGLE", [value])
                    | ("IFERROR" | "IFNA" | "TEXT", [value, Node::Text(_)]) => self.amount(value),
                    (
                        "ROUND" | "ROUNDUP" | "ROUNDDOWN" | "TRUNC" | "IFERROR" | "IFNA",
                        [value, opt],
                    ) if self.amount(opt) == Some(false) => self.amount(value),
                    ("SUM", values) => self.references(values, true),
                    ("SUBTOTAL", [Node::Number(code), refs @ ..])
                        if code.fract() == 0.0 && matches!(*code as i32, 1..=11 | 101..=111) =>
                    {
                        self.references(refs, false)
                    }
                    ("AGGREGATE", [Node::Number(code), Node::Number(opt), data @ ..])
                        if code.fract() == 0.0
                            && opt.fract() == 0.0
                            && (0.0..=7.0).contains(opt) =>
                    {
                        match (*code as i32, data) {
                            (1..=13, refs) => self.references(refs, false),
                            (14..=19, [values, k]) if self.amount(k) == Some(false) => {
                                self.span(values).map(|_| true)
                            }
                            _ => None,
                        }
                    }
                    ("SUMIF", [criteria, test] | [criteria, test, _]) if self.criterion(test) => {
                        self.span(criteria)?;
                        if args.len() == 3 {
                            // The engine sizes the amount range from its top-left
                            // cell and the criteria range, even for a single ref.
                            self.span(&formula::sumif_amount_range(args)?)?;
                        }
                        Some(true)
                    }
                    ("SUMIFS", [values, pairs @ ..])
                        if !pairs.is_empty() && pairs.len() % 2 == 0 =>
                    {
                        let span = self.span(values)?;
                        pairs
                            .chunks_exact(2)
                            .all(|p| self.span(&p[0]) == Some(span) && self.criterion(&p[1]))
                            .then_some(true)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn references(&self, refs: &[Node], allow_expressions: bool) -> Option<bool> {
        // A supplementary cell in SUM(A1:A3,A5) is valid, but cannot establish
        // a vertical aggregate on its own or make a current-row reference safe.
        let mut found = false;
        for arg in refs {
            match arg {
                Node::Ref(r) if self.above(r) => {}
                Node::Range(_, _) => {
                    self.span(arg)?;
                    found = true;
                }
                _ if allow_expressions => found |= self.amount(arg)?,
                _ => return None,
            }
        }
        found.then_some(true)
    }
}
