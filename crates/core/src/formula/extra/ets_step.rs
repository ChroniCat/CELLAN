//! Infer the sampling interval from consecutive observation times.
use super::ErrKind;

#[derive(Clone, Copy)]
struct Bin {
    index: f64,
    start: usize,
    end: usize,
}

impl Bin {
    fn count(self) -> usize {
        self.end - self.start
    }
}

fn interval(gaps: &[f64], times: &[f64]) -> Result<f64, ErrKind> {
    let first_gap = times[1] - times[0];
    let n = gaps.len();
    let min = gaps[0];
    let range = gaps[n - 1] - min;
    if range == 0.0 {
        return Ok(min);
    }
    // A single outlying interval, or fewer than 15% on longer histories,
    // does not displace an otherwise regular sampling interval.
    let dominant = |count: usize| count as f64 > 0.85 * n as f64 || (n > 2 && count >= n - 1);
    let median = gaps[n / 2];
    let identical = gaps.partition_point(|&x| x <= median) - gaps.partition_point(|&x| x < median);
    if dominant(identical) {
        return Ok(median);
    }

    let divisions = (range / (0.04 * min)).floor() + 1.0;
    let width = range / divisions;
    if width <= 0.0 || !width.is_finite() {
        return Err(ErrKind::Num);
    }
    let mut bins: Vec<Bin> = Vec::new();
    for (i, gap) in gaps.iter().enumerate() {
        let index = ((gap - min) / width).floor();
        if let Some(bin) = bins.last_mut()
            && bin.index == index
        {
            bin.end = i + 1;
        } else {
            bins.push(Bin {
                index,
                start: i,
                end: i + 1,
            });
        }
    }
    let value = |index: f64, bin: Option<Bin>| {
        if let Some(b) = bin
            && gaps[b.start] == gaps[b.end - 1]
        {
            return gaps[b.start];
        }
        min + index * width
    };
    let mode = *bins
        .iter()
        .reduce(|a, b| if b.count() > a.count() { b } else { a })
        .unwrap();
    if dominant(mode.count()) || divisions <= 3.0 {
        return Ok(value(mode.index, Some(mode)));
    }
    if n == 2 {
        return Err(ErrKind::Num);
    }

    // Include empty bin centers: tightly clustered observations may imply a
    // representative interval between two measured gaps. Support can increase
    // only where a bin first enters the 10% window. Inspect those boundaries
    // and the occupied bins, even for timelines with very large missing spans.
    let offset = min / width;
    let mut centers = vec![0.0];
    for b in &bins {
        let entry = ((b.index - 0.1 * offset) / 1.1).floor().max(0.0);
        centers.extend([b.index, entry, entry + 1.0]);
    }
    centers.sort_unstable_by(f64::total_cmp);
    centers.dedup();
    let mut best = (0, 0);
    let mut selected = None;
    let mut occupied_support = 0;
    for k in centers {
        if k > divisions {
            break;
        }
        let radius = 0.1 * (offset + k);
        let lo = bins.partition_point(|b| k - b.index > radius);
        let hi = bins.partition_point(|b| b.index - k <= radius);
        if lo >= hi {
            continue;
        }
        let count = bins[hi - 1].end - bins[lo].start;
        if count <= n / 2 {
            continue;
        }
        let position = bins.partition_point(|b| b.index < k);
        let bin = bins.get(position).copied().filter(|b| b.index == k);
        if bin.is_some() {
            occupied_support = occupied_support.max(count);
        }
        if n == 3 && count < n {
            // With four observations a pair can establish the interval only
            // from its lower end. Retain the chronological first gap for the
            // case where binning puts a second interval just outside 10%.
            let Some(b) = bin else {
                continue;
            };
            if bins[hi - 1].end - b.start <= n / 2
                || (k == 0.0 && first_gap != min && gaps[1] > 1.1 * min)
            {
                continue;
            }
        }
        let rank = (count, bin.map_or(0, Bin::count));
        if rank > best {
            best = rank;
            selected = Some((k, value(k, bin)));
        }
    }
    let (center, step) = selected.ok_or(ErrKind::Num)?;
    if best.0 < n {
        // An empty bin cannot resolve an even split with just one extra vote.
        // On an odd history the same ambiguity arises when the winning
        // window picks up a lower modal cluster containing half the intervals.
        let lower_cluster = mode.count() >= 2
            && mode.index < center
            && center - mode.index <= 0.1 * (offset + center);
        let split = mode.count() == n / 2 && (n % 2 == 0 || lower_cluster);
        if split && occupied_support <= n / 2 && best.0 == n / 2 + 1 {
            return Err(ErrKind::Num);
        }
        // When only part of the histogram supports the selected interval,
        // the original chronology must witness it at the start or across two
        // successive gaps. The bounds are inclusive for both observations.
        let in_window = |gap| 0.9 * step <= gap && gap <= 1.1 * step;
        if !in_window(first_gap)
            && !times
                .windows(3)
                .any(|t| in_window(t[1] - t[0]) && in_window(t[2] - t[1]))
        {
            return Err(ErrKind::Num);
        }
    }
    Ok(step)
}

pub(super) fn ets_timeline_step(gaps: &[f64], times: &[f64]) -> Result<f64, ErrKind> {
    let step = interval(gaps, times)?;
    let expected = ((times[times.len() - 1] - times[0]) / step).round() + 1.0;
    if (times.len() as f64) < 0.7 * expected {
        Err(ErrKind::Num)
    } else {
        Ok(step)
    }
}
