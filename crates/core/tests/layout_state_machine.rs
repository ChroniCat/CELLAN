use sheetcore::layout::{Axis, HiddenIndices};
use std::collections::HashSet;
#[path = "support/stress.rs"]
mod stress;

#[test]
fn editing_before_a_custom_row_preserves_the_default_gap() {
    let mut axis = Axis::new(18.0);
    axis.set(7, 29.0);
    axis.set(2, 13.0);
    assert_eq!(axis.custom_pairs(), [(2, 13.0), (7, 29.0)]);
}

#[test]
fn lazy_hidden_set_belongs_to_its_snapshot() {
    let mut hidden = HiddenIndices::from_intervals([(5, 6)]);
    let snapshot = hidden.clone();
    hidden.insert(8);
    assert_eq!(&*snapshot, &HashSet::from([5, 6]));
    assert_eq!(&*hidden, &HashSet::from([5, 6, 8]));
}

#[test]
fn visibility_revision_tracks_custom_visible_rows_on_a_hidden_default() {
    let mut axis = Axis::new(0.0);
    let before = axis.zero_size_revision();
    axis.set(7, 12.0);
    let visible = axis.zero_size_revision();
    assert_ne!(before, visible);
    axis.set(7, 24.0);
    assert_eq!(axis.zero_size_revision(), visible);
    axis.clear_custom();
    assert_ne!(axis.zero_size_revision(), visible);
}

#[test]
fn axis_edits_match_dense_rows() {
    const LEN: usize = 64;
    for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 4) {
        let mut rng = stress::Rng::new(seed);
        let default = if seed % 2 == 0 { 18.0 } else { 0.0 };
        let mut axis = Axis::new(default);
        let mut rows = [default; LEN];
        for step in 0..stress::count("CELLAN_STRESS_STEPS", 48) {
            let i = rng.below(LEN);
            let n = 1 + rng.below((LEN - i).min(8));
            let value = [0.0, 12.0, 17.0, 18.0, 24.0][rng.below(5)];
            let snapshot = axis.clone();
            let old_rows = rows;
            match rng.below(6) {
                0 => {
                    axis.set(i as u32, value);
                    rows[i] = value;
                }
                1 => {
                    let j = rng.below(LEN);
                    axis.set_many([(i as u32, default), (j as u32, 24.0), (i as u32, value)]);
                    rows[j] = 24.0;
                    rows[i] = value;
                }
                2 => {
                    axis.hide_ranges(&[(i as u32, (i + n - 1) as u32)]);
                    rows[i..i + n].fill(0.0);
                }
                3 => {
                    axis.shift_axis_bounded(i as u32, n as u32, false, LEN as u32);
                    rows.copy_within(i..LEN - n, i + n);
                    rows[i..i + n].fill(default);
                }
                4 => {
                    axis.shift_axis_bounded(i as u32, n as u32, true, LEN as u32);
                    rows.copy_within(i + n.., i);
                    rows[LEN - n..].fill(default);
                }
                _ => {
                    let at = rng.below(LEN + 1 - n);
                    axis.permute_band(i as u32, n as u32, at as u32);
                    if at < i {
                        rows[at..i + n].rotate_right(n);
                    } else {
                        rows[i..at + n].rotate_left(n);
                    }
                }
            }

            let mut offset = 0.0;
            for (idx, &size) in rows.iter().enumerate() {
                let r = idx as u32;
                assert_eq!(
                    snapshot.size(r),
                    old_rows[idx],
                    "snapshot seed={seed} step={step} row={r}"
                );
                assert_eq!(axis.size(r), size, "size seed={seed} step={step} row={r}");
                assert_eq!(
                    axis.pos(r),
                    offset,
                    "offset seed={seed} step={step} row={r}"
                );
                if size > 0.0 {
                    assert_eq!(
                        axis.index_at(offset),
                        r,
                        "inverse seed={seed} step={step} row={r}"
                    );
                }
                offset += size;
            }
            if old_rows
                .iter()
                .zip(rows)
                .any(|(&a, b)| (a > 0.0) != (b > 0.0))
            {
                assert_ne!(
                    axis.zero_size_revision(),
                    snapshot.zero_size_revision(),
                    "visibility seed={seed} step={step}"
                );
            }
        }
    }
}
