//! Which picture a formula shows: an image function, or the image function that a
//! branch such as `IF` or `IFERROR` selects.

use super::{Calc, ErrKind, FValue, FuncId, Node};
use crate::cell_images::{ImageSpec, spec_from_args};

/// `LET` names in scope, with the picture each one stands for.
type Bound = Vec<(String, Option<ImageSpec>)>;

impl Calc<'_> {
    /// The picture shown by `node` in the cell `at`, or `None` when its result is not a picture.
    pub fn image_spec_at(&mut self, node: &Node, si: usize, at: (u32, u32)) -> Option<ImageSpec> {
        let prev = (self.cur, self.cur_sheet);
        (self.cur, self.cur_sheet) = (at, si);
        let out = self.image_spec(node, si, &mut Bound::new());
        (self.cur, self.cur_sheet) = prev;
        out
    }

    fn image_spec(&mut self, node: &Node, si: usize, bound: &mut Bound) -> Option<ImageSpec> {
        let (name, args) = match node {
            Node::Unary(false, inner) | Node::Implicit(inner) => {
                return self.image_spec(inner, si, bound);
            }
            Node::Name(n) => {
                return bound.iter().rev().find(|(b, _)| b.eq_ignore_ascii_case(n))?.1.clone();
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
            (FuncId::Single, [arg]) => self.image_spec(arg, si, bound),
            (FuncId::If, [cond, yes, rest @ ..]) if rest.len() <= 1 => {
                let picked = if self.image_condition(cond, si)? { Some(yes) } else { rest.first() };
                self.image_spec(picked?, si, bound)
            }
            (id @ (FuncId::IfError | FuncId::IfNa), [value, fallback]) => {
                let failed = match self.eval_node(value, si).scalar() {
                    FValue::Error(e) => id == FuncId::IfError || e == ErrKind::Na,
                    _ => false,
                };
                self.image_spec(if failed { fallback } else { value }, si, bound)
            }
            (FuncId::Ifs, pairs) => {
                for pair in pairs.chunks_exact(2) {
                    if self.image_condition(&pair[0], si)? {
                        return self.image_spec(&pair[1], si, bound);
                    }
                }
                None
            }
            (FuncId::Choose, [index, choices @ ..]) => {
                let n = self.image_operand(index, si)?.to_number().ok()?.trunc();
                (n >= 1.0 && n <= choices.len() as f64)
                    .then(|| self.image_spec(&choices[n as usize - 1], si, bound))?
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
                        return self.image_spec(&pair[1], si, bound);
                    }
                }
                self.image_spec(default?, si, bound)
            }
            (FuncId::Let, [pairs @ .., body]) if !pairs.is_empty() && pairs.len() % 2 == 0 => {
                let depth = bound.len();
                self.push_let_frame();
                let named = pairs.chunks_exact(2).all(|pair| {
                    let Node::Name(name) = &pair[0] else { return false };
                    let image = self.image_spec(&pair[1], si, bound);
                    self.bind_let_value(name, &pair[1], si);
                    bound.push((name.clone(), image));
                    true
                });
                let out = if named { self.image_spec(body, si, bound) } else { None };
                self.pop_let_frame();
                bound.truncate(depth);
                out
            }
            _ => None,
        }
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
