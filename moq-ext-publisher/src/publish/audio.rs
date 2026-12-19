//! The audio publish task: a microphone, or PCM from any other source.
//!
//! While the broadcast is muted, a raw source's track declares the end of its
//! audio and publishes nothing, and a pre-encoded source's frames are dropped.

use std::time::Instant;

use moq_ext_sources::{
    AudioFormat, AudioKind, AudioSource, ByPtr, EncodedAudio, Error, PcmFrame, SlotState,
    stats::SharedCell,
};
use n0_future::StreamExt;
use tokio::sync::broadcast;
#[cfg(feature = "capture")]
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::{
    Job, SourceClock, encoding::AudioEncoding, pump_frames, report_encoded_end,
    status::RenditionState,
};
use crate::{AudioFrameTiming, stats::AudioEncodeStats};

/// Publishes `source` encoded as `encoding` until it ends or the slot stops.
pub(super) async fn run(
    mut job: Job,
    source: AudioSource,
    encoding: AudioEncoding,
    stop: CancellationToken,
) {
    let Some(_tracks) = job.take_over(&stop).await else {
        return;
    };
    let stats = job.stats.audio();
    let codec = encoding.config.codec.to_string();
    stats.update(|stats| stats.codec = Some(codec.clone()));
    let result = match source.kind() {
        #[cfg(feature = "capture")]
        // Opened after `take_over`, because an echo canceller attaches to one
        // microphone at a time, and the publication this one replaces holds
        // it until it stops.
        AudioKind::Microphone(capture) => {
            microphone(&job, &stats, capture.clone(), &encoding, &stop).await
        }
        AudioKind::Pcm { format, fanout } => match fanout.upgrade() {
            Some(fanout) => {
                let frames = fanout.subscribe();
                drop(fanout);
                let _wanted = source.want();
                pcm(&job, &stats, *format, frames, &encoding, &stop).await
            }
            // The producer is already gone.
            None => Ok(()),
        },
        // Another crate in the build turned on microphones in `moq-ext-sources`
        // while this crate's `capture` is off.
        #[cfg(not(feature = "capture"))]
        #[allow(
            unreachable_patterns,
            reason = "a variant exists only with the feature"
        )]
        _ => Err(Error::invalid(
            "publishing a microphone needs the `capture` feature of moq-ext-publisher",
        )),
    };
    if stop.is_cancelled() {
        return;
    }
    match result {
        Ok(()) => {
            debug!("audio source ended");
            job.reporter.slot(SlotState::Ended);
        }
        Err(err) => {
            warn!(error = format_args!("{err:#}"), "audio publish failed");
            job.reporter.slot(SlotState::Failed(ByPtr::new(err)));
        }
    }
}

/// Publishes pre-encoded audio until it ends or the slot stops.
///
/// Each frame goes out in a group of its own, as an encoder's would.
pub(super) async fn run_encoded(mut job: Job, source: EncodedAudio, stop: CancellationToken) {
    let Some(_tracks) = job.take_over(&stop).await else {
        return;
    };
    let stats = job.stats.audio();
    let result = async {
        let EncodedAudio::Aac { config, frames } = source else {
            return Err(Error::invalid(
                "this kind of pre-encoded audio is not supported",
            ));
        };
        let format = moq_mux::import::AudioFormat::Aac;
        let name = format.to_string();
        stats.update(|stats| stats.codec = Some(name.clone()));
        let request = job
            .producer
            .reserve_track(name.as_str())
            .ok_or_else(|| Error::broadcast(moq_net::Error::Duplicate))?;
        let init = moq_mux::import::AudioInit::new(format, config);
        let import = moq_mux::import::Track::audio(request, job.catalog.reserve(), init)
            .map_err(Error::catalog)?;
        info!(track = %name, "publishing pre-encoded audio");
        // Muted, the frames are dropped: nothing here can encode silence in AAC.
        let muted = job.audio_muted.clone();
        let frames = frames.filter(move |_| !*muted.borrow()).boxed();
        pump_frames(&job, &name, frames, import, &stop, |track, _| {
            stats.update(|stats| stats.frames += 1);
            track.cut(None).map_err(Error::decoder)
        })
        .await
    }
    .await;
    if !stop.is_cancelled() {
        report_encoded_end(&job.reporter, result, "audio");
    }
}

/// Encodes PCM from a fan-out receiver.
async fn pcm(
    job: &Job,
    stats: &SharedCell<AudioEncodeStats>,
    format: AudioFormat,
    mut frames: broadcast::Receiver<PcmFrame>,
    encoding: &AudioEncoding,
    stop: &CancellationToken,
) -> Result<(), Error> {
    let input = moq_audio::encode::Input::new(format.sample_rate, format.layout);
    let mut encoder = start_encoder(job, input, encoding)?;
    info!(track = %encoder.track_name(), rate = format.sample_rate, "publishing audio");

    let mut source_clock = SourceClock::new(job.clock.clone());
    let mut mute = job.audio_muted.clone();
    let mut muted = *mute.borrow_and_update();
    // The first frame of a publication follows nothing it published. The
    // lost frames count towards the next frame, timed or not.
    let mut discontinuity = true;
    let mut dropped = 0;
    loop {
        let frame = tokio::select! {
            biased;
            () = stop.cancelled() => break,
            Ok(()) = mute.changed() => {
                let now = *mute.borrow_and_update();
                if now && !muted {
                    // The end goes out now, so players fill the pause instead of waiting.
                    encoder.discontinuity().map_err(Error::encoder)?;
                }
                // The first frame after an unmute anchors the timeline again.
                discontinuity |= muted && !now;
                muted = now;
                continue;
            }
            frame = frames.recv() => frame,
        };
        let PcmFrame {
            mut frame,
            sent_at,
            gap,
        } = match frame {
            Ok(frame) => frame,
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                debug!(missed, "the audio publish fell behind its source");
                stats.update(|stats| stats.dropped += missed);
                dropped += missed;
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => break,
        };
        if muted {
            continue;
        }
        if gap {
            // The source lost audio. The timeline starts again at this frame,
            // so the lost time stays in the timestamps.
            encoder.reanchor();
            discontinuity = true;
        }
        let source_timestamp = frame.timestamp;
        frame.timestamp = source_clock.map(source_timestamp, None);
        // Taken for every frame, so a timing reports what happened since the
        // frame before it, timed or not.
        let starts_over = std::mem::take(&mut discontinuity) | source_clock.broke();
        let lost = std::mem::take(&mut dropped);
        write(job, stats, &mut encoder, frame, || FrameNote {
            source_timestamp,
            captured_at: Some(sent_at),
            format,
            discontinuity: starts_over,
            dropped: lost,
        })?;
    }
    // Every packet is out. Dropping the finished track releases it.
    encoder.finish().map(drop).map_err(Error::encoder)
}

/// Opens the encoder of `encoding` for samples in `input`, and reports the slot running.
fn start_encoder(
    job: &Job,
    input: moq_audio::encode::Input,
    encoding: &AudioEncoding,
) -> Result<moq_audio::encode::Producer, Error> {
    let track = encoding.track_name();
    let options = encoding.options(track.clone());
    let encoder =
        moq_audio::encode::Producer::new(&job.producer, job.catalog.clone(), input, &options)
            .map_err(Error::encoder)?;
    report_running(job, track, encoding);
    Ok(encoder)
}

/// Reports the slot running, with `track` encoding as `encoding`.
fn report_running(job: &Job, track: String, encoding: &AudioEncoding) {
    job.reporter.slot(SlotState::Running);
    job.reporter.rendition(
        &track,
        RenditionState::Encoding {
            encoder: encoding.config.codec.to_string(),
        },
    );
}

/// The fields of an [`AudioFrameTiming`] known before the frame is encoded.
struct FrameNote {
    source_timestamp: moq_net::Timestamp,
    captured_at: Option<Instant>,
    format: AudioFormat,
    discontinuity: bool,
    dropped: u64,
}

/// Encodes `frame`.
///
/// Sends the frame's timing while an [`AudioTimings`](crate::AudioTimings)
/// exists, and calls `note` only then.
fn write(
    job: &Job,
    stats: &SharedCell<AudioEncodeStats>,
    encoder: &mut moq_audio::encode::Producer,
    frame: moq_audio::Frame,
    note: impl FnOnce() -> FrameNote,
) -> Result<(), Error> {
    let timed = job
        .audio_timings
        .is_observed()
        .then(|| (note(), sent(job, encoder.track_name()), Instant::now()));
    encoder.write(&frame).map_err(Error::encoder)?;
    stats.update(|stats| stats.frames += 1);
    if let Some((note, (packets_before, bytes_before), written_at)) = timed {
        let encoded_at = Instant::now();
        let (packets, bytes) = sent(job, encoder.track_name());
        let channels = note.format.layout.channels() as usize;
        job.audio_timings.send(AudioFrameTiming {
            source_timestamp: note.source_timestamp,
            timestamp: frame.timestamp,
            samples: frame.data.len() / (size_of::<f32>() * channels).max(1),
            format: note.format,
            captured_at: note.captured_at,
            written_at,
            encoded_at,
            packets: packets.saturating_sub(packets_before),
            encoded_bytes: bytes.saturating_sub(bytes_before),
            discontinuity: note.discontinuity,
            dropped: note.dropped,
        });
    }
    Ok(())
}

/// Returns the packets and payload bytes the catalog counted on `track` so far.
// TODO(upstream): `stats()` builds a map of every rendition for the one entry
// read here. A per-track accessor, or counts from `encode::Producer::write`,
// would avoid that.
fn sent(job: &Job, track: &str) -> (u64, u64) {
    let stats = job.catalog.stats();
    let sent = stats.get(track);
    // The catalog keys its stats by rendition ID, which is the track name for audio.
    debug_assert!(sent.is_some(), "no catalog stats for audio track {track}");
    sent.map_or((0, 0), |sent| (sent.frames, sent.bytes))
}

/// Captures a microphone and publishes it with moq-audio's capture publication.
///
/// The capture producer owns the device. Its future is not `Send` on macOS,
/// so it runs on a thread of its own, and this task drives one consumer of it.
#[cfg(feature = "capture")]
async fn microphone(
    job: &Job,
    stats: &SharedCell<AudioEncodeStats>,
    capture: moq_audio::capture::Config,
    encoding: &AudioEncoding,
    stop: &CancellationToken,
) -> Result<(), Error> {
    let (consumer_tx, consumer) = oneshot::channel();
    let driver_stop = stop.child_token();
    let driver = moq_ext_sources::local_task::spawn(
        "audio-capture",
        driver_stop.clone(),
        move |stop| async move {
            let capture = match moq_audio::capture::Producer::open(capture).await {
                Ok(capture) => capture,
                Err(err) => {
                    let _ = consumer_tx.send(Err(Error::device(err)));
                    return;
                }
            };
            if consumer_tx.send(Ok(capture.consume())).is_err() {
                return;
            }
            // A failure also reaches the consumer, which reports it.
            tokio::select! {
                result = capture.run() => {
                    if let Err(err) = result {
                        debug!(error = %err, "microphone capture stopped");
                    }
                }
                () = stop.cancelled() => {}
            }
        },
    )?;
    let result = async {
        let consumer = consumer
            .await
            .map_err(|_| Error::device_msg("the microphone thread stopped before it started"))??;
        publish_capture(job, stats, consumer, encoding, stop).await
    }
    .await;
    // The capture thread holds the device and the echo canceller. A
    // publication replacing this one asks for them as soon as this returns,
    // so the thread must let go first.
    driver_stop.cancel();
    driver.joined().await;
    result
}

/// Publishes a microphone's capture until it fails or the slot stops, following the broadcast's mute.
#[cfg(feature = "capture")]
async fn publish_capture(
    job: &Job,
    stats: &SharedCell<AudioEncodeStats>,
    capture: moq_audio::capture::Consumer,
    encoding: &AudioEncoding,
    stop: &CancellationToken,
) -> Result<(), Error> {
    let rate = capture.input().sample_rate;
    let track = encoding.track_name();
    // TODO(upstream): moq-audio's capture publication reports nothing it encoded, so a second
    // reader counts the buffers. A `Publication::stats` there would replace it and add timings.
    let mut tap = capture.clone();
    let mut tapping = true;
    let mut options = moq_audio::encode::Capture::new(capture);
    options.encode = encoding.options(track.clone());
    // Encodes from the start, as the slot reports, rather than once a subscriber arrives.
    options.on_demand = false;
    let (publication, driver) =
        moq_audio::encode::publish_capture(job.producer.clone(), job.catalog.clone(), options)
            .map_err(Error::encoder)?;
    let mut mute = job.audio_muted.clone();
    publication.set_muted(*mute.borrow_and_update());
    report_running(job, track, encoding);
    info!(track = %publication.track_name(), rate, "publishing microphone");
    let run = driver.run();
    tokio::pin!(run);
    loop {
        tokio::select! {
            biased;
            // Dropping the driver drops the track unfinished: moq-audio has no
            // other way to stop a capture publication.
            () = stop.cancelled() => return Ok(()),
            Ok(()) = mute.changed() => publication.set_muted(*mute.borrow_and_update()),
            result = &mut run => return result.map_err(capture_error),
            buffer = tap.read(), if tapping => match buffer {
                // By read time, so a buffer at a mute's edge may count where moq-audio skips it.
                Ok(buffer) if !publication.muted() => stats.update(|stats| {
                    stats.frames += 1;
                    stats.dropped += u64::from(buffer.gap);
                }),
                Ok(_) => {}
                // The driver reports the failure.
                Err(_) => tapping = false,
            },
        }
    }
}

/// Returns a capture publication's failure as a device or an encoder error.
#[cfg(feature = "capture")]
fn capture_error(err: moq_audio::Error) -> Error {
    match err {
        moq_audio::Error::Device(_) | moq_audio::Error::Capture(_) | moq_audio::Error::Busy(_) => {
            Error::device(err)
        }
        err => Error::encoder(err),
    }
}
