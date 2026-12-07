//! Per-packet records of the PCM an audio publication hands to its encoder.
//!
//! The audio task sends one [`AudioPacketRecord`] for each PCM frame it
//! encodes, into a fan-out that every [`AudioObserver`] reads. Nothing is
//! measured while nobody observes, and a slow observer loses the oldest
//! records instead of holding up the audio.

use std::time::Instant;

use moq_ext_sources::AudioFormat;
use tokio::sync::broadcast;

/// How many records an observer may lag before it loses the oldest.
///
/// Sources deliver 10 to 60 ms per frame, so this is five to thirty seconds
/// of audio.
const RECORD_BUFFER: usize = 512;

/// What a broadcast recorded of one PCM frame it handed to its audio encoder.
///
/// [`LocalBroadcast::observe_audio`](crate::LocalBroadcast::observe_audio)
/// returns a stream of them. A frame is what the source delivered at once: a
/// buffer of a microphone, or one push into an
/// [`AudioSource::push`](moq_ext_sources::AudioSource::push) sender. The
/// encoder cuts the samples into packets of its own frame duration, so one
/// frame may complete no packet, one, or several.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AudioPacketRecord {
    /// The timestamp the source gave the frame, on the source's own clock.
    ///
    /// A microphone's frames are stamped with their capture instant on the
    /// broadcast clock, so for a microphone this equals
    /// [`timestamp`](Self::timestamp).
    pub source_timestamp: moq_net::Timestamp,
    /// The timestamp the frame was handed to the encoder with, on the broadcast clock.
    ///
    /// The encoder anchors its timeline at the first frame and counts samples
    /// from there, so the packets it publishes may be stamped a little apart
    /// from this.
    pub timestamp: moq_net::Timestamp,
    /// The samples per channel in the frame.
    pub samples: u32,
    /// The sample rate and channel layout of the frame.
    ///
    /// The samples are interleaved 32-bit floats. For a microphone it is the
    /// format the device opened at.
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
    /// When the encoder returned, with every packet this frame completed published to the track.
    ///
    /// Less [`written_at`](Self::written_at), it is the time spent resampling
    /// and encoding.
    pub encoded_at: Instant,
    /// How many encoded packets the frame completed and published.
    ///
    /// Zero for a frame that leaves a partial packet in the encoder, and for
    /// one whose packets a voice encoding dropped as silence.
    pub packets: u32,
    /// The payload bytes of those packets.
    pub encoded_bytes: u64,
    /// Whether the frame does not follow on from the frame recorded before it.
    ///
    /// True for the first frame of each publication, as after a
    /// [`set_audio`](crate::LocalBroadcast::set_audio), after frames were
    /// lost, after a microphone reported missing samples, and where the
    /// source's timeline jumped.
    pub discontinuity: bool,
    /// How many of the source's frames the publication lost right before this one.
    ///
    /// A publication that falls more than a few seconds behind its source
    /// loses the oldest frames. A microphone's lost samples show only in
    /// [`discontinuity`](Self::discontinuity).
    pub dropped: u64,
    /// Whether the broadcast's audio was muted, so the frame was encoded as silence.
    pub muted: bool,
}

/// A stream of the [`AudioPacketRecord`]s of a broadcast's audio.
///
/// [`LocalBroadcast::observe_audio`](crate::LocalBroadcast::observe_audio)
/// returns it. It goes on across audio sources: a new
/// [`set_audio`](crate::LocalBroadcast::set_audio) continues it with a record
/// that has [`discontinuity`](AudioPacketRecord::discontinuity) set. An
/// observer that falls more than 512 records behind loses the oldest, which
/// [`missed`](Self::missed) counts. It never slows the audio down.
#[derive(Debug)]
pub struct AudioObserver {
    records: broadcast::Receiver<AudioPacketRecord>,
    missed: u64,
}

impl AudioObserver {
    /// Returns the next record, waiting for it.
    ///
    /// Returns `None` once every handle to the broadcast is dropped and its
    /// audio task has stopped. Skips records the observer lagged past.
    ///
    /// Cancellation safe.
    pub async fn next(&mut self) -> Option<AudioPacketRecord> {
        loop {
            match self.records.recv().await {
                Ok(record) => return Some(record),
                Err(broadcast::error::RecvError::Lagged(missed)) => self.missed += missed,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }

    /// Returns the next record if one is waiting.
    pub fn try_next(&mut self) -> Option<AudioPacketRecord> {
        loop {
            match self.records.try_recv() {
                Ok(record) => return Some(record),
                Err(broadcast::error::TryRecvError::Lagged(missed)) => self.missed += missed,
                Err(_) => return None,
            }
        }
    }

    /// Returns how many records this observer lost because it fell behind.
    #[must_use]
    pub fn missed(&self) -> u64 {
        self.missed
    }
}

/// The sending end of every [`AudioObserver`] of a broadcast.
#[derive(Debug, Clone)]
pub(super) struct AudioRecorder(broadcast::Sender<AudioPacketRecord>);

impl Default for AudioRecorder {
    fn default() -> Self {
        Self(broadcast::Sender::new(RECORD_BUFFER))
    }
}

impl AudioRecorder {
    /// Returns a new observer, which gets the records sent from now on.
    pub(super) fn observe(&self) -> AudioObserver {
        AudioObserver {
            records: self.0.subscribe(),
            missed: 0,
        }
    }

    /// Reports whether any observer is attached, so a record is worth measuring.
    pub(super) fn is_observed(&self) -> bool {
        self.0.receiver_count() > 0
    }

    /// Hands `record` to every observer, without waiting for any.
    pub(super) fn record(&self, record: AudioPacketRecord) {
        // An error only means no observer is attached.
        let _ = self.0.send(record);
    }
}
