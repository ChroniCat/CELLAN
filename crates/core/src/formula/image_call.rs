//! Which picture a formula shows: an image function, the image function that a branch such as
//! `IF` or `IFERROR` selects, or the picture in the cell that a reference or lookup returns.

use super::{BinOp, Calc, ErrKind, FValue, FuncId, FuncName, Node, ReturnedRef};
use crate::cell_images::{ImageSpec, may_show_image, spec_from_args};

/// How many references one cell may follow in total, as in `=B1` pointing at `=A1`.
const MAX_HOPS: usize = 256;

/// `LET` names in scope, with the picture each one stands for.
type Bound = Vec<(String, Option<ImageSpec>)>;

impl Calc<'_> {
    /// The picture shown by `node` in the cell `at`, or `None` when its result is not a picture.
    pub fn image_spec_at(&mut self, node: &Node, si: usize, at: (u32, u32)) -> Option<ImageSpec> {
        let prev = (self.cur, self.cur_sheet);
        (self.cur, self.cur_sheet) = (at, si);
        let out = self.image_spec(node, si, &mut Bound::new(), &mut MAX_HOPS.clone());
        (self.cur, self.cur_sheet) = prev;
        out
    }

    fn image_spec(&mut self, node: &Node, si: usize, bound: &mut Bound, hops: &mut usize) -> Option<ImageSpec> {
        let (name, args) = match node {
            Node::Unary(false, inner) => return self.image_spec(inner, si, bound, hops),
            Node::Implicit(inner) => {
                return match &**inner {
                    Node::Func(..) => self.image_spec(inner, si, bound, hops),
                    _ => self.referenced_image(node, si, hops),
                };
            }
            Node::Name(n) => {
                if let Some((_, image)) = bound.iter().rev().find(|(b, _)| b.eq_ignore_ascii_case(n)) {
                    return image.clone();
                }
                return self.referenced_image(node, si, hops);
            }
            Node::Ref(_) | Node::ScopedName { .. } | Node::Intersect(..) => {
                return self.referenced_image(node, si, hops);
            }
            // `VLOOKUP(…)&""` leaves the text, and so the picture, as it is.
            Node::Binary(BinOp::Concat, a, b) => {
                let is_blank = |n: &Node| matches!(n, Node::Text(t) if t.is_empty());
                return match (is_blank(a), is_blank(b)) {
                    (false, true) => self.image_spec(a, si, bound, hops),
                    (true, false) => self.image_spec(b, si, bound, hops),
                    _ => None,
                };
            }
            Node::Func(name, args) => (name, args.as_slice()),
            _ => return None,
        };
        let tail = name.as_str().rsplit('.').next().unwrap_or_default();
        if matches!(tail, "IMAGE" | "DISPIMG") {
            let values = args.iter().map(|n| self.eval_node(n, si)).collect::<Vec<_>>();
            return spec_from_args(tail == "IMAGE", &values);
        }
        match (name.id(), args) {
            (FuncId::T, [arg]) => self.image_spec(arg, si, bound, hops),
            (FuncId::Single, [Node::Func(..)]) => self.image_spec(&args[0], si, bound, hops),
            (FuncId::Single | FuncId::Index | FuncId::Offset | FuncId::Indirect | FuncId::XLookup, _) => {
                self.referenced_image(node, si, hops)
            }
            (FuncId::VLookup | FuncId::HLookup | FuncId::Lookup, _) => {
                let found = self.lookup_as_index(name.id(), args, si)?;
                self.referenced_image(&found, si, hops)
            }
            (FuncId::If, [cond, yes, rest @ ..]) if rest.len() <= 1 => {
                let picked = if self.image_condition(cond, si)? { Some(yes) } else { rest.first() };
                self.image_spec(picked?, si, bound, hops)
            }
            (id @ (FuncId::IfError | FuncId::IfNa), [value, fallback]) => {
                let failed = match self.eval_node(value, si).scalar() {
                    FValue::Error(e) => id == FuncId::IfError || e == ErrKind::Na,
                    _ => false,
                };
                self.image_spec(if failed { fallback } else { value }, si, bound, hops)
            }
            (FuncId::Ifs, pairs) => {
                for pair in pairs.chunks_exact(2) {
                    if self.image_condition(&pair[0], si)? {
                        return self.image_spec(&pair[1], si, bound, hops);
                    }
                }
                None
            }
            (FuncId::Choose, [index, choices @ ..]) => {
                let n = self.image_operand(index, si)?.to_number().ok()?.trunc();
                (n >= 1.0 && n <= choices.len() as f64)
                    .then(|| self.image_spec(&choices[n as usize - 1], si, bound, hops))?
            }
            (FuncId::Switch, [subject, cases @ ..]) => {
                let subject = self.image_operand(subject, si)?;
                if subject.is_error() {
                    return None;
                }
                let pairs = cases.chunks_exact(2);
                let default = pairs.remainder().first();
                for pair in pairs {
                    let case = self.image_operand(&pair[0], si)?;
                    if matches!(subject.compare(&case), Ok(std::cmp::Ordering::Equal)) {
                        return self.image_spec(&pair[1], si, bound, hops);
                    }
                }
                self.image_spec(default?, si, bound, hops)
            }
            (FuncId::Let, [pairs @ .., body]) if !pairs.is_empty() && pairs.len() % 2 == 0 => {
                let depth = bound.len();
                self.push_let_frame();
                let named = pairs.chunks_exact(2).all(|pair| {
                    let Node::Name(name) = &pair[0] else { return false };
                    let image = self.image_spec(&pair[1], si, bound, hops);
                    self.bind_let_value(name, &pair[1], si);
                    bound.push((name.clone(), image));
                    true
                });
                let out = if named { self.image_spec(body, si, bound, hops) } else { None };
                self.pop_let_frame();
                bound.truncate(depth);
                out
            }
            _ => None,
        }
    }

    /// The picture in the one cell that `node` returns a reference to.
    fn referenced_image(&mut self, node: &Node, si: usize, hops: &mut usize) -> Option<ImageSpec> {
        *hops = hops.checked_sub(1)?;
        let mut origin = ReturnedRef::Value;
        self.eval_return_node(node, si, Some(&mut origin));
        let (sheet, r1, c1, r2, c2) = origin.rect()?;
        if (r1, c1) != (r2, c2) {
            return None;
        }
        let at = (u32::try_from(r1).ok()?, u32::try_from(c1).ok()?);
        let wb = self.wb;
        let cell = wb.sheets.get(sheet)?.get_view(at.0, at.1)?;
        let formula = cell.formula_cow()?;
        if !may_show_image(&formula, &cell.value_cow(), true) {
            return None;
        }
        let target = crate::cell_images::parse_image_formula(wb, sheet, at, &formula)?;
        // The other cell has its own position and sees none of this formula's LET names.
        let prev = (self.cur, self.cur_sheet, self.ref_offset);
        let env = (std::mem::take(&mut self.env_stack), std::mem::take(&mut self.env_extra));
        (self.cur, self.cur_sheet, self.ref_offset) = (at, sheet, (0, 0));
        let out = stacker::maybe_grow(256 * 1024, 2 * 1024 * 1024, || {
            self.image_spec(&target, sheet, &mut Bound::new(), hops)
        });
        (self.cur, self.cur_sheet, self.ref_offset) = prev;
        (self.env_stack, self.env_extra) = env;
        out
    }

    /// `VLOOKUP`, `HLOOKUP` and `LOOKUP` return a value, not a reference. The equivalent `INDEX`
    /// says which cell the value came from.
    fn lookup_as_index(&mut self, id: FuncId, args: &[Node], si: usize) -> Option<Node> {
        let func = |id, args| Node::Func(FuncName::from_id(id), args);
        let number = |n: usize| Node::Number(n as f64);
        let line = |table: &Node, n: usize| {
            let (row, col) = if id == FuncId::VLookup { (0, n) } else { (n, 0) };
            func(FuncId::Index, vec![table.clone(), number(row), number(col)])
        };
        let (key, keys, results, approximate) = match (id, args) {
            (FuncId::Lookup, [key, keys, results]) => (key, keys.clone(), results.clone(), true),
            (FuncId::VLookup | FuncId::HLookup, [key, table, nth, rest @ ..]) if rest.len() <= 1 => {
                let nth = self.image_operand(nth, si)?.to_number().ok()?.trunc();
                if !(1.0..=1_048_576.0).contains(&nth) {
                    return None;
                }
                let nth = nth as usize;
                let approximate = match rest.first() {
                    Some(n) => self.image_condition(n, si)?,
                    None => true,
                };
                match table {
                    // `IF({1,0},B:B,A:A)` and `CHOOSE({1,2},B:B,A:A)` put the key column first.
                    Node::Func(f, parts) if id == FuncId::VLookup && is_column_swap(f.id(), parts) => {
                        (key, parts[1].clone(), parts.get(nth)?.clone(), approximate)
                    }
                    _ => (key, line(table, 1), line(table, nth), approximate),
                }
            }
            _ => return None,
        };
        let found = func(FuncId::Match, vec![key.clone(), keys, number(usize::from(approximate))]);
        Some(func(FuncId::Index, vec![results, found]))
    }

    /// A single value. A larger array yields several results, so the cell shows no one picture.
    fn image_operand(&mut self, node: &Node, si: usize) -> Option<FValue> {
        let value = self.eval_node(node, si);
        let many = matches!(&value, FValue::Array(a) if a.rows > 1 || a.cols > 1);
        (!many).then(|| value.scalar())
    }

    fn image_condition(&mut self, node: &Node, si: usize) -> Option<bool> {
        self.image_operand(node, si)?.to_bool().ok()
    }
}

/// `IF({1,0},keys,results)` or `CHOOSE({1,2},keys,results)`.
fn is_column_swap(id: FuncId, parts: &[Node]) -> bool {
    let order = match (id, parts) {
        (FuncId::If, [Node::Array(1, 2, order), _, _]) => (order, [1.0, 0.0]),
        (FuncId::Choose, [Node::Array(1, 2, order), _, _]) => (order, [1.0, 2.0]),
        _ => return false,
    };
    order.0.iter().zip(order.1).all(|(v, want)| matches!(v, crate::Value::Number(n) if *n == want))
}
