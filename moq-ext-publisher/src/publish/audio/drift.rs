//! Keeps a microphone's audio on the host clock its video is stamped on.
//!
//! A device counts samples on its own crystal, typically 10 to 200 ppm off
//! the host's, while moq-audio's [`Producer`](moq_audio::encode::Producer)
//! stamps every packet after the first by sample count. Left alone, a 100 ppm
//! device drifts 6 ms a minute and 360 ms an hour against its video.
//! [`ClockFollower`] compares each buffer's capture stamp with the PTS its
//! first sample gets, and slips single crossfaded frames with [`Slip`] until
//! the two agree, the way an adaptive resampler follows a source clock.
//!
//! This is moq-audio's own corrector (`encode::drift`), with its constants,
//! which only its `publish_capture` reaches. It goes away with the microphone
//! loop once `publish_capture` takes a mute hook.

use std::time::Duration;

use moq_ext_sources::Error;
use rubato::{
    Adjustable, FixedAsync, Resampler, Resizable, Slip,
    audioadapter_buffers::direct::InterleavedSlice,
};

/// How much input each measurement spans. Capture stamps are only ever late,
/// delayed by the callback or the scheduler, so the earliest error in a window
/// is the one that measures the clocks rather than the delivery.
const WINDOW: Duration = Duration::from_secs(1);

/// The loop's time constant, in windows: a critically damped loop whose
/// double pole sits at `1 - 1 / TAU`. Ten seconds settles within a minute.
const TAU: f64 = 10.0;

/// The most the ratio moves from nominal: 2000 ppm, twice the 1000 ppm a
/// capture clock may be off.
const MAX_ADJUST: f64 = 2e-3;

/// An error, held for a whole window, too large to slew at [`MAX_ADJUST`].
///
/// Behind by more, time passed that no sample covers, such as a suspended
/// host or a device that stalled without reporting a gap, and the timeline
/// re-anchors so the gap lands in the PTS. Ahead by more, the audio already
/// published claims time not yet captured, so input is dropped until the
/// stamps catch up.
const RESYNC: Duration = Duration::from_millis(100);

/// The fewest frames [`Slip`] processes. A shorter buffer passes unchanged.
const MIN_CHUNK: usize = 4;

/// Follows a capture device's clock by slipping frames of its audio.
#[derive(Debug)]
pub(super) struct ClockFollower {
    rate: u32,
    channels: usize,
    /// The largest chunk [`Slip`] takes at once: a second.
    max_chunk: usize,
    slip: Slip<f32>,
    drift: Drift,
    /// The PTS of the first frame since the timeline (re)started, in microseconds.
    anchor: Option<u64>,
    /// Frames handed out since `anchor`.
    produced: u64,
}

/// What to encode for one captured buffer.
#[derive(Debug)]
pub(super) struct Followed {
    /// Whether the encoder re-anchors before this buffer.
    pub(super) reanchor: bool,
    /// The PTS of the buffer's first frame, which the encoder anchors a new timeline on.
    pub(super) timestamp: moq_net::Timestamp,
    /// The buffer's interleaved samples, with frames slipped.
    pub(super) samples: Vec<f32>,
}

impl ClockFollower {
    /// Creates a follower for interleaved `f32` audio of `channels` at `rate`.
    pub(super) fn new(rate: u32, channels: usize) -> Result<Self, Error> {
        let max_chunk = (rate as usize).max(MIN_CHUNK);
        let slip =
            Slip::new(max_chunk, channels.max(1), FixedAsync::Input).map_err(Error::encoder)?;
        Ok(Self {
            rate,
            channels: channels.max(1),
            max_chunk,
            slip,
            drift: Drift::new(),
            anchor: None,
            produced: 0,
        })
    }

    /// Starts a new timeline at the next buffer, after samples went missing.
    ///
    /// The learned rate stays, since the device's clock did not change.
    pub(super) fn reanchor(&mut self) {
        self.anchor = None;
        self.produced = 0;
        self.drift.restart();
    }

    /// Returns what to encode for `samples`, whose first frame was captured at `captured`.
    ///
    /// Returns `None` for a buffer to drop, whose time the published audio
    /// already covers.
    pub(super) fn follow(
        &mut self,
        captured: moq_net::Timestamp,
        samples: &[f32],
    ) -> Result<Option<Followed>, Error> {
        let captured = captured
            .as_micros()
            .ok()
            .and_then(|micros| u64::try_from(micros).ok())
            .ok_or_else(|| Error::encoder_msg("a capture stamp out of range"))?;
        let frames = samples.len() / self.channels;
        let mut reanchor = false;
        if let Some(anchor) = self.anchor {
            let error = (captured as f64 - self.pts(anchor) as f64) / 1e6;
            let duration = Duration::from_secs_f64(frames as f64 / f64::from(self.rate));
            match self.drift.observe(error, duration) {
                Steer::Hold => {}
                // A ratio within the bound is always within what `Slip` sustains.
                Steer::Ratio(ratio) => self
                    .slip
                    .set_resample_ratio(ratio, false)
                    .map_err(Error::encoder)?,
                Steer::Resync => {
                    self.reanchor();
                    reanchor = true;
                }
                Steer::Drop => return Ok(None),
            }
        }
        let anchor = *self.anchor.get_or_insert(captured);
        let timestamp = moq_net::Timestamp::from_micros(self.pts(anchor))
            .map_err(|_| Error::encoder_msg("a PTS out of range"))?;
        let samples = self.slip(samples)?;
        self.produced += (samples.len() / self.channels) as u64;
        Ok(Some(Followed {
            reanchor,
            timestamp,
            samples,
        }))
    }

    /// Returns where the next frame lands on the timeline begun at `anchor`, in microseconds.
    fn pts(&self, anchor: u64) -> u64 {
        anchor + (u128::from(self.produced) * 1_000_000 / u128::from(self.rate)) as u64
    }

    /// Runs `samples` through [`Slip`] at its current ratio, a chunk of at most a second at a time.
    fn slip(&mut self, samples: &[f32]) -> Result<Vec<f32>, Error> {
        let channels = self.channels;
        let mut out = Vec::with_capacity(samples.len() + 8 * channels);
        for piece in samples.chunks(self.max_chunk * channels) {
            let frames = piece.len() / channels;
            if frames < MIN_CHUNK {
                out.extend_from_slice(piece);
                continue;
            }
            self.slip.set_chunk_size(frames).map_err(Error::encoder)?;
            let produced = self.slip.output_frames_next();
            let at = out.len();
            out.resize(at + produced * channels, 0.0);
            let input = InterleavedSlice::new(piece, channels, frames).map_err(Error::encoder)?;
            let mut output = InterleavedSlice::new_mut(&mut out[at..], channels, produced)
                .map_err(Error::encoder)?;
            self.slip
                .process_into_buffer(&input, &mut output, None)
                .map_err(Error::encoder)?;
        }
        Ok(out)
    }
}

/// The ratio that cancels a capture clock's drift.
#[derive(Debug)]
struct Drift {
    state: State,
    /// The integral term: the device's rate offset as learned so far, kept
    /// across re-anchors since the device's clock does not change with the timeline.
    rate: f64,
}

#[derive(Debug)]
enum State {
    /// Measuring the current window. Errors are in seconds, positive when
    /// samples were captured later than their PTS.
    Tracking {
        /// The earliest and latest errors in the window.
        low: f64,
        high: f64,
        /// Input the window has covered.
        covered: Duration,
    },
    /// The published audio runs ahead of the stamps: input is dropped until they catch up.
    Ahead,
}

impl State {
    const START: Self = Self::Tracking {
        low: f64::INFINITY,
        high: f64::NEG_INFINITY,
        covered: Duration::ZERO,
    };
}

/// What [`Drift::observe`] asks of the follower.
#[derive(Debug, PartialEq)]
enum Steer {
    /// Slips the buffer at the current ratio.
    Hold,
    /// Slips the buffer at this ratio.
    Ratio(f64),
    /// Re-anchors on this buffer's stamp, then slips it.
    Resync,
    /// Drops the buffer: the published audio already covers its time.
    Drop,
}

impl Drift {
    fn new() -> Self {
        Self {
            state: State::START,
            rate: 0.0,
        }
    }

    /// Decides what to do with a buffer `duration` long whose first sample is
    /// stamped `error` seconds before it was captured, steering once per [`WINDOW`].
    fn observe(&mut self, error: f64, duration: Duration) -> Steer {
        let State::Tracking { low, high, covered } = &mut self.state else {
            if error < 0.0 {
                return Steer::Drop;
            }
            self.state = State::START;
            return Steer::Resync;
        };
        *low = low.min(error);
        *high = high.max(error);
        *covered += duration;
        if *covered < WINDOW {
            return Steer::Hold;
        }

        let (low, high) = (*low, *high);
        self.state = State::START;
        if low > RESYNC.as_secs_f64() {
            return Steer::Resync;
        }
        if high < -RESYNC.as_secs_f64() {
            self.state = State::Ahead;
            return Steer::Drop;
        }
        // Critically damped PI on the error per window: 2 / TAU proportional
        // and 1 / TAU² integral gain. The integral clamps with the ratio, so a
        // device past the bound cannot wind it up.
        let (kp, ki) = (2.0 / TAU, 1.0 / (TAU * TAU));
        let lag = low / WINDOW.as_secs_f64();
        self.rate = (self.rate + ki * lag).clamp(-MAX_ADJUST, MAX_ADJUST);
        Steer::Ratio(1.0 + (self.rate + kp * lag).clamp(-MAX_ADJUST, MAX_ADJUST))
    }

    /// Measures afresh for a new timeline, keeping the learned rate.
    fn restart(&mut self) {
        self.state = State::START;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A simulated microphone: a device `ppm` fast of the host, delivering
    /// 10 ms buffers stamped late by up to `jitter` seconds (a fixed LCG, so
    /// every run is the same), with `stalls` of host time no sample covers, as
    /// `(at, length)` in host seconds.
    struct Device {
        rate: u32,
        ppm: f64,
        jitter: f64,
        stalls: Vec<(f64, f64)>,
    }

    /// One buffer of a [`Device`].
    struct Buffer {
        /// When its first sample was really captured, in host seconds.
        at: f64,
        /// The stamp the host gave it, late by the jitter.
        captured: moq_net::Timestamp,
        samples: Vec<f32>,
    }

    impl Device {
        /// Returns the buffers of `seconds` of host time.
        fn buffers(&self, seconds: f64) -> impl Iterator<Item = Buffer> + '_ {
            let frames = self.rate as usize / 100;
            // The device's 10 ms covers less host time when it runs fast.
            let span = 0.01 / (1.0 + self.ppm * 1e-6);
            let mut stalls = self.stalls.iter().peekable();
            let (mut host, mut seed, mut phase) = (0.0, 0x2545_f491_u64, 0.0f32);
            std::iter::from_fn(move || {
                if host >= seconds {
                    return None;
                }
                if let Some((_, length)) = stalls.next_if(|(at, _)| host >= *at) {
                    host += length;
                }
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let late = self.jitter * (seed >> 11) as f64 / (1u64 << 53) as f64;
                let at = 1.0 + host;
                let captured = micros(at + late);
                let samples = (0..frames)
                    .map(|_| {
                        phase += 0.05;
                        phase.sin() * 0.25
                    })
                    .collect();
                host += span;
                Some(Buffer {
                    at,
                    captured,
                    samples,
                })
            })
        }
    }

    fn micros(seconds: f64) -> moq_net::Timestamp {
        moq_net::Timestamp::from_micros((seconds * 1e6).round() as u64).expect("in range")
    }

    /// What a [`ClockFollower`] did with a run of a [`Device`].
    #[derive(Default)]
    struct Run {
        /// The PTS of every encoded buffer less its capture time, as `(host seconds, ms)`.
        errors: Vec<(f64, f64)>,
        /// When each re-anchor happened, in host seconds.
        resyncs: Vec<f64>,
        drops: usize,
    }

    impl Run {
        /// Returns the worst error from `after` host seconds on, in milliseconds.
        fn worst(&self, after: f64) -> f64 {
            let errors = self.errors.iter().filter(|(at, _)| *at >= after + 1.0);
            errors.map(|(_, error)| error.abs()).fold(0.0, f64::max)
        }
    }

    fn run(device: &Device, seconds: f64) -> Run {
        let mut follower = ClockFollower::new(device.rate, 1).expect("valid");
        let mut run = Run::default();
        for buffer in device.buffers(seconds) {
            let Some(followed) = follower
                .follow(buffer.captured, &buffer.samples)
                .expect("follows")
            else {
                run.drops += 1;
                continue;
            };
            if followed.reanchor {
                run.resyncs.push(buffer.at - 1.0);
            }
            let pts = followed.timestamp.as_micros().expect("scaled") as f64 / 1e6;
            run.errors.push((buffer.at, (pts - buffer.at) * 1e3));
        }
        run
    }

    /// One 20 ms audio frame: how far the audio may drift from its video over a session.
    const FRAME: f64 = 20.0;

    /// Over a simulated hour, a device 100 ppm fast or slow stays within a
    /// frame of its capture time. Uncorrected, it drifts 360 ms.
    #[test]
    fn follows_a_device_for_an_hour() {
        for ppm in [-100.0, 100.0] {
            // Buffers delivered on time, or each late by up to a scheduler's
            // 50 ms. The first buffer anchors the timeline late by its own
            // delay, which the loop then removes, so a late source is judged
            // once that has settled.
            for (jitter, settled) in [(0.0, 0.0), (0.05, 60.0)] {
                let device = Device {
                    rate: 8_000,
                    ppm,
                    jitter,
                    stalls: Vec::new(),
                };
                let run = run(&device, 3600.0);
                let worst = run.worst(settled);
                assert_eq!(
                    (run.resyncs.len(), run.drops),
                    (0, 0),
                    "{ppm} ppm, {jitter} s"
                );
                assert!(worst < FRAME, "{ppm} ppm, {jitter} s late: {worst:.2} ms");
            }
        }
    }

    /// Every device within the bound settles within a frame over ten minutes.
    #[test]
    fn follows_every_device_within_the_bound() {
        for ppm in [-1000.0, -300.0, -12.0, 0.0, 50.0, 300.0, 1000.0] {
            let device = Device {
                rate: 8_000,
                ppm,
                jitter: 0.002,
                stalls: Vec::new(),
            };
            let run = run(&device, 600.0);
            assert_eq!((run.resyncs.len(), run.drops), (0, 0), "{ppm} ppm");
            let worst = run.worst(0.0);
            assert!(worst < FRAME, "{ppm} ppm: {worst:.2} ms");
        }
    }

    /// A host suspended for five seconds, which no capture gap reports,
    /// re-anchors once rather than slewing for hours.
    #[test]
    fn a_stall_re_anchors_once() {
        let device = Device {
            rate: 8_000,
            ppm: 300.0,
            jitter: 0.002,
            stalls: vec![(300.0, 5.0)],
        };
        let run = run(&device, 600.0);
        assert_eq!((run.resyncs.len(), run.drops), (1, 0));
        assert!(
            run.resyncs[0] < 307.0,
            "re-anchored at {} s",
            run.resyncs[0]
        );
        let worst = run.worst(run.resyncs[0]);
        assert!(worst < FRAME, "{worst:.2} ms after the stall");
    }

    /// Slipping keeps the signal: a buffer comes out within a few frames of
    /// its length, and the samples between the slips pass unchanged.
    #[test]
    fn slips_only_a_few_frames() {
        let mut follower = ClockFollower::new(48_000, 2).expect("valid");
        follower
            .slip
            .set_resample_ratio(1.0 + MAX_ADJUST, false)
            .expect("within the bound");
        let samples: Vec<f32> = (0..960).map(|index| index as f32).collect();
        let out = follower.slip(&samples).expect("slips");
        // 2000 ppm of 480 frames is about one frame.
        assert!((960..=964).contains(&out.len()), "{} samples", out.len());
        assert_eq!(out[..100], samples[..100]);
    }

    /// The PTS the encoder stamps follows the capture time of a drifting
    /// device through moq-audio's producer, not only in the follower's count.
    #[tokio::test]
    async fn the_published_track_follows_the_device() {
        let rate = 16_000;
        for (ppm, follow) in [(100.0, true), (-100.0, true), (100.0, false)] {
            let device = Device {
                rate,
                ppm,
                jitter: 0.002,
                stalls: Vec::new(),
            };
            let worst = publish(&device, 600.0, follow).await;
            if follow {
                assert!(worst < FRAME, "{ppm} ppm: {worst:.2} ms");
            } else {
                // Unfollowed, 100 ppm drifts 60 ms in ten minutes.
                assert!(worst > 50.0, "{ppm} ppm unfollowed: {worst:.2} ms");
            }
        }
    }

    /// Publishes `seconds` of `device` as PCM, through a [`ClockFollower`] if
    /// `follow`, and returns the worst error of a packet's PTS against the
    /// capture time of its first sample, in milliseconds.
    async fn publish(device: &Device, seconds: f64, follow: bool) -> f64 {
        let format = moq_ext_sources::AudioFormat {
            sample_rate: device.rate,
            layout: moq_audio::Layout::Mono,
        };
        let encoding = crate::AudioEncoding::pcm(format);
        let mut broadcast = moq_net::broadcast::Info::new().produce();
        let consumer = broadcast.consume();
        let catalog =
            moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default())
                .expect("a catalog");
        let input = moq_audio::encode::Input::new(device.rate, moq_audio::Layout::Mono);
        let mut producer = moq_audio::encode::Producer::new(
            &mut broadcast,
            catalog,
            input,
            &encoding.options("audio".into()),
        )
        .expect("a producer");
        let track = consumer
            .track("audio")
            .expect("the track")
            .subscribe(None)
            .await
            .expect("subscribed");
        let mut reader = moq_mux::container::Consumer::new(
            track,
            moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio),
        );
        let mut follower = ClockFollower::new(device.rate, 1).expect("valid");
        let packet = device.rate as u64 / 50;
        // The capture time of every frame written, as (frames written before it, host seconds).
        let (mut written, mut read, mut worst) = (0u64, 0u64, 0.0f64);
        let mut captures = std::collections::VecDeque::new();
        for buffer in device.buffers(seconds) {
            let (timestamp, samples) = if follow {
                let followed = follower
                    .follow(buffer.captured, &buffer.samples)
                    .expect("follows")
                    .expect("nothing dropped");
                assert!(!followed.reanchor);
                (followed.timestamp, followed.samples)
            } else {
                (buffer.captured, buffer.samples)
            };
            captures.push_back((written, buffer.at, samples.len() as u64));
            written += samples.len() as u64;
            let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            producer
                .write(&moq_audio::Frame::new(timestamp, data.into()))
                .expect("written");
            while written >= (read + 1) * packet {
                let frame = loop {
                    match reader.read().await.expect("readable").expect("open") {
                        moq_mux::container::Read::Frame { frame, .. } => break frame,
                        _ => continue,
                    }
                };
                // The capture time of the packet's first sample: the buffer
                // that holds it, plus its offset at the device's own rate.
                let first = read * packet;
                while captures
                    .front()
                    .is_some_and(|&(start, _, len)| start + len <= first)
                {
                    captures.pop_front();
                }
                let &(start, at, _) = captures.front().expect("written");
                let captured = at + (first - start) as f64 / f64::from(device.rate);
                let pts = frame.timestamp.as_micros().expect("scaled") as f64 / 1e6;
                // The first buffer's delivery delay is in the anchor until the loop removes it.
                if at > 60.0 {
                    worst = worst.max(((pts - captured) * 1e3).abs());
                }
                read += 1;
            }
        }
        worst
    }
}
