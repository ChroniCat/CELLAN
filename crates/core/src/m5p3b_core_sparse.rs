#![cfg(test)]

use std::cell::Cell as StdCell;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use crate::cell_shift_patch::CellShiftOverlay;
use crate::dv::{self, DataValidation, DvKind};
use crate::merges::Merges;
use crate::pic::{MediaDigest, Picture, PicturePlacement, visible_axis_cow};
use crate::refs::SharedFormulaTemplate;
use crate::sort_filter;
use crate::store::{ColSlab, PAGE_ROWS, last_merge_blocked_scan_steps_for_test};
use crate::structural::{Structural, apply_structural_wb, move_rows_wb};
use crate::textbox::AnchorEditAs;
use crate::{Cell, Sheet, Value, Workbook};

fn brute_force_blank_rects(
    sh: &Sheet,
    r1: u32,
    c1: u32,
    r2: u32,
    c2: u32,
) -> (Vec<(u32, u32, u32, u32)>, usize) {
    if r1 > r2 || c1 > c2 {
        return (Vec::new(), 0);
    }
    let has_merges = !sh.merges.is_empty();
    let mut rects: Vec<(u32, u32, u32, u32)> = Vec::new();
    let mut count = 0usize;
    for r in r1..=r2 {
        let mut run_start: Option<u32> = None;
        for c in c1..=c2 {
            let is_merge_interior = has_merges
                && sh
                    .merges
                    .at(r, c)
                    .is_some_and(|(mr1, mc1, _, _)| (r, c) != (mr1, mc1));
            let hit = !is_merge_interior
                && sh
                    .get(r, c)
                    .is_none_or(|x| x.formula.is_none() && matches!(x.value, Value::Empty));
            if hit {
                count += 1;
                if run_start.is_none() {
                    run_start = Some(c);
                }
            } else if let Some(cs) = run_start.take() {
                rects.push((r, cs, r, c - 1));
            }
        }
        if let Some(cs) = run_start {
            rects.push((r, cs, r, c2));
        }
    }
    rects.sort_unstable_by_key(|&(a, b, c, d)| (b, d, a, c));
    let mut merged: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(rects.len());
    for rect in rects {
        if let Some(last) = merged.last_mut()
            && last.1 == rect.1
            && last.3 == rect.3
            && last.2.saturating_add(1) >= rect.0
        {
            last.2 = last.2.max(rect.2);
            continue;
        }
        merged.push(rect);
    }
    merged.sort_unstable_by_key(|&(a, b, c, d)| (a, b, c, d));
    (merged, count)
}

#[test]
fn m5p3b_24_overlapping_merges_blank_scan_matches_oracle() {
    // 1. Disjoint merges plus a duplicate entry (both 2D rect and single-column cases).
    let n = 128u32;
    let mut rect_merges: Vec<(u32, u32, u32, u32)> = (0..n).map(|i| (i, 0, i, 1)).collect();
    rect_merges.push(rect_merges[0]);
    let mut sh_rect = Sheet::new("DupRect");
    sh_rect.merges = Merges::from(rect_merges);
    sh_rect.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
    sh_rect.set(5, 0, Cell { value: Value::text("x"), formula: None });
    assert_eq!(
        sh_rect.blank_rects_in_rect(0, 0, n - 1, 2),
        brute_force_blank_rects(&sh_rect, 0, 0, n - 1, 2),
        "duplicate horizontal merges must match brute-force oracle"
    );

    let mut col_merges: Vec<(u32, u32, u32, u32)> =
        (0..n).map(|i| (2 * i, 0, 2 * i + 1, 0)).collect();
    col_merges.push(col_merges[0]);
    let mut sh_col = Sheet::new("DupCol");
    sh_col.merges = Merges::from(col_merges);
    sh_col.set(2, 0, Cell { value: Value::Number(7.0), formula: None });
    assert_eq!(
        sh_col.blank_rects_in_rect(0, 0, 2 * n - 1, 0),
        brute_force_blank_rects(&sh_col, 0, 0, 2 * n - 1, 0),
        "duplicate single-column merges must match brute-force oracle"
    );

    // 2. Genuine overlapping merges: winning anchors inside a larger later merge,
    //    losing anchors inside an earlier merge, and partial clips.
    let mut sh_ov = Sheet::new("Overlap");
    let mut ov_merges: Vec<(u32, u32, u32, u32)> = Vec::new();
    // Small merges placed BEFORE a tall enclosing merge so their anchors win `merges.at`.
    for i in 0..32u32 {
        ov_merges.push((i * 2 + 1, 1, i * 2 + 2, 2));
    }
    ov_merges.push((0, 0, 70, 3));
    // Earlier merge whose interior swallows a later merge's anchor.
    ov_merges.push((80, 0, 84, 3));
    ov_merges.push((81, 1, 85, 4));
    // Identical-anchor different-extent overlap.
    ov_merges.push((90, 0, 92, 1));
    ov_merges.push((90, 0, 94, 2));
    sh_ov.merges = Merges::from(ov_merges);
    sh_ov.set(1, 1, Cell { value: Value::Number(11.0), formula: None });
    sh_ov.set(80, 0, Cell { value: Value::text("top"), formula: None });
    for c in 0..=4u32 {
        assert_eq!(
            sh_ov.blank_rects_in_rect(0, c, 96, c),
            brute_force_blank_rects(&sh_ov, 0, c, 96, c),
            "single-column overlapping merges mismatch at col={c}"
        );
    }
    for rect in [(0, 0, 96, 4), (1, 1, 70, 3), (80, 0, 95, 4)] {
        assert_eq!(
            sh_ov.blank_rects_in_rect(rect.0, rect.1, rect.2, rect.3),
            brute_force_blank_rects(&sh_ov, rect.0, rect.1, rect.2, rect.3),
            "multi-column overlapping merges mismatch for {rect:?}"
        );
    }

    // 3. Deterministic O(N log N) work-count checks at N = 512 (old code took ~N^2 = 263,169+ steps).
    let big_n = 512usize;
    let mut dup_rect: Vec<(u32, u32, u32, u32)> =
        (0..big_n as u32).map(|i| (i, 0, i, 1)).collect();
    dup_rect.push(dup_rect[0]);
    let mut sh_big_rect = Sheet::new("BigDupRect");
    sh_big_rect.merges = Merges::from(dup_rect);
    let (_, dup_rect_blanks) = sh_big_rect.blank_rects_in_rect(0, 0, big_n as u32 - 1, 1);
    assert_eq!(dup_rect_blanks, big_n);
    let steps_dup_rect = last_merge_blocked_scan_steps_for_test();
    assert!(
        steps_dup_rect <= big_n * 8,
        "duplicate rect merge blank scan exceeded O(N) work budget: steps={steps_dup_rect} for n={big_n}"
    );

    let mut dup_col: Vec<(u32, u32, u32, u32)> =
        (0..big_n as u32).map(|i| (2 * i, 0, 2 * i + 1, 0)).collect();
    dup_col.push(dup_col[0]);
    let mut sh_big_col = Sheet::new("BigDupCol");
    sh_big_col.merges = Merges::from(dup_col);
    let (_, dup_col_blanks) = sh_big_col.blank_rects_in_rect(0, 0, big_n as u32 * 2 - 1, 0);
    assert_eq!(dup_col_blanks, big_n);
    let steps_dup_col = last_merge_blocked_scan_steps_for_test();
    assert!(
        steps_dup_col <= big_n * 8,
        "duplicate col merge blank scan exceeded O(N) work budget: steps={steps_dup_col} for n={big_n}"
    );

    // Genuine non-duplicate overlap: 512 winning small merges inside 1 enclosing tall merge.
    let mut nested_rect: Vec<(u32, u32, u32, u32)> = (0..big_n as u32)
        .map(|i| (2 * i + 1, 1, 2 * i + 2, 2))
        .collect();
    nested_rect.push((0, 0, big_n as u32 * 2 + 2, 3));
    let mut sh_nested_rect = Sheet::new("NestedRect");
    sh_nested_rect.merges = Merges::from(nested_rect);
    let (_, nested_rect_blanks) =
        sh_nested_rect.blank_rects_in_rect(0, 0, big_n as u32 * 2 + 2, 3);
    assert_eq!(nested_rect_blanks, big_n + 1); // (0,0) + 512 winning anchors
    let steps_nested_rect = last_merge_blocked_scan_steps_for_test();
    assert!(
        steps_nested_rect <= big_n * 12,
        "nested overlapping rect merge blank scan exceeded O(N) work budget: steps={steps_nested_rect} for n={big_n}"
    );

    let mut nested_col: Vec<(u32, u32, u32, u32)> = (0..big_n as u32)
        .map(|i| (2 * i + 1, 0, 2 * i + 2, 0))
        .collect();
    nested_col.push((0, 0, big_n as u32 * 2 + 2, 0));
    let mut sh_nested_col = Sheet::new("NestedCol");
    sh_nested_col.merges = Merges::from(nested_col);
    let (_, nested_col_blanks) =
        sh_nested_col.blank_rects_in_rect(0, 0, big_n as u32 * 2 + 2, 0);
    assert_eq!(nested_col_blanks, big_n + 1);
    let steps_nested_col = last_merge_blocked_scan_steps_for_test();
    assert!(
        steps_nested_col <= big_n * 8,
        "nested overlapping col merge blank scan exceeded O(N) work budget: steps={steps_nested_col} for n={big_n}"
    );
}

#[test]
fn m5p3b_66_row_permute_uniform_and_mixed_styles_avoids_cell_expansion() {
    let distinct_pages = |sh: &Sheet| -> usize {
        sh.styles
            .iter_pages()
            .map(|(_, p)| Arc::as_ptr(p) as usize)
            .collect::<HashSet<_>>()
            .len()
    };

    // 1. Uniform 64-col x 4096-row sheet (16 pages sharing 1 Arc<StylePage>).
    let width = 64u32;
    let height = 4096u32;
    let mut uniform = Sheet::new("UniformPermute");
    uniform.set_style_rect(0, 0, height - 1, width - 1, 1);
    let pages_before = distinct_pages(&uniform);
    let bytes_before = uniform.styles.payload_bytes();
    assert_eq!(pages_before, 1);

    let calls = StdCell::new(0usize);
    uniform.styles.permute_band(true, 0, height, |row| {
        calls.set(calls.get() + 1);
        (row + height - 1) % height
    });

    assert!(
        calls.get() <= height as usize,
        "row permutation on {width}x{height} uniform styles expanded cell-by-cell: map called {} times",
        calls.get()
    );
    assert!(
        distinct_pages(&uniform) <= 2,
        "uniform row permutation shattered shared pages into {} distinct pages",
        distinct_pages(&uniform)
    );
    assert!(
        uniform.styles.payload_bytes() <= bytes_before.saturating_mul(2).max(4096),
        "uniform row permutation inflated style payload from {bytes_before} to {} bytes",
        uniform.styles.payload_bytes()
    );
    assert_eq!(uniform.styles.len(), (width * height) as usize);
    assert_eq!(uniform.explicit_style_of(0, 0), Some(1));
    assert_eq!(uniform.explicit_style_of(height - 1, width - 1), Some(1));

    // 2. Mixed sheet: uniform columns + sparse/explicit-zero column + partial boundary pages.
    let mut mixed = Sheet::new("MixedPermute");
    mixed.set_row_style_range(0, height - 1, 9);
    mixed.set_style_rect(0, 1, height - 1, width - 1, 1);
    // Col 0 has explicit 0, sparse non-zero entries, and partial boundary page entries.
    mixed.set_style(5, 0, 2); // untouched (< lo)
    mixed.set_style(10, 0, 0); // explicit zero inside [lo..hi)
    mixed.set_style(11, 0, 3);
    mixed.set_style(255, 0, 4);
    mixed.set_style(256, 0, 0);
    mixed.set_style(512, 0, 5);
    mixed.set_style(3999, 0, 6);
    mixed.set_style(4010, 0, 7); // untouched (>= hi)
    // Col 1 has a single-cell override inside the band.
    mixed.set_style(300, 1, 8);

    let lo = 10u32;
    let hi = 4000u32;
    let perm = |r: u32| -> u32 {
        if r < lo || r >= hi {
            r
        } else if r < lo + 100 {
            hi - 100 + (r - lo)
        } else {
            r - 100
        }
    };

    // Build expected snapshot cell-by-cell on key columns before permuting.
    let expected_col0: Vec<Option<u16>> = (0..height).map(|r| mixed.explicit_style_of(r, 0)).collect();
    let expected_col1: Vec<Option<u16>> = (0..height).map(|r| mixed.explicit_style_of(r, 1)).collect();
    let expected_col2: Vec<Option<u16>> = (0..height).map(|r| mixed.explicit_style_of(r, 2)).collect();

    let mixed_calls = StdCell::new(0usize);
    mixed.styles.permute_band(true, lo, hi, |row| {
        mixed_calls.set(mixed_calls.get() + 1);
        perm(row)
    });
    assert!(
        mixed_calls.get() <= (hi - lo) as usize,
        "mixed row permutation called map {} times for {} rows across {width} cols",
        mixed_calls.get(),
        hi - lo
    );
    for r in 0..height {
        let nr = perm(r);
        assert_eq!(
            mixed.explicit_style_of(nr, 0),
            expected_col0[r as usize],
            "col 0 mismatch for orig row {r} -> {nr}"
        );
        assert_eq!(
            mixed.explicit_style_of(nr, 1),
            expected_col1[r as usize],
            "col 1 mismatch for orig row {r} -> {nr}"
        );
        assert_eq!(
            mixed.explicit_style_of(nr, 2),
            expected_col2[r as usize],
            "col 2 mismatch for orig row {r} -> {nr}"
        );
    }

    // 3. End-to-end `move_rows_wb` roundtrip preserves styles and uniform compression.
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set_style_rect(0, 0, 1023, 15, 1);
    wb.sheet_mut(0).set_style(10, 0, 2);
    move_rows_wb(&mut wb, 0, 0, 128, 512);
    assert_eq!(wb.sheet(0).explicit_style_of(394, 0), Some(2));
    assert_eq!(wb.sheet(0).explicit_style_of(10, 0), Some(1));
    assert_eq!(wb.sheet(0).explicit_style_of(0, 15), Some(1));
}

#[test]
fn m5p3b_77_xmlss_full_col_paste_preserves_compressed_row_style_slabs() {
    let mut wb = Workbook::new_blank();
    let mut s1 = wb.styles.get(0).clone();
    s1.fill = Some([255, 230, 180]);
    let sid_row = wb.styles.intern(s1);

    let mut s2 = wb.styles.get(0).clone();
    s2.fill = Some([210, 255, 210]);
    let sid_row2 = wb.styles.intern(s2);

    let mut s3 = wb.styles.get(0).clone();
    s3.fill = Some([180, 220, 255]);
    let sid_col = wb.styles.intern(s3);

    {
        let sh = wb.sheet_mut(0);
        // 32 full 256-row pages as a single compressed row_styles span, plus a partial-page span.
        sh.set_row_style_range(0, 8191, sid_row);
        sh.set_row_style_range(9000, 9500, sid_row2);
        // Unrelated explicit style outside pasted columns [0..16) on page 0.
        sh.set_style(100, 20, sid_col);
    }

    // Paste 16 full columns:
    // - cols 0..8: default 0 (differs from sid_row and sid_row2 -> explicit 0 override needed)
    // - cols 8..12: sid_row (matches 0..=8191 -> NO explicit override; differs on 9000..=9500)
    // - cols 12..16: sid_col (differs from both sid_row and sid_row2)
    let mut col_styles: Vec<(u32, u16)> = Vec::new();
    for c in 8..12u32 {
        col_styles.push((c, sid_row));
    }
    for c in 12..16u32 {
        col_styles.push((c, sid_col));
    }

    wb.apply_xmlss_col_styles(0, 0, 16, true, None, &[], &col_styles);

    let sh = wb.sheet(0);
    // Semantic correctness across changed / unchanged / partial-page / outside intersections.
    for r in [0u32, 255, 256, 4096, 8191] {
        for c in 0..8u32 {
            assert_eq!(sh.style_of(r, c), 0, "({r},{c}) must override row style to 0");
            assert_eq!(sh.explicit_style_of(r, c), Some(0));
        }
        for c in 8..12u32 {
            assert_eq!(sh.style_of(r, c), sid_row, "({r},{c}) matches row style");
            assert_eq!(
                sh.explicit_style_of(r, c),
                None,
                "({r},{c}) must not materialize redundant override when col default == row style"
            );
        }
        for c in 12..16u32 {
            assert_eq!(sh.style_of(r, c), sid_col, "({r},{c}) must override row style to sid_col");
            assert_eq!(sh.explicit_style_of(r, c), Some(sid_col));
        }
    }
    // Gap row (no row_style) inherits col_styles with no explicit override.
    assert_eq!(sh.style_of(8500, 0), 0);
    assert_eq!(sh.explicit_style_of(8500, 0), None);
    assert_eq!(sh.style_of(8500, 8), sid_row);
    assert_eq!(sh.explicit_style_of(8500, 8), None);
    assert_eq!(sh.style_of(8500, 12), sid_col);
    assert_eq!(sh.explicit_style_of(8500, 12), None);
    // Partial-page span 9000..=9500 (differs from all three column groups).
    for r in [9000u32, 9215, 9216, 9500] {
        assert_eq!(sh.style_of(r, 0), 0);
        assert_eq!(sh.explicit_style_of(r, 0), Some(0));
        assert_eq!(sh.style_of(r, 8), sid_row);
        assert_eq!(sh.explicit_style_of(r, 8), Some(sid_row));
        assert_eq!(sh.style_of(r, 12), sid_col);
        assert_eq!(sh.explicit_style_of(r, 12), Some(sid_col));
    }
    assert_eq!(sh.style_of(8999, 8), sid_row);
    assert_eq!(sh.explicit_style_of(8999, 8), None);
    assert_eq!(sh.style_of(9501, 8), sid_row);
    assert_eq!(sh.explicit_style_of(9501, 8), None);
    // Outside pasted columns remains untouched.
    assert_eq!(sh.explicit_style_of(100, 20), Some(sid_col));
    assert_eq!(sh.style_of(500, 20), sid_row);

    // Compression invariant on interior full pages 1..=31 (31 full pages of 0..=8191):
    // must share a single template Arc<StylePage> and <= 2 Arc<StyleColumn> slabs instead of
    // cell-by-cell expansion creating 31 distinct pages and 372 distinct columns.
    let mut distinct_pages: HashSet<usize> = HashSet::new();
    let mut distinct_cols: HashSet<usize> = HashSet::new();
    let mut page_count = 0usize;
    for (_, page) in sh.styles.iter_pages_in(1, 31) {
        page_count += 1;
        distinct_pages.insert(Arc::as_ptr(page) as usize);
        for (_, sc) in page.cols.iter_entries() {
            distinct_cols.insert(Arc::as_ptr(sc) as usize);
        }
    }
    assert_eq!(page_count, 31);
    assert_eq!(
        distinct_pages.len(),
        1,
        "full pages 1..=31 must share 1 Arc<StylePage>, got {}",
        distinct_pages.len()
    );
    assert!(
        distinct_cols.len() <= 2,
        "full pages 1..=31 must share <= 2 Uniform StyleColumns (0 and sid_col), got {}",
        distinct_cols.len()
    );
}

#[test]
fn m5p3b_371_two_cell_one_cell_pictures_cross_insert_and_rigid_shift_preserve_geometry() {
    let n = 1_000u32;
    let build_wb = || {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        for c in 0..n {
            sh.pictures.push(Picture {
                rect: (1, c, 9, c + 1),
                placement: PicturePlacement::TwoCell {
                    edit_as: AnchorEditAs::OneCell,
                },
                ..Default::default()
            });
        }
        // Control pictures for TwoCell (stretches), Absolute (pinned), and OneCell.
        sh.pictures.push(Picture {
            rect: (1, 0, 9, 1),
            placement: PicturePlacement::TwoCell {
                edit_as: AnchorEditAs::TwoCell,
            },
            ..Default::default()
        });
        sh.pictures.push(Picture {
            rect: (1, 0, 9, 1),
            placement: PicturePlacement::TwoCell {
                edit_as: AnchorEditAs::Absolute,
            },
            ..Default::default()
        });
        wb
    };

    // 1. Cross-insertion inside [1..9] at row 4 (n = 2 rows).
    let mut cross = build_wb();
    let before_h = {
        let sh = cross.sheet(0);
        let vc = visible_axis_cow(&sh.cols, &sh.hidden_cols, None);
        let vr = visible_axis_cow(&sh.rows, &sh.hidden_rows, Some(&sh.hidden_rows_user));
        let (_, y0, _, y1) = sh.pictures[0].bounds_px(&vc, &vr);
        y1 - y0
    };
    apply_structural_wb(&mut cross, 0, &Structural::InsertRows { at: 4, n: 2 });
    {
        let sh = cross.sheet(0);
        let vc = visible_axis_cow(&sh.cols, &sh.hidden_cols, None);
        let vr = visible_axis_cow(&sh.rows, &sh.hidden_rows, Some(&sh.hidden_rows_user));
        for i in [0usize, 499, (n - 1) as usize] {
            let p = &sh.pictures[i];
            assert_eq!(p.rect.0, 1, "OneCell top row must stay anchored above insert");
            assert_eq!(p.rect.2, 9, "OneCell bottom row must preserve height on uniform rows");
            let (_, y0, _, y1) = p.bounds_px(&vc, &vr);
            assert!(
                ((y1 - y0) - before_h).abs() < 0.5,
                "OneCell height must survive cross-insert: before={before_h}, after={}",
                y1 - y0
            );
        }
        // TwoCell control stretches from 1..9 to 1..11.
        assert_eq!(sh.pictures[n as usize].rect, (1, 0, 11, 1));
        // Absolute control stays pinned at 1..9.
        assert_eq!(sh.pictures[n as usize + 1].rect, (1, 0, 9, 1));
    }

    // 2. Rigid shift above [1..9] at row 0 (n = 2 rows).
    let mut rigid = build_wb();
    apply_structural_wb(&mut rigid, 0, &Structural::InsertRows { at: 0, n: 2 });
    assert_eq!(rigid.sheet(0).pictures[0].rect, (3, 0, 11, 1));
    assert_eq!(rigid.sheet(0).pictures[(n - 1) as usize].rect, (3, n - 1, 11, n));
    assert_eq!(rigid.sheet(0).pictures[n as usize].rect, (3, 0, 11, 1));
    assert_eq!(rigid.sheet(0).pictures[n as usize + 1].rect, (1, 0, 9, 1));
}

#[test]
fn m5p3b_426_validate_wb_does_not_materialize_shared_or_numeric_exception_slabs_and_releases_on_drop()
{
    let slab_materialized = |sh: &Sheet, col: u32, p_hi: u32| -> Vec<bool> {
        sh.cells()
            .iter_pages_in(0, p_hi)
            .filter_map(|(_, page)| page.cols.get(col))
            .map(|slab| match slab.as_ref() {
                ColSlab::Mixed(m) => m.is_materialized(),
                ColSlab::Values(v) => v.is_materialized(),
                ColSlab::Numbers(_) => false,
            })
            .collect()
    };

    // Subtest A: Shared formula source column B1:B512 (2 pages).
    let weak_slabs: Vec<std::sync::Weak<ColSlab>>;
    {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        let tpl = Arc::new(SharedFormulaTemplate::compile_normalized("=A1*2"));
        for r in 0..512u32 {
            sh.set_loaded_shared_formula(
                r,
                1,
                Value::Number(f64::from((r % 5) * 2)),
                tpl.clone(),
                r as i32,
                0,
            );
        }
        weak_slabs = wb
            .sheet(0)
            .cells()
            .iter_pages_in(0, 1)
            .filter_map(|(_, page)| page.cols.get(1).map(Arc::downgrade))
            .collect();
        assert_eq!(weak_slabs.len(), 2);
        assert_eq!(slab_materialized(wb.sheet(0), 1, 1), vec![false, false]);

        let dv = DataValidation {
            ranges: vec![(0, 2, 0, 2)],
            kind: DvKind::List,
            f1: "=$B$1:$B$512".into(),
            ..Default::default()
        };
        let items = dv::list_items_wb(&wb, 0, &dv, 0, 2);
        assert_eq!(
            items,
            Some(vec!["0".into(), "2".into(), "4".into(), "6".into(), "8".into()])
        );
        assert_eq!(slab_materialized(wb.sheet(0), 1, 1), vec![false, false]);

        assert!(dv::validate_wb(
            &wb,
            0,
            &dv,
            &Value::Number(4.0),
            0,
            2,
            |_, _, _| panic!("unexpected formula eval")
        ));
        assert!(!dv::validate_wb(
            &wb,
            0,
            &dv,
            &Value::Number(3.0),
            0,
            2,
            |_, _, _| panic!("unexpected formula eval")
        ));
        assert_eq!(
            slab_materialized(wb.sheet(0), 1, 1),
            vec![false, false],
            "validate_wb must not materialize SharedFormulaSlab dense_cache"
        );

        // Editing an unrelated column must still hit cache without materializing.
        wb.sheet_mut(0).set(0, 5, Cell { value: Value::Number(99.0), formula: None });
        assert!(dv::validate_wb(
            &wb,
            0,
            &dv,
            &Value::Number(8.0),
            0,
            2,
            |_, _, _| panic!("unexpected formula eval")
        ));
        assert_eq!(slab_materialized(wb.sheet(0), 1, 1), vec![false, false]);
    }
    // Dropping the workbook must release strong references to source ColSlabs held by RECT_CACHE.
    for (idx, w) in weak_slabs.iter().enumerate() {
        assert_eq!(
            w.strong_count(),
            0,
            "DV RECT_CACHE leaked strong Arc<ColSlab> reference for page {idx} after workbook drop"
        );
    }

    // Subtest B: NumericWithExceptions on both ColSlab::Values (col 2) and ColSlab::Mixed (col 3).
    let mut wb2 = Workbook::new_blank();
    {
        let sh = wb2.sheet_mut(0);
        sh.set(0, 2, Cell { value: Value::text("Alpha"), formula: None });
        for r in 1..100u32 {
            sh.set(r, 2, Cell { value: Value::Number(f64::from(r % 4)), formula: None });
        }
        sh.set(
            0,
            3,
            Cell {
                value: Value::text("Beta"),
                formula: Some("=\"Beta\"".into()),
            },
        );
        for r in 1..100u32 {
            sh.set(r, 3, Cell { value: Value::Number(f64::from(r % 3)), formula: None });
        }
    }
    let col2_slab = wb2.sheet(0).cells().col_page_slices(2, 0, 0)[0].unwrap();
    assert!(
        matches!(col2_slab, ColSlab::Values(vs) if vs.is_numeric_with_exceptions()),
        "col 2 fixture must be Values::NumericWithExceptions"
    );
    let col3_slab = wb2.sheet(0).cells().col_page_slices(3, 0, 0)[0].unwrap();
    assert!(
        matches!(col3_slab, ColSlab::Mixed(cs) if cs.is_numeric_with_exceptions()),
        "col 3 fixture must be Mixed::NumericWithExceptions"
    );

    let dv_val = DataValidation {
        ranges: vec![(0, 4, 0, 4)],
        kind: DvKind::List,
        f1: "=$C$1:$C$100".into(),
        ..Default::default()
    };
    assert!(dv::validate_wb(
        &wb2,
        0,
        &dv_val,
        &Value::text("Alpha"),
        0,
        4,
        |_, _, _| panic!("unexpected formula eval")
    ));
    assert!(dv::validate_wb(
        &wb2,
        0,
        &dv_val,
        &Value::Number(2.0),
        0,
        4,
        |_, _, _| panic!("unexpected formula eval")
    ));
    assert!(!dv::validate_wb(
        &wb2,
        0,
        &dv_val,
        &Value::Number(99.0),
        0,
        4,
        |_, _, _| panic!("unexpected formula eval")
    ));
    assert_eq!(
        slab_materialized(wb2.sheet(0), 2, 0),
        vec![false],
        "validate_wb must not materialize Values::NumericWithExceptions dense_cache"
    );

    let dv_mix = DataValidation {
        ranges: vec![(0, 5, 0, 5)],
        kind: DvKind::List,
        f1: "=$D$1:$D$100".into(),
        ..Default::default()
    };
    assert!(dv::validate_wb(
        &wb2,
        0,
        &dv_mix,
        &Value::text("Beta"),
        0,
        5,
        |_, _, _| panic!("unexpected formula eval")
    ));
    assert!(dv::validate_wb(
        &wb2,
        0,
        &dv_mix,
        &Value::Number(1.0),
        0,
        5,
        |_, _, _| panic!("unexpected formula eval")
    ));
    assert_eq!(
        slab_materialized(wb2.sheet(0), 3, 0),
        vec![false],
        "validate_wb must not materialize Mixed::NumericWithExceptions dense_cache"
    );
}

#[test]
fn m5p3b_436_filter_metadata_blank_count_does_not_materialize_shared_or_numeric_exception_slabs() {
    let count_materialized = |sh: &Sheet, col: u32, p_hi: u32| -> usize {
        sh.cells()
            .col_page_slices(col, 0, p_hi)
            .into_iter()
            .flatten()
            .filter(|slab| match slab {
                ColSlab::Mixed(m) => m.is_materialized(),
                ColSlab::Values(v) => v.is_materialized(),
                ColSlab::Numbers(_) => false,
            })
            .count()
    };

    // Subtest A: Shared formula column (1026 rows -> 5 pages), with blank formula results + absent gap.
    let n = 1026u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::text("Hdr"), formula: None });
        let tpl = Arc::new(SharedFormulaTemplate::compile_normalized("=B1+1"));
        for r in 1..=n {
            if r == 300 {
                continue; // absent row (1 blank)
            }
            let val = match r {
                100 => Value::text(""), // empty-string formula result (1 blank)
                200 => Value::Empty,    // empty formula cache (1 blank)
                _ => Value::Number(f64::from(r)),
            };
            sh.set_loaded_shared_formula(r, 0, val, tpl.clone(), r as i32, 0);
        }
    }
    let p_hi = n / PAGE_ROWS;
    assert_eq!(count_materialized(wb.sheet(0), 0, p_hi), 0);

    let snapshot = wb.sheet(0).search_snapshot();
    let meta = sort_filter::collect_column_dates_and_colors(
        &snapshot,
        &wb.styles,
        wb.date_system,
        (0, 0, n, 0),
        0,
    );
    drop(snapshot);

    assert_eq!(meta.blank_count, 3);
    assert!(meta.has_blanks);
    assert_eq!(
        count_materialized(wb.sheet(0), 0, p_hi),
        0,
        "collect_column_dates_and_colors materialized shared formula pages and left them cached on live Sheet"
    );

    // Subtest B: Values::NumericWithExceptions (col 1) and Mixed::NumericWithExceptions (col 2).
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 1, Cell { value: Value::text("ValHdr"), formula: None });
        sh.set(1, 1, Cell { value: Value::text(""), formula: None }); // blank text
        for r in 2..=80u32 {
            if r == 40 {
                continue; // absent row
            }
            sh.set(r, 1, Cell { value: Value::Number(f64::from(r)), formula: None });
        }

        sh.set(0, 2, Cell { value: Value::text("MixHdr"), formula: None });
        sh.set(
            1,
            2,
            Cell {
                value: Value::text(""),
                formula: Some("=\"\"".into()),
            },
        );
        for r in 2..=80u32 {
            if r == 50 {
                continue; // absent row
            }
            sh.set(r, 2, Cell { value: Value::Number(f64::from(r)), formula: None });
        }
    }
    assert!(matches!(
        wb.sheet(0).cells().col_page_slices(1, 0, 0)[0],
        Some(ColSlab::Values(vs)) if vs.is_numeric_with_exceptions()
    ));
    assert!(matches!(
        wb.sheet(0).cells().col_page_slices(2, 0, 0)[0],
        Some(ColSlab::Mixed(cs)) if cs.is_numeric_with_exceptions()
    ));

    let snap_val = wb.sheet(0).search_snapshot();
    let meta_val = sort_filter::collect_column_dates_and_colors(
        &snap_val,
        &wb.styles,
        wb.date_system,
        (0, 1, 80, 1),
        1,
    );
    drop(snap_val);
    assert_eq!(meta_val.blank_count, 2);
    assert!(meta_val.has_blanks);
    assert_eq!(
        count_materialized(wb.sheet(0), 1, 0),
        0,
        "collect_column_dates_and_colors materialized Values::NumericWithExceptions"
    );

    let snap_mix = wb.sheet(0).search_snapshot();
    let meta_mix = sort_filter::collect_column_dates_and_colors(
        &snap_mix,
        &wb.styles,
        wb.date_system,
        (0, 2, 80, 2),
        2,
    );
    drop(snap_mix);
    assert_eq!(meta_mix.blank_count, 2);
    assert!(meta_mix.has_blanks);
    assert_eq!(
        count_materialized(wb.sheet(0), 2, 0),
        0,
        "collect_column_dates_and_colors materialized Mixed::NumericWithExceptions"
    );
}

#[test]
fn m5p3b_451_hydrate_media_manifest_finalize_missing_counts_and_idempotency() {
    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("Sheet2"));

    // Sheet 0: 100 distinct missing parts, 10 distinct present parts, and 3 references to shared missing part.
    for i in 0..100u32 {
        wb.sheet_mut(0).pictures.push(Picture {
            rect: (i, 0, i + 1, 1),
            part: format!("xl/media/missing_{i}.png"),
            ext: "png".into(),
            name: format!("m{i}"),
            ..Default::default()
        });
    }
    for i in 0..10u32 {
        wb.sheet_mut(0).pictures.push(Picture {
            rect: (i, 2, i + 1, 3),
            part: format!("xl/media/present_{i}.png"),
            ext: "png".into(),
            name: format!("p{i}"),
            ..Default::default()
        });
    }
    for i in 0..3u32 {
        wb.sheet_mut(0).pictures.push(Picture {
            rect: (i, 4, i + 1, 5),
            part: "xl/media/shared_missing.png".into(),
            ext: "png".into(),
            name: format!("s0_{i}"),
            ..Default::default()
        });
    }
    // Sheet 1: 2 more references to the same shared missing part + 50 more distinct missing parts.
    for i in 0..2u32 {
        wb.sheet_mut(1).pictures.push(Picture {
            rect: (i, 0, i + 1, 1),
            part: "xl/media/shared_missing.png".into(),
            ext: "png".into(),
            name: format!("s1_{i}"),
            ..Default::default()
        });
    }
    for i in 0..50u32 {
        wb.sheet_mut(1).pictures.push(Picture {
            rect: (i, 2, i + 1, 3),
            part: format!("xl/media/missing_s2_{i}.png"),
            ext: "png".into(),
            name: format!("ms2_{i}"),
            ..Default::default()
        });
    }

    let mut digests: BTreeMap<String, MediaDigest> = BTreeMap::new();
    for i in 0..10u32 {
        digests.insert(
            format!("xl/media/present_{i}.png"),
            MediaDigest::of_bytes(b"synthetic-png"),
        );
    }

    let mut ov = CellShiftOverlay::capture_deferred_media(&wb, &BTreeMap::new());
    assert!(ov.has_unresolved_media_manifest());
    assert_eq!(ov.skipped_pictures(), 0);

    // Partial hydration without finalizing missing parts resolves only the 10 present parts.
    ov.hydrate_media_manifest(&digests, false);
    assert!(ov.has_unresolved_media_manifest());
    assert_eq!(ov.skipped_pictures(), 0);
    assert_eq!(
        CellShiftOverlay::last_hydrate_media_meta_visits_for_test(),
        0,
        "non-finalizing hydration must not scan picture_metas"
    );

    // Finalize missing parts: 100 + 50 distinct missing + 5 shared missing across 2 sheets = 155.
    // Single-pass count table must scan at most total_pictures (165), not distinct_missing * total_pictures (24,915).
    let total_pictures = 100 + 10 + 3 + 2 + 50;
    ov.hydrate_media_manifest(&digests, true);
    assert!(!ov.has_unresolved_media_manifest());
    assert_eq!(ov.skipped_pictures(), 155);
    let finalize_visits = CellShiftOverlay::last_hydrate_media_meta_visits_for_test();
    assert!(
        finalize_visits <= total_pictures,
        "hydrate_media_manifest scanned picture_metas {finalize_visits} times for {total_pictures} total pictures"
    );

    // Idempotent repeat call must not double-count or rescan picture_metas.
    ov.hydrate_media_manifest(&digests, true);
    assert!(!ov.has_unresolved_media_manifest());
    assert_eq!(ov.skipped_pictures(), 155);
    assert_eq!(CellShiftOverlay::last_hydrate_media_meta_visits_for_test(), 0);

    // Single shared missing part control: exact occurrence count in 1 pass.
    let mut wb_shared = Workbook::new_blank();
    for i in 0..50u32 {
        wb_shared.sheet_mut(0).pictures.push(Picture {
            rect: (i, 0, i + 1, 1),
            part: "xl/media/only_missing.png".into(),
            ext: "png".into(),
            name: format!("sh_{i}"),
            ..Default::default()
        });
    }
    let mut ov_shared = CellShiftOverlay::capture_deferred_media(&wb_shared, &BTreeMap::new());
    ov_shared.hydrate_media_manifest(&BTreeMap::new(), true);
    assert_eq!(ov_shared.skipped_pictures(), 50);
    assert_eq!(CellShiftOverlay::last_hydrate_media_meta_visits_for_test(), 50);
}
