//! The player's audio task: one rendition into the player's output.

use std::{
    borrow::Cow,
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

#[cfg(feature = "playback")]
use moq_audio::playback;
use moq_ext_sources::{AudioFormat, ByPtr, Error, SlotState, send_if_changed};
use moq_mux::container::Delay;
use n0_future::task::{AbortOnDropHandle, spawn};
use tokio::sync::{broadcast, watch};
use tracing::{Instrument, debug, info, info_span, warn};

use super::{Controls, PlaybackRecorder, PlayerStatus, PlayoutClock, clock::AudioClock};
use crate::{
    RemoteBroadcast,
    clean_close::CleanClose as _,
    stats::{AudioPlaybackStats, MediaKind, PlayoutTiming},
};

/// How long after audio ended or failed the catalog is read again.
const RETRY_AFTER: Duration = Duration::from_secs(2);

/// How far the speaker may fall behind the playout clock before it skips.
///
/// Within this, the speaker slows down for a short buffer. Past it, the
/// speaker skips the audio that trails.
#[cfg(feature = "playback")]
const STRETCH: Duration = Duration::from_secs(2);

/// How many decoded frames an [`AudioFrames`] reader may fall behind before it skips.
///
/// One second of 20 ms Opus frames.
pub(crate) const AUDIO_FRAMES_BACKLOG: usize = 50;

/// How much decoded audio [`AudioPlaybackStats::rms`] is measured across.
const LEVEL_WINDOW: Duration = Duration::from_millis(100);

/// How long after the last decoded frame the audio level reads as unknown.
pub(crate) const LEVEL_STALE: Duration = Duration::from_millis(300);

/// One block of decoded audio, from [`Player::audio_frames`](crate::Player::audio_frames).
#[derive(Debug, Clone)]
pub struct AudioFrame {
    /// The presentation timestamp of the first sample, on the publisher's broadcast clock.
    pub timestamp: moq_net::Timestamp,
    /// The sample rate and the channel layout of [`samples`](Self::samples).
    pub format: AudioFormat,
    /// The samples, interleaved, from -1.0 to 1.0.
    pub samples: Arc<[f32]>,
}

impl AudioFrame {
    /// Returns how long the frame plays.
    #[must_use]
    pub fn duration(&self) -> Duration {
        play_length(self.format, self.samples.len())
    }
}

/// Returns how long `samples` interleaved samples of `format` play.
fn play_length(format: AudioFormat, samples: usize) -> Duration {
    let per_channel = samples / format.layout.channels().max(1) as usize;
    Duration::from_secs_f64(per_channel as f64 / f64::from(format.sample_rate.max(1)))
}

/// The decoded audio of a player, in the order it decodes.
///
/// Returned by [`Player::audio_frames`](crate::Player::audio_frames). Each
/// handle reads every frame decoded after it was created. A handle that falls
/// more than a second behind loses the oldest frames, so the decoder never
/// waits for a reader.
#[derive(Debug)]
pub struct AudioFrames {
    rx: broadcast::Receiver<AudioFrame>,
}

impl AudioFrames {
    /// Creates a handle that reads what `tx` sends from now on.
    pub(crate) fn new(tx: &broadcast::Sender<AudioFrame>) -> Self {
        Self { rx: tx.subscribe() }
    }

    /// Waits for the next decoded frame.
    ///
    /// Frames decoded before the player was dropped are still returned, up to
    /// the backlog a handle keeps. Returns `None` once the player is dropped
    /// and this handle has read them. Cancellation safe.
    pub async fn next(&mut self) -> Option<AudioFrame> {
        loop {
            match self.rx.recv().await {
                Ok(frame) => return Some(frame),
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    debug!(skipped, "an audio frames reader fell behind and skipped");
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

/// The audio task's inputs.
pub(crate) struct Inputs {
    pub broadcast: RemoteBroadcast,
    /// The speaker, or `None` to decode without playing.
    #[cfg(feature = "playback")]
    pub speaker: Option<playback::Engine>,
    /// Where each decoded frame goes, for [`AudioFrames`] readers.
    pub frames: broadcast::Sender<AudioFrame>,
    pub controls: Arc<Controls>,
    pub status: watch::Sender<PlayerStatus>,
    pub clock: PlayoutClock,
    pub stats: PlaybackRecorder,
}

/// Plays the broadcast's audio until the player is dropped or the broadcast closes.
///
/// Reopens on a new catalog or a new route. Audio then follows a publisher
/// that restarts its microphone, and a subscription that changes path.
pub(crate) async fn run(inputs: Inputs) {
    let Inputs {
        broadcast,
        #[cfg(feature = "playback")]
        speaker,
        frames,
        controls,
        status,
        clock,
        stats,
    } = inputs;
    let mut catalog = broadcast.catalog();
    let mut epoch = broadcast.epoch();
    let mut volume = controls.volume.subscribe();

    loop {
        // What to play: the first audio rendition, over the current route.
        let opened = {
            let known = catalog.borrow_and_update().clone();
            let consumer = epoch.borrow_and_update().consumer.clone();
            known.zip(consumer).and_then(|(known, consumer)| {
                let (name, config) = known.audio.renditions.first_key_value()?;
                Some((name.clone(), config.clone(), consumer))
            })
        };
        let mut reader = match opened {
            Some((name, config, consumer)) => {
                send_if_changed(&status, |status| status.audio = SlotState::Starting);
                let delay = *controls.latency.borrow();
                let opened: Result<Job, Error> = async {
                    let decoder = open(&name, &config, &consumer, delay).await?;
                    let format = AudioFormat {
                        sample_rate: decoder.sample_rate(),
                        layout: decoder.layout(),
                    };
                    #[cfg(feature = "playback")]
                    let sink = speaker
                        .as_ref()
                        .map(|engine| sink(engine, format))
                        .transpose()?;
                    Ok(Job {
                        name: name.clone(),
                        format,
                        frames: frames.clone(),
                        decoder,
                        #[cfg(feature = "playback")]
                        sink,
                        clock: clock.register_audio(),
                        level: LevelMeter::default(),
                        #[cfg(feature = "playback")]
                        target: Target {
                            latency: controls.latency.subscribe(),
                            floor: delay.min.unwrap_or_default(),
                            catalog: broadcast.catalog(),
                        },
                        stats: stats.clone(),
                    })
                }
                .await;
                match opened {
                    Ok(job) => {
                        let control = job.control();
                        set_volume(control.as_ref(), *volume.borrow());
                        info!(rendition = %name, "audio playing");
                        send_if_changed(&status, |status| status.audio = SlotState::Running);
                        Some((
                            AbortOnDropHandle::new(spawn(
                                job.run()
                                    .instrument(info_span!("decode", rendition = %name)),
                            )),
                            control,
                        ))
                    }
                    // The session closed while the track opened. The epoch
                    // or the catalog changes next, or the broadcast closes,
                    // and nothing failed.
                    Err(err @ Error::Closed { .. }) => {
                        debug!(error = %err, rendition = %name, "audio closed before it opened");
                        send_if_changed(&status, |status| status.audio = SlotState::Ended);
                        None
                    }
                    Err(err) => {
                        warn!(error = format_args!("{err:#}"), rendition = %name, "audio failed to open");
                        send_if_changed(&status, |status| {
                            status.audio = SlotState::Failed(ByPtr::new(err))
                        });
                        None
                    }
                }
            }
            None => None,
        };

        // Wait for the reader to end, or for a reason to reopen. Without a
        // reader, the catalog is also read again after a pause. A publisher
        // that replaced its audio may have sent the new catalog before the old
        // track ended here, and no later update follows.
        let mut retry = std::pin::pin!(tokio::time::sleep(RETRY_AFTER));
        loop {
            let reading = reader.is_some();
            tokio::select! {
                // The task holds the broadcast, so the watches below never
                // close, and only this tells it that nothing comes back.
                () = broadcast.closed() => {
                    debug!("the broadcast closed, so the audio is over");
                    drop(reader);
                    stats.audio.update(|audio| *audio = None);
                    send_if_changed(&status, |status| {
                        if matches!(status.audio, SlotState::Running | SlotState::Starting) {
                            status.audio = SlotState::Ended;
                        }
                    });
                    return;
                }
                result = async { (&mut reader.as_mut().expect("guarded").0).await }, if reading => {
                    reader = None;
                    stats.audio.update(|audio| *audio = None);
                    retry.as_mut().reset(tokio::time::Instant::now() + RETRY_AFTER);
                    match result {
                        Ok(Ok(())) => send_if_changed(&status, |status| status.audio = SlotState::Ended),
                        Ok(Err(err)) => {
                            warn!(error = format_args!("{err:#}"), "audio stopped");
                            send_if_changed(&status, |status| status.audio = SlotState::Failed(ByPtr::new(err)));
                        }
                        Err(err) => warn!(error = %err, "the audio task panicked"),
                    }
                }
                changed = catalog.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    // A running track keeps playing across a catalog update.
                    // Only a track that ended or never opened is tried again.
                    if !reading {
                        break;
                    }
                }
                changed = epoch.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    debug!("the broadcast moved to a new route, reopening audio");
                    break;
                }
                () = &mut retry, if !reading => break,
                changed = volume.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    if let Some((_, control)) = &reader {
                        set_volume(control.as_ref(), *volume.borrow());
                    }
                }
            }
        }
    }
}

/// Opens the decoder for one rendition.
async fn open(
    name: &str,
    config: &hang::catalog::AudioConfig,
    consumer: &moq_net::broadcast::Consumer,
    delay: Delay,
) -> Result<moq_audio::decode::Consumer, Error> {
    let mut options = moq_audio::decode::Options::new();
    options.output.format = moq_audio::Format::F32;
    options.delay = delay;
    // Start at the live edge. The backlog a track holds is behind it.
    options.start = moq_audio::decode::Start::Latest;
    let decoder = moq_audio::decode::Consumer::new(consumer, config, name, options)
        .await
        .map_err(|err| {
            if err.is_clean_close() {
                n0_error::e!(Error::Closed)
            } else {
                Error::decoder(err)
            }
        })?;
    Ok(decoder)
}

/// Adds a stream to the speaker's mix, taking PCM in `format`.
#[cfg(feature = "playback")]
fn sink(engine: &playback::Engine, format: AudioFormat) -> Result<playback::Sink, Error> {
    let mut input = playback::Input::default();
    input.format = moq_audio::Format::F32;
    input.sample_rate = format.sample_rate;
    input.layout = format.layout;
    engine.sink(input).map_err(Error::device)
}

/// Sets the gain of a speaker stream, where 1.0 is unattenuated.
fn set_volume(control: Option<&Control>, volume: f32) {
    #[cfg(feature = "playback")]
    if let Some(control) = control {
        control.set_volume(volume);
    }
    #[cfg(not(feature = "playback"))]
    let _ = (control, volume);
}

/// The gain and level handle of a speaker stream.
#[cfg(feature = "playback")]
type Control = playback::Control;
/// No speaker stream exists without the `playback` feature.
#[cfg(not(feature = "playback"))]
type Control = std::convert::Infallible;

/// One rendition being decoded into the output.
struct Job {
    name: String,
    /// What the decoder delivers: interleaved `f32` at its own rate and layout.
    format: AudioFormat,
    /// Where each decoded frame goes, for [`AudioFrames`] readers.
    frames: broadcast::Sender<AudioFrame>,
    decoder: moq_audio::decode::Consumer,
    /// The stream into the speaker, `None` when the audio is only decoded.
    #[cfg(feature = "playback")]
    sink: Option<playback::Sink>,
    /// The audio path's hold on the playout clock.
    clock: AudioClock,
    /// The level of the decoded audio, for the stats.
    level: LevelMeter,
    /// What the audio's playout target follows.
    #[cfg(feature = "playback")]
    target: Target,
    stats: PlaybackRecorder,
}

/// What the audio's playout target follows besides the decoder.
#[cfg(feature = "playback")]
struct Target {
    /// The latency asked for now, which may differ from the one the decoder opened with.
    latency: watch::Receiver<Delay>,
    /// The latency minimum the decoder opened with, which floors its measured target.
    floor: Duration,
    /// The catalog, for the rendition's `delay`.
    catalog: watch::Receiver<Option<Arc<hang::catalog::Catalog>>>,
}

#[cfg(feature = "playback")]
impl Target {
    /// Returns the playout delay the audio asks the clock for, given the decoder's measured `target`.
    ///
    /// A measured target at the decoder's floor says only that the jitter is
    /// no larger, so it does not hold a lower latency asked for since.
    fn get(&self, rendition: &str, measured: Duration) -> Duration {
        let delay = self
            .catalog
            .borrow()
            .as_ref()
            .and_then(|catalog| catalog.audio.renditions.get(rendition))
            .and_then(|config| config.delay);
        let measured = Some(measured).filter(|measured| *measured > self.floor);
        super::track_target(&self.latency.borrow(), delay, measured)
    }
}

impl Job {
    /// Decodes until the track ends or is closed.
    ///
    /// The read is the only await, and only the task's end cancels it. The
    /// decoder is never polled again after a dropped read.
    async fn run(mut self) -> Result<(), Error> {
        self.stats.audio.update(|audio| {
            *audio = Some(AudioPlaybackStats {
                rendition: self.name.clone(),
                ..AudioPlaybackStats::default()
            });
        });
        // Whether the publisher declared a pause, such as a mute, that the sink fills.
        #[cfg(feature = "playback")]
        let mut paused = false;
        loop {
            let read = match self.decoder.read().await {
                Ok(Some(read)) => read,
                Ok(None) => break,
                Err(err) if err.is_clean_close() => {
                    debug!(error = %err, "audio track closed");
                    return Ok(());
                }
                Err(err) => return Err(Error::decoder(err)),
            };
            // A gap or an end carries no samples. After an end the sink plays
            // comfort noise until the next frame, and after a gap it plays on
            // from what it has queued.
            let moq_audio::decode::Read::Frame(frame) = read else {
                #[cfg(feature = "playback")]
                if let moq_audio::decode::Read::End { .. } = read
                    && let Some(sink) = &mut self.sink
                    && !std::mem::replace(&mut paused, true)
                {
                    sink.silence();
                }
                continue;
            };
            let decoded = Instant::now();
            let channels = self.format.layout.channels();
            let samples = match moq_audio::Format::F32.as_interleaved_f32(&frame.data, channels) {
                Ok(samples) => samples,
                Err(err) => {
                    debug!(error = %err, "a decoded audio frame is not whole f32 samples");
                    Cow::Borrowed(&[][..])
                }
            };
            self.level
                .push(&samples, play_length(self.format, samples.len()));
            self.clock.received(frame.timestamp);
            let buffered = self.buffered();
            #[cfg(feature = "playback")]
            {
                let end = self.end_of(&frame);
                if let Some(sink) = &mut self.sink {
                    // Played audio holds the clock back by its measured jitter,
                    // as upstream's `moq play` does, so the pictures wait for
                    // the sound.
                    let target = self.target.get(&self.name, self.decoder.delay());
                    if self.clock.set_target(target) {
                        debug!(?target, "audio moved the playout delay");
                    }
                    if std::mem::take(&mut paused) {
                        sink.resume();
                    }
                    sink.write(&frame.data).map(drop).map_err(Error::device)?;
                    // The speaker follows the shared clock: it stretches toward
                    // the time the sound of `end` is due, as the pictures do.
                    if let Some(at) = self.clock.anchor(end) {
                        sink.due(at, STRETCH);
                    }
                }
            }
            self.share(frame.timestamp, &samples);
            self.stats.audio_log.push(PlayoutTiming {
                kind: MediaKind::Audio,
                pts: crate::duration(frame.timestamp),
                arrived_at: None,
                decoded_at: decoded,
                presented_at: Instant::now() + buffered,
            });
            let peak = self.peak();
            let rms = self.level.rms();
            self.stats.audio.update(|audio| {
                if let Some(audio) = audio.as_mut() {
                    audio.frames += 1;
                    audio.buffered = buffered;
                    audio.peak = peak;
                    audio.rms = rms;
                }
            });
        }
        debug!("audio track ended");
        Ok(())
    }

    /// Returns the handle that sets the speaker stream's gain, if there is one.
    fn control(&self) -> Option<Control> {
        #[cfg(feature = "playback")]
        return self.sink.as_ref().map(playback::Sink::control);
        #[cfg(not(feature = "playback"))]
        None
    }

    /// Returns how much audio is queued ahead of the speaker.
    fn buffered(&self) -> Duration {
        #[cfg(feature = "playback")]
        if let Some(sink) = &self.sink {
            return sink.buffered();
        }
        Duration::ZERO
    }

    /// Returns the most recent peak level, for a meter.
    ///
    /// That is the speaker stream's peak after the volume, or without a
    /// speaker the peak of the decoded audio the level is measured across.
    fn peak(&self) -> f32 {
        #[cfg(feature = "playback")]
        if let Some(sink) = &self.sink {
            return sink.control().peak();
        }
        self.level.peak()
    }

    /// Returns the media time at the end of `frame`'s samples.
    #[cfg(feature = "playback")]
    fn end_of(&self, frame: &moq_audio::Frame) -> Duration {
        let samples = frame.data.len() / std::mem::size_of::<f32>();
        crate::duration(frame.timestamp) + play_length(self.format, samples)
    }

    /// Hands the frame at `timestamp` to the [`AudioFrames`] readers, if there are any.
    fn share(&self, timestamp: moq_net::Timestamp, samples: &[f32]) {
        if self.frames.receiver_count() == 0 || samples.is_empty() {
            return;
        }
        let _ = self.frames.send(AudioFrame {
            timestamp,
            format: self.format,
            samples: samples.into(),
        });
    }
}

/// The level of the last [`LEVEL_WINDOW`] of decoded audio.
///
/// The level is of every channel together, before the speaker's volume.
#[derive(Debug, Default)]
struct LevelMeter {
    /// The frames the window spans, oldest first.
    frames: VecDeque<FrameLevel>,
}

/// The measurements of one decoded frame.
#[derive(Debug, Clone, Copy)]
struct FrameLevel {
    /// How long the frame plays.
    length: Duration,
    /// The sum of the squares of its samples.
    squares: f64,
    /// How many samples it has, across all channels.
    samples: usize,
    /// The largest absolute sample.
    peak: f32,
}

impl LevelMeter {
    /// Adds a frame of interleaved `samples` that plays for `length`.
    ///
    /// Drops the oldest frames that the window no longer needs.
    fn push(&mut self, samples: &[f32], length: Duration) {
        if samples.is_empty() {
            return;
        }
        let squares = samples
            .iter()
            .map(|sample| f64::from(*sample) * f64::from(*sample))
            .sum();
        let peak = samples
            .iter()
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        self.frames.push_back(FrameLevel {
            length,
            squares,
            samples: samples.len(),
            peak,
        });
        let mut spanned: Duration = self.frames.iter().map(|frame| frame.length).sum();
        while let Some(oldest) = self.frames.front()
            && spanned.saturating_sub(oldest.length) >= LEVEL_WINDOW
        {
            spanned -= oldest.length;
            self.frames.pop_front();
        }
    }

    /// Returns the RMS level across the window, `None` before the first frame.
    fn rms(&self) -> Option<f32> {
        let samples: usize = self.frames.iter().map(|frame| frame.samples).sum();
        if samples == 0 {
            return None;
        }
        let squares: f64 = self.frames.iter().map(|frame| frame.squares).sum();
        Some((squares / samples as f64).sqrt().min(1.0) as f32)
    }

    /// Returns the largest absolute sample across the window, `0.0` before the first frame.
    fn peak(&self) -> f32 {
        self.frames
            .iter()
            .fold(0.0f32, |peak, frame| peak.max(frame.peak))
            .min(1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns 20 ms of a mono square wave at `amplitude`, at 48 kHz.
    fn square(amplitude: f32) -> Vec<f32> {
        (0..960)
            .map(|n| if n % 2 == 0 { amplitude } else { -amplitude })
            .collect()
    }

    /// The meter reads the RMS and the peak of the audio it holds.
    #[test]
    fn the_level_is_the_rms_of_the_decoded_audio() {
        let mut meter = LevelMeter::default();
        assert_eq!(meter.rms(), None);
        assert_eq!(meter.peak(), 0.0);
        meter.push(&square(0.5), ms(20));
        assert_eq!(meter.rms(), Some(0.5));
        assert_eq!(meter.peak(), 0.5);
        // A sine at 0.5 has an RMS of 0.5 / sqrt(2).
        let mut meter = LevelMeter::default();
        let sine: Vec<f32> = (0..960)
            .map(|n| 0.5 * (n as f32 * std::f32::consts::TAU / 48.0).sin())
            .collect();
        meter.push(&sine, ms(20));
        let rms = meter.rms().expect("a level");
        assert!((rms - 0.5 / 2f32.sqrt()).abs() < 0.001, "{rms}");
    }

    /// Audio older than the window no longer counts.
    #[test]
    fn the_level_forgets_audio_older_than_its_window() {
        let mut meter = LevelMeter::default();
        meter.push(&square(1.0), ms(20));
        for _ in 0..4 {
            meter.push(&square(0.0), ms(20));
        }
        assert_eq!(meter.peak(), 1.0, "100 ms still hold the loud frame");
        meter.push(&square(0.0), ms(20));
        assert_eq!(meter.rms(), Some(0.0));
        assert_eq!(meter.peak(), 0.0);
    }

    const fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    /// Returns a catalog with one audio rendition `name` that advertises `delay`.
    #[cfg(feature = "playback")]
    fn catalog(name: &str, delay: Option<Duration>) -> Arc<hang::catalog::Catalog> {
        let mut config =
            hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 1);
        config.delay = delay;
        let mut catalog = hang::catalog::Catalog::default();
        catalog.audio.renditions.insert(name.to_string(), config);
        Arc::new(catalog)
    }

    /// The audio asks for its catalog `delay` plus the jitter its decoder measured.
    ///
    /// A measured target at the decoder's floor does not hold a lower latency
    /// asked for after the decoder opened.
    #[cfg(feature = "playback")]
    #[test]
    fn the_audio_target_adds_the_catalog_delay_to_the_measured_jitter() {
        let opened = Delay {
            min: Some(ms(100)),
            max: Some(ms(400)),
        };
        let (latency, latency_rx) = watch::channel(opened);
        let (_catalog, catalog_rx) = watch::channel(Some(catalog("opus", Some(ms(20)))));
        let target = Target {
            latency: latency_rx,
            floor: ms(100),
            catalog: catalog_rx,
        };
        assert_eq!(target.get("opus", ms(100)), ms(120));
        assert_eq!(target.get("opus", ms(180)), ms(200), "the jitter raises it");
        assert_eq!(
            target.get("other", ms(180)),
            ms(180),
            "no delay for another rendition"
        );

        latency.send_replace(Delay {
            min: Some(ms(50)),
            max: Some(ms(400)),
        });
        assert_eq!(target.get("opus", ms(100)), ms(70), "the old floor lets go");
        assert_eq!(target.get("opus", ms(180)), ms(200));
        latency.send_replace(crate::IMMEDIATE_LATENCY);
        assert_eq!(
            target.get("opus", ms(180)),
            Duration::ZERO,
            "unpaced holds nothing"
        );
    }
}
