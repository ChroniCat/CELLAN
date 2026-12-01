//! Integer-order Bessel functions. The base-order I/K polynomials are the
//! approximations in Abramowitz & Stegun §9.8. Excel's rational J/Y base
//! approximations and the recurrence direction determine its rounding.

use super::ErrKind;

// A single synchronous formula evaluation must finish even for a 32-bit order.
// The underflow and overflow paths run before this per-recurrence work limit.
const MAX_RECURRENCE_STEPS: u64 = 1_000_000;

fn poly(x: f64, coefficients: &[f64]) -> f64 {
    coefficients.iter().rev().fold(0.0, |value, c| value * x + c)
}

fn i_base(x: f64, one: bool) -> f64 {
    if x < 3.75 {
        let y = (x / 3.75).powi(2);
        if one {
            x * poly(y, &[0.5, 0.87890594, 0.51498869, 0.15084934, 0.02658733, 0.00301532, 0.00032411])
        } else {
            poly(y, &[1.0, 3.5156229, 3.0899424, 1.2067492, 0.2659732, 0.0360768, 0.0045813])
        }
    } else {
        let coeffs: &[f64] = if one {
            &[0.39894228, -0.03988024, -0.00362018, 0.00163801, -0.01031555, 0.02282967, -0.02895312, 0.01787654, -0.00420059]
        } else {
            &[0.39894228, 0.01328592, 0.00225319, -0.00157565, 0.00916281, -0.02057706, 0.02635537, -0.01647633, 0.00392377]
        };
        x.exp() / x.sqrt() * poly(3.75 / x, coeffs)
    }
}

// J and Y share sine/cosine amplitudes at large x. Excel's J1 polynomial
// repeats the quadratic coefficient at degree three; Y1 uses the usual series.
fn jy_asymptotic(x: f64, one: bool, second_kind: bool) -> f64 {
    let z = 8.0 / x;
    let y = z * z;
    let (phase, p, q) = if one {
        let p = if second_kind {
            poly(y, &[1.0, 1.83105e-3, -3.516396496e-5, 2.457520174e-6, -2.40337019e-7])
        } else {
            poly(y, &[1.0, 1.83105e-3, -3.516396496e-5, -3.516396496e-5, 2.457520174e-6, -2.40337019e-7])
        };
        let q = poly(y, &[0.04687499995, -2.002690873e-4, 8.449199096e-6, -8.8228987e-7, 1.05787412e-7]);
        (x - 2.356194491, p, q)
    } else {
        let p = poly(y, &[1.0, -1.098628627e-3, 2.734510407e-5, -2.073370639e-6, 2.093887211e-7]);
        let q = poly(y, &[-0.01562499995, 1.430488765e-4, -6.911147651e-6, 7.621095161e-7, -9.34945152e-8]);
        (x - 0.785398164, p, q)
    };
    let (sin, cos) = phase.sin_cos();
    let wave = if second_kind { sin * p + z * cos * q } else { cos * p - z * sin * q };
    (0.636619772 / x).sqrt() * wave
}

fn j_base(x: f64, one: bool) -> f64 {
    if x >= 8.0 {
        return jy_asymptotic(x, one, false);
    }
    let y = x * x;
    if one {
        x * poly(y, &[72362614232.0, -7895059235.0, 242396853.1, -2972611.439, 15704.48260, -30.16036606])
            / poly(y, &[144725228442.0, 2300535178.0, 18583304.74, 99447.43394, 376.9991397, 1.0])
    } else {
        poly(y, &[57568490574.0, -13362590354.0, 651619640.7, -11214424.18, 77392.33017, -184.9052456])
            / poly(y, &[57568490411.0, 1029532985.0, 9494680.718, 59272.64853, 267.8532712, 1.0])
    }
}

fn y_base(x: f64, one: bool) -> f64 {
    if x >= 8.0 {
        return jy_asymptotic(x, one, true);
    }
    let y = x * x;
    if one {
        let rational = x * poly(y, &[-0.4900604943e13, 0.1275274390e13, -0.5153438139e11, 0.7349264551e9, -0.4237922726e7, 0.8511937935e4])
            / poly(y, &[0.2499580570e14, 0.4244419664e12, 0.3733650367e10, 0.2245904002e8, 0.1020426050e6, 0.3549632885e3, 1.0]);
        rational + 0.636619772 * (j_base(x, true) * x.ln() - 1.0 / x)
    } else {
        let rational = poly(y, &[-2957821389.0, 7062834065.0, -512359803.6, 10879881.29, -86327.92757, 228.4622733])
            / poly(y, &[40076544269.0, 745249964.8, 7189466.438, 47447.2647, 226.1030244, 1.0]);
        rational + 0.636619772 * j_base(x, false) * x.ln()
    }
}

fn k_base(x: f64, one: bool) -> f64 {
    if x <= 2.0 {
        let y = x * x / 4.0;
        if one {
            (0.5 * x).ln() * i_base(x, true)
                + poly(y, &[1.0, 0.15443144, -0.67278579, -0.18156897, -0.01919402, -0.00110404, -0.00004686]) / x
        } else {
            -(0.5 * x).ln() * i_base(x, false)
                + poly(y, &[-0.57721566, 0.42278420, 0.23069756, 0.03488590, 0.00262698, 0.00010750, 0.00000740])
        }
    } else {
        let coeffs: &[f64] = if one {
            &[1.25331414, 0.23498619, -0.03655620, 0.01504268, -0.00780353, 0.00325614, -0.00068245]
        } else {
            &[1.25331414, -0.07832358, 0.02189568, -0.01062446, 0.00587872, -0.00251540, 0.00053208]
        };
        (-x).exp() * poly(2.0 / x, coeffs) / x.sqrt()
    }
}

fn forward(x: f64, n: u32, base: fn(f64, bool) -> f64, modified: bool) -> f64 {
    let mut prev = base(x, false);
    if n == 0 { return prev; }
    let mut curr = base(x, true);
    for k in 1..n {
        if u64::from(k) > MAX_RECURRENCE_STEPS { return f64::NAN; }
        let next = (2.0 * k as f64 / x) * curr + if modified { prev } else { -prev };
        if !next.is_finite() || (next == 0.0 && curr == 0.0) { return next; }
        prev = curr;
        curr = next;
    }
    curr
}

fn miller(x: f64, n: u32, modified: bool) -> f64 {
    // Miller's downward recurrence. Normalize to I0 or J0 + 2 sum(J_{2k}) = 1.
    let extra = (40.0 * n as f64).sqrt() as u64;
    let start = if modified { 2 * (u64::from(n) + extra) } else { 2 * ((u64::from(n) + extra) / 2) };
    let (mut next, mut curr, mut result, mut sum) = (0.0, 1.0, 0.0, 0.0);
    for k in (1..=start).rev() {
        if start - k >= MAX_RECURRENCE_STEPS { return f64::NAN; }
        let prev = (2.0 * k as f64 / x) * curr + if modified { next } else { -next };
        if !prev.is_finite() { return f64::NAN; }
        next = curr;
        curr = prev;
        if curr.abs() > 1e10 {
            curr *= 1e-10;
            next *= 1e-10;
            sum *= 1e-10;
            result *= 1e-10;
        }
        if k == u64::from(n) { result = next; }
        if !modified && k % 2 == 1 { sum += curr; }
    }
    if modified { result / curr * i_base(x, false) } else { result / (2.0 * sum - curr) }
}

pub(super) fn evaluate(name: &str, x: f64, n: u32) -> Result<f64, ErrKind> {
    let ax = x.abs();
    // Excel rejects trigonometric arguments whose magnitude reaches 2^27.
    if ax >= 134217728.0 && matches!(name, "BESSELJ" | "BESSELY") {
        return Err(ErrKind::Num);
    }
    match name {
        "BESSELI" | "BESSELJ" => {
            let modified = name == "BESSELI";
            let value = if n <= 1 {
                if modified { i_base(ax, n == 1) } else { j_base(ax, n == 1) }
            } else if ax == 0.0 {
                0.0
            } else if !modified && ax > n as f64 {
                forward(ax, n, j_base, false)
            } else {
                // The first series term bounds J for x <= n. For I, also
                // bound the remaining positive terms by exp(x² / (4(n+1))).
                let order = n as f64;
                let log_bound = order * (0.5 * ax).ln() - super::dist::gamma_ln(order + 1.0)
                    + ax * ax / (4.0 * (order + 1.0));
                // Excel's fixed rescaling can still overflow for very small x.
                // Only skip the recurrence for underflows when its steps fit that scaling.
                if log_bound < -746.0 && 4.0 * (order + (40.0 * order).sqrt()) / ax < 1e10 {
                    0.0
                } else { miller(ax, n, modified) }
            };
            Ok(if x < 0.0 && n % 2 == 1 { -value } else { value })
        }
        _ if x <= 0.0 => Err(ErrKind::Num),
        "BESSELK" => Ok(forward(x, n, k_base, true)),
        _ => Ok(forward(x, n, y_base, false)),
    }
}
