//! Shared deterministic controls for the backend state-machine tests.

pub fn count(name: &str, default: usize) -> usize {
    match std::env::var(name) {
        Ok(s) => s
            .parse::<usize>()
            .ok()
            .filter(|&n| n > 0)
            .unwrap_or_else(|| panic!("{name} must be a positive integer")),
        Err(std::env::VarError::NotPresent) => default,
        Err(e) => panic!("invalid {name}: {e}"),
    }
}

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: usize) -> Self {
        Self(
            (seed as u64)
                .wrapping_add(1)
                .wrapping_mul(0x9e3779b97f4a7c15),
        )
    }

    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    pub fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }
}
