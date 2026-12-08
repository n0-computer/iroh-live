//! The real-time-safe push end of an audio source.
//!
//! An [`AudioRing`] writes into two preallocated lock-free SPSC rings: one of
//! samples, and one of packet headers that keep each push's length,
//! timestamp and sequence number. A drain thread empties both every
//! [`POLL`], joins the packets of one run into frames of at least
//! [`MIN_FRAME`], and fans the frames out as any PCM source does. Pushing
//! never allocates, locks, blocks, or makes a system call, so it can run on
//! an audio callback.
//!
//! The drain polls rather than being woken, which keeps the push free of
//! futexes, condition variables and wakers, all of which can leave the
//! callback for the kernel or a runtime's scheduler.

use std::{
    iter,
    time::{Duration, Instant},
};

use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer as _, Observer as _, Producer as _, RingBuffer, Split as _},
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::{AudioFormat, PcmFanout, PcmFrame};
use crate::audio;

/// Audio the ring holds before a push is refused.
///
/// The drain empties it every [`POLL`], or every [`IDLE_POLL`] while no
/// broadcast reads the source, so it fills only while the drain thread is
/// starved for this long.
pub(super) const CAPACITY: Duration = Duration::from_millis(640);

/// How often the drain thread empties the ring.
///
/// Bounds the latency the ring adds, together with [`MIN_FRAME`].
pub(super) const POLL: Duration = Duration::from_millis(5);

/// How often the drain thread empties the ring while no broadcast reads the source.
///
/// Well below [`CAPACITY`], so an unread ring never fills.
const IDLE_POLL: Duration = Duration::from_millis(100);

/// The shortest frame the drain sends, except before a gap or at the end.
///
/// Matches the 20 ms frames of a pushed source, so the fan-out's buffer of
/// frames holds as much audio as it does for one.
const MIN_FRAME: Duration = Duration::from_millis(20);

/// How far a packet's timestamp may stray from the end of the previous one.
///
/// Further off, the drain takes it as a jump in the application's timeline,
/// such as a stream paused and resumed, and marks a gap. Below it, callback
/// jitter in timestamps taken from a clock is ignored.
const MAX_JITTER: Duration = Duration::from_millis(20);

/// The fewest frames a packet is assumed to hold, which sizes the header ring.
///
/// Audio callbacks deliver 32 frames or more.
const MIN_PACKET: usize = 16;

/// Why [`AudioRing::push`] refused a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display)]
pub enum PushError {
    /// The ring has no room for the whole packet, which was dropped.
    ///
    /// The next packet that fits starts a new timeline at its timestamp, so
    /// the loss shows as a gap.
    #[display("the audio ring is full")]
    Full,
    /// The source is gone. A producer should stop pushing.
    #[display("the source has closed")]
    Closed,
}

impl std::error::Error for PushError {}

/// One push, as the drain finds it next to its samples.
#[derive(Debug, Clone, Copy)]
struct Header {
    /// Interleaved samples, a whole number of frames.
    samples: usize,
    timestamp: moq_net::Timestamp,
    /// Counts every push, refused ones included, so a refusal shows as a gap.
    sequence: u64,
}

/// The real-time-safe push end of an [`AudioSource`](crate::AudioSource).
///
/// [`AudioSource::ring`](crate::AudioSource::ring) returns one. Unlike a
/// [`FrameSender`](crate::FrameSender), it can push from an audio device's
/// callback: [`push`](Self::push) copies into a ring allocated and touched up
/// front, and never allocates, locks, or blocks. The ring holds 640 ms of
/// audio. A thread of the source drains it every 5 ms and sends frames of at
/// least 20 ms, which bounds the latency it adds.
///
/// The sample rate and layout are fixed for the ring's life. After a device
/// change, create a new ring and hand its source to the broadcast.
///
/// The source ends once the ring is dropped and the drain has taken what was
/// pushed. There is one ring per source, and it is not `Clone`.
#[derive(derive_more::Debug)]
pub struct AudioRing {
    #[debug(skip)]
    samples: HeapProd<f32>,
    #[debug(skip)]
    headers: HeapProd<Header>,
    channels: usize,
    sequence: u64,
}

impl AudioRing {
    /// Pushes one packet of interleaved samples.
    ///
    /// `timestamp` is when the first sample was captured or made, on a
    /// timeline of the application's that only moves forward, as for
    /// [`AudioSource::push`](crate::AudioSource::push). The broadcast anchors
    /// the first packet at its clock and keeps the spacing of later ones. A
    /// packet stamped more than 20 ms away from where the previous one ended,
    /// for example after the application paused its stream, starts a new
    /// timeline, so the pause stays in the timestamps. A timestamp from an
    /// [`Instant`](std::time::Instant) is
    /// `Timestamp::try_from(start.elapsed()).expect("in range")`.
    ///
    /// A packet goes in whole or not at all, so one longer than the ring's
    /// 640 ms is always refused. A trailing partial frame, fewer samples than
    /// the layout has channels, is dropped.
    ///
    /// # Errors
    ///
    /// Returns [`PushError::Full`] if the packet does not fit, and
    /// [`PushError::Closed`] once every handle to the source is gone and its
    /// drain thread has stopped.
    pub fn push(
        &mut self,
        samples: &[f32],
        timestamp: moq_net::Timestamp,
    ) -> Result<(), PushError> {
        if !self.headers.read_is_held() {
            return Err(PushError::Closed);
        }
        let samples = &samples[..samples.len() - samples.len() % self.channels];
        if samples.is_empty() {
            return Ok(());
        }
        let sequence = self.sequence;
        self.sequence += 1;
        // Only this end adds, so the room checked here cannot shrink before the push.
        if self.headers.is_full() || self.samples.vacant_len() < samples.len() {
            return Err(PushError::Full);
        }
        self.samples.push_slice(samples);
        // Pushed after its samples, so the drain finds them once it pops the header.
        let pushed = self.headers.try_push(Header {
            samples: samples.len(),
            timestamp,
            sequence,
        });
        debug_assert!(pushed.is_ok(), "the header ring had room");
        Ok(())
    }
}

/// The drain end of an [`AudioRing`].
#[derive(derive_more::Debug)]
pub(super) struct Drain {
    #[debug(skip)]
    samples: HeapCons<f32>,
    #[debug(skip)]
    headers: HeapCons<Header>,
    format: AudioFormat,
    channels: usize,
}

/// Returns a ring sized for [`CAPACITY`] of `format`, and its drain end.
pub(super) fn ring(format: AudioFormat) -> (AudioRing, Drain) {
    let channels = (format.layout.channels() as usize).max(1);
    let frames = (u128::from(format.sample_rate) * CAPACITY.as_millis()).div_ceil(1000) as usize;
    let (samples, samples_out) = prefaulted(frames.max(1) * channels, 0.0).split();
    let filler = Header {
        samples: 0,
        timestamp: moq_net::Timestamp::unscaled(0),
        sequence: 0,
    };
    let (headers, headers_out) = prefaulted(frames.div_ceil(MIN_PACKET).max(64), filler).split();
    (
        AudioRing {
            samples,
            headers,
            channels,
            sequence: 0,
        },
        Drain {
            samples: samples_out,
            headers: headers_out,
            format,
            channels,
        },
    )
}

/// Returns an empty ring of `capacity` whose memory has been written once.
///
/// A fresh ring's pages are mapped on their first write. Filling and
/// emptying it here takes those page faults off the real-time thread.
fn prefaulted<T: Copy>(capacity: usize, filler: T) -> HeapRb<T> {
    let mut ring = HeapRb::new(capacity);
    RingBuffer::push_iter(&mut ring, iter::repeat(filler));
    RingBuffer::clear(&mut ring);
    ring
}

/// The start of the frame the drain is gathering.
#[derive(Debug, Clone, Copy)]
struct Start {
    timestamp: moq_net::Timestamp,
    /// Whether audio was lost before the frame.
    gap: bool,
    /// When the drain took the frame's first packet.
    taken_at: Instant,
}

impl Drain {
    /// Drains the ring into `fanout` until the ring or the source is dropped.
    ///
    /// Packets that follow each other go out as frames of at least
    /// [`MIN_FRAME`], stamped with their first packet's timestamp. A frame
    /// after a refused packet, or whose timestamp jumps by more than
    /// [`MAX_JITTER`], is marked as a gap.
    pub(super) fn run(mut self, fanout: PcmFanout, stop: CancellationToken) {
        let min_samples = self.duration_to_samples(MIN_FRAME).max(1);
        let mut next_sequence = 0u64;
        let mut gathered: Vec<f32> = Vec::new();
        let mut start: Option<Start> = None;
        let mut gap = false;
        // Where the previous packet ended on the application's timeline.
        let mut expected: Option<Duration> = None;
        loop {
            // Read before draining, so a ring dropped meanwhile is drained to the end.
            let ended = !self.headers.write_is_held();
            while let Some(header) = self.headers.try_pop() {
                let refused = header.sequence - next_sequence;
                next_sequence = header.sequence + 1;
                if refused > 0 {
                    debug!(refused, "the audio ring was full and refused packets");
                    gap = true;
                }
                let at = Duration::try_from(header.timestamp).ok();
                if let (Some(at), Some(expected)) = (at, expected)
                    && at.abs_diff(expected) > MAX_JITTER
                {
                    debug!(?at, ?expected, "the audio ring's timestamps jumped");
                    gap = true;
                }
                expected = at.map(|at| at + self.samples_to_duration(header.samples));
                if gap {
                    flush(&fanout, &mut gathered, &mut start);
                }
                let from = gathered.len();
                gathered.resize(from + header.samples, 0.0);
                let popped = self.samples.pop_slice(&mut gathered[from..]);
                debug_assert_eq!(popped, header.samples, "samples go in before their header");
                start.get_or_insert_with(|| Start {
                    timestamp: header.timestamp,
                    gap: std::mem::take(&mut gap),
                    taken_at: Instant::now(),
                });
                if gathered.len() >= min_samples {
                    flush(&fanout, &mut gathered, &mut start);
                }
            }
            if ended || stop.is_cancelled() {
                flush(&fanout, &mut gathered, &mut start);
                break;
            }
            if fanout.receiver_count() == 0 {
                // No broadcast reads the source. A held partial frame would
                // only reach the next one late.
                gathered.clear();
                start = None;
                std::thread::sleep(IDLE_POLL);
            } else {
                std::thread::sleep(POLL);
            }
        }
        debug!("audio ring drained");
    }

    /// Returns the interleaved samples that last `duration`.
    fn duration_to_samples(&self, duration: Duration) -> usize {
        let frames = u128::from(self.format.sample_rate) * duration.as_micros() / 1_000_000;
        frames as usize * self.channels
    }

    /// Returns how long `samples` interleaved samples last.
    fn samples_to_duration(&self, samples: usize) -> Duration {
        let frames = (samples / self.channels) as u64;
        let micros = (frames * 1_000_000)
            .checked_div(u64::from(self.format.sample_rate))
            .unwrap_or(0);
        Duration::from_micros(micros)
    }
}

/// Sends the samples gathered since `start` as one frame.
fn flush(fanout: &PcmFanout, gathered: &mut Vec<f32>, start: &mut Option<Start>) {
    let Some(Start {
        timestamp,
        gap,
        taken_at,
    }) = start.take()
    else {
        return;
    };
    if fanout.receiver_count() == 0 {
        // No broadcast reads the source.
        gathered.clear();
        return;
    }
    let mut data = Vec::with_capacity(size_of_val(gathered.as_slice()));
    for sample in gathered.drain(..) {
        data.extend_from_slice(&sample.to_le_bytes());
    }
    let frame = audio::Frame::new(timestamp, data.into());
    // An error only means no broadcast is attached, and the frame is dropped.
    let _ = fanout.send(PcmFrame {
        frame,
        sent_at: taken_at,
        gap,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONO: AudioFormat = AudioFormat {
        sample_rate: 48_000,
        layout: audio::Layout::Mono,
    };

    fn at(micros: u64) -> moq_net::Timestamp {
        moq_net::Timestamp::from_micros(micros).expect("in range")
    }

    /// Runs `drain` on a thread into a fan-out, and returns a receiver of it.
    fn draining(
        drain: Drain,
    ) -> (
        tokio::sync::broadcast::Receiver<PcmFrame>,
        CancellationToken,
        std::thread::JoinHandle<()>,
    ) {
        let (fanout, frames) = tokio::sync::broadcast::channel(1000);
        let stop = CancellationToken::new();
        let thread = std::thread::spawn({
            let stop = stop.clone();
            move || drain.run(fanout, stop)
        });
        (frames, stop, thread)
    }

    /// Returns every frame until the fan-out closes.
    fn collect(mut frames: tokio::sync::broadcast::Receiver<PcmFrame>) -> Vec<PcmFrame> {
        let mut all = Vec::new();
        while let Ok(frame) = frames.blocking_recv() {
            all.push(frame);
        }
        all
    }

    fn samples_of(frame: &audio::Frame) -> Vec<f32> {
        frame
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(f32::from_le_bytes)
            .collect()
    }

    /// Packets come out in order, with their samples and the stamp of the first of a run.
    #[test]
    fn packets_arrive_in_order_with_their_stamps() {
        let (mut ring, drain) = ring(MONO);
        // Pushed before the drain runs, so they join into one frame.
        for index in 0..10u16 {
            let samples = [f32::from(index); 48];
            ring.push(&samples, at(u64::from(index) * 1_000))
                .expect("room");
        }
        let (frames, _stop, thread) = draining(drain);
        drop(ring);
        let frames = collect(frames);
        thread.join().expect("the drain exits");
        let samples: Vec<f32> = frames.iter().flat_map(|f| samples_of(&f.frame)).collect();
        let expected: Vec<f32> = (0..10u16).flat_map(|i| [f32::from(i); 48]).collect();
        assert_eq!(samples, expected);
        assert_eq!(frames[0].frame.timestamp, at(0));
        assert!(frames.iter().all(|frame| !frame.gap));
    }

    /// A full ring refuses whole packets, and the next packet it takes starts a gap.
    #[test]
    fn a_full_ring_refuses_whole_packets_and_shows_the_gap() {
        let (mut ring, drain) = ring(MONO);
        // 640 ms in 20 ms packets fills the ring exactly.
        let packet = [0.5f32; 960];
        for index in 0..32 {
            ring.push(&packet, at(index * 20_000)).expect("room");
        }
        assert_eq!(ring.push(&packet, at(32 * 20_000)), Err(PushError::Full));
        assert_eq!(
            ring.push(&[0.5; 1], at(33 * 20_000)),
            Err(PushError::Full),
            "a packet goes in whole or not at all"
        );
        let (frames, _stop, thread) = draining(drain);
        // Waits for the drain to make room.
        while ring.push(&packet, at(34 * 20_000)) == Err(PushError::Full) {
            std::thread::sleep(POLL);
        }
        drop(ring);
        let frames = collect(frames);
        thread.join().expect("the drain exits");
        let total: usize = frames.iter().map(|f| samples_of(&f.frame).len()).sum();
        assert_eq!(total, 33 * 960, "every accepted sample arrives");
        let after = frames.last().expect("the last packet");
        assert!(after.gap, "the packet after the refusals starts a gap");
        assert_eq!(after.frame.timestamp, at(34 * 20_000));
        assert!(frames[..frames.len() - 1].iter().all(|frame| !frame.gap));
    }

    /// A timestamp that jumps past the end of the previous packet starts a gap.
    #[test]
    fn a_timestamp_jump_starts_a_gap() {
        let (mut ring, drain) = ring(MONO);
        ring.push(&[0.0; 480], at(0)).expect("room");
        ring.push(&[1.0; 480], at(50_000)).expect("room");
        ring.push(&[2.0; 480], at(60_000)).expect("room");
        drop(ring);
        let (frames, _stop, thread) = draining(drain);
        let frames = collect(frames);
        thread.join().expect("the drain exits");
        assert_eq!(frames.len(), 2);
        assert!(!frames[0].gap);
        assert!(frames[1].gap);
        assert_eq!(frames[1].frame.timestamp, at(50_000));
        assert_eq!(samples_of(&frames[1].frame).len(), 960);
    }

    /// Small packets with jittery stamps join into 20 ms frames without a gap.
    #[test]
    fn jittery_packets_join_into_20_ms_frames() {
        let (mut ring, drain) = ring(MONO);
        for index in 0..10u64 {
            let jitter = if index % 2 == 0 { 2_000 } else { 0 };
            ring.push(&[0.0; 240], at(index * 5_000 + jitter))
                .expect("room");
        }
        drop(ring);
        let (frames, _stop, thread) = draining(drain);
        let frames = collect(frames);
        thread.join().expect("the drain exits");
        let lengths: Vec<usize> = frames.iter().map(|f| samples_of(&f.frame).len()).collect();
        assert_eq!(lengths, [960, 960, 480]);
        assert!(frames.iter().all(|frame| !frame.gap));
    }

    /// A trailing partial frame is dropped.
    #[test]
    fn a_partial_frame_is_dropped() {
        let stereo = AudioFormat {
            sample_rate: 48_000,
            layout: audio::Layout::Stereo,
        };
        let (mut ring, drain) = ring(stereo);
        ring.push(&[0.25; 5], at(0)).expect("room");
        drop(ring);
        let (frames, _stop, thread) = draining(drain);
        let frames = collect(frames);
        thread.join().expect("the drain exits");
        assert_eq!(samples_of(&frames[0].frame).len(), 4);
    }

    /// Once the drain stops, the ring refuses pushes as closed.
    #[test]
    fn a_stopped_drain_closes_the_ring() {
        let (mut ring, drain) = ring(MONO);
        let (_frames, stop, thread) = draining(drain);
        ring.push(&[0.0; 48], at(0)).expect("the drain runs");
        stop.cancel();
        thread.join().expect("the drain exits");
        assert_eq!(ring.push(&[0.0; 48], at(0)), Err(PushError::Closed));
    }
}
