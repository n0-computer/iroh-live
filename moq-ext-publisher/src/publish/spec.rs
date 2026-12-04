//! What a [`MediaSpec`] names, opened and set in one call.

#[cfg(feature = "file")]
use std::path::{Path, PathBuf};

use moq_ext_sources::{
    AudioSource, EncodedAudio, EncodedVideo, Error, VideoSource,
    spec::{AudioSourceSpec, OpenOptions, TestPattern, TestTone, VideoSourceSpec},
};
#[cfg(feature = "file")]
use moq_ext_sources::{FileEnd, MediaFile};
use tracing::debug;

#[cfg(feature = "file")]
use super::Medium;
use super::{AudioEncoding, LocalBroadcast, VideoEncoding};

/// What [`LocalBroadcast::set_media`] changes: sources by name, how they open, and how they encode.
///
/// Whatever the spec leaves out stays as the broadcast has it. A spec of a
/// camera alone switches the video and keeps the microphone, and a spec of a
/// microphone alone keeps the video. `clear_video` and `clear_audio` stop a
/// medium.
///
/// # Examples
///
/// ```
/// use moq_ext_publisher::{MediaSpec, VideoEncoding, VideoRendition};
/// use moq_ext_sources::spec::{AudioSourceSpec, TestTone, VideoSourceSpec};
///
/// # fn main() -> Result<(), moq_ext_sources::spec::ParseSpecError> {
/// // The bouncing square with beeps, in two renditions.
/// let spec = MediaSpec::from("test:bounce".parse::<VideoSourceSpec>()?)
///     .with_audio(AudioSourceSpec::Test(TestTone::Beeps))
///     .with_video_encoding(VideoEncoding::ladder([
///         VideoRendition::p360(),
///         VideoRendition::p720(),
///     ]));
/// // Another microphone, and everything else as it is.
/// let microphone = MediaSpec::from("mic:hw:1".parse::<AudioSourceSpec>()?);
/// assert!(microphone.video.is_none());
/// # drop(spec);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct MediaSpec {
    /// The video source. `None` keeps the current video.
    pub video: Option<VideoSourceSpec>,
    /// The audio source. `None` keeps the current audio.
    pub audio: Option<AudioSourceSpec>,
    /// The video renditions. `None` keeps the last ones, one rendition at the source's size at first.
    ///
    /// A file passes through unless the spec has a video or an audio
    /// encoding, and decodes into these renditions with one. Without a video
    /// source, it encodes the current raw video again. A video that passes
    /// through stays as it is, and the broadcast keeps the encoding for the
    /// next raw video.
    pub video_encoding: Option<VideoEncoding>,
    /// The audio encoding. `None` keeps the last one, picked by the source at first.
    ///
    /// The pick is [`AudioEncoding::voice`] for a microphone and
    /// [`AudioEncoding::music`] for any other source. The AAC of a file whose
    /// video the spec names too, as [`MediaSpec::file`] does, passes through
    /// unless the spec has a video or an audio encoding. An audio file alone
    /// always decodes, since it may be a WAV or an MP3. A PCM encoding takes
    /// the rate and layout of a source that reports them. Without an audio
    /// source, it encodes the current raw audio again, and audio that passes
    /// through stays as it is.
    pub audio_encoding: Option<AudioEncoding>,
    /// How the sources open: size and rate hints, portal grants, a held file, echo cancellation.
    ///
    /// `None` keeps the last options, the defaults at first, so a microphone
    /// that replaces the last one cancels the echo as the last one did. Given
    /// options replace the kept ones as a whole: build them from the same
    /// base to change one hint and keep the canceller.
    pub options: Option<OpenOptions>,
}

impl MediaSpec {
    /// Returns the timing test pattern with the beeps that mark it, which needs no device.
    ///
    /// The same as `test` for the video and the audio specifier.
    #[must_use]
    pub fn test() -> Self {
        Self::from(VideoSourceSpec::Test(TestPattern::Timing))
            .with_audio(AudioSourceSpec::Test(TestTone::Beeps))
    }

    /// Returns the default camera with the default microphone.
    ///
    /// The same as `cam` for the video and `mic` for the audio specifier.
    #[cfg(feature = "capture")]
    #[must_use]
    pub fn camera() -> Self {
        Self::from(VideoSourceSpec::Camera(None)).with_audio(AudioSourceSpec::Microphone(None))
    }

    /// Returns the main display, with the audio left out.
    ///
    /// The same as `screen` for the video specifier. The broadcast keeps its
    /// audio: a new one has none, and one that published a microphone keeps
    /// it. Call `clear_audio` to share the screen without sound. It opens
    /// what [`screen_source`](moq_ext_sources::screen_source) names: in a
    /// Wayland session with the `pipewire` feature, the desktop portal's
    /// dialog, where the user picks a screen.
    #[cfg(feature = "capture")]
    #[must_use]
    pub fn screen() -> Self {
        Self::from(VideoSourceSpec::Display(None))
    }

    /// Returns the video and the audio of the file at `path`, which play against one clock.
    ///
    /// The H.264 video and the AAC audio go out as they are stored, at no
    /// CPU cost but in one rendition at the file's size, bitrate and keyframe
    /// interval. Either [`with_video_encoding`](Self::with_video_encoding) or
    /// [`with_audio_encoding`](Self::with_audio_encoding) decodes both tracks
    /// and encodes them again, the other one with the kept or the default
    /// encoding. A track the file lacks, or one that cannot go out, is left
    /// out, and its slot shows the reason in `status`.
    #[cfg(feature = "file")]
    #[must_use]
    pub fn file(path: impl Into<PathBuf>, end: FileEnd) -> Self {
        let path = path.into();
        let looping = end == FileEnd::Restart;
        Self::from(VideoSourceSpec::File {
            path: path.clone(),
            looping,
        })
        .with_audio(AudioSourceSpec::File { path, looping })
    }

    /// Returns this spec with `video` as the video source.
    #[must_use]
    pub fn with_video(mut self, video: VideoSourceSpec) -> Self {
        self.video = Some(video);
        self
    }

    /// Returns this spec with `audio` as the audio source.
    #[must_use]
    pub fn with_audio(mut self, audio: AudioSourceSpec) -> Self {
        self.audio = Some(audio);
        self
    }

    /// Returns this spec with `encoding` as the video renditions.
    #[must_use]
    pub fn with_video_encoding(mut self, encoding: VideoEncoding) -> Self {
        self.video_encoding = Some(encoding);
        self
    }

    /// Returns this spec with `encoding` as the audio encoding.
    #[must_use]
    pub fn with_audio_encoding(mut self, encoding: impl Into<AudioEncoding>) -> Self {
        self.audio_encoding = Some(encoding.into());
        self
    }

    /// Returns this spec with the sources opening with `options`, which the broadcast keeps.
    #[must_use]
    pub fn with_options(mut self, options: OpenOptions) -> Self {
        self.options = Some(options);
        self
    }
}

impl From<VideoSourceSpec> for MediaSpec {
    /// Returns a spec of `video` alone.
    fn from(video: VideoSourceSpec) -> Self {
        Self::default().with_video(video)
    }
}

impl From<AudioSourceSpec> for MediaSpec {
    /// Returns a spec of `audio` alone.
    fn from(audio: AudioSourceSpec) -> Self {
        Self::default().with_audio(audio)
    }
}

/// The video a spec names, opened.
#[derive(Debug)]
enum Video {
    /// Raw pictures, for the encoder.
    Raw(VideoSource),
    /// H.264 as it was encoded: a file's, or the Raspberry Pi camera's.
    #[cfg_attr(
        not(any(feature = "file", all(target_os = "linux", feature = "rpicam"))),
        expect(dead_code, reason = "only a file and rpicam publish encoded video")
    )]
    Encoded(EncodedVideo),
    /// A track left out of a file, for the reason the error gives.
    #[cfg(feature = "file")]
    LeftOut(Error),
}

/// The audio a spec names, opened.
#[derive(Debug)]
enum Audio {
    /// Raw samples, for the encoder.
    Raw(AudioSource),
    /// A file's AAC, as it is stored.
    #[cfg_attr(
        not(feature = "file"),
        expect(dead_code, reason = "only a file publishes encoded audio")
    )]
    Encoded(EncodedAudio),
    /// A track left out of a file, for the reason the error gives.
    #[cfg(feature = "file")]
    LeftOut(Error),
}

impl LocalBroadcast {
    /// Opens the sources `spec` names and publishes them. What it leaves out stays.
    ///
    /// The video opens with [`MediaSpec::options`], or the last options the
    /// broadcast was given, and encodes into
    /// [`MediaSpec::video_encoding`], or the last video encoding the broadcast
    /// was given, so a camera switch keeps a custom ladder. The audio does the
    /// same with [`MediaSpec::audio_encoding`]. An encoding without a source
    /// encodes the current raw source again. A microphone opens as
    /// [`AudioSourceSpec::open`] does, cancelling the echo of the speaker that
    /// `OpenOptions::with_echo_cancellation` names, if any.
    ///
    /// A `file:` video goes out as it is stored, its H.264 in one rendition,
    /// unless the spec has a video or an audio encoding, which decodes the
    /// whole file. When the video and the audio name the same file, as
    /// `MediaSpec::file` does, the file opens once and both play against
    /// its clock. A track the file lacks, or one that
    /// cannot go out, such as audio in another codec than AAC, is left out:
    /// its slot stops and shows the reason in [`status`](Self::status). The
    /// Raspberry Pi camera's `rpicam` publishes the H.264 the Pi encodes, at
    /// the size and rate of the options. A passthrough source leaves
    /// [`video_source`](Self::video_source) empty.
    ///
    /// Every source opens before any is set, so a source that fails to open
    /// leaves the broadcast as it was. The last call wins: the call claims
    /// the slots its spec names a source for when it is made, before the
    /// future runs. A
    /// slot that a later `set_media`, a setter or a `clear_*` changes before
    /// the future finishes keeps that change, and the source this call opened
    /// for it is dropped. The options follow the same rule. An encoding
    /// without a source claims nothing and applies when the future runs, so
    /// a call still opening a source for that slot keeps it and uses the new
    /// encoding.
    ///
    /// Cancellation safe: dropping the future drops the sources it opened.
    /// A dropped call, and one that fails, still counts as the last call of
    /// the slots it claimed, so an earlier call still opening for them sets
    /// nothing.
    ///
    /// # Errors
    ///
    /// Fails if a source does not open, as [`VideoSourceSpec::open`] and
    /// [`AudioSourceSpec::open`] do, with [`Error::InvalidConfig`] for a file
    /// of which neither track goes out, for a video encoding with `rpicam`,
    /// which encodes on the Pi, and for an encoding that
    /// [`set_video`](Self::set_video) or [`set_audio`](Self::set_audio)
    /// refuses. Returns [`Error::Closed`] after [`close`](Self::close).
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// use moq_ext_publisher::{LocalBroadcast, MediaSpec, VideoEncoding, VideoRendition};
    /// use moq_ext_sources::spec::{OpenOptions, VideoSourceSpec};
    ///
    /// let broadcast = LocalBroadcast::new();
    /// let spec = MediaSpec::test()
    ///     .with_video_encoding(VideoEncoding::single(VideoRendition::p360()))
    ///     .with_options(OpenOptions::default().with_size(moq_video::Size::new(640, 360)));
    /// broadcast.set_media(spec).await?;
    /// // Another pattern, in the same rendition and with the same beeps.
    /// broadcast
    ///     .set_media("test:bounce".parse::<VideoSourceSpec>()?)
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn set_media(
        &self,
        spec: impl Into<MediaSpec>,
    ) -> impl Future<Output = Result<(), Error>> + Send + '_ {
        let spec = spec.into();
        // Claimed now, not when the future first runs, so calls apply in the
        // order they were made.
        let claims = self.check_open().map(|()| self.claim(&spec));
        async move { self.set_claimed(spec, claims?).await }
    }

    /// Notes a call that is about to change the slots whose source `spec` names.
    ///
    /// An encoding alone claims nothing: it opens nothing, so a call still
    /// opening a source for the slot keeps it and reads the new encoding.
    pub(super) fn claim(&self, spec: &MediaSpec) -> Claims {
        Claims {
            video: spec
                .video
                .is_some()
                .then(|| self.shared.video.lock().expect("poisoned").new_claim()),
            audio: spec
                .audio
                .is_some()
                .then(|| self.shared.audio.lock().expect("poisoned").new_claim()),
            options: spec.options.is_some().then(|| {
                let mut kept = self.shared.options.lock().expect("poisoned");
                kept.claim += 1;
                kept.claim
            }),
        }
    }

    /// Opens what `spec` names and sets each slot that no call changed since `claims`.
    pub(super) async fn set_claimed(&self, spec: MediaSpec, claims: Claims) -> Result<(), Error> {
        let options = match &spec.options {
            Some(options) => options.clone(),
            None => self
                .shared
                .options
                .lock()
                .expect("poisoned")
                .options
                .clone(),
        };
        let (video, audio) = open(&spec, &options).await?;

        let mut video_cell = self.shared.video.lock().expect("poisoned");
        let mut audio_cell = self.shared.audio.lock().expect("poisoned");
        self.check_open()?;
        // An encoding alone applies without a claim.
        let video_wins = match claims.video {
            Some(claim) => claim == video_cell.claim,
            None => spec.video_encoding.is_some(),
        };
        let audio_wins = match claims.audio {
            Some(claim) => claim == audio_cell.claim,
            None => spec.audio_encoding.is_some(),
        };
        if claims.video.is_some() && !video_wins {
            debug!(parent: &self.shared.span, "a later call changed the video first");
        }
        if claims.audio.is_some() && !audio_wins {
            debug!(parent: &self.shared.span, "a later call changed the audio first");
        }

        // Everything is checked before anything is set, so an error changes nothing.
        let video_encoding = spec.video_encoding.or_else(|| video_cell.encoding.clone());
        let video = match video {
            Some(video) => Some(video),
            // An encoding alone encodes the current raw source again.
            None => video_cell.source().map(Video::Raw),
        }
        .filter(|_| video_wins);
        if let Some(Video::Raw(source)) = &video {
            video_encoding
                .clone()
                .unwrap_or_default()
                .validate(source.format().rate)?;
        }
        let audio_encoding = spec.audio_encoding.or_else(|| audio_cell.encoding.clone());
        let audio = match audio {
            Some(audio) => Some(audio),
            None => audio_cell.source().map(Audio::Raw),
        }
        .filter(|_| audio_wins);
        let raw_audio_encoding = match &audio {
            Some(Audio::Raw(source)) => {
                let encoding = audio_encoding
                    .clone()
                    .unwrap_or_else(|| AudioEncoding::default_for(source))
                    .for_source(source);
                encoding.validate()?;
                Some(encoding)
            }
            _ => None,
        };

        if video_wins {
            video_cell.encoding = video_encoding.clone();
        }
        if audio_wins {
            audio_cell.encoding = audio_encoding;
        }
        {
            let mut kept = self.shared.options.lock().expect("poisoned");
            if claims.options == Some(kept.claim) {
                kept.options = options;
            }
        }
        match video {
            None => {}
            Some(Video::Raw(source)) => {
                let encoding = video_encoding.unwrap_or_default();
                self.start_video(&mut video_cell, source, encoding);
            }
            Some(Video::Encoded(source)) => self.start_encoded_video(&mut video_cell, source),
            #[cfg(feature = "file")]
            Some(Video::LeftOut(reason)) => self.leave_out(Medium::Video, &mut video_cell, reason),
        }
        match (audio, raw_audio_encoding) {
            (Some(Audio::Raw(source)), Some(encoding)) => {
                self.start_audio(&mut audio_cell, source, encoding);
            }
            (Some(Audio::Encoded(source)), _) => self.start_encoded_audio(&mut audio_cell, source),
            #[cfg(feature = "file")]
            (Some(Audio::LeftOut(reason)), _) => {
                self.leave_out(Medium::Audio, &mut audio_cell, reason);
            }
            _ => {}
        }
        Ok(())
    }
}

/// The claim numbers of a [`LocalBroadcast::set_media`] call, one per slot its spec names.
#[derive(Debug, Clone, Copy)]
pub(super) struct Claims {
    video: Option<u64>,
    audio: Option<u64>,
    /// The claim on the kept options, for a spec that gives options.
    options: Option<u64>,
}

/// The open options a broadcast keeps, with the count of the calls that gave options.
///
/// The options of the last call that gave any win, as a slot's source does.
#[derive(Debug, Default)]
pub(super) struct KeptOptions {
    claim: u64,
    options: OpenOptions,
}

/// Opens the video and the audio `spec` names with `options`, each `None` if the spec leaves it out.
async fn open(
    spec: &MediaSpec,
    options: &OpenOptions,
) -> Result<(Option<Video>, Option<Audio>), Error> {
    #[cfg(feature = "file")]
    if let (
        Some(VideoSourceSpec::File { path, looping }),
        Some(AudioSourceSpec::File {
            path: audio_path, ..
        }),
    ) = (&spec.video, &spec.audio)
        && path == audio_path
    {
        let (video, audio) = open_file(spec, options, path, FileEnd::looping(*looping)).await?;
        return Ok((Some(video), Some(audio)));
    }
    let video = match &spec.video {
        Some(video) => Some(open_video(video, spec, options).await?),
        None => None,
    };
    let audio = match &spec.audio {
        Some(audio) => Some(Audio::Raw(audio.open(options).await?)),
        None => None,
    };
    Ok((video, audio))
}

/// Opens the video `video` names, a file passed through unless `spec` has an encoding.
#[cfg_attr(
    not(any(feature = "file", all(target_os = "linux", feature = "rpicam"))),
    expect(unused_variables, reason = "only a file and rpicam read the spec")
)]
async fn open_video(
    video: &VideoSourceSpec,
    spec: &MediaSpec,
    options: &OpenOptions,
) -> Result<Video, Error> {
    match video {
        #[cfg(feature = "file")]
        VideoSourceSpec::File { path, looping } => {
            let file = options.open_file(path, FileEnd::looping(*looping)).await?;
            file_video(&file, decodes_file(spec)).await
        }
        #[cfg(all(target_os = "linux", feature = "rpicam"))]
        VideoSourceSpec::Rpicam(moq_ext_sources::spec::RpicamMode::Encoded) => {
            if spec.video_encoding.is_some() {
                return Err(Error::invalid(
                    "rpicam publishes the H.264 the Pi encodes, so a video encoding does not \
                     apply; rpicam:raw encodes the pictures here",
                ));
            }
            moq_ext_sources::rpicam_h264(options.rpicam_config()).map(Video::Encoded)
        }
        video => video.open(options).await.map(Video::Raw),
    }
}

/// Opens the video and the audio of the file at `path`, which share its clock.
///
/// A track the file lacks or cannot publish is left out. Fails only if
/// neither track goes out.
#[cfg(feature = "file")]
async fn open_file(
    spec: &MediaSpec,
    options: &OpenOptions,
    path: &Path,
    end: FileEnd,
) -> Result<(Video, Audio), Error> {
    let file = options.open_file(path, end).await?;
    let decode = decodes_file(spec);
    let video = file_video(&file, decode).await;
    let audio = file_audio(&file, decode);
    match (video, audio) {
        (Err(video), Err(audio)) => Err(Error::invalid(format!(
            "nothing of {} can go out: {video}; {audio}",
            path.display()
        ))),
        (video, audio) => Ok((
            video.unwrap_or_else(Video::LeftOut),
            audio.unwrap_or_else(Audio::LeftOut),
        )),
    }
}

/// Returns whether a file `spec` names decodes, which it does when the spec has any encoding.
///
/// One answer for both tracks, so a spec that decodes the video for a
/// ladder decodes the audio too.
#[cfg(feature = "file")]
fn decodes_file(spec: &MediaSpec) -> bool {
    spec.video_encoding.is_some() || spec.audio_encoding.is_some()
}

/// Opens the video of `file`, decoded or as it is stored.
#[cfg(feature = "file")]
async fn file_video(file: &MediaFile, decode: bool) -> Result<Video, Error> {
    if file.info().video.is_none() {
        return Err(Error::invalid(format!(
            "{} has no video track",
            file.path().display()
        )));
    }
    if decode {
        file.video(Default::default()).await.map(Video::Raw)
    } else {
        file.encoded_video().map(Video::Encoded)
    }
}

/// Opens the audio of `file`, decoded or as it is stored.
#[cfg(feature = "file")]
fn file_audio(file: &MediaFile, decode: bool) -> Result<Audio, Error> {
    if file.info().audio.is_none() {
        return Err(Error::invalid(format!(
            "{} has no audio track",
            file.path().display()
        )));
    }
    if decode {
        file.audio().map(Audio::Raw)
    } else {
        file.encoded_audio().map(Audio::Encoded)
    }
}
