//! The offset estimate from round trips to the time reference, as NTP filters them.

use std::{collections::VecDeque, time::Duration};

use crate::time::{LocalTime, Offset, SharedTime, micros};

/// The number of recent samples the lowest-delay filter picks from.
pub(crate) const WINDOW: usize = 8;

/// A correction above this steps the clock at once instead of slewing it.
pub(crate) const STEP_THRESHOLD: Duration = Duration::from_millis(50);

/// How fast a slewed correction moves the clock, in parts per million.
pub(crate) const SLEW_PPM: u64 = 5_000;

/// The drift allowed for in the error bound, in parts per million.
///
/// Consumer sound cards and crystals stay within 100 ppm.
pub(crate) const DRIFT_PPM: u64 = 500;

/// Parts in a million.
const MILLION: u64 = 1_000_000;

/// A single round trip to the time reference: the four timestamps of NTP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// When the request left, on the local clock.
    pub sent: LocalTime,
    /// When the reference received it, on the shared clock.
    pub received: SharedTime,
    /// When the reference answered, on the shared clock.
    pub replied: SharedTime,
    /// When the answer arrived, on the local clock.
    pub returned: LocalTime,
}

impl Sample {
    /// Returns the shared clock's lead over the local clock, assuming a symmetric path.
    #[must_use]
    pub fn offset(&self) -> Offset {
        let (t1, t2, t3, t4) = self.micros();
        Offset::from_micros(i64::try_from(((t2 - t1) + (t3 - t4)) / 2).unwrap_or(i64::MAX))
    }

    /// Returns the round trip on the network, without the time the reference held the request.
    #[must_use]
    pub fn delay(&self) -> Duration {
        let (t1, t2, t3, t4) = self.micros();
        let delay = (t4 - t1) - (t3 - t2);
        Duration::from_micros(u64::try_from(delay).unwrap_or(0))
    }

    fn micros(&self) -> (i128, i128, i128, i128) {
        (
            self.sent.as_micros().into(),
            self.received.as_micros().into(),
            self.replied.as_micros().into(),
            self.returned.as_micros().into(),
        )
    }
}

/// The offset in force since a local time, and the target it slews toward.
#[derive(Debug, Clone, Copy)]
struct Anchor {
    offset: Offset,
    since: LocalTime,
}

/// The offset estimate of a follower.
///
/// Keeps the last [`WINDOW`] samples and takes the offset of the one with
/// the lowest delay, since queueing only ever adds delay. The clock steps to
/// a first or a large correction and slews toward a small one at
/// [`SLEW_PPM`], so shared time never jumps for a small change.
#[derive(Debug, Clone, Default)]
pub struct Estimator {
    samples: VecDeque<Sample>,
    anchor: Option<Anchor>,
    target: Offset,
}

impl Estimator {
    /// Creates an estimator without samples.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a sample and moves the target to the best one in the window.
    pub fn add(&mut self, sample: Sample) {
        let now = sample.returned;
        let current = self.offset_at(now);
        if self.samples.len() == WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
        let Some(best) = self.best() else {
            return;
        };
        self.target = best.offset();
        let offset = match current {
            Some(current) if Self::distance(current, self.target) <= STEP_THRESHOLD => current,
            _ => self.target,
        };
        self.anchor = Some(Anchor { offset, since: now });
    }

    /// Forgets the samples, for a new network path, and keeps the offset in force.
    pub fn restart(&mut self, now: LocalTime) {
        if let Some(offset) = self.offset_at(now) {
            self.anchor = Some(Anchor { offset, since: now });
            self.target = offset;
        }
        self.samples.clear();
    }

    /// Returns the offset in force at `now`, or `None` before the first sample.
    #[must_use]
    pub fn offset_at(&self, now: LocalTime) -> Option<Offset> {
        let anchor = self.anchor?;
        let elapsed = micros(now.saturating_since(anchor.since));
        let reach = i64::try_from(elapsed.saturating_mul(SLEW_PPM) / MILLION).unwrap_or(i64::MAX);
        let remaining = self.target.as_micros() - anchor.offset.as_micros();
        Some(Offset::from_micros(
            anchor.offset.as_micros() + remaining.clamp(-reach, reach),
        ))
    }

    /// Returns the delay of the best sample in the window.
    #[must_use]
    pub fn rtt(&self) -> Option<Duration> {
        self.best().map(|best| best.delay())
    }

    /// Returns how far the offset in force at `now` can be from the true one.
    ///
    /// Half the best delay bounds an asymmetric path. The bound adds the
    /// correction still to slew and the drift since the best sample.
    #[must_use]
    pub fn error_bound(&self, now: LocalTime) -> Option<Duration> {
        let best = self.best()?;
        let offset = self.offset_at(now)?;
        let age = micros(now.saturating_since(best.returned));
        let drift = Duration::from_micros(age.saturating_mul(DRIFT_PPM) / MILLION);
        Some(best.delay() / 2 + Self::distance(offset, self.target) + drift)
    }

    fn best(&self) -> Option<&Sample> {
        self.samples.iter().min_by_key(|sample| sample.delay())
    }

    fn distance(a: Offset, b: Offset) -> Duration {
        Offset::from_micros(a.as_micros() - b.as_micros()).magnitude()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000;

    /// A follower whose clock runs `skew` behind and drifts by `drift_ppm`,
    /// on a path with the given one-way delays.
    #[derive(Debug, Clone, Copy)]
    struct Link {
        skew_us: i64,
        drift_ppm: i64,
        up_us: u64,
        down_us: u64,
    }

    impl Link {
        fn local(&self, shared_us: u64) -> LocalTime {
            let drift = i64::try_from(shared_us).unwrap() / 1_000_000 * self.drift_ppm;
            LocalTime::from_micros(shared_us.saturating_add_signed(-self.skew_us + drift))
        }

        fn sample(&self, shared_us: u64, extra_up: u64, extra_down: u64) -> Sample {
            let received = shared_us + self.up_us + extra_up;
            let replied = received + 50;
            Sample {
                sent: self.local(shared_us),
                received: SharedTime::from_micros(received),
                replied: SharedTime::from_micros(replied),
                returned: self.local(replied + self.down_us + extra_down),
            }
        }

        fn true_offset(&self, shared_us: u64) -> i64 {
            i64::try_from(shared_us).unwrap()
                - i64::try_from(self.local(shared_us).as_micros()).unwrap()
        }
    }

    fn error_at(estimator: &Estimator, link: &Link, shared_us: u64) -> u64 {
        let offset = estimator.offset_at(link.local(shared_us)).unwrap();
        (offset.as_micros() - link.true_offset(shared_us)).unsigned_abs()
    }

    #[test]
    fn a_symmetric_sample_gives_the_exact_offset() {
        let link = Link {
            skew_us: 3_000_000,
            drift_ppm: 0,
            up_us: 10 * MS,
            down_us: 10 * MS,
        };
        let sample = link.sample(1_000_000_000, 0, 0);
        assert_eq!(sample.offset().as_micros(), 3_000_000);
        assert_eq!(sample.delay(), Duration::from_millis(20));
    }

    #[test]
    fn a_skewed_drifting_clock_converges_within_the_bound() {
        let link = Link {
            skew_us: 3_000_000,
            drift_ppm: 100,
            up_us: 2 * MS,
            down_us: 2 * MS,
        };
        let mut estimator = Estimator::new();
        let start = 1_000_000_000_000;
        for tick in 0..20u64 {
            estimator.add(link.sample(start + tick * 250 * MS, 0, 0));
        }
        let now = start + 20 * 250 * MS;
        let error = error_at(&estimator, &link, now);
        let bound = estimator.error_bound(link.local(now)).unwrap();
        assert!(error < 5 * MS, "error {error} us");
        assert!(
            Duration::from_micros(error) <= bound,
            "error {error} us above bound {bound:?}"
        );
    }

    #[test]
    fn jitter_is_filtered_by_the_lowest_delay() {
        let link = Link {
            skew_us: -700_000,
            drift_ppm: -80,
            up_us: 5 * MS,
            down_us: 5 * MS,
        };
        let mut estimator = Estimator::new();
        let start = 2_000_000_000_000;
        let mut jitter = 17u64;
        for tick in 0..40u64 {
            jitter = (jitter * 7_919 + 104_729) % 80_000;
            let (up, down) = if tick % 2 == 0 {
                (jitter, jitter / 3)
            } else {
                (jitter / 5, jitter)
            };
            estimator.add(link.sample(start + tick * 250 * MS, up, down));
            if tick > WINDOW as u64 {
                let now = start + tick * 250 * MS;
                let error = error_at(&estimator, &link, now);
                let bound = estimator.error_bound(link.local(now)).unwrap();
                assert!(
                    Duration::from_micros(error) <= bound,
                    "tick {tick}: {error} us > {bound:?}"
                );
            }
        }
        let now = start + 40 * 250 * MS;
        assert!(error_at(&estimator, &link, now) < 20 * MS);
    }

    #[test]
    fn an_asymmetric_path_stays_within_half_the_delay() {
        let link = Link {
            skew_us: 1_000_000,
            drift_ppm: 0,
            up_us: 30 * MS,
            down_us: 0,
        };
        let mut estimator = Estimator::new();
        let start = 3_000_000_000_000;
        for tick in 0..10u64 {
            estimator.add(link.sample(start + tick * 250 * MS, 0, 0));
        }
        let now = start + 10 * 250 * MS;
        let error = error_at(&estimator, &link, now);
        assert!(error <= 15 * MS + 100, "error {error} us");
        assert!(Duration::from_micros(error) <= estimator.error_bound(link.local(now)).unwrap());
    }

    fn sample(sent: u64, offset: u64, delay: u64) -> Sample {
        let received = SharedTime::from_micros(sent + offset + delay / 2);
        Sample {
            sent: LocalTime::from_micros(sent),
            received,
            replied: received,
            returned: LocalTime::from_micros(sent + delay),
        }
    }

    fn offset_at(estimator: &Estimator, micros: u64) -> Option<Offset> {
        estimator.offset_at(LocalTime::from_micros(micros))
    }

    #[test]
    fn a_small_correction_slews() {
        let mut estimator = Estimator::new();
        estimator.add(sample(1_000_000, 100_000, 2_000));
        assert_eq!(
            offset_at(&estimator, 1_002_000),
            Some(Offset::from_micros(100_000))
        );

        estimator.add(sample(2_000_000, 110_000, 1_000));
        assert_eq!(
            offset_at(&estimator, 2_001_000),
            Some(Offset::from_micros(100_000))
        );
        assert_eq!(
            offset_at(&estimator, 3_001_000),
            Some(Offset::from_micros(105_000))
        );
        assert_eq!(
            offset_at(&estimator, 5_001_000),
            Some(Offset::from_micros(110_000))
        );
    }

    #[test]
    fn a_large_correction_steps() {
        let mut estimator = Estimator::new();
        estimator.add(sample(1_000_000, 100_000, 2_000));
        estimator.add(sample(1_100_000, 400_000, 1_000));
        assert_eq!(
            offset_at(&estimator, 1_101_000),
            Some(Offset::from_micros(400_000))
        );
    }

    #[test]
    fn a_slower_sample_does_not_move_the_target() {
        let mut estimator = Estimator::new();
        estimator.add(sample(1_000_000, 100_000, 1_000));
        estimator.add(sample(1_100_000, 400_000, 90_000));
        assert_eq!(
            offset_at(&estimator, 1_190_000),
            Some(Offset::from_micros(100_000))
        );
        assert_eq!(estimator.rtt(), Some(Duration::from_millis(1)));
    }

    #[test]
    fn a_restart_keeps_the_offset_and_forgets_the_samples() {
        let link = Link {
            skew_us: 2_000_000,
            drift_ppm: 0,
            up_us: MS,
            down_us: MS,
        };
        let mut estimator = Estimator::new();
        estimator.add(link.sample(1_000_000_000, 0, 0));
        let now = link.local(1_000_100_000);
        let before = estimator.offset_at(now);
        estimator.restart(now);
        assert_eq!(estimator.offset_at(now), before);
        assert_eq!(estimator.rtt(), None);
        assert_eq!(estimator.error_bound(now), None);
    }
}
