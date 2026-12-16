//! Opened video and audio sources.
//!
//! A source is already open when the application gets it. Opening is async
//! and fails if the device does not open, so a missing camera is an error
//! where the application asked for it. Each device lives on its own thread,
//! because platform capture objects are often not `Send`. Only frames cross
//! threads.

#[cfg(feature = "file")]
use std::path::Path;
use std::sync::Arc;

use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
#[cfg(feature = "capture")]
use tracing::info;
use tracing::{debug, warn};

#[cfg(feature = "file")]
pub use self::media_file::{AudioInfo, MediaFile, MediaInfo, VideoFileConfig, VideoInfo};
#[cfg(all(target_os = "linux", feature = "rpicam"))]
pub use self::rpicam::RpicamConfig;
pub(crate) use self::sender::Demand;
pub use self::{
    ring::{AudioRing, PushError},
    sender::{DemandGuard, FrameSender, PcmFanout, PcmFrame, WeakPcmFanout},
    switch::VideoSwitch,
};
use crate::{
    Error, audio,
    frames::{FrameReader, FrameSlot, VideoFrames},
    video,
};

#[cfg(feature = "capture")]
mod capture;
#[cfg(feature = "file")]
mod file;
#[cfg(feature = "pattern")]
mod generator;
#[cfg(feature = "file")]
mod media_file;
mod ring;
#[cfg(all(target_os = "linux", feature = "rpicam"))]
mod rpicam;
mod scaled;
mod sender;
mod switch;

/// How many PCM frames a broadcast may lag before it loses the oldest.
///
/// Sources deliver 10 to 60 ms per frame, so this is one to six seconds of
/// audio.
const PCM_BUFFER: usize = 100;

/// The size and cadence of a raw video source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFormat {
    /// The picture size.
    pub size: video::Size,
    /// The frame rate.
    pub rate: video::FrameRate,
}

/// The sample rate and speaker layout of a raw audio source.
///
/// Samples are interleaved 32-bit floats in `-1.0..=1.0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    /// Samples per second per channel.
    pub sample_rate: u32,
    /// The channels and their order.
    pub layout: audio::Layout,
}

/// What keeps a source's producer running, dropped with the last handle.
#[derive(Debug)]
enum Driver {
    /// A thread that watches the stop token.
    Thread,
    /// A task on a thread of its own, for capture objects that cannot move.
    #[cfg(any(feature = "capture", all(target_os = "linux", feature = "rpicam")))]
    Local(crate::local_task::LocalTask),
    /// A camera's capture thread, which the next camera open waits for once dropped.
    #[cfg(feature = "capture")]
    Camera(capture::Camera),
    /// Nothing: the application pushes.
    Pushed,
    /// A task that derives frames from another source, which it keeps running.
    Derived {
        input: VideoSource,
        _task: n0_future::task::AbortOnDropHandle<()>,
    },
}

/// The shared half of a [`VideoSource`].
#[derive(Debug)]
struct VideoInner {
    label: String,
    format: VideoFormat,
    frames: FrameReader,
    demand: Demand,
    stop: CancellationToken,
    driver: Driver,
}

impl Drop for VideoInner {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// A raw video source running on its own thread.
///
/// Capture runs while any clone exists, including the clone a broadcast holds.
/// Any number of broadcasts and previews can read it at once. Encoding runs
/// only while something wants the frames. Cheap to clone.
#[derive(Debug, Clone)]
pub struct VideoSource {
    inner: Arc<VideoInner>,
}

/// Returns the capture source of the main screen, as [`VideoSource::screen`] opens it.
///
/// In a Wayland session on Linux with the `pipewire` feature, this is the
/// desktop portal's screen picker. Elsewhere it is the main display, which
/// [`VideoSource::capture`] still tries through the portal first on an X11
/// session with that feature. Use it to set a size or a rate on the capture
/// config of a screen. The portal's selection keeps no grant across runs;
/// use a `PortalGrant`'s selection for that.
#[cfg(feature = "capture")]
#[must_use]
pub fn screen_source() -> video::capture::Source {
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        use video::capture::portal::{Kind, Selection};
        return video::capture::Source::Portal(Selection::new(Kind::Screen));
    }
    video::capture::Source::Display(video::capture::DisplaySelection::default())
}

impl VideoSource {
    fn new(
        label: impl Into<String>,
        format: VideoFormat,
        frames: FrameReader,
        stop: CancellationToken,
        driver: Driver,
    ) -> Self {
        Self::with_demand(label, format, frames, stop, driver, Demand::default())
    }

    /// As [`new`](Self::new), with a demand its driver already watches.
    fn with_demand(
        label: impl Into<String>,
        format: VideoFormat,
        frames: FrameReader,
        stop: CancellationToken,
        driver: Driver,
        demand: Demand,
    ) -> Self {
        Self {
            inner: Arc::new(VideoInner {
                label: label.into(),
                format,
                frames,
                demand,
                stop,
                driver,
            }),
        }
    }

    /// Opens the camera, display or window that `config.source` names.
    ///
    /// Returns once the device has produced a frame. An opened camera that
    /// produces none within 10 seconds fails, any other device within 30
    /// seconds. A permission dialog the platform shows while the device opens
    /// does not count against that time.
    ///
    /// A camera first waits, for at most 3 seconds, until every camera source
    /// dropped before this call has closed its device, so a switch back to the
    /// same camera does not fail as busy. Drop the old source before opening
    /// its replacement. A capture that does not let go in time is stuck in a
    /// read: the open proceeds without it, and that thread may hold its device
    /// until the read returns. A V4L2 read gives up after a second, but a Media
    /// Foundation read on Windows has no timeout.
    ///
    /// With the `pipewire` feature on Linux, the defaults go through PipeWire
    /// first. The default camera is PipeWire's, which shares the device with
    /// other applications, and the default V4L2 device opens if it does not.
    /// The default display is the one the user picks in the desktop portal's
    /// screen-sharing dialog. On an X11 session the main X11 display opens if
    /// the portal is unavailable. On Wayland there is no fallback, because X11
    /// capture there sees only XWayland's windows.
    ///
    /// A window or display that settles at a new size, or a device that
    /// changes its format, is reopened behind the same source, so its frames
    /// go on at the new size while [`format`](Self::format) keeps the size it
    /// opened at. The source fails if the reopen does not succeed after a few
    /// attempts, and ends when the user stops sharing, the window closes or
    /// the device goes away.
    ///
    /// Cancellation safe: dropping the future stops the thread and releases
    /// the device.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Device`] if the device does not open or produces no
    /// frame.
    #[cfg(feature = "capture")]
    pub async fn capture(config: video::capture::Config) -> Result<Self, Error> {
        if matches!(config.source, video::capture::Source::Camera(_)) {
            capture::settle().await;
        }
        #[cfg(all(target_os = "linux", feature = "pipewire"))]
        let mut config = config;
        #[cfg(all(target_os = "linux", feature = "pipewire"))]
        if let Some(preferred) = capture::pipewire_default(&config.source) {
            let mut pipewire = config.clone();
            pipewire.source = preferred;
            match Self::capture_device(pipewire).await {
                Ok(source) => return Ok(source),
                Err(err) if !capture::falls_back(&config.source, &err) => return Err(err),
                Err(err) => info!(
                    error = format_args!("{err:#}"),
                    source = ?config.source,
                    "PipeWire did not open the default source, trying the fallback"
                ),
            }
            config.source = capture::fallback(config.source);
        }
        Self::capture_device(config).await
    }

    /// Opens camera `id` at its default mode, or the default camera for `None`.
    ///
    /// The ids are the ones `moq_video::capture::cameras` reports. For a size
    /// or a rate, build a `capture::Config` and call
    /// [`capture`](Self::capture).
    ///
    /// # Errors
    ///
    /// As [`capture`](Self::capture).
    #[cfg(feature = "capture")]
    pub async fn camera(id: Option<String>) -> Result<Self, Error> {
        let mut config = video::capture::Config::default();
        config.source = video::capture::Source::Camera(id);
        Self::capture(config).await
    }

    /// Opens the main screen at its own size.
    ///
    /// Opens [`screen_source`]: on Wayland in a build with the `pipewire`
    /// feature, the user picks the screen in the desktop portal's dialog,
    /// since Wayland refuses a direct display capture. The portal asks on
    /// each call; see
    /// [`OpenOptions::with_portal_grants`](crate::spec::OpenOptions::with_portal_grants)
    /// to keep the grant.
    ///
    /// # Errors
    ///
    /// As [`capture`](Self::capture), and fails on Wayland without the
    /// `pipewire` feature.
    #[cfg(feature = "capture")]
    pub async fn screen() -> Result<Self, Error> {
        let mut config = video::capture::Config::default();
        config.source = screen_source();
        Self::capture(config).await
    }

    /// Opens exactly the device `config` names.
    #[cfg(feature = "capture")]
    async fn capture_device(config: video::capture::Config) -> Result<Self, Error> {
        let slot = FrameSlot::new();
        let reader = slot.reader();
        let stop = CancellationToken::new();
        let (format, driver) = capture::open(config, slot, stop.clone()).await?;
        Ok(Self::new("capture", format, reader, stop, driver))
    }

    /// Returns a generated test pattern at `size` and `rate`.
    ///
    /// The pattern shows a sweeping bar, a frame counter and a clock. A marker
    /// flashes in step with the beep of [`AudioSource::test_pattern`].
    ///
    /// # Errors
    ///
    /// Fails if the thread that draws the pattern cannot be started.
    #[cfg(feature = "pattern")]
    pub fn test_pattern(size: video::Size, rate: video::FrameRate) -> Result<Self, Error> {
        Self::spawn_generator(
            "test-pattern",
            VideoFormat { size, rate },
            move |slot, stop| {
                generator::run_pattern(size, rate, slot, stop);
            },
        )
    }

    /// Returns a diagonal gradient at `size` and `rate` that shifts every frame.
    ///
    /// Cheap to draw, and different in every frame, so a stalled pipeline does
    /// not look like a working one. Unlike [`test_pattern`](Self::test_pattern),
    /// it carries no clock or counter.
    ///
    /// # Errors
    ///
    /// Fails if the thread that draws the gradient cannot be started.
    #[cfg(feature = "pattern")]
    pub fn test_gradient(size: video::Size, rate: video::FrameRate) -> Result<Self, Error> {
        Self::spawn_generator(
            "test-gradient",
            VideoFormat { size, rate },
            move |slot, stop| {
                generator::run_gradient(size, rate, slot, stop);
            },
        )
    }

    /// Returns a bouncing square on a drifting hue at `size` and `rate`.
    ///
    /// Draws [`BouncePattern`](crate::BouncePattern) at each frame's media time.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidConfig`] if a dimension of `size` is zero or
    /// odd, and if the thread that draws the pattern cannot be started.
    #[cfg(feature = "pattern")]
    pub fn test_bounce(size: video::Size, rate: video::FrameRate) -> Result<Self, Error> {
        let pattern = crate::BouncePattern::new(size)?;
        Self::spawn_generator(
            "test-bounce",
            VideoFormat { size, rate },
            move |slot, stop| {
                generator::run_bounce(&pattern, rate, slot, stop);
            },
        )
    }

    /// Returns a source whose pictures `run` draws into a slot on a thread named `name`.
    ///
    /// `run` returns once its token is cancelled.
    ///
    /// # Errors
    ///
    /// Fails if the thread cannot be started.
    #[cfg(feature = "pattern")]
    fn spawn_generator(
        name: &'static str,
        format: VideoFormat,
        run: impl FnOnce(FrameSlot, CancellationToken) + Send + 'static,
    ) -> Result<Self, Error> {
        let slot = FrameSlot::new();
        let reader = slot.reader();
        let stop = CancellationToken::new();
        let token = stop.clone();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || run(slot, token))?;
        Ok(Self::new(name, format, reader, stop, Driver::Thread))
    }

    /// Returns a source fed by the returned sender.
    ///
    /// The source ends when every sender is dropped. `format` describes what
    /// the sender will push, and a broadcast advertises its size. A frame of
    /// another size is scaled to the rendition's.
    ///
    /// The source keeps only the newest frame: a push replaces a frame that no
    /// reader has taken yet, and never blocks or queues. A producer can push at
    /// its own rate, such as from a render loop, and a reader that samples on
    /// its own schedule gets the newest picture with
    /// [`VideoFrames::newest_at`].
    ///
    /// An application may switch devices while it pushes. Timestamps only have
    /// to rise within one device's run: a broadcast re-anchors a timeline that
    /// goes back or jumps far ahead, and starts a new group there.
    #[must_use]
    pub fn push(format: VideoFormat) -> (FrameSender<video::Frame>, Self) {
        let slot = FrameSlot::new();
        let reader = slot.reader();
        let stop = CancellationToken::new();
        let source = Self::new("push", format, reader, stop.clone(), Driver::Pushed);
        let sender = FrameSender::new(Arc::new(slot), stop, source.inner.demand.clone());
        (sender, source)
    }

    /// Runs `run` on a dedicated thread that feeds the source.
    ///
    /// Use it for thread-bound platform objects. The thread has a
    /// current-thread Tokio runtime entered, so `run` can drive async code
    /// with `tokio::runtime::Handle::current().block_on`. The source ends once
    /// `run` returns and every clone of its sender is dropped. If `run` fails,
    /// the source fails with its error. `run` should return once
    /// [`FrameSender::push`] reports [`SourceClosed`](crate::SourceClosed).
    ///
    /// # Errors
    ///
    /// Fails if the thread or its runtime cannot be started.
    pub fn spawn<F>(name: &str, format: VideoFormat, run: F) -> Result<Self, Error>
    where
        F: FnOnce(FrameSender<video::Frame>) -> Result<(), Error> + Send + 'static,
    {
        let slot = FrameSlot::new();
        let stop = CancellationToken::new();
        let source = Self::new(name, format, slot.reader(), stop.clone(), Driver::Thread);
        let sender = FrameSender::new(Arc::new(slot.clone()), stop, source.inner.demand.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let thread_name = name.to_string();
        std::thread::Builder::new()
            .name(thread_name.clone())
            .spawn(move || {
                let _entered = runtime.enter();
                match run(sender) {
                    Ok(()) => debug!(source = %thread_name, "video source ended"),
                    Err(err) => {
                        warn!(source = %thread_name, error = format_args!("{err:#}"), "video source failed");
                        slot.fail(Arc::new(err));
                    }
                }
            })?;
        Ok(source)
    }

    /// Starts the Raspberry Pi camera through `rpicam-vid`, for raw pictures.
    ///
    /// The width is rounded up to one libcamera writes without row padding, so
    /// [`format`](Self::format) may be a few columns wider than asked for. For
    /// the camera's hardware H.264, use [`rpicam_h264`].
    ///
    /// Cancellation safe: dropping the future kills the subprocess.
    ///
    /// # Errors
    ///
    /// Fails if `rpicam-vid` is not installed or cannot open the camera.
    #[cfg(all(target_os = "linux", feature = "rpicam"))]
    pub async fn rpicam(config: RpicamConfig) -> Result<Self, Error> {
        let slot = FrameSlot::new();
        let reader = slot.reader();
        let stop = CancellationToken::new();
        let (format, task) = rpicam::open_raw(config, slot, stop.clone()).await?;
        Ok(Self::new(
            "rpicam",
            format,
            reader,
            stop,
            Driver::Local(task),
        ))
    }

    /// Returns the source's frames, for a local preview or a QR scanner.
    ///
    /// Every call returns a handle onto the same stream. The handle counts as
    /// demand, which [`FrameSender::demand`] reports, until it and its clones
    /// are dropped, so a source that idles until wanted produces frames for
    /// it. Reading it does not encode.
    #[must_use]
    pub fn frames(&self) -> VideoFrames {
        self.observe().wanting(self.want())
    }

    /// Returns the source's frames without counting as demand.
    ///
    /// For a reader that wants the frames only some of the time, and holds a
    /// [`want`](Self::want) guard while it does. A publisher's encoder reads
    /// the source this way, and wants it only while somebody watches. A
    /// source that idles until wanted produces nothing for this handle alone.
    #[must_use]
    pub fn observe(&self) -> VideoFrames {
        self.inner.frames.frames()
    }

    /// Returns the format the source opened at.
    ///
    /// It may differ from what the config asked for. Frames can come at
    /// another size later, such as from a captured window that was resized,
    /// so a consumer that cares takes the size from each frame.
    #[must_use]
    pub fn format(&self) -> VideoFormat {
        self.inner.format
    }

    /// Registers a consumer that wants frames, for [`FrameSender::demand`].
    ///
    /// The demand lasts until the guard is dropped. A handle from
    /// [`frames`](Self::frames) already holds one, so this is only for a
    /// reader from [`observe`](Self::observe).
    pub fn want(&self) -> DemandGuard {
        self.inner.demand.acquire()
    }

    /// Returns why the source stopped, if it failed.
    #[must_use]
    pub fn failure(&self) -> Option<Arc<Error>> {
        self.inner.frames.failure()
    }

    /// Returns a short name of the source, for logs.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.inner.label
    }

    /// Returns a future that resolves once the source has closed its device.
    ///
    /// The device closes on the capture thread after the last handle is
    /// dropped. Bound the wait: a thread stuck in a read lets go only once the
    /// read returns, which takes up to a second on V4L2 and has no limit for
    /// Media Foundation on Windows. Resolves at once for a source without a
    /// device. [`capture`](Self::capture) already waits for dropped cameras,
    /// so this is for a device something other than this crate opens next.
    pub fn released(&self) -> WaitForCancellationFutureOwned {
        match &self.inner.driver {
            #[cfg(any(feature = "capture", all(target_os = "linux", feature = "rpicam")))]
            Driver::Local(task) => task.released().cancelled_owned(),
            #[cfg(feature = "capture")]
            Driver::Camera(camera) => camera.released().cancelled_owned(),
            Driver::Derived { input, .. } => input.released(),
            Driver::Thread | Driver::Pushed => {
                let released = CancellationToken::new();
                released.cancel();
                released.cancelled_owned()
            }
        }
    }
}

/// Starts the Raspberry Pi camera's hardware H.264 through `rpicam-vid`.
///
/// This is the cheapest thing a Pi Zero can publish: no raw pipe and no second
/// encode. The returned Annex-B stream goes to
/// `LocalBroadcast::set_encoded_video`, and dropping it kills the subprocess.
///
/// # Errors
///
/// Fails if `rpicam-vid` is not installed or cannot be started.
#[cfg(all(target_os = "linux", feature = "rpicam"))]
pub fn rpicam_h264(config: RpicamConfig) -> Result<crate::EncodedVideo, Error> {
    rpicam::open_encoded(config).map(crate::EncodedVideo::AnnexB)
}

/// What a file source does when it reaches the end of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileEnd {
    /// Ends the source.
    Stop,
    /// Starts the file again from the beginning.
    Restart,
}

impl FileEnd {
    /// Returns [`Restart`](Self::Restart) for a file that loops, and [`Stop`](Self::Stop) otherwise.
    #[must_use]
    pub fn looping(looping: bool) -> Self {
        if looping { Self::Restart } else { Self::Stop }
    }
}

/// What an audio source produces.
#[derive(Debug)]
pub enum AudioKind {
    /// A microphone, opened by the publication that encodes it.
    #[cfg(feature = "capture")]
    Microphone(audio::capture::Config),
    /// PCM, fanned out to every broadcast that reads it.
    ///
    /// The fan-out is weak, so the source ends when its producer drops the
    /// sender.
    Pcm {
        /// The sample rate and layout of every frame.
        format: AudioFormat,
        /// The fan-out a broadcast subscribes to, held weakly.
        fanout: WeakPcmFanout,
    },
}

/// The shared half of an [`AudioSource`].
#[derive(Debug)]
struct AudioInner {
    label: &'static str,
    kind: AudioKind,
    demand: Demand,
    stop: CancellationToken,
    _driver: Driver,
}

impl Drop for AudioInner {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// A raw audio source.
///
/// Runs while any clone exists, until its input ends: a file that does not
/// loop, a push source whose senders are gone, or a ring that is dropped.
/// Cheap to clone. Every broadcast it feeds reads all of its samples.
#[derive(Debug, Clone)]
pub struct AudioSource {
    inner: Arc<AudioInner>,
}

impl AudioSource {
    fn new(label: &'static str, kind: AudioKind, stop: CancellationToken, driver: Driver) -> Self {
        Self {
            inner: Arc::new(AudioInner {
                label,
                kind,
                demand: Demand::default(),
                stop,
                _driver: driver,
            }),
        }
    }

    /// Registers a broadcast that publishes this source.
    // Hidden because only moq-ext-publisher reads an audio source. An
    // application publishes it with `LocalBroadcast::set_audio`.
    #[doc(hidden)]
    pub fn want(&self) -> DemandGuard {
        self.inner.demand.acquire()
    }

    /// Creates a microphone source.
    ///
    /// The device opens only when `LocalBroadcast::set_audio` publishes the
    /// source. A failure then shows in that broadcast's status, and the audio
    /// slot stays failed until the next `set_audio`: a failed microphone is
    /// not opened again. The same source set on two broadcasts opens the
    /// device twice.
    ///
    /// For echo cancellation, set `config.aec` to the canceller of the
    /// speaker's engine, from `playback::Engine::canceller`. Only one open
    /// microphone attaches to it at a time, and a publication that replaces
    /// this one attaches once this one has closed.
    ///
    /// Cancellation safe: dropping the future only abandons the device query.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Device`] if no microphone matches the config.
    #[cfg(feature = "capture")]
    pub async fn microphone(config: audio::capture::Config) -> Result<Self, Error> {
        if let audio::capture::Source::Microphone(wanted) = &config.source {
            let devices = audio::capture::devices().await.map_err(Error::device)?;
            let found = match wanted {
                Some(id) => devices.iter().any(|device| &device.id == id),
                None => !devices.is_empty(),
            };
            if !found {
                return Err(Error::device_msg(match wanted {
                    Some(id) => format!("no microphone with the id {id}"),
                    None => "this machine has no microphone".to_string(),
                }));
            }
        }
        #[cfg(feature = "aec")]
        let echo_cancellation = config.aec.is_some();
        #[cfg(not(feature = "aec"))]
        let echo_cancellation = false;
        info!(source = ?config.source, echo_cancellation, "microphone ready");
        Ok(Self::microphone_unchecked(config))
    }

    /// Wraps a microphone config without looking for the device.
    ///
    /// A missing device then shows only when a broadcast publishes the source.
    #[cfg(feature = "capture")]
    #[must_use]
    pub fn microphone_unchecked(config: audio::capture::Config) -> Self {
        Self::new(
            "microphone",
            AudioKind::Microphone(config),
            CancellationToken::new(),
            Driver::Pushed,
        )
    }

    /// Decodes an audio file in real time.
    ///
    /// `at_end` says whether the source ends with the file or starts it again.
    /// Reads WAV, MP3, and the AAC of an MP4 file, which goes through
    /// [`MediaFile::audio`]. The file is probed before this returns, and
    /// decoding starts on its own thread.
    ///
    /// Cancellation safe: dropping the future stops the decode thread.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be read, holds no audio track, or uses a codec
    /// this build cannot decode.
    #[cfg(feature = "file")]
    pub async fn file(path: impl AsRef<Path>, at_end: FileEnd) -> Result<Self, Error> {
        let path = path.as_ref().to_path_buf();
        if media_file::is_mp4(&path).await {
            return MediaFile::open(&path).await?.with_end(at_end).audio();
        }
        let probed = path.clone();
        let format = tokio::task::spawn_blocking(move || file::probe(&probed))
            .await
            .map_err(|err| Error::device_msg(format!("the file reader failed: {err}")))??;
        Self::spawn("audio-file", format, move |sender| {
            file::decode_loop(&path, at_end, &sender)
        })
    }

    /// Returns a steady sine tone at `hz`, at 48 kHz in `layout`.
    ///
    /// # Errors
    ///
    /// Fails if the thread that generates the tone cannot be started.
    #[cfg(feature = "pattern")]
    pub fn tone(hz: f32, layout: audio::Layout) -> Result<Self, Error> {
        Self::generated("tone", f64::from(hz), layout, generator::Gate::Continuous)
    }

    /// Returns the beeping tone that goes with [`VideoSource::test_pattern`].
    ///
    /// It beeps for a tenth of a second every second, on the timeline the
    /// pattern's marker flashes on, so a viewer can check lip sync.
    ///
    /// # Errors
    ///
    /// Fails if the thread that generates the tone cannot be started.
    #[cfg(feature = "pattern")]
    pub fn test_pattern(layout: audio::Layout) -> Result<Self, Error> {
        Self::generated("test-pattern", generator::BEEP_HZ, layout, generator::BEEP)
    }

    /// Returns a tone at `hz`, gated by `gate`, on a thread named `name`.
    #[cfg(feature = "pattern")]
    fn generated(
        name: &'static str,
        hz: f64,
        layout: audio::Layout,
        gate: generator::Gate,
    ) -> Result<Self, Error> {
        let format = AudioFormat {
            sample_rate: generator::TONE_RATE,
            layout,
        };
        Self::spawn(name, format, move |sender| {
            generator::run_tone(hz, format, gate, &sender);
            Ok(())
        })
    }

    /// Returns a source fed by the returned sender.
    ///
    /// The source ends when every sender is dropped. A broadcast that falls
    /// more than a few seconds behind loses the oldest frames and counts them
    /// in its stats. The sender's demand is true while a broadcast publishes
    /// the source.
    #[must_use]
    pub fn push(format: AudioFormat) -> (FrameSender<audio::Frame>, Self) {
        Self::pcm("push", format, Driver::Pushed)
    }

    /// Runs `run` on a dedicated thread named `name` that feeds the source.
    ///
    /// As [`VideoSource::spawn`], for PCM in `format`. The source ends once
    /// `run` returns and every clone of its sender is dropped. An error of
    /// `run` is logged. `run` should return once [`FrameSender::push`]
    /// reports [`SourceClosed`](crate::SourceClosed).
    ///
    /// # Errors
    ///
    /// Fails if the thread cannot be started.
    pub fn spawn<F>(name: &'static str, format: AudioFormat, run: F) -> Result<Self, Error>
    where
        F: FnOnce(FrameSender<audio::Frame>) -> Result<(), Error> + Send + 'static,
    {
        let (sender, source) = Self::pcm(name, format, Driver::Thread);
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || match run(sender) {
                Ok(()) => debug!(source = name, "audio source ended"),
                Err(err) => {
                    warn!(
                        source = name,
                        error = format_args!("{err:#}"),
                        "audio source failed"
                    );
                }
            })?;
        Ok(source)
    }

    /// Returns a source fed from an audio callback through the returned ring.
    ///
    /// For an application that runs its own audio device, such as a game
    /// engine. [`AudioRing::push`] never allocates, locks, or blocks, so it
    /// can run on the device's real-time callback, where
    /// [`push`](Self::push) cannot. It hands samples and their timestamps
    /// instead of [`audio::Frame`]s. A thread of the source drains the ring
    /// every 5 ms and feeds every broadcast as [`push`](Self::push) does. A
    /// packet the full ring refuses, or a jump in the pushed timestamps,
    /// shows downstream as a gap in the timestamps.
    ///
    /// The source ends when the ring is dropped. Once every handle to the
    /// source is dropped, the ring's pushes return
    /// [`PushError::Closed`].
    ///
    /// # Errors
    ///
    /// Fails if the drain thread cannot be started.
    pub fn ring(format: AudioFormat) -> Result<(AudioRing, Self), Error> {
        let (ring, drain) = ring::ring(format);
        let (fanout, stop, source) = Self::pcm_fanout("ring", format, Driver::Thread);
        std::thread::Builder::new()
            .name("audio-ring".into())
            .spawn(move || drain.run(fanout, stop))?;
        Ok((ring, source))
    }

    /// Returns a PCM source in `format` and the sender that feeds it.
    fn pcm(
        label: &'static str,
        format: AudioFormat,
        driver: Driver,
    ) -> (FrameSender<audio::Frame>, Self) {
        let (fanout, stop, source) = Self::pcm_fanout(label, format, driver);
        let sender = FrameSender::new(Arc::new(fanout), stop, source.inner.demand.clone());
        (sender, source)
    }

    /// Returns a PCM source in `format`, the fan-out that feeds it, and the
    /// token cancelled once the source is gone.
    fn pcm_fanout(
        label: &'static str,
        format: AudioFormat,
        driver: Driver,
    ) -> (PcmFanout, CancellationToken, Self) {
        let (fanout, _) = tokio::sync::broadcast::channel(PCM_BUFFER);
        let stop = CancellationToken::new();
        let kind = AudioKind::Pcm {
            format,
            fanout: fanout.downgrade(),
        };
        let source = Self::new(label, kind, stop.clone(), driver);
        (fanout, stop, source)
    }

    /// Returns what the source produces.
    // Hidden because only moq-ext-publisher reads an audio source. An
    // application publishes it with `LocalBroadcast::set_audio`.
    #[doc(hidden)]
    #[must_use]
    pub fn kind(&self) -> &AudioKind {
        &self.inner.kind
    }

    /// Returns the format of the samples, or `None` for a microphone.
    ///
    /// A microphone's format is known only once the publication opens it.
    #[must_use]
    pub fn format(&self) -> Option<AudioFormat> {
        match &self.inner.kind {
            AudioKind::Pcm { format, .. } => Some(*format),
            #[cfg(feature = "capture")]
            AudioKind::Microphone(_) => None,
        }
    }

    /// Returns a short name of the source, for logs.
    #[must_use]
    pub fn label(&self) -> &str {
        self.inner.label
    }
}

#[cfg(all(test, any(feature = "pattern", feature = "file")))]
impl AudioSource {
    /// Returns a receiver of the PCM the source produces, while its producer runs.
    pub(crate) fn subscribe_pcm(&self) -> Option<tokio::sync::broadcast::Receiver<PcmFrame>> {
        match &self.inner.kind {
            AudioKind::Pcm { fanout, .. } => fanout.upgrade().map(|fanout| fanout.subscribe()),
            #[cfg(feature = "capture")]
            AudioKind::Microphone(_) => None,
        }
    }
}

/// Sleeps until `due`, or returns `false` once `closed` reports the source gone.
///
/// Wakes every 50 ms to ask, so a dropped source does not hold its thread for
/// a slow frame interval or a still picture that lasts seconds.
#[cfg(any(feature = "pattern", feature = "file"))]
fn sleep_until(due: std::time::Instant, closed: impl Fn() -> bool) -> bool {
    loop {
        if closed() {
            return false;
        }
        let left = due.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(std::time::Duration::from_millis(50)));
    }
}

/// How long an opened capture device may take over its first frame.
#[cfg(any(feature = "capture", all(target_os = "linux", feature = "rpicam")))]
pub(crate) const FIRST_FRAME_PATIENCE: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(test)]
mod tests {
    #[cfg(feature = "pattern")]
    use std::time::Duration;

    use super::*;

    fn rate(fps: u32) -> video::FrameRate {
        video::FrameRate::new(fps, 1).expect("a valid rate")
    }

    #[cfg(feature = "pattern")]
    #[tokio::test]
    async fn a_test_pattern_produces_frames_and_stops_with_its_source() {
        let source = VideoSource::test_pattern(video::Size::new(64, 48), rate(30))
            .expect("the pattern thread starts");
        let mut frames = source.frames();
        let first = tokio::time::timeout(Duration::from_secs(5), frames.next())
            .await
            .expect("the pattern draws")
            .expect("the pattern runs");
        assert_eq!(first.size(), video::Size::new(64, 48));
        drop(source);
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while frames.next().await.is_some() {}
        })
        .await;
        assert!(ended.is_ok(), "the pattern kept running without its source");
    }

    #[tokio::test]
    async fn a_pushed_source_ends_when_its_senders_go() {
        let format = VideoFormat {
            size: video::Size::new(2, 2),
            rate: rate(30),
        };
        let (sender, source) = VideoSource::push(format);
        let mut frames = source.frames();
        let surface = video::Surface::rgba(&[0; 16], format.size).expect("2x2");
        sender
            .push(video::Frame::new(
                moq_net::Timestamp::from_micros(0).expect("0"),
                surface,
            ))
            .expect("open");
        assert!(frames.next().await.is_some());
        drop(sender);
        assert!(frames.next().await.is_none());
    }

    /// A push replaces a frame no reader took, and a reader sampling at its own instants gets the newest.
    #[tokio::test(start_paused = true)]
    async fn a_pushed_source_keeps_only_the_newest_frame() {
        let format = VideoFormat {
            size: video::Size::new(2, 2),
            rate: rate(30),
        };
        let (sender, source) = VideoSource::push(format);
        let mut frames = source.observe();
        let push = |micros| {
            let surface = video::Surface::rgba(&[0; 16], format.size).expect("2x2");
            let timestamp = moq_net::Timestamp::from_micros(micros).expect("in range");
            sender
                .push(video::Frame::new(timestamp, surface))
                .expect("open");
        };
        for micros in 1..=3 {
            push(micros);
        }
        let now = || tokio::time::Instant::now().into_std();
        let micros = |frame: &video::Frame| frame.timestamp.as_micros().expect("timed");
        let (frame, _) = frames.newest_at(now()).await.expect("a frame");
        assert_eq!(
            micros(&frame),
            3,
            "three pushes before one read are one frame"
        );
        push(4);
        drop(sender);
        let (frame, _) = frames.newest_at(now()).await.expect("the last frame");
        assert_eq!(micros(&frame), 4);
        assert!(
            frames.newest_at(now()).await.is_none(),
            "the source ends with its sender"
        );
    }

    #[tokio::test]
    async fn a_source_without_a_device_is_released_at_once() {
        let (_sender, source) = VideoSource::push(VideoFormat {
            size: video::Size::new(2, 2),
            rate: rate(30),
        });
        // A pushed source holds no device, so nothing waits on it.
        source.released().await;
    }

    #[tokio::test]
    async fn a_pushed_source_reports_demand_while_something_wants_it() {
        let format = VideoFormat {
            size: video::Size::new(2, 2),
            rate: rate(30),
        };
        let (sender, source) = VideoSource::push(format);
        let demand = sender.demand();
        assert!(!*demand.borrow());
        let wanted = source.want();
        assert!(*demand.borrow());
        drop(wanted);
        assert!(!*demand.borrow());

        let _observed = source.observe();
        assert!(!*demand.borrow(), "an observer is not demand");
        let frames = source.frames();
        let clone = frames.clone();
        assert!(*demand.borrow(), "a frames reader is demand");
        drop(frames);
        assert!(*demand.borrow(), "the clone still wants frames");
        drop(clone);
        assert!(!*demand.borrow());
        drop(source);
        assert!(sender.is_closed());
    }

    /// A source that pushes only while wanted feeds a plain frames reader.
    #[tokio::test]
    async fn a_frames_reader_gets_frames_from_a_source_that_waits_for_demand() {
        let format = VideoFormat {
            size: video::Size::new(2, 2),
            rate: rate(30),
        };
        let (sender, source) = VideoSource::push(format);
        let producer = tokio::spawn(async move {
            sender
                .demand()
                .wait_for(|wanted| *wanted)
                .await
                .expect("the source is open");
            let surface = video::Surface::rgba(&[0; 16], format.size).expect("2x2");
            let timestamp = moq_net::Timestamp::from_micros(7).expect("in range");
            sender.push(video::Frame::new(timestamp, surface))
        });
        let mut frames = source.frames();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), frames.next())
            .await
            .expect("the source produced for the reader")
            .expect("the source is open");
        assert_eq!(frame.timestamp.as_micros(), Ok(7));
        producer.await.expect("joined").expect("pushed");
    }

    #[tokio::test]
    async fn a_spawned_source_that_fails_reports_why() {
        let format = VideoFormat {
            size: video::Size::new(2, 2),
            rate: rate(30),
        };
        let source = VideoSource::spawn("failing", format, |_sender| {
            Err(Error::device_msg("the camera caught fire"))
        })
        .expect("the thread starts");
        let mut frames = source.frames();
        assert!(frames.next().await.is_none());
        let failure = source.failure().expect("the failure is kept");
        assert!(matches!(*failure, Error::Device { .. }));
    }

    /// Reads one frame of the PCM `source` generates, and checks that it stops once dropped.
    #[cfg(feature = "pattern")]
    async fn generates_pcm(source: AudioSource, layout: audio::Layout) {
        let (format, fanout) = match source.kind() {
            AudioKind::Pcm { format, fanout } => (*format, fanout.clone()),
            #[cfg(feature = "capture")]
            AudioKind::Microphone(_) => panic!("a generated source is PCM"),
        };
        assert_eq!(format.sample_rate, 48_000);
        assert_eq!(format.layout, layout);
        let mut frames = fanout.upgrade().expect("the generator runs").subscribe();
        let PcmFrame { frame, .. } = tokio::time::timeout(Duration::from_secs(5), frames.recv())
            .await
            .expect("the generator sends")
            .expect("the generator runs");
        let sample_bytes = layout.channels() as usize * 4;
        assert!(!frame.data.is_empty());
        assert_eq!(frame.data.len() % sample_bytes, 0, "whole samples");

        drop(source);
        let stopped = tokio::time::timeout(Duration::from_secs(5), async {
            while fanout.upgrade().is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            stopped.is_ok(),
            "the generator kept running without its source"
        );
    }

    #[cfg(feature = "pattern")]
    #[tokio::test]
    async fn a_tone_generates_pcm_in_its_layout_and_stops_with_its_source() {
        let source = AudioSource::tone(440.0, audio::Layout::Stereo).expect("the thread starts");
        assert_eq!(source.label(), "tone");
        generates_pcm(source, audio::Layout::Stereo).await;
    }

    #[cfg(feature = "pattern")]
    #[tokio::test]
    async fn the_audio_test_pattern_generates_pcm_and_stops_with_its_source() {
        let source = AudioSource::test_pattern(audio::Layout::Mono).expect("the thread starts");
        assert_eq!(source.label(), "test-pattern");
        generates_pcm(source, audio::Layout::Mono).await;
    }
}
