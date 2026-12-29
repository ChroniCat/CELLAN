//! Value metadata travels with authored cells. The integer names one slot in an
//! already verified common package. This module does not transfer media.
use super::*;

pub(super) type Binding = ShiftPoint<Option<u32>>;

pub(super) fn inside((r1, c1, r2, c2): Rect, r: u32, c: u32) -> bool {
    (r1..=r2).contains(&r) && (c1..=c2).contains(&c)
}

fn bindable(sh: &Sheet, k: CellRef) -> bool {
    !sh.spilled.contains(&k)
        && sh.formula_of(k.row, k.col).is_none()
        && matches!(sh.value_ref(k.row, k.col).as_ref(), crate::Value::Error(_))
}

// Exactly the changed keys, plus the untouched bindings in a guarded ray or
// sorted range. A retained binding participates in CAS only, not in a write.
pub(super) fn between(a: &Sheet, b: &Sheet, guard: Option<Rect>) -> Option<Vec<Binding>> {
    if guard.is_none() && a.rich_vm.ptr_eq(&b.rich_vm) {
        return Some(Vec::new());
    }
    let mut keys = BTreeSet::new();
    for &k in a.rich_vm.keys().chain(b.rich_vm.keys()) {
        let in_scope = guard.is_some_and(|rect| inside(rect, k.row, k.col));
        if in_scope || a.rich_vm.get(&k) != b.rich_vm.get(&k) {
            if guard.is_some() && !in_scope {
                return None;
            }
            keys.insert(k);
            if keys.len() > MAX_ENTRIES {
                return None;
            }
        }
    }
    let mut out = Vec::with_capacity(keys.len());
    for k in keys {
        let before = a.rich_vm.get(&k).copied();
        let after = b.rich_vm.get(&k).copied();
        if before.is_some() && !bindable(a, k) || after.is_some() && !bindable(b, k) {
            return None;
        }
        out.push(Binding {
            row: k.row,
            col: k.col,
            before,
            after,
        });
    }
    Some(out)
}

pub(super) fn valid(
    sheet: usize,
    entries: &[Binding],
    cells: &[ShiftCell],
    guard: Option<Rect>,
) -> bool {
    let carrier = |v: &ShiftValue| v.formula.is_none() && matches!(v.value, ValueWire::Error(_));
    entries.len() <= MAX_ENTRIES
        && entries
            .windows(2)
            .all(|w| (w[0].row, w[0].col) < (w[1].row, w[1].col))
        && entries.iter().all(|p| {
            if !valid_point(p.row, p.col)
                || !p.before.is_none_or(portable_native_slot)
                || !p.after.is_none_or(portable_native_slot)
                || guard.is_some_and(|rect| !inside(rect, p.row, p.col))
            {
                return false;
            }
            if p.before == p.after {
                return guard.is_some() && p.before.is_some();
            }
            cells
                .binary_search_by_key(&(sheet, p.row, p.col), |c| (c.sheet, c.row, c.col))
                .is_ok_and(|i| {
                    (p.before.is_none() || carrier(&cells[i].before))
                        && (p.after.is_none() || carrier(&cells[i].after))
                })
        })
}

// An image newly added to a formerly empty spot in the guarded area also
// invalidates the prepared operation. Do not scan the area itself.
pub(super) fn matches(sh: &Sheet, entries: &[Binding], forward: bool, guard: Option<Rect>) -> bool {
    map_matches(&sh.rich_vm, entries, forward)
        && guard.is_none_or(|rect| {
            let expected = entries
                .iter()
                .filter(|p| pick(&p.before, &p.after, !forward).is_some())
                .count();
            sh.rich_vm
                .keys()
                .filter(|k| inside(rect, k.row, k.col))
                .count()
                == expected
        })
}

pub(super) fn install(
    sh: &mut Sheet,
    entries: &[Binding],
    forward: bool,
    accepts: impl Fn(u32, u32) -> bool,
) {
    for p in entries {
        if p.before != p.after && accepts(p.row, p.col) {
            crate::undo::NoteUndoEdit::apply_vm(
                sh,
                (p.row, p.col),
                *pick(&p.before, &p.after, forward),
            );
        }
    }
}
