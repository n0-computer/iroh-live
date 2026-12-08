//! `irl watch`: subscribe to a remote broadcast and play it.
//!
//! Unless `--rendition` pins one, the player switches renditions to follow the
//! downlink. `--scan` opens the window on the camera and connects to the ticket
//! in a QR code held up to it (see [`crate::scan`]). `--path` watches a path
//! on a media relay instead of one publisher's broadcast.

use std::time::Duration;

use iroh::EndpointId;
use iroh_live::{
    BroadcastTicket, Node,
    media::{Player, RenditionMode},
    moq_net::Path,
};
use n0_error::{Result, anyerr};

use crate::{
    args::{PlaybackArgs, WatchArgs},
    playback::Speaker,
    shutdown::Teardown,
    source_spec::VideoSourceSpec,
    transport::{self, Inbound, SharedNode, Subscribed},
};

/// What `irl watch` reads.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// The broadcast a ticket names.
    Ticket(BroadcastTicket),
    /// Whatever the media relay `relay` serves at `path`, from any publisher.
    ///
    /// The relay is attached once, before the first dial.
    Path { relay: EndpointId, path: Path },
}

impl Target {
    /// Returns the path that is read, as titles show it.
    fn path(&self) -> &Path {
        match self {
            Self::Ticket(ticket) => ticket.path(),
            Self::Path { path, .. } => path,
        }
    }

    /// Returns the endpoint that answers: the ticket's publisher, or the relay.
    fn peer(&self) -> EndpointId {
        match self {
            Self::Ticket(ticket) => ticket.peer(),
            Self::Path { relay, .. } => *relay,
        }
    }
}

/// Where the first broadcast comes from, and who dials it.
#[derive(Debug)]
enum Start {
    /// A broadcast the terminal dials before any window opens.
    Dial(Target),
    /// A ticket the window dials, so `--scan` has a screen to cancel into.
    TicketInWindow(BroadcastTicket),
    /// No ticket: the camera reads one.
    Scan,
}

/// The parts of [`WatchArgs`] a subscription needs, owned so a task can hold them.
#[derive(derive_more::Debug, Clone)]
struct Options {
    /// Which video plays: none for `--no-video`, the `--rendition` pin, or adaptive.
    rendition: RenditionMode,
    /// The camera the scan screen opens.
    scan_camera: Option<VideoSourceSpec>,
    /// How the video is decoded.
    playback: PlaybackArgs,
    /// Where the audio plays.
    #[debug(skip)]
    speaker: Option<Speaker>,
}

impl Options {
    /// Collects the options from `args`, with the audio on `speaker`.
    fn new(args: &WatchArgs, speaker: Option<Speaker>) -> Self {
        let rendition = match (args.no_video, &args.rendition) {
            // An unused video decoder would still cost a core.
            (true, _) => RenditionMode::Off,
            (false, Some(name)) => RenditionMode::pinned(name.clone()),
            (false, None) => RenditionMode::Auto,
        };
        Self {
            rendition,
            scan_camera: args.scan_camera.clone(),
            playback: args.playback,
            speaker,
        }
    }
}

/// Runs the `watch` command.
pub(crate) fn run(args: WatchArgs, rt: &tokio::runtime::Runtime) -> Result {
    let start = start(&args)?;

    let (node, speaker) = rt.block_on(setup(&args))?;
    let options = Options::new(&args, speaker);

    let target = match start {
        // eframe takes the main thread. The guard lets it spawn onto the runtime.
        Start::Scan => {
            let _guard = rt.enter();
            return window::run(node, window::Opening::Scanning, options, args.fullscreen);
        }
        Start::TicketInWindow(ticket) => {
            let _guard = rt.enter();
            let opening = window::Opening::Connecting(Box::new(ticket));
            return window::run(node, opening, options, args.fullscreen);
        }
        Start::Dial(target) => target,
    };

    let (node, (sub, player)) = rt.block_on(transport::with_node(node, async |node| {
        if let Target::Path { relay, path } = &target {
            // Not `IRL_RELAY_TOKEN`: a viewer is pointed at relays by
            // others, and the variable would go to whichever relay that is.
            let token = args.relay_token.token(Some(*relay), None)?;
            transport::attach_relay(node, *relay, path, token, true)?;
        }
        connect(node, &target, &options, None).await
    }))?;

    if args.no_video {
        return wait_for_ctrl_c(rt, node, sub, player);
    }

    let _guard = rt.enter();
    let connected = window::Connected {
        target,
        sub,
        player,
    };
    let opening = window::Opening::Watching(Box::new(connected));
    window::run(node, opening, options, args.fullscreen)
}

/// Decides where the first ticket comes from and who dials it.
///
/// With `--scan`, a ticket is dialed from the window, because the machines
/// `--scan` is for often have no keyboard to press Ctrl+C on.
///
/// # Errors
///
/// Fails if nothing names a broadcast and `--scan` is not set.
fn start(args: &WatchArgs) -> Result<Start> {
    // clap requires `--relay` with `--path`, and rejects it with a ticket or `--scan`.
    if let (Some(path), Some(relay)) = (&args.path, args.relay) {
        return Ok(Start::Dial(Target::Path {
            relay,
            path: path.clone(),
        }));
    }
    // clap rejects `--scan` with `--no-video`, so both paths open a window.
    if args.scan {
        return Ok(args
            .remote
            .ticket()
            .map_or(Start::Scan, Start::TicketInWindow));
    }

    let ticket = args.remote.ticket().map_err(|err| {
        anyerr!("{err}, or --relay and --path, or pass --scan to read one off a QR code")
    })?;
    Ok(Start::Dial(Target::Ticket(ticket)))
}

/// Opens the speaker and binds the endpoint every subscription runs on.
///
/// # Errors
///
/// Fails if `--audio-output` names a device that will not open, or if the
/// endpoint cannot bind.
async fn setup(args: &WatchArgs) -> Result<(SharedNode, Option<Speaker>)> {
    let speaker = crate::playback::open_speaker(args.audio_output.clone()).await?;
    let node = transport::bind_keyed(args.key.as_deref(), Inbound::Refuse).await?;
    Ok((node, speaker))
}

/// Connects to `target` and starts playing.
///
/// `dial_deadline` bounds only the subscribe, not the wait for the catalog.
///
/// # Errors
///
/// Fails if the peer does not answer in time, if the catalog does not arrive,
/// or if the broadcast does not offer the pinned rendition.
async fn connect(
    node: &Node,
    target: &Target,
    options: &Options,
    dial_deadline: Option<Duration>,
) -> Result<(Subscribed, Player)> {
    let subscribing = async {
        match target {
            Target::Ticket(ticket) => transport::subscribe(node, ticket).await,
            Target::Path { relay, path } => transport::subscribe_path(node, *relay, path).await,
        }
    };
    let sub = match dial_deadline {
        Some(deadline) => tokio::time::timeout(deadline, subscribing)
            .await
            .map_err(|_| {
                anyerr!(
                    "no answer from {} within {}s: is the publisher running?",
                    target.peer().fmt_short(),
                    deadline.as_secs()
                )
            })??,
        None => subscribing.await?,
    };
    let config = crate::playback::player_config(&options.playback, options.speaker.as_ref())
        .with_rendition(options.rendition.clone());
    crate::playback::open(sub, config).await
}

/// Plays until the user interrupts, with no window.
fn wait_for_ctrl_c(
    rt: &tokio::runtime::Runtime,
    node: SharedNode,
    sub: Subscribed,
    player: Player,
) -> Result {
    println!("playing, press Ctrl+C to stop");
    rt.block_on(async move {
        crate::shutdown::ctrl_c().await?;
        drop(player);
        sub.close();
        Teardown::new(node).run().await;
        Ok(())
    })
}

mod window {
    //! The player window, with its scan, connecting and stopped screens.

    use std::{
        task::Poll,
        time::{Duration, Instant},
    };

    use eframe::egui;
    use iroh_live::{
        BroadcastTicket, Node,
        media::{Player, RenditionMode},
    };
    use moq_ext_egui::egui_wgpu::RenderState;
    use n0_error::Result;
    use n0_future::task::AbortOnDropHandle;
    use tracing::{info, warn};

    use super::{Options, Target, connect};
    use crate::{
        scan::{ScanView, Skip},
        shutdown::Teardown,
        source_spec::VideoSourceSpec,
        transport::{SharedNode, Subscribed},
        ui::{BUTTON, CursorIdle, Pending, RemoteView},
    };

    /// The control bar title while nothing is playing.
    const IDLE_TITLE: &str = "irl watch";

    /// How many characters of a broadcast name a button label shows.
    const LABEL_CHARS: usize = 24;

    /// What the window shows when it opens.
    pub(super) enum Opening {
        /// A subscription the terminal already opened.
        Watching(Box<Connected>),
        /// A ticket to dial from inside the window.
        Connecting(Box<BroadcastTicket>),
        /// The scan screen.
        Scanning,
    }

    /// Opens the player window and runs it until it closes.
    pub(super) fn run(
        node: SharedNode,
        opening: Opening,
        options: Options,
        fullscreen: bool,
    ) -> Result {
        let teardown = Teardown::new(node.clone());
        crate::ui::run_window("irl watch", fullscreen, teardown.clone(), move |cc| {
            let ctx = &cc.egui_ctx;
            let render_state = cc.wgpu_render_state.clone();
            let mode = match opening {
                Opening::Watching(connected) => {
                    watching(ctx, *connected, &options, render_state.as_ref())
                }
                Opening::Connecting(ticket) => Mode::Connecting(Box::new(connecting(
                    ctx,
                    &node,
                    &options,
                    Target::Ticket(*ticket),
                    None,
                ))),
                Opening::Scanning => scanning(
                    ctx,
                    render_state.as_ref(),
                    None,
                    None,
                    options.scan_camera.clone(),
                ),
            };
            WatchApp {
                node,
                teardown,
                options,
                render_state,
                mode,
                message: None,
                cursor: CursorIdle::default(),
                refused: None,
                // A dial can finish while the window is hidden, and the
                // state machine still has to pick it up.
                _heartbeat: crate::ui::spawn_heartbeat(ctx),
            }
        })
    }

    /// What the window is doing.
    enum Mode {
        /// Idle after a cancelled dial.
        Stopped(Option<Previous>),
        /// Looking for a ticket in the camera picture.
        Scanning(Box<Scanning>),
        /// Dialing a ticket.
        Connecting(Box<Connecting>),
        /// Playing a broadcast.
        Watching(Box<Watching>),
    }

    /// The broadcast a screen without a picture offers to go back to.
    ///
    /// Going back dials the ticket again. [`WatchApp::enter_scan`] says why.
    #[derive(Debug, Clone)]
    struct Previous {
        target: Target,
        /// The broadcast name, for the button label.
        name: String,
    }

    /// Returns the label for a button that goes back to the broadcast `name`.
    fn back_label(name: &str) -> String {
        match name.char_indices().nth(LABEL_CHARS) {
            Some((end, _)) => format!("Back to {}...", &name[..end]),
            None => format!("Back to {name}"),
        }
    }

    /// How long a dial from the window may take before it fails.
    ///
    /// A running publisher answers within a few seconds even over an iroh relay.
    /// Twenty seconds leaves room for a slow hole-punch. The terminal path has
    /// no limit.
    const DIAL_DEADLINE: Duration = Duration::from_secs(20);

    /// How long the scanner ignores a ticket whose dial just failed.
    const REDIAL_WAIT: Duration = Duration::from_secs(3);

    /// The cap for [`REDIAL_WAIT`] as it doubles.
    const REDIAL_WAIT_MAX: Duration = Duration::from_secs(30);

    /// A ticket whose dial failed, and how many times in a row.
    ///
    /// The code is usually still in front of the camera. Without this, the
    /// scanner reads it again at once and redials a peer that just failed.
    /// A successful dial clears it.
    struct Refused {
        ticket: BroadcastTicket,
        /// Consecutive failures, starting at zero.
        strikes: u32,
    }

    impl Refused {
        /// Returns how long the scanner ignores this ticket.
        ///
        /// The wait doubles with each failure.
        fn wait(&self) -> Duration {
            REDIAL_WAIT
                .saturating_mul(1u32 << self.strikes.min(16))
                .min(REDIAL_WAIT_MAX)
        }
    }

    /// The scan screen, and what it can go back to.
    struct Scanning {
        view: ScanView,
        previous: Option<Previous>,
    }

    /// A dial in flight.
    struct Connecting {
        /// The broadcast being dialed.
        target: Target,
        /// What the stopped screen offers to go back to if this is cancelled.
        previous: Option<Previous>,
        attempt: Pending<Attempt>,
    }

    /// The outcome of a dial.
    enum Attempt {
        /// The broadcast is open and playing.
        Connected(Box<Connected>),
        /// The dial failed, with a message for the screen.
        Failed(String),
    }

    /// An open subscription and its player.
    pub(super) struct Connected {
        /// The dialed broadcast, kept to dial again after a trip to the scanner.
        pub(super) target: Target,
        pub(super) sub: Subscribed,
        pub(super) player: Player,
    }

    impl Connected {
        /// Closes a subscription that no screen will show.
        ///
        /// Closing tells the peer. Dropping would leave it to time out.
        fn discard(self) {
            let Self { sub, player, .. } = self;
            drop(player);
            sub.close();
        }
    }

    /// A broadcast on screen.
    struct Watching {
        /// The broadcast name, shown in the control bar.
        title: String,
        /// The dialed broadcast, to come back to after a trip to the scanner.
        target: Target,
        sub: Subscribed,
        remote: RemoteView,
    }

    impl Watching {
        /// Returns what a screen replacing this one can go back to.
        fn previous(&self) -> Previous {
            Previous {
                target: self.target.clone(),
                name: self.title.clone(),
            }
        }
    }

    /// Returns the scan mode with a newly opened camera.
    fn scanning(
        ctx: &egui::Context,
        render_state: Option<&RenderState>,
        previous: Option<Previous>,
        skip: Option<Skip>,
        camera: Option<VideoSourceSpec>,
    ) -> Mode {
        Mode::Scanning(Box::new(Scanning {
            view: ScanView::new(ctx, render_state, skip, camera),
            previous,
        }))
    }

    /// Starts a dial for `target` and returns the state that waits on it.
    ///
    /// Dropping the returned [`Connecting`] aborts the dial. A dial that
    /// finishes after its receiver is gone closes the subscription it opened.
    fn connecting(
        ctx: &egui::Context,
        node: &Node,
        options: &Options,
        target: Target,
        previous: Option<Previous>,
    ) -> Connecting {
        info!(
            peer = %target.peer().fmt_short(),
            broadcast = %target.path(),
            "dialing"
        );
        let node = node.clone();
        let options = options.clone();
        let dialing = target.clone();
        let dial = async move {
            // Bounded here because the terminal can wait for Ctrl+C, but a
            // touchscreen would otherwise spin until someone taps Cancel.
            let dial = connect(&node, &dialing, &options, Some(DIAL_DEADLINE));
            match dial.await {
                Ok((sub, player)) => Attempt::Connected(Box::new(Connected {
                    target: dialing,
                    sub,
                    player,
                })),
                Err(err) => Attempt::Failed(format!("{err:#}")),
            }
        };
        let attempt = Pending::spawn_with_late(ctx, dial, |late| {
            if let Attempt::Connected(connected) = late {
                info!("the connection landed after it was cancelled, closing it");
                connected.discard();
            }
        });
        Connecting {
            target,
            previous,
            attempt,
        }
    }

    /// Returns the playing mode for `connected`, with any pinned rendition.
    fn watching(
        ctx: &egui::Context,
        connected: Connected,
        options: &Options,
        render_state: Option<&RenderState>,
    ) -> Mode {
        let Connected {
            target,
            sub,
            player,
        } = connected;
        let title = target.path().to_string();
        let mut remote =
            RemoteView::new(ctx, "video", player, options.playback.decoder, render_state);
        if let RenditionMode::Pinned(_) = &options.rendition {
            remote.set_rendition(options.rendition.clone());
        }
        info!(broadcast = %title, "playing");
        Mode::Watching(Box::new(Watching {
            title,
            target,
            sub,
            remote,
        }))
    }

    /// The `irl watch` window.
    struct WatchApp {
        node: SharedNode,
        /// Closes the node when the window closes.
        teardown: Teardown,
        options: Options,
        render_state: Option<RenderState>,
        mode: Mode,
        /// The outcome of the last dial, for the next screen without a picture.
        message: Option<String>,
        cursor: CursorIdle,
        /// The ticket the last dial failed on.
        refused: Option<Refused>,
        _heartbeat: AbortOnDropHandle<()>,
    }

    impl eframe::App for WatchApp {
        /// Drives the state machine.
        ///
        /// eframe skips `ui` while the window is minimized or hidden, but a
        /// dial that finishes then must still be picked up.
        fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            self.poll_scan(ctx);
            self.poll_connecting(ctx);
        }

        fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
            let ctx = ui.ctx().clone();
            // Before the mode switch, so Escape leaves full screen on every screen.
            crate::ui::escape_leaves_fullscreen(&ctx);
            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
            match self.mode {
                Mode::Stopped(_) => self.stopped_ui(ui, &ctx),
                Mode::Scanning(_) => self.scan_ui(ui, &ctx),
                Mode::Connecting(_) => self.connecting_ui(ui, &ctx),
                Mode::Watching(_) => self.watch_ui(ui, &ctx),
            }
        }

        fn on_exit(&mut self) {
            info!("exit");
            self.close_mode();
            self.teardown.run_blocking();
        }
    }

    impl WatchApp {
        /// Takes the ticket the camera read, if it has read one.
        fn poll_scan(&mut self, ctx: &egui::Context) {
            let Mode::Scanning(screen) = &self.mode else {
                return;
            };
            let Some(ticket) = screen.view.ticket() else {
                return;
            };
            let previous = screen.previous.clone();
            self.dial(ctx, Target::Ticket(ticket), previous);
        }

        /// Takes the outcome of a dial that finished since the last pass.
        fn poll_connecting(&mut self, ctx: &egui::Context) {
            let Mode::Connecting(pending) = &mut self.mode else {
                return;
            };
            let Poll::Ready(attempt) = pending.attempt.poll() else {
                return;
            };
            let attempt = attempt
                .unwrap_or_else(|| Attempt::Failed("the connection attempt stopped".to_string()));
            let previous = pending.previous.clone();
            let target = pending.target.clone();
            match attempt {
                Attempt::Connected(connected) => {
                    self.message = None;
                    self.refused = None;
                    self.mode =
                        watching(ctx, *connected, &self.options, self.render_state.as_ref());
                }
                Attempt::Failed(message) => {
                    let refused = self.refused.take();
                    // The scanner only holds off tickets, which it reads.
                    if let Target::Ticket(ticket) = target {
                        let strikes = match refused {
                            Some(refused) if refused.ticket == ticket => refused.strikes + 1,
                            _ => 0,
                        };
                        warn!(%message, strikes, "the subscription failed");
                        self.refused = Some(Refused { ticket, strikes });
                    } else {
                        warn!(%message, "the subscription failed");
                    }
                    self.message = Some(message);
                    self.enter_scan(ctx, previous);
                }
            }
        }

        /// Subscribes to `target`, replacing whatever is on screen.
        ///
        /// `previous` is the broadcast that played before this dial.
        fn dial(&mut self, ctx: &egui::Context, target: Target, previous: Option<Previous>) {
            self.close_mode();
            self.message = None;
            self.mode = Mode::Connecting(Box::new(connecting(
                ctx,
                &self.node,
                &self.options,
                target,
                previous,
            )));
        }

        /// Abandons the dial in flight and shows the stopped screen.
        ///
        /// A subscription the dial already opened is closed. The session to the
        /// peer stays cached in the transport, and the next dial to that peer
        /// reuses it.
        fn cancel_dial(&mut self, name: &str, previous: Option<Previous>) {
            info!(broadcast = %name, "the connection attempt was cancelled");
            self.close_mode();
            self.message = Some(format!("stopped connecting to {name}"));
            self.mode = Mode::Stopped(previous);
        }

        /// Closes whatever is on screen and opens the camera.
        ///
        /// The subscription closes because a small device cannot run a video
        /// decoder and the QR decoder at once. Going back dials `previous` again.
        fn enter_scan(&mut self, ctx: &egui::Context, previous: Option<Previous>) {
            let skip = self.refused.as_ref().map(|refused| {
                let wait = refused.wait();
                info!(?wait, "scanning, holding off the ticket that just failed");
                Skip {
                    ticket: refused.ticket.clone(),
                    until: Instant::now() + wait,
                }
            });
            if skip.is_none() {
                info!("scanning for a ticket");
            }
            self.close_mode();
            let camera = self.options.scan_camera.clone();
            self.mode = scanning(ctx, self.render_state.as_ref(), previous, skip, camera);
        }

        /// Closes what the current mode holds open.
        ///
        /// Leaves the mode in place. The caller replaces it or closes the window.
        fn close_mode(&mut self) {
            match &mut self.mode {
                Mode::Watching(watching) => {
                    watching.sub.close();
                }
                Mode::Connecting(pending) => {
                    // A dial that has answered is closed here.
                    if let Some(Attempt::Connected(connected)) = pending.attempt.cancel() {
                        connected.discard();
                    }
                }
                Mode::Stopped(_) | Mode::Scanning(_) => {}
            }
        }

        /// Returns whether the stats overlay is expanded.
        ///
        /// An expanded overlay keeps the controls visible.
        fn overlay_expanded(&self) -> bool {
            match &self.mode {
                Mode::Watching(watching) => watching.remote.overlay_expanded(),
                Mode::Stopped(_) | Mode::Scanning(_) | Mode::Connecting(_) => false,
            }
        }

        /// Draws the screen shown after a cancelled dial.
        ///
        /// The camera does not reopen by itself. The QR code is usually still in
        /// front of it, and the scanner would dial it again within a third of a
        /// second.
        fn stopped_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
            let Mode::Stopped(previous) = &self.mode else {
                return;
            };
            let previous = previous.clone();
            let message = self.message.clone();

            let mut back = false;
            let mut rescan = false;
            let space = ui.available_height() / 3.0;
            ui.vertical_centered(|ui| {
                ui.add_space(space);
                if let Some(message) = &message {
                    ui.heading(message);
                }
                ui.add_space(16.0);
                if let Some(previous) = &previous {
                    back = ui
                        .add_sized(BUTTON, egui::Button::new(back_label(&previous.name)))
                        .clicked();
                    ui.add_space(8.0);
                }
                rescan = ui.add_sized(BUTTON, egui::Button::new("Scan")).clicked();
            });
            crate::ui::bottom_bar(ctx, "idle-controls", IDLE_TITLE, |_| {});

            match (back, rescan, previous) {
                (true, _, Some(previous)) => {
                    self.dial(ctx, previous.target.clone(), Some(previous));
                }
                (_, true, previous) => self.enter_scan(ctx, previous),
                _ => {}
            }
        }

        /// Draws the scan screen with the last error and a button to go back.
        fn scan_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
            let mut previous = None;
            if let Mode::Scanning(screen) = &mut self.mode {
                screen.view.draw(ui);
                previous = screen.previous.clone();
            }

            let message = self.message.clone();
            let mut back = false;
            crate::ui::bottom_bar(ctx, "scan-controls", IDLE_TITLE, |ui| {
                if let Some(previous) = &previous {
                    back = ui.button(back_label(&previous.name)).clicked();
                }
                if let Some(message) = &message {
                    ui.colored_label(egui::Color32::LIGHT_RED, message);
                }
            });
            if back && let Some(previous) = previous {
                self.dial(ctx, previous.target.clone(), Some(previous));
            }
        }

        /// Draws the connecting screen with a Cancel button.
        fn connecting_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
            let Mode::Connecting(pending) = &self.mode else {
                return;
            };
            let name = pending.target.path().to_string();
            let previous = pending.previous.clone();

            let mut cancel = false;
            let space = ui.available_height() / 3.0;
            ui.vertical_centered(|ui| {
                ui.add_space(space);
                ui.heading(format!("connecting to {name} ..."));
                ui.add_space(8.0);
                ui.spinner();
                ui.add_space(16.0);
                cancel = ui.add_sized(BUTTON, egui::Button::new("Cancel")).clicked();
            });
            crate::ui::bottom_bar(ctx, "connecting-controls", IDLE_TITLE, |_| {});
            if cancel {
                self.cancel_dial(&name, previous);
            }
        }

        /// Draws the picture, and the control bar while the pointer moves.
        ///
        /// The bar runs along the bottom of the window, with the stats
        /// overlay of `--debug` stacked on top of it. Both stay up while
        /// the pointer is on the bar, a picker is open, or a stats panel
        /// is expanded.
        fn watch_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
            let pinned = crate::ui::controls_pinned(ctx) || self.overlay_expanded();
            let show_controls = self.cursor.update(ctx, pinned);
            let available = ui.available_size();
            let video_rect = egui::Rect::from_min_size(ui.cursor().min, available);

            let Mode::Watching(watching) = &mut self.mode else {
                return;
            };
            watching.remote.draw(ui, available);
            if !show_controls {
                return;
            }

            let mut rescan = false;
            let bar = crate::ui::bottom_bar(ctx, "watch-controls", &watching.title, |ui| {
                watching.remote.controls(ui, "watch");
                rescan = ui
                    .button("Scan")
                    .on_hover_text("Read a new ticket off a QR code")
                    .clicked();
            });
            if self.options.playback.debug {
                let above_bar = video_rect.with_max_y(bar.min.y);
                watching.remote.draw_overlay(ui, above_bar);
            }
            let previous = rescan.then(|| watching.previous());
            if let Some(previous) = previous {
                self.enter_scan(ctx, Some(previous));
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use iroh_live::layout::LiveLayout;

        use super::{REDIAL_WAIT, REDIAL_WAIT_MAX, Refused, back_label};

        fn refused(strikes: u32) -> Refused {
            Refused {
                ticket: LiveLayout::default()
                    .ticket(iroh::SecretKey::generate().public(), "hello")
                    .expect("a valid broadcast name"),
                strikes,
            }
        }

        #[test]
        fn the_first_failure_waits_the_base_interval() {
            assert_eq!(refused(0).wait(), REDIAL_WAIT);
        }

        #[test]
        fn each_repeat_doubles_the_wait_up_to_the_ceiling() {
            assert_eq!(refused(1).wait(), REDIAL_WAIT * 2);
            assert_eq!(refused(2).wait(), REDIAL_WAIT * 4);
            assert_eq!(refused(4).wait(), REDIAL_WAIT_MAX);
        }

        /// Many failures in a row do not overflow the shift.
        #[test]
        fn a_ticket_that_never_connects_stays_at_the_ceiling() {
            assert_eq!(refused(u32::MAX).wait(), REDIAL_WAIT_MAX);
        }

        #[test]
        fn a_short_broadcast_name_is_on_the_button_whole() {
            assert_eq!(back_label("camera"), "Back to camera");
        }

        #[test]
        fn a_long_broadcast_name_is_cut_short() {
            let label = back_label("a-broadcast-with-a-name-nobody-should-have-chosen");
            assert_eq!(label, "Back to a-broadcast-with-a-name-...");
        }

        /// A cut by byte index would panic on this name.
        #[test]
        fn a_name_of_multi_byte_characters_is_cut_on_a_character() {
            let label = back_label(&"e\u{301}".repeat(40));
            assert!(label.starts_with("Back to "), "unexpected: {label}");
            assert!(label.ends_with("..."), "unexpected: {label}");
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{Start, Target, start};

    /// Parses a `watch` command line.
    fn watch_args(args: &[&str]) -> crate::args::WatchArgs {
        let line = ["irl", "watch"].into_iter().chain(args.iter().copied());
        let cli = crate::Cli::try_parse_from(line).expect("the flags are accepted");
        match cli.command {
            crate::Command::Watch(args) => *args,
            other => panic!("expected watch, got {other:?}"),
        }
    }

    /// Returns an endpoint id and a broadcast name.
    fn endpoint_and_name() -> (String, String) {
        (
            iroh::SecretKey::generate().public().to_string(),
            "hello".to_string(),
        )
    }

    #[test]
    fn a_ticket_on_its_own_is_dialed_before_the_window_opens() {
        let (id, name) = endpoint_and_name();
        let start = start(&watch_args(&["--endpoint-id", &id, "--name", &name]));
        assert!(matches!(start, Ok(Start::Dial(Target::Ticket(_)))));
    }

    #[test]
    fn a_ticket_alongside_scan_is_dialed_from_inside_the_window() {
        let (id, name) = endpoint_and_name();
        let start = start(&watch_args(&[
            "--scan",
            "--endpoint-id",
            &id,
            "--name",
            &name,
        ]));
        assert!(matches!(start, Ok(Start::TicketInWindow(_))));
    }

    #[test]
    fn a_path_on_a_relay_is_dialed_before_the_window_opens() {
        let (relay, _) = endpoint_and_name();
        let args = watch_args(&[
            "--relay",
            &relay,
            "--path",
            "channel/main",
            "--key",
            "viewer",
        ]);
        // The key a viewer's chain names.
        assert_eq!(args.key.as_deref(), Some("viewer"));
        let start = start(&args);
        let Ok(Start::Dial(Target::Path { path, .. })) = start else {
            panic!("expected a path to dial, got {start:?}");
        };
        assert_eq!(path.as_str(), "channel/main");
    }

    #[test]
    fn a_path_needs_a_relay_and_no_other_broadcast() {
        let (id, name) = endpoint_and_name();
        for line in [
            vec!["--path", "channel/main"],
            vec!["--relay", &id],
            vec![
                "--relay",
                &id,
                "--path",
                "a",
                "--endpoint-id",
                &id,
                "--name",
                &name,
            ],
            vec!["--relay", &id, "--path", "a", "--scan"],
        ] {
            let args = ["irl", "watch"].into_iter().chain(line.iter().copied());
            assert!(crate::Cli::try_parse_from(args).is_err(), "{line:?}");
        }
    }

    #[test]
    fn scan_without_a_ticket_opens_the_camera() {
        assert!(matches!(start(&watch_args(&["--scan"])), Ok(Start::Scan)));
    }

    #[test]
    fn a_run_that_names_no_broadcast_is_rejected() {
        let err = start(&watch_args(&[])).expect_err("nothing names a broadcast");
        assert!(
            err.to_string().contains("--endpoint-id"),
            "unexpected: {err}"
        );
    }
}
