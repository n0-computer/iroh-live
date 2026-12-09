//! `irl publish`: publishes a capture device or a media file over iroh.
//!
//! Capture sources are encoded into the renditions `--renditions` lists. A
//! `file:` source is published as it is, or decoded and encoded under
//! `--reencode` or an encoding flag.

use iroh_live::{
    Publication,
    media::{LocalBroadcast, SlotState},
};
use n0_error::Result;
use tracing::info;

use crate::{
    args::PublishArgs,
    shutdown::Teardown,
    source,
    source_spec::VideoSourceSpec,
    transport::{self, SharedNode},
};

/// Runs the `publish` command.
pub(crate) fn run(mut args: PublishArgs, rt: &tokio::runtime::Runtime) -> Result {
    if args.preview {
        match args.capture.video_source() {
            // `rpicam:raw` captures raw frames, so it can be previewed.
            #[cfg(all(target_os = "linux", feature = "rpicam"))]
            Some(VideoSourceSpec::Rpicam(crate::source_spec::RpicamMode::Encoded)) => {
                return Err(n0_error::anyerr!(
                    "--preview is not available for --video rpicam: rpicam-vid hands \
                     over H.264 it has already encoded, so there are no raw frames to \
                     draw. --video rpicam:raw captures pictures and can be previewed"
                ));
            }
            // A preview draws decoded pictures.
            Some(VideoSourceSpec::File { .. }) if args.capture.no_reencode => {
                return Err(n0_error::anyerr!(
                    "--no-reencode publishes the file as it is, so there are no \
                     pictures for --preview to draw"
                ));
            }
            Some(VideoSourceSpec::File { .. }) if !args.capture.reencode => {
                info!("--preview decodes and encodes the file, as --reencode does");
                args.capture.reencode = true;
            }
            _ => {}
        }
    }
    publish_capture(&args, rt)
}

/// Opens the devices, publishes them, and prints the ticket.
async fn setup_capture(
    args: &PublishArgs,
) -> Result<(SharedNode, Publication<LocalBroadcast>, String)> {
    let node = transport::bind_transport(&args.transport).await?;
    let (node, (publication, ticket)) = transport::with_node(node, async |node| {
        let publication: Publication<LocalBroadcast> =
            node.publish(&args.transport.name).build()?;
        source::configure(publication.broadcast(), &args.capture, None).await?;
        let ticket = transport::advertise(node, &args.transport)?;
        // `--test-source` overrides both flags, so log what was opened.
        info!(
            name = %args.transport.name,
            video = %args.capture.video_arg(),
            audio = %args.capture.audio_arg(),
            "publishing"
        );
        Ok((publication, ticket))
    })
    .await?;
    Ok((node, publication, ticket))
}

/// Publishes capture devices, optionally alongside a preview window.
fn publish_capture(args: &PublishArgs, rt: &tokio::runtime::Runtime) -> Result {
    let (node, publication, ticket) = rt.block_on(setup_capture(args))?;

    if !args.preview {
        let plays_once = matches!(
            args.capture.video_source(),
            Some(VideoSourceSpec::File { looping: false, .. })
        );
        return wait_for_ctrl_c(rt, node, publication, plays_once);
    }

    // eframe takes the main thread. The guard keeps the runtime entered.
    let _guard = rt.enter();
    preview::run(node, publication, ticket, args)
}

/// Holds the broadcast and its sources open until the user interrupts.
///
/// With `plays_once`, a file that plays once, it also returns once both
/// slots are done.
fn wait_for_ctrl_c(
    rt: &tokio::runtime::Runtime,
    node: SharedNode,
    publication: Publication<LocalBroadcast>,
    plays_once: bool,
) -> Result {
    println!("press Ctrl+C to stop");
    rt.block_on(async move {
        let mut status = publication.broadcast().status();
        let ended = status.wait_for(|status| {
            [&status.video, &status.audio]
                .iter()
                .all(|slot| !matches!(slot, SlotState::Starting | SlotState::Running))
        });
        tokio::select! {
            result = crate::shutdown::ctrl_c() => result?,
            _ = ended, if plays_once => info!("the file ended"),
        }
        Teardown::new(node)
            .with_publication(publication)
            .run()
            .await;
        Ok(())
    })
}

mod preview {
    //! The preview window, with the captured frames and a source picker.
    //!
    //! The picker swaps the device without restarting the broadcast.

    use eframe::egui;
    use iroh_live::{
        Publication,
        media::{LocalBroadcast, VideoSource},
    };
    use moq_ext_egui::{
        VideoView,
        overlay::{DebugOverlay, StatCategory, fit_to_aspect},
    };
    use n0_error::{Result, anyerr};
    use tracing::{info, warn};

    use crate::{
        args::{CaptureArgs, PublishArgs},
        shutdown::Teardown,
        source,
        source_spec::{SourceArg, TestPattern, VideoSourceSpec},
        transport::SharedNode,
        ui::Pending,
    };

    /// Opens the preview window and runs it until it closes.
    pub(super) fn run(
        node: SharedNode,
        publication: Publication<LocalBroadcast>,
        ticket: String,
        args: &PublishArgs,
    ) -> Result {
        let capture = args.capture.clone();
        let broadcast = publication.broadcast().clone();
        let teardown = Teardown::new(node).with_publication(publication);
        crate::ui::run_window(
            "irl publish",
            args.fullscreen,
            teardown.clone(),
            move |cc| {
                let view = VideoView::new(
                    &cc.egui_ctx,
                    "preview",
                    broadcast.video_source().as_ref().map(VideoSource::frames),
                    cc.wgpu_render_state.as_ref(),
                );
                PreviewApp {
                    teardown,
                    broadcast,
                    ticket,
                    view,
                    picker: SourcePicker::new(capture),
                    overlay: DebugOverlay::new(&[StatCategory::Capture, StatCategory::Net]),
                }
            },
        )
    }

    /// The `irl publish --preview` window.
    struct PreviewApp {
        /// Closes the broadcast and the node when the window closes.
        teardown: Teardown,
        broadcast: LocalBroadcast,
        ticket: String,
        view: VideoView,
        picker: SourcePicker,
        overlay: DebugOverlay,
    }

    impl eframe::App for PreviewApp {
        fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
            let ctx = ui.ctx().clone();
            crate::ui::escape_leaves_fullscreen(&ctx);

            if let Some(frames) = self.picker.poll() {
                self.view.set_frames(frames);
            }

            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
            let available = ui.available_size();
            let video_rect = egui::Rect::from_min_size(ui.cursor().min, available);
            let size = fit_to_aspect(available, 16.0 / 9.0);
            let image = self.view.render();
            ui.centered_and_justified(|ui| ui.add_sized(size, image));

            let bar = crate::ui::bottom_bar(&ctx, "publish-controls", &self.ticket, |ui| {
                self.picker.ui(ui, &self.broadcast);
            });
            let above_bar = video_rect.with_max_y(bar.min.y);
            self.overlay.show_broadcast(ui, above_bar, &self.broadcast);
        }

        fn on_exit(&mut self) {
            info!("exit");
            self.teardown.run_blocking();
        }
    }

    /// A source the picker can switch to.
    ///
    /// Only defaults are offered. Use `--video` to pick a specific device.
    /// The other capture and encoding flags apply to every entry.
    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    enum PickedSource {
        Camera,
        Screen,
        Test,
        None,
    }

    impl PickedSource {
        /// Every choice, in menu order.
        const ALL: [Self; 4] = [Self::Camera, Self::Screen, Self::Test, Self::None];

        /// Returns the menu label.
        fn label(self) -> &'static str {
            match self {
                Self::Camera => "Camera",
                Self::Screen => "Screen",
                Self::Test => "Test pattern",
                Self::None => "No video",
            }
        }

        /// Returns the `--video` value of this entry.
        fn arg(self) -> SourceArg<VideoSourceSpec> {
            match self {
                Self::Camera => VideoSourceSpec::Camera(None).into(),
                Self::Screen => VideoSourceSpec::Display(None).into(),
                Self::Test => VideoSourceSpec::Test(TestPattern::default()).into(),
                Self::None => SourceArg::None,
            }
        }

        /// Returns the entry matching a `--video` value, if any.
        ///
        /// Specific devices, windows, and apps have no entry. The picker then
        /// shows the flag text.
        fn from_arg(arg: &SourceArg<VideoSourceSpec>) -> Option<Self> {
            match arg.spec() {
                Some(VideoSourceSpec::Camera(None)) => Some(Self::Camera),
                Some(VideoSourceSpec::Display(None)) => Some(Self::Screen),
                Some(VideoSourceSpec::Test(_)) => Some(Self::Test),
                None => Some(Self::None),
                _ => None,
            }
        }
    }

    /// The video source picker in the window's control bar.
    ///
    /// A switch opens the new source, then sets it on the broadcast in place of
    /// the old one. If the new source fails to open, the old one keeps
    /// publishing.
    #[derive(Debug)]
    struct SourcePicker {
        selected: Option<PickedSource>,
        /// The capture flags.
        ///
        /// `video` is the `--video` text, shown while no entry matches it.
        capture: CaptureArgs,
        error: Option<String>,
        /// A source switch in flight.
        opening: Option<Pending<Result<Option<VideoSource>>>>,
    }

    impl SourcePicker {
        /// Creates a picker that starts on the source `capture` names.
        fn new(capture: CaptureArgs) -> Self {
            let selected = PickedSource::from_arg(&capture.video_arg());
            Self {
                selected,
                capture,
                error: None,
                opening: None,
            }
        }

        /// Draws the source menu and swaps the broadcast video when the choice changes.
        fn ui(&mut self, ui: &mut egui::Ui, broadcast: &LocalBroadcast) {
            ui.label("Video");
            let label = match self.selected {
                Some(source) => source.label(),
                None => &self.capture.video.to_string(),
            };
            let mut changed = false;
            egui::ComboBox::from_id_salt("preview-source")
                .selected_text(label)
                .show_ui(ui, |ui| {
                    for source in PickedSource::ALL {
                        changed |= ui
                            .selectable_value(&mut self.selected, Some(source), source.label())
                            .changed();
                    }
                });

            if changed {
                self.error = None;
                self.apply(ui.ctx(), broadcast);
            }
            if self.opening.is_some() {
                ui.label("opening ...");
            }
            if let Some(err) = &self.error {
                ui.colored_label(egui::Color32::RED, err);
            }
        }

        /// Collects a finished switch and returns the new frames, if any.
        fn poll(&mut self) -> Option<Option<iroh_live::media::VideoFrames>> {
            let opening = self.opening.as_mut()?;
            let std::task::Poll::Ready(result) = opening.poll() else {
                return None;
            };
            let result = result.unwrap_or_else(|| Err(anyerr!("the source switch was abandoned")));
            self.opening = None;
            match result {
                Ok(video) => Some(video.as_ref().map(VideoSource::frames)),
                Err(err) => {
                    let err = format!("{err:#}");
                    warn!(error = %err, "source switch failed");
                    self.error = Some(err);
                    None
                }
            }
        }

        /// Opens the selected source in a task and publishes it.
        ///
        /// A new switch drops the task of one still opening, which aborts
        /// it. The broadcast keeps the video of the last switch either way.
        fn apply(&mut self, ctx: &egui::Context, broadcast: &LocalBroadcast) {
            let Some(selected) = self.selected else {
                return;
            };
            let capture = CaptureArgs {
                video: selected.arg(),
                test_source: false,
                ..self.capture.clone()
            };
            let broadcast = broadcast.clone();
            let switch = async move {
                match selected {
                    PickedSource::None => {
                        broadcast.clear_video();
                        Ok(None)
                    }
                    _ => source::configure_video(&broadcast, &capture).await,
                }
            };
            self.opening = Some(Pending::spawn(ctx, switch));
        }
    }
}
