//! Least squares via streaming Givens rotations. Keeping R and Qᵀy avoids
//! storing a second copy of the observations or squaring the condition number.
use super::ErrKind;

pub(super) struct Fit {
    pub slopes: Vec<f64>,
    pub intercept: f64,
    pub slope_errors: Vec<f64>,
    pub intercept_error: f64,
}

pub(super) fn fit(
    ys: &[f64],
    xs: &[Vec<f64>],
    with_const: bool,
    p: usize,
    square: usize,
) -> Result<Fit, ErrKind> {
    let k = p - usize::from(with_const);
    let mut centers = vec![0.0; k];
    let mut scales = vec![0.0_f64; k];
    if with_const {
        for (i, row) in xs.iter().enumerate() {
            for j in 0..k {
                centers[j] += (row[j] - centers[j]) / (i + 1) as f64;
            }
        }
    }
    for row in xs {
        for j in 0..k {
            scales[j] = scales[j].max((row[j] - centers[j]).abs());
        }
    }
    if scales.iter().any(|s| *s == 0. || !s.is_finite()) {
        return Err(ErrKind::Num);
    }
    let mut r = vec![0.0_f64; square];
    let mut rhs = vec![0.0; p];
    let mut row = vec![0.0; p];
    for (x, &y) in xs.iter().zip(ys) {
        for j in 0..k {
            row[j] = (x[j] - centers[j]) / scales[j];
        }
        if with_const {
            row[k] = 1.0;
        }
        let mut rem = y;
        for i in 0..p {
            if row[i] == 0.0 {
                continue;
            }
            let pivot = r[i * p + i];
            let norm = pivot.hypot(row[i]);
            let (c, s) = (pivot / norm, row[i] / norm);
            r[i * p + i] = norm;
            for j in i + 1..p {
                let prev = r[i * p + j];
                r[i * p + j] = c * prev + s * row[j];
                row[j] = c * row[j] - s * prev;
            }
            (rhs[i], rem) = (c * rhs[i] + s * rem, c * rem - s * rhs[i]);
        }
    }

    let mut inverse = vec![0.0; square];
    let tol = 8. * f64::EPSILON * (ys.len() as f64).sqrt() * p as f64;
    for i in (0..p).rev() {
        let diag = r[i * p + i];
        if !diag.is_finite() || diag <= tol {
            return Err(ErrKind::Num);
        }
        inverse[i * p + i] = 1.0 / diag;
        for j in i + 1..p {
            let factor = r[i * p + j];
            rhs[i] -= factor * rhs[j];
            for col in j..p {
                inverse[i * p + col] -= factor * inverse[j * p + col] / diag;
            }
        }
        rhs[i] /= diag;
    }

    // Transform the coefficients and the rows of R⁻¹ back together. The
    // diagonal of the covariance matrix is given by squared row norms.
    let mut intercept = if with_const { rhs[k] } else { 0. };
    let mut slopes = vec![0.0; k];
    for j in 0..k {
        slopes[j] = rhs[j] / scales[j];
        intercept -= slopes[j] * centers[j];
        for col in j..p {
            inverse[j * p + col] /= scales[j];
            if with_const {
                inverse[k * p + col] -= centers[j] * inverse[j * p + col];
            }
        }
    }
    let length = |i: usize| {
        inverse[i * p..(i + 1) * p]
            .iter()
            .copied()
            .fold(0.0, f64::hypot)
    };
    Ok(Fit {
        slopes,
        intercept,
        slope_errors: (0..k).map(length).collect(),
        intercept_error: if with_const { length(k) } else { 0.0 },
    })
}
