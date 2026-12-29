//! Count occupied cells in many target ranges without expanding whole rows or
//! subtracting every write from every target. All external bounds are inclusive.
use super::Rect;
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegionCoverage {
    Disjoint,
    Partial,
    Full,
}

impl RegionCoverage {
    /// Classify against a single write, normalizing the gesture once. Callers
    /// that only need a veto can short-circuit without building a result vector.
    pub(crate) fn by_rectangle(write: Rect) -> impl Fn(Rect) -> Self {
        let write = ordered(write);
        move |target| {
            let target = ordered(target);
            match intersection(target, write) {
                None => Self::Disjoint,
                Some(overlap) if overlap == target => Self::Full,
                Some(_) => Self::Partial,
            }
        }
    }

    fn from_area(area: u128, (top, left, bottom, right): Rect) -> Self {
        let total = (u128::from(bottom - top) + 1) * (u128::from(right - left) + 1);
        debug_assert!(area <= total);
        if area == 0 {
            Self::Disjoint
        } else if area == total {
            Self::Full
        } else {
            Self::Partial
        }
    }
}

fn ordered((a, b, y, x): Rect) -> Rect {
    (a.min(y), b.min(x), a.max(y), b.max(x))
}

fn intersection((a, b, y, x): Rect, (t, l, h, r): Rect) -> Option<Rect> {
    let pair = (a.max(t), b.max(l), y.min(h), x.min(r));
    (pair.0 <= pair.2 && pair.1 <= pair.3).then_some(pair)
}

fn ordered_points(points: &[(u32, u32)]) -> Cow<'_, [(u32, u32)]> {
    if points.windows(2).all(|w| w[0] < w[1]) {
        return Cow::Borrowed(points);
    }
    let mut result = points.to_vec();
    result.sort_unstable();
    result.dedup();
    Cow::Owned(result)
}

/// Classify each target against the union of the submitted cells and rectangles.
/// Target order is retained. Points need not be sorted or unique. Reverse gestures,
/// overlapping ranges and duplicate writes count the same cell only once.
///
/// With K target and write ranges, the sweep uses O(K) storage and
/// O((K + points.len()) log(K + 1)) time after ordering the points.
pub fn region_coverage(
    targets: &[Rect],
    points: &[(u32, u32)],
    rects: &[Rect],
) -> Vec<RegionCoverage> {
    use RegionCoverage::{Disjoint, Full};
    if targets.is_empty() || points.is_empty() && rects.is_empty() {
        return vec![Disjoint; targets.len()];
    }
    // Uniform writes and single cells don't need an index.
    let single = match (points, rects) {
        ([], [r]) => Some(*r),
        ([(r, c)], []) => Some((*r, *c, *r, *c)),
        _ => None,
    };
    if let Some(rect) = single {
        return targets.iter().copied().map(RegionCoverage::by_rectangle(rect)).collect();
    }

    let targets: Vec<_> = targets.iter().copied().map(ordered).collect();
    let bounds = targets
        .iter()
        .fold(targets[0], |(a, b, y, x), &(t, l, h, r)| {
            (a.min(t), b.min(l), y.max(h), x.max(r))
        });
    let writes: Vec<_> = rects
        .iter()
        .filter_map(|&r| intersection(ordered(r), bounds))
        .collect();
    let points = ordered_points(points);
    let lo = points.partition_point(|p| p.0 < bounds.0);
    let hi = points.partition_point(|p| p.0 <= bounds.2);
    let points = &points[lo..hi];
    if writes.is_empty() {
        if points.is_empty() {
            return vec![Disjoint; targets.len()];
        }
        if targets.len() == 1 {
            let hits = points
                .iter()
                .filter(|p| p.1 >= bounds.1 && p.1 <= bounds.3)
                .count();
            return vec![RegionCoverage::from_area(hits as u128, bounds)];
        }
    } else if targets.len() == 1 && writes.contains(&bounds) {
        return vec![Full];
    }
    sweep(&targets, points, &writes)
}

#[derive(Clone, Copy)]
enum Event {
    Write(Rect, bool),
    Measure(usize, bool),
}

fn sweep(targets: &[Rect], points: &[(u32, u32)], writes: &[Rect]) -> Vec<RegionCoverage> {
    let n = 2 * (targets.len() + writes.len());
    let mut xs = Vec::with_capacity(n);
    for &(_, l, _, r) in targets.iter().chain(writes) {
        xs.extend([u64::from(l), u64::from(r) + 1]);
    }
    xs.sort_unstable();
    xs.dedup();
    let mut events = Vec::with_capacity(n);
    for &rect in writes {
        events.push((u64::from(rect.0), Event::Write(rect, true)));
        events.push((u64::from(rect.2) + 1, Event::Write(rect, false)));
    }
    for (i, rect) in targets.iter().enumerate() {
        events.push((u64::from(rect.0), Event::Measure(i, true)));
        events.push((u64::from(rect.2) + 1, Event::Measure(i, false)));
    }
    events.sort_unstable_by_key(|v| v.0);

    let mut tree = Columns {
        nodes: vec![Node::default(); 4 * (xs.len() - 1)],
        xs: &xs,
    };
    let root = Span {
        id: 1,
        lo: 0,
        hi: xs.len() - 1,
    };
    let mut result = vec![RegionCoverage::Disjoint; targets.len()];
    let mut starts = vec![0; targets.len()];
    let mut cells = points.iter().peekable();
    for (row, event) in events {
        // Events at row R observe the prefix strictly above R. Points in R
        // are consumed only after all write edges starting or ending there.
        while let Some(&&(_, c)) = cells.peek().filter(|p| u64::from(p.0) < row) {
            let col = u64::from(c);
            if xs[0] <= col && col < xs[root.hi] {
                tree.add_point(root, col);
            }
            cells.next();
        }
        match event {
            Event::Write((_, l, _, r), enter) => {
                tree.update(root, row, u64::from(l), u64::from(r) + 1, enter)
            }
            Event::Measure(i, enter) => {
                let (_, l, _, r) = targets[i];
                let area = tree.area(root, row, u64::from(l), u64::from(r) + 1);
                if enter {
                    starts[i] = area;
                } else {
                    result[i] = RegionCoverage::from_area(area - starts[i], targets[i]);
                }
            }
        }
    }
    result
}

// Child clocks advance only when the parent isn't entirely covered. While a
// parent covers its span, child intervals can still start or end. Their widths
// will be correct the instant the parent stops covering the span.
#[derive(Clone, Copy, Default)]
struct Node {
    cover: usize,
    width: u64,
    area: u128,
    last: u64,
    masked: u64,
}

impl Node {
    fn advance(&mut self, row: u64) -> u64 {
        let height = row - self.last;
        self.last = row;
        self.area += u128::from(height) * u128::from(self.width);
        if self.cover != 0 {
            self.masked += height;
        }
        row - self.masked
    }
}

#[derive(Clone, Copy)]
struct Span {
    id: usize,
    lo: usize,
    hi: usize,
}
impl Span {
    fn children(self) -> (Self, Self) {
        let mid = (self.lo + self.hi) / 2;
        (
            Self {
                id: self.id * 2,
                lo: self.lo,
                hi: mid,
            },
            Self {
                id: self.id * 2 + 1,
                lo: mid,
                hi: self.hi,
            },
        )
    }
}

struct Columns<'a> {
    nodes: Vec<Node>,
    xs: &'a [u64],
}

#[cfg(test)]
thread_local! {
    pub(super) static COVERAGE_UPDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Columns<'_> {
    // Called only on intersecting spans. Every edge is a compressed boundary.
    fn update(&mut self, span: Span, row: u64, l: u64, r: u64, enter: bool) {
        #[cfg(test)]
        COVERAGE_UPDATES.set(COVERAGE_UPDATES.get() + 1);
        let Span { id, lo, hi } = span;
        let local = self.nodes[id].advance(row);
        if l <= self.xs[lo] && self.xs[hi] <= r {
            if enter {
                self.nodes[id].cover += 1;
            } else {
                self.nodes[id].cover -= 1;
            }
        } else {
            let (left, right) = span.children();
            let mid = self.xs[right.lo];
            if l < mid {
                self.update(left, local, l, r, enter);
            }
            if mid < r {
                self.update(right, local, l, r, enter);
            }
        }
        self.nodes[id].width = if self.nodes[id].cover > 0 {
            self.xs[hi] - self.xs[lo]
        } else if lo + 1 == hi {
            0
        } else {
            self.nodes[2 * id].width + self.nodes[2 * id + 1].width
        };
    }

    fn area(&mut self, span: Span, row: u64, l: u64, r: u64) -> u128 {
        let Span { id, lo, hi } = span;
        let local = self.nodes[id].advance(row);
        if l <= self.xs[lo] && self.xs[hi] <= r {
            return self.nodes[id].area;
        }
        let width = self.xs[hi].min(r) - self.xs[lo].max(l);
        let mut total = u128::from(self.nodes[id].masked) * u128::from(width);
        let (left, right) = span.children();
        let mid = self.xs[right.lo];
        if l < mid {
            total += self.area(left, local, l, r);
        }
        if mid < r {
            total += self.area(right, local, l, r);
        }
        total
    }

    // A point contributes one unit to the running area of each ancestor
    // exactly when no active rectangle covers it. It doesn't affect widths.
    fn add_point(&mut self, span: Span, col: u64) -> bool {
        if self.nodes[span.id].cover != 0 {
            return false;
        }
        if span.lo + 1 < span.hi {
            let (left, right) = span.children();
            let next = if col < self.xs[right.lo] { left } else { right };
            if !self.add_point(next, col) {
                return false;
            }
        }
        self.nodes[span.id].area += 1;
        true
    }
}
