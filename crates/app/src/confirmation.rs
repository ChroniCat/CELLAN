//! A second click only authorizes the exact action previously shown.
//! Each dialog owns its target and decides which edits invalidate it.

#[derive(Clone, Debug)]
pub(crate) struct PendingConfirmation<T>(Option<T>);

impl<T> Default for PendingConfirmation<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> PendingConfirmation<T> {
    pub(crate) fn clear(&mut self) {
        self.0 = None;
    }

    pub(crate) fn requested(&self) -> Option<&T> {
        self.0.as_ref()
    }

    pub(crate) fn request(&mut self, target: T) {
        self.0 = Some(target);
    }
}

impl<T: PartialEq> PendingConfirmation<T> {
    pub(crate) fn matches(&self, target: &T) -> bool {
        self.requested() == Some(target)
    }

    /// Consume even a stale request. Switching back cannot reactivate it.
    pub(crate) fn take_matching(&mut self, target: &T) -> bool {
        self.0.take().as_ref() == Some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::PendingConfirmation;

    #[test]
    fn only_the_last_requested_target_can_be_confirmed_once() {
        let mut pending = PendingConfirmation::default();
        let a = ("A", 3);
        let b = ("B", 3);
        assert!(!pending.take_matching(&a));
        pending.request(a);
        assert!(!pending.take_matching(&b));
        assert!(!pending.take_matching(&a));
        pending.request(b);
        pending.clear();
        assert!(!pending.take_matching(&b));
        pending.request(a);
        pending.request(b);
        assert!(pending.matches(&b));
        assert!(pending.take_matching(&b));
        assert!(!pending.take_matching(&b));
    }
}
