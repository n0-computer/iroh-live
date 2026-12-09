//! Latest-frame-wins video frames, with a cursor per handle.
//!
//! Players and sources both hand out this type, and every renderer reads it.
//! It wraps a `tokio::sync::watch` channel. The producer overwrites one value,
//! so a reader that falls behind skips to the newest picture instead of
//! draining a backlog. Each frame keeps the instant it was sent, which a
//! reader gets from [`VideoFrames::sent_at`].
//!
//! A frame also carries how many keyframes its producer had asked for when it
//! was sent. The count only grows, so a request survives the frames a reader
//! skips: the next frame the reader gets reports it through
//! [`VideoFrames::keyframe_requested`].

use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::watch;

use crate::{DemandGuard, Error, video};

/// The value of a slot: the current frame, if any, and the keyframe requests made before it.
#[derive(Clone, Default)]
struct Sent {
    /// The current frame and the instant it was sent.
    frame: Option<(Arc<video::Frame>, Instant)>,
    /// The keyframe requests made before the last frame sent, kept when the frame is cleared.
    keyframes: u64,
    /// How many frames were sent so far, kept when the frame is cleared.
    count: u64,
}

/// The producing end of a frame stream.
///
/// Dropping the last clone ends the stream: every reader's
/// [`next`](VideoFrames::next) returns the last frame, then `None`.
#[derive(derive_more::Debug, Clone)]
pub struct FrameSlot {
    #[debug(skip)]
    tx: watch::Sender<Sent>,
    failure: Arc<OnceLock<Arc<Error>>>,
    /// How many keyframes the producer asked for, stamped on each frame sent.
    keyframes: Arc<AtomicU64>,
}

impl Default for FrameSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameSlot {
    /// Creates an empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self {
            tx: watch::Sender::new(Sent::default()),
            failure: Default::default(),
            keyframes: Default::default(),
        }
    }

    /// Replaces the current frame, waking every reader.
    ///
    /// Stamps the frame with the current instant, for [`VideoFrames::sent_at`].
    pub fn send(&self, frame: Arc<video::Frame>) {
        self.send_at(frame, Instant::now());
    }

    /// Replaces the current frame with one sent at `at`, for a stream that forwards another.
    pub(crate) fn send_at(&self, frame: Arc<video::Frame>, at: Instant) {
        let keyframes = self.keyframes.load(Ordering::Relaxed);
        let mut replaced = None;
        self.tx.send_modify(|sent| {
            replaced = sent.frame.replace((frame, at));
            sent.keyframes = keyframes;
            sent.count += 1;
        });
        // Dropped after the write lock is released: freeing the last
        // reference to a frame nobody read can return its buffer to a pool.
        drop(replaced);
    }

    /// Asks for a keyframe at the next frame sent, which every reader reports once.
    ///
    /// See [`VideoFrames::keyframe_requested`].
    pub(crate) fn request_keyframe(&self) {
        self.keyframes.fetch_add(1, Ordering::Relaxed);
    }

    /// Drops the current frame, so no reader gets it from now on.
    ///
    /// A reader waiting in [`next`](VideoFrames::next) keeps waiting for the
    /// next frame sent.
    ///
    /// Keeps the keyframe requests of the last frame, so a reader that opens
    /// afterwards does not report a request made before that frame.
    pub(crate) fn clear(&self) {
        self.tx.send_modify(|sent| sent.frame = None);
    }

    /// Records why the stream is about to end, for [`FrameReader::failure`].
    ///
    /// The first failure wins.
    pub(crate) fn fail(&self, failure: Arc<Error>) {
        let _ = self.failure.set(failure);
    }

    /// Returns a reader starting at the current frame.
    #[must_use]
    pub fn frames(&self) -> VideoFrames {
        VideoFrames::new(self.tx.subscribe())
    }

    /// Returns a handle that reads the slot without keeping it open.
    pub(crate) fn reader(&self) -> FrameReader {
        FrameReader {
            rx: self.tx.subscribe(),
            failure: self.failure.clone(),
        }
    }
}

/// A reader of a slot that does not hold it open.
///
/// A source keeps this, so its stream ends when the frames stop even while
/// handles to the source remain.
#[derive(derive_more::Debug, Clone)]
pub(crate) struct FrameReader {
    #[debug(skip)]
    rx: watch::Receiver<Sent>,
    failure: Arc<OnceLock<Arc<Error>>>,
}

impl FrameReader {
    /// Returns a reader starting at the current frame.
    pub(crate) fn frames(&self) -> VideoFrames {
        VideoFrames::new(self.rx.clone())
    }

    /// Returns why the stream ended, if it failed.
    pub(crate) fn failure(&self) -> Option<Arc<Error>> {
        self.failure.get().cloned()
    }
}

/// Latest-frame-wins video frames.
///
/// [`VideoSource::frames`](crate::VideoSource::frames) returns it for a local
/// preview, and a player returns it for playback. Each clone keeps its own
/// cursor. A frame comes as an `Arc` because upstream frames are not `Clone`:
/// a GPU surface is shared, not copied.
///
/// On a fresh handle, the first [`next`](Self::next) returns at once if a
/// picture is already there.
///
/// A handle from [`VideoSource::frames`](crate::VideoSource::frames) wants
/// the source's frames until it and every clone of it are dropped.
#[derive(derive_more::Debug, Clone)]
pub struct VideoFrames {
    #[debug(skip)]
    rx: watch::Receiver<Sent>,
    /// When the frame this handle last returned was sent.
    sent_at: Option<Instant>,
    /// The keyframe requests made before the frame this handle last returned.
    keyframes: u64,
    /// Whether that frame is the first this handle returned after a new request.
    keyframe_requested: bool,
    /// The number of that frame in the stream, counted from 1.
    ///
    /// Before the first frame, the number of the frame before the one the
    /// handle starts at.
    count: u64,
    /// How many frames were replaced before this handle read them, just before that frame.
    coalesced: u64,
    /// The demand this handle and its clones hold on their source, if any.
    demand: Option<Arc<DemandGuard>>,
}

impl VideoFrames {
    /// Creates a handle whose first [`next`](Self::next) returns the current frame.
    ///
    /// Requests made before the current frame was sent are not reported.
    fn new(mut rx: watch::Receiver<Sent>) -> Self {
        rx.mark_changed();
        let (keyframes, count) = {
            let sent = rx.borrow();
            // The handle starts at the current frame, if there is one.
            let current = u64::from(sent.frame.is_some());
            (sent.keyframes, sent.count - current)
        };
        Self {
            rx,
            sent_at: None,
            keyframes,
            keyframe_requested: false,
            count,
            coalesced: 0,
            demand: None,
        }
    }

    /// Records the instant, the keyframe requests and the number of the frame this handle returns.
    fn returned(&mut self, at: Instant, keyframes: u64, count: u64) {
        self.coalesced = count.saturating_sub(self.count + 1);
        self.count = count;
        self.sent_at = Some(at);
        self.keyframe_requested = keyframes > self.keyframes;
        self.keyframes = self.keyframes.max(keyframes);
    }

    /// Holds `demand` for as long as this handle or a clone of it lives.
    pub(crate) fn wanting(mut self, demand: DemandGuard) -> Self {
        self.demand = Some(Arc::new(demand));
        self
    }

    /// Returns the newest frame, seen or not, without moving the cursor.
    ///
    /// For render loops that redraw every vsync.
    #[must_use]
    pub fn current(&self) -> Option<Arc<video::Frame>> {
        self.rx
            .borrow()
            .frame
            .as_ref()
            .map(|(frame, _)| frame.clone())
    }

    /// Waits for a frame newer than the last this handle returned.
    ///
    /// Frames that arrive faster than the handle reads them coalesce: only the
    /// newest is returned. Returns `None` once the producer is gone and this
    /// handle has seen its last frame.
    ///
    /// Cancellation safe.
    pub async fn next(&mut self) -> Option<Arc<video::Frame>> {
        loop {
            self.rx.changed().await.ok()?;
            let sent = self.rx.borrow_and_update().clone();
            if let Some((frame, at)) = sent.frame {
                self.returned(at, sent.keyframes, sent.count);
                return Some(frame);
            }
        }
    }

    /// Returns a newer frame without waiting, if there is one.
    ///
    /// For a render loop that draws only when the picture changed.
    #[must_use]
    pub fn try_next(&mut self) -> Option<Arc<video::Frame>> {
        let sent = self.rx.borrow_and_update();
        if !sent.has_changed() {
            return None;
        }
        let (frame, at) = sent.frame.clone()?;
        let (keyframes, count) = (sent.keyframes, sent.count);
        drop(sent);
        self.returned(at, keyframes, count);
        Some(frame)
    }

    /// Waits until `at` and returns the newest frame then, with the instant it entered the stream.
    ///
    /// For a reader that samples the stream on a schedule of its own, such as
    /// a sender with fixed slots. The frame comes with its own instant, the
    /// one [`sent_at`](Self::sent_at) reports, so the two cannot belong to
    /// different frames. A frame newer than the last this handle returned
    /// moves the cursor, as [`next`](Self::next) does. If nothing newer was
    /// sent, the last frame comes again, so a slow source repeats its
    /// picture. A repeat keeps its media timestamp and its instant, so a
    /// caller that encodes it restamps it, and can tell a repeat by its
    /// unchanged instant. If no frame has been sent by `at`, or the source
    /// was cleared, as on a device switch, it waits for the next frame.
    ///
    /// Returns `None` once the producer is gone and this handle has seen its
    /// last frame.
    ///
    /// Wakes a fraction of a millisecond after `at`, not on tokio's
    /// millisecond timer ticks: the tokio timer sleeps until shortly before
    /// `at`, and a blocking-pool thread sleeps the rest. Returns at once if
    /// `at` has passed.
    ///
    /// Cancellation safe.
    pub async fn newest_at(&mut self, at: Instant) -> Option<(Arc<video::Frame>, Instant)> {
        sleep_until_precise(at).await;
        {
            let sent = self.rx.borrow_and_update();
            if let Some((frame, sent_at)) = sent.frame.clone() {
                let new = sent.has_changed();
                let (keyframes, count) = (sent.keyframes, sent.count);
                drop(sent);
                if !new && self.rx.has_changed().is_err() {
                    // The producer is gone and this handle returned its last frame.
                    return None;
                }
                // A repeat has the same requests and number, so this clears
                // the flag and counts no coalesced frame.
                self.returned(sent_at, keyframes, count);
                return Some((frame, sent_at));
            }
        }
        let frame = self.next().await?;
        Some((frame, self.sent_at?))
    }

    /// Returns when the last frame this handle returned entered the stream.
    ///
    /// That frame is the one [`next`](Self::next), [`try_next`](Self::try_next)
    /// or [`newest_at`](Self::newest_at) returned last. For a source, that is
    /// when the application pushed the frame or the capture thread handed it
    /// over, before any encoder saw it. For a player, it is when the picture
    /// was presented. Returns `None` before the first frame.
    #[must_use]
    pub fn sent_at(&self) -> Option<Instant> {
        self.sent_at
    }

    /// Returns how many frames were replaced unread before the last frame this handle returned.
    ///
    /// Frames sent faster than this handle reads them coalesce, and only the
    /// newest is returned. This counts the ones in between, since the frame
    /// returned before. For the first frame a handle returns, it counts the
    /// frames replaced since the frame the handle started at, or since the
    /// handle was made if there was none.
    #[must_use]
    pub fn coalesced(&self) -> u64 {
        self.coalesced
    }

    /// Returns whether the producer asked for a keyframe at the last frame this handle returned.
    ///
    /// Meant for encoders. Returns true for the first frame the handle returned
    /// after a call to
    /// [`FrameSender::request_keyframe`](crate::FrameSender::request_keyframe),
    /// even if the frame the request preceded was skipped. Each handle reports
    /// a request once, independently of its clones and of other handles.
    #[must_use]
    pub fn keyframe_requested(&self) -> bool {
        self.keyframe_requested
    }

    /// Waits until the producer is gone.
    ///
    /// Cancellation safe.
    pub async fn closed(&self) {
        let mut rx = self.rx.clone();
        while rx.changed().await.is_ok() {}
    }
}

/// How long before a deadline [`sleep_until_precise`] hands over from the tokio timer to a thread sleep.
///
/// The tokio timer wakes up to two milliseconds late, so its wake falls
/// before the deadline.
const TIMER_SLACK: Duration = Duration::from_millis(2);

/// Sleeps until `deadline` with a thread's precision, and returns at once if it has passed.
///
/// `tokio::time::sleep_until` wakes up to two milliseconds late, on average
/// one: the timer rounds the deadline up to the next whole millisecond of its
/// clock, and the driver parks for whole milliseconds counted from a now it
/// rounds down. A deadline that has just passed still waits for the next
/// tick. So this sleeps on the tokio timer until [`TIMER_SLACK`] before the
/// deadline, then sleeps the rest, at most that slack, on a blocking-pool
/// thread. The OS wakes that thread within tens of microseconds, and the
/// handoff back to the task adds about as much again. No runtime worker
/// blocks or spins.
///
/// Under a paused tokio clock the thread sleep does not move the clock, so a
/// last timer sleep takes it to the deadline.
///
/// Cancellation safe: a dropped sleep leaves the blocking thread to finish
/// its short sleep alone.
async fn sleep_until_precise(deadline: Instant) {
    let deadline = tokio::time::Instant::from_std(deadline);
    let now = tokio::time::Instant::now();
    if deadline <= now {
        return;
    }
    if let Some(coarse) = deadline.checked_sub(TIMER_SLACK)
        && coarse > now
    {
        tokio::time::sleep_until(coarse).await;
    }
    let rest = deadline.saturating_duration_since(tokio::time::Instant::now());
    if !rest.is_zero() {
        // Fails only when the runtime shuts down, which ends the wait anyway.
        tokio::task::spawn_blocking(move || std::thread::sleep(rest))
            .await
            .ok();
    }
    if tokio::time::Instant::now() < deadline {
        tokio::time::sleep_until(deadline).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::{Size, Surface};

    fn frame(micros: u64) -> Arc<video::Frame> {
        let size = Size::new(2, 2);
        let surface = Surface::rgba(&[0u8; 16], size).expect("a 2x2 picture");
        let timestamp = moq_net::Timestamp::from_micros(micros).expect("in range");
        Arc::new(video::Frame::new(timestamp, surface))
    }

    fn micros(frame: &video::Frame) -> u64 {
        frame.timestamp.as_micros().expect("a timed frame") as u64
    }

    #[tokio::test]
    async fn every_handle_keeps_its_own_cursor() {
        let slot = FrameSlot::new();
        let mut first = slot.frames();
        let mut second = slot.frames();
        slot.send(frame(1));
        assert_eq!(first.next().await.as_deref().map(micros), Some(1));
        assert_eq!(second.next().await.as_deref().map(micros), Some(1));
    }

    #[tokio::test]
    async fn frames_that_outrun_a_reader_coalesce() {
        let slot = FrameSlot::new();
        let mut frames = slot.frames();
        slot.send(frame(1));
        slot.send(frame(2));
        slot.send(frame(3));
        assert_eq!(frames.next().await.as_deref().map(micros), Some(3));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), frames.next())
                .await
                .is_err(),
            "three sends before one read are one frame",
        );
    }

    #[tokio::test]
    async fn a_handle_counts_the_frames_that_coalesced() {
        let slot = FrameSlot::new();
        slot.send(frame(1));
        let mut frames = slot.frames();
        let mut late = slot.frames();
        assert_eq!(frames.next().await.as_deref().map(micros), Some(1));
        assert_eq!(
            frames.coalesced(),
            0,
            "a fresh handle starts at the current frame"
        );
        slot.send(frame(2));
        assert_eq!(frames.next().await.as_deref().map(micros), Some(2));
        assert_eq!(frames.coalesced(), 0);
        slot.send(frame(3));
        slot.send(frame(4));
        slot.send(frame(5));
        assert_eq!(frames.try_next().as_deref().map(micros), Some(5));
        assert_eq!(frames.coalesced(), 2, "frames 3 and 4 were replaced");
        assert_eq!(late.try_next().as_deref().map(micros), Some(5));
        assert_eq!(late.coalesced(), 4, "frames 1 to 4 were replaced unread");
        let empty = FrameSlot::new();
        let mut early = empty.frames();
        empty.send(frame(1));
        empty.send(frame(2));
        assert_eq!(early.next().await.as_deref().map(micros), Some(2));
        assert_eq!(early.coalesced(), 1, "frame 1 came after the handle");
        slot.clear();
        slot.send(frame(6));
        assert_eq!(frames.next().await.as_deref().map(micros), Some(6));
        assert_eq!(frames.coalesced(), 0, "a cleared slot loses no frame");
    }

    #[test]
    fn try_next_takes_only_what_is_new() {
        let slot = FrameSlot::new();
        let mut frames = slot.frames();
        assert!(frames.try_next().is_none());
        slot.send(frame(4));
        assert_eq!(frames.current().as_deref().map(micros), Some(4));
        assert_eq!(frames.try_next().as_deref().map(micros), Some(4));
        assert!(frames.try_next().is_none(), "the same frame twice");
    }

    #[tokio::test]
    async fn a_frame_keeps_the_instant_it_was_sent() {
        let slot = FrameSlot::new();
        let mut frames = slot.frames();
        assert_eq!(frames.sent_at(), None);
        let before = Instant::now();
        slot.send(frame(1));
        let after = Instant::now();
        frames.next().await.expect("a frame");
        let sent = frames.sent_at().expect("stamped");
        assert!(before <= sent && sent <= after, "{sent:?}");
        let earlier = before - Duration::from_millis(5);
        slot.send_at(frame(2), earlier);
        assert!(
            frames.current().is_some(),
            "current leaves the cursor alone"
        );
        assert_eq!(frames.sent_at(), Some(sent));
        frames.try_next().expect("a newer frame");
        assert_eq!(
            frames.sent_at(),
            Some(earlier),
            "a forwarded frame keeps its instant"
        );
    }

    #[tokio::test]
    async fn a_fresh_handle_sees_the_current_frame() {
        let slot = FrameSlot::new();
        slot.send(frame(5));
        let mut frames = slot.frames();
        assert_eq!(frames.next().await.as_deref().map(micros), Some(5));
    }

    #[tokio::test]
    async fn the_last_frame_is_read_before_the_close() {
        let slot = FrameSlot::new();
        let mut frames = slot.frames();
        slot.send(frame(9));
        drop(slot);
        assert_eq!(frames.next().await.as_deref().map(micros), Some(9));
        assert!(frames.next().await.is_none());
    }

    /// A request reaches every handle once, on the first frame each reads after it.
    #[tokio::test]
    async fn every_handle_reports_a_keyframe_request_once() {
        let slot = FrameSlot::new();
        let mut first = slot.frames();
        let mut second = slot.frames();
        slot.send(frame(1));
        first.next().await.expect("a frame");
        assert!(!first.keyframe_requested());
        slot.request_keyframe();
        slot.request_keyframe();
        slot.send(frame(2));
        first.next().await.expect("a frame");
        assert!(first.keyframe_requested(), "the frame after the request");
        assert_eq!(second.next().await.as_deref().map(micros), Some(2));
        assert!(second.keyframe_requested(), "each handle sees the request");
        slot.send(frame(3));
        first.next().await.expect("a frame");
        assert!(
            !first.keyframe_requested(),
            "two requests before one frame are one"
        );
    }

    /// A request carries over to the newest frame when a reader skips the frame it preceded.
    #[tokio::test]
    async fn a_keyframe_request_survives_a_skipped_frame() {
        let slot = FrameSlot::new();
        let mut frames = slot.frames();
        slot.request_keyframe();
        slot.send(frame(1));
        slot.send(frame(2));
        assert_eq!(frames.next().await.as_deref().map(micros), Some(2));
        assert!(frames.keyframe_requested());
    }

    /// A handle opened after a request does not report it for the frame already sent.
    #[test]
    fn a_fresh_handle_skips_earlier_requests() {
        let slot = FrameSlot::new();
        slot.request_keyframe();
        slot.send(frame(1));
        let mut frames = slot.frames();
        assert!(frames.try_next().is_some());
        assert!(!frames.keyframe_requested());
    }

    /// A handle opened on a cleared slot does not report requests made before its last frame.
    #[test]
    fn a_handle_on_a_cleared_slot_skips_earlier_requests() {
        let slot = FrameSlot::new();
        slot.request_keyframe();
        slot.send(frame(1));
        slot.clear();
        let mut frames = slot.frames();
        slot.send(frame(2));
        assert!(frames.try_next().is_some());
        assert!(!frames.keyframe_requested());
    }

    /// Sends a frame stamped with the paused clock's current instant.
    fn send_now(slot: &FrameSlot, micros: u64) {
        slot.send_at(frame(micros), tokio::time::Instant::now().into_std());
    }

    /// A sample takes the newest frame sent before it, with that frame's own instant.
    #[tokio::test(start_paused = true)]
    async fn newest_at_takes_the_newest_frame_with_its_instant() {
        let slot = FrameSlot::new();
        let mut frames = slot.frames();
        let start = tokio::time::Instant::now().into_std();
        let ms = Duration::from_millis;
        let sender = tokio::spawn({
            let slot = slot.clone();
            async move {
                for micros in 1..=3 {
                    tokio::time::sleep(ms(10)).await;
                    send_now(&slot, micros);
                }
                slot
            }
        });
        let (newest, sent_at) = frames.newest_at(start + ms(25)).await.expect("a frame");
        assert_eq!(micros(&newest), 2);
        assert_eq!(frames.coalesced(), 1, "frame 1 was replaced unread");
        assert_eq!(sent_at, start + ms(20), "the instant of the frame returned");
        assert_eq!(frames.sent_at(), Some(sent_at));
        let slot = sender.await.expect("the sender runs");
        let (newest, sent_at) = frames.newest_at(start + ms(40)).await.expect("a frame");
        assert_eq!((micros(&newest), sent_at), (3, start + ms(30)));
        let (again, sent_at) = frames.newest_at(start + ms(50)).await.expect("a frame");
        assert_eq!(
            (micros(&again), sent_at),
            (3, start + ms(30)),
            "without a newer frame, the last one comes again with its instant"
        );
        assert_eq!(frames.coalesced(), 0, "a repeat replaced no frame");
        drop(slot);
    }

    /// A sample before the first frame waits for it.
    #[tokio::test(start_paused = true)]
    async fn newest_at_waits_for_a_first_frame() {
        let slot = FrameSlot::new();
        let mut frames = slot.frames();
        let start = tokio::time::Instant::now();
        let _sender = tokio::spawn({
            let slot = slot.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                send_now(&slot, 7);
                slot
            }
        });
        let (first, _) = frames.newest_at(start.into_std()).await.expect("a frame");
        assert_eq!(micros(&first), 7);
        assert_eq!(start.elapsed(), Duration::from_millis(40));
    }

    /// A repeated frame does not report the keyframe request of its first sample again.
    #[tokio::test(start_paused = true)]
    async fn newest_at_reports_a_keyframe_request_once() {
        let slot = FrameSlot::new();
        let mut frames = slot.frames();
        let now = || tokio::time::Instant::now().into_std();
        slot.request_keyframe();
        send_now(&slot, 1);
        assert!(frames.newest_at(now()).await.is_some());
        assert!(frames.keyframe_requested(), "the frame after the request");
        let (again, _) = frames.newest_at(now()).await.expect("a repeat");
        assert_eq!(micros(&again), 1);
        assert!(
            !frames.keyframe_requested(),
            "a repeat does not carry the request again"
        );
    }

    /// A sample returns the last frame of a closed stream once, then `None`.
    #[tokio::test(start_paused = true)]
    async fn newest_at_ends_with_the_stream() {
        let slot = FrameSlot::new();
        let mut frames = slot.frames();
        let now = || tokio::time::Instant::now().into_std();
        send_now(&slot, 1);
        assert!(frames.newest_at(now()).await.is_some());
        send_now(&slot, 2);
        drop(slot);
        let (last, _) = frames.newest_at(now()).await.expect("the last frame");
        assert_eq!(micros(&last), 2);
        assert!(frames.newest_at(now()).await.is_none());

        let slot = FrameSlot::new();
        let mut frames = slot.frames();
        drop(slot);
        assert!(
            frames.newest_at(now()).await.is_none(),
            "a stream with no frame"
        );
    }

    /// A sample wakes well under a millisecond after its instant, unlike the tokio timer.
    ///
    /// On Linux only, where CI timers are fine-grained. The tokio timer alone
    /// wakes a millisecond late at the median.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn newest_at_wakes_at_its_instant() {
        let slot = FrameSlot::new();
        let mut frames = slot.frames();
        slot.send(frame(1));
        let mut late = Vec::new();
        for i in 0..40u64 {
            // Spread the instants over the millisecond.
            let at = Instant::now() + Duration::from_micros(3_000 + i * 137);
            frames.newest_at(at).await.expect("a frame");
            let woke = Instant::now();
            assert!(woke >= at, "woke {:?} early", at - woke);
            late.push(woke - at);
        }
        late.sort();
        let median = late[late.len() / 2];
        assert!(
            median < Duration::from_micros(500),
            "median lateness {median:?}, all {late:?}"
        );
    }

    /// A sample whose instant has just passed returns without waiting for a timer tick.
    ///
    /// The tokio timer rounds such an instant up and waits for its tick.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn newest_at_a_past_instant_does_not_wait() {
        let slot = FrameSlot::new();
        let mut frames = slot.frames();
        slot.send(frame(1));
        let mut waited = Vec::new();
        for _ in 0..20 {
            let at = Instant::now();
            frames.newest_at(at).await.expect("a frame");
            waited.push(at.elapsed());
        }
        waited.sort();
        let median = waited[waited.len() / 2];
        assert!(
            median < Duration::from_micros(250),
            "median wait {median:?}, all {waited:?}"
        );
    }

    #[tokio::test]
    async fn a_reader_does_not_hold_the_slot_open() {
        let slot = FrameSlot::new();
        let reader = slot.reader();
        slot.fail(Arc::new(n0_error::e!(Error::Closed)));
        drop(slot);
        assert!(reader.frames().next().await.is_none());
        assert!(reader.failure().is_some());
    }
}
