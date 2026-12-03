//! How a broadcast encodes its sources: renditions and their presets.

use std::{collections::BTreeSet, time::Duration};

use moq_ext_sources::{AudioFormat, AudioKind, AudioSource, Error};
use moq_net::bandwidth::Rate;

/// The frame durations Opus accepts, in microseconds.
///
/// Another one would fail later in the publication, after `set_audio` has
/// returned.
const OPUS_FRAMES_MICROS: [u128; 6] = [2_500, 5_000, 10_000, 20_000, 40_000, 60_000];

/// How a video source is encoded: one or more renditions of the same picture.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct VideoEncoding {
    /// The renditions, which a subscriber chooses among.
    pub renditions: Vec<VideoRendition>,
    /// Whether the broadcast records when each published frame was captured and encoded.
    ///
    /// The broadcast moves source timestamps onto its own clock, so a
    /// subscriber only ever sees broadcast timestamps. The record maps one
    /// back for [`LocalBroadcast::video_timing`](crate::LocalBroadcast::video_timing),
    /// for a round-trip measurement such as capture-to-result latency. It
    /// keeps 64 bytes for each of the last 512 frames, no pixels. Off by
    /// default.
    pub record_timing: bool,
}

impl VideoEncoding {
    /// Encodes one rendition.
    #[must_use]
    pub fn single(rendition: VideoRendition) -> Self {
        Self::ladder([rendition])
    }

    /// Encodes a simulcast ladder: several renditions of the same picture.
    #[must_use]
    pub fn ladder(renditions: impl IntoIterator<Item = VideoRendition>) -> Self {
        Self {
            renditions: renditions.into_iter().collect(),
            record_timing: false,
        }
    }

    /// Returns this encoding with [`record_timing`](Self::record_timing) set to `record`.
    #[must_use]
    pub fn with_record_timing(mut self, record: bool) -> Self {
        self.record_timing = record;
        self
    }

    /// Checks everything that can be checked without opening an encoder.
    pub(crate) fn validate(&self, source: moq_video::FrameRate) -> Result<(), Error> {
        if self.renditions.is_empty() {
            return Err(Error::invalid(
                "a video encoding needs at least one rendition",
            ));
        }
        let mut seen = BTreeSet::new();
        for rendition in &self.renditions {
            if rendition.name.is_empty() {
                return Err(Error::invalid("a rendition name cannot be empty"));
            }
            if !seen.insert(rendition.name.as_str()) {
                return Err(Error::invalid(format!(
                    "two renditions are named {}",
                    rendition.name
                )));
            }
            if let Some(size) = rendition.size
                && (size.width == 0
                    || size.height == 0
                    || size.width % 2 == 1
                    || size.height % 2 == 1)
            {
                return Err(Error::invalid(format!(
                    "rendition {} has size {size}, but both sides must be even and non-zero",
                    rendition.name
                )));
            }
            if let Some(rate) = rendition.rate
                && rate.as_f64() > source.as_f64()
            {
                return Err(Error::invalid(format!(
                    "rendition {} asks for {rate} fps from a source that runs at {source}",
                    rendition.name
                )));
            }
            if rendition.config.join.is_zero() {
                return Err(Error::invalid(format!(
                    "rendition {} has a zero keyframe interval",
                    rendition.name
                )));
            }
            // OpenH264 is the one encoder every build carries, and it only
            // encodes H.264. A software-only H.265 rendition can never open.
            if rendition.config.codec == moq_video::encode::Codec::H265
                && rendition.config.backend == moq_video::encode::Backend::Software
            {
                return Err(n0_error::e!(Error::NoEncoder {
                    codec: "H.265 in software".to_string()
                }));
            }
        }
        Ok(())
    }
}

impl Default for VideoEncoding {
    /// Returns one rendition named `video` at the source's size and rate.
    fn default() -> Self {
        Self::single(VideoRendition::default())
    }
}

/// One encoding of a broadcast's picture.
///
/// The encoder settings are moq-video's own [`Config`]. Its `width`, `height`
/// and `framerate` are filled in from [`size`](Self::size), [`rate`](Self::rate)
/// and the source when the rendition opens, and so is its `color` unless set.
/// Its `resize` is filled in with moq-video's defaults unless set, so a frame
/// of another size is scaled on the encoder's thread.
/// Its `join` is the keyframe interval: a subscriber cannot draw anything
/// before a keyframe, so it sets how long a new viewer waits for a picture and
/// how long a rendition switch takes.
///
/// [`Config`]: moq_video::encode::Config
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct VideoRendition {
    /// The track name, which a subscriber picks the rendition by.
    pub name: String,
    /// The encoded size. `None` encodes at the source's own size.
    pub size: Option<moq_video::Size>,
    /// The frame rate. `None` follows the source. It cannot exceed the source's rate.
    pub rate: Option<moq_video::FrameRate>,
    /// The encoder settings: bitrate, keyframe interval, codec, backend, preset.
    pub config: moq_video::encode::Config,
}

impl VideoRendition {
    /// Creates a rendition at the source's size with moq-video's default settings.
    ///
    /// The defaults are H.264 from any backend, a keyframe every two seconds,
    /// and a bitrate derived from the size and rate.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        let rate = moq_video::FrameRate::new(30, 1).expect("30 fps is a valid rate");
        Self {
            name: name.into(),
            size: None,
            rate: None,
            // The size and rate are placeholders until the rendition opens.
            config: moq_video::encode::Config::new(0, 0, rate),
        }
    }

    /// Returns this rendition encoded at `size` instead of the source's size.
    #[must_use]
    pub fn with_size(mut self, size: moq_video::Size) -> Self {
        self.size = Some(size);
        self
    }

    /// Returns this rendition at `rate` instead of the source's frame rate.
    #[must_use]
    pub fn with_rate(mut self, rate: moq_video::FrameRate) -> Self {
        self.rate = Some(rate);
        self
    }

    /// Returns `360p`: 640x360 at 500 kbit/s.
    #[must_use]
    pub fn p360() -> Self {
        Self::preset("360p", 640, 360, 500)
    }

    /// Returns `720p`: 1280x720 at 1.8 Mbit/s.
    #[must_use]
    pub fn p720() -> Self {
        Self::preset("720p", 1280, 720, 1_800)
    }

    /// Creates a 16:9 preset with a bitrate chosen for 30 fps camera content.
    ///
    /// The bitrate is close to the 0.07 bit per pixel that moq-video derives
    /// on its own. At 30 fps that is 484 kbit/s for 360p, a little below the
    /// preset, and 1.94 Mbit/s for 720p, a little above it. moq-transcode's
    /// default ladder spends more, 2.5 Mbit/s at 720p. Set
    /// [`Config::bitrate`](moq_video::encode::Config::bitrate) for another
    /// trade between quality and the links a rendition fits.
    fn preset(name: &str, width: u32, height: u32, kbps: u64) -> Self {
        let mut rendition = Self::new(name);
        rendition.size = Some(moq_video::Size::new(width, height));
        rendition.config.bitrate = Some(Rate::from_kbps(kbps));
        rendition
    }

    /// Returns the encoder config for this rendition of a source of `size` at `rate`.
    pub(crate) fn encode_config(
        &self,
        size: moq_video::Size,
        rate: moq_video::FrameRate,
        color: Option<moq_video::Color>,
    ) -> moq_video::encode::Config {
        let size = self.size.unwrap_or(size);
        let mut config = self.config.clone();
        config.width = size.width;
        config.height = size.height;
        config.framerate = self.rate.unwrap_or(rate);
        config.color = config.color.or(color);
        // A frame of another size than the track advertises is scaled on the
        // encoder's own thread, so the source's thread and the encode task
        // never do the pixel work.
        config.resize.get_or_insert_with(Default::default);
        config
    }
}

impl Default for VideoRendition {
    /// Returns a rendition named `video` at the source's size and rate.
    fn default() -> Self {
        Self::new("video")
    }
}

/// How an audio source is encoded: moq-audio's encoder settings and the span of each group.
///
/// Build one from a preset such as [`voice`](Self::voice), or from any
/// moq-audio [`Config`] through `From`. Each preset has moq-audio's default
/// group span of 100 ms.
///
/// [`Config`]: moq_audio::encode::Config
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AudioEncoding {
    /// The encoder settings: codec, sample rate, layout, bitrate, frame duration.
    pub config: moq_audio::encode::Config,
    /// How much audio each group carries, moq-audio's `join`.
    ///
    /// Each group is a stream of its own on the wire. A shorter span loses
    /// less audio when a packet is lost, since a loss stalls only the rest of
    /// its group, and lets a new subscriber start closer to the live edge. A
    /// longer one opens fewer streams, which matters most at a media relay that
    /// fans out to many subscribers. moq-audio's default is 100 ms; 20 ms, one
    /// Opus frame per group, was its default before. It cannot be zero.
    pub group_span: Duration,
}

impl AudioEncoding {
    /// Creates an encoding of `config` with moq-audio's default group span.
    #[must_use]
    pub fn new(config: moq_audio::encode::Config) -> Self {
        Self {
            config,
            group_span: moq_audio::encode::Options::default().join,
        }
    }

    /// Returns Opus mono at 32 kbit/s in 20 ms frames, for speech.
    #[must_use]
    pub fn voice() -> Self {
        Self::opus(moq_audio::Layout::Mono, 32)
    }

    /// Returns Opus stereo at 128 kbit/s in 20 ms frames, for music.
    #[must_use]
    pub fn music() -> Self {
        Self::opus(moq_audio::Layout::Stereo, 128)
    }

    /// Returns uncompressed PCM in 20 ms frames at the rate and layout of `format`.
    ///
    /// Pass the source's own format, so the samples go out as they come in. A
    /// microphone's format is known only once it opens, and is resampled to
    /// whatever is passed here.
    #[must_use]
    pub fn pcm(format: AudioFormat) -> Self {
        let input = moq_audio::encode::Input::new(format.sample_rate, format.layout);
        moq_audio::encode::Config::from_input(moq_audio::encode::Codec::Pcm, &input).into()
    }

    /// Returns Opus at 48 kHz in `layout` at `kbps`.
    fn opus(layout: moq_audio::Layout, kbps: u64) -> Self {
        let mut config = moq_audio::encode::Config::new(48_000, layout);
        config.codec = moq_audio::encode::Codec::Opus;
        config.bitrate = Some(Rate::from_kbps(kbps));
        config.into()
    }

    /// Returns the encoding of `source` when nobody gave one.
    ///
    /// [`voice`](Self::voice) for a microphone, [`music`](Self::music) for
    /// any other source, such as a file or the system's audio.
    pub(crate) fn default_for(source: &AudioSource) -> Self {
        let microphone = match source.kind() {
            #[cfg(feature = "capture")]
            AudioKind::Microphone(config) => config.source != moq_audio::capture::Source::System,
            AudioKind::Pcm { .. } => false,
            #[allow(
                unreachable_patterns,
                reason = "a microphone without this crate's `capture` feature"
            )]
            _ => true,
        };
        if microphone {
            Self::voice()
        } else {
            Self::music()
        }
    }

    /// Returns this encoding for `source`: PCM at the source's own format, any other as it is.
    pub(crate) fn for_source(self, source: &AudioSource) -> Self {
        match source.format() {
            Some(format) if self.config.codec == moq_audio::encode::Codec::Pcm => {
                Self::pcm(format).with_group_span(self.group_span)
            }
            _ => self,
        }
    }

    /// Returns this encoding with each group carrying `span` of audio.
    ///
    /// See [`group_span`](Self::group_span) for the trade-off.
    #[must_use]
    pub fn with_group_span(mut self, span: Duration) -> Self {
        self.group_span = span;
        self
    }

    /// Returns the track name this encoding publishes under.
    pub(crate) fn track_name(&self) -> String {
        self.config.codec.to_string()
    }

    /// Returns moq-audio's publication options for this encoding under `track`.
    pub(crate) fn options(&self, track: String) -> moq_audio::encode::Options {
        let mut options = moq_audio::encode::Options::default();
        options.track = Some(track);
        options.config = self.config.clone();
        options.join = self.group_span;
        options
    }

    /// Checks everything that can be checked without opening an encoder.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        let config = &self.config;
        if config.codec == moq_audio::encode::Codec::Pcm && config.bitrate.is_some() {
            return Err(Error::invalid(
                "PCM's bitrate follows from its rate and layout and cannot be set",
            ));
        }
        if config.frame_duration.is_zero() {
            return Err(Error::invalid("an audio frame duration cannot be zero"));
        }
        if config.codec == moq_audio::encode::Codec::Opus
            && !OPUS_FRAMES_MICROS.contains(&config.frame_duration.as_micros())
        {
            return Err(Error::invalid(format!(
                "Opus encodes frames of 2.5, 5, 10, 20, 40 or 60 ms, not {:?}",
                config.frame_duration
            )));
        }
        if self.group_span.is_zero() {
            return Err(Error::invalid("an audio group span cannot be zero"));
        }
        Ok(())
    }
}

impl From<moq_audio::encode::Config> for AudioEncoding {
    fn from(config: moq_audio::encode::Config) -> Self {
        Self::new(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fps(n: u32) -> moq_video::FrameRate {
        moq_video::FrameRate::new(n, 1).expect("valid")
    }

    #[test]
    fn an_empty_ladder_is_refused() {
        let encoding = VideoEncoding::ladder([]);
        assert!(matches!(
            encoding.validate(fps(30)),
            Err(Error::InvalidConfig { .. })
        ));
    }

    #[test]
    fn duplicate_names_are_refused() {
        let encoding = VideoEncoding::ladder([VideoRendition::p360(), VideoRendition::p360()]);
        assert!(matches!(
            encoding.validate(fps(30)),
            Err(Error::InvalidConfig { .. })
        ));
    }

    #[test]
    fn a_rate_above_the_source_is_refused() {
        let encoding = VideoEncoding::single(VideoRendition {
            rate: Some(fps(60)),
            ..VideoRendition::p360()
        });
        assert!(encoding.validate(fps(30)).is_err());
        assert!(encoding.validate(fps(60)).is_ok());
    }

    #[test]
    fn software_h265_has_no_encoder() {
        let mut rendition = VideoRendition::p360();
        rendition.config.codec = moq_video::encode::Codec::H265;
        rendition.config.backend = moq_video::encode::Backend::Software;
        assert!(matches!(
            VideoEncoding::single(rendition).validate(fps(30)),
            Err(Error::NoEncoder { .. })
        ));
    }

    #[test]
    fn the_keyframe_interval_sets_the_encoder_join() {
        let mut rendition = VideoRendition::new("video");
        rendition.config.join = Duration::from_secs(1);
        let size = moq_video::Size::new(1280, 720);
        for rate in [fps(30), fps(15)] {
            let config = rendition.encode_config(size, rate, None);
            assert_eq!(config.join, Duration::from_secs(1));
            assert_eq!(config.effective_join(), Duration::from_secs(1));
        }
    }

    #[test]
    fn the_rendition_size_and_rate_override_the_source() {
        let rendition = VideoRendition {
            rate: Some(fps(15)),
            ..VideoRendition::p360()
        };
        let config = rendition.encode_config(moq_video::Size::new(1280, 720), fps(30), None);
        assert_eq!(config.size(), moq_video::Size::new(640, 360));
        assert_eq!(config.framerate, fps(15));
        assert_eq!(config.bitrate, Some(Rate::from_kbps(500)));
    }

    #[test]
    fn the_default_encoding_is_one_rendition_at_the_source() {
        let encoding = VideoEncoding::default();
        assert_eq!(encoding.renditions.len(), 1);
        let rendition = &encoding.renditions[0];
        assert_eq!(rendition.name, "video");
        assert_eq!(rendition.size, None);
        assert_eq!(rendition.rate, None);
        assert!(!encoding.record_timing);
        assert!(encoding.validate(fps(30)).is_ok());
        let source = moq_video::Size::new(854, 480);
        let config = rendition.encode_config(source, fps(24), None);
        assert_eq!(config.size(), source);
        assert_eq!(config.framerate, fps(24));
    }

    #[test]
    fn voice_is_mono_opus() {
        let encoding = AudioEncoding::voice();
        assert_eq!(encoding.config.layout, moq_audio::Layout::Mono);
        assert_eq!(encoding.config.codec, moq_audio::encode::Codec::Opus);
        assert!(encoding.validate().is_ok());
    }

    #[test]
    fn pcm_follows_the_source() {
        let mut encoding = AudioEncoding::pcm(AudioFormat {
            sample_rate: 44_100,
            layout: moq_audio::Layout::Stereo,
        });
        assert_eq!(encoding.config.sample_rate, 44_100);
        assert_eq!(encoding.config.layout, moq_audio::Layout::Stereo);
        assert!(encoding.validate().is_ok());
        encoding.config.bitrate = Some(Rate::from_kbps(1));
        assert!(encoding.validate().is_err());
    }

    /// The group span defaults to moq-audio's and reaches its publication options.
    #[test]
    fn the_group_span_sets_the_audio_join() {
        let default = AudioEncoding::voice();
        assert_eq!(default.group_span, Duration::from_millis(100));
        assert_eq!(
            default.options("opus".to_string()).join,
            moq_audio::encode::Options::default().join
        );

        let short = AudioEncoding::voice().with_group_span(Duration::from_millis(20));
        let options = short.options("opus".to_string());
        assert_eq!(options.join, Duration::from_millis(20));
        assert_eq!(options.track.as_deref(), Some("opus"));
        assert_eq!(options.config.bitrate, Some(Rate::from_kbps(32)));
    }

    #[test]
    fn a_zero_group_span_is_refused() {
        let encoding = AudioEncoding::voice().with_group_span(Duration::ZERO);
        assert!(matches!(
            encoding.validate(),
            Err(Error::InvalidConfig { .. })
        ));
    }
}
