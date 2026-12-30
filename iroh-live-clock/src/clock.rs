//! The shared clock handle: local time plus the estimated offset to the time reference.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{
    estimate::{Estimator, Sample},
    time::{LocalClock, LocalTime, Offset, SharedTime, SystemClock},
};

/// A session's shared clock, as this peer sees it.
///
/// The time reference's clock is the shared clock itself, with a zero
/// offset. A follower's clock adds the offset a [`ClockFollower`] measures.
/// Clones share the estimate.
///
/// [`ClockFollower`]: crate::ClockFollower
#[derive(Debug, Clone)]
pub struct SharedClock {
    local: Arc<dyn LocalClock>,
    estimate: Option<Arc<Mutex<Estimator>>>,
}

impl SharedClock {
    /// Returns the clock of a time reference on this machine's clock.
    #[must_use]
    pub fn reference() -> Self {
        Self::reference_on(SystemClock::new())
    }

    /// Returns the clock of a time reference on `local`.
    #[must_use]
    pub fn reference_on(local: impl LocalClock) -> Self {
        Self {
            local: Arc::new(local),
            estimate: None,
        }
    }

    /// Returns a follower's clock on `local`, before its first sample.
    pub(crate) fn follower_on(local: Arc<dyn LocalClock>) -> Self {
        Self {
            local,
            estimate: Some(Arc::default()),
        }
    }

    /// Returns whether this is the time reference's clock.
    #[must_use]
    pub fn is_reference(&self) -> bool {
        self.estimate.is_none()
    }

    /// Returns the current shared time.
    ///
    /// Before a follower's first sample this is the local time.
    #[must_use]
    pub fn now_shared(&self) -> SharedTime {
        self.to_shared(self.local.now())
    }

    /// Returns the current local time.
    #[must_use]
    pub fn now_local(&self) -> LocalTime {
        self.local.now()
    }

    /// Returns the shared clock's current lead over the local clock.
    #[must_use]
    pub fn offset(&self) -> Offset {
        self.offset_at(self.local.now())
    }

    /// Returns the round trip to the time reference of the best recent sample.
    ///
    /// Returns `None` for a follower without a sample since it started or its path changed.
    #[must_use]
    pub fn rtt(&self) -> Option<Duration> {
        match &self.estimate {
            None => Some(Duration::ZERO),
            Some(estimate) => estimate.lock().expect("poisoned").rtt(),
        }
    }

    /// Returns how far [`now_shared`](Self::now_shared) can be from the reference's time.
    ///
    /// Returns `None` when [`rtt`](Self::rtt) does.
    #[must_use]
    pub fn error_bound(&self) -> Option<Duration> {
        match &self.estimate {
            None => Some(Duration::ZERO),
            Some(estimate) => estimate
                .lock()
                .expect("poisoned")
                .error_bound(self.local.now()),
        }
    }

    /// Returns `local` on the shared clock, at the offset in force now.
    #[must_use]
    pub fn to_shared(&self, local: LocalTime) -> SharedTime {
        local.to_shared(self.offset_at(local))
    }

    /// Returns `shared` on the local clock, at the offset in force now.
    #[must_use]
    pub fn to_local(&self, shared: SharedTime) -> LocalTime {
        shared.to_local(self.offset())
    }

    /// Returns how long until `shared` on this clock, or zero if it has passed.
    #[must_use]
    pub fn until(&self, shared: SharedTime) -> Duration {
        shared.saturating_since(self.now_shared())
    }

    fn offset_at(&self, local: LocalTime) -> Offset {
        match &self.estimate {
            None => Offset::ZERO,
            Some(estimate) => estimate
                .lock()
                .expect("poisoned")
                .offset_at(local)
                .unwrap_or_default(),
        }
    }

    /// Adds a round trip to a follower's estimate.
    pub(crate) fn add(&self, sample: Sample) {
        if let Some(estimate) = &self.estimate {
            estimate.lock().expect("poisoned").add(sample);
        }
    }

    /// Forgets a follower's samples, for a new path, and keeps its offset.
    pub(crate) fn restart(&self) {
        if let Some(estimate) = &self.estimate {
            estimate.lock().expect("poisoned").restart(self.local.now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reference_is_exact() {
        let clock = SharedClock::reference();
        assert!(clock.is_reference());
        assert_eq!(clock.offset(), Offset::ZERO);
        assert_eq!(clock.error_bound(), Some(Duration::ZERO));
        let local = LocalTime::from_micros(5_000);
        assert_eq!(clock.to_shared(local), SharedTime::from_micros(5_000));
    }

    #[test]
    fn a_follower_without_samples_runs_on_local_time() {
        let clock = SharedClock::follower_on(Arc::new(SystemClock::new()));
        assert!(!clock.is_reference());
        assert_eq!(clock.offset(), Offset::ZERO);
        assert_eq!(clock.rtt(), None);
        assert_eq!(clock.error_bound(), None);
    }
}
