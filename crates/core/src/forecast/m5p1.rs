//! 预测工作表的置信区间按所填的百分数取分位数。
#![cfg(test)]
use super::ets;

const SAMPLE: [f64; 8] = [1.0, 4.0, 2.0, 7.0, 3.0, 4.0, 11.0, 6.0];
/// 标准正态双侧分位数，取自统计表。
const LEVELS: [(f64, f64); 7] = [
    (0.50, 0.674_489_750_196),
    (0.80, 1.281_551_565_545),
    (0.89, 1.598_193_140_000),
    (0.90, 1.644_853_626_951),
    (0.95, 1.959_963_984_540),
    (0.98, 2.326_347_874_041),
    (0.99, 2.575_829_303_549),
];

#[test]
fn m5p1_1109_each_confidence_level_gets_its_own_interval_width() {
    let runs: Vec<_> =
        LEVELS.iter().map(|&(level, z)| (level, z, ets(&SAMPLE, 6, None, level).unwrap())).collect();
    let mut previous = [0.0_f64; 6];
    for (level, z, run) in &runs {
        assert_eq!(run.future, runs[0].2.future, "预测值不随置信度变化");
        for (i, last) in previous.iter_mut().enumerate() {
            let half = run.upper[i] - run.future[i];
            assert!((half - (run.future[i] - run.lower[i])).abs() < 1e-9, "上下限对称");
            assert!(half > *last, "{level} 第 {} 期半宽 {half} 不大于上一档 {last}", i + 1);
            *last = half;
        }
        // 第一期没有步长扩展，半宽就是分位数乘标准误差。
        let first = (run.upper[0] - run.future[0]) / run.sigma;
        assert!((first - z).abs() < 5e-6, "{level} 用了分位数 {first}，应为 {z}");
    }
}

#[test]
fn m5p1_1109_out_of_range_levels_stay_finite() {
    for level in [-1.0, 0.0, 1.0, 2.0, f64::NAN] {
        let run = ets(&SAMPLE, 3, None, level).unwrap();
        assert!(run.lower.iter().chain(&run.upper).all(|v| v.is_finite()), "{level}: {run:?}");
    }
}
