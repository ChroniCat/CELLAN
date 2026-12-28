//! Data validation needs the source rectangle, never a materialized OFFSET array.
use super::{
    Calc, ErrKind, FValue, FuncId, NameScope, Node, RangeKey, SharedCalcCaches, TlsCtxGuard, Workbook,
    compile_at, deps, functions::EvalCtx,
};

impl Calc<'_> {
    /// Shared by formula reference resolution and validation. Zero height/width
    /// is an empty list for validation and a #REF! for formulas.
    pub(super) fn resolve_offset_rect(
        &mut self,
        fargs: &[Node],
        si: usize,
    ) -> Result<Option<RangeKey>, ErrKind> {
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
            return Ok(None);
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
        Ok(Some((idx, r1, c1, r2, c2)))
    }
}

/// A read-only validation pass shares the workbook's formula indexes across
/// targets. Keep the date/clock context active only while resolving a source.
pub(crate) struct ListPass<'a> {
    pub(crate) wb: &'a Workbook,
    ctx: Option<EvalCtx>,
    shared: Option<Box<SharedCalcCaches>>,
}

impl<'a> ListPass<'a> {
    pub(crate) fn new(wb: &'a Workbook) -> Self {
        Self { wb, ctx: None, shared: None }
    }

    /// A rule is an overlay on the workbook's current values. A nested OFFSET
    /// in IF/CHOOSE must see exactly the same formula caches as a direct one.
    fn evaluator(
        &mut self,
        si: usize,
        scope: NameScope,
        at: (u32, u32),
    ) -> (Calc<'_>, TlsCtxGuard) {
        // A dropdown or a fixed list has one query and needs no shared cache.
        // Repeated lookups in a circle pass should not rebuild all defined names.
        let ctx = if let Some(ctx) = self.ctx {
            self.shared.get_or_insert_with(Box::default);
            ctx
        } else {
            let ctx = EvalCtx::from_workbook(self.wb);
            self.ctx = Some(ctx);
            ctx
        };
        let guard = TlsCtxGuard::enter(ctx);
        let mut calc = Calc::new_worker(self.wb, ctx, None, self.shared.as_deref());
        calc.cur = at;
        calc.cur_sheet = si;
        calc.name_scope = scope;
        calc.use_cached_cells = true;
        (calc, guard)
    }

    /// The caller recognizes dynamic reference functions and shifts the rule.
    /// Resolve the reference here without materializing its rows as an array.
    pub(crate) fn validation_reference(
        &mut self,
        si: usize,
        scope: NameScope,
        at: (u32, u32),
        formula: &str,
        delta: (u32, u32),
    ) -> Result<Option<deps::Rect>, ErrKind> {
        let node = compile_at(formula, at.0, at.1)?;
        let (mut calc, _guard) = self.evaluator(si, scope, at);
        // Only inner names have not been shifted by the rule's caller.
        calc.definition_delta = delta;
        let (sheet, r1, c1, r2, c2) = match node.as_ref() {
            Node::Func(f, args) if f.id() == FuncId::Offset && args.len() >= 3 => {
                let Some(rect) = calc.resolve_offset_rect(args, si)? else {
                    return Ok(None);
                };
                rect
            }
            _ => calc.resolve_node_rect(&node, si)?,
        };
        Ok(Some(deps::Rect { sheet, r1, c1, r2, c2 }))
    }

    /// Exported multiselect lists may also use array expressions such as
    /// FILTER with a separate condition. Keep that fallback read-only too.
    pub(crate) fn portable_values(&mut self, si: usize, at: (u32, u32), formula: &str) -> FValue {
        let raw = formula.strip_prefix('=').unwrap_or(formula);
        let expanded = crate::table::expand_structured(self.wb, si, raw);
        match compile_at(expanded.as_deref().unwrap_or(raw), at.0, at.1) {
            Ok(node) => {
                let (mut calc, _guard) = self.evaluator(si, NameScope::Cell, at);
                calc.eval_node(&node, si)
            }
            Err(e) => FValue::Error(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn dynamic_list_pass_shares_indexes_without_reusing_target_coordinates() {
        let mut wb = Workbook::new_blank();
        wb.names.push(("SourceCell".into(), None, "=$A1".into()));
        for i in 0..32 {
            wb.names.push((format!("Other_{i}"), None, "=$B$1".into()));
        }
        let mut pass = ListPass::new(&wb);
        let resolve = |pass: &mut ListPass<'_>, row| {
            let rect = pass.validation_reference(
                0, NameScope::Cell, (row, 2), "IF(1,OFFSET(SourceCell,0,0),$A$1)", (row - 1, 0),
            ).unwrap().unwrap();
            assert_eq!((rect.r1, rect.r2), (i64::from(row - 1), i64::from(row - 1)));
        };
        resolve(&mut pass, 1);
        assert!(pass.shared.is_none(), "opening a single dropdown needs no shared indexes");
        resolve(&mut pass, 2);
        let cache = pass.shared.as_ref().unwrap();
        let names = cache.name_index.get().unwrap().clone().unwrap();
        let ranges = cache.static_name_ranges.get().unwrap().clone();
        for row in [3, 4, 1024, 2] {
            resolve(&mut pass, row);
        }
        let cache = pass.shared.as_ref().unwrap();
        assert!(Arc::ptr_eq(&names, cache.name_index.get().unwrap().as_ref().unwrap()));
        assert!(Arc::ptr_eq(&ranges, cache.static_name_ranges.get().unwrap()));
    }
}
