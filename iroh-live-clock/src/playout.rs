//! A jitter buffer that releases frames at their capture time on the shared clock plus a delay.

use std::{collections::VecDeque, time::Duration};

use crate::{clock::SharedClock, time::SharedTime};

/// The delay behind capture at which [`PlayoutMode::Shared`] plays by default.
pub const DEFAULT_DELAY: Duration = Duration::from_millis(400);

/// How late a frame may be past its due time and still play, by default.
pub const DEFAULT_LATE_TOLERANCE: Duration = Duration::from_millis(20);

/// When a [`Playout`] releases its frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayoutMode {
    /// Releases each frame at its capture time plus `delay` on the shared clock.
    ///
    /// Every subscriber with the same delay plays a frame at the same time,
    /// within the error of their clocks. Frames that arrive later than that,
    /// past the late tolerance, are dropped.
    Shared {
        /// How long after capture a frame plays.
        delay: Duration,
    },
    /// Releases each frame as soon as it arrives, and keeps at most one waiting.
    ///
    /// A newer frame replaces one the reader has not taken yet.
    LowestLatency,
}

impl Default for PlayoutMode {
    fn default() -> Self {
        Self::Shared {
            delay: DEFAULT_DELAY,
        }
    }
}

/// What [`Playout::push`] did with a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// The frame waits for its due time.
    Queued,
    /// The frame arrived past its due time and the tolerance, and was dropped.
    Late,
    /// In [`PlayoutMode::LowestLatency`], a newer frame was already waiting,
    /// so this one was dropped.
    Superseded,
}

/// The frames a [`Playout`] dropped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlayoutStats {
    /// Frames that arrived or were taken past their due time and the tolerance.
    pub late: u64,
    /// Frames a newer one replaced in [`PlayoutMode::LowestLatency`].
    pub superseded: u64,
}

/// A frame whose time to play has come.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due<T> {
    /// The frame.
    pub frame: T,
    /// When it was captured, on the shared clock.
    pub captured: SharedTime,
    /// How long after its due time it was taken.
    pub late: Duration,
}

/// A jitter buffer on a [`SharedClock`].
///
/// The reader pushes each frame with its capture time as it arrives, sleeps
/// for [`until_due`](Self::until_due), and takes due frames with
/// [`pop_due`](Self::pop_due). Frames come out in capture order.
#[derive(Debug)]
pub struct Playout<T> {
    clock: SharedClock,
    mode: PlayoutMode,
    tolerance: Duration,
    queue: VecDeque<(SharedTime, T)>,
    stats: PlayoutStats,
}

impl<T> Playout<T> {
    /// Creates an empty buffer that plays on `clock` in `mode`.
    #[must_use]
    pub fn new(clock: SharedClock, mode: PlayoutMode) -> Self {
        Self {
            clock,
            mode,
            tolerance: DEFAULT_LATE_TOLERANCE,
            queue: VecDeque::new(),
            stats: PlayoutStats::default(),
        }
    }

    /// Sets how late past its due time a frame may still play.
    #[must_use]
    pub fn with_late_tolerance(mut self, tolerance: Duration) -> Self {
        self.tolerance = tolerance;
        self
    }

    /// Returns the mode.
    #[must_use]
    pub fn mode(&self) -> PlayoutMode {
        self.mode
    }

    /// Switches to `mode`. A switch to lowest latency keeps only the newest frame.
    pub fn set_mode(&mut self, mode: PlayoutMode) {
        self.mode = mode;
        if mode == PlayoutMode::LowestLatency {
            while self.queue.len() > 1 {
                self.queue.pop_front();
                self.stats.superseded += 1;
            }
        }
    }

    /// Returns the frames dropped so far.
    #[must_use]
    pub fn stats(&self) -> PlayoutStats {
        self.stats
    }

    /// Returns the number of frames waiting.
    #[must_use]
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Returns whether no frame is waiting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Adds a frame captured at `captured` on the shared clock.
    pub fn push(&mut self, captured: SharedTime, frame: T) -> Admission {
        match self.mode {
            PlayoutMode::Shared { delay } => {
                if self.lateness(captured.saturating_add(delay)) > self.tolerance {
                    self.stats.late += 1;
                    return Admission::Late;
                }
                let at = self
                    .queue
                    .iter()
                    .rposition(|(queued, _)| *queued <= captured)
                    .map_or(0, |index| index + 1);
                self.queue.insert(at, (captured, frame));
                Admission::Queued
            }
            PlayoutMode::LowestLatency => {
                if self
                    .queue
                    .back()
                    .is_some_and(|(queued, _)| *queued > captured)
                {
                    self.stats.superseded += 1;
                    return Admission::Superseded;
                }
                if self.queue.pop_back().is_some() {
                    self.stats.superseded += 1;
                }
                self.queue.push_back((captured, frame));
                Admission::Queued
            }
        }
    }

    /// Returns how long until the next frame is due, or `None` if none waits.
    #[must_use]
    pub fn until_due(&self) -> Option<Duration> {
        let (captured, _) = self.queue.front()?;
        Some(match self.due(*captured) {
            Some(due) => self.clock.until(due),
            None => Duration::ZERO,
        })
    }

    /// Takes the next frame if it is due, and drops the ones taken too late.
    pub fn pop_due(&mut self) -> Option<Due<T>> {
        while self.until_due()? == Duration::ZERO {
            let (captured, frame) = self.queue.pop_front()?;
            let late = self
                .due(captured)
                .map_or(Duration::ZERO, |due| self.lateness(due));
            if late > self.tolerance {
                self.stats.late += 1;
                continue;
            }
            return Some(Due {
                frame,
                captured,
                late,
            });
        }
        None
    }

    /// Returns when a frame captured at `captured` is due, or `None` if at once.
    fn due(&self, captured: SharedTime) -> Option<SharedTime> {
        match self.mode {
            PlayoutMode::Shared { delay } => Some(captured.saturating_add(delay)),
            PlayoutMode::LowestLatency => None,
        }
    }

    fn lateness(&self, due: SharedTime) -> Duration {
        self.clock.now_shared().saturating_since(due)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    use super::*;
    use crate::{
        estimate::Sample,
        time::{LocalClock, LocalTime},
    };

    const MS: u64 = 1_000;
    const START: u64 = 1_000_000_000_000;
    const DELAY: Duration = Duration::from_millis(400);

    #[derive(Debug, Clone, Default)]
    struct ManualClock(Arc<AtomicU64>);

    impl ManualClock {
        fn at(micros: u64) -> Self {
            Self(Arc::new(AtomicU64::new(micros)))
        }

        fn advance(&self, duration: Duration) {
            self.0
                .fetch_add(crate::time::micros(duration), Ordering::Relaxed);
        }
    }

    impl LocalClock for ManualClock {
        fn now(&self) -> LocalTime {
            LocalTime::from_micros(self.0.load(Ordering::Relaxed))
        }
    }

    fn follower(local: &ManualClock, offset_us: i64) -> SharedClock {
        let clock = SharedClock::follower_on(Arc::new(local.clone()));
        let sent = local.now();
        let shared = SharedTime::from_micros(sent.as_micros().saturating_add_signed(offset_us));
        clock.add(Sample {
            sent,
            received: shared,
            replied: shared,
            returned: sent,
        });
        clock
    }

    fn shared(micros: u64) -> SharedTime {
        SharedTime::from_micros(micros)
    }

    fn frames<T: Copy>(playout: &mut Playout<T>) -> Vec<T> {
        std::iter::from_fn(|| playout.pop_due())
            .map(|due| due.frame)
            .collect()
    }

    #[test]
    fn a_frame_plays_at_its_capture_time_plus_the_delay() {
        let local = ManualClock::at(START);
        let mut playout = Playout::new(
            SharedClock::reference_on(local.clone()),
            PlayoutMode::Shared { delay: DELAY },
        );
        assert_eq!(playout.push(shared(START), 1), Admission::Queued);
        assert_eq!(playout.until_due(), Some(DELAY));
        assert!(playout.pop_due().is_none());

        local.advance(DELAY - Duration::from_millis(1));
        assert!(playout.pop_due().is_none());
        local.advance(Duration::from_millis(1));
        let due = playout.pop_due().expect("due");
        assert_eq!(
            (due.frame, due.captured, due.late),
            (1, shared(START), Duration::ZERO)
        );
        assert_eq!(playout.until_due(), None);
    }

    #[test]
    fn frames_play_in_capture_order() {
        let local = ManualClock::at(START);
        let mut playout = Playout::new(
            SharedClock::reference_on(local.clone()),
            PlayoutMode::Shared { delay: DELAY },
        );
        for (captured, frame) in [(START + 20 * MS, 3), (START, 1), (START + 10 * MS, 2)] {
            playout.push(shared(captured), frame);
        }
        local.advance(DELAY + Duration::from_millis(20));
        assert_eq!(frames(&mut playout), [1, 2, 3]);
    }

    #[test]
    fn a_frame_past_its_due_time_is_dropped() {
        let local = ManualClock::at(START + 500 * MS);
        let mut playout = Playout::new(
            SharedClock::reference_on(local.clone()),
            PlayoutMode::Shared { delay: DELAY },
        );
        assert_eq!(playout.push(shared(START), 1), Admission::Late);
        assert_eq!(playout.push(shared(START + 90 * MS), 2), Admission::Queued);
        local.advance(Duration::from_millis(100));
        assert_eq!(frames(&mut playout), Vec::<i32>::new());
        assert_eq!(
            playout.stats(),
            PlayoutStats {
                late: 2,
                superseded: 0
            }
        );
    }

    #[test]
    fn two_followers_play_a_frame_at_the_same_shared_time() {
        let first = ManualClock::at(START);
        let second = ManualClock::at(START + 7_000 * MS);
        let mut a = Playout::new(
            follower(&first, 3_000_000),
            PlayoutMode::Shared { delay: DELAY },
        );
        let mut b = Playout::new(
            follower(&second, -4_000_000),
            PlayoutMode::Shared { delay: DELAY },
        );
        let captured = shared(START + 3_000 * MS);
        a.push(captured, 'a');
        b.push(captured, 'b');
        assert_eq!(a.until_due(), Some(DELAY));
        assert_eq!(b.until_due(), Some(DELAY));
        first.advance(DELAY);
        second.advance(DELAY);
        assert_eq!((frames(&mut a), frames(&mut b)), (vec!['a'], vec!['b']));
    }

    #[test]
    fn lowest_latency_keeps_only_the_newest_frame() {
        let local = ManualClock::at(START);
        let mut playout =
            Playout::new(SharedClock::reference_on(local), PlayoutMode::LowestLatency);
        assert_eq!(playout.push(shared(START - 900 * MS), 1), Admission::Queued);
        assert_eq!(playout.push(shared(START - 800 * MS), 2), Admission::Queued);
        assert_eq!(
            playout.push(shared(START - 850 * MS), 3),
            Admission::Superseded
        );
        assert_eq!(playout.len(), 1);
        assert_eq!(playout.until_due(), Some(Duration::ZERO));
        assert_eq!(frames(&mut playout), [2]);
        assert_eq!(
            playout.stats(),
            PlayoutStats {
                late: 0,
                superseded: 2
            }
        );
    }

    #[test]
    fn a_switch_to_lowest_latency_drops_all_but_the_newest() {
        let local = ManualClock::at(START);
        let mut playout = Playout::new(SharedClock::reference_on(local), PlayoutMode::default());
        for frame in 0..5u64 {
            playout.push(shared(START + frame * 20 * MS), frame);
        }
        playout.set_mode(PlayoutMode::LowestLatency);
        assert_eq!(playout.mode(), PlayoutMode::LowestLatency);
        assert_eq!(frames(&mut playout), [4]);
        assert_eq!(playout.stats().superseded, 4);
    }
}
