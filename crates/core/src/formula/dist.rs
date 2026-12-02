//! 特殊函数与分布数值实现（不依赖第三方库）

// Sum erf directly near zero; in the tails erfc(x) = Q(1/2, x²) avoids cancellation.
fn erf_series(x: f64) -> f64 {
    let mut term = x;
    let mut sum = x;
    for k in 1..100 {
        term *= -x * x / k as f64;
        let add = term / (2 * k + 1) as f64;
        sum += add;
        if add.abs() <= sum.abs() * f64::EPSILON {
            break;
        }
    }
    std::f64::consts::FRAC_2_SQRT_PI * sum
}

pub fn erfc(x: f64) -> f64 {
    if x.abs() < 1.5 {
        return 1.0 - erf_series(x);
    }
    let tail = if x.abs() > 28.0 { 0.0 } else { gamma_q_cf(0.5, x * x) };
    if x < 0.0 { 2.0 - tail } else { tail }
}

pub fn erf(x: f64) -> f64 {
    if x.abs() < 1.5 { erf_series(x) } else { (1.0 - erfc(x.abs())).copysign(x) }
}

/// 标准正态密度
pub fn norm_pdf(x: f64) -> f64 {
    (-0.5 * x * x).exp() / (2.0 * std::f64::consts::PI).sqrt()
}

/// 标准正态分布函数
pub fn norm_cdf(x: f64) -> f64 {
    0.5 * erfc(-x / std::f64::consts::SQRT_2)
}

/// 标准正态分位数，使用 Acklam 初值并以实际尾部概率修正。
pub fn norm_inv(p: f64) -> f64 {
    if p <= 0.0 {
        return f64::NEG_INFINITY;
    }
    if p >= 1.0 {
        return f64::INFINITY;
    }
    const A: [f64; 6] = [
        -3.969683028665376e+01,
        2.209460984245205e+02,
        -2.759285104469687e+02,
        1.383577518672690e+02,
        -3.066479806614716e+01,
        2.506628277459239e+00,
    ];
    const B: [f64; 5] = [
        -5.447609879822406e+01,
        1.615858368580409e+02,
        -1.556989798598866e+02,
        6.680131188771972e+01,
        -1.328068155288572e+01,
    ];
    const C: [f64; 6] = [
        -7.784894002430293e-03,
        -3.223964580411365e-01,
        -2.400758277161838e+00,
        -2.549732539343734e+00,
        4.374664141464968e+00,
        2.938163982698783e+00,
    ];
    const D: [f64; 4] = [
        7.784695709041462e-03,
        3.224671290700398e-01,
        2.445134137142996e+00,
        3.754408661907416e+00,
    ];
    let plow = 0.02425;
    let estimate = if p < plow {
        let q = (-2.0 * p.ln()).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if p <= 1.0 - plow {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    };
    let z = estimate.abs();
    let correction = if z < 2.0 {
        // Center both probabilities at one half to keep small quantiles
        // accurate even at the adjacent representable probabilities.
        ((p - 0.5).abs() - 0.5 * erf(z / std::f64::consts::SQRT_2)) / norm_pdf(z)
    } else {
        // Q(z)/density(z) = z/2 times the scaled incomplete-gamma fraction.
        // A Newton update in log Q stays finite even for subnormal inputs,
        // and never subtracts an upper-tail probability from a rounded CDF.
        let a = 0.5 * z * z;
        let mills = 0.5 * z * gamma_q_fraction(0.5, a);
        let log_q = -a - 0.5 * std::f64::consts::TAU.ln() + mills.ln();
        (log_q - p.min(1.0 - p).ln()) * mills
    };
    (z + correction).copysign(estimate)
}

/// ln Γ(x)（Lanczos）
pub fn gamma_ln(x: f64) -> f64 {
    const COF: [f64; 6] = [
        76.18009172947146,
        -86.50532032941677,
        24.01409824083091,
        -1.231739572450155,
        0.1208650973866179e-2,
        -0.5395239384953e-5,
    ];
    let mut y = x;
    let tmp = x + 5.5;
    let tmp = tmp - (x + 0.5) * tmp.ln();
    let mut ser = 1.000000000190015;
    for c in COF {
        y += 1.0;
        ser += c / y;
    }
    -tmp + (2.5066282746310005 * ser / x).ln()
}

/// 不完全伽马 P(a,x)（级数展开）
fn gamma_p_series(a: f64, x: f64) -> f64 {
    let mut ap = a;
    let mut sum = 1.0 / a;
    let mut del = sum;
    for _ in 0..500 {
        ap += 1.0;
        del *= x / ap;
        sum += del;
        if del.abs() < sum.abs() * 1e-15 {
            break;
        }
    }
    sum * (-x + a * x.ln() - gamma_ln(a)).exp()
}

/// 不完全伽马 Q(a,x)（连分式）
fn gamma_q_cf(a: f64, x: f64) -> f64 {
    (-x + a * x.ln() - gamma_ln(a)).exp() * gamma_q_fraction(a, x)
}

fn gamma_q_fraction(a: f64, x: f64) -> f64 {
    const TINY: f64 = 1e-300;
    let mut b = x + 1.0 - a;
    let mut c = 1.0 / TINY;
    let mut d = 1.0 / b;
    let mut h = d;
    for i in 1..500 {
        let an = -(i as f64) * (i as f64 - a);
        b += 2.0;
        d = an * d + b;
        if d.abs() < TINY {
            d = TINY;
        }
        c = b + an / c;
        if c.abs() < TINY {
            c = TINY;
        }
        d = 1.0 / d;
        let del = d * c;
        h *= del;
        if (del - 1.0).abs() < 1e-15 {
            break;
        }
    }
    h
}

pub fn gamma_p(a: f64, x: f64) -> f64 {
    if x < 0.0 || a <= 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return 0.0;
    }
    if x < a + 1.0 {
        gamma_p_series(a, x)
    } else {
        1.0 - gamma_q_cf(a, x)
    }
}

pub fn gamma_q(a: f64, x: f64) -> f64 {
    if x < 0.0 || a <= 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return 1.0;
    }
    if x < a + 1.0 {
        1.0 - gamma_p_series(a, x)
    } else {
        gamma_q_cf(a, x)
    }
}

/// 不完全贝塔 I_x(a,b)
fn betacf(a: f64, b: f64, x: f64) -> f64 {
    const MAXIT: usize = 300;
    const EPS: f64 = 1e-15;
    const FPMIN: f64 = 1e-300;
    let qab = a + b;
    let qap = a + 1.0;
    let qam = a - 1.0;
    let mut c = 1.0;
    let mut d = 1.0 - qab * x / qap;
    if d.abs() < FPMIN {
        d = FPMIN;
    }
    d = 1.0 / d;
    let mut h = d;
    for m in 1..=MAXIT {
        let m = m as f64;
        let m2 = 2.0 * m;
        let aa = m * (b - m) * x / ((qam + m2) * (a + m2));
        d = 1.0 + aa * d;
        if d.abs() < FPMIN {
            d = FPMIN;
        }
        c = 1.0 + aa / c;
        if c.abs() < FPMIN {
            c = FPMIN;
        }
        d = 1.0 / d;
        h *= d * c;
        let aa = -(a + m) * (qab + m) * x / ((a + m2) * (qap + m2));
        d = 1.0 + aa * d;
        if d.abs() < FPMIN {
            d = FPMIN;
        }
        c = 1.0 + aa / c;
        if c.abs() < FPMIN {
            c = FPMIN;
        }
        d = 1.0 / d;
        let del = d * c;
        h *= del;
        if (del - 1.0).abs() < EPS {
            break;
        }
    }
    h
}

pub fn ibeta(a: f64, b: f64, x: f64) -> f64 {
    if a <= 0.0 || b <= 0.0 || !a.is_finite() || !b.is_finite() || !x.is_finite() {
        return f64::NAN;
    }
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let bt = (gamma_ln(a + b) - gamma_ln(a) - gamma_ln(b) + a * x.ln() + b * (1.0 - x).ln()).exp();
    if x < (a + 1.0) / (a + b + 2.0) {
        bt * betacf(a, b, x) / a
    } else {
        1.0 - bt * betacf(b, a, 1.0 - x) / b
    }
}

// Stirling remainder for log Γ(n), at positive integer n. Small n use exact
// factorials. Above 8 the first omitted Bernoulli term is below 4e-15.
fn factorial_stirling_error(n: f64) -> f64 {
    if n < 8.0 {
        let factorial = (1..n as u32).fold(1.0_f64, |f, i| f * i as f64);
        return factorial.ln() + n - ((n - 0.5) * n.ln() + 0.5 * std::f64::consts::TAU.ln());
    }
    let inv = 1.0 / n;
    let t = inv * inv;
    inv * (1.0/12.0 + t * (-1.0/360.0 + t * (1.0/1260.0 + t * (-1.0/1680.0
        + t * (1.0/1188.0 - t * (691.0/360360.0 - t/156.0))))))
}

/// log(1+u) - u for the binomial deviance near its mean.
fn log1pmx(u: f64) -> f64 {
    if u.abs() > 0.125 {
        return u.ln_1p() - u;
    }
    let mut power = -u * u;
    let mut sum = power * 0.5;
    for k in 3..40 {
        power *= -u;
        let term = power / k as f64;
        sum += term;
        if term.abs() <= f64::EPSILON * sum.abs() { break; }
    }
    sum
}

// DiDonato–Morris continued fraction for I_x(a,b), evaluated by modified
// Lentz iteration. delta = a - (a+b)x is nonnegative on this tail.
fn binomial_beta_fraction(a: f64, b: f64, x: f64, y: f64, delta: f64) -> f64 {
    let mut denom = (1.0 + delta) / (1.0 + 1.0 / a);
    let mut upper = denom;
    let mut lower = 0.0;
    for i in 1..=100_000 {
        let j = i as f64;
        let s = a + 2.0 * j - 1.0;
        let p = 1.0 + (j - 1.0) / a;
        let w = j * x * (b - j);
        let u = (p * (p + b / a)) * (a / s).powi(2) * (w * x);
        let v = w / s + j + ((a + j) / (a + 1.0 + 2.0 * j)) * (1.0 + delta + j * (1.0 + y));
        upper = v + u / upper;
        lower = 1.0 / (v + u * lower);
        let step = upper * lower;
        denom *= step;
        if (step - 1.0).abs() <= 3.0 * f64::EPSILON { break; }
    }
    1.0 / denom
}

/// Binomial CDF for interior k and p. Evaluate the incomplete beta prefactor
/// around its mode, avoiding subtraction of large, close log-gamma values.
pub(super) fn binomial_beta_cdf(k: f64, n: f64, p: f64) -> f64 {
    let a = n - k;
    let b = k + 1.0;
    // I_{1/2}(a,a) is exactly one half by symmetry.
    if a == b && p == 0.5 { return 0.5; }
    let total = n + 1.0;
    let q = 1.0 - p;
    let delta = if p < 0.5 { total.mul_add(p, -b) } else { (-total).mul_add(q, a) };
    let dev = |shape: f64, probability: f64, u: f64| {
        shape * if u < -0.5 {
            ((total / shape) * probability).ln() - u
        } else { log1pmx(u) }
    };
    let deviance = dev(a, q, -delta/a) + dev(b, p, delta/b);
    let correction = factorial_stirling_error(total) - factorial_stirling_error(a) - factorial_stirling_error(b);
    let scale = (a * (b / total) / std::f64::consts::TAU).sqrt() * (deviance + correction).exp();
    if scale == 0.0 {
        return if delta >= 0.0 { 0.0 } else { 1.0 };
    }
    if delta >= 0.0 {
        scale * binomial_beta_fraction(a, b, q, p, delta)
    } else {
        1.0 - scale * binomial_beta_fraction(b, a, p, q, -delta)
    }.clamp(0.0, 1.0)
}

/// 单调函数求逆（动态上下界外扩 + 相对误差二分）
pub fn invert_monotone<F: Fn(f64) -> f64>(
    f: F,
    target: f64,
    lo: f64,
    hi: f64,
    min_lo: Option<f64>,
    max_hi: Option<f64>,
    increasing: bool,
) -> f64 {
    let mut a = lo;
    let mut b = hi;
    let mut fa = f(a) - target;
    let mut fb = f(b) - target;
    if fa == 0.0 {
        return a;
    }
    if fb == 0.0 {
        return b;
    }
    if !fa.is_finite() || !fb.is_finite() {
        return f64::NAN;
    }

    // 根据单调方向动态外扩下界或上界，避免固定上界截断重尾分布（如 T.INV(0.99999, 1)、F.INV）
    let need_lower = |fa_v: f64| if increasing { fa_v > 0.0 } else { fa_v < 0.0 };
    let need_upper = |fb_v: f64| if increasing { fb_v < 0.0 } else { fb_v > 0.0 };

    if fa * fb > 0.0 {
        if need_lower(fa) {
            let mut step = (b - a).abs().max(1.0);
            for _ in 0..120 {
                if let Some(ml) = min_lo
                    && a <= ml
                {
                    break;
                }
                let next_a = match min_lo {
                    Some(ml) => (a - step).max(ml),
                    None => a - step,
                };
                if next_a == a || !next_a.is_finite() || next_a.abs() > 1e150 {
                    break;
                }
                let f_next = f(next_a) - target;
                if !f_next.is_finite() {
                    break;
                }
                if f_next == 0.0 {
                    return next_a;
                }
                b = a;
                fb = fa;
                a = next_a;
                fa = f_next;
                if fa * fb <= 0.0 {
                    break;
                }
                step *= 2.0;
            }
        } else if need_upper(fb) {
            let mut step = (b - a).abs().max(1.0);
            for _ in 0..120 {
                if let Some(mh) = max_hi
                    && b >= mh
                {
                    break;
                }
                let next_b = match max_hi {
                    Some(mh) => (b + step).min(mh),
                    None => b + step,
                };
                if next_b == b || !next_b.is_finite() || next_b.abs() > 1e150 {
                    break;
                }
                let f_next = f(next_b) - target;
                if !f_next.is_finite() {
                    break;
                }
                if f_next == 0.0 {
                    return next_b;
                }
                a = b;
                fa = fb;
                b = next_b;
                fb = f_next;
                if fa * fb <= 0.0 {
                    break;
                }
                step *= 2.0;
            }
        }
    }

    if fa * fb > 0.0 {
        return f64::NAN;
    }

    for _ in 0..200 {
        let m = 0.5 * (a + b);
        if m == a || m == b {
            return m;
        }
        let fm = f(m) - target;
        if !fm.is_finite() {
            return f64::NAN;
        }
        if fm == 0.0 || (b - a) <= 1e-14 * m.abs().max(1.0) {
            return m;
        }
        if fa * fm <= 0.0 {
            b = m;
        } else {
            a = m;
            fa = fm;
        }
    }
    0.5 * (a + b)
}

/// 单调函数求逆（自动推断单调方向，动态外扩上下界）
pub fn invert<F: Fn(f64) -> f64>(f: F, target: f64, lo: f64, hi: f64) -> f64 {
    let increasing = f(hi) >= f(lo);
    let min_lo = if lo == 0.0 { Some(0.0) } else { None };
    invert_monotone(f, target, lo, hi, min_lo, None, increasing)
}

/// 学生 t 分布 CDF（x 可以是任意实数，df>0）
pub fn t_cdf(t: f64, df: f64) -> f64 {
    let x = df / (df + t * t);
    let p = 0.5 * ibeta(df / 2.0, 0.5, x);
    if t > 0.0 {
        1.0 - p
    } else {
        p
    }
}

/// 学生 t 分布右尾概率 P(T >= t)（t >= 0 时无 1-p 精度损失）
pub fn t_sf(t: f64, df: f64) -> f64 {
    let x = df / (df + t * t);
    let p = 0.5 * ibeta(df / 2.0, 0.5, x);
    if t >= 0.0 {
        p
    } else {
        1.0 - p
    }
}

pub fn chisq_cdf(x: f64, df: f64) -> f64 {
    if x <= 0.0 {
        0.0
    } else {
        gamma_p(df / 2.0, x / 2.0)
    }
}

/// 卡方分布右尾概率 P(X >= x)（直接使用连分式避免 1-cdf 抵消）
pub fn chisq_sf(x: f64, df: f64) -> f64 {
    if x <= 0.0 {
        1.0
    } else {
        gamma_q(df / 2.0, x / 2.0)
    }
}

pub fn f_cdf(f: f64, d1: f64, d2: f64) -> f64 {
    if f <= 0.0 {
        0.0
    } else if d1 * f > d2 {
        1.0 - f_sf(f, d1, d2)
    } else {
        let x = d1 * f / (d1 * f + d2);
        ibeta(d1 / 2.0, d2 / 2.0, x)
    }
}

/// F 分布右尾概率 P(F >= f)（大 f 时无 1-x 精度损失）
pub fn f_sf(f: f64, d1: f64, d2: f64) -> f64 {
    if f <= 0.0 {
        1.0
    } else {
        let y = d2 / (d1 * f + d2);
        ibeta(d2 / 2.0, d1 / 2.0, y)
    }
}

pub fn beta_pdf(x: f64, a: f64, b: f64) -> f64 {
    if a <= 0.0 || b <= 0.0 || x < 0.0 || x > 1.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return if a <= 1.0 { f64::NAN } else { 0.0 };
    }
    if x == 1.0 {
        return if b <= 1.0 { f64::NAN } else { 0.0 };
    }
    ((gamma_ln(a + b) - gamma_ln(a) - gamma_ln(b)) + (a - 1.0) * x.ln() + (b - 1.0) * (1.0 - x).ln())
        .exp()
}

pub fn gamma_pdf(x: f64, a: f64) -> f64 {
    if a <= 0.0 || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return if a <= 1.0 { f64::NAN } else { 0.0 };
    }
    ((-gamma_ln(a)) + (a - 1.0) * x.ln() - x).exp()
}

pub fn chisq_pdf(x: f64, df: f64) -> f64 {
    if df <= 0.0 || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return if df < 2.0 {
            f64::NAN
        } else if df == 2.0 {
            0.5
        } else {
            0.0
        };
    }
    let k = df / 2.0;
    ((-x / 2.0) + (k - 1.0) * (x / 2.0).ln() - gamma_ln(k) - (2.0f64).ln()).exp().max(0.0)
}

pub fn t_pdf(t: f64, df: f64) -> f64 {
    let log_pdf = gamma_ln((df + 1.0) / 2.0)
        - gamma_ln(df / 2.0)
        - 0.5 * (df * std::f64::consts::PI).ln()
        - 0.5 * (df + 1.0) * (t * t / df).ln_1p();
    log_pdf.exp()
}

pub fn f_pdf(f: f64, d1: f64, d2: f64) -> f64 {
    if d1 <= 0.0 || d2 <= 0.0 || f < 0.0 {
        return f64::NAN;
    }
    if f == 0.0 {
        return if d1 < 2.0 {
            f64::NAN
        } else if d1 == 2.0 {
            1.0
        } else {
            0.0
        };
    }
    let a = d1 / 2.0;
    let b = d2 / 2.0;
    let log_pdf = gamma_ln(a + b) - gamma_ln(a) - gamma_ln(b)
        + a * (d1 / d2).ln()
        + (a - 1.0) * f.ln()
        - (a + b) * (1.0 + d1 * f / d2).ln();
    log_pdf.exp()
}
