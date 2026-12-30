#![cfg(test)]
// Shared by test modules within a single crate. All proposed probes run on
// the foreground thread. Use a separate counter per worker for parallel tests.
thread_local! { static WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
pub(crate) fn add(n: usize) {
    WORK.with(|w| w.set(w.get().saturating_add(n)));
}
pub(crate) fn take() -> usize {
    WORK.with(|w| w.replace(0))
}
