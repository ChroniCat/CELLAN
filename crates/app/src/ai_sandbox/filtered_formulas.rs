//! Formula relocation for non-contiguous, possibly reordered, single-sheet exports.
use sheetcore::formula::{Node, RefExpr, parse};
use std::collections::HashMap;

pub(super) struct ExportRows<'a> {
    sheet: &'a str,
    dest: &'a HashMap<u32, u32>,
    sorted_source: Vec<u32>,
    corresponding_dest: Vec<u32>,
    /// Last source row of each uninterrupted, ordered run, keyed by destination row.
    run_end: Vec<u32>,
}

impl<'a> ExportRows<'a> {
    pub(super) fn new(sheet: &'a str, rows: &[u32], dest: &'a HashMap<u32, u32>) -> Self {
        let mut sorted_source = rows.to_vec();
        sorted_source.sort_unstable();
        let corresponding_dest = sorted_source.iter().map(|r| dest[r]).collect();
        let mut run_end = rows.to_vec();
        for i in (1..rows.len()).rev() {
            if rows[i - 1] + 1 == rows[i] {
                run_end[i - 1] = run_end[i];
            }
        }
        Self {
            sheet,
            dest,
            sorted_source,
            corresponding_dest,
            run_end,
        }
    }

    pub(super) fn keeps_output(
        &self,
        source: &sheetcore::Sheet,
        at: sheetcore::CellRef,
        extent: (u32, u32),
    ) -> bool {
        let (h, w) = extent;
        if h == 0 || w == 0 { return false; }
        let Some(&dest) = self.dest.get(&at.row) else { return false };
        let Some(last) = at.row.checked_add(h - 1) else { return false };
        let Some(end) = at.col.checked_add(w - 1) else { return false };
        if self.run_end[dest as usize] < last || end >= sheetcore::sync::MAX_COLS {
            return false;
        }
        !source.has_pending_spill_invalidation()
            || !source
                .iter_rect_views((at.row, at.col, last, end))
                .any(|(cell, _)| cell != at && !source.spilled.contains(&cell))
    }

    fn map_ref(&self, r: &mut RefExpr) -> Option<()> {
        if r.book.is_some()
            || r.sheet2.is_some()
            || r.sheet
                .as_deref()
                .is_some_and(|s| !s.eq_ignore_ascii_case(self.sheet))
        {
            return None;
        }
        r.row = i64::from(*self.dest.get(&u32::try_from(r.row).ok()?)?);
        Some(())
    }

    // Preserve the formula only if every referenced area survives as one ordered rectangle.
    // Comparing the mapped AST with the rewritten text also covers unusual quoting and syntax
    // that the clipboard's token rewriter might otherwise leave untouched.
    fn map_node(&self, node: &mut Node) -> Option<()> {
        match node {
            Node::Ref(r) => self.map_ref(r)?,
            Node::Range(a, b) => {
                let lo = u32::try_from(a.row.min(b.row)).ok()?;
                let hi = u32::try_from(a.row.max(b.row)).ok()?;
                if self.run_end[*self.dest.get(&lo)? as usize] < hi {
                    return None;
                }
                self.map_ref(a)?;
                self.map_ref(b)?;
            }
            Node::Func(name, args) => {
                if matches!(
                    name.as_str(),
                    "INDIRECT" | "OFFSET" | "ROW" | "SHEET" | "SHEETS" | "ISFORMULA"
                        | "FORMULATEXT" | "SUBTOTAL" | "AGGREGATE"
                ) {
                    return None;
                }
                // A short third argument can implicitly extend below its written range.
                // Only keep explicit, equally tall ranges when rows have been filtered.
                if matches!(name.as_str(), "SUMIF" | "AVERAGEIF") && args.len() == 3 {
                    let height = |arg: &Node| match arg {
                        Node::Ref(_) => Some(1),
                        Node::Range(a, b) => Some(a.row.abs_diff(b.row) + 1),
                        _ => None,
                    };
                    if height(&args[0])? != height(&args[2])? {
                        return None;
                    }
                }
                for arg in args {
                    self.map_node(arg)?;
                }
            }
            Node::Union(args) => {
                for arg in args {
                    self.map_node(arg)?;
                }
            }
            Node::Unary(_, x) | Node::Percent(x) | Node::Implicit(x) => self.map_node(x)?,
            Node::Binary(_, l, r) | Node::Intersect(l, r) => {
                self.map_node(l)?;
                self.map_node(r)?;
            }
            Node::Name(_) | Node::ScopedName { .. } | Node::Spill(_) | Node::DynRange(..) => {
                return None;
            }
            Node::Empty
            | Node::Number(_)
            | Node::Text(_)
            | Node::Bool(_)
            | Node::Err(_)
            | Node::Array(..) => {}
        }
        Some(())
    }

    pub(super) fn rewrite(&self, src: &str) -> Option<String> {
        let mut expected = parse(src.trim_start_matches('=')).ok()?;
        self.map_node(&mut expected)?;
        let formula = sheetcore::refs::relocate_mapped_rows(
            src,
            self.sheet,
            self.sheet,
            (0, 0, 1_048_575, 16_383),
            self.sheet,
            0,
            0,
            Some(&self.sorted_source),
            Some(&self.corresponding_dest),
            true,
            false,
        );
        (parse(formula.trim_start_matches('=')).ok()? == expected).then_some(formula)
    }
}

impl ExportRows<'_> {
    // A cached value can hide a lost pivot definition or the source of a
    // shifted criterion. Report that loss before creating the destination.
    pub(super) fn unsupported_dependency(
        &self, sheet: &sheetcore::Sheet, formula: &str,
    ) -> Option<&'static str> {
        if !formula.as_bytes().contains(&b'(')
            || !formula.as_bytes().iter().any(|b| matches!(*b,b'D'|b'd')) { return None; }
        let tree = parse(formula.trim_start_matches('=')).ok()?;
        self.dependency_gap(sheet,&tree)
    }

    fn dependency_gap(&self, sheet: &sheetcore::Sheet, n: &Node) -> Option<&'static str> {
        match n {
            Node::Func(f,args) => {
                if f.as_str()=="GETPIVOTDATA" {
                    return Some("筛选副本不包含 GETPIVOTDATA 所需的数据透视定义");
                }
                if sheetcore::formula::extra::is_database_function(f.as_str())
                    && !self.database_rows_intact(sheet,args)
                {
                    return Some("数据库函数的逐条条件引用无法随筛选行一起迁移");
                }
                args.iter().find_map(|arg| self.dependency_gap(sheet,arg))
            }
            Node::Union(args) => args.iter().find_map(|arg| self.dependency_gap(sheet,arg)),
            Node::Unary(_,x) | Node::Percent(x) | Node::Implicit(x) => self.dependency_gap(sheet,x),
            Node::Binary(_,l,r) | Node::Intersect(l,r) | Node::DynRange(l,r) =>
                self.dependency_gap(sheet,l).or_else(||self.dependency_gap(sheet,r)),
            _ => None,
        }
    }

    fn database_rows_intact(&self, sheet: &sheetcore::Sheet, args: &[Node]) -> bool {
        let Some(Node::Range(a,b))=args.first() else { return false };
        // The first row is the heading. Each relative operand of a formula
        // criterion is displaced by at most (number of records - 1).
        let Ok(shift)=u32::try_from(a.row.abs_diff(b.row).saturating_sub(1)) else { return false };
        let Some(Node::Range(first,last))=args.last() else { return false };
        let (Ok(r), Ok(c), Ok(end), Ok(right)) = (
            u32::try_from(first.row), u32::try_from(first.col),
            u32::try_from(last.row), u32::try_from(last.col),
        ) else { return false };
        if r >= end || c > right || end >= sheetcore::sync::MAX_ROWS || right >= sheetcore::sync::MAX_COLS {
            return false;
        }
        let rows = end-r;
        if rows.saturating_mul(right-c+1) > 4096 { return false; }
        let mut budget=4096usize;
        for (_,v) in sheet.iter_rect_views((r+1,c,end,right)) {
            let Some(f)=v.formula_ref() else { continue };
            let text=f.as_cow();
            let Some(left)=budget.checked_sub(text.len()) else { return false };
            budget=left;
            let Ok(node)=parse(text.trim_start_matches('=')) else { return false };
            if !self.criterion_maps(&node,shift) { return false; }
        }
        true
    }

    fn criterion_maps(&self, value: &Node, shift: u32) -> bool {
        let maps = |a:&RefExpr| {
            let Ok(r)=u32::try_from(a.row) else { return false };
            if a.book.is_some() || a.sheet2.is_some() ||
                a.sheet.as_deref().is_some_and(|s| !s.eq_ignore_ascii_case(self.sheet)) {
                return false;
            }
            let Some(&dest)=self.dest.get(&r) else { return false };
            a.row_abs || r.checked_add(shift).is_some_and(|end| self.run_end[dest as usize] >= end)
        };
        match value {
            Node::Ref(a)=>maps(a),
            Node::Range(a,b)=>maps(a) && maps(b) &&
                u32::try_from(a.row.min(b.row)).ok().and_then(|r|self.dest.get(&r))
                    .is_some_and(|&i| i64::from(self.run_end[i as usize])>=a.row.max(b.row)),
            Node::Unary(_,a)|Node::Percent(a)|Node::Implicit(a)=>self.criterion_maps(a,shift),
            Node::Binary(_,a,b)=>self.criterion_maps(a,shift) && self.criterion_maps(b,shift),
            Node::Func(f,args) if matches!(f.as_str(),"AND"|"OR"|"IF"|"NOT"|"ISNUMBER"|"SUM"|"ABS") =>
                args.iter().all(|v|self.criterion_maps(v,shift)),
            Node::Number(_)|Node::Text(_)|Node::Empty|Node::Bool(_)|Node::Err(_)=>true,
            _=>false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtered_export_maps_absolute_mixed_and_qualified_references_once() {
        let rows = [0, 8, 4, 5];
        let dest = rows
            .iter()
            .enumerate()
            .map(|(i, &r)| (r, i as u32))
            .collect();
        let map = ExportRows::new("Dept A", &rows, &dest);
        assert_eq!(
            map.rewrite("=SUM($B5:C$6)+'Dept A'!$D$9+$E$1+LEN(\"A5\")")
                .as_deref(),
            Some("=SUM($B3:C$4)+'Dept A'!$D$2+$E$1+LEN(\"A5\")")
        );
        assert_eq!(map.rewrite("=C9+C5").as_deref(), Some("=C2+C3"));
        assert_eq!(
            map.rewrite("=SUMIF(A5:A6,1,B5:B6)").as_deref(),
            Some("=SUMIF(A3:A4,1,B3:B4)")
        );
        for unsupported in [
            "=SUMIF(A5:A6,1,B9)",
            "=AVERAGEIF(A5:A6,1,B9)",
            "=FORMULATEXT(A5)",
            "=ISFORMULA(B9)",
            "=SUBTOTAL(109,A5:A6)",
            "=AGGREGATE(9,5,A5:A6)",
            "=SUM(C5:C9)",
            "=C4",
            "=Other!C5",
            "=INDIRECT(\"C5\")",
            "=TaxRate*D5",
        ] {
            assert!(map.rewrite(unsupported).is_none(), "{unsupported}");
        }
    }
}
