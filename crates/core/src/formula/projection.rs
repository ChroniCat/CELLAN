//! Source-column proof for retaining a formula in a projected record.
use super::{FuncId, Node, RefExpr, parse, sumif_amount_range};
use crate::model::{CellRef, Sheet, col_label};

/// One witness displayed before the user authorizes value-only replacement.
/// The source workbook is not retained by this notice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotExample {
    pub address: String,
    pub expression: String,
    pub missing: Option<String>,
}

impl SnapshotExample {
    pub(crate) fn row(sheet: &Sheet, at: CellRef, text: &str, missing: Option<u32>) -> Self {
        let cell = |c| format!("{}{}", col_label(c), at.row + 1);
        Self {
            address: format!("{}!{}", sheet.name, cell(at.col)),
            expression: text.to_owned(),
            missing: missing.map(cell),
        }
    }
}

/// Row numbers are translated. Sheet split keeps column numbers, payslips pack sorted columns.
#[derive(Clone, Copy)]
pub(crate) enum ProjectedColumns<'a> {
    Span(u32, u32),
    Selected(&'a [u32]),
}

impl ProjectedColumns<'_> {
    // Report the first missing column without walking the entire span.
    fn covers(self, a: i64, b: i64) -> Result<(), Option<u32>> {
        let (Ok(lo), Ok(hi)) = (u32::try_from(a.min(b)), u32::try_from(a.max(b))) else {
            return Err(None);
        };
        match self {
            Self::Span(start, end) if start <= lo && hi <= end => Ok(()),
            Self::Span(start, end) => Err(Some(if lo < start || lo > end { lo } else { end + 1 })),
            Self::Selected(cols) => {
                let left = cols.partition_point(|&v| v < lo);
                let right = cols.partition_point(|&v| v <= hi);
                if right - left == (hi - lo) as usize + 1 {
                    return Ok(());
                }
                // After the first gap every remaining column exceeds its packed position.
                let (mut i, mut j) = (left, right);
                while i < j {
                    let mid = (i + j) / 2;
                    if cols[mid] == lo + (mid - left) as u32 {
                        i = mid + 1;
                    } else {
                        j = mid;
                    }
                }
                Err(Some(lo + (i - left) as u32))
            }
        }
    }

    pub(crate) fn can_keep(self, src: &str, row: u32) -> bool {
        self.check(src, row).is_ok()
    }

    /// An error with no column means the expression is not a movable row-local calculation.
    pub(crate) fn check(self, src: &str, row: u32) -> Result<(), Option<u32>> {
        let node = parse(src.trim_start_matches('=')).map_err(|_| None)?;
        self.check_node(&node, row)
    }

    fn check_node(self, node: &Node, row: u32) -> Result<(), Option<u32>> {
        let local = |r: &RefExpr| {
            r.book.is_none() && r.sheet.is_none() && r.sheet2.is_none()
                && !r.row_abs && r.row == i64::from(row)
        };
        let check = |arg: &Node| self.check_node(arg, row);
        match node {
            Node::Ref(r) if local(r) => self.covers(r.col, r.col),
            Node::Range(a, b) if local(a) && local(b) => self.covers(a.col, b.col),
            Node::Func(name, args) => {
                if matches!(name.as_str(),
                    "INDIRECT" | "OFFSET" | "ROW" | "CELL" | "SHEET" | "SHEETS"
                        | "FORMULATEXT" | "ISFORMULA" | "GETPIVOTDATA"
                ) || (name.as_str() == "COLUMN" && matches!(self, Self::Selected(_))) {
                    return Err(None);
                }
                args.iter().try_for_each(check)?;
                if args.len() == 3 && matches!(name.id(), FuncId::SumIf | FuncId::AverageIf) {
                    check(&sumif_amount_range(args).ok_or(None)?)?;
                }
                Ok(())
            }
            Node::Union(args) => args.iter().try_for_each(check),
            Node::Unary(_, x) | Node::Percent(x) | Node::Implicit(x) => check(x),
            Node::Binary(_, l, r) | Node::Intersect(l, r) => {
                check(l)?;
                check(r)
            }
            Node::Ref(_) | Node::Range(..) | Node::Name(_) | Node::ScopedName { .. }
            | Node::Spill(_) | Node::DynRange(..) => Err(None),
            Node::Empty | Node::Number(_) | Node::Text(_) | Node::Bool(_) | Node::Err(_)
            | Node::Array(..) => Ok(()),
        }
    }
}
