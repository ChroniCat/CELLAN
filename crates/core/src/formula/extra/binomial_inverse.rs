//! Exact threshold comparisons for the binomial inverse. A binary64 probability
//! is a dyadic rational. Near a probability jump, rounding a floating-point CDF
//! to the same double as alpha can change the quantile by one whole trial.
use std::cmp::Ordering;

// Little-endian base-2^32 digits. The recurrence only needs multiplication by
// a probability numerator, division by a trial index, and addition.
struct Count(Vec<u32>);

impl Count {
    fn new(value: u64) -> Self {
        let mut words = vec![value as u32];
        if value >> 32 != 0 {
            words.push((value >> 32) as u32);
        }
        Self(words)
    }

    fn multiply(&mut self, factor: u64) {
        if factor == 1 {
            return;
        }
        let mut carry = 0u128;
        for word in &mut self.0 {
            let product = u128::from(*word) * u128::from(factor) + carry;
            *word = product as u32;
            carry = product >> 32;
        }
        while carry != 0 {
            self.0.push(carry as u32);
            carry >>= 32;
        }
    }

    fn divide_exact(&mut self, divisor: u32) {
        let mut remainder = 0u64;
        for word in self.0.iter_mut().rev() {
            let part = (remainder << 32) | u64::from(*word);
            *word = (part / u64::from(divisor)) as u32;
            remainder = part % u64::from(divisor);
        }
        debug_assert_eq!(remainder, 0);
        while self.0.len() > 1 && self.0.last() == Some(&0) {
            self.0.pop();
        }
    }

    fn add(&mut self, rhs: &Self) {
        self.0.resize(self.0.len().max(rhs.0.len()), 0);
        let mut carry = 0u64;
        for (i, word) in self.0.iter_mut().enumerate() {
            let sum = u64::from(*word) + u64::from(rhs.0.get(i).copied().unwrap_or(0)) + carry;
            *word = sum as u32;
            carry = sum >> 32;
        }
        if carry != 0 {
            self.0.push(carry as u32);
        }
    }

    fn shift(&mut self, bits: u32) {
        self.multiply(1u64 << (bits % 32));
        self.0
            .splice(..0, std::iter::repeat_n(0, (bits / 32) as usize));
    }

    fn compare(&self, rhs: &Self) -> Ordering {
        self.0
            .len()
            .cmp(&rhs.0.len())
            .then_with(|| self.0.iter().rev().cmp(rhs.0.iter().rev()))
    }
}

// Reduced numerator and denominator exponent for a positive binary64 below 1.
fn dyadic(x: f64) -> (u64, u32) {
    let bits = x.to_bits();
    let exponent = (bits >> 52) as u32;
    let fraction = bits & ((1u64 << 52) - 1);
    let (numerator, denominator) = if exponent == 0 {
        (fraction, 1074)
    } else {
        (fraction | (1u64 << 52), 1075 - exponent)
    };
    let zeros = numerator.trailing_zeros();
    (numerator >> zeros, denominator - zeros)
}

pub(super) fn reaches(k: f64, n: f64, p: f64, alpha: f64) -> bool {
    let cdf = super::binom_cdf(k, n, p);
    // At an actual tie retain the existing zero-success endpoint convention
    // and the Excel-calibrated result at the exact symmetric median.
    let rounded_reaches = if k == 0.0 { cdf > alpha } else { cdf >= alpha };
    if p == 0.5 && n % 2.0 == 1.0 && k == (n / 2.0).floor() {
        return if alpha == 0.5 {
            rounded_reaches
        } else {
            alpha < 0.5
        };
    }
    if (cdf - alpha).abs() > 64.0 * (n + 1.0) * f64::EPSILON * cdf.max(alpha) {
        return rounded_reaches;
    }
    let (numerator, bits) = dyadic(p);
    // Bound both the maximum numerator width and the work per comparison.
    // Outside the budget use the same continued-fraction/tail CDF as BINOM.DIST.
    if bits > 63 || n * n * f64::from(bits) > 8_388_608.0 {
        return rounded_reaches;
    }
    let n = n as u32;
    let k = k as u32;
    let complement = (1u64 << bits) - numerator;
    // Horner's rule gives sum_{j<=k} choose(n,j) u^j v^(n-j) for
    // p=u/2^bits and q=v/2^bits, with divisions by j exact at every step.
    let mut term = Count::new(1);
    let mut sum = Count::new(1);
    for j in 1..=k {
        term.multiply(u64::from(n - j + 1));
        term.multiply(numerator);
        term.divide_exact(j);
        sum.multiply(complement);
        sum.add(&term);
    }
    for _ in k..n {
        sum.multiply(complement);
    }
    let (a, a_bits) = dyadic(alpha);
    let cdf_bits = bits * n;
    let mut target = Count::new(a);
    sum.shift(a_bits.saturating_sub(cdf_bits));
    target.shift(cdf_bits.saturating_sub(a_bits));
    match sum.compare(&target) {
        Ordering::Greater => true,
        Ordering::Equal => k != 0 || rounded_reaches,
        Ordering::Less => false,
    }
}
