use super::{ErrKind, EtsFit};

// Excel's additive models search a finite set of coefficient combinations.
// Each triplet was identified by replaying innovations and comparing the four
// error statistics against native Excel on independent nonconstant histories.
type Rates = (f64, f64, f64);

const HOLT: &[Rates] = &[
    (0.002, 0.001, f64::EPSILON), (0.1, 0.001, f64::EPSILON), (0.1, 0.099, f64::EPSILON),
    (0.126, 0.001, f64::EPSILON), (0.126, 0.125, f64::EPSILON), (0.166667, 0.0833333, f64::EPSILON),
    (0.25, 0.001, f64::EPSILON), (0.25, 0.249, f64::EPSILON), (0.333333, 0.166667, f64::EPSILON),
    (0.5, 0.001, f64::EPSILON), (0.5, 0.25, f64::EPSILON), (0.5, 0.499, f64::EPSILON),
    (0.666667, 0.166667, f64::EPSILON), (0.666667, 0.5, f64::EPSILON), (0.75, 0.001, f64::EPSILON),
    (0.75, 0.749, f64::EPSILON), (0.833333, 0.0833333, f64::EPSILON), (0.833333, 0.75, f64::EPSILON),
    (0.9, 0.001, f64::EPSILON), (0.9, 0.899, f64::EPSILON), (0.998, 0.099, f64::EPSILON),
    (0.998, 0.249, f64::EPSILON), (0.998, 0.499, f64::EPSILON), (0.998, 0.749, f64::EPSILON),
    (0.998, 0.899, f64::EPSILON),
];
const SEASONAL: &[Rates] = &[
    (0.002, 0.001, 0.125), (0.002, 0.001, 0.25), (0.002, 0.001, 0.5), (0.002, 0.001, 0.75),
    (0.126, 0.001, 0.001), (0.126, 0.125, 0.001), (0.166667, 0.0833333, 0.0833333),
    (0.25, 0.001, 0.749), (0.25, 0.249, 0.749), (0.251, 0.001, 0.001), (0.251, 0.001, 0.25),
    (0.251, 0.25, 0.001), (0.251, 0.25, 0.25), (0.333333, 0.166667, 0.166667),
    (0.333333, 0.166667, 0.5), (0.5, 0.001, 0.499), (0.5, 0.25, 0.001), (0.5, 0.25, 0.25),
    (0.5, 0.499, 0.499), (0.501, 0.001, 0.001), (0.501, 0.5, 0.001), (0.666667, 0.166667, 0.166667),
    (0.666667, 0.5, 0.166667), (0.75, 0.001, 0.249), (0.75, 0.749, 0.249), (0.751, 0.001, 0.001),
    (0.751, 0.75, 0.001), (0.833333, 0.0833333, 0.0833333), (0.833333, 0.75, 0.0833333),
    (0.9, 0.001, 0.099), (0.9, 0.899, 0.099), (0.998, 0.099, 0.001), (0.998, 0.249, 0.001),
    (0.998, 0.499, 0.001), (0.998, 0.749, 0.001), (0.998, 0.899, 0.001),
];

fn slope(n: usize, value: impl Fn(usize) -> f64) -> f64 {
    if n < 2 { return 0.0; }
    let middle = (n - 1) as f64 / 2.0;
    let origin = value(0);
    let cross = (0..n).map(|i| (i as f64 - middle) * (value(i) - origin)).sum::<f64>();
    cross / (n as f64 * (n as f64 * n as f64 - 1.0) / 12.0)
}

#[derive(Clone)]
struct State {
    level: f64,
    trend: f64,
    season: Vec<f64>,
}

impl State {
    fn forecast(&self, index: usize, horizon: usize) -> f64 {
        self.level + horizon as f64 * self.trend + self.season[index % self.season.len()]
    }

    fn observe(&mut self, i: usize, value: f64, (alpha, beta, gamma): Rates) -> f64 {
        let phase = i % self.season.len();
        let innovation = value - self.forecast(i, 1);
        self.level += self.trend + alpha * innovation;
        self.trend += beta * innovation;
        if self.season.len() > 1 { self.season[phase] += gamma * innovation; }
        innovation
    }
}

// Short series are extended by carrying their observed seasonal positions
// forward with the mean of the within-position slopes. This keeps a genuine
// linear trend plus any periodic pattern exact, including partial cycles.
fn history(values: &[f64], period: usize) -> std::borrow::Cow<'_, [f64]> {
    let n = values.len();
    let needed = if period == 1 && n >= 4 { 7 } else { 3 * period + period.div_ceil(2) };
    if n >= needed || (period == 1 && n < 4) { return values.into(); }
    let drift = (0..period).map(|phase| {
        let count = (n - phase).div_ceil(period);
        slope(count, |j| values[phase + j * period]) / period as f64
    }).sum::<f64>() / period as f64;
    let block = period.max(2);
    let mut extended = values.to_vec();
    for t in n..needed {
        let lag = t / block * block;
        extended.push(values[t - lag] + lag as f64 * drift);
    }
    extended.into()
}

fn initial_state(values: &[f64], m: usize) -> State {
    let n = values.len();
    let mut season = vec![0.0; m];
    if m > 1 {
        // Up to three cycles supply the initial phase deviations from their
        // moving average. The two-cycle window removes the underlying trend.
        let window = 2 * m;
        let samples = (n - window).min(3 * m);
        let offset = (m - 2) / 2;
        let mut sum = values[..window].iter().sum::<f64>();
        let mut counts = vec![0; m];
        for t in 0..samples {
            let phase = (t + offset) % m;
            season[phase] += values[t + offset] - sum / window as f64;
            counts[phase] += 1;
            if t + 1 < samples { sum += values[t + window] - values[t]; }
        }
        for (s, count) in season.iter_mut().zip(counts) { *s /= count as f64; }
        let mean = season.iter().sum::<f64>() / m as f64;
        for s in &mut season { *s -= mean; }
    }
    let trend = slope(n, |i| values[i] - season[i % m]);
    State { level: values[0] - season[0] - trend, trend, season }
}

fn validation_len(n: usize, m: usize) -> usize {
    if n <= 10 { 0 } else { (2 * n / 5).min(10.max(2 * m).max(n.div_ceil(5))) }
}

fn search_cost(
    initial: &State,
    series: &[f64],
    cut: usize,
    rates: Rates,
    check_abort: &mut dyn FnMut() -> bool,
) -> Option<f64> {
    let mut state = initial.clone();
    let mut cost = 0.0;
    for (i, &y) in series[..cut].iter().enumerate() {
        if (i & 1023) == 1023 && check_abort() {
            return None;
        }
        cost += state.observe(i, y, rates).powi(2);
    }
    for (j, &y) in series[cut..].iter().enumerate() {
        if (j & 1023) == 1023 && check_abort() {
            return None;
        }
        cost += (y - state.forecast(cut + j, j + 1)).powi(2);
    }
    Some(cost)
}

#[allow(dead_code)]
pub(super) fn ets_fit(values: &[f64], m: usize) -> Result<EtsFit, ErrKind> {
    ets_fit_cancellable(values, m, &mut || false)
}

pub(super) fn ets_fit_cancellable(
    values: &[f64],
    m: usize,
    check_abort: &mut dyn FnMut() -> bool,
) -> Result<EtsFit, ErrKind> {
    let n = values.len();
    if n < 2 { return Err(ErrKind::Num); }
    if check_abort() {
        return Err(ErrKind::Value);
    }
    let extended = history(values, m);
    let initial = initial_state(&extended, m);
    let cut = extended.len() - validation_len(extended.len(), m);
    let mut best = if m == 1 { (0.9, 0.001, f64::EPSILON) } else { (0.751, 0.001, 0.001) };
    let mut cost = search_cost(&initial, &extended, cut, best, check_abort).ok_or(ErrKind::Value)?;
    if n == 3 && cost > 0.0 {
        // The lone curvature cannot identify two separate smoothing rates.
        best = (0.1, 0.099, f64::EPSILON);
    } else if cost > 0.0 {
        for &rates in if m == 1 { HOLT } else { SEASONAL } {
            if check_abort() {
                return Err(ErrKind::Value);
            }
            let next = search_cost(&initial, &extended, cut, rates, check_abort)
                .ok_or(ErrKind::Value)?;
            if next < cost { cost = next; best = rates; }
        }
    }

    let initial_trend = initial.trend;
    let mut state = initial;
    let validation = validation_len(n, m);
    let start = if validation == 0 { 0 } else { n - validation };
    let mut all_squares = 0.0;
    let (mut squares, mut absolute, mut relative) = (0.0, 0.0, 0.0);
    // A stable local trend has a magnitude exceeding its recent dispersion.
    // Excel checks all updated slopes on short histories. On a longer series
    // it skips the first half including the slope at the midpoint.
    let trend_start = if n <= 10 { 1 } else { n / 2 + 1 };
    let (mut trend_mean, mut trend_m2) = (0.0, 0.0);
    for (i, &y) in values.iter().enumerate() {
        if (i & 2047) == 2047 && check_abort() {
            return Err(ErrKind::Value);
        }
        let prediction = state.forecast(i, 1);
        let error = state.observe(i, y, best);
        if i >= trend_start {
            let delta = state.trend - trend_mean;
            trend_mean += delta / (i - trend_start + 1) as f64;
            trend_m2 += delta * (state.trend - trend_mean);
        }
        all_squares += error * error;
        if i >= start {
            squares += error * error;
            absolute += error.abs();
            let denominator = y.abs() + prediction.abs();
            if denominator > 0.0 { relative += 2.0 * error.abs() / denominator; }
        }
    }
    let count = (n - start) as f64;
    let mae = absolute / count;
    let train = if start == 0 { n } else { start };
    let naive = values[..train].windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f64>() / (train - 1) as f64;
    let (alpha, mut beta, gamma) = best;
    let k = (n - trend_start) as f64;
    if k >= 2.0 {
        // Native normalization differs when the long history has a single
        // middle observation. These factors were measured on both parities
        // by varying the slope while holding the residual process fixed.
        let scale_sq = if n <= 10 || n % 2 == 0 { ((k + 1.0) / k).powi(2) }
            else { k * (k - 1.0) / (k * (k - 1.0) + 1.0) };
        if trend_mean * trend_mean <= scale_sq * trend_m2 / k {
            state.level = values[n - 1] - state.season[(n - 1) % m];
            state.trend = initial_trend;
            beta = 0.001;
        }
    }
    Ok(EtsFit {
        alpha, beta, gamma, level: state.level, trend: state.trend, season: state.season,
        mae, rmse: (squares / count).sqrt(), innovation_rmse: (all_squares / n as f64).sqrt(),
        mase: if naive > 0.0 { mae / naive } else { 0.0 }, smape: relative / count, n,
    })
}
