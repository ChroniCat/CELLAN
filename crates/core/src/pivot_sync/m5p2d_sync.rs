#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_1416_sum_mode_keeps_negative_threshold() {
    use crate::pivot_engine::{TopNFilter, TopNKind, TopNMode};
    let mut ext = AxisFieldExt::default();
    for mode in [TopNMode::Items, TopNMode::Percent, TopNMode::Sum] {
        for threshold in [-100., 0., 100., 101., f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            ext.top_n = Some(TopNFilter {
                kind: TopNKind::Bottom,
                mode,
                threshold,
                value_idx: 0,
            });
            assert_eq!(
                valid_axis_ext(&ext),
                mode.valid_threshold(threshold),
                "{mode:?} {threshold}"
            );
        }
    }
}
