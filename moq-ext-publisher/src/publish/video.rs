//! The video publish task: one source, one encoder per rendition.
//!
//! A camera opens only once, and every rendition needs the same picture. Each
//! rendition's encoder reads the source through its own latest-wins handle, so
//! a rendition that falls behind drops frames without stalling the others.
//!
//! A rendition encodes only while someone watches it. The source runs even
//! when nobody watches, because a preview reads the same frames and a
//! publisher expects to see itself before anyone tunes in.
//!
//! Each rendition's track sets `track::Info::refresh`, so a subscriber that
//! joins a long group asks for a new one, and the encoder cuts a keyframe for
//! it, as moq-video's capture does. The catalog declares each encoder's
//! keyframe interval. The source's producer can ask for a keyframe at a frame
//! of its choice with `FrameSender::request_keyframe`, and every rendition
//! cuts at the first frame it encodes after the request.
//!
//! A task that `set_video` replaces hands its rendition tracks to the
//! successor, which encodes the new source into the renditions of the same
//! name. A subscriber keeps its track and sees the new source from the next
//! keyframe on. Renditions the new ladder lacks finish.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use moq_ext_sources::{
    EncodedVideo, Error, SlotState, VideoFrames, VideoSource,
    stats::{RateMeter, Smoothed},
};
use moq_video::encode;
use n0_future::{StreamExt, task::JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, info, info_span, warn};

use super::{
    Job, SourceClock,
    cuts::{Cuts, asked as refresh_asked},
    encoding::{VideoEncoding, VideoRendition},
    pump_frames, report_encoded_end,
    status::{RenditionState, Reporter},
    timings::TimingSender,
};
use crate::{
    VideoFrameTiming,
    stats::{FrameSizes, PublishRecorder, RenditionEntry},
};

/// The name of the one rendition a pre-encoded source publishes.
pub(super) const ENCODED_RENDITION: &str = "video";

/// How many frames an encoder may hold before their timestamps are forgotten.
///
/// A realtime encoder returns a frame's packets with that frame or a few
/// frames later, so this is far more than one ever holds.
const MAX_PENDING: usize = 64;

/// The `track::Info::refresh` ratio a rendition advertises, as moq-video's capture does.
///
/// A joiner asks for a new group once a group's deltas outweigh twice its
/// keyframe, so later joiners start near one. moq-video measured one join a
/// second to cost 10 to 13% more bitrate on realtime encodes, and one every
/// ten seconds about 1%.
const REFRESH: u32 = 2;

/// A rendition's track, left open by a replaced video task for its successor.
pub(super) struct HandedOver {
    producer: encode::Publisher,
    /// The last timestamp published on the track.
    last: Option<moq_net::Timestamp>,
}

/// The tracks a replaced video task left open, by rendition name.
pub(super) type Handovers = Arc<Mutex<HashMap<String, HandedOver>>>;

/// Finishes every track left in `handovers`.
///
/// For a task that stops without a successor, so subscribers see the end.
pub(super) fn finish_handovers(handovers: &Handovers) {
    finish_tracks(std::mem::take(&mut *handovers.lock().expect("poisoned")));
}

/// Finishes handed over tracks that nothing takes over.
fn finish_tracks(tracks: HashMap<String, HandedOver>) {
    for (rendition, handed) in tracks {
        debug!(%rendition, "finishing a track nobody took over");
        if let Err(err) = handed.producer.finish() {
            debug!(%rendition, error = %err, "the track did not finish cleanly");
        }
    }
}

/// Waits until a subscriber wants the track, or fails once it closes.
async fn wanted(demand: &mut moq_net::track::Demand) -> Result<(), moq_net::Error> {
    while !demand.wanted_changed().await? {}
    Ok(())
}

/// Waits until no subscriber wants the track, or it closes.
///
/// Returns `false` if the track closed.
async fn unwanted(demand: &mut moq_net::track::Demand) -> bool {
    loop {
        match demand.wanted_changed().await {
            Ok(true) => {}
            Ok(false) => return true,
            Err(_) => return false,
        }
    }
}

/// Encodes a raw source into every rendition of `encoding`.
pub(super) async fn run_raw(
    mut job: Job,
    source: VideoSource,
    encoding: VideoEncoding,
    stop: CancellationToken,
) {
    let Some(tracks) = job.take_over(&stop).await else {
        return;
    };
    let Job {
        producer,
        catalog,
        clock,
        timestamps,
        handovers,
        handing_over,
        stats,
        reporter,
        video_timings,
        ..
    } = job;
    // Every encoder task holds a share of the track names. Encoder tasks
    // aborted with this one are dropped after it returns, and a replacement
    // must not create its tracks before then.
    let tracks = Arc::new(tracks);
    // The predecessor has finished, so its renditions leave the stats.
    stats.clear_video();

    // Tracks take their size from the source's format. A source that idles
    // until watched, such as a phone camera, produces no frame before a track
    // exists. A frame that is already there refines the size, and a later
    // frame of another size is scaled to the advertised one.
    // Observed, not wanted: this reader only measures the frame rate, and the
    // source is wanted only while a rendition encodes.
    let frames = source.observe();
    let format = source.format();
    let (size, color) = match frames.current() {
        Some(frame) => (frame.size(), frame.surface.color()),
        None => (format.size, None),
    };
    let rate = format.rate;
    // Anchors at the first frame any rendition encodes. The clones share the
    // anchor, so every rendition carries the same timestamp for a picture.
    let mut source_clock = SourceClock::new(clock);
    if encoding.record_timing {
        source_clock = source_clock.recording(timestamps);
    }

    let mut encoders = JoinSet::new();
    let mut last_failure = None;
    let mut fail = |rendition: &str, err: Error| {
        let err = Arc::new(err);
        warn!(%rendition, error = format_args!("{err:#}"), "rendition cannot encode");
        reporter.rendition(rendition, RenditionState::Failed(err.clone().into()));
        last_failure = Some(err);
    };
    let probed = probe_ladder(&encoding, size, rate, color, &mut fail).await;
    // A track the predecessor left goes on with the new source, and its
    // catalog entry follows the parameter sets of the next keyframe. The
    // tracks of renditions this ladder does not publish finish first, so no
    // name is taken twice.
    let (mut inherited, left): (HashMap<_, _>, HashMap<_, _>) =
        std::mem::take(&mut *handovers.lock().expect("poisoned"))
            .into_iter()
            .partition(|(name, _)| probed.iter().any(|(rendition, ..)| rendition.name == *name));
    finish_tracks(left);
    for (rendition, config, published) in probed {
        let (producer, last) = match inherited.remove(&rendition.name) {
            Some(HandedOver { producer, last }) => {
                info!(rendition = %rendition.name, "taking over the rendition's track");
                (producer, last)
            }
            None => match open_track(&producer, &catalog, &rendition.name, &config, published) {
                Ok(producer) => (producer, None),
                Err(err) => {
                    fail(&rendition.name, err);
                    continue;
                }
            },
        };
        info!(rendition = %rendition.name, size = %config.size(), %rate, "publishing video rendition");
        let encoder = Encoder {
            name: rendition.name.as_str().into(),
            producer,
            config,
            frames: source.observe(),
            source: source.clone(),
            clock: source_clock.clone().after(last),
            pending: VecDeque::new(),
            timings: video_timings.clone(),
            carried: Carried::default(),
            handovers: handovers.clone(),
            handing_over: handing_over.clone(),
            _tracks: tracks.clone(),
            interval: frame_interval(rendition, rate),
            reporter: reporter.clone(),
            stats: stats.rendition(&rendition.name),
            stop: stop.clone(),
        };
        encoders.spawn(
            encoder
                .run()
                .instrument(info_span!("rendition", name = %rendition.name)),
        );
    }
    if encoders.is_empty() {
        let failure = last_failure
            .unwrap_or_else(|| Arc::new(Error::invalid("no rendition could be encoded")));
        reporter.slot(SlotState::Failed(failure.into()));
        return;
    }
    reporter.slot(SlotState::Running);
    supervise(
        encoders,
        frames,
        &source,
        &stats,
        &reporter,
        &stop,
        last_failure,
    )
    .await;
}

/// Probes every rendition of `encoding`, and hands the ones that cannot encode to `fail`.
///
/// Every rendition is probed before any is advertised, so the whole ladder
/// reaches the catalog at once. A viewer that read the catalog between two
/// probes would miss the renditions still being probed.
async fn probe_ladder<'a>(
    encoding: &'a VideoEncoding,
    size: moq_video::Size,
    rate: moq_video::FrameRate,
    color: Option<moq_video::Color>,
    fail: &mut impl FnMut(&str, Error),
) -> Vec<(
    &'a VideoRendition,
    encode::Config,
    hang::catalog::VideoConfig,
)> {
    let mut probed = Vec::with_capacity(encoding.renditions.len());
    for rendition in &encoding.renditions {
        let mut config = rendition.encode_config(size, rate, color);
        match probe(&mut config).await {
            Ok(published) => probed.push((rendition, config, published)),
            Err(err) => fail(&rendition.name, err),
        }
    }
    probed
}

/// Creates the track `name` and its catalog entry, described by `published`.
///
/// The catalog declares the encoder's keyframe interval from the start, and
/// the track asks a joining subscriber's media relays to request a fresh group
/// unless `config` names an encoder that cannot cut one.
fn open_track(
    producer: &moq_net::broadcast::Producer,
    catalog: &moq_mux::catalog::Producer,
    name: &str,
    config: &encode::Config,
    published: hang::catalog::VideoConfig,
) -> Result<encode::Publisher, Error> {
    let reserved = catalog.reserve().with_interval(config.effective_join());
    let track_info = reserved
        .track_info(hang::catalog::PRIORITY.video)
        .with_refresh(moq_net::track::Refresh::default().with_ratio(refresh(&config.backend)));
    let track = producer
        .create_track(name, Some(track_info))
        .ok_or_else(|| Error::broadcast(moq_net::Error::Duplicate))?;
    encode::Publisher::new(track, reserved, published).map_err(Error::catalog)
}

/// Returns the refresh ratio a rendition encoded by `kind` advertises.
///
/// moq-video advertises one only when every backend the encoder may open
/// honours a cut, which rules out every automatic choice in a build with the
/// V4L2 encoder. We advertise one unless V4L2 is named: an encoder that
/// cannot cut answers a request with its next scheduled keyframe, which is
/// what a subscriber gets without a refresh.
fn refresh(backend: &encode::Backend) -> Option<u32> {
    (!matches!(backend, encode::Backend::Named(name) if name == "v4l2")).then_some(REFRESH)
}

/// Reads the source for its frame rate while the encoders run, and reports how the slot ends.
///
/// Returns once the source ends, `stop` fires, or every encoder failed.
async fn supervise(
    mut encoders: JoinSet<Option<Arc<Error>>>,
    mut frames: VideoFrames,
    source: &VideoSource,
    stats: &PublishRecorder,
    reporter: &Reporter,
    stop: &CancellationToken,
    mut last_failure: Option<Arc<Error>>,
) {
    let spawned = encoders.len();
    let mut failed = 0;

    // The source frame rate is measured here, the one place that reads every
    // frame. A snapshot drops it once no frame came for a while, and it goes
    // as soon as this stops reading.
    let source_fps = stats.source_fps();
    let mut meter = RateMeter::default();
    loop {
        tokio::select! {
            frame = frames.next() => match frame {
                Some(_) => {
                    if let Some(rates) = meter.tick(0) {
                        source_fps.update(|value| *value = Some(rates));
                    }
                }
                None => break,
            },
            Some(joined) = encoders.join_next() => {
                if let Some(failure) = encoder_failure(joined) {
                    failed += 1;
                    last_failure = Some(failure);
                }
                // Every encoder failed while the source runs on. Nothing is
                // published, and the slot must say so.
                if failed == spawned {
                    source_fps.update(|value| *value = None);
                    let failure = last_failure.clone().expect("counted above");
                    warn!(error = format_args!("{failure:#}"), "no rendition can encode");
                    reporter.slot(SlotState::Failed(failure.into()));
                    return;
                }
            }
            () = stop.cancelled() => break,
        }
    }
    source_fps.update(|value| *value = None);
    // The encoders see the same end or the same stop, and finish their tracks.
    while let Some(joined) = encoders.join_next().await {
        encoder_failure(joined);
    }
    if stop.is_cancelled() {
        return;
    }
    match source.failure() {
        Some(failure) => {
            warn!(error = format_args!("{failure:#}"), "video source failed");
            reporter.slot(SlotState::Failed(failure.into()));
        }
        None => {
            debug!("video source ended");
            reporter.slot(SlotState::Ended);
        }
    }
}

/// Returns why an encoder stopped, if it failed or panicked.
///
/// A failed encoder has already reported itself in its rendition's state.
fn encoder_failure(
    joined: Result<Option<Arc<Error>>, n0_future::task::JoinError>,
) -> Option<Arc<Error>> {
    match joined {
        Ok(failure) => failure,
        Err(err) => {
            warn!(error = %err, "rendition encoder panicked");
            Some(Arc::new(Error::encoder_msg(format!(
                "the encoder task panicked: {err}"
            ))))
        }
    }
}

/// Returns the gap between kept frames for a rendition slower than its source.
fn frame_interval(rendition: &VideoRendition, source: moq_video::FrameRate) -> Option<Duration> {
    let rate = rendition.rate?;
    (rate.as_f64() < source.as_f64()).then(|| Duration::from_secs_f64(1.0 / rate.as_f64()))
}

/// Probes the encoder `config` asks for, falling back to software once if allowed.
///
/// An explicitly named backend is never replaced, so a broken driver shows up
/// as an encoder that does not open.
async fn probe(config: &mut encode::Config) -> Result<hang::catalog::VideoConfig, Error> {
    match config.probe().await {
        Ok(published) => Ok(published),
        Err(err) if fall_back(config, &err) => config.probe().await.map_err(encode_error),
        Err(err) => Err(encode_error(err)),
    }
}

/// Returns whether an encoder of `backend` falls back to software.
fn allows_fallback(backend: &encode::Backend) -> bool {
    matches!(backend, encode::Backend::Auto | encode::Backend::Hardware)
}

/// Switches `config` to the software encoder if its backend allows a fallback.
///
/// Returns whether it switched.
fn fall_back(config: &mut encode::Config, err: &moq_video::Error) -> bool {
    if !allows_fallback(&config.backend) {
        return false;
    }
    warn!(error = %err, "the hardware encoder failed, falling back to software");
    config.backend = encode::Backend::Software;
    true
}

/// Returns every access unit the encoder has ready.
fn received(encoder: &mut encode::Sink) -> Result<Vec<encode::Encoded>, moq_video::Error> {
    let mut encoded = Vec::new();
    while let Some(unit) = encoder.receive()? {
        encoded.push(unit);
    }
    Ok(encoded)
}

/// Converts an encoder failure into the crate's error.
fn encode_error(err: moq_video::Error) -> Error {
    match err {
        moq_video::Error::NoEncoder(tried) => n0_error::e!(Error::NoEncoder { codec: tried }),
        moq_video::Error::UnknownEncoder { codec, .. } => n0_error::e!(Error::NoEncoder {
            codec: format!("{codec:?}")
        }),
        other => Error::encoder(other),
    }
}

/// A frame in an encoder, and the timestamps its packets take.
struct Pending {
    /// The source timestamp, which the encoder stamps the frame's packets with.
    source: moq_net::Timestamp,
    /// The broadcast timestamp the packets are published with.
    mapped: moq_net::Timestamp,
    /// What the rendition saw between the frame before and this one.
    carried: Carried,
    /// The instants a [`VideoFrameTiming`] needs, if the frame is timed.
    note: Option<FrameNote>,
}

/// The instants of a [`VideoFrameTiming`] known before the frame is encoded.
struct FrameNote {
    captured_at: Option<Instant>,
    written_at: Instant,
}

/// What a rendition saw since the frame it encoded last, which the next frame reports.
#[derive(Debug, Clone, Copy, Default)]
struct Carried {
    discontinuity: bool,
    dropped: u64,
    skipped: u64,
}

impl Carried {
    /// Adds a frame that was lost, and what it carried, to what this carries.
    fn lose(&mut self, lost: Self) {
        self.discontinuity |= lost.discontinuity;
        self.dropped += lost.dropped + 1;
        self.skipped += lost.skipped;
    }
}

/// Queues `frame` behind the frames in an encoder, losing the oldest if the queue is full.
///
/// The frame after a lost one carries the loss.
fn admit(pending: &mut VecDeque<Pending>, frame: Pending) {
    if pending.len() == MAX_PENDING
        && let Some(lost) = pending.pop_front()
        && let Some(next) = pending.front_mut()
    {
        next.carried.lose(lost.carried);
    }
    pending.push_back(frame);
}

/// Takes the pending frame the encoder stamped `source` on, if any.
///
/// A realtime encoder returns frames in order, so the frames before it were
/// discarded by the encoder, and the frame carries them as lost.
fn take_frame(pending: &mut VecDeque<Pending>, source: moq_net::Timestamp) -> Option<Pending> {
    let index = pending.iter().position(|frame| frame.source == source)?;
    let mut frame = pending.remove(index)?;
    for lost in pending.drain(..index) {
        frame.carried.lose(lost.carried);
    }
    Some(frame)
}

/// One rendition's encoder.
struct Encoder {
    name: Arc<str>,
    producer: encode::Publisher,
    config: encode::Config,
    /// The source's frames, observed: the encoder wants them only while it encodes.
    frames: VideoFrames,
    source: VideoSource,
    /// Maps source timestamps onto the broadcast clock, shared with the other renditions.
    clock: SourceClock,
    /// The frames in the encoder, oldest first.
    pending: VecDeque<Pending>,
    /// Where the timing of each published frame goes, while a stream exists.
    timings: TimingSender<VideoFrameTiming>,
    /// What the next frame encoded reports of the frames before it.
    carried: Carried,
    /// Where the track goes when a successor takes it over.
    handovers: Handovers,
    /// Set when a successor takes the slot's tracks over.
    handing_over: Arc<AtomicBool>,
    /// The slot's hold on its track names.
    _tracks: Arc<tokio::sync::OwnedMutexGuard<()>>,
    /// The gap between kept frames, for a rendition slower than its source.
    interval: Option<Duration>,
    reporter: Reporter,
    stats: moq_ext_sources::stats::SharedCell<RenditionEntry>,
    stop: CancellationToken,
}

/// How an encoder stopped without failing.
enum Stopped {
    /// The track closed under the encoder, so nothing is left to finish.
    Done,
    /// The source ended or the slot stopped, so the track finishes.
    Finish,
    /// The slot stopped for a successor, which takes the track over.
    HandOver,
}

/// What an encoder waits for next.
enum Next {
    /// A frame from the source.
    Frame(Arc<moq_video::Frame>),
    /// The source ended.
    Ended,
    /// The slot stopped.
    Stopped,
}

impl Encoder {
    /// Encodes while someone watches, until the source ends or the slot stops.
    ///
    /// Reports a failure in the rendition's state and returns it for the slot
    /// to count. A slot that stops for a successor leaves the track open in
    /// the handovers.
    async fn run(mut self) -> Option<Arc<Error>> {
        let err = match self.encode().await {
            Ok(Stopped::Done) => return None,
            Ok(Stopped::Finish) => match self.producer.finish() {
                // Dropping the finished track releases it, as the publisher did.
                Ok(_finished) => return None,
                Err(err) => {
                    // A failed finish already ends the track with its error.
                    let err = Arc::new(Error::broadcast(err));
                    warn!(
                        error = format_args!("{err:#}"),
                        "finishing the rendition failed"
                    );
                    self.reporter
                        .rendition(&self.name, RenditionState::Failed(err.clone().into()));
                    return Some(err);
                }
            },
            Ok(Stopped::HandOver) => {
                debug!(last = ?self.clock.last(), "handing the track over");
                let handed = HandedOver {
                    producer: self.producer,
                    last: self.clock.last(),
                };
                self.handovers
                    .lock()
                    .expect("poisoned")
                    .insert(self.name.to_string(), handed);
                return None;
            }
            Err(err) => err,
        };
        warn!(error = format_args!("{err:#}"), "rendition encoder failed");
        // Aborting the track shows a subscriber the cause instead of a bare
        // reset.
        let cause = moq_net::Error::Transport(format!("{err:#}"));
        let err = Arc::new(err);
        self.reporter
            .rendition(&self.name, RenditionState::Failed(err.clone().into()));
        self.producer.abort(cause);
        Some(err)
    }

    /// Returns whether a successor takes the track over or the track finishes.
    fn stopped(&self) -> Stopped {
        if self.stop.is_cancelled() && self.handing_over.load(Ordering::Acquire) {
            return Stopped::HandOver;
        }
        Stopped::Finish
    }

    /// Encodes frames for as long as someone watches, one demand cycle at a time.
    ///
    /// Returns how the encoder stopped without failing.
    async fn encode(&mut self) -> Result<Stopped, Error> {
        let target = self.config.size();
        self.stats.update(|entry| entry.stats.size = Some(target));

        loop {
            let mut demand = self.producer.demand();
            // Idle until someone subscribes, the source ends, or the slot
            // stops. The track and its catalog entry are already advertised.
            tokio::select! {
                used = wanted(&mut demand) => {
                    // The track was closed or aborted under the encoder, so
                    // there is nothing left to finish.
                    if let Err(err) = used {
                        debug!(error = %err, "the rendition's track closed");
                        return Ok(Stopped::Done);
                    }
                }
                () = self.frames.closed() => return Ok(self.stopped()),
                () = self.stop.cancelled() => return Ok(self.stopped()),
            }

            // Counts as demand on the source while this encodes, so an
            // application camera can idle while nobody watches.
            let _wanted = self.source.want();
            let mut encoder = match encode::Sink::open(&self.config).await {
                Ok(encoder) => encoder,
                Err(err) if fall_back(&mut self.config, &err) => encode::Sink::open(&self.config)
                    .await
                    .map_err(encode_error)?,
                Err(err) => return Err(encode_error(err)),
            };
            self.report_encoder(encoder.name());
            // Per encoder, since a fresh one opens with a keyframe that serves
            // every earlier request.
            let mut cuts = Cuts::opening();
            let mut can_cut = encoder.applied().cut;
            // A keyframe the source's producer asked for, held across the
            // frames a slower rendition skips.
            let mut requested = false;
            // The frames sent while nobody watched are not lost, and the
            // first one encoded follows nothing this rendition published.
            let mut resumed = true;
            self.lose_pending();

            let mut due: Option<moq_net::Timestamp> = None;
            let mut meter = RateMeter::default();
            let mut timing = Smoothed::default();
            let mut sizes = FrameSizes::default();
            loop {
                let next = tokio::select! {
                    // The last viewer left. Mark the gap so the next timestamp
                    // does not stretch this frame across it.
                    open = unwanted(&mut demand) => {
                        if !open {
                            debug!("the rendition's track closed while it encoded");
                            return Ok(Stopped::Done);
                        }
                        self.producer.discontinuity().map_err(Error::broadcast)?;
                        self.stats.update(RenditionEntry::stopped);
                        self.reporter.rendition(&self.name, RenditionState::Idle);
                        break;
                    }
                    frame = self.frames.next() => frame.map_or(Next::Ended, Next::Frame),
                    () = self.stop.cancelled() => Next::Stopped,
                };
                // The source ended or the slot stopped. Drain the encoder, then
                // finish the track so subscribers see a clean end, or leave it
                // open for a successor.
                let frame = match next {
                    Next::Frame(frame) => frame,
                    Next::Ended | Next::Stopped => {
                        self.stats.update(RenditionEntry::stopped);
                        encoder.flush().await.map_err(Error::encoder)?;
                        let mut tail = received(&mut encoder).map_err(Error::encoder)?;
                        self.publish(&mut tail)?;
                        return Ok(self.stopped());
                    }
                };
                requested |= self.frames.keyframe_requested();
                if !std::mem::take(&mut resumed) {
                    self.carried.dropped += self.frames.coalesced();
                }
                let mapped = self.clock.map(frame.timestamp, self.frames.sent_at());
                if self.clock.broke() {
                    self.carried.discontinuity = true;
                    // Open a group so the new source starts with a keyframe. A
                    // backend that cannot cut keeps its own interval.
                    if let Err(err) = encoder.cut().await {
                        debug!(error = %err, "no keyframe at the source's break");
                    }
                }
                if let Some(interval) = self.interval {
                    if due.is_some_and(|due| mapped < due) {
                        self.carried.skipped += 1;
                        continue;
                    }
                    let next = super::micros(mapped) as u64 + interval.as_micros() as u64;
                    due = moq_net::Timestamp::from_micros(next).ok();
                }
                // The encoder labels the stream with one color space and
                // refuses frames in another. A source that idled until watched
                // had no frame to take it from when the track opened, so adopt
                // the first frame's and reopen. A frame of another size, such
                // as one from a phone camera turned to portrait, is scaled on
                // the encoder's thread, which labels an unlabelled frame with
                // the space its own size implies.
                let labelled = self
                    .config
                    .color
                    .unwrap_or_else(|| moq_video::Color::infer(target));
                let color = frame.surface.color().or_else(|| {
                    (frame.size() != target).then(|| moq_video::Color::infer(frame.size()))
                });
                if let Some(color) = color
                    && color != labelled
                {
                    debug!(
                        ?color,
                        ?labelled,
                        "reopening the encoder in the frames' color space"
                    );
                    self.config.color = Some(color);
                    encoder = encode::Sink::open(&self.config)
                        .await
                        .map_err(encode_error)?;
                    self.report_encoder(encoder.name());
                    cuts = Cuts::opening();
                    can_cut = encoder.applied().cut;
                    self.lose_pending();
                }

                // A subscriber that joined over the track's refresh ratio asks
                // for a group past the largest. Opening one here gives it a
                // picture within a frame instead of after the rest of the
                // group. A backend that cannot cut leaves every group to its
                // keyframe interval.
                if cuts.due(can_cut && refresh_asked(&demand))
                    && let Err(err) = encoder.cut().await
                {
                    debug!(error = %err, "no keyframe for a joining subscriber");
                }
                // The source's producer asked for a keyframe at this frame. A
                // backend that cannot cut keys on its interval only.
                if std::mem::take(&mut requested)
                    && can_cut
                    && let Err(err) = encoder.cut().await
                {
                    debug!(error = %err, "no keyframe at the producer's request");
                }

                let started = Instant::now();
                // Taken for every frame, so a timing reports what happened
                // since the frame before it, timed or not. The note is made
                // only while a stream exists.
                let note = self.timings.is_observed().then(|| FrameNote {
                    captured_at: self.frames.sent_at(),
                    written_at: started,
                });
                admit(
                    &mut self.pending,
                    Pending {
                        source: frame.timestamp,
                        mapped,
                        carried: std::mem::take(&mut self.carried),
                        note,
                    },
                );
                let submitted = match encoder.encode(frame).await {
                    Ok(()) => received(&mut encoder),
                    Err(err) => Err(err),
                };
                let mut encoded = match submitted {
                    Ok(encoded) => encoded,
                    Err(err) if fall_back(&mut self.config, &err) => {
                        encoder = encode::Sink::open(&self.config)
                            .await
                            .map_err(encode_error)?;
                        self.report_encoder(encoder.name());
                        cuts = Cuts::opening();
                        can_cut = encoder.applied().cut;
                        // The frame is lost with the failed encoder.
                        self.lose_pending();
                        continue;
                    }
                    Err(err) => return Err(encode_error(err)),
                };
                let took = started.elapsed();
                self.publish(&mut encoded)?;
                let bytes: usize = encoded.iter().map(|packet| packet.payload.len()).sum();
                let rates = meter.tick(bytes as u64);
                let smoothed = timing.record(took);
                self.stats.update(|entry| {
                    entry.record(rates);
                    entry.stats.encode_time = Some(smoothed);
                    for unit in &encoded {
                        sizes.record(
                            &mut entry.stats,
                            unit.payload.len(),
                            unit.keyframe,
                            unit.timestamp,
                        );
                    }
                });
                // A keyframe with another decoder identity, such as a new
                // level after a switch to a larger source, moves the rendition
                // to a newly named track and finishes the old one. Follow the
                // demand of the track the producer writes now.
                // The new track's first frame was a keyframe.
                let moved = self.producer.demand();
                if moved.name() != demand.name() || encoded.iter().any(|unit| unit.keyframe) {
                    cuts.served();
                }
                demand = moved;
                let track = demand.name();
                self.stats.update(|entry| {
                    if entry.stats.track != track {
                        entry.stats.track = track.to_string();
                    }
                });
            }
        }
    }

    /// Reports which encoder backend is running.
    fn report_encoder(&self, encoder: &str) {
        debug!(encoder, "rendition encoding");
        self.reporter.rendition(
            &self.name,
            RenditionState::Encoding {
                encoder: encoder.to_string(),
            },
        );
    }

    /// Counts every frame in the encoder as lost, for an encoder that is dropped or reopened.
    fn lose_pending(&mut self) {
        for lost in self.pending.drain(..) {
            self.carried.lose(lost.carried);
        }
        self.carried.discontinuity = true;
    }

    /// Publishes `encoded` on the broadcast clock, and sends the timing of each timed frame.
    ///
    /// An encoder stamps a packet with the source timestamp of its frame, so
    /// each packet takes what its frame was mapped to. A packet of a frame
    /// that is no longer pending, which a realtime encoder never returns, is
    /// mapped on its own. A realtime encoder returns frames in order, so the
    /// frames pending before a packet's own were discarded by the encoder,
    /// and count as dropped in the packet's timing.
    fn publish(&mut self, encoded: &mut [encode::Encoded]) -> Result<(), Error> {
        for packet in encoded {
            let frame = take_frame(&mut self.pending, packet.timestamp);
            packet.timestamp = match &frame {
                Some(frame) => frame.mapped,
                None => self.clock.map(packet.timestamp, None),
            };
            self.producer.publish(packet).map_err(Error::broadcast)?;
            self.clock.encoded(packet.timestamp);
            let Some(Pending {
                source,
                carried,
                note: Some(note),
                ..
            }) = frame
            else {
                continue;
            };
            self.timings.send(VideoFrameTiming {
                rendition: self.name.clone(),
                source_timestamp: source,
                timestamp: packet.timestamp,
                size: self.config.size(),
                captured_at: note.captured_at,
                written_at: note.written_at,
                encoded_at: Instant::now(),
                encoded_bytes: packet.payload.len() as u64,
                keyframe: packet.keyframe,
                discontinuity: carried.discontinuity,
                dropped: carried.dropped,
                skipped: carried.skipped,
            });
        }
        Ok(())
    }
}

/// Publishes pre-encoded video as the one rendition.
///
/// moq-mux's importers publish it and fill in the catalog rendition from the
/// stream's own parameter sets, so the caller does not describe the stream.
pub(super) async fn run_encoded(mut job: Job, source: EncodedVideo, stop: CancellationToken) {
    let Some(_tracks) = job.take_over(&stop).await else {
        return;
    };
    // The stream describes itself, so it starts its own track.
    finish_handovers(&job.handovers);
    job.stats.clear_video();
    let entry = job.stats.rendition(ENCODED_RENDITION);
    info!("publishing pre-encoded video");
    let mut meter = RateMeter::default();
    // Records the rates and the track name of one published access unit.
    let mut record = |size: usize, track: &str| {
        let rates = meter.tick(size as u64);
        entry.update(|entry| {
            entry.record(rates);
            if entry.stats.track != track {
                entry.stats.track = track.to_string();
            }
        });
    };
    let result = match source {
        EncodedVideo::AnnexB(bytes) => annex_b(&job, bytes, &stop, &mut record).await,
        EncodedVideo::Avc1 { config, frames } => {
            avc1(&job, config, frames, &stop, &mut record).await
        }
        _ => Err(Error::invalid(
            "this kind of pre-encoded video is not supported",
        )),
    };
    entry.update(RenditionEntry::stopped);
    if !stop.is_cancelled() {
        report_encoded_end(&job.reporter, result, "video");
    }
}

/// Publishes H.264 access units with their timestamps until they end or `stop` is cancelled.
///
/// Hands each access unit's size and track to `record`, and returns how
/// many went out.
async fn avc1(
    job: &Job,
    config: bytes::Bytes,
    frames: n0_future::boxed::BoxStream<Result<moq_ext_sources::EncodedFrame, Error>>,
    stop: &CancellationToken,
    record: &mut impl FnMut(usize, &str),
) -> Result<u64, Error> {
    let request = job
        .producer
        .reserve_track(ENCODED_RENDITION)
        .ok_or_else(|| Error::broadcast(moq_net::Error::Duplicate))?;
    let init = moq_mux::import::VideoInit::new(moq_mux::import::VideoFormat::Avc1, config);
    let import = moq_mux::import::Track::video(request, job.catalog.reserve(), init)
        .map_err(Error::catalog)?;
    pump_frames(
        job,
        ENCODED_RENDITION,
        frames,
        import,
        stop,
        |track, size| {
            record(size, &track.name());
            Ok(())
        },
    )
    .await
}

/// Publishes an Annex-B byte stream until it ends or `stop` is cancelled.
///
/// `Split` cuts the bytes into access units, and `Import` publishes them and
/// fills in the catalog rendition from the first SPS. Hands each access
/// unit's size and track to `record`, and returns how many went out.
async fn annex_b(
    job: &Job,
    mut bytes: n0_future::boxed::BoxStream<bytes::Bytes>,
    stop: &CancellationToken,
    record: &mut impl FnMut(usize, &str),
) -> Result<u64, Error> {
    let track = job
        .producer
        .create_track(
            ENCODED_RENDITION,
            Some(job.catalog.track_info(hang::catalog::PRIORITY.video)),
        )
        .ok_or_else(|| Error::broadcast(moq_net::Error::Duplicate))?;
    let mut import =
        moq_mux::codec::h264::Import::new(track, job.catalog.reserve(), Default::default())
            .map_err(Error::catalog)?;
    let mut split = moq_mux::codec::h264::Split::new();
    let mut units = 0u64;
    loop {
        let chunk = tokio::select! {
            chunk = bytes.next() => chunk,
            () = stop.cancelled() => None,
        };
        let Some(chunk) = chunk else { break };
        let frames = split.decode(&chunk, None).map_err(Error::decoder)?;
        if units == 0 && !frames.is_empty() {
            job.report_pre_encoded(ENCODED_RENDITION);
        }
        units += frames.len() as u64;
        let sizes: Vec<usize> = frames.iter().map(|frame| frame.payload.len()).collect();
        import.decode(frames).map_err(Error::decoder)?;
        let track = import.track().name().to_string();
        for size in sizes {
            record(size, &track);
        }
    }
    // The splitter holds the final access unit until the next start code, so
    // the end of the stream has to flush it explicitly.
    let tail = split.flush(None).map_err(Error::decoder)?;
    units += tail.len() as u64;
    import.decode(tail).map_err(Error::decoder)?;
    // Dropping the finished track releases it.
    let _finished = import.finish().map_err(Error::catalog)?;
    Ok(units)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::publish::{TIMESTAMP_HISTORY, TimestampLog, micros};

    fn at(micros: u64) -> moq_net::Timestamp {
        moq_net::Timestamp::from_micros(micros).expect("in range")
    }

    /// A pending frame at `micros` that carries `dropped` lost frames and `skipped` left out.
    fn pending(micros: u64, dropped: u64, skipped: u64) -> Pending {
        Pending {
            source: at(micros),
            mapped: at(micros),
            carried: Carried {
                discontinuity: false,
                dropped,
                skipped,
            },
            note: None,
        }
    }

    /// A frame the encoder returns after frames it discarded counts them, and what they carried, as lost.
    #[test]
    fn a_frame_carries_the_frames_the_encoder_discarded() {
        let mut queue = VecDeque::new();
        let mut first = pending(1, 2, 0);
        first.carried.discontinuity = true;
        admit(&mut queue, first);
        admit(&mut queue, pending(2, 0, 1));
        admit(&mut queue, pending(3, 1, 0));
        admit(&mut queue, pending(4, 0, 0));

        let carried = take_frame(&mut queue, at(3)).expect("pending").carried;
        assert_eq!(
            (carried.dropped, carried.skipped),
            (1 + (1 + 2) + 1, 1),
            "its own, and frames 1 and 2 with what they carried"
        );
        assert!(carried.discontinuity, "frame 1 started over");
        assert_eq!(queue.len(), 1, "only the later frame is left");
        assert!(take_frame(&mut queue, at(9)).is_none());
        assert_eq!(queue.len(), 1, "a packet of no pending frame takes nothing");
    }

    /// A frame lost to a full queue counts towards the frame after it.
    #[test]
    fn a_full_queue_hands_its_oldest_frame_on_as_lost() {
        let mut queue = VecDeque::new();
        for index in 0..=MAX_PENDING as u64 {
            admit(&mut queue, pending(index + 1, index % 2, 0));
        }
        assert_eq!(queue.len(), MAX_PENDING);
        let second = take_frame(&mut queue, at(2)).expect("pending");
        assert_eq!(second.carried.dropped, 1 + 1, "its own, and frame 1");
    }

    #[test]
    fn a_source_clock_keeps_the_source_cadence() {
        let mut source_clock = SourceClock::new(moq_mux::Clock::new());
        let first = source_clock.map(at(1_000_000), None);
        let later = source_clock.map(at(1_033_333), None);
        assert_eq!(micros(later) - micros(first), 33_333);
    }

    /// A camera whose timestamps start at zero after a pattern on a later clock.
    #[test]
    fn a_source_clock_that_goes_back_anchors_again_after_the_last_frame() {
        let mut source_clock = SourceClock::new(moq_mux::Clock::new());
        let pattern = source_clock.map(at(80_000_000), None);
        let camera = source_clock.map(at(20_000), None);
        assert!(camera > pattern, "{camera:?} is not after {pattern:?}");
        assert!(micros(camera) - micros(pattern) < 1_000_000);
        let next = source_clock.map(at(53_333), None);
        assert_eq!(micros(next) - micros(camera), 33_333);
    }

    #[test]
    fn a_source_clock_that_jumps_ahead_anchors_at_the_clock() {
        let mut source_clock = SourceClock::new(moq_mux::Clock::new());
        let first = source_clock.map(at(20_000), None);
        let jumped = source_clock.map(at(3_600_000_000), None);
        assert!(micros(jumped) - micros(first) < 1_000_000);
    }

    /// Every rendition carries the same timestamp for the same picture.
    #[test]
    fn renditions_share_the_offset() {
        let mut first = SourceClock::new(moq_mux::Clock::new());
        let mut second = first.clone();
        assert_eq!(first.map(at(20_000), None), second.map(at(20_000), None));
        assert_eq!(
            first.map(at(90_000_000), None),
            second.map(at(90_000_000), None)
        );
    }

    /// Each clone reports a break once, at its first mapping after it.
    #[test]
    fn every_rendition_learns_of_a_break_once() {
        let mut first = SourceClock::new(moq_mux::Clock::new());
        let mut second = first.clone();
        first.map(at(80_000_000), None);
        second.map(at(80_000_000), None);
        assert!(
            !first.broke() && !second.broke(),
            "the first anchor is no break"
        );
        first.map(at(20_000), None);
        assert!(first.broke());
        assert!(!first.broke(), "a break is reported once");
        assert!(!second.broke(), "the second has not mapped since");
        second.map(at(20_000), None);
        assert!(second.broke());
        assert!(!second.broke());
    }

    /// A successor's first frame lands after what its predecessor published on the track.
    #[test]
    fn a_taken_over_track_goes_on_after_its_last_timestamp() {
        let clock = moq_mux::Clock::new();
        let ahead = at(micros(clock.now()) as u64 + 500_000);
        let mut source_clock = SourceClock::new(clock).after(Some(ahead));
        assert!(source_clock.map(at(0), None) > ahead);
    }

    /// Returns the source timestamp `log` recorded for the frame published at `published`.
    fn source_at(log: &TimestampLog, published: moq_net::Timestamp) -> Option<moq_net::Timestamp> {
        log.get(published).map(|timing| timing.source_timestamp)
    }

    /// A recording source clock finds the source timestamp of each frame it mapped, across a break.
    #[test]
    fn a_recording_source_clock_maps_back_to_the_source() {
        let log = TimestampLog::default();
        let mut source_clock = SourceClock::new(moq_mux::Clock::new()).recording(log.clone());
        let captured = Instant::now();
        let pattern = source_clock.map(at(80_000_000), Some(captured));
        let camera = source_clock.map(at(20_000), None);
        assert_eq!(source_at(&log, pattern), Some(at(80_000_000)));
        assert_eq!(source_at(&log, camera), Some(at(20_000)));
        assert_eq!(
            log.get(pattern).and_then(|logged| logged.captured_at),
            Some(captured)
        );
        assert_eq!(
            source_at(&log, at(1)),
            None,
            "nothing was published at 1 us"
        );
    }

    /// An entry is the two timestamps and two instants the docs promise, and nothing more.
    #[test]
    fn a_timestamp_log_entry_is_64_bytes() {
        assert_eq!(
            std::mem::size_of::<(moq_net::Timestamp, crate::PublishTiming)>(),
            64
        );
    }

    /// The first rendition to publish a frame records when it left the encoder.
    #[test]
    fn the_timestamp_log_keeps_the_first_encoded_instant() {
        let log = TimestampLog::default();
        let mut source_clock = SourceClock::new(moq_mux::Clock::new()).recording(log.clone());
        let published = source_clock.map(at(20_000), None);
        assert_eq!(log.get(published).and_then(|l| l.encoded_at), None);
        let first = Instant::now();
        log.encoded(published, first);
        log.encoded(published, first + Duration::from_millis(5));
        assert_eq!(log.get(published).and_then(|l| l.encoded_at), Some(first));
        // A frame the log never mapped is not added.
        log.encoded(at(1), first);
        assert_eq!(source_at(&log, at(1)), None);
    }

    /// A frame a slower rendition publishes after a newer one lands in order, once.
    #[test]
    fn the_timestamp_log_takes_a_late_frame_in_order() {
        let log = TimestampLog::default();
        log.record(at(10), at(1), None);
        log.record(at(30), at(3), None);
        log.record(at(20), at(2), None);
        log.record(at(20), at(99), None);
        assert_eq!(
            source_at(&log, at(20)),
            Some(at(2)),
            "the first record wins"
        );
        assert_eq!(source_at(&log, at(30)), Some(at(3)));
        assert_eq!(source_at(&log, at(25)), None);
    }

    #[test]
    fn the_timestamp_log_forgets_the_oldest_frames() {
        let log = TimestampLog::default();
        let count = TIMESTAMP_HISTORY as u64 + 10;
        for micros in 1..=count {
            log.record(at(micros), at(micros + 7), None);
        }
        assert_eq!(log.0.lock().expect("poisoned").len(), TIMESTAMP_HISTORY);
        assert_eq!(source_at(&log, at(10)), None);
        assert_eq!(source_at(&log, at(11)), Some(at(18)), "the oldest kept");
        assert_eq!(source_at(&log, at(count)), Some(at(count + 7)));
    }

    /// Every rendition asks joiners' media relays for a fresh group, unless it names the V4L2 encoder.
    #[test]
    fn a_rendition_advertises_a_refresh_unless_its_encoder_cannot_cut() {
        assert_eq!(refresh(&encode::Backend::Auto), Some(REFRESH));
        assert_eq!(refresh(&encode::Backend::Software), Some(REFRESH));
        assert_eq!(
            refresh(&encode::Backend::Named("vaapi".into())),
            Some(REFRESH)
        );
        assert_eq!(refresh(&encode::Backend::Named("v4l2".into())), None);
    }

    #[test]
    fn only_an_open_choice_allows_fallback() {
        assert!(allows_fallback(&encode::Backend::Auto));
        assert!(allows_fallback(&encode::Backend::Hardware));
        assert!(!allows_fallback(&encode::Backend::Software));
        assert!(!allows_fallback(&encode::Backend::Named("vaapi".into())));
    }

    #[test]
    fn a_slower_rendition_keeps_every_other_frame() {
        let fps = |n| moq_video::FrameRate::new(n, 1).expect("valid");
        let half = VideoRendition {
            rate: Some(fps(15)),
            ..VideoRendition::new("half")
        };
        assert_eq!(
            frame_interval(&half, fps(30)),
            Some(Duration::from_secs_f64(1.0 / 15.0))
        );
        assert_eq!(frame_interval(&VideoRendition::new("full"), fps(30)), None);
    }
}
