#![cfg(test)]
use super::*;

#[test]
fn m5p2c_646_duplicate_range_resolution_uses_exact_sheet_and_coordinates() {
    use crate::protection::ProtectedRange;
    let mut wb = Workbook::new_blank();
    let first = ProtectedRange::new("A", vec![(0, 0, 0, 0)], "");
    let second = ProtectedRange::new("A", vec![(1, 0, 1, 0)], "");
    wb.sheet_mut(0).protected_ranges = vec![first.clone(), second.clone()];
    let sh = wb.sheet(0);
    let key = second.unlock_key(&sh.protected_ranges, &sh.name);
    assert_eq!(
        wb.verify_protected_range_unlock(0, &key, ""),
        Ok(second.clone())
    );
    assert!(wb.verify_protected_range_unlock(0, "A", "").is_err());
    let mut other = crate::Sheet::new("Other");
    other.protected_ranges = vec![first.clone(), second.clone()];
    wb.sheets.push(other);
    assert!(wb.verify_protected_range_unlock(1, &key, "").is_err());
    wb.sheet_mut(0).protected_ranges[1].sqref = vec![(7, 7, 8, 8)];
    assert!(wb.verify_protected_range_unlock(0, &key, "").is_err());
    wb.sheet_mut(0).protected_ranges = vec![second.clone(), second.clone()];
    assert!(wb.verify_protected_range_unlock(0, &key, "").is_err());
    wb.sheet_mut(0).protected_ranges = vec![first.clone()];
    assert_eq!(wb.verify_protected_range_unlock(0, "A", ""), Ok(first));
    assert!(wb.verify_protected_range_unlock(0, &key, "").is_err());
}
