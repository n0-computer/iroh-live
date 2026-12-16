//! Media sources for [`moq_video`] and [`moq_audio`] that upstream moq lacks.
//!
//! A source is an opened device, file or generator that produces raw frames,
//! on a thread of its own, for a publisher to encode. A [`VideoSource`] can
//! feed several encoders at once and offers a latest-wins preview through
//! [`VideoFrames`]. An [`AudioSource`] fans PCM out to every broadcast that
//! reads it.
//!
//! The crate has no dependency on iroh and none on a transport. Its [`Error`]
//! is the one the player and the publisher return too, so an error passes
//! from a source to a broadcast unchanged. [`SlotState`] is the state of a
//! media slot on a broadcast and on a player, so a UI reports both the same
//! way, and [`stats`] counts rates the same way on both sides.
//!
//! The sources, their constructors and the features they need:
//!
//! | Source | Constructor | Feature |
//! |---|---|---|
//! | Test picture | [`VideoSource::test_pattern`], [`AudioSource::test_pattern`] | `pattern` |
//! | Moving gradient | [`VideoSource::test_gradient`] | `pattern` |
//! | Bouncing square, also drawn on demand | [`VideoSource::test_bounce`], [`BouncePattern`] | `pattern` for the source |
//! | Sine tone | [`AudioSource::tone`] | `pattern` |
//! | WAV, MP3 and MP4 audio file | [`AudioSource::file`] | `file` |
//! | MP4 file, decoded or passed through | [`MediaFile`] | `file` |
//! | Camera, display, window | [`VideoSource::capture`], [`VideoSource::camera`], [`VideoSource::screen`] | `capture` |
//! | Microphone | [`AudioSource::microphone`] | `capture` |
//! | Raspberry Pi camera through `rpicam-vid` | [`VideoSource::rpicam`], `rpicam_h264` | `rpicam` (Linux) |
//! | Pushed by the application | [`VideoSource::push`], [`AudioSource::push`], [`VideoSource::spawn`], [`AudioSource::spawn`] | always |
//! | Pushed from an audio callback | [`AudioSource::ring`] | always |
//! | Any of the above, switched while published | [`VideoSource::switchable`] | always |
//!
//! [`EncodedVideo`] and [`EncodedAudio`] are media that arrives encoded, from
//! [`MediaFile`] or `rpicam_h264`, for a broadcast to publish without an
//! encoder.
//!
//! [`VideoSource::scaled`] scales any of them to a fixed size as CPU I420,
//! not for publishing.
//!
//! [`PortalGrant`] keeps the desktop portal's grant in a file, so a later run
//! can skip the picker (Linux, `pipewire` feature).
//!
//! [`CodecBackend`] is a choice of video encoder or decoder backend, as a
//! `--encoder` or `--decoder` flag takes it.
//!
//! [`spec`] parses text specifiers such as `cam:2` or `test:gradient`, as a
//! `--video` or `--audio` flag takes them, and opens the source they name.
//!
//! The crate README lists every feature flag. [`local_task::spawn`] runs a
//! future on a thread of its own for capture streams that are not `Send`.
//! [`pending::Pending`] hands a task's result to a frame loop that cannot
//! await, for the toolkit glue crates.
//!
//! Most of this belongs upstream. The pattern and tone generators fit in
//! `moq-video`, the audio file source in `moq-audio`, and the rpicam source
//! as a `moq-video` capture backend.
//!
//! Every constructor that is `async` is cancellation safe. Dropping the
//! future stops the thread or subprocess it started and releases the device.
//! [`VideoFrames::next`] and [`FrameSender::closed`] lose nothing when dropped.
//!
//! # Examples
//!
//! ```
//! # #[cfg(feature = "pattern")]
//! # async fn example() {
//! use moq_ext_sources::VideoSource;
//!
//! let source = VideoSource::test_pattern(
//!     moq_video::Size::new(640, 360),
//!     moq_video::FrameRate::new(30, 1).expect("a valid rate"),
//! )
//! .expect("the pattern thread starts");
//! let mut frames = source.frames();
//! while let Some(frame) = frames.next().await {
//!     // draw `frame`
//! #   let _ = frame;
//! #   break;
//! }
//! # }
//! ```

#![forbid(unsafe_code)]

mod backend;
mod bounce;
mod encoded;
mod error;
pub mod frames;
#[cfg(any(feature = "capture", all(target_os = "linux", feature = "rpicam")))]
pub mod local_task;
pub mod pending;
#[cfg(all(target_os = "linux", feature = "pipewire"))]
mod portal_grant;
mod source;
pub mod spec;
pub mod stats;
mod status;

use moq_audio as audio;
use moq_video as video;

#[cfg(all(target_os = "linux", feature = "pipewire"))]
pub use self::portal_grant::PortalGrant;
#[cfg(feature = "capture")]
pub use self::source::screen_source;
#[cfg(feature = "file")]
pub use self::source::{AudioInfo, MediaFile, MediaInfo, VideoFileConfig, VideoInfo};
#[cfg(all(target_os = "linux", feature = "rpicam"))]
pub use self::source::{RpicamConfig, rpicam_h264};
pub use self::{
    backend::{CodecBackend, UnknownCodecBackend},
    bounce::BouncePattern,
    encoded::{EncodedAudio, EncodedFrame, EncodedVideo},
    error::{Error, SourceClosed},
    frames::VideoFrames,
    source::{
        AudioFormat, AudioRing, AudioSource, DemandGuard, FileEnd, FrameSender, PushError,
        VideoFormat, VideoSource, VideoSwitch,
    },
    status::{ByPtr, SlotState},
};
// Hidden because moq-ext-publisher reads audio sources through these types,
// and moq-ext-player shares `send_if_changed`. They are not part of this
// crate's API: an application publishes an `AudioSource` with
// `LocalBroadcast::set_audio`.
#[doc(hidden)]
pub use self::{
    source::{AudioKind, PcmFanout, PcmFrame, WeakPcmFanout},
    status::send_if_changed,
};
