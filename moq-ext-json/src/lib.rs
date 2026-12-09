//! A latest-value JSON track writer that stamps each update itself.
//!
//! A [`moq_json::snapshot`] track on a timed track needs a timestamp on every
//! update, and moq-net refuses a group that starts at or before the group
//! before it. A scalar value, such as a `u64`, starts a group with every
//! change, so two changes in the same millisecond fail when the caller stamps
//! them from a clock. [`ValueWriter`] stamps each update from the moq clock
//! and moves a stamp that does not pass the previous one a tick past it, so
//! `update(&value)` succeeds however often it is called.
//!
//! The writer changes nothing on the wire. Readers use
//! [`moq_json::snapshot::Consumer`] and see the stamps in
//! [`Timed::at`](moq_json::Timed::at).
//!
//! # Examples
//!
//! ```
//! use moq_ext_json::ValueWriter;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let broadcast = moq_net::broadcast::Info::new().produce();
//! let latency = ValueWriter::<u64>::new(&broadcast, "latency")?;
//! // Both succeed, even within one millisecond.
//! latency.update(&150)?;
//! latency.update(&160)?;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

use std::{
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use moq_json::snapshot;
use moq_net::{Timestamp, clock::Instant, track};
use n0_error::stack_error;
use serde::{Serialize, de::DeserializeOwned};

#[cfg(test)]
mod tests;

/// An error from a value track: a [`moq_json::Error`] that `?` can convert.
///
/// [`ValueWriter`] returns it, and so do the value-track readers built on
/// this crate. It displays as the [`moq_json::Error`] it wraps, which
/// [`json`](Self::json) returns for a match on the cause. As a stack error it
/// converts into an [`n0_error::AnyError`], so `?` works on it in a function
/// that returns an [`n0_error::Result`], which the moq-json error alone does
/// not.
#[stack_error(derive, add_meta)]
#[error(transparent)]
#[derive(Clone)]
pub struct ValueError {
    #[error(source, from, std_err)]
    source: moq_json::Error,
}

impl ValueError {
    /// Returns the moq-json error behind this one.
    #[must_use]
    pub fn json(&self) -> &moq_json::Error {
        &self.source
    }

    /// Returns the moq-json error behind this one, consuming it.
    #[must_use]
    pub fn into_json(self) -> moq_json::Error {
        self.source
    }
}

impl From<moq_net::Error> for ValueError {
    #[track_caller]
    fn from(source: moq_net::Error) -> Self {
        moq_json::Error::from(source).into()
    }
}

/// Options for a value track that [`ValueWriter::with_opts`] creates.
///
/// Carries the [`track::Info`] the track is created with and the
/// [`snapshot::Config`] the writer encodes with. The default is a millisecond
/// track with moq-net's defaults otherwise, written with the default
/// [`snapshot::Config`]. The setters cover the common knobs;
/// [`with_info`](Self::with_info) and [`with_config`](Self::with_config)
/// replace either part whole. An info without a
/// [`timescale`](track::Info::timescale) gets milliseconds.
#[derive(Debug, Clone, Default)]
pub struct ValueOpts {
    info: track::Info,
    config: snapshot::Config,
}

impl ValueOpts {
    /// Sets whether changes ride as merge-patch deltas in the open group.
    ///
    /// On, the default, changes cost the fewest bytes, but a lost packet holds
    /// back the updates behind it until it is resent. Off, each update opens a
    /// group of its own, and a reader skips to the newest group as it arrives,
    /// so a new value never waits behind a lost one. See
    /// [`snapshot::Config::deltas`].
    #[must_use]
    pub fn with_deltas(mut self, deltas: bool) -> Self {
        self.config.deltas = deltas;
        self
    }

    /// Sets the track's priority against other tracks, higher first.
    ///
    /// See [`track::Info::priority`].
    #[must_use]
    pub fn with_priority(mut self, priority: i8) -> Self {
        self.info.priority = priority;
        self
    }

    /// Sets how the track's frames are compressed per group.
    ///
    /// [`Compression::Deflate`](track::Compression::Deflate) suits JSON
    /// whose updates repeat field names. See [`track::Info::compression`].
    #[must_use]
    pub fn with_compression(mut self, compression: track::Compression) -> Self {
        self.info.compression = compression;
        self
    }

    /// Sets when a reader asks for a new group, which starts with a full value.
    ///
    /// With deltas on, a [`ratio`](track::Refresh::ratio) lets a late reader
    /// start from a fresh snapshot rather than replay a long group. See
    /// [`track::Info::refresh`].
    #[must_use]
    pub fn with_refresh(mut self, refresh: track::Refresh) -> Self {
        self.info.refresh = refresh;
        self
    }

    /// Replaces the track's properties.
    ///
    /// An info without a timescale still gets milliseconds.
    #[must_use]
    pub fn with_info(mut self, info: track::Info) -> Self {
        self.info = info;
        self
    }

    /// Replaces the writer's codec options.
    #[must_use]
    pub fn with_config(mut self, config: snapshot::Config) -> Self {
        self.config = config;
        self
    }
}

/// Writes a latest-value JSON track, stamping each update with the time it is made.
///
/// Each update gets the moq clock's time, `Timestamp::from(Instant::now())`
/// at the track's timescale, or one tick after the previous stamp if the clock
/// has not moved past it. A tick is a millisecond on a track that counts
/// milliseconds, as the tracks iroh-live creates do. The stamps strictly
/// increase, as the track's group starts must, so a burst of updates within
/// one millisecond runs a few milliseconds ahead of the clock and meets it
/// again once the updates slow down.
///
/// The track must be timed, so [`from_track`](Self::from_track) refuses one
/// without a [`timescale`](track::Info::timescale).
///
/// Clones share the track and the stamps, and each update stamps and writes
/// under one lock, so clones on several threads cannot reorder their stamps.
/// The last clone to drop finishes the track, so readers see it end.
pub struct ValueWriter<T: Serialize> {
    shared: Arc<Mutex<Shared<T>>>,
}

impl<T: Serialize> Clone for ValueWriter<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T: Serialize> fmt::Debug for ValueWriter<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValueWriter")
            .field("last", &self.lock().last)
            .finish_non_exhaustive()
    }
}

/// The state that the clones of one [`ValueWriter`] share.
struct Shared<T: Serialize> {
    producer: snapshot::Producer<T>,
    /// The track's properties, whose timescale the stamps are kept at.
    info: track::Info,
    /// The newest stamp written, at the track's timescale, which the next one must pass.
    last: Option<Timestamp>,
}

impl<T: Serialize> ValueWriter<T> {
    /// Creates the track `name` in `broadcast` with default options, and a writer that publishes to it.
    ///
    /// The track counts milliseconds, as [`update`](Self::update) needs.
    /// Changes ride as deltas in one group, which costs the fewest bytes, but
    /// a lost packet holds back the updates behind it until it is resent.
    /// [`with_opts`](Self::with_opts) takes other [`ValueOpts`]. Create the
    /// track before the broadcast is announced, so that no reader asks for it
    /// before it exists.
    ///
    /// # Errors
    ///
    /// Fails with [`moq_net::Error::Duplicate`] while a live track in
    /// `broadcast` holds `name`.
    ///
    /// # Examples
    ///
    /// ```
    /// use moq_ext_json::ValueWriter;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let broadcast = moq_net::broadcast::Info::new().produce();
    /// let status = ValueWriter::<String>::new(&broadcast, "status")?;
    /// status.update(&"ready".to_string())?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn new(broadcast: &moq_net::broadcast::Producer, name: &str) -> Result<Self, ValueError> {
        Self::with_opts(broadcast, name, ValueOpts::default())
    }

    /// Creates the track `name` in `broadcast` with `opts`, and a writer that publishes to it.
    ///
    /// The options set the track's properties, such as its priority or
    /// compression, and the [`snapshot::Config`] of the writer. The track
    /// counts milliseconds unless the options give it another timescale.
    ///
    /// # Errors
    ///
    /// Fails with [`moq_net::Error::Duplicate`] while a live track in
    /// `broadcast` holds `name`.
    ///
    /// # Examples
    ///
    /// ```
    /// use moq_ext_json::{ValueOpts, ValueWriter};
    /// use moq_net::track::Compression;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let broadcast = moq_net::broadcast::Info::new().produce();
    /// let opts = ValueOpts::default()
    ///     .with_deltas(false)
    ///     .with_priority(10)
    ///     .with_compression(Compression::Deflate);
    /// let event = ValueWriter::<u64>::with_opts(&broadcast, "event", opts)?;
    /// event.update(&1)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_opts(
        broadcast: &moq_net::broadcast::Producer,
        name: &str,
        opts: ValueOpts,
    ) -> Result<Self, ValueError> {
        let ValueOpts { mut info, config } = opts;
        if info.timescale.is_none() {
            info.timescale = Some(moq_net::Timescale::MILLI);
        }
        let track = broadcast
            .create_track(name, info)
            .ok_or(moq_net::Error::Duplicate)?;
        Self::from_track(track, config)
    }

    /// Creates a writer that publishes to `track`, a track made elsewhere.
    ///
    /// Nothing else should write to the track. [`new`](Self::new) and
    /// [`with_opts`](Self::with_opts) create the track as well.
    ///
    /// # Errors
    ///
    /// Fails with [`moq_net::StreamError::TimestampMismatch`] if the track has no
    /// [`timescale`](track::Info::timescale), since every update on it would.
    pub fn from_track(
        track: track::Producer,
        config: snapshot::Config,
    ) -> Result<Self, ValueError> {
        let info = track.info().clone();
        if info.timescale.is_none() {
            return Err(moq_net::Error::from(moq_net::StreamError::TimestampMismatch).into());
        }
        Ok(Self {
            shared: Arc::new(Mutex::new(Shared {
                producer: snapshot::Producer::new(track, config),
                info,
                last: None,
            })),
        })
    }

    /// Publishes `value`, stamped now.
    ///
    /// Returns the encoded size of the frame written, or `None` if `value`
    /// equals the current value and nothing was written.
    ///
    /// # Errors
    ///
    /// Fails with [`moq_net::Error::Closed`] once the track is finished, and
    /// with any error of [`snapshot::Producer::update`].
    pub fn update(&self, value: &T) -> Result<Option<usize>, ValueError> {
        let mut shared = self.lock();
        let at = shared.next(Timestamp::from(Instant::now()))?;
        let written = shared.producer.update(value, at)?;
        if written.is_some() {
            shared.advance(at);
        }
        Ok(written)
    }

    /// Publishes `value` at `at`, a time the caller chose.
    ///
    /// The caller owns the order: an `at` that starts a group at or before
    /// the previous group fails with [`moq_net::StreamError::TimestampMismatch`]. A
    /// later [`update`](Self::update) stamps after `at`.
    ///
    /// # Errors
    ///
    /// As [`update`](Self::update), and fails with
    /// [`moq_net::StreamError::TimestampMismatch`] for an `at` the track cannot
    /// take.
    pub fn update_at(&self, value: &T, at: Timestamp) -> Result<Option<usize>, ValueError> {
        let mut shared = self.lock();
        let at = shared.info.rescale(at)?;
        let written = shared.producer.update(value, at)?;
        if written.is_some() {
            shared.advance(at);
        }
        Ok(written)
    }

    /// Edits the current value in place and publishes it, stamped now.
    ///
    /// The closure receives the current value: everything published so far,
    /// or `T::default()` if nothing has been. An unchanged value publishes
    /// nothing. See [`snapshot::Producer::mutate`].
    ///
    /// # Errors
    ///
    /// As [`update`](Self::update), and fails if the current value does not
    /// deserialize as `T`.
    pub fn mutate(&self, edit: impl FnOnce(&mut T)) -> Result<(), ValueError>
    where
        T: Default + DeserializeOwned,
    {
        let mut shared = self.lock();
        let at = shared.next(Timestamp::from(Instant::now()))?;
        shared.producer.mutate(edit, at)?;
        // `mutate` does not say whether it wrote, so count the stamp as used.
        // A spare tick only moves the next stamp ahead, which is harmless.
        shared.advance(at);
        Ok(())
    }

    /// Finishes the track, so readers see it end.
    ///
    /// Clones then fail to update with [`moq_net::Error::Closed`]. Dropping
    /// the last clone finishes the track too, so call this only to see the
    /// error or to end the track while clones remain.
    ///
    /// # Errors
    ///
    /// Fails if the track was aborted, or if finishing it fails.
    pub fn finish(self) -> Result<(), ValueError> {
        let producer = self.lock().producer.clone();
        producer.finish().map(drop).map_err(ValueError::from)
    }

    /// Returns the moq-json producer, for `poll_refresh`, `cut` or `consume`.
    ///
    /// It shares the track with the writer: a write through it bypasses the
    /// stamps, and the writer's last clone finishes the track for it too.
    pub fn producer(&self) -> snapshot::Producer<T> {
        self.lock().producer.clone()
    }

    /// Locks the shared state.
    fn lock(&self) -> MutexGuard<'_, Shared<T>> {
        // The lock is held across the caller's `mutate` closure, so a panic
        // there poisons it. The state stays consistent, since `last` moves only
        // after a write, so recover rather than fail every later update.
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<T: Serialize> Shared<T> {
    /// Returns `now` at the track's timescale, or one tick after the last stamp if `now` is not past it.
    fn next(&self, now: Timestamp) -> Result<Timestamp, ValueError> {
        let now = self.info.rescale(now)?;
        Ok(match self.last {
            Some(last) if now <= last => tick_after(last).unwrap_or(now),
            _ => now,
        })
    }

    /// Records `at` as written, if it is later than the last stamp.
    fn advance(&mut self, at: Timestamp) {
        if self.last.is_none_or(|last| at > last) {
            self.last = Some(at);
        }
    }
}

impl<T: Serialize> Drop for Shared<T> {
    /// Finishes the track if no one finished it, so readers see it end.
    fn drop(&mut self) {
        // Finishing a finished track does nothing, and an aborted one already
        // ended with its cause, so the error carries nothing to act on.
        let _finished = self.producer.clone().finish();
    }
}

/// Returns the timestamp one tick of its own scale after `at`, or `None` at the end of the range.
fn tick_after(at: Timestamp) -> Option<Timestamp> {
    let scale = at.scale()?;
    Timestamp::new(at.value().checked_add(1)?, scale).ok()
}
