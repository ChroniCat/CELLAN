#![cfg(test)]
use crate::{Cell, CellRef, Sheet, Value, Workbook, capacity::expansion_cost::observe};
use std::sync::atomic::AtomicBool;

fn number(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}
fn label(s: &str) -> Cell {
    Cell {
        value: Value::text(s),
        formula: None,
    }
}

#[test]
fn m5p2b_48_alternating_visible_rows_do_not_rescan_all_style_pairs() {
    for n in [64u32, 128, 256] {
        for (width, step) in [(64u32, 2u32), (65, 1), (65, 2)] {
            let mut w = Workbook::new_blank();
            let mut fill = w.styles.get(0).clone();
            fill.fill = Some([23, 57, 91]);
            let id = w.styles.intern(fill);
            let s = w.sheet_mut(0);
            let (_, work) = observe(None, || {
                for i in 0..n {
                    let r = i * step;
                    s.set_style_rect(r, 0, r, width - 1, id);
                }
            });
            assert_eq!(s.style_edits.len(), (n * width) as usize);
            for r in 0..n * step {
                for c in [0, width - 1] {
                    assert_eq!(s.style_of(r, c), if r % step == 0 { id } else { 0 });
                    assert_eq!(s.style_edits.contains(&CellRef::new(r, c)), r % step == 0);
                }
            }
            if width == 65 && step == 1 {
                assert_eq!(s.style_edits.rects().len(), 1);
            }
            let checks = work.get("style.neighbors");
            eprintln!("#48 n={n} width={width} step={step} checks={checks}");
            if width == 65 && step == 2 {
                assert_eq!(checks, 0);
            }
            assert!(
                checks <= 2 * (n * n) as usize,
                "width={width}, step={step}, n={n}, candidates={checks}"
            );
        }
    }
}

#[test]
fn m5p2b_393_sparse_criteria_skip_blank_spans_and_respect_cancellation() {
    use crate::sort_filter::find_advanced_filter_matches;
    let mut s = Sheet::new("S");
    s.set(0, 0, label("ID"));
    s.set(1, 0, number(1.));
    s.set(2, 0, number(2.));
    for c in 3..54 {
        s.set(0, c, label("ID"));
    }
    let stop = AtomicBool::new(true);
    let never = AtomicBool::new(false);
    let list = (0, 0, 2, 0);
    let criteria = Some((0, 3, 2048, 53));
    let (out, work) = observe(None, || {
        find_advanced_filter_matches(&s, list, criteria, false, &stop).unwrap()
    });
    assert!(out.is_none());
    assert_eq!(
        work.get("advanced.terms"),
        0,
        "cancelled before reading criteria"
    );
    for expected in [vec![1, 2], vec![2], vec![1, 2]] {
        let (out, work) = observe(None, || {
            find_advanced_filter_matches(&s, list, criteria, false, &never)
                .unwrap()
                .unwrap()
        });
        assert_eq!(out.rows, expected);
        let terms = work.get("advanced.terms");
        eprintln!("#393 terms={terms}");
        assert!(terms <= 512, "inspected {terms} terms");
        if s.value(2048, 53) == Value::Empty {
            s.set(2048, 53, number(2.));
        } else {
            s.set(10, 3, number(1.));
        }
    }
}

#[test]
fn m5p2b_396_single_array_difference_and_replay_preserve_unrelated_arrays() {
    use crate::cell_shift_patch::ConditionalPastePatch;
    for n in [128u32, 512] {
        let mut old = Workbook::new_blank();
        let s = old.sheet_mut(0);
        for r in (0..2 * n).step_by(2) {
            s.set(
                r,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some("=SEQUENCE(2)".into()),
                },
            );
            s.arrays.push((CellRef::new(r, 0), (r, 0, r + 1, 0)));
        }
        let mut next = old.clone();
        next.sheet_mut(0).arrays.remove(0);
        next.sheet_mut(0).set(0, 0, label("x"));
        next.sheet_mut(0).set(1, 0, label("y"));
        let (patch, work) = observe(Some(("array.trace", 0)), || {
            ConditionalPastePatch::between(&old, &next, 0, false, false).unwrap()
        });
        assert!(patch.wire_valid() && patch.matches(&old, true));
        let mut host = old.clone();
        assert!(patch.apply(&mut host, true));
        assert_eq!(host.sheet(0).arrays, next.sheet(0).arrays);
        assert!(patch.apply(&mut host, false));
        assert_eq!(host.sheet(0).arrays, old.sheet(0).arrays);
        assert!(patch.apply(&mut host, true));
        assert_eq!(host.sheet(0).arrays, next.sheet(0).arrays);
        let comparisons = work.get("array.difference");
        eprintln!("#396 n={n} comparisons={comparisons}");
        assert!(
            (1..=8 * n as usize).contains(&comparisons),
            "n={n} comparisons={comparisons}"
        );
    }
}

#[test]
fn m5p2b_410_grouped_preview_shares_the_third_level_per_common_parent() {
    use crate::cascade_dv::{GroupedSourceSpec, build_tree_from_grouped};
    for parents in [200u32, 1, 20] {
        let mut w = Workbook::new_blank();
        let s = w.sheet_mut(0);
        for c in 0..parents {
            s.set(0, c, label(&format!("cat{c}")));
            s.set(1, c, label("shared"));
        }
        s.set(0, 250, label("shared"));
        for r in 1..=1000 {
            s.set(r, 250, label(&format!("opt{r}")));
        }
        let tree = build_tree_from_grouped(
            &w,
            &GroupedSourceSpec {
                sheet: 0,
                rect_l12: (0, 0, 1, parents - 1),
                rect_l23: Some((0, (0, 250, 1000, 250))),
            },
        )
        .unwrap();
        assert_eq!(tree.level1_count(), parents as usize);
        assert_eq!(tree.level3_count(), parents as usize * 1000);
        let first = tree.level3_for(0, 0);
        assert_eq!(first[0], "opt1");
        assert_eq!(first[999], "opt1000");
        for i in 0..parents as usize {
            let current = tree.level3_for(i, 0);
            assert_eq!(current.len(), 1000);
            assert!(
                std::ptr::eq(first, current),
                "parent {i} duplicated the option list"
            );
        }
        let snapshot = tree.clone();
        assert!(std::ptr::eq(first, snapshot.level3_for(0, 0)));
        use crate::cascade_dv::{
            CascadeApplyOptions, CascadeHelperPlacement, plan_cascade_validation,
        };
        let mut opts = CascadeApplyOptions {
            target_sheet: 0,
            range_l1: (1, 252, 10, 252),
            range_l2: (1, 253, 10, 253),
            range_l3: Some((1, 254, 10, 254)),
            helper: CascadeHelperPlacement::NewHiddenSheet {
                name: "choices".into(),
            },
            cascade_clear: true,
            pill_style: true,
            allow_blank: true,
            show_dropdown: true,
        };
        let (result, _) = observe(Some(("cascade.options", 4096)), || {
            plan_cascade_validation(&w, &tree, &opts)
        });
        assert!(result.err().is_some_and(|msg| msg.contains("128 MiB")));
        assert_eq!(w.sheets.len(), 1);
        if parents == 1 {
            plan_cascade_validation(&w, &tree, &opts).unwrap();
        }
        opts.range_l3 = None;
        observe(Some(("cascade.options", 4096)), || {
            plan_cascade_validation(&w, &tree, &opts).unwrap()
        });
    }
}

#[test]
fn m5p2b_435_filter_extension_skips_unrelated_merges_and_stops_at_pivots() {
    use crate::sort_filter::expanded_ordinary_autofilter_range as expand;
    for n in [256u32, 1024] {
        let mut s = Sheet::new("S");
        for i in 0..n {
            s.set(i, 0, number(i as f64));
        }
        let base = (0, 0, 1, 1);
        assert_eq!(expand(&s, base, &[]), (0, 0, n - 1, 1));
        for i in 0..n / 2 {
            s.merges.push((i * 2, 3, i * 2 + 1, 3));
        }
        let (rect, work) = observe(None, || expand(&s, base, &[]));
        assert_eq!(rect, (0, 0, n - 1, 1));
        let checks = work.get("filter.merge");
        eprintln!("#435 rows={n} checks={checks}");
        assert!(checks <= 4 * n as usize, "rows={n} checks={checks}");
        s.merges.push((n - 1, 0, n + 3, 0));
        assert_eq!(expand(&s, base, &[]), (0, 0, n + 3, 1));
        assert_eq!(expand(&s, base, &[(n + 2, 0, n + 2, 0)]), (0, 0, n - 2, 1));
    }
}

#[test]
fn m5p2b_439_styled_blank_search_preserves_the_first_hits_in_query_order() {
    use crate::search::{
        CompiledSearch, MAX_STYLED_BLANK_SEARCH_HITS as CAP, SearchOpts, SearchOrder,
    };
    let mut w = Workbook::new_blank();
    let color = [0x33, 0x55, 0x11];
    let mut st = w.styles.get(0).clone();
    st.fill = Some(color);
    let id = w.styles.intern(st);
    w.sheet_mut(0).set_style_rect(0, 0, 39999, 1, id);
    let opts = SearchOpts {
        match_fill: Some(Some(color)),
        ..Default::default()
    };
    let query = CompiledSearch::new(&w, Some(0), &[], "", &opts);
    assert_eq!(CAP, 50_000);
    assert!(query.matches_cell(&w, 0, 39999, 1));
    for order in [SearchOrder::RowMajor, SearchOrder::ColumnMajor] {
        for _ in 0..3 {
            let (hits, clipped) = query.scoped_hits_with_status(&w, order, &AtomicBool::new(false));
            assert!(clipped);
            assert_eq!(hits.len(), CAP);
            for (i, h) in hits.iter().enumerate() {
                let i = i as u32;
                let (r, c) = match order {
                    SearchOrder::RowMajor => (i / 2, i % 2),
                    SearchOrder::ColumnMajor => (i % 40000, i / 40000),
                };
                assert_eq!(
                    (h.sheet, h.row, h.col),
                    (0, r, c),
                    "{order:?}, position {i}"
                );
            }
        }
        assert!(
            query
                .scoped_hits(&w, order, &AtomicBool::new(true))
                .is_empty()
        );
    }
}

#[test]
fn m5p2b_460_sequential_sheet_moves_are_bounded_and_reject_an_oversized_chain_early() {
    use crate::{
        room_tx::{MAX_SHEET_TAB_OPS, SheetTabOp},
        sheet_manage::{RenameMode, plan_rename},
    };
    for n in [MAX_SHEET_TAB_OPS + 1, 64, MAX_SHEET_TAB_OPS] {
        let mut w = Workbook::new_blank();
        w.sheets.clear();
        for i in 1..=n {
            w.sheets.push(Sheet::new(&format!("台账{i:04}")));
        }
        let ids = w.sheets.iter().map(|s| s.identity).collect::<Vec<_>>();
        let mode = RenameMode::Numbered {
            prefix: "台账".into(),
            suffix: String::new(),
            start: 2,
            pad_width: 4,
        };
        let (out, work) = observe(None, || plan_rename(&w, &ids, &mode));
        let visits = work.get("rename.candidates");
        eprintln!("#460 sheets={n} candidates={visits}");
        if n > MAX_SHEET_TAB_OPS {
            assert!(out.is_err());
            assert_eq!(
                visits, 0,
                "oversize chain should not enter collision resolution"
            );
            continue;
        }
        let plan = out.unwrap();
        assert_eq!(plan.ops.len(), n);
        for (k, op) in plan.ops.iter().enumerate() {
            let SheetTabOp::Rename {
                index,
                old_name,
                new_name,
            } = op
            else {
                panic!()
            };
            let number = n - k;
            assert_eq!(*index, number - 1);
            assert_eq!(old_name, &format!("台账{number:04}"));
            assert_eq!(new_name, &format!("台账{:04}", number + 1));
        }
        assert!((1..=8 * n).contains(&visits), "n={n}, {visits} candidates");
    }
}

#[test]
fn m5p2b_477_text_and_collation_spans_survive_virtual_4gib_chunk_offsets() {
    use crate::collate::{build_sort_key_arena_from_spans, build_sort_key_arena_from_strs};
    fn virtual_base<T: TryFrom<usize> + TryInto<usize> + Copy>(_: T, local: usize) -> usize {
        let absolute = (u32::MAX as usize - 1).checked_add(local).unwrap();
        let stored = T::try_from(absolute)
            .ok()
            .expect("offset truncated at 4 GiB");
        stored.try_into().ok().unwrap()
    }
    let words = ["华", "会", "华", "金额"];
    let mut bytes = Vec::new();
    let mut spans = Vec::new();
    let mut strs = Vec::new();
    for word in words.into_iter().cycle().take(1024) {
        let start = bytes.len();
        bytes.extend_from_slice(word.as_bytes());
        strs.push(word);
        spans.push((start.try_into().unwrap(), word.len().try_into().unwrap()));
    }
    let (lut, keys) = build_sort_key_arena_from_spans(&bytes, &spans);
    let (lut2, keys2) = build_sort_key_arena_from_strs(&strs);
    assert_eq!(lut, lut2);
    assert_eq!(keys, keys2);
    assert_eq!(keys.len(), strs.len());
    for (i, &(at, len)) in keys.iter().enumerate() {
        let (o, n) = keys[i % 4];
        assert_eq!(
            &lut[at as usize..at as usize + len as usize],
            &lut[o as usize..o as usize + n as usize]
        );
    }
    for local in [1usize, 2, 31, 65536] {
        let expected = u32::MAX as usize - 1 + local;
        assert_eq!(virtual_base(keys[0].0, local), expected);
        assert_eq!(
            crate::collate::rebase_sort_span(u32::MAX as usize - 1, (local, keys[0].1)),
            (expected, keys[0].1)
        );
        assert_eq!(virtual_base(spans[0].0, local), expected);
    }
}

#[test]
fn m5p2b_1348_filtered_duplicate_removal_probes_only_sparse_rows() {
    use crate::data_tools::remove_duplicates_with_sample;
    for cols in [16u32, 256, 512] {
        for filtered in [false, true] {
            let n = 5000u32;
            let mut s = Sheet::new("source");
            s.set(0, 0, number(1.));
            s.set(99, 0, number(2.));
            s.set(n - 1, 0, number(3.));
            s.set(n - 1, cols - 1, number(4.));
            if filtered {
                s.hidden_rows.insert(25);
            }
            let (report, work) = observe(None, || {
                remove_duplicates_with_sample(&mut s, 0, (0, 0, n - 1, cols - 1), &[0], false, 0)
            });
            assert_eq!(report.removed_rows, 4996 - usize::from(filtered));
            assert_eq!(report.changed_cells, 6);
            assert_eq!(s.value(0, 0), Value::Number(1.));
            assert_eq!(s.value(1, 0), Value::Empty);
            assert_eq!(s.value(2, 0), Value::Number(2.));
            assert_eq!(s.value(3, 0), Value::Number(3.));
            assert_eq!(s.value(3, cols - 1), Value::Number(4.));
            assert_eq!(s.value(n - 1, cols - 1), Value::Empty);
            assert_eq!(s.hidden_rows.contains(&25), filtered);
            if filtered {
                let visited = work.get("dedup.positions");
                eprintln!("#1348 cols={cols} positions={visited}");
                assert!(
                    (6..=64).contains(&visited),
                    "{cols} columns, {visited} positions"
                );
            }
        }
    }
}

#[test]
fn m5p2b_1369_position_dedup_keeps_offsets_without_scanning_gaps() {
    use crate::{merge_tables::*, model::DateSystem::D1900, sheet_split::SplitControl};
    fn src(book: &Workbook) -> MergeSource<'_> {
        MergeSource {
            book_label: "data.xlsx".into(),
            book_stem: "data".into(),
            book,
            sheet_index: 0,
            is_current_book: false,
        }
    }
    let ctl = SplitControl::default();
    let n = 1800u32;
    let mut left = Workbook::new_blank();
    for r in 0..n {
        left.sheet_mut(0).set(r, 0, number(r as f64));
    }
    for col in [10u32, 500] {
        let mut right = Workbook::new_blank();
        right.sheet_mut(0).set(0, col, number(7.));
        right.sheet_mut(0).set(1, col, number(7.));
        let sources = [src(&left), src(&right)];
        for dedup in [false, true] {
            let opts = MergeOptions {
                mode: MergeMode::ByColumnPosition,
                header_mode: HeaderMode::NoHeader,
                deduplicate_rows: dedup,
                skip_totals: false,
                include_source_cols: false,
                sheet_name_prefix: false,
                include_grand_total: false,
                target: MergeTarget::NewWorkbook,
                ..Default::default()
            };
            let (p, pwork) = observe(None, || {
                preview_sources(&sources, D1900, &opts, &ctl).unwrap()
            });
            let (out, ework) = observe(None, || {
                execute_sources(&sources, D1900, &opts, &ctl).unwrap()
            });
            let expected = n as usize + 2 - usize::from(dedup);
            assert_eq!(p.estimated_rows, expected);
            assert_eq!(out.total_rows, expected);
            assert_eq!(p.estimated_cols, col as usize + 1);
            assert_eq!(out.sheets[0].iter().count(), expected);
            assert_eq!(out.sheets[0].value(7, 0), Value::Number(7.));
            assert_eq!(out.sheets[0].value(n, 0), Value::Empty);
            assert_eq!(out.sheets[0].value(n, col), Value::Number(7.));
            for work in [pwork, ework] {
                let reads = work.get("merge.signature");
                eprintln!("#1369 cols={} dedup={dedup} reads={reads}", col + 1);
                if dedup {
                    assert!(
                        (n as usize..=4 * expected).contains(&reads),
                        "col={col}, inspected {reads} cells"
                    );
                } else {
                    assert_eq!(reads, 0);
                }
            }
        }
    }
}

#[test]
fn m5p2b_439_exact_cap_is_complete_and_occupied_cells_never_consume_the_blank_limit() {
    use crate::search::{
        CompiledSearch, MAX_STYLED_BLANK_SEARCH_HITS as CAP, SearchOpts, SearchOrder,
    };
    let mut w = Workbook::new_blank();
    let color = [1, 2, 3];
    let mut style = w.styles.get(0).clone();
    style.fill = Some(color);
    let id = w.styles.intern(style);
    let end = CAP as u32;
    let opts = SearchOpts {
        match_fill: Some(Some(color)),
        skip_hidden: true,
        ..Default::default()
    };
    let sheet = w.sheet_mut(0);
    sheet.set_style_rect(0, 0, end + 2, 0, id);
    sheet.set_style(103, 2, id);
    sheet.set(70, 0, number(9.));
    sheet.set(end + 2, 0, number(7.));
    sheet.hidden_rows.insert(129);
    sheet.hidden_cols.insert(2);
    for extra in [false, true] {
        if extra {
            w.sheet_mut(0).set_style(99, 1, id);
        }
        let rects = [(100, 0, end + 2, 2), (0, 0, 255, 2), (50, 1, 200, 2)];
        let q = CompiledSearch::new(&w, Some(0), &rects, "", &opts);
        for order in [SearchOrder::RowMajor, SearchOrder::ColumnMajor] {
            let (hits, clipped) = q.scoped_hits_with_status(&w, order, &AtomicBool::new(false));
            assert_eq!(clipped, extra);
            assert_eq!(hits.len(), CAP + 2);
            assert!(hits.iter().all(|h| h.row != 129 && h.col != 2));
            assert_eq!(hits.iter().filter(|h| h.row == 70).count(), 1);
            assert_eq!(hits.last().unwrap().row, end + 2);
            assert_eq!(
                hits.iter().any(|h| h.col == 1),
                extra && order == SearchOrder::RowMajor
            );
        }
    }
}

#[test]
fn m5p2b_393_criteria_with_blank_formula_still_require_a_matching_header() {
    use crate::sort_filter::find_advanced_filter_matches;
    let mut s = Sheet::new("S");
    s.set(0, 0, label("ID"));
    s.set(1, 0, number(1.));
    s.set(
        1000,
        3,
        Cell {
            value: Value::Empty,
            formula: Some("=A99".into()),
        },
    );
    let err = find_advanced_filter_matches(
        &s,
        (0, 0, 1, 0),
        Some((0, 3, 1000, 3)),
        false,
        &AtomicBool::new(false),
    )
    .err()
    .unwrap();
    assert!(err.contains("D1"), "{err}");
}

#[test]
fn m5p2b_435_vertical_bridges_stop_before_crossing_a_pivot() {
    use crate::sort_filter::expanded_ordinary_autofilter_range as expand;
    let mut s = Sheet::new("S");
    s.set(2, 0, number(12.));
    s.set(5, 1, number(4.));
    s.set(10, 0, number(1.));
    let base = (0, 0, 1, 1);
    s.merges.extend([(5, 1, 9, 1), (2, 0, 5, 0)]);
    assert_eq!(expand(&s, base, &[]), (0, 0, 10, 1));
    assert_eq!(expand(&s, base, &[(7, 0, 7, 1)]), base);
}

#[test]
fn m5p2b_1348_visible_dedup_preserves_hidden_notes_styles_and_shifted_formulas() {
    use crate::data_tools::remove_duplicates_with_sample;
    let mut s = Sheet::new("S");
    s.set(0, 0, number(1.));
    s.set(1, 0, number(1.));
    s.set(2, 0, number(1.));
    s.hidden_rows.insert(2);
    s.set(3, 0, number(2.));
    s.set(
        3,
        500,
        Cell {
            value: Value::Number(3.),
            formula: Some("=A4+1".into()),
        },
    );
    s.set_style(3, 501, 4);
    s.set_style(2, 501, 8);
    for (r, msg) in [(2, "hidden"), (3, "move")] {
        s.notes.insert(
            CellRef::new(r, 503),
            crate::notes::Note {
                r,
                c: 503,
                text: msg.into(),
                author: "u".into(),
            },
        );
    }
    s.set_style(1, 502, 6);
    let report = remove_duplicates_with_sample(&mut s, 0, (0, 0, 100, 510), &[0], false, 0);
    assert!(report.removed_rows > 1);
    assert_eq!(s.value(1, 0), Value::Number(2.));
    assert_eq!(s.formula_of(1, 500), Some("=A2+1"));
    assert_eq!(s.style_of(1, 501), 4);
    assert_eq!(s.style_of(1, 502), 0);
    assert_eq!(s.style_of(2, 501), 8);
    assert_eq!(s.notes[&CellRef::new(2, 503)].text, "hidden");
    assert_eq!(s.notes[&CellRef::new(1, 503)].text, "move");
    assert!(!s.notes.contains_key(&CellRef::new(3, 503)));
    assert_eq!(s.style_of(3, 501), 0);
    assert_eq!(s.value(2, 0), Value::Number(1.));
}

#[test]
fn m5p2b_48_journal_out_of_order_splits_and_bridge_restore_exact_coverage() {
    let mut journal = crate::model::CellJournal::default();
    for row in [50, 0, 2, 1, 4, 3, 5] {
        journal.insert_rect(row, 0, row, 64);
    }
    assert_eq!(journal.len(), 7 * 65);
    assert_eq!(journal.rects().len(), 2);
    let point = CellRef::new(1, 21);
    let original = journal.clone();
    assert!(journal.remove(&point));
    assert!(!journal.contains(&point));
    journal.insert_rect(0, 0, 5, 64);
    assert_eq!(journal, original);
    journal.insert_rect(0, 65, 5, 129);
    journal.insert_rect(0, 0, 5, 129);
    assert_eq!(journal.len(), 6 * 130 + 65);
    assert!(journal.contains(&CellRef::new(5, 129)));
    assert!(!journal.contains(&CellRef::new(6, 129)));
}

#[test]
fn m5p2b_396_bulk_replay_rejects_a_partial_overlap_and_keeps_other_anchors() {
    use crate::cell_shift_patch::ConditionalPastePatch;
    let mut old = Workbook::new_blank();
    for i in 0..512 {
        let r = i * 2;
        old.sheet_mut(0)
            .arrays
            .push((CellRef::new(r, 0), (r, 0, r + 1, 0)));
    }
    let (unchanged, work) = observe(None, || {
        ConditionalPastePatch::between(&old, &old, 0, false, false)
    });
    assert!(unchanged.is_none_or(|p| p.is_empty()));
    assert_eq!(work.get("array.difference"), 0);
    let mut next = old.clone();
    next.sheet_mut(0).arrays.clear();
    let patch = ConditionalPastePatch::between(&old, &next, 0, false, false).unwrap();
    assert!(patch.wire_valid());
    let mut peer = old.clone();
    let extra = (CellRef::new(10, 1), (10, 1, 14, 1));
    peer.sheet_mut(0).arrays.push(extra);
    assert!(patch.apply(&mut peer, true));
    assert_eq!(peer.sheet(0).arrays.as_slice(), &[extra]);
    let mut conflict = peer.clone();
    conflict
        .sheet_mut(0)
        .arrays
        .push((CellRef::new(255, 0), (255, 0, 256, 2)));
    let before = conflict.sheet(0).arrays.clone();
    assert!(!patch.matches(&conflict, false));
    assert!(!patch.apply(&mut conflict, false));
    assert_eq!(conflict.sheet(0).arrays, before);
    assert!(patch.apply(&mut peer, false));
    assert_eq!(peer.sheet(0).arrays.len(), 513);
    assert!(peer.sheet(0).arrays.contains(&extra));
    assert!(patch.apply(&mut peer, true));
    assert_eq!(peer.sheet(0).arrays.as_slice(), &[extra]);
}

#[test]
fn m5p2b_393_cancel_inside_a_long_or_branch_and_during_sparse_deduplication() {
    use crate::sort_filter::find_advanced_filter_matches;
    let mut s = Sheet::new("S");
    s.set(0, 0, label("ID"));
    s.set(0, 3, label("ID"));
    for row in 1..=8192 {
        s.set(row, 0, number((row % 4096) as f64));
        s.set(row, 3, number(-1.));
    }
    let mut counts = Vec::new();
    for (key, rows, criteria_rows) in [
        ("advanced.compared", 2, 8192),
        ("advanced.unique", 8192, 1),
        ("advanced.unique", 1, 1),
    ] {
        if key == "advanced.unique" {
            s.set(1, 3, label(">0"));
        }
        let stop = AtomicBool::new(false);
        let (out, work) = observe(Some((key, 0)), || {
            find_advanced_filter_matches(
                &s,
                (0, 0, rows, 0),
                Some((0, 3, criteria_rows, 3)),
                true,
                &stop,
            )
            .unwrap()
        });
        counts.push((work.get(key), out.is_none()));
    }
    eprintln!("#393 cancellation after first unit {counts:?}");
    assert!(
        counts
            .iter()
            .all(|&(n, cancelled)| (1..=256).contains(&n) && cancelled),
        "{counts:?}"
    );
}

#[test]
fn m5p2b_48_mixed_page_points_preserve_the_append_path_and_unique_coverage() {
    let mut w = Workbook::new_blank();
    let mut fill = w.styles.get(0).clone();
    fill.fill = Some([24, 58, 92]);
    let id = w.styles.intern(fill);
    let s = w.sheet_mut(0);
    for (r, c) in [(0, 90), (100, 20), (101, 20)] {
        s.set_style_rect(r, c, r, c, id);
    }
    let (_, work) = observe(None, || {
        for r in (0..512).step_by(2) {
            s.set_style_rect(r, 0, r, 64, id);
        }
    });
    let j = &s.style_edits;
    assert_eq!(j.len(), 65 * 256 + 2);
    assert_eq!(j.rects().len(), 256);
    for (r, c) in [(0, 90), (100, 20), (101, 20), (510, 64)] {
        assert!(j.contains(&CellRef::new(r, c)));
        assert_eq!(s.style_of(r, c), id);
    }
    assert!(!j.contains(&CellRef::new(101, 19)));
    eprintln!("#48 mixed page checks={}", work.get("style.neighbors"));
    assert_eq!(work.get("style.neighbors"), 0);
}
