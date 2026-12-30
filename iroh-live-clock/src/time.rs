//! Times on the local clock and on the shared clock, and the local clock itself.

use std::{
    fmt,
    time::{Duration, Instant, SystemTime},
};

use moq_net::{TimeOverflow, Timestamp};

/// A time on this machine's clock, in microseconds since the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalTime(u64);

impl LocalTime {
    /// Returns the time `micros` microseconds after the Unix epoch.
    #[must_use]
    pub const fn from_micros(micros: u64) -> Self {
        Self(micros)
    }

    /// Returns the microseconds since the Unix epoch.
    #[must_use]
    pub const fn as_micros(self) -> u64 {
        self.0
    }

    /// Returns how long after `earlier` this time is, or zero if it is not later.
    #[must_use]
    pub fn saturating_since(self, earlier: Self) -> Duration {
        Duration::from_micros(self.0.saturating_sub(earlier.0))
    }

    /// Returns this time on the shared clock, `offset` ahead of the local one.
    #[must_use]
    pub fn to_shared(self, offset: Offset) -> SharedTime {
        SharedTime(self.0.saturating_add_signed(offset.0))
    }
}

/// A time on the session's shared clock, in microseconds since the Unix epoch
/// as the time reference counts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SharedTime(u64);

impl SharedTime {
    /// Returns the time `micros` microseconds after the Unix epoch.
    #[must_use]
    pub const fn from_micros(micros: u64) -> Self {
        Self(micros)
    }

    /// Returns the microseconds since the Unix epoch.
    #[must_use]
    pub const fn as_micros(self) -> u64 {
        self.0
    }

    /// Returns how long after `earlier` this time is, or zero if it is not later.
    #[must_use]
    pub fn saturating_since(self, earlier: Self) -> Duration {
        Duration::from_micros(self.0.saturating_sub(earlier.0))
    }

    /// Returns the time `duration` later, saturating at the end of the range.
    #[must_use]
    pub fn saturating_add(self, duration: Duration) -> Self {
        Self(self.0.saturating_add(micros(duration)))
    }

    /// Returns this time on the local clock, `offset` behind the shared one.
    #[must_use]
    pub fn to_local(self, offset: Offset) -> LocalTime {
        LocalTime(self.0.saturating_add_signed(offset.0.saturating_neg()))
    }

    /// Returns this time as a frame timestamp in microseconds.
    ///
    /// # Errors
    ///
    /// If the time is past the range of a timestamp, about 146,000 years.
    pub fn to_timestamp(self) -> Result<Timestamp, TimeOverflow> {
        Timestamp::from_micros(self.0)
    }

    /// Returns the shared time a frame timestamp carries.
    ///
    /// Returns `None` for an unscaled timestamp or one past the range.
    #[must_use]
    pub fn from_timestamp(timestamp: Timestamp) -> Option<Self> {
        let micros = timestamp.as_micros().ok()?;
        u64::try_from(micros).ok().map(Self)
    }
}

/// The shared clock's lead over the local clock, in microseconds.
///
/// Negative when the local clock is ahead of the shared one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Offset(i64);

impl Offset {
    /// The offset of a clock that is the shared clock.
    pub const ZERO: Self = Self(0);

    /// Returns an offset of `micros` microseconds.
    #[must_use]
    pub const fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    /// Returns the offset in microseconds.
    #[must_use]
    pub const fn as_micros(self) -> i64 {
        self.0
    }

    /// Returns the size of the offset, without its sign.
    #[must_use]
    pub const fn magnitude(self) -> Duration {
        Duration::from_micros(self.0.unsigned_abs())
    }
}

impl fmt::Display for Offset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:+.3} ms", self.0 as f64 / MICROS_PER_MILLI)
    }
}

/// Microseconds in a millisecond, for display.
const MICROS_PER_MILLI: f64 = 1_000.0;

/// A source of local time.
///
/// [`SystemClock`] is the one to use. Tests implement it to skew or drift a
/// peer's clock. The clock must not run backwards.
pub trait LocalClock: fmt::Debug + Send + Sync + 'static {
    /// Returns the current local time.
    fn now(&self) -> LocalTime;
}

/// This machine's clock: the wall clock when created, then advanced by the monotonic clock.
///
/// A later change of the wall clock does not move it, so it never jumps.
#[derive(Debug, Clone, Copy)]
pub struct SystemClock {
    start: Instant,
    start_wall: LocalTime,
}

impl SystemClock {
    /// Creates a clock that starts at the current wall time.
    #[must_use]
    pub fn new() -> Self {
        let since_epoch = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            start: Instant::now(),
            start_wall: LocalTime(micros(since_epoch)),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalClock for SystemClock {
    fn now(&self) -> LocalTime {
        LocalTime(
            self.start_wall
                .0
                .saturating_add(micros(self.start.elapsed())),
        )
    }
}

/// Returns `duration` in whole microseconds, saturating.
pub(crate) fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use moq_net::Timescale;

    use super::*;

    #[test]
    fn shared_and_local_round_trip_through_an_offset() {
        let local = LocalTime::from_micros(10_000_000);
        for offset in [
            Offset::ZERO,
            Offset::from_micros(3_000_000),
            Offset::from_micros(-4_000),
        ] {
            assert_eq!(local.to_shared(offset).to_local(offset), local);
        }
    }

    #[test]
    fn a_shared_time_round_trips_through_a_timestamp() {
        let shared = SharedTime::from_micros(1_767_052_800_123_456);
        let timestamp = shared.to_timestamp().unwrap();
        assert_eq!(SharedTime::from_timestamp(timestamp), Some(shared));
        let millis = timestamp.convert(Timescale::MILLI).unwrap();
        assert_eq!(
            SharedTime::from_timestamp(millis),
            Some(SharedTime::from_micros(1_767_052_800_123_000))
        );
        assert_eq!(SharedTime::from_timestamp(Timestamp::unscaled(3)), None);
    }

    #[test]
    fn the_system_clock_does_not_run_backwards() {
        let clock = SystemClock::new();
        let first = clock.now();
        assert!(clock.now() >= first);
    }
}
