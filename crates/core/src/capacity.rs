//! 在创建矩阵或扩充缓冲前核算实际用量。各入口决定单位、上限和失败处理。

/// 一组等宽项目加入后已用的总量，恰好达到上限也可接受。
/// 已用量、每项用量和上限使用同一单位（例如单元格数或字节数）。
#[inline]
#[must_use]
pub fn checked_total(used: usize, count: usize, per_item: usize, limit: usize) -> Option<usize> {
    let total = used.checked_add(count.checked_mul(per_item)?)?;
    (total <= limit).then_some(total)
}

#[cfg(test)]
mod tests {
    use super::checked_total;

    #[test]
    fn capacity_counts_exact_boundaries_and_rejects_both_overflows() {
        assert_eq!(checked_total(2, 3, 4, 14), Some(14));
        assert_eq!(checked_total(2, 3, 4, 13), None);
        assert_eq!(checked_total(15, 0, 1, 14), None);
        assert_eq!(checked_total(0, 0, usize::MAX, 0), Some(0));
        assert_eq!(checked_total(0, usize::MAX, 1, usize::MAX), Some(usize::MAX));
        assert_eq!(checked_total(0, usize::MAX, 2, usize::MAX), None);
        assert_eq!(checked_total(1, usize::MAX, 1, usize::MAX), None);
    }
}
