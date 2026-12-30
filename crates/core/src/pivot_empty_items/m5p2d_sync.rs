#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_1408_day_interval_includes_last_start() {
    for (offset, n) in [(13., 2usize), (14., 3), (15., 3), (0., 1), (6., 1), (7., 2)] {
        let g = GroupBy::DayInterval {
            start: 45658.,
            end: 45658. + offset,
            step_days: 7,
            auto_start: false,
            auto_end: false,
        };
        let mut bytes = 0;
        let keys = group_members(&g, &[], Some(100), &mut bytes).unwrap();
        assert_eq!(keys.len(), n, "offset {offset}");
        assert_eq!(
            keys[n - 1],
            typed_member_key(&Value::Number(45658. + (n - 1) as f64 * 7.), &g, true)
        );
    }
}
