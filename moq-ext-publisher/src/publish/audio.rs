//! The audio publish task: a microphone, or PCM from any other source.
//!
//! While the broadcast is muted, a raw source's samples encode as silence
//! and a pre-encoded source's frames are dropped. The track stays open.

use std::{sync::atomic::Ordering, time::Instant};

use bytes::Bytes;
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

#[cfg(any(feature = "capture", test))]
mod drift;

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
        let frames = frames
            .filter(move |_| !muted.load(Ordering::Relaxed))
            .boxed();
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
    // The first frame of a publication follows nothing it published. The
    // lost frames count towards the next frame, timed or not.
    let mut discontinuity = true;
    let mut dropped = 0;
    loop {
        let frame = tokio::select! {
            frame = frames.recv() => frame,
            () = stop.cancelled() => break,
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
                // The sample count no longer follows the source's timestamps.
                encoder.reanchor();
                dropped += missed;
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => break,
        };
        if gap {
            // The source lost audio. The timeline starts again at this frame,
            // so the lost time stays in the timestamps.
            encoder.reanchor();
            discontinuity = true;
        }
        let source_timestamp = frame.timestamp;
        frame.timestamp = source_clock.map(source_timestamp, None);
        let broke = source_clock.broke();
        if broke {
            // A new timeline starts at this frame's timestamp, not where the
            // sample count of the old one ends.
            encoder.reanchor();
        }
        // Taken for every frame, so a timing reports what happened since the
        // frame before it, timed or not.
        let starts_over = std::mem::take(&mut discontinuity) | broke;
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
    job.reporter.slot(SlotState::Running);
    job.reporter.rendition(
        &track,
        RenditionState::Encoding {
            encoder: encoding.config.codec.to_string(),
        },
    );
    Ok(encoder)
}

/// The fields of an [`AudioFrameTiming`] known before the frame is encoded.
struct FrameNote {
    source_timestamp: moq_net::Timestamp,
    captured_at: Option<Instant>,
    format: AudioFormat,
    discontinuity: bool,
    dropped: u64,
}

/// Encodes `frame`, or silence of its length while the broadcast is muted.
///
/// Silence keeps the track and its timeline going, and a voice encoding
/// sends next to nothing for it. Sends the frame's timing while an
/// [`AudioTimings`](crate::AudioTimings) exists, and calls `note` only then.
fn write(
    job: &Job,
    stats: &SharedCell<AudioEncodeStats>,
    encoder: &mut moq_audio::encode::Producer,
    mut frame: moq_audio::Frame,
    note: impl FnOnce() -> FrameNote,
) -> Result<(), Error> {
    let muted = job.audio_muted.load(Ordering::Relaxed);
    if muted {
        frame.data = Bytes::from(vec![0; frame.data.len()]);
    }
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
            muted,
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

/// Captures a microphone and encodes it as [`pcm`] does.
///
/// The capture producer owns the device. Its future is not `Send` on macOS,
/// so it runs on a thread of its own, and this task reads one consumer of it.
// TODO: go back to moq-audio's `publish_capture` once it takes a mute hook.
// This loop exists only for the mute, and lacks the demand gating, the level
// and the bandwidth reservation that one has. It follows the device's clock
// with a copy of that one's drift correction.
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
        capture_loop(job, stats, consumer, encoding, stop).await
    }
    .await;
    // The capture thread holds the device and the echo canceller. A
    // publication replacing this one asks for them as soon as this returns,
    // so the thread must let go first.
    driver_stop.cancel();
    driver.joined().await;
    result
}

/// Encodes the buffers of a microphone's capture until it fails or the slot stops.
///
/// The device counts samples on its own clock, so a [`ClockFollower`]
/// slips frames to keep each buffer at its capture time.
///
/// [`ClockFollower`]: drift::ClockFollower
#[cfg(feature = "capture")]
async fn capture_loop(
    job: &Job,
    stats: &SharedCell<AudioEncodeStats>,
    mut capture: moq_audio::capture::Consumer,
    encoding: &AudioEncoding,
    stop: &CancellationToken,
) -> Result<(), Error> {
    let input = capture.input().clone();
    let rate = input.sample_rate;
    let channels = input.layout.channels() as usize;
    let format = AudioFormat {
        sample_rate: rate,
        layout: input.layout,
    };
    let mut encoder = start_encoder(job, input, encoding)?;
    let mut follower = drift::ClockFollower::new(rate, channels)?;
    info!(track = %encoder.track_name(), rate, "publishing microphone");
    // The first buffer of a publication follows nothing it published.
    let mut discontinuity = true;
    loop {
        let buffer = tokio::select! {
            buffer = capture.read() => buffer,
            () = stop.cancelled() => break,
        };
        // moq-audio does not reopen a failed capture, so the publication
        // ends here and the caller reports the failure.
        let buffer = buffer.map_err(|err| Error::device_msg(err.to_string()))?;
        if buffer.gap {
            // Samples went missing, so the sample count no longer follows the clock.
            encoder.reanchor();
            follower.reanchor();
            discontinuity = true;
        }
        if buffer.data.is_empty() {
            continue;
        }
        let captured = captured_at(&job.clock, buffer.captured);
        let Some(followed) = follower.follow(captured, &buffer.data)? else {
            // The published audio already covers this buffer's time.
            continue;
        };
        if followed.reanchor {
            debug!("the microphone's capture stamps jumped, re-anchoring its audio");
            encoder.reanchor();
            discontinuity = true;
        }
        let mut data = Vec::with_capacity(size_of_val(&*followed.samples));
        for sample in &followed.samples {
            data.extend_from_slice(&sample.to_le_bytes());
        }
        let frame = moq_audio::Frame::new(followed.timestamp, data.into());
        let starts_over = std::mem::take(&mut discontinuity);
        write(job, stats, &mut encoder, frame, || FrameNote {
            source_timestamp: captured,
            // A capture instant is at most a device buffer before now, so std's clock holds it.
            captured_at: Some(buffer.captured.into_std()),
            format,
            discontinuity: starts_over,
            dropped: 0,
        })?;
    }
    encoder.finish().map(drop).map_err(Error::encoder)
}

/// Returns `captured` on the broadcast clock, or the clock's now for an instant it cannot name.
///
/// A host can stamp a buffer a little after now, and a clock created after
/// the capture started cannot name an instant before it.
#[cfg(feature = "capture")]
fn captured_at(clock: &moq_mux::Clock, captured: moq_net::clock::Instant) -> moq_net::Timestamp {
    clock.capture(captured).unwrap_or_else(|_| clock.now())
}
