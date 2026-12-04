//! Opens the sources that specifiers name, and sets them on a broadcast.
//!
//! Sources open before they reach the broadcast, so a missing device is an
//! error here and not a retry loop in the log.

use std::{path::Path, sync::Mutex, time::Duration};

use iroh_live::media::{
    AudioEncoding, AudioFormat, Error as MediaError, FileEnd, LocalBroadcast, MediaFile, MediaSpec,
    Rate, VideoSource, audio, video,
};
#[cfg(all(target_os = "linux", feature = "rpicam"))]
use iroh_live::media::{EncodedVideo, RpicamConfig, rpicam_h264, video::Size};
use n0_error::{Result, anyerr};
use tracing::{info, warn};

#[cfg(all(target_os = "linux", feature = "rpicam"))]
use crate::{args::VideoCodecArg, backend::Backend, source_spec::RpicamMode};
use crate::{
    args::{AudioCodecArg, CaptureArgs},
    playback::Speaker,
    rendition::{self, CaptureFramerate},
    source_spec::{AudioSourceSpec, OpenOptions, VideoSourceSpec},
};

/// Capture size of the Raspberry Pi camera without `--width` and `--height`.
///
/// A Pi Zero 2 W streams this comfortably.
#[cfg(all(target_os = "linux", feature = "rpicam"))]
const RPICAM_SIZE: Size = Size {
    width: 640,
    height: 360,
};

/// A keyframe interval past which a passthrough file keeps new viewers waiting.
const LONG_GOP: Duration = Duration::from_secs(4);

/// Opens the video and audio `args` asks for, and sets them on `broadcast`.
///
/// The microphone cancels the echo of `speaker`. Without `--audio`, a `file:`
/// video brings its own audio, passed through or decoded as the video is.
/// A file without video publishes its audio alone. Fails for a ladder that
/// does not parse, or a source that does not open.
/// The broadcast keeps the sources, and `video_source` hands the video back
/// for a preview.
pub(crate) async fn configure(
    broadcast: &LocalBroadcast,
    args: &CaptureArgs,
    speaker: Option<&Speaker>,
) -> Result<()> {
    let video = args.video_source();
    let ladder = rendition::ladder(video.as_ref(), args)?;
    let own_audio = args.audio.is_none() && matches!(video, Some(VideoSourceSpec::File { .. }));
    let mut spec = MediaSpec::default().with_options(open_options(args, ladder.framerate));
    if let Some(video) = video {
        spec = with_video(spec, video, args, &ladder).await?;
    }
    if let Some(audio) = args.audio_source() {
        if matches!(audio, AudioSourceSpec::Microphone(_)) {
            let options = spec.options.take().unwrap_or_default();
            spec = spec.with_options(cancel_echo(options, speaker)?);
        }
        spec = spec.with_audio(audio);
        if let Some(encoding) = audio_encoding_for(args) {
            spec = spec.with_audio_encoding(encoding);
        } else if own_audio && args.reencodes()? {
            // The file's own audio goes out as it is stored unless it is decoded.
            spec = spec.with_audio_encoding(AudioEncoding::music());
        }
    }
    set(broadcast, spec, args, ladder)?.await
}

/// Opens the video `args` asks for and sets it, leaving the audio alone.
///
/// Returns the raw source, if any, for a preview. Does nothing for
/// `--video none`. A switch that a later one overtakes leaves the later
/// one's video in place.
pub(crate) async fn configure_video(
    broadcast: &LocalBroadcast,
    args: &CaptureArgs,
) -> Result<Option<VideoSource>> {
    let Some((spec, ladder)) = video_spec(args).await? else {
        return Ok(None);
    };
    set(broadcast, spec, args, ladder)?.await?;
    Ok(broadcast.video_source())
}

/// Returns the spec of the video `args` asks for, with its ladder, or `None` for `--video none`.
///
/// Opens a `file:` video's file, and nothing else.
pub(crate) async fn video_spec(
    args: &CaptureArgs,
) -> Result<Option<(MediaSpec, rendition::Ladder)>> {
    let Some(video) = args.video_source() else {
        return Ok(None);
    };
    let ladder = rendition::ladder(Some(&video), args)?;
    let spec = MediaSpec::default().with_options(open_options(args, ladder.framerate));
    let spec = with_video(spec, video, args, &ladder).await?;
    Ok(Some((spec, ladder)))
}

/// Returns `spec` with `video`, encoded into `ladder` unless it is a file `args` passes through.
///
/// A file opens here, so its video and audio share the copy [`media_file`]
/// keeps.
async fn with_video(
    mut spec: MediaSpec,
    video: VideoSourceSpec,
    args: &CaptureArgs,
    ladder: &rendition::Ladder,
) -> Result<MediaSpec> {
    let reencode = match &video {
        VideoSourceSpec::File { path, looping } => {
            let file = media_file(path, FileEnd::looping(*looping)).await?;
            let reencode = args.reencodes()?;
            check_file(&file, args, reencode)?;
            let options = spec.options.take().unwrap_or_default();
            spec = spec.with_options(options.with_file(file));
            reencode
        }
        // `rpicam-vid` encodes on the Pi, with `--bitrate`.
        #[cfg(all(target_os = "linux", feature = "rpicam"))]
        VideoSourceSpec::Rpicam(RpicamMode::Encoded) => return Ok(spec.with_video(video)),
        _ => true,
    };
    spec = spec.with_video(video);
    if reencode {
        spec = spec.with_video_encoding(ladder.encoding.clone());
    }
    Ok(spec)
}

/// Starts to publish `spec` on `broadcast`, and returns the future that opens its sources.
///
/// The broadcast takes the call's place in line now, so a later change of
/// a slot wins over this one. The future reports the ladder of a raw video.
pub(crate) fn set<'a>(
    broadcast: &'a LocalBroadcast,
    spec: MediaSpec,
    args: &CaptureArgs,
    ladder: rendition::Ladder,
) -> Result<impl Future<Output = Result> + Send + 'a> {
    #[cfg(all(target_os = "linux", feature = "rpicam"))]
    let spec = set_rpicam(broadcast, spec, args, ladder.framerate)?;
    #[cfg(not(all(target_os = "linux", feature = "rpicam")))]
    let _ = args;
    let file = match &spec.video {
        Some(VideoSourceSpec::File { path, .. }) => Some(path.clone()),
        _ => None,
    };
    let raw = spec.video_encoding.is_some();
    let setting = broadcast.set_media(spec);
    Ok(async move {
        setting.await.map_err(|err| match &file {
            Some(path) => file_error(path, err),
            None => err.into(),
        })?;
        if raw && broadcast.video_source().is_some() {
            ladder.report();
        }
        Ok(())
    })
}

/// Checks that `file` suits the flags, and says what they do to it.
///
/// Fails for a file without video and an `--audio` of its own, which would
/// publish nothing of the file. Warns of a passthrough file whose keyframes
/// lie far apart.
fn check_file(file: &MediaFile, args: &CaptureArgs, reencode: bool) -> Result<()> {
    let path = file.path();
    if reencode && !args.reencode {
        info!(
            flags = %args.encoding_flags().join(", "),
            "an encoding flag decodes and encodes the file, as --reencode does"
        );
    }
    let Some(info) = &file.info().video else {
        if args.audio.is_none() {
            return Ok(());
        }
        return Err(anyerr!(
            "{} has no video track. Publish it with --video none --audio file:{}",
            path.display(),
            path.display()
        ));
    };
    if !reencode && info.gop > LONG_GOP {
        warn!(
            gop = ?info.gop,
            "the file has keyframes this far apart, so a new viewer waits up to that long \
             for a picture. --reencode sets its own keyframe interval"
        );
    }
    Ok(())
}

/// The files `file:` sources opened, which every later source of the same file shares.
///
/// A video that opens again, after the scan screen of `irl call`, plays
/// against the clock of the audio that [`configure`] started from the same
/// file, and stays in sync with it. The list lives as long as the process and
/// never shrinks, which suits a command line tool.
static OPENED: Mutex<Vec<MediaFile>> = Mutex::new(Vec::new());

/// Returns the file at `path` that a source opened before, if any.
fn opened_file(path: &Path) -> Option<MediaFile> {
    let opened = OPENED.lock().expect("poisoned");
    opened.iter().find(|file| file.path() == path).cloned()
}

/// Opens the file at `path`, or returns the copy opened before.
async fn media_file(path: &Path, end: FileEnd) -> Result<MediaFile> {
    let file = match opened_file(path) {
        Some(file) => file,
        None => {
            let file = MediaFile::open(path).await?;
            OPENED.lock().expect("poisoned").push(file.clone());
            file
        }
    };
    Ok(file.with_end(end))
}

/// Refuses the encoding flags that `rpicam-vid`, whose H.264 goes out as it is, leaves unused.
#[cfg(all(target_os = "linux", feature = "rpicam"))]
fn check_rpicam_flags(args: &CaptureArgs) -> Result<()> {
    let refused: Vec<&str> = [
        (args.codec != VideoCodecArg::H264, "--codec"),
        (args.encoder != Backend::Auto, "--encoder"),
        (args.renditions.len() > 1, "a second rendition"),
    ]
    .into_iter()
    .filter_map(|(given, flag)| given.then_some(flag))
    .collect();
    if refused.is_empty() {
        return Ok(());
    }
    Err(anyerr!(
        "--video rpicam arrives encoded and goes out as it is, so no encoder here acts on {}. \
         --video rpicam:raw takes the pictures and encodes them here",
        refused.join(", ")
    ))
}

/// Adds a conversion that makes the file publishable to an error about its codec.
///
/// Passthrough and `--reencode` both take H.264 video and AAC audio only.
fn codec_hint(path: &Path, err: impl std::fmt::Display) -> n0_error::AnyError {
    anyerr!(
        "{err}. Convert it with `ffmpeg -i {} -c:v libx264 -c:a aac out.mp4`",
        path.display()
    )
}

/// Adds the conversion of [`codec_hint`] to an error about the codec of the file at `path`.
///
/// Other errors, such as a device's, pass as they are.
fn file_error(path: &Path, err: MediaError) -> n0_error::AnyError {
    match err {
        MediaError::InvalidConfig { .. }
        | MediaError::NoDecoder { .. }
        | MediaError::Decoder { .. } => codec_hint(path, err),
        err => err.into(),
    }
}

/// Returns the open options the capture flags ask for.
fn open_options(args: &CaptureArgs, framerate: CaptureFramerate) -> OpenOptions {
    let mut options = OpenOptions::default();
    options.width = args.width;
    options.height = args.height;
    options.framerate = framerate.request().map(|fps| {
        video::FrameRate::new(fps, 1)
            .expect("the ladder settles only on rates from 1 to MAX_FRAMERATE")
    });
    options.cursor = !args.no_cursor;
    // The portal keeps its grant for the next run, as the CLI reference says.
    options.with_portal_grants("iroh-live")
}

/// Publishes the Raspberry Pi camera's own H.264 if `spec` names it, and returns the rest of `spec`.
///
/// `set_media` opens `rpicam` too, but `--bitrate` goes to `rpicam-vid`.
#[cfg(all(target_os = "linux", feature = "rpicam"))]
fn set_rpicam(
    broadcast: &LocalBroadcast,
    mut spec: MediaSpec,
    args: &CaptureArgs,
    framerate: CaptureFramerate,
) -> Result<MediaSpec> {
    if let Some(VideoSourceSpec::Rpicam(RpicamMode::Encoded)) = spec.video {
        spec.video = None;
        broadcast.set_encoded_video(rpicam_h264_source(args, framerate)?)?;
    }
    Ok(spec)
}

/// Starts `rpicam-vid`, which encodes H.264 itself.
///
/// `--bitrate` goes to `rpicam-vid`, and our encoding flags are refused.
/// `rpicam:raw` opens through its spec instead, and its pictures go through
/// our encoders like any camera's.
#[cfg(all(target_os = "linux", feature = "rpicam"))]
fn rpicam_h264_source(args: &CaptureArgs, framerate: CaptureFramerate) -> Result<EncodedVideo> {
    check_rpicam_flags(args)?;
    let size = Size::new(
        args.width.unwrap_or(RPICAM_SIZE.width),
        args.height.unwrap_or(RPICAM_SIZE.height),
    );
    // `--keyframe-interval` does not apply: the config keeps a keyframe a second.
    let mut config = RpicamConfig::new(size, framerate.generated());
    if let Some(bitrate) = args.bitrate {
        config.bitrate = Rate::from_bps(bitrate);
    }
    Ok(rpicam_h264(config)?)
}

/// Returns `options` with the microphone cancelling the echo of `speaker`.
///
/// Without the `aec` feature, it warns and captures the microphone as is.
///
/// # Errors
///
/// Fails if `speaker` already cancels the echo of another microphone.
#[cfg_attr(
    not(feature = "aec"),
    expect(clippy::unnecessary_wraps, reason = "the aec build fails here")
)]
fn cancel_echo(options: OpenOptions, speaker: Option<&Speaker>) -> Result<OpenOptions> {
    #[cfg(feature = "aec")]
    return options
        .with_echo_cancellation(speaker)
        .map_err(|err| anyerr!("cannot cancel the echo of the audio output: {err}"));
    #[cfg(not(feature = "aec"))]
    {
        if speaker.is_some() {
            warn!(
                "this build has no echo cancellation, so the other side may hear itself; \
                 build with the `aec` feature to cancel it"
            );
        }
        Ok(options)
    }
}

/// Returns the encoding `--audio-codec` and `--audio-bitrate` ask for, or `None` without them.
///
/// Without them, `set_media` picks the voice preset for a microphone and
/// the music preset for any other source. PCM is 48 kHz stereo here and
/// ignores `--audio-bitrate`. `set_media` gives PCM the format of the source
/// it opens, where the source reports one.
fn audio_encoding_for(args: &CaptureArgs) -> Option<AudioEncoding> {
    let mut encoding = match (args.audio_codec, is_microphone(args)) {
        (AudioCodecArg::Pcm, _) => {
            return Some(AudioEncoding::pcm(AudioFormat {
                sample_rate: 48_000,
                layout: audio::Layout::Stereo,
            }));
        }
        _ if args.audio_bitrate.is_none() => return None,
        (AudioCodecArg::Opus, true) => AudioEncoding::voice(),
        (AudioCodecArg::Opus, false) => AudioEncoding::music(),
    };
    if let Some(bps) = args.audio_bitrate {
        encoding.config.bitrate = Some(Rate::from_bps(bps.into()));
    }
    Some(encoding)
}

/// Returns whether `--audio` names a microphone.
fn is_microphone(args: &CaptureArgs) -> bool {
    matches!(args.audio_source(), Some(AudioSourceSpec::Microphone(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::VideoCodecArg;

    /// A flag only an encoder acts on decodes a file, and `--no-reencode` refuses it.
    #[test]
    fn encoding_flags_decode_a_file() {
        assert!(!CaptureArgs::default().reencodes().expect("no flags"));
        for args in [
            CaptureArgs {
                codec: VideoCodecArg::H265,
                ..Default::default()
            },
            CaptureArgs {
                width: Some(640),
                ..Default::default()
            },
            CaptureArgs {
                audio_bitrate: Some(64_000),
                ..Default::default()
            },
        ] {
            assert!(args.reencodes().expect("no --no-reencode"), "{args:?}");
            let refused = CaptureArgs {
                no_reencode: true,
                ..args
            };
            let err = refused.reencodes().unwrap_err();
            assert!(err.to_string().contains("--no-reencode"), "{err}");
        }
        // An `--audio` of its own takes the audio flags, which leave the file alone.
        let mic = CaptureArgs {
            audio: Some(AudioSourceSpec::Microphone(None).into()),
            audio_bitrate: Some(64_000),
            no_reencode: true,
            ..Default::default()
        };
        assert!(!mic.reencodes().expect("the flag is the microphone's"));
    }

    /// A file opens once, so a video that opens again shares the clock of the audio already playing.
    #[tokio::test]
    async fn a_file_opens_once() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../moq-ext-sources/src/source/test_data/clip.mp4");
        assert!(opened_file(&path).is_none());
        for _ in 0..2 {
            media_file(&path, FileEnd::Restart)
                .await
                .expect("the clip opens");
        }
        let opened = OPENED.lock().expect("poisoned");
        let count = opened.iter().filter(|file| file.path() == path).count();
        assert_eq!(count, 1, "the file opened twice");
        drop(opened);
        assert!(opened_file(Path::new("other.mp4")).is_none());
    }
}
