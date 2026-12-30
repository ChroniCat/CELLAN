//! Finite, phase-preserving pattern ranges for clipped screen and print output.

/// Emit ticks in [lo, hi), keeping the original index for offset dot rows.
/// Index arithmetic also works where adding a small step to an f32 no longer advances.
pub fn ticks(origin: f32, step: f32, lo: f32, hi: f32) -> impl Iterator<Item = (u64, f32)> {
    let origin = f64::from(origin);
    let step = f64::from(step);
    let index = |coord: f32| ((f64::from(coord) - origin) / step).ceil() as u64;
    let end = if step > 0.0 && hi.is_finite() && lo.is_finite() && origin.is_finite() {
        index(hi)
    } else {
        0
    };
    (index(lo)..end).map(move |i| (i, (origin + i as f64 * step) as f32))
}

/// Lines with x + y (or x - y, when mirrored) constant. The intercept
/// remains anchored to the uncut cell even after scrolling or a page break.
pub fn diagonals(
    anchor: (f32, f32),
    clip: [f32; 4],
    step: f32,
    mirrored: bool,
    mut line: impl FnMut(f32, f32, f32, f32),
) {
    let [left, bottom, right, top] = clip;
    if left >= right || bottom >= top {
        return;
    }
    let sign = if mirrored { -1.0 } else { 1.0 };
    let (lo, hi) = if mirrored {
        (-top, -bottom)
    } else {
        (bottom, top)
    };
    let origin = f64::from(anchor.0) + f64::from(sign * anchor.1);
    let first = f64::from(left) + f64::from(lo);
    let offset = (origin - first).rem_euclid(f64::from(step)) as f32;
    let (w, h) = (right - left, hi - lo);
    for (_, d) in ticks(offset, step, 0.0, w + h) {
        let x0 = (d - h).max(0.0);
        let x1 = d.min(w);
        if x1 > x0 {
            line(
                left + x0,
                sign * (lo + d - x0),
                left + x1,
                sign * (lo + d - x1),
            );
        }
    }
}
