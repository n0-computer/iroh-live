//! Publishing: a broadcast that exists apart from any transport.
//!
//! The video slot opens its source once and encodes it into every rendition of
//! a ladder. Each rendition encodes only while someone watches it.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use moq_ext_json::ValueWriter;
use moq_ext_sources::{
    AudioSource, ByPtr, EncodedAudio, EncodedFrame, EncodedVideo, Error, SlotState, VideoSource,
};
use moq_net::Consume;
use n0_future::{StreamExt, boxed::BoxStream, task::AbortOnDropHandle};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, Span, debug, info, info_span, warn};

pub use self::{
    audio_timing::{AudioFrameTiming, AudioTimings},
    encoding::{AudioEncoding, VideoEncoding, VideoRendition},
    spec::MediaSpec,
    status::{PublishStatus, RenditionState},
    timings::Timings,
    video_timing::{VideoFrameTiming, VideoTimings},
};
use self::{
    status::{Medium, StatusCell},
    timings::TimingSender,
};
use crate::stats::{PublishRecorder, PublishStats};

/// Returns `timestamp` in microseconds.
///
/// Media timestamps always carry a time; only a scale-less track's key has
/// none, and that reads as zero.
pub(crate) fn micros(timestamp: moq_net::Timestamp) -> u128 {
    timestamp.as_micros().unwrap_or(0)
}

mod audio;
mod audio_timing;
mod cuts;
mod encoding;
mod spec;
pub(crate) mod status;
mod timings;
mod video;
mod video_timing;

/// A running slot task.
///
/// Dropping it cancels and aborts the task.
#[derive(Debug)]
pub(crate) struct SlotTask {
    stop: CancellationToken,
    /// Whether the task hands its tracks to its successor when it stops.
    ///
    /// [`hand_over`](Self::hand_over) sets it before `stop`, and the task
    /// reads it once stopped.
    handing_over: Arc<AtomicBool>,
    task: Option<AbortOnDropHandle<()>>,
}

impl SlotTask {
    /// Spawns `run` with a stop token that is a child of `closed`.
    fn spawn<F, Fut>(
        span: Span,
        closed: &CancellationToken,
        handing_over: Arc<AtomicBool>,
        run: F,
    ) -> Self
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let stop = closed.child_token();
        let task = n0_future::task::spawn(run(stop.clone()).instrument(span));
        Self {
            stop,
            handing_over,
            task: Some(AbortOnDropHandle::new(task)),
        }
    }

    /// Stops the task for a successor, and waits at most `patience` for it to finish.
    ///
    /// A video task leaves its rendition tracks open for the successor to take
    /// over, so subscribers keep their tracks. Other tasks finish theirs, as
    /// [`finish`](Self::finish) does.
    async fn hand_over(self, patience: Duration) {
        self.handing_over.store(true, Ordering::Release);
        self.finish(patience).await;
    }

    /// Stops the task and waits at most `patience` for it to finish.
    ///
    /// A task that finishes in time ends its tracks cleanly, so subscribers see
    /// an end instead of a reset. A slower task is aborted.
    pub(crate) async fn finish(mut self, patience: Duration) {
        self.stop.cancel();
        let Some(task) = self.task.take() else {
            return;
        };
        if tokio::time::timeout(patience, task).await.is_err() {
            debug!(
                ?patience,
                "a publish task did not finish in time and was aborted"
            );
        }
    }
}

impl Drop for SlotTask {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// How long a replaced or closed publish task gets to finish its tracks.
const FINISH_PATIENCE: Duration = Duration::from_secs(2);

/// Everything a slot task needs.
struct Job {
    producer: moq_net::broadcast::Producer,
    catalog: moq_mux::catalog::Producer,
    clock: moq_mux::Clock,
    /// Where the video task records the source timestamp of each frame it publishes.
    timestamps: TimestampLog,
    /// Held while the task owns its track names.
    tracks: Arc<tokio::sync::Mutex<()>>,
    /// The tracks a replaced video task left open, for this one to take over.
    handovers: video::Handovers,
    handing_over: Arc<AtomicBool>,
    stats: PublishRecorder,
    reporter: status::Reporter,
    /// Whether the broadcast's audio is muted, which an audio task reads per frame.
    audio_muted: Arc<AtomicBool>,
    /// Where an audio task sends the timing of each PCM frame it encodes.
    audio_timings: TimingSender<AudioFrameTiming>,
    /// Where a video task sends the timing of each frame a rendition encodes.
    video_timings: TimingSender<VideoFrameTiming>,
    /// The task this one replaces. It stops before the track names are taken.
    predecessor: Option<SlotTask>,
}

impl Job {
    /// Reports the slot running, with `rendition` publishing pre-encoded frames.
    fn report_pre_encoded(&self, rendition: &str) {
        self.reporter.slot(SlotState::Running);
        self.reporter.rendition(
            rendition,
            status::RenditionState::Encoding {
                encoder: "pre-encoded".to_string(),
            },
        );
    }

    /// Stops the predecessor, then locks the track names.
    ///
    /// Returns `None` if `stop` fires first. Tracks the predecessor left for
    /// this task then stay for the next successor if there is one, and finish
    /// otherwise.
    async fn take_over(
        &mut self,
        stop: &CancellationToken,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let taken = async {
            if let Some(predecessor) = self.predecessor.take() {
                predecessor.hand_over(FINISH_PATIENCE).await;
            }
            self.tracks.clone().lock_owned().await
        };
        tokio::select! {
            guard = taken => Some(guard),
            () = stop.cancelled() => {
                if !self.handing_over.load(Ordering::Acquire) {
                    video::finish_handovers(&self.handovers);
                }
                None
            }
        }
    }
}

/// How far past the broadcast clock a mapped timestamp may land before it counts as a break.
///
/// A source stamps a frame when it captures it, so its frames land at or
/// before the clock's current time. One that lands later than this came from
/// another timeline.
const MAX_AHEAD: Duration = Duration::from_secs(1);

/// The number of published video frames whose timestamps a broadcast keeps.
///
/// A broadcast keeps them only with [`VideoEncoding::record_timing`] on.
/// The frames cover about 17 s at 30 fps and 8 s at 60 fps, several times what
/// a subscriber needs to echo a timestamp back. An entry is two timestamps and
/// two instants, 64 bytes, so a full log takes 32 KiB per broadcast. No pixels
/// and no encoded data are kept.
///
/// [`VideoEncoding::record_timing`]: crate::VideoEncoding::record_timing
const TIMESTAMP_HISTORY: usize = 512;

/// What a broadcast recorded of one published video frame.
///
/// [`LocalBroadcast::video_timing`] returns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublishTiming {
    /// The timestamp the source gave the frame, on the source's own clock.
    pub source_timestamp: moq_net::Timestamp,
    /// When the frame entered the source, if known.
    ///
    /// That is when the application pushed the frame into a
    /// [`VideoSource::push`] sender, or when a capture or generator thread
    /// handed it over, before it waited for an encoder. The instant is
    /// recorded per frame, not derived from the source timestamp, because a
    /// source's timestamps come from its own clock.
    pub captured_at: Option<Instant>,
    /// When the first rendition to encode the frame handed its encoded data to the track.
    ///
    /// Less [`captured_at`](Self::captured_at), it is the time the frame
    /// spent in the publisher: the wait for the encoder, any scaling, and the
    /// encoding itself. `None` while the frame is still in the encoder.
    pub encoded_at: Option<Instant>,
}

/// The source timestamp and capture instant of recently published video frames.
///
/// A ring of at most [`TIMESTAMP_HISTORY`] entries, sorted by broadcast
/// timestamp. Broadcast timestamps rise, so an entry almost always goes at the
/// end. A slower rendition that publishes a frame the others skipped inserts
/// it a little before the end. The ring stays empty unless the video records
/// its timestamps. Every rendition publishes a picture at the same broadcast
/// timestamp, so the renditions of a ladder share one entry.
#[derive(Debug, Clone, Default)]
struct TimestampLog(Arc<Mutex<VecDeque<(moq_net::Timestamp, PublishTiming)>>>);

impl TimestampLog {
    /// Records that the frame stamped `source`, captured at `captured_at`, was published at `published`.
    ///
    /// The first rendition to publish a frame records it. Forgets the oldest
    /// entry past [`TIMESTAMP_HISTORY`].
    fn record(
        &self,
        published: moq_net::Timestamp,
        source: moq_net::Timestamp,
        captured_at: Option<Instant>,
    ) {
        let mut log = self.0.lock().expect("poisoned");
        let at = log.partition_point(|(logged, _)| *logged < published);
        if log.get(at).is_some_and(|(logged, _)| *logged == published) {
            return;
        }
        log.insert(
            at,
            (
                published,
                PublishTiming {
                    source_timestamp: source,
                    captured_at,
                    encoded_at: None,
                },
            ),
        );
        if log.len() > TIMESTAMP_HISTORY {
            log.pop_front();
        }
    }

    /// Records that the frame published at `published` left an encoder at `at`.
    ///
    /// The first rendition to publish the frame records it.
    fn encoded(&self, published: moq_net::Timestamp, at: Instant) {
        let mut log = self.0.lock().expect("poisoned");
        if let Ok(index) =
            log.binary_search_by_key(&micros(published), |(logged, _)| micros(*logged))
        {
            log[index].1.encoded_at.get_or_insert(at);
        }
    }

    /// Returns what was recorded of the frame published at `published`.
    fn get(&self, published: moq_net::Timestamp) -> Option<PublishTiming> {
        let log = self.0.lock().expect("poisoned");
        let at = log
            .binary_search_by_key(&micros(published), |(logged, _)| micros(*logged))
            .ok()?;
        Some(log[at].1)
    }
}

/// A mapping of a source's timestamps onto the broadcast clock.
///
/// The first frame lands at the clock's current time, and later frames keep
/// the source's own cadence. A timeline breaks when a frame would land at or
/// before the previous one, or more than [`MAX_AHEAD`] past the clock, as when
/// an application pushes another device into the same source. The next frame
/// then lands at the current time again, so the broadcast never goes back.
///
/// Clones share the anchor, so every rendition of a ladder carries the same
/// timestamp for the same picture. Each clone keeps its own last timestamp.
#[derive(Debug, Clone)]
struct SourceClock {
    clock: moq_mux::Clock,
    anchor: Arc<Mutex<Anchor>>,
    /// The last timestamp this clone mapped.
    last: Option<moq_net::Timestamp>,
    /// The breaks this clone has seen, to tell it about a new one once.
    breaks: u64,
    /// Whether a mapping saw a break that [`broke`](Self::broke) has not reported yet.
    broke: bool,
    /// Where each mapping is recorded, for a clock that records them.
    log: Option<TimestampLog>,
}

/// Where a [`SourceClock`] is anchored.
#[derive(Debug, Default)]
struct Anchor {
    /// Broadcast micros minus source micros, unset before the first frame.
    offset: Option<i128>,
    /// How many times the source's timeline broke.
    breaks: u64,
}

impl SourceClock {
    /// Creates a source clock on `clock` that anchors at its first frame.
    fn new(clock: moq_mux::Clock) -> Self {
        Self {
            clock,
            anchor: Default::default(),
            last: None,
            breaks: 0,
            broke: false,
            log: None,
        }
    }

    /// Records every mapping in `log`.
    fn recording(mut self, log: TimestampLog) -> Self {
        self.log = Some(log);
        self
    }

    /// Reports whether the source's timeline broke before the last mapping since this clone last asked.
    ///
    /// An encoder starts a new group there, so the new source starts with a
    /// keyframe instead of a delta on a picture of another source. Each
    /// [`map`](Self::map) notes breaks while it holds the anchor, so this
    /// takes no lock.
    fn broke(&mut self) -> bool {
        std::mem::take(&mut self.broke)
    }

    /// Continues after `last`, the last timestamp a predecessor published on the same track.
    fn after(mut self, last: Option<moq_net::Timestamp>) -> Self {
        self.last = last;
        self
    }

    /// Records in the log, if any, that the frame published at `published` left the encoder now.
    fn encoded(&self, published: moq_net::Timestamp) {
        if let Some(log) = &self.log {
            log.encoded(published, Instant::now());
        }
    }

    /// Returns the last timestamp this clone mapped.
    fn last(&self) -> Option<moq_net::Timestamp> {
        self.last
    }

    /// Returns `timestamp` on the broadcast clock, anchoring again if the source's timeline broke.
    ///
    /// `captured_at` is when the frame entered its source, for the log.
    fn map(
        &mut self,
        timestamp: moq_net::Timestamp,
        captured_at: Option<Instant>,
    ) -> moq_net::Timestamp {
        let now = micros(self.clock.now()) as i128;
        let source = micros(timestamp) as i128;
        let last = self.last.map(|last| micros(last) as i128);
        let fits = |offset: i128| {
            let mapped = source + offset;
            last.is_none_or(|last| mapped > last) && mapped <= now + MAX_AHEAD.as_micros() as i128
        };
        let offset = {
            let mut anchor = self.anchor.lock().expect("poisoned");
            let offset = match anchor.offset {
                Some(offset) if fits(offset) => offset,
                previous => {
                    let at = last.map_or(now, |last| now.max(last + 1));
                    if let Some(previous) = previous {
                        info!(
                            source_us = source,
                            jump_us = at - (source + previous),
                            "the source's timeline broke, anchoring it at the broadcast clock again"
                        );
                        anchor.breaks += 1;
                    }
                    anchor.offset = Some(at - source);
                    at - source
                }
            };
            if anchor.breaks != self.breaks {
                self.breaks = anchor.breaks;
                self.broke = true;
            }
            offset
        };
        let micros = u64::try_from(source + offset).unwrap_or(0);
        let mapped = moq_net::Timestamp::from_micros(micros).unwrap_or(timestamp);
        self.last = Some(mapped);
        if let Some(log) = &self.log {
            log.record(mapped, timestamp, captured_at);
        }
        mapped
    }
}

/// Publishes `frames` through `import` until they end or `stop` is cancelled.
///
/// Reports the slot running and `rendition` encoding at the first frame,
/// and hands the track and the size of each frame to `per_frame`. Returns
/// how many frames went out.
async fn pump_frames(
    job: &Job,
    rendition: &str,
    mut frames: BoxStream<Result<EncodedFrame, Error>>,
    mut import: moq_mux::import::Track,
    stop: &CancellationToken,
    mut per_frame: impl FnMut(&mut moq_mux::import::Track, usize) -> Result<(), Error>,
) -> Result<u64, Error> {
    let mut offset = None;
    let mut published = 0u64;
    loop {
        let frame = tokio::select! {
            frame = frames.next() => frame.transpose()?,
            () = stop.cancelled() => None,
        };
        let Some(frame) = frame else { break };
        let size = frame.data.len();
        let timestamp = wall_map(&mut offset, &job.clock, &frame);
        import
            .decode(frame.data, Some(timestamp))
            .map_err(Error::decoder)?;
        if published == 0 {
            job.report_pre_encoded(rendition);
        }
        published += 1;
        per_frame(&mut import, size)?;
    }
    // Dropping the finished track releases it.
    let _finished = import.finish().map_err(Error::catalog)?;
    Ok(published)
}

/// Returns the broadcast timestamp of `frame`, a frame of a pre-encoded stream.
///
/// `offset` comes from the wall-clock instant of the stream's first frame,
/// so two streams whose frames agree on their instants, such as the audio
/// and video of one file, stay in sync whenever each starts. Later frames
/// keep the stream's own spacing, B-frame order included.
fn wall_map(
    offset: &mut Option<i128>,
    clock: &moq_mux::Clock,
    frame: &EncodedFrame,
) -> moq_net::Timestamp {
    let source = micros(frame.timestamp) as i128;
    let offset = *offset.get_or_insert_with(|| {
        // Tokio's clock, which the producer of a file uses too.
        let now = tokio::time::Instant::now().into_std();
        let ahead = frame.at.saturating_duration_since(now).as_micros() as i128
            - now.saturating_duration_since(frame.at).as_micros() as i128;
        micros(clock.now()) as i128 + ahead - source
    });
    let mapped = u64::try_from(source + offset).unwrap_or(0);
    moq_net::Timestamp::from_micros(mapped).unwrap_or(frame.timestamp)
}

/// Reports how a pre-encoded stream that published `frames` frames, or failed, ended.
///
/// A stream that ends before its first frame never described itself. That
/// is a failed source, not a finished stream.
fn report_encoded_end(reporter: &status::Reporter, result: Result<u64, Error>, medium: &str) {
    match result {
        Ok(0) => reporter.slot(SlotState::Failed(ByPtr::new(Error::device_msg(format!(
            "the pre-encoded {medium} ended before its first frame"
        ))))),
        Ok(frames) => {
            debug!(frames, medium, "pre-encoded source ended");
            reporter.slot(SlotState::Ended);
        }
        Err(err) => {
            warn!(
                error = format_args!("{err:#}"),
                medium, "pre-encoded source failed"
            );
            reporter.slot(SlotState::Failed(ByPtr::new(err)));
        }
    }
}

/// The task a slot is running, with its generation and the raw source `S` it encodes.
#[derive(Debug)]
struct Slot<S> {
    generation: u64,
    task: SlotTask,
    /// The raw source, kept so the broadcast can hand it back. `None` for a pre-encoded stream.
    source: Option<S>,
}

/// One slot of a broadcast: its task, the last encoding `E` it was given, and its last claim.
#[derive(Debug)]
struct SlotCell<E, S> {
    slot: Option<Slot<S>>,
    /// The last encoding a caller gave this slot, which a later spec reuses.
    encoding: Option<E>,
    /// Numbers the claims on this slot and the tasks it starts, from 1.
    ///
    /// A task's number is its generation, which the status checks each
    /// report against.
    count: u64,
    /// The number of the last call that named a source for this slot, set one, or cleared it.
    ///
    /// [`LocalBroadcast::set_media`] notes its claim when it is called, and
    /// sets the slot only if it still holds the last claim once its sources
    /// are open. An encoding alone starts a task without a claim, so a call
    /// still opening its source keeps the slot and takes the new encoding.
    claim: u64,
}

impl<E, S> Default for SlotCell<E, S> {
    fn default() -> Self {
        Self {
            slot: None,
            encoding: None,
            count: 0,
            claim: 0,
        }
    }
}

impl<E, S> SlotCell<E, S> {
    /// Returns the next number of this slot.
    fn next_number(&mut self) -> u64 {
        self.count += 1;
        self.count
    }

    /// Takes the next number as the slot's last claim, which overtakes every earlier one.
    fn new_claim(&mut self) -> u64 {
        self.claim = self.next_number();
        self.claim
    }
}

impl<E, S: Clone> SlotCell<E, S> {
    /// Returns the raw source the slot encodes, if any.
    fn source(&self) -> Option<S> {
        self.slot.as_ref()?.source.clone()
    }
}

/// The video slot of a broadcast.
type VideoCell = SlotCell<VideoEncoding, VideoSource>;

/// The audio slot of a broadcast.
type AudioCell = SlotCell<AudioEncoding, AudioSource>;

/// The state every clone of a [`LocalBroadcast`] shares.
#[derive(derive_more::Debug)]
#[debug("Shared {{ status: {status:?} }}")]
struct Shared {
    producer: moq_net::broadcast::Producer,
    catalog: Mutex<moq_mux::catalog::Producer>,
    clock: moq_mux::Clock,
    /// The source timestamps and capture instants of the published video.
    ///
    /// [`LocalBroadcast::video_timing`] reads it.
    video_timestamps: TimestampLog,
    video: Mutex<VideoCell>,
    audio: Mutex<AudioCell>,
    /// The last open options a `set_media` call gave, which a later call without any reuses.
    options: Mutex<spec::KeptOptions>,
    /// Held by a video task while it owns track names, for a replacement to wait on.
    video_tracks: Arc<tokio::sync::Mutex<()>>,
    /// The same for audio, whose track name does not change on replacement.
    audio_tracks: Arc<tokio::sync::Mutex<()>>,
    /// The tracks a replaced video task left open for its successor.
    video_handovers: video::Handovers,
    /// Whether the audio is muted, for every audio task now and later.
    audio_muted: Arc<AtomicBool>,
    /// The timings of the PCM every audio task encodes, for [`LocalBroadcast::audio_timings`].
    audio_timings: TimingSender<AudioFrameTiming>,
    /// The timings of the frames every video task encodes, for [`LocalBroadcast::video_timings`].
    video_timings: TimingSender<VideoFrameTiming>,
    status: StatusCell,
    stats: PublishRecorder,
    /// Cancelled by `close`. Every publish task watches it.
    closed: CancellationToken,
    /// Cancelled once `close` has finished every track and the broadcast.
    finished: CancellationToken,
    /// The task `close` runs, held so it is not detached.
    closer: Mutex<Option<AbortOnDropHandle<()>>>,
    /// Cleared slots finishing their tracks, held so they are not detached.
    retiring: Mutex<n0_future::task::JoinSet<()>>,
    span: Span,
}

impl Shared {
    /// Finishes the catalog and closes the broadcast.
    fn end(&self) {
        if let Err(err) = self.catalog.lock().expect("poisoned").finish() {
            debug!(error = %err, "catalog did not finish cleanly");
        }
        self.producer.close();
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // The last handle is gone without `close`. End the broadcast so
        // subscribers see it end instead of waiting on it.
        self.closed.cancel();
        self.end();
    }
}

/// A broadcast this process produces.
///
/// It holds a catalog, a media clock, one video slot and one audio slot. A
/// transport that publishes it hands it the broadcast to fill: build it with
/// `LocalBroadcast::try_from(producer)`, as `iroh-live`'s `publish` does. A
/// standalone one from [`new`](Self::new) reads in-process through
/// [`consume`](Self::consume).
///
/// Cloning is cheap. [`close`](Self::close) ends the broadcast for every clone.
/// The setters spawn an encoding task, so call them from within a Tokio
/// runtime.
///
/// Dropping the last clone ends the broadcast without waiting: it aborts the
/// encoding tasks and closes the catalog and the broadcast.
#[derive(Debug, Clone)]
pub struct LocalBroadcast {
    shared: Arc<Shared>,
}

impl Default for LocalBroadcast {
    fn default() -> Self {
        Self::new()
    }
}

impl TryFrom<moq_net::broadcast::Producer> for LocalBroadcast {
    type Error = Error;

    /// Creates an empty broadcast that fills `producer`.
    ///
    /// Pass the broadcast a transport created for publishing, such as an
    /// `iroh_live_node::Publication`'s: its readers read what this writes, with
    /// nothing copied in between. Closing this closes `producer`, which
    /// withdraws the publication.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Broadcast`] if `producer` already holds a catalog
    /// track, or is closed.
    fn try_from(mut producer: moq_net::broadcast::Producer) -> Result<Self, Error> {
        // The catalog advertises the clock's wall mapping, so it is built with
        // the clock that stamps the media.
        let clock = moq_mux::Clock::new();
        let config = moq_mux::catalog::Config::default()
            .with_catalog(hang::catalog::Catalog::default())
            .with_clock(clock.clone());
        let catalog =
            moq_mux::catalog::Producer::new(&mut producer, config).map_err(Error::broadcast)?;
        let span = info_span!("broadcast");
        Ok(Self {
            shared: Arc::new(Shared {
                producer,
                catalog: Mutex::new(catalog),
                clock,
                video_timestamps: TimestampLog::default(),
                video: Mutex::default(),
                audio: Mutex::default(),
                options: Mutex::default(),
                video_tracks: Default::default(),
                audio_tracks: Default::default(),
                video_handovers: Default::default(),
                audio_muted: Arc::default(),
                audio_timings: TimingSender::default(),
                video_timings: TimingSender::default(),
                status: StatusCell::default(),
                stats: PublishRecorder::default(),
                closed: CancellationToken::new(),
                finished: CancellationToken::new(),
                closer: Mutex::new(None),
                retiring: Mutex::new(n0_future::task::JoinSet::new()),
                span,
            }),
        })
    }
}

impl LocalBroadcast {
    /// Creates an empty broadcast of its own, published nowhere.
    ///
    /// For a local preview, a test, or a transport that takes any
    /// `broadcast::Consumer`.
    #[must_use]
    pub fn new() -> Self {
        Self::try_from(moq_net::broadcast::Info::new().produce())
            .expect("a new broadcast has no catalog track and is open")
    }

    /// Encodes `source` into every rendition of `encoding`, replacing the current video.
    ///
    /// Returns once the encoding task has started. Its progress shows in
    /// [`status`](Self::status).
    ///
    /// A rendition with the name of one the replaced video published goes on
    /// in the same track, so its viewers see the new source from its first
    /// keyframe without subscribing again. If the new encoder's stream needs
    /// another decoder, for example a new H.264 level after a switch to a
    /// larger source, the rendition moves to a newly named track such as
    /// `video/1`, and a player in automatic mode follows the catalog to it.
    /// Renditions the new ladder lacks end.
    ///
    /// # Errors
    ///
    /// Fails on invalid configuration: an empty ladder, duplicate rendition
    /// names, a rate above the source's, or a codec no compiled-in encoder
    /// supports. Returns [`Error::Closed`] after [`close`](Self::close).
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    pub fn set_video(&self, source: VideoSource, encoding: VideoEncoding) -> Result<(), Error> {
        encoding.validate(source.format().rate)?;
        let mut cell = self.shared.video.lock().expect("poisoned");
        self.check_open()?;
        cell.new_claim();
        cell.encoding = Some(encoding.clone());
        self.start_video(&mut cell, source, encoding);
        Ok(())
    }

    /// Starts encoding `source` into `encoding`, which the caller validated.
    fn start_video(&self, cell: &mut VideoCell, source: VideoSource, encoding: VideoEncoding) {
        let names: Vec<String> = encoding
            .renditions
            .iter()
            .map(|rendition| rendition.name.clone())
            .collect();
        info!(parent: &self.shared.span, source = source.label(), renditions = ?names, "video set");
        let kept = Some(source.clone());
        self.replace(Medium::Video, cell, names, kept, move |job, stop| {
            video::run_raw(job, source, encoding, stop)
        });
    }

    /// Publishes pre-encoded H.264 as the one video rendition, `video`, replacing the current video.
    ///
    /// The source is an Annex-B byte stream, such as `rpicam_h264` returns, or
    /// the access units of a file, such as `MediaFile::encoded_video` returns,
    /// which also lists the trade-offs of publishing without an encoder. The
    /// stream's own parameter sets describe the rendition, so an Annex-B
    /// stream should repeat them before every keyframe. A source that ends
    /// before its first access unit shows as failed in
    /// [`status`](Self::status). Whatever produces the frames stops when the
    /// broadcast drops the source.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Closed`] after [`close`](Self::close).
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    pub fn set_encoded_video(&self, source: EncodedVideo) -> Result<(), Error> {
        let mut cell = self.shared.video.lock().expect("poisoned");
        self.check_open()?;
        cell.new_claim();
        self.start_encoded_video(&mut cell, source);
        Ok(())
    }

    /// Starts publishing the pre-encoded `source`.
    fn start_encoded_video(&self, cell: &mut VideoCell, source: EncodedVideo) {
        info!(parent: &self.shared.span, "pre-encoded video set");
        self.replace(
            Medium::Video,
            cell,
            vec![video::ENCODED_RENDITION.to_string()],
            None,
            move |job, stop| video::run_encoded(job, source, stop),
        );
    }

    /// Publishes pre-encoded audio as it is, replacing the current audio.
    ///
    /// For the AAC of a file, as `MediaFile::encoded_audio` returns it. Each
    /// frame goes out in a group of its own. A source that ends before its
    /// first frame shows as failed in [`status`](Self::status).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Closed`] after [`close`](Self::close).
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    pub fn set_encoded_audio(&self, source: EncodedAudio) -> Result<(), Error> {
        let mut cell = self.shared.audio.lock().expect("poisoned");
        self.check_open()?;
        cell.new_claim();
        self.start_encoded_audio(&mut cell, source);
        Ok(())
    }

    /// Starts publishing the pre-encoded `source`.
    fn start_encoded_audio(&self, cell: &mut AudioCell, source: EncodedAudio) {
        info!(parent: &self.shared.span, "pre-encoded audio set");
        self.replace(
            Medium::Audio,
            cell,
            vec![moq_mux::import::AudioFormat::Aac.to_string()],
            None,
            move |job, stop| audio::run_encoded(job, source, stop),
        );
    }

    /// Encodes `source` as the broadcast's audio, replacing the current audio.
    ///
    /// `encoding` is an [`AudioEncoding`], such as [`AudioEncoding::voice`],
    /// or a moq-audio `encode::Config` with the default group span.
    ///
    /// A microphone opens when the publication starts. If it fails then or
    /// later, the audio slot shows the failure in [`status`](Self::status) and
    /// stays failed until the audio is set again.
    ///
    /// # Errors
    ///
    /// Fails for an invalid encoding, or with [`Error::Closed`] after
    /// [`close`](Self::close).
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    pub fn set_audio(
        &self,
        source: AudioSource,
        encoding: impl Into<AudioEncoding>,
    ) -> Result<(), Error> {
        let encoding = encoding.into();
        encoding.validate()?;
        let mut cell = self.shared.audio.lock().expect("poisoned");
        self.check_open()?;
        cell.new_claim();
        cell.encoding = Some(encoding.clone());
        self.start_audio(&mut cell, source, encoding);
        Ok(())
    }

    /// Starts encoding `source` into `encoding`, which the caller validated.
    fn start_audio(&self, cell: &mut AudioCell, source: AudioSource, encoding: AudioEncoding) {
        let name = encoding.track_name();
        info!(parent: &self.shared.span, source = source.label(), track = %name, "audio set");
        let kept = Some(source.clone());
        self.replace(Medium::Audio, cell, vec![name], kept, move |job, stop| {
            audio::run(job, source, encoding, stop)
        });
    }

    /// Creates a latest-value JSON track `name` in the broadcast, next to the media.
    ///
    /// For a setting or a status that rides along with the video and audio:
    /// each [`update`](ValueWriter::update) replaces the value, and a reader
    /// that subscribes late gets the current one at once. The track counts
    /// milliseconds, and the [`ValueWriter`] stamps each update with the time
    /// it is made; [`update_at`](ValueWriter::update_at) takes a time of the
    /// caller's choice instead. The last clone of the writer to drop finishes
    /// the track. A reader that asks for the track before it exists does not
    /// find it, so create it before the broadcast is announced, for example
    /// in the fill of `iroh_live_node::Node::publish_with`.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Closed`] after [`close`](Self::close), and with
    /// [`Error::Broadcast`] if the broadcast already has a track `name`.
    ///
    /// # Examples
    ///
    /// ```
    /// use moq_ext_publisher::LocalBroadcast;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let broadcast = LocalBroadcast::new();
    /// let control = broadcast.value_track::<u32>("control")?;
    /// control.update(&30)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn value_track<T: serde::Serialize>(&self, name: &str) -> Result<ValueWriter<T>, Error> {
        self.check_open()?;
        let track = self
            .shared
            .producer
            .create_track(
                name,
                moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
            )
            .ok_or_else(|| Error::broadcast(moq_net::Error::Duplicate))?;
        debug!(parent: &self.shared.span, track = name, "value track created");
        Ok(ValueWriter::new(
            track,
            moq_json::snapshot::Config::default(),
        ))
    }

    /// Returns the raw video source this broadcast encodes, if any.
    ///
    /// For a preview, read its [`frames`](VideoSource::frames). `None`
    /// without video, and for a stream from
    /// [`set_encoded_video`](Self::set_encoded_video). The source stays
    /// here after it fails, until the video is set again or cleared.
    #[must_use]
    pub fn video_source(&self) -> Option<VideoSource> {
        self.shared.video.lock().expect("poisoned").source()
    }

    /// Returns the audio source this broadcast encodes, if any.
    ///
    /// The source stays here after it fails, until the audio is set again or
    /// cleared.
    #[must_use]
    pub fn audio_source(&self) -> Option<AudioSource> {
        self.shared.audio.lock().expect("poisoned").source()
    }

    /// Stops publishing video.
    ///
    /// The broadcast keeps the last video encoding it was given, for a later
    /// [`set_media`](Self::set_media).
    pub fn clear_video(&self) {
        let mut cell = self.shared.video.lock().expect("poisoned");
        self.clear(Medium::Video, &mut cell);
    }

    /// Stops publishing audio.
    ///
    /// The broadcast keeps the last audio encoding it was given, for a later
    /// [`set_media`](Self::set_media).
    pub fn clear_audio(&self) {
        let mut cell = self.shared.audio.lock().expect("poisoned");
        self.clear(Medium::Audio, &mut cell);
    }

    /// Mutes or unmutes the audio, keeping its source, its encoder and its track.
    ///
    /// Muted, a raw source's samples encode as silence, which a voice
    /// encoding sends as next to nothing, so players keep the track and do
    /// not subscribe again. A microphone stays open, so unmuting is instant.
    /// A pre-encoded source's frames are dropped while muted. The setting
    /// belongs to the broadcast, not the source: it holds across
    /// [`set_audio`](Self::set_audio) and [`set_media`](Self::set_media), so
    /// a source switch does not unmute. [`PublishStatus::audio_muted`]
    /// reports it.
    pub fn set_audio_muted(&self, muted: bool) {
        let was = self.shared.audio_muted.swap(muted, Ordering::Relaxed);
        if was != muted {
            info!(parent: &self.shared.span, muted, "audio mute changed");
        }
        self.shared.status.set_audio_muted(muted);
    }

    /// Returns a receiver of the state of both slots and of every rendition.
    ///
    /// A borrow of the receiver blocks the broadcast's writes, so keep it short
    /// and do not hold it across a call into the broadcast.
    #[must_use]
    pub fn status(&self) -> watch::Receiver<PublishStatus> {
        self.shared.status.subscribe()
    }

    /// Returns what the broadcast recorded of the video frame it published at `published`.
    ///
    /// The broadcast moves every source timestamp onto its own clock. A
    /// subscriber that sends a decoded frame's timestamp back lets the
    /// publisher find its own frame with this, without marking the pixels,
    /// and measure the round trip from capture.
    ///
    /// It needs [`VideoEncoding::record_timing`] on the encoding the frame was
    /// published with. Returns `None` without it, for a timestamp this
    /// broadcast did not publish, for one older than the last 512 frames, and
    /// for a pre-encoded source, whose timestamps are published as they are.
    /// The record keeps only timestamps, 32 KiB at most, and no pixels or
    /// encoded data.
    ///
    /// This is a lookup after the fact, for a timestamp a subscriber echoes.
    /// [`video_timings`](Self::video_timings) streams the timing of every
    /// encoded frame instead, per rendition, with its size and whether it is
    /// a keyframe, and needs no setting on the encoding.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn example(broadcast: &moq_ext_publisher::LocalBroadcast, echoed: moq_net::Timestamp) {
    /// // `echoed` is the timestamp of a frame a subscriber decoded and
    /// // reported back, published with `VideoEncoding::record_timing` on.
    /// if let Some(timing) = broadcast.video_timing(echoed) {
    ///     if let (Some(captured), Some(encoded)) = (timing.captured_at, timing.encoded_at) {
    ///         println!("{:?} from capture to the track", encoded - captured);
    ///     }
    /// }
    /// # }
    /// ```
    #[must_use]
    pub fn video_timing(&self, published: moq_net::Timestamp) -> Option<PublishTiming> {
        self.shared.video_timestamps.get(published)
    }

    /// Returns a stream of the timing of each PCM frame the audio publication encodes.
    ///
    /// See [`AudioTimings`] for what it covers and how it keeps up.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example(broadcast: moq_ext_publisher::LocalBroadcast) {
    /// let mut timings = broadcast.audio_timings();
    /// while let Some(timing) = timings.next().await {
    ///     if let Some(captured) = timing.captured_at {
    ///         println!(
    ///             "{:?} from the source to the track",
    ///             timing.encoded_at - captured
    ///         );
    ///     }
    /// }
    /// # }
    /// ```
    #[must_use]
    pub fn audio_timings(&self) -> AudioTimings {
        self.shared
            .audio_timings
            .subscribe(self.shared.finished.clone())
    }

    /// Returns a stream of the timing of each frame a video rendition encodes.
    ///
    /// See [`VideoTimings`] for what it covers and how it keeps up.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example(broadcast: moq_ext_publisher::LocalBroadcast) {
    /// let mut timings = broadcast.video_timings();
    /// while let Some(timing) = timings.next().await {
    ///     println!(
    ///         "{}: {} bytes, {:?} in the encoder",
    ///         timing.rendition,
    ///         timing.encoded_bytes,
    ///         timing.encoded_at - timing.written_at
    ///     );
    /// }
    /// # }
    /// ```
    #[must_use]
    pub fn video_timings(&self) -> VideoTimings {
        self.shared
            .video_timings
            .subscribe(self.shared.finished.clone())
    }

    /// Returns what the broadcast is sending, per rendition.
    #[must_use]
    pub fn stats(&self) -> PublishStats {
        let sent = self.shared.catalog.lock().expect("poisoned").stats();
        self.shared.stats.snapshot(sent)
    }

    /// Returns a reader of the broadcast, for playing it in-process.
    ///
    /// The same as the [`Consume`] impl, without importing the trait:
    /// `RemoteBroadcast::from_local(&broadcast)` plays it.
    #[must_use]
    pub fn consume(&self) -> moq_net::broadcast::Consumer {
        self.shared.producer.consume()
    }

    /// Closes the broadcast for every clone.
    ///
    /// Stops the encoders and lets each finish its track. Then it ends the
    /// catalog and the broadcast, which withdraws the broadcast everywhere it
    /// was published. Returns at once, and [`closed`](Self::closed) waits for
    /// the end. Calling it again does nothing.
    pub fn close(&self) {
        if self.shared.closed.is_cancelled() {
            return;
        }
        self.shared.closed.cancel();
        info!(parent: &self.shared.span, "closing");
        let video = self.shared.video.lock().expect("poisoned").slot.take();
        let audio = self.shared.audio.lock().expect("poisoned").slot.take();
        let shared = Arc::downgrade(&self.shared);
        let finished = self.shared.finished.clone();
        let task = n0_future::task::spawn(async move {
            if let Some(video) = video {
                video.task.finish(FINISH_PATIENCE).await;
            }
            if let Some(audio) = audio {
                audio.task.finish(FINISH_PATIENCE).await;
            }
            if let Some(shared) = shared.upgrade() {
                shared.end();
            }
            finished.cancel();
        });
        *self.shared.closer.lock().expect("poisoned") = Some(AbortOnDropHandle::new(task));
    }

    /// Waits until the broadcast is closed and every track has finished.
    ///
    /// Cancellation safe.
    pub async fn closed(&self) {
        self.shared.finished.cancelled().await;
    }

    /// Fails with [`Error::Closed`] once the broadcast is closed.
    ///
    /// A setter checks while it holds the slot's lock. `close` marks the
    /// broadcast closed before it takes the slots, so a set either fails here
    /// or lands before `close` takes the slot and finishes it. A set that
    /// checked first and locked later could leave a task, and a source such
    /// as a camera, in a closed broadcast.
    fn check_open(&self) -> Result<(), Error> {
        if self.shared.closed.is_cancelled() {
            Err(n0_error::e!(Error::Closed))
        } else {
            Ok(())
        }
    }

    /// Replaces the task in `cell`, which the caller holds locked.
    ///
    /// The new task finishes the old one before it takes the track names. The
    /// status moves to the new generation under the same lock, so a late report
    /// from the old task cannot land on the new slot. The caller claims the
    /// slot first if the change should overtake a pending
    /// [`set_media`](Self::set_media).
    fn replace<E, S, F, Fut>(
        &self,
        medium: Medium,
        cell: &mut SlotCell<E, S>,
        names: Vec<String>,
        source: Option<S>,
        run: F,
    ) where
        F: FnOnce(Job, CancellationToken) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let shared = &self.shared;
        let (tracks, handovers, span) = match medium {
            Medium::Video => (
                &shared.video_tracks,
                shared.video_handovers.clone(),
                info_span!(parent: &shared.span, "video"),
            ),
            // Audio finishes its track on replacement, so nothing is handed over.
            Medium::Audio => (
                &shared.audio_tracks,
                Default::default(),
                info_span!(parent: &shared.span, "audio"),
            ),
        };
        let generation = cell.next_number();
        let handing_over = Arc::new(AtomicBool::new(false));
        let job = Job {
            producer: shared.producer.clone(),
            catalog: shared.catalog.lock().expect("poisoned").clone(),
            clock: shared.clock.clone(),
            timestamps: shared.video_timestamps.clone(),
            tracks: tracks.clone(),
            handovers,
            handing_over: handing_over.clone(),
            stats: shared.stats.clone(),
            reporter: shared.status.begin(medium, generation, &names),
            audio_muted: shared.audio_muted.clone(),
            audio_timings: shared.audio_timings.clone(),
            video_timings: shared.video_timings.clone(),
            predecessor: cell.slot.take().map(|previous| previous.task),
        };
        let task = SlotTask::spawn(span, &shared.closed, handing_over, |stop| run(job, stop));
        cell.slot = Some(Slot {
            generation,
            task,
            source,
        });
    }

    /// Stops the task in `cell`, and lets it finish its tracks in the background.
    fn clear<E, S>(&self, medium: Medium, cell: &mut SlotCell<E, S>) {
        cell.new_claim();
        if let Some(previous) = cell.slot.take() {
            self.shared.status.clear(medium, previous.generation);
            self.retire(medium, previous);
        }
    }

    /// Stops the task in `cell` and shows `reason` as the slot's failure.
    ///
    /// For a track [`set_media`](Self::set_media) leaves out of a file.
    #[cfg(feature = "file")]
    fn leave_out<E, S>(&self, medium: Medium, cell: &mut SlotCell<E, S>, reason: Error) {
        cell.new_claim();
        warn!(parent: &self.shared.span, ?medium, error = %reason, "left out of the file");
        self.shared.status.fail(medium, ByPtr::new(reason));
        if let Some(previous) = cell.slot.take() {
            self.retire(medium, previous);
        }
    }

    /// Lets the task of a removed slot finish its tracks in the background.
    fn retire<S>(&self, medium: Medium, previous: Slot<S>) {
        let mut retiring = self.shared.retiring.lock().expect("poisoned");
        while retiring.try_join_next().is_some() {}
        retiring.spawn(previous.task.finish(FINISH_PATIENCE));
        match medium {
            Medium::Video => self.shared.stats.clear_video(),
            Medium::Audio => self.shared.stats.clear_audio(),
        }
        debug!(parent: &self.shared.span, ?medium, "slot cleared");
    }
}

impl Consume<moq_net::broadcast::Consumer> for LocalBroadcast {
    fn consume(&self) -> moq_net::broadcast::Consumer {
        Self::consume(self)
    }
}

#[cfg(test)]
mod tests;
