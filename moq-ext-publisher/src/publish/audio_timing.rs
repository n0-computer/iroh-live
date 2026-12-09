//! The timing of each PCM frame an audio publication hands to its encoder.

use std::time::Instant;

use moq_ext_sources::AudioFormat;

use super::timings::Timings;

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
    /// A microphone stamps its frames on the broadcast clock, and the
    /// publication slips samples until [`timestamp`](Self::timestamp) follows
    /// these stamps, so for a microphone the two differ by the drift between
    /// the device's clock and the host's that it has not yet corrected.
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
    /// Whether the timeline starts over at the frame instead of following the frame before it.
    ///
    /// True for the first frame of each publication, as after a
    /// [`set_audio`](crate::LocalBroadcast::set_audio), after a microphone
    /// reported missing samples, and where the source's timeline jumped.
    /// Frames lost in between show in [`dropped`](Self::dropped) instead.
    pub discontinuity: bool,
    /// How many of the source's frames the publication lost since the frame encoded before it.
    ///
    /// Counted for every frame, timed or not, so a stream taken late
    /// reports nothing from before it. A microphone's lost samples show only
    /// in [`discontinuity`](Self::discontinuity).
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
/// It goes on across [`set_audio`](crate::LocalBroadcast::set_audio) calls.
/// [`Timings`] describes how it ends and keeps up.
pub type AudioTimings = Timings<AudioFrameTiming>;
