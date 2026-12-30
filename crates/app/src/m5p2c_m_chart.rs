#![cfg(test)]
use super::*;

#[test]
fn m5p2c_1311_box_statistics_follow_each_category_after_overlay_refresh() {
    let _env = crate::test_env::TestEnv::new("m5p2c_box_categories");
    for i in [128usize, 129, 4992] {
        let mut chart = Chart {
            kind: ChartKind::BoxWhisker,
            series: vec![Series {
                cats: vec!["A".into(); 5120],
                vals: (1..=5120).map(|i| i as f64).collect(),
                ..Default::default()
            }],
            ..Default::default()
        };
        chart.series[0].cats[i] = "B".into();
        let key = chart.content_hash();
        assert_eq!(cached_box_whisker(&chart, key).len(), 2);
        chart.series[0].cats[i] = "A".into();
        invalidate_overlay_content_hash(chart.uid.raw());
        OVERLAY_HASH_STATS.with(|s| s.set((0, 0)));
        let generation = Some((2, 1, 1, 0));
        let fresh = cached_overlay_content_hash(&chart, generation);
        for _ in 0..9 {
            assert_eq!(cached_overlay_content_hash(&chart, generation), fresh);
        }
        assert_eq!(OVERLAY_HASH_STATS.with(|s| s.get()), (9, 1));
        assert_eq!(compute_box_whisker(&chart).len(), 1);
        assert_eq!(cached_box_whisker(&chart, fresh).len(), 1, "index={i}");
        assert_ne!(key, fresh);
    }
}
