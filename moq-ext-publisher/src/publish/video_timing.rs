//! The timing of each frame a video rendition encodes.

use std::{sync::Arc, time::Instant};

use super::timings::Timings;

/// What a broadcast recorded of one frame a video rendition encoded and published.
///
/// Each rendition of a ladder encodes a picture on its own, so a picture that
/// several renditions encode yields one timing for each, with the same
/// [`timestamp`](Self::timestamp). The fields it shares with
/// [`AudioFrameTiming`](crate::AudioFrameTiming) mean the same there:
/// [`dropped`](Self::dropped) counts the frames lost since the frame encoded
/// before, and [`discontinuity`](Self::discontinuity) marks where the
/// timeline starts over, which a loss alone does not.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct VideoFrameTiming {
    /// The name of the rendition that encoded the frame, as in [`VideoRendition::name`].
    ///
    /// [`VideoRendition::name`]: crate::VideoRendition::name
    pub rendition: Arc<str>,
    /// The timestamp the source gave the frame, on the source's own clock.
    pub source_timestamp: moq_net::Timestamp,
    /// The timestamp the frame was published with, on the broadcast clock.
    ///
    /// A subscriber decodes the frame with this timestamp, and
    /// [`LocalBroadcast::video_timing`](crate::LocalBroadcast::video_timing)
    /// looks it up.
    pub timestamp: moq_net::Timestamp,
    /// The size the rendition encoded the frame at.
    pub size: moq_video::Size,
    /// When the frame entered its source, if known.
    ///
    /// That is when the application pushed the frame into a
    /// [`VideoSource::push`](moq_ext_sources::VideoSource::push) sender, or
    /// when a capture or generator thread handed it over.
    pub captured_at: Option<Instant>,
    /// When the rendition handed the frame to its encoder.
    ///
    /// Less [`captured_at`](Self::captured_at), it is the time the frame
    /// waited for the encoder, which includes the encoding of earlier frames.
    pub written_at: Instant,
    /// When the encoded frame was published to the rendition's track.
    ///
    /// Less [`written_at`](Self::written_at), it is the time in the encoder,
    /// scaling included. An encoder may hand a frame back only with a later
    /// one, which then counts here too.
    pub encoded_at: Instant,
    /// The payload bytes of the encoded frame.
    pub encoded_bytes: u64,
    /// Whether the encoded frame is a keyframe, which starts a group on the track.
    pub keyframe: bool,
    /// Whether the frame does not follow on from the frame this rendition encoded before it.
    ///
    /// True for the first frame of each publication, as after a
    /// [`set_video`](crate::LocalBroadcast::set_video), for the first frame a
    /// rendition encodes after nobody watched it, after its encoder reopened,
    /// and where the source's timeline jumped.
    pub discontinuity: bool,
    /// How many of the source's frames the rendition lost since its previous encoded frame.
    ///
    /// A rendition reads its source latest-wins, so frames that come while
    /// its encoder is busy replace each other, and only the newest is
    /// encoded. Frames the encoder discards on its own, and frames lost with
    /// a failed or reopened encoder, count too. Frames sent while nobody
    /// watched the rendition do not.
    pub dropped: u64,
    /// How many frames the rendition left out to keep its frame rate.
    ///
    /// Counts the frames left out since its previous encoded frame. Only a
    /// rendition with a [`rate`](crate::VideoRendition::rate) below its
    /// source's leaves frames out.
    pub skipped: u64,
}

/// A stream of the [`VideoFrameTiming`]s of a broadcast's video.
///
/// [`LocalBroadcast::video_timings`](crate::LocalBroadcast::video_timings)
/// returns it. It yields one timing for each frame that a rendition of a raw
/// [`VideoSource`](moq_ext_sources::VideoSource) encodes and publishes from
/// then on, in the order each rendition publishes them. Pre-encoded video
/// yields nothing. It goes on across
/// [`set_video`](crate::LocalBroadcast::set_video) calls. [`Timings`]
/// describes how it ends and keeps up.
pub type VideoTimings = Timings<VideoFrameTiming>;
