//! The timing of each PCM frame an audio publication hands to its encoder.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use moq_ext_sources::AudioFormat;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// How many timings an [`AudioTimings`] may lag before it loses the oldest.
///
/// Sources deliver 10 to 60 ms per frame, so this is five to thirty seconds
/// of audio.
const TIMING_BUFFER: usize = 512;

/// What a broadcast recorded of one PCM frame it handed to its audio encoder.
///
/// A frame is what the source delivered at once: a buffer of a microphone, or
/// one push into an [`AudioSource::push`](moq_ext_sources::AudioSource::push)
/// sender. The encoder cuts the samples into packets of its own frame
/// duration, so one frame may complete no packet, one, or several.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AudioFrameTiming {
    /// The timestamp the source gave the frame, on the source's own clock.
    ///
    /// A microphone stamps its frames on the broadcast clock, so for a
    /// microphone this equals [`timestamp`](Self::timestamp).
    pub source_timestamp: moq_net::Timestamp,
    /// The timestamp the frame was handed to the encoder with, on the broadcast clock.
    ///
    /// The encoder anchors its timeline at the first frame and counts samples
    /// from there, so the packets it publishes may be stamped a little apart
    /// from this.
    pub timestamp: moq_net::Timestamp,
    /// The samples per channel in the frame.
    pub samples: usize,
    /// The sample rate and channel layout of the frame's interleaved `f32` samples.
    pub format: AudioFormat,
    /// When the frame entered its source, if known.
    ///
    /// For a microphone, the instant the device captured the frame's first
    /// sample, as the platform reports it. For any other source, when its
    /// producer pushed the frame into its sender, which for a file or a tone
    /// is when the generating thread made it.
    pub captured_at: Option<Instant>,
    /// When the publication handed the frame to the encoder.
    pub written_at: Instant,
    /// When the encoder returned, with every packet the frame completed published to the track.
    pub encoded_at: Instant,
    /// How many encoded packets the frame completed and published.
    ///
    /// Zero for a frame that leaves a partial packet in the encoder, and for
    /// one whose packets a voice encoding dropped as silence.
    pub packets: u64,
    /// The payload bytes of those packets.
    pub encoded_bytes: u64,
    /// Whether the frame does not follow on from the frame timed before it.
    ///
    /// True for the first frame of each publication, as after a
    /// [`set_audio`](crate::LocalBroadcast::set_audio), after frames were
    /// lost, after a microphone reported missing samples, and where the
    /// source's timeline jumped.
    pub discontinuity: bool,
    /// How many of the source's frames the publication lost since the frame timed before it.
    ///
    /// A microphone's lost samples show only in
    /// [`discontinuity`](Self::discontinuity).
    pub dropped: u64,
    /// Whether the broadcast's audio was muted, so the frame was encoded as silence.
    pub muted: bool,
}

/// A stream of the [`AudioFrameTiming`]s of a broadcast's audio.
///
/// [`LocalBroadcast::audio_timings`](crate::LocalBroadcast::audio_timings)
/// returns it. It yields one timing for each PCM frame of a raw
/// [`AudioSource`](moq_ext_sources::AudioSource), the microphone included,
/// that the broadcast encodes from then on. Pre-encoded audio yields nothing.
/// It goes on across [`set_audio`](crate::LocalBroadcast::set_audio) calls,
/// and ends once the broadcast is closed or every handle to it is dropped.
///
/// While no stream exists the audio task measures nothing. A stream that
/// falls more than 512 timings behind loses the oldest, which
/// [`missed`](Self::missed) counts, and never slows the audio down.
#[derive(Debug)]
pub struct AudioTimings {
    timings: broadcast::Receiver<AudioFrameTiming>,
    /// Cancelled once the broadcast is closed and its audio task has stopped.
    finished: CancellationToken,
    observers: Arc<AtomicUsize>,
    missed: u64,
}

impl AudioTimings {
    /// Returns the next timing, waiting for it, or `None` once the stream ended.
    ///
    /// Skips the timings this stream lagged past. Cancellation safe.
    pub async fn next(&mut self) -> Option<AudioFrameTiming> {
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
    pub fn try_next(&mut self) -> Option<AudioFrameTiming> {
        loop {
            match self.timings.try_recv() {
                Ok(timing) => return Some(timing),
                Err(broadcast::error::TryRecvError::Lagged(missed)) => self.missed += missed,
                Err(_) => return None,
            }
        }
    }

    /// Returns how many timings this stream lost because it fell behind.
    #[must_use]
    pub fn missed(&self) -> u64 {
        self.missed
    }
}

impl Drop for AudioTimings {
    fn drop(&mut self) {
        self.observers.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The sending end of every [`AudioTimings`] of a broadcast.
#[derive(Debug, Clone)]
pub(super) struct AudioTimingSender {
    sender: broadcast::Sender<AudioFrameTiming>,
    /// The live [`AudioTimings`], counted apart because the channel's own count takes a lock.
    observers: Arc<AtomicUsize>,
}

impl Default for AudioTimingSender {
    fn default() -> Self {
        Self {
            sender: broadcast::Sender::new(TIMING_BUFFER),
            observers: Arc::default(),
        }
    }
}

impl AudioTimingSender {
    /// Returns a stream of the timings sent from now on, which ends once `finished` is cancelled.
    pub(super) fn subscribe(&self, finished: CancellationToken) -> AudioTimings {
        self.observers.fetch_add(1, Ordering::Relaxed);
        AudioTimings {
            timings: self.sender.subscribe(),
            finished,
            observers: self.observers.clone(),
            missed: 0,
        }
    }

    /// Reports whether any [`AudioTimings`] exists, so a frame is worth timing.
    pub(super) fn is_observed(&self) -> bool {
        self.observers.load(Ordering::Relaxed) > 0
    }

    /// Hands `timing` to every stream, without waiting for any.
    pub(super) fn send(&self, timing: AudioFrameTiming) {
        // An error only means no stream is attached.
        let _ = self.sender.send(timing);
    }
}
