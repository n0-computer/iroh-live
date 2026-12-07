//! The real-time-safe push end of an audio source.
//!
//! An [`AudioRing`] writes into two preallocated lock-free SPSC rings: one of
//! samples, and one of packet headers that keep each push's length,
//! timestamp, discontinuity and sequence number. A drain thread empties both
//! every [`POLL`], joins the packets of one run into a frame, and fans the
//! frames out as any PCM source does. Pushing never allocates, locks,
//! blocks, or makes a system call, so it can run on an audio callback.
//!
//! The drain polls rather than being woken, because every way to wake a
//! thread or a task from the callback (a futex, a condition variable, a
//! waker) leaves the callback for the kernel or a runtime's scheduler.

use std::time::Duration;

use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer as _, Observer as _, Producer as _, Split as _},
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::{AudioFormat, PcmFanout, PcmFrame};
use crate::audio;

/// Audio the ring holds before a push is refused.
///
/// The drain empties it every [`POLL`], so it fills only while the drain
/// thread is starved for this long.
pub(super) const CAPACITY: Duration = Duration::from_millis(640);

/// How often the drain thread empties the ring.
///
/// Bounds the latency the ring adds, and is a quarter of the 20 ms an Opus
/// packet holds.
pub(super) const POLL: Duration = Duration::from_millis(5);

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
    discontinuity: bool,
    /// Counts every push, refused ones included, so a refusal shows as a gap.
    sequence: u64,
}

/// The real-time-safe push end of an [`AudioSource`](crate::AudioSource).
///
/// [`AudioSource::ring`](crate::AudioSource::ring) returns one. Unlike a
/// [`FrameSender`](crate::FrameSender), it can push from an audio device's
/// callback: [`push`](Self::push) copies into a ring allocated up front, and
/// never allocates, locks, or blocks. The ring holds 640 ms of audio. A
/// thread of the source drains it every 5 ms, which bounds the latency it
/// adds.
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
    /// the first packet at its clock and keeps the spacing of later ones. The
    /// encoder stamps by sample count between gaps, so a timestamp is read at
    /// the first packet, after a refused one, and where `discontinuity` is
    /// set. Set `discontinuity` where the samples do not follow the previous
    /// packet's, for example after the application skipped audio. A
    /// timestamp from an [`Instant`](std::time::Instant) is
    /// `Timestamp::from_micros(start.elapsed().as_micros() as u64)`.
    ///
    /// A packet goes in whole or not at all. A trailing partial frame, fewer
    /// samples than the layout has channels, is dropped. An empty packet only
    /// marks its `discontinuity`.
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
        discontinuity: bool,
    ) -> Result<(), PushError> {
        if !self.headers.read_is_held() {
            return Err(PushError::Closed);
        }
        let sequence = self.sequence;
        self.sequence += 1;
        let samples = &samples[..samples.len() - samples.len() % self.channels];
        // Only this end adds, so the room checked here cannot shrink before the push.
        if self.headers.is_full() || self.samples.vacant_len() < samples.len() {
            return Err(PushError::Full);
        }
        self.samples.push_slice(samples);
        // Pushed after its samples, so the drain finds them once it pops the header.
        let _ = self.headers.try_push(Header {
            samples: samples.len(),
            timestamp,
            discontinuity,
            sequence,
        });
        Ok(())
    }

    /// Reports whether the source is gone.
    ///
    /// Real-time safe, as [`push`](Self::push) is.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        !self.headers.read_is_held()
    }
}

/// The drain end of an [`AudioRing`].
#[derive(derive_more::Debug)]
pub(super) struct Drain {
    #[debug(skip)]
    samples: HeapCons<f32>,
    #[debug(skip)]
    headers: HeapCons<Header>,
}

/// Returns a ring sized for [`CAPACITY`] of `format`, and its drain end.
pub(super) fn ring(format: AudioFormat) -> (AudioRing, Drain) {
    let channels = (format.layout.channels() as usize).max(1);
    let frames = (u128::from(format.sample_rate) * CAPACITY.as_millis()).div_ceil(1000) as usize;
    let (samples, samples_out) = HeapRb::new(frames.max(1) * channels).split();
    let (headers, headers_out) = HeapRb::new(frames.div_ceil(MIN_PACKET).max(64)).split();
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
        },
    )
}

impl Drain {
    /// Drains the ring into `fanout` every [`POLL`] until the ring or the source is dropped.
    ///
    /// Packets that follow each other go out as one frame, stamped with the
    /// first one's timestamp. A frame after a refused packet or a declared
    /// discontinuity is marked as a gap.
    pub(super) fn run(mut self, fanout: PcmFanout, stop: CancellationToken) {
        let mut next_sequence = 0u64;
        let mut gathered: Vec<f32> = Vec::new();
        let mut start: Option<(moq_net::Timestamp, bool)> = None;
        let mut gap = false;
        loop {
            // Read before draining, so a ring dropped meanwhile is drained to the end.
            let ended = !self.headers.write_is_held();
            while let Some(header) = self.headers.try_pop() {
                let refused = header.sequence - next_sequence;
                next_sequence = header.sequence + 1;
                if refused > 0 {
                    debug!(refused, "the audio ring was full and refused packets");
                }
                if refused > 0 || header.discontinuity {
                    flush(&fanout, &mut gathered, &mut start);
                    gap = true;
                }
                if header.samples == 0 {
                    continue;
                }
                let at = gathered.len();
                gathered.resize(at + header.samples, 0.0);
                let popped = self.samples.pop_slice(&mut gathered[at..]);
                debug_assert_eq!(popped, header.samples, "samples go in before their header");
                if start.is_none() {
                    start = Some((header.timestamp, std::mem::take(&mut gap)));
                }
            }
            flush(&fanout, &mut gathered, &mut start);
            if ended || stop.is_cancelled() {
                break;
            }
            std::thread::sleep(POLL);
        }
        debug!("audio ring drained");
    }
}

/// Sends the samples gathered since `start` as one frame.
fn flush(
    fanout: &PcmFanout,
    gathered: &mut Vec<f32>,
    start: &mut Option<(moq_net::Timestamp, bool)>,
) {
    let Some((timestamp, gap)) = start.take() else {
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
        sent_at: std::time::Instant::now(),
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
            ring.push(&samples, at(u64::from(index) * 1_000), false)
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
            ring.push(&packet, at(index * 20_000), false).expect("room");
        }
        assert_eq!(
            ring.push(&packet, at(32 * 20_000), false),
            Err(PushError::Full)
        );
        assert_eq!(
            ring.push(&[0.5; 1], at(33 * 20_000), false),
            Err(PushError::Full),
            "a packet goes in whole or not at all"
        );
        let (frames, _stop, thread) = draining(drain);
        // Waits for the drain to make room.
        while ring.push(&packet, at(34 * 20_000), false) == Err(PushError::Full) {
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

    /// A declared discontinuity starts a new frame marked as a gap.
    #[test]
    fn a_discontinuity_starts_a_gap() {
        let (mut ring, drain) = ring(MONO);
        ring.push(&[0.0; 480], at(0), false).expect("room");
        ring.push(&[], at(0), true).expect("room");
        ring.push(&[1.0; 480], at(50_000), false).expect("room");
        ring.push(&[2.0; 480], at(60_000), false).expect("room");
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

    /// A trailing partial frame is dropped.
    #[test]
    fn a_partial_frame_is_dropped() {
        let stereo = AudioFormat {
            sample_rate: 48_000,
            layout: audio::Layout::Stereo,
        };
        let (mut ring, drain) = ring(stereo);
        ring.push(&[0.25; 5], at(0), false).expect("room");
        drop(ring);
        let (frames, _stop, thread) = draining(drain);
        let frames = collect(frames);
        thread.join().expect("the drain exits");
        assert_eq!(samples_of(&frames[0].frame).len(), 4);
    }

    /// Once the drain stops, the ring reports the source closed.
    #[test]
    fn a_stopped_drain_closes_the_ring() {
        let (mut ring, drain) = ring(MONO);
        let (_frames, stop, thread) = draining(drain);
        assert!(!ring.is_closed());
        stop.cancel();
        thread.join().expect("the drain exits");
        assert!(ring.is_closed());
        assert_eq!(ring.push(&[0.0; 48], at(0), false), Err(PushError::Closed));
    }
}
