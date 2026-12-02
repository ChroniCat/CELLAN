use crate::model::col_label;

type Rect = (u32, u32, u32, u32);

/// Relocate references for the Move PivotTable command, including WPS's treatment
/// of references that extend beyond an edge or point into the overwritten destination.
pub fn relocate_pivot_report(
    formula: &str,
    own_sheet: &str,
    src_sheet: &str,
    source: Rect,
    dst_sheet: &str,
    dr: i64,
    dc: i64,
    formula_moves: bool,
    qualify: bool,
) -> String {
    let source = ordered(source);
    let movement = Geometry::new(source, dr, dc, src_sheet.eq_ignore_ascii_case(dst_sheet));
    super::relocate_cut_references(
        formula,
        own_sheet,
        src_sheet,
        source,
        dst_sheet,
        dr,
        dc,
        None,
        None,
        formula_moves,
        qualify,
        movement.as_ref(),
    )
}

fn ordered((r, c, rr, cc): Rect) -> Rect {
    (r.min(rr), c.min(cc), r.max(rr), c.max(cc))
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

fn contains(a: Rect, b: Rect) -> bool {
    a.0 <= b.0 && a.1 <= b.1 && a.2 >= b.2 && a.3 >= b.3
}

pub(super) struct Geometry {
    source: Rect,
    destination: Rect,
    // On different sheets the remaining part of a reference stays on its original sheet.
    offset: Option<(i64, i64)>,
}

impl Geometry {
    fn new(source: Rect, dr: i64, dc: i64, same_sheet: bool) -> Option<Self> {
        let translated = |n: u32, step: i64| i64::from(n).checked_add(step)?.try_into().ok();
        Some(Self {
            source,
            destination: (
                translated(source.0, dr)?,
                translated(source.1, dc)?,
                translated(source.2, dr)?,
                translated(source.3, dc)?,
            ),
            offset: same_sheet.then_some((dr, dc)),
        })
    }

    pub(super) fn overwrites(&self, row: u32, col: u32) -> bool {
        contains(self.destination, (row, col, row, col))
    }

    /// The shared cut scanner already handled fully moved ranges and owns the sheet qualifier.
    pub(super) fn remaining_range(
        &self,
        on_source: bool,
        on_destination: bool,
        input: Rect,
        absolute: (bool, bool, bool, bool),
    ) -> Option<String> {
        let range = ordered(input);
        // WPS retains whole-row/column references, including the explicit A1 spelling.
        if range.0 == 0 && range.2 == crate::sync::MAX_ROWS - 1
            || range.1 == 0 && range.3 == crate::sync::MAX_COLS - 1
        {
            return None;
        }
        let new = if on_source && overlaps(self.source, range) {
            // Source references take precedence when the two report rectangles overlap.
            adjusted_edge(range, self.source, self.offset, false)?
        } else if on_destination && overlaps(self.destination, range) {
            if contains(self.destination, range) {
                return Some("#REF!".to_owned());
            }
            adjusted_edge(range, self.destination, None, true)?
        } else {
            return None;
        };
        if new == range {
            return None;
        }
        let (r, rr) = if input.0 <= input.2 {
            (new.0, new.2)
        } else {
            (new.2, new.0)
        };
        let (c, cc) = if input.1 <= input.3 {
            (new.1, new.3)
        } else {
            (new.3, new.1)
        };
        let addr = |row, col, abs_col, abs_row| {
            format!(
                "{}{}{}{}",
                if abs_col { "$" } else { "" },
                col_label(col),
                if abs_row { "$" } else { "" },
                row + 1,
            )
        };
        Some(format!(
            "{}:{}",
            addr(r, c, absolute.0, absolute.1),
            addr(rr, cc, absolute.2, absolute.3)
        ))
    }
}

fn adjusted_edge(
    range: Rect,
    block: Rect,
    offset: Option<(i64, i64)>,
    destination: bool,
) -> Option<Rect> {
    let (dr, dc) = offset.unzip();
    if range.1 >= block.1 && range.3 <= block.3 && dc.unwrap_or(0) == 0 {
        let (lo, hi) = adjusted_span(range.0, range.2, block.0, block.2, dr, destination)?;
        Some((lo, range.1, hi, range.3))
    } else if range.0 >= block.0 && range.2 <= block.2 && dr.unwrap_or(0) == 0 {
        let (lo, hi) = adjusted_span(range.1, range.3, block.1, block.3, dc, destination)?;
        Some((range.0, lo, range.2, hi))
    } else {
        None
    }
}

/// A straight edge can leave one continuous rectangular reference. Corner intersections,
/// holes and ranges extending past both ends keep their original address in WPS.
fn adjusted_span(
    lo: u32,
    hi: u32,
    block_lo: u32,
    block_hi: u32,
    offset: Option<i64>,
    destination: bool,
) -> Option<(u32, u32)> {
    let trailing = lo < block_lo && hi >= block_lo && hi <= block_hi;
    let leading = lo >= block_lo && lo <= block_hi && hi > block_hi;
    // A pre-existing destination reference spanning the entire width/height also survives.
    if !(trailing || leading) || destination && lo <= block_lo && hi >= block_hi {
        return None;
    }
    let (fixed, moving) = if trailing {
        ((lo, block_lo - 1), (block_lo, hi))
    } else {
        ((block_hi + 1, hi), (lo, block_hi))
    };
    let Some(step) = offset else {
        return Some(fixed);
    };
    let start = i64::from(moving.0) + step;
    let end = i64::from(moving.1) + step;
    if trailing && end < i64::from(fixed.0) || leading && start > i64::from(fixed.1) {
        // The moved part crossed the whole fixed part; WPS keeps the original address.
        return None;
    }
    Some((
        fixed.0.min(start.try_into().ok()?),
        fixed.1.max(end.try_into().ok()?),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORT: Rect = (9, 7, 14, 11); // H10:L15

    fn moved(formula: &str, sheet: &str, dr: i64, dc: i64) -> String {
        relocate_pivot_report(formula, "Watch", "Old", REPORT, sheet, dr, dc, false, false)
    }

    #[test]
    fn cross_sheet_partial_ranges_match_wps_source_and_overwritten_destination() {
        for (from, to) in [
            ("Old!$H$10:$L15", "New!$M$24:$Q29"),
            ("Old!H8:L11", "Old!H8:L9"),
            ("Old!I14:K17", "Old!I16:K17"),
            ("Old!F10:I15", "Old!F10:G15"),
            ("Old!K11:N14", "Old!M11:N14"),
            ("Old!I15:I16", "Old!I16:I16"),
            ("Old!F8:I11", "Old!F8:I11"),
            ("Old!I8:K17", "Old!I8:K17"),
            ("Old!F8:N17", "Old!F8:N17"),
            ("Old!H8:L15", "Old!H8:L9"),
            ("New!M24", "New!#REF!"),
            ("New!M24:O27", "New!#REF!"),
            ("New!K24:N26", "New!K24:L26"),
            ("New!M24:R25", "New!M24:R25"),
        ] {
            assert_eq!(
                moved(&format!("=SUM({from})"), "New", 14, 5),
                format!("=SUM({to})")
            );
        }
        let untouched = r#"=IF("Old!I15:I16"="",[1]Old!I15:I16,SUM(Thr:Old!I15:I16))"#;
        assert_eq!(moved(untouched, "New", 14, 5), untouched);
        assert_eq!(
            relocate_pivot_report("=M24", "New", "Old", REPORT, "New", 14, 5, false, false),
            "=#REF!"
        );
        let whole = "=SUM(Old!A:A,Old!1:1,Old!A1:A1048576,Old!A2:XFD2)";
        assert_eq!(
            relocate_pivot_report(
                whole,
                "Watch",
                "Old",
                (0, 0, 3, 1),
                "New",
                0,
                0,
                false,
                false
            ),
            whole
        );
    }

    #[test]
    fn same_sheet_partial_ranges_follow_aligned_edges_and_leave_diagonal_areas_in_place() {
        for (from, dr, dc, to) in [
            ("H8:L11", 1, 0, "H8:L12"),
            ("H14:L17", 1, 0, "H15:L17"),
            ("H14:L17", 3, 0, "H16:L18"),
            ("H14:L17", 4, 0, "H14:L17"),
            ("H8:L11", -3, 0, "H7:L9"),
            ("H8:L11", 14, 0, "H8:L25"),
            ("F10:I15", 0, 3, "F10:L15"),
            ("K10:N15", 0, 3, "M10:O15"),
            ("F8:I11", 1, 1, "F8:I11"),
            ("I8:K11", 1, 1, "I8:K11"),
            ("M24:O27", 14, 5, "#REF!"),
            ("K24:N26", 14, 5, "K24:L26"),
            ("I11:K14", 1, 1, "J12:L15"),
        ] {
            assert_eq!(
                moved(&format!("=SUM(Old!{from})"), "Old", dr, dc),
                format!("=SUM(Old!{to})")
            );
        }
        // Ordinary cut callers retain their established handling of both types of reference.
        let cut = "=SUM(Old!I15:I16,New!M24:O27)";
        assert_eq!(
            super::super::relocate_moved_rect(cut, "Watch", "Old", REPORT, "New", 14, 5),
            cut
        );
    }
}
