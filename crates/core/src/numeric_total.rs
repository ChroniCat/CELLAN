//! Small, mergeable accumulators for descriptive statistics. Formula SUM
//! retains its own input-order and cancellation rules.

#[derive(Clone, Copy, Debug)]
pub struct NumericTotal {
    hi: f64,
    lo: f64,
    unit: f64,
}

impl Default for NumericTotal {
    fn default() -> Self {
        Self::new()
    }
}

impl NumericTotal {
    pub const fn new() -> Self {
        Self {
            hi: 0.0,
            lo: 0.0,
            unit: 1.0,
        }
    }

    #[inline]
    pub fn push(&mut self, value: f64) {
        self.add_scaled(if self.unit == 1.0 {
            value
        } else {
            value / self.unit
        });
    }

    #[inline]
    fn add_scaled(&mut self, mut x: f64) {
        let mut next = self.hi + x;
        if !next.is_finite() {
            if !self.hi.is_finite() || !x.is_finite() {
                self.hi = next;
                return;
            }
            // The total may not fit in f64 even though the mean does.
            self.unit *= 2.0;
            self.hi *= 0.5;
            self.lo *= 0.5;
            x *= 0.5;
            next = self.hi + x;
        }
        self.lo += if self.hi.abs() >= x.abs() {
            (self.hi - next) + x
        } else {
            (x - next) + self.hi
        };
        self.hi = next;
    }

    pub fn merge(&mut self, other: Self) {
        if other.unit > self.unit {
            let ratio = self.unit / other.unit;
            self.hi *= ratio;
            self.lo *= ratio;
            self.unit = other.unit;
        }
        self.add_scaled(other.hi * (other.unit / self.unit));
        self.add_scaled(other.lo * (other.unit / self.unit));
    }

    pub fn sum(&self) -> f64 {
        (self.hi + self.lo) * self.unit
    }

    /// Divide the high part first, retaining the rounding error. In particular
    /// the average of identical values must compare equal to each of them.
    pub fn mean(&self, count: u64) -> f64 {
        let n = count as f64;
        let q = self.hi / n;
        let remainder = (-q).mul_add(n, self.hi) + self.lo;
        (q + remainder / n) * self.unit
    }
}
