//! Publishing what a [`MediaSpec`] names, opened and set in one call.

use moq_ext_sources::{
    AudioSource, Error, VideoSource,
    spec::{AudioSourceSpec, MediaSpec, VideoOpenOptions},
};
#[cfg(feature = "file")]
use moq_ext_sources::{EncodedAudio, EncodedVideo, MediaFile, spec::VideoSourceSpec};
#[cfg(feature = "file")]
use tracing::{debug, warn};

use super::{AudioEncoding, LocalBroadcast, VideoEncoding, music, pcm, voice};

/// How [`LocalBroadcast::set_spec`] encodes the sources it opens.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MediaEncoding {
    /// The renditions of a raw video source.
    pub video: VideoEncoding,
    /// The encoding of a raw audio source.
    ///
    /// `None` picks [`voice`] for a microphone and [`music`] for anything
    /// else. A PCM encoding takes the rate and layout of a source that
    /// reports them, so the samples go out as they come in.
    pub audio: Option<AudioEncoding>,
}

impl MediaEncoding {
    /// Creates an encoding of `video`, with the audio encoding picked by the source.
    #[must_use]
    pub fn new(video: VideoEncoding) -> Self {
        Self { video, audio: None }
    }

    /// Returns this encoding with `audio` as the audio encoding.
    #[must_use]
    pub fn with_audio(mut self, audio: impl Into<AudioEncoding>) -> Self {
        self.audio = Some(audio.into());
        self
    }

    /// Returns the encoding of `source`, which `spec` names.
    fn audio_for(&self, spec: Option<&AudioSourceSpec>, source: &AudioSource) -> AudioEncoding {
        let encoding = self.audio.clone().unwrap_or_else(|| match spec {
            Some(AudioSourceSpec::Microphone(_)) => voice(),
            _ => music(),
        });
        match source.format() {
            Some(format) if encoding.config.codec == moq_audio::encode::Codec::Pcm => {
                pcm(format).with_group_span(encoding.group_span)
            }
            _ => encoding,
        }
    }
}

impl Default for MediaEncoding {
    /// Returns the default [`VideoEncoding`], with the audio encoding picked by the source.
    fn default() -> Self {
        Self::new(VideoEncoding::default())
    }
}

impl From<VideoEncoding> for MediaEncoding {
    fn from(video: VideoEncoding) -> Self {
        Self::new(video)
    }
}

/// The video a spec names, opened.
enum Video {
    /// No video.
    Clear,
    /// Raw pictures, for the encoder.
    Raw(VideoSource),
    /// A file's H.264, as it is stored.
    #[cfg(feature = "file")]
    Encoded(EncodedVideo),
}

/// The audio a spec names, opened.
enum Audio {
    /// The audio as it is.
    Keep,
    /// No audio.
    Clear,
    /// Raw samples, for the encoder.
    Raw(AudioSource),
    /// A file's AAC, as it is stored.
    #[cfg(feature = "file")]
    Encoded(EncodedAudio),
}

impl LocalBroadcast {
    /// Opens the sources `spec` names with default options and publishes them.
    ///
    /// The same as [`set_spec_with`](Self::set_spec_with) with the default
    /// [`VideoOpenOptions`]. See there for what opens and what it replaces.
    ///
    /// # Errors
    ///
    /// As [`set_spec_with`](Self::set_spec_with).
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// use moq_ext_publisher::{LocalBroadcast, MediaEncoding};
    /// use moq_ext_sources::spec::MediaSpec;
    ///
    /// let broadcast = LocalBroadcast::new();
    /// broadcast
    ///     .set_spec(&MediaSpec::test(), MediaEncoding::default())
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn set_spec(
        &self,
        spec: &MediaSpec,
        encoding: impl Into<MediaEncoding>,
    ) -> Result<(), Error> {
        let options = VideoOpenOptions::default();
        self.set_spec_with(spec, &options, encoding).await
    }

    /// Opens the sources `spec` names with `options` and publishes them.
    ///
    /// The video opens with `options` and its raw pictures encode into
    /// `encoding.video`. A `file:` video goes out as it is stored, its H.264
    /// in one rendition, unless [`MediaSpec::reencode`] decodes it into the
    /// renditions. Without [`MediaSpec::audio`], a `file:` video brings the
    /// file's own audio, passed through or decoded as the video is, and any
    /// other video leaves the audio as it is. An audio source of the video's
    /// file plays against the file's clock, as does any file
    /// `VideoOpenOptions::with_file` holds. The file's own audio is left out
    /// with a warning if it does not open, for example in another codec than
    /// AAC. Passed through, the video is left out the same way if the audio
    /// goes out, as `set_encoded_file` does. A file without video publishes
    /// its audio alone.
    ///
    /// Every source opens before any is set, so a source that fails to open
    /// leaves the broadcast as it was. A microphone opens without echo
    /// cancellation, as [`AudioSourceSpec::open`] does: open it with a
    /// canceller and pass it to [`set_audio`](Self::set_audio) instead. A
    /// passthrough file leaves [`video_source`](Self::video_source) empty.
    ///
    /// Cancellation safe: dropping the future drops the sources it opened.
    ///
    /// # Errors
    ///
    /// Fails if a source does not open, as
    /// [`VideoSourceSpec::open`](moq_ext_sources::spec::VideoSourceSpec::open)
    /// and [`AudioSourceSpec::open`] do, with [`Error::InvalidConfig`] for a
    /// file that has neither video nor audio while the spec names no other
    /// audio, for a file whose video does not open and whose own audio does
    /// not go out instead, for an encoding that [`set_video`](Self::set_video)
    /// or [`set_audio`](Self::set_audio) refuses, and with [`Error::Closed`]
    /// after [`close`](Self::close).
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// use moq_ext_publisher::{LocalBroadcast, VideoEncoding, VideoRendition};
    /// use moq_ext_sources::spec::{AudioSourceSpec, MediaSpec, TestTone, VideoOpenOptions};
    ///
    /// let broadcast = LocalBroadcast::new();
    /// let spec =
    ///     MediaSpec::new("test:bounce".parse()?).with_audio(AudioSourceSpec::Test(TestTone::Beeps));
    /// let encoding = VideoEncoding::single(VideoRendition::p360());
    /// let options = VideoOpenOptions::default().with_size(moq_video::Size::new(640, 360));
    /// broadcast.set_spec_with(&spec, &options, encoding).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn set_spec_with(
        &self,
        spec: &MediaSpec,
        options: &VideoOpenOptions,
        encoding: impl Into<MediaEncoding>,
    ) -> Result<(), Error> {
        self.check_open()?;
        let encoding = encoding.into();
        let (video, audio) = open(spec, options).await?;
        // The audio is set first and refuses a bad encoding before anything
        // changes, so the video is checked before it.
        if let Video::Raw(source) = &video {
            encoding.video.validate(source.format().rate)?;
        }
        match audio {
            Audio::Keep => {}
            Audio::Clear => self.clear_audio(),
            Audio::Raw(source) => {
                let audio = encoding.audio_for(spec.audio.as_ref(), &source);
                self.set_audio(source, audio)?;
            }
            #[cfg(feature = "file")]
            Audio::Encoded(source) => self.set_encoded_audio(source)?,
        }
        match video {
            Video::Clear => self.clear_video(),
            Video::Raw(source) => self.set_video(source, encoding.video)?,
            #[cfg(feature = "file")]
            Video::Encoded(source) => self.set_encoded_video(source)?,
        }
        Ok(())
    }
}

/// Opens the video and the audio `spec` names.
async fn open(spec: &MediaSpec, options: &VideoOpenOptions) -> Result<(Video, Audio), Error> {
    #[cfg(feature = "file")]
    if let VideoSourceSpec::File { path, looping } = &spec.video {
        let file = options
            .open_file(path, moq_ext_sources::FileEnd::looping(*looping))
            .await?;
        return open_file(spec, options, file).await;
    }
    let video = match spec.video.open(options).await? {
        Some(source) => Video::Raw(source),
        None => Video::Clear,
    };
    let audio = match &spec.audio {
        None => Audio::Keep,
        Some(audio) => open_audio(audio, options).await?,
    };
    Ok((video, audio))
}

/// Opens the video of `file`, which `spec` names, and the audio that goes with it.
#[cfg(feature = "file")]
async fn open_file(
    spec: &MediaSpec,
    options: &VideoOpenOptions,
    file: MediaFile,
) -> Result<(Video, Audio), Error> {
    if file.info().video.is_none() && file.info().audio.is_none() && spec.audio.is_none() {
        return Err(Error::invalid(format!(
            "{} has neither video nor audio",
            file.path().display()
        )));
    }
    let video = match (&file.info().video, spec.reencode) {
        (None, _) => Ok(Video::Clear),
        (Some(_), false) => file.encoded_video().map(Video::Encoded),
        (Some(_), true) => file.video(Default::default()).await.map(Video::Raw),
    };
    // An audio source of the video's file shares its clock.
    let options = options.clone().with_file(file.clone());
    let audio = match &spec.audio {
        Some(audio) => open_audio(audio, &options).await?,
        None if file.info().audio.is_none() => {
            debug!(path = %file.path().display(), "the file has no audio");
            Audio::Clear
        }
        None => {
            let audio = if spec.reencode {
                file.audio().map(Audio::Raw)
            } else {
                file.encoded_audio().map(Audio::Encoded)
            };
            match (audio, &video) {
                (Ok(audio), _) => audio,
                (Err(err), Ok(_)) => {
                    warn!(error = %err, "publishing the file's video without its audio");
                    Audio::Clear
                }
                (Err(_), Err(_)) => Audio::Clear,
            }
        }
    };
    // A passthrough file whose own audio goes out stays up without its video.
    let video = match video {
        Err(err) if !spec.reencode && matches!(audio, Audio::Encoded(_)) => {
            warn!(error = %err, "publishing the file's audio without its video");
            Video::Clear
        }
        video => video?,
    };
    Ok((video, audio))
}

/// Opens the audio source `spec` names, a file through the one `options` holds if the paths match.
#[cfg_attr(
    not(feature = "file"),
    expect(unused_variables, reason = "only a file reads the options")
)]
async fn open_audio(spec: &AudioSourceSpec, options: &VideoOpenOptions) -> Result<Audio, Error> {
    #[cfg(feature = "file")]
    if let AudioSourceSpec::File { path, looping } = spec {
        let file = options
            .open_file(path, moq_ext_sources::FileEnd::looping(*looping))
            .await?;
        return file.audio().map(Audio::Raw);
    }
    Ok(match spec.open().await? {
        Some(source) => Audio::Raw(source),
        None => Audio::Clear,
    })
}
