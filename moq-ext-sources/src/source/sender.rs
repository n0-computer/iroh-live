//! The push end of a source, and the demand a source reports back to it.

use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{SourceClosed, audio, frames::FrameSlot, video};

/// Whether anything currently wants a source's frames.
///
/// Every running encoder holds a [`DemandGuard`], and so does every handle
/// from [`VideoSource::frames`](crate::VideoSource::frames). The source is
/// wanted while any guard lives.
#[derive(Debug, Clone, Default)]
pub(crate) struct Demand {
    count: Arc<Mutex<usize>>,
    wanted: watch::Sender<bool>,
}

impl Demand {
    /// Registers one consumer that wants frames, for as long as the guard lives.
    pub(crate) fn acquire(&self) -> DemandGuard {
        let mut count = self.count.lock().expect("poisoned");
        *count += 1;
        self.wanted
            .send_if_modified(|wanted| !std::mem::replace(wanted, true));
        DemandGuard {
            demand: self.clone(),
        }
    }

    /// Returns a receiver that reports whether anything wants frames.
    #[must_use]
    pub(crate) fn watch(&self) -> watch::Receiver<bool> {
        self.wanted.subscribe()
    }
}

/// A guard that counts as demand for a source's frames until it is dropped.
///
/// [`VideoSource::want`](crate::VideoSource::want) returns one.
#[derive(Debug)]
#[must_use = "the demand ends when the guard is dropped"]
pub struct DemandGuard {
    demand: Demand,
}

impl Drop for DemandGuard {
    fn drop(&mut self) {
        let mut count = self.demand.count.lock().expect("poisoned");
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.demand.wanted.send_replace(false);
        }
    }
}

/// Where pushed frames go.
///
/// Video goes to a latest-wins slot, PCM to a bounded fan-out.
pub(super) trait Sink<T>: Send + Sync + 'static {
    /// Hands one frame on without blocking.
    fn deliver(&self, frame: T);

    /// Asks for a keyframe at the next frame delivered.
    fn request_keyframe(&self) {}
}

impl Sink<video::Frame> for FrameSlot {
    fn deliver(&self, frame: video::Frame) {
        self.send(Arc::new(frame));
    }

    fn request_keyframe(&self) {
        Self::request_keyframe(self);
    }
}

/// A PCM frame in a [`PcmFanout`], with the instant it entered the source.
#[derive(Debug, Clone)]
pub struct PcmFrame {
    /// The samples and their timestamp.
    pub frame: audio::Frame,
    /// When the producer pushed the frame into its sender.
    pub sent_at: Instant,
    /// Whether the source lost audio between the previous frame and this one.
    ///
    /// An encoder starts its timeline again at this frame's timestamp, so the
    /// lost time stays in the timestamps.
    pub gap: bool,
}

impl std::ops::Deref for PcmFrame {
    type Target = audio::Frame;

    fn deref(&self) -> &audio::Frame {
        &self.frame
    }
}

/// The fan-out a PCM source writes into.
///
/// Every attached broadcast reads it through its own receiver.
pub type PcmFanout = tokio::sync::broadcast::Sender<PcmFrame>;

/// A [`PcmFanout`] that does not keep the source alive.
pub type WeakPcmFanout = tokio::sync::broadcast::WeakSender<PcmFrame>;

impl Sink<audio::Frame> for PcmFanout {
    fn deliver(&self, frame: audio::Frame) {
        // An error only means no broadcast is attached, and the frame is
        // dropped.
        let _ = self.send(PcmFrame {
            frame,
            sent_at: Instant::now(),
            gap: false,
        });
    }
}

/// The push end of a source.
///
/// [`VideoSource::push`](crate::VideoSource::push) and
/// [`AudioSource::push`](crate::AudioSource::push) return one, and
/// [`VideoSource::spawn`](crate::VideoSource::spawn) hands one to its closure.
/// Pushing never blocks. A video frame replaces a pending one. PCM beyond the
/// buffer drops the oldest frames, and the broadcast reading it counts them in
/// its stats.
///
/// The source ends when every sender is dropped. Cheap to clone.
#[derive(derive_more::Debug)]
pub struct FrameSender<T> {
    #[debug(skip)]
    sink: Arc<dyn Sink<T>>,
    /// Cancelled once the source is gone.
    closed: CancellationToken,
    demand: Demand,
}

impl<T> Clone for FrameSender<T> {
    fn clone(&self) -> Self {
        Self {
            sink: self.sink.clone(),
            closed: self.closed.clone(),
            demand: self.demand.clone(),
        }
    }
}

impl<T: 'static> FrameSender<T> {
    pub(super) fn new(sink: Arc<dyn Sink<T>>, closed: CancellationToken, demand: Demand) -> Self {
        Self {
            sink,
            closed,
            demand,
        }
    }

    /// Pushes one frame.
    ///
    /// # Errors
    ///
    /// Returns [`SourceClosed`] once every handle to the source has been dropped.
    /// A producing loop should stop then.
    pub fn push(&self, frame: T) -> Result<(), SourceClosed> {
        if self.closed.is_cancelled() {
            return Err(SourceClosed);
        }
        self.sink.deliver(frame);
        Ok(())
    }

    /// Returns whether any broadcast wants frames.
    ///
    /// It is true while a broadcast this source feeds encodes it, which for
    /// video means while somebody watches. A video source is also wanted
    /// while a handle from [`VideoSource::frames`](crate::VideoSource::frames)
    /// lives. A camera the application drives itself can idle while it is
    /// false.
    #[must_use]
    pub fn demand(&self) -> watch::Receiver<bool> {
        self.demand.watch()
    }

    /// Reports whether the source is gone.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
    }

    /// Waits until the source is gone.
    ///
    /// Cancellation safe.
    pub async fn closed(&self) {
        self.closed.cancelled().await;
    }
}

impl FrameSender<video::Frame> {
    /// Asks every encoder of the source for a keyframe at the next frame pushed.
    ///
    /// Each rendition's encoder cuts on the first frame it encodes after the
    /// request, which is the next frame pushed or a newer one if the encoder
    /// skipped it. Several requests before one frame cut once. A source
    /// derived from this one, such as
    /// [`VideoSource::scaled`](crate::VideoSource::scaled), passes the
    /// request on.
    ///
    /// Whether the encoder's keyframe interval restarts at a requested
    /// keyframe depends on the backend; a producer that places every keyframe
    /// itself sets a `join` longer than the spacing of its requests. A backend
    /// that cannot cut ignores the request, and so does a source that nothing
    /// encodes.
    pub fn request_keyframe(&self) {
        self.sink.request_keyframe();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demand_follows_the_guards() {
        let demand = Demand::default();
        let wanted = demand.watch();
        assert!(!*wanted.borrow());
        let first = demand.acquire();
        let second = demand.acquire();
        assert!(*wanted.borrow());
        drop(first);
        assert!(*wanted.borrow(), "one consumer still wants frames");
        drop(second);
        assert!(!*wanted.borrow());
    }

    /// A video sender's request reaches the reader with the next frame pushed.
    #[test]
    fn a_keyframe_request_marks_the_next_frame() {
        let slot = FrameSlot::new();
        let mut frames = slot.frames();
        let sender: FrameSender<video::Frame> =
            FrameSender::new(Arc::new(slot), CancellationToken::new(), Demand::default());
        let size = video::Size::new(2, 2);
        let frame = |micros| {
            let surface = video::Surface::rgba(&[0; 16], size).expect("2x2");
            video::Frame::new(
                moq_net::Timestamp::from_micros(micros).expect("in range"),
                surface,
            )
        };
        sender.push(frame(0)).expect("open");
        frames.try_next().expect("a frame");
        assert!(!frames.keyframe_requested());
        sender.request_keyframe();
        sender.push(frame(1)).expect("open");
        frames.try_next().expect("a frame");
        assert!(frames.keyframe_requested());
    }

    #[test]
    fn a_sender_to_a_gone_source_is_closed() {
        let slot = FrameSlot::new();
        let closed = CancellationToken::new();
        let sender: FrameSender<video::Frame> =
            FrameSender::new(Arc::new(slot), closed.clone(), Demand::default());
        assert!(!sender.is_closed());
        closed.cancel();
        let size = video::Size::new(2, 2);
        let surface = video::Surface::rgba(&[0; 16], size).expect("2x2");
        let frame = video::Frame::new(moq_net::Timestamp::from_micros(0).expect("0"), surface);
        assert_eq!(sender.push(frame), Err(SourceClosed));
    }
}
