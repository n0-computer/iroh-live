//! The stream of per-frame timings a broadcast hands out, shared by audio and video.

use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicUsize, Ordering},
};

use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// How many timings a [`Timings`] may lag before it loses the oldest.
///
/// Audio sources deliver 10 to 60 ms per frame, so this is five to thirty
/// seconds of audio. A video ladder of three 30 fps renditions fills it in
/// about six seconds.
const TIMING_BUFFER: usize = 512;

/// A stream of the per-frame timings `T` a broadcast records.
///
/// [`LocalBroadcast::audio_timings`](crate::LocalBroadcast::audio_timings)
/// returns one of [`AudioFrameTiming`](crate::AudioFrameTiming)s, and
/// [`LocalBroadcast::video_timings`](crate::LocalBroadcast::video_timings) one
/// of [`VideoFrameTiming`](crate::VideoFrameTiming)s. Each yields the timings
/// of the frames encoded from the moment it was taken. It goes on across
/// changes of the source, and ends once the broadcast is closed or every
/// handle to it is dropped.
///
/// While no stream of a kind exists, the publication measures nothing for
/// it. A stream that falls more than 512 timings behind loses the oldest,
/// which [`missed`](Self::missed) counts, and never slows the media down.
#[derive(Debug)]
pub struct Timings<T> {
    timings: broadcast::Receiver<T>,
    /// Cancelled once the broadcast is closed and its tasks have stopped.
    finished: CancellationToken,
    observers: Arc<AtomicUsize>,
    missed: u64,
}

impl<T: Clone> Timings<T> {
    /// Returns the next timing, waiting for it, or `None` once the stream ended.
    ///
    /// Skips the timings this stream lagged past. Cancellation safe.
    pub async fn next(&mut self) -> Option<T> {
        loop {
            // Biased, so the timings queued before the broadcast finished come first.
            let received = tokio::select! {
                biased;
                received = self.timings.recv() => received,
                () = self.finished.cancelled() => return self.try_next(),
            };
            match received {
                Ok(timing) => return Some(timing),
                Err(broadcast::error::RecvError::Lagged(missed)) => self.missed += missed,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }

    /// Returns the next timing if one is waiting.
    ///
    /// Returns `None` both when none is waiting and when the stream ended.
    pub fn try_next(&mut self) -> Option<T> {
        loop {
            match self.timings.try_recv() {
                Ok(timing) => return Some(timing),
                Err(broadcast::error::TryRecvError::Lagged(missed)) => self.missed += missed,
                Err(_) => return None,
            }
        }
    }
}

impl<T> Timings<T> {
    /// Returns how many timings this stream lost because it fell behind.
    #[must_use]
    pub fn missed(&self) -> u64 {
        self.missed
    }
}

impl<T> Drop for Timings<T> {
    fn drop(&mut self) {
        self.observers.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The sending end of every [`Timings`] of one kind of a broadcast.
///
/// The channel is made by the first [`subscribe`](Self::subscribe), so a
/// broadcast nobody observes holds no buffer for its timings.
#[derive(Debug)]
pub(super) struct TimingSender<T> {
    inner: Arc<SenderInner<T>>,
}

/// What every clone of a [`TimingSender`] shares.
#[derive(Debug)]
struct SenderInner<T> {
    /// The channel, made when the first stream is taken.
    sender: OnceLock<broadcast::Sender<T>>,
    /// The live [`Timings`], counted apart because the channel's own count takes a lock.
    observers: Arc<AtomicUsize>,
}

impl<T> Clone for TimingSender<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> Default for TimingSender<T> {
    fn default() -> Self {
        Self {
            inner: Arc::new(SenderInner {
                sender: OnceLock::new(),
                observers: Arc::default(),
            }),
        }
    }
}

impl<T: Clone> TimingSender<T> {
    /// Returns a stream of the timings sent from now on, which ends once `finished` is cancelled.
    pub(super) fn subscribe(&self, finished: CancellationToken) -> Timings<T> {
        let timings = self
            .inner
            .sender
            .get_or_init(|| broadcast::Sender::new(TIMING_BUFFER))
            .subscribe();
        self.inner.observers.fetch_add(1, Ordering::Relaxed);
        Timings {
            timings,
            finished,
            observers: self.inner.observers.clone(),
            missed: 0,
        }
    }

    /// Reports whether any [`Timings`] exists, so a frame is worth timing.
    pub(super) fn is_observed(&self) -> bool {
        self.inner.observers.load(Ordering::Relaxed) > 0
    }

    /// Hands `timing` to every stream, without waiting for any.
    pub(super) fn send(&self, timing: T) {
        if let Some(sender) = self.inner.sender.get() {
            // An error only means no stream is attached.
            let _ = sender.send(timing);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_channel_is_made_by_the_first_stream() {
        let sender = TimingSender::<u32>::default();
        sender.send(1);
        assert!(sender.inner.sender.get().is_none(), "nobody observed yet");
        assert!(!sender.is_observed());

        let mut timings = sender.clone().subscribe(CancellationToken::new());
        assert!(sender.inner.sender.get().is_some());
        assert!(sender.is_observed());
        sender.send(2);
        assert_eq!(
            timings.try_next(),
            Some(2),
            "timings sent before it are not kept"
        );
        assert_eq!(timings.try_next(), None);

        drop(timings);
        assert!(!sender.is_observed());
    }
}
