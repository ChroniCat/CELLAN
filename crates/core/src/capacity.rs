//! 在创建矩阵或扩充缓冲前核算实际用量。各入口决定单位、上限和失败处理。

/// 一组等宽项目加入后已用的总量，恰好达到上限也可接受。
/// 已用量、每项用量和上限使用同一单位（例如单元格数或字节数）。
#[inline]
#[must_use]
pub fn checked_total(used: usize, count: usize, per_item: usize, limit: usize) -> Option<usize> {
    let total = used.checked_add(count.checked_mul(per_item)?)?;
    (total <= limit).then_some(total)
}

/// 单次报表布局的工作量预算。按当前算法必须同时持有的槽位估算，
/// 不涵盖源记录、变长文本、分配器或进程总内存。
pub(crate) const REPORT_LAYOUT_BYTES: usize = 128 * 1024 * 1024;

#[inline]
pub(crate) fn report_add<T>(used: usize, rows: usize, cols: usize) -> anyhow::Result<usize> {
    let limit = REPORT_LAYOUT_BYTES;
    #[cfg(test)]
    let limit = expansion_cost::limit("report.layout", limit);
    let total = checked_total(0, rows, cols, usize::MAX)
        .and_then(|slots| checked_total(used, slots, size_of::<T>(), limit))
        .ok_or_else(|| anyhow::anyhow!("报表超过单次 128 MiB 布局预算，请减少分组、值列或展开的项目数"))?;
    #[cfg(test)]
    expansion_cost::peak("report.bytes", total);
    Ok(total)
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

#[cfg(test)]
pub(crate) mod expansion_cost {
    use std::{cell::RefCell, collections::HashMap};

    #[derive(Default)]
    pub(crate) struct Readings {
        counters: HashMap<&'static str, usize>,
        cap: Option<(&'static str, usize)>,
    }

    impl Readings {
        pub(crate) fn get(&self, name: &'static str) -> usize {
            self.counters.get(name).copied().unwrap_or(0)
        }
    }

    thread_local! {
        static HERE: RefCell<Option<Readings>> = const { RefCell::new(None) };
    }

    // 只用于不跨线程的测量。Roll back the override on panic too.
    pub(crate) fn observe<T>(cap: Option<(&'static str, usize)>, f: impl FnOnce() -> T) -> (T, Readings) {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) { HERE.set(None); }
        }
        assert!(HERE.with_borrow(Option::is_none));
        let _reset = Reset;
        HERE.set(Some(Readings { cap, ..Readings::default() }));
        let result = f();
        let readings = HERE.take().unwrap();
        (result, readings)
    }

    pub(crate) fn limit(key: &'static str, normal: usize) -> usize {
        HERE.with_borrow(|r| r.as_ref().and_then(|r| r.cap)
            .filter(|(k, _)| *k == key).map_or(normal, |(_, n)| normal.min(n)))
    }

    pub(crate) fn add(key: &'static str, n: usize) {
        HERE.with_borrow_mut(|r| {
            if let Some(r) = r { *r.counters.entry(key).or_default() += n; }
        });
    }

    pub(crate) fn peak(key: &'static str, n: usize) {
        HERE.with_borrow_mut(|r| {
            if let Some(r) = r {
                let value = r.counters.entry(key).or_default();
                *value = (*value).max(n);
            }
        });
    }
}
