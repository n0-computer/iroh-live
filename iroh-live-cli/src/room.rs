//! `irl room`: a multi-party room with a video grid and a chat.
//!
//! Members announce their broadcast names over gossip, and this window plays
//! each one in a grid. Chat is one more broadcast per member, see
//! [`iroh_live::rooms::chat`].
//! Every participant subscribes to every other, so this suits small groups.

use std::sync::Arc;

use iroh::protocol::Router;
use iroh_live::{
    EndpointConfig, Node,
    layout::LiveLayout,
    media::LocalBroadcast,
    rooms::{Room, RoomTicket, Rooms},
};
use n0_error::Result;
use tracing::info;

use crate::{
    args::RoomArgs,
    playback::Speaker,
    source,
    transport::{self, SharedNode},
};

use iroh_live::rooms::chat;

/// The name this node publishes its camera under in the room.
///
/// Names are scoped to the room, so one node can be in several rooms at once.
const BROADCAST_NAME: &str = "cam";

/// Runs the `room` command.
pub(crate) fn run(args: RoomArgs, rt: &tokio::runtime::Runtime) -> Result {
    let joined = rt.block_on(setup(&args))?;

    // eframe takes over the main thread. The guard lets code on it spawn onto
    // the runtime.
    let _guard = rt.enter();
    window::run(joined, args.playback, args.fullscreen)
}

/// This node's membership in the room, handed to the window.
struct Joined {
    node: SharedNode,
    broadcast: LocalBroadcast,
    /// The speaker every participant plays on, and what the microphone cancels.
    speaker: Option<Speaker>,
    room: Room,
    chat: chat::Writer,
    ticket: String,
    display_name: String,
}

/// Joins the room, publishes this node's camera, and prints the ticket.
async fn setup(args: &RoomArgs) -> Result<Joined> {
    // Opened first so the microphone can cancel its echo.
    let speaker = crate::playback::open_speaker(None).await?;
    // Rooms always serve, since other participants dial in.
    let endpoint = EndpointConfig::from_env()?.bind().await?;
    let node = Node::new(
        endpoint.clone(),
        iroh_live::layout::config((LiveLayout::default(), iroh_live::rooms::RoomsLayout)),
    );
    let rooms = Rooms::new(&node);
    // Mounts rooms' gossip next to the moq ALPNs.
    let router = rooms.mount(node.mount(Router::builder(endpoint))).spawn();
    let node = Arc::new(transport::Bound { node, router });
    let (_, joined) =
        transport::with_node(node, async |node| join(node, &rooms, args, speaker).await).await?;
    Ok(joined)
}

/// Joins the room over `node`, which the caller closes if this fails.
async fn join(
    node: &SharedNode,
    rooms: &Rooms,
    args: &RoomArgs,
    speaker: Option<Speaker>,
) -> Result<Joined> {
    let ticket = args.ticket.clone().unwrap_or_else(RoomTicket::generate);
    let display_name = args
        .display_name
        .clone()
        .unwrap_or_else(|| node.endpoint().id().fmt_short().to_string());
    let room = rooms.join(&ticket, Some(display_name.clone())).await?;

    let broadcast: LocalBroadcast = room.publish(BROADCAST_NAME)?;
    source::configure(&broadcast, &args.capture, speaker.as_ref()).await?;
    let chat = chat::Writer::new(room.publish(chat::NAME)?)?;

    let ticket = room.ticket().to_string();
    println!("room ticket: {ticket}");
    transport::print_qr(&ticket, args.no_qr);
    info!(ticket, display_name, "joined the room");

    Ok(Joined {
        node: node.clone(),
        broadcast,
        speaker,
        room,
        chat,
        ticket,
        display_name,
    })
}

mod window {
    //! The room window: a grid of everybody's pictures over a chat panel.

    use std::{
        collections::{BTreeSet, HashMap, HashSet, VecDeque},
        time::{Duration, Instant},
    };

    use eframe::egui;
    use iroh::EndpointId;
    use iroh_live::{
        media::{Player, VideoSource},
        rooms::{Room, RoomState},
    };
    use moq_ext_egui::{VideoView, egui_wgpu::RenderState};
    use n0_error::Result;
    use n0_future::task::AbortOnDropHandle;
    use n0_watcher::Watcher;
    use tokio::{sync::mpsc, task::JoinSet};
    use tracing::{info, warn};

    use super::{Joined, chat};
    use crate::{
        args::PlaybackArgs,
        playback::Speaker,
        shutdown::Teardown,
        transport::{PEER_TIMEOUT, Subscribed},
        ui::RemoteView,
    };

    /// How many chat messages queue up before the readers wait.
    const CHAT_QUEUE: usize = 64;

    /// How many chat lines are kept in the scrollback.
    const MAX_CHAT_LINES: usize = 200;

    /// Aspect ratio of every tile.
    const ASPECT: f32 = 16.0 / 9.0;

    /// Height of the chat panel when the window opens, in points.
    const CHAT_HEIGHT: f32 = 160.0;

    /// Height of the chat input line, in points.
    const CHAT_INPUT_HEIGHT: f32 = 22.0;

    /// How often the window checks its tiles when nothing else wakes it.
    const TILE_CHECK: Duration = Duration::from_secs(1);

    /// How long the grid waits before reopening a closed or failed broadcast.
    ///
    /// A member stays listed for minutes after its session dropped. The delay
    /// keeps the retries from spinning against a peer that is gone.
    const REOPEN_DELAY: Duration = Duration::from_secs(2);

    /// Opens the room window and runs it until it closes.
    pub(super) fn run(joined: Joined, playback: PlaybackArgs, fullscreen: bool) -> Result {
        let Joined {
            node,
            broadcast,
            speaker,
            room,
            chat,
            ticket,
            display_name,
        } = joined;
        let teardown = Teardown::new(node.clone())
            .with_room(room.clone())
            .with_broadcast(broadcast.clone());
        crate::ui::run_window("irl room", fullscreen, teardown.clone(), move |cc| {
            let (chat_tx, chat_rx) = mpsc::channel(CHAT_QUEUE);
            RoomApp {
                teardown,
                state: room.state(),
                known: RoomState::default(),
                _wake: wake_on_room(&cc.egui_ctx, &room),
                ctx: cc.egui_ctx.clone(),
                chat_tx,
                chat_rx,
                chat_readers: HashMap::new(),
                chat_writer: chat,
                room,
                ticket,
                display_name,
                tiles: Vec::new(),
                opening_keys: HashSet::new(),
                opening: JoinSet::new(),
                no_media: HashSet::new(),
                reconcile_at: None,
                chat: ChatState::default(),
                preview: VideoView::new(
                    &cc.egui_ctx,
                    "room-preview",
                    broadcast.video_source().as_ref().map(VideoSource::frames),
                    cc.wgpu_render_state.as_ref(),
                ),
                speaker,
                render_state: cc.wgpu_render_state.clone(),
                playback,
            }
        })
    }

    /// The room window.
    struct RoomApp {
        /// Leaves the room and closes the node when the window closes.
        teardown: Teardown,
        room: Room,
        /// The room's membership, read every pass.
        state: n0_watcher::Direct<RoomState>,
        /// The membership the grid and the chat last caught up with.
        known: RoomState,
        /// Where the chat readers hand messages over.
        chat_tx: mpsc::Sender<chat::Message>,
        /// Chat messages the readers handed over, drained every pass.
        chat_rx: mpsc::Receiver<chat::Message>,
        /// One chat reader per member that publishes chat.
        chat_readers: HashMap<EndpointId, AbortOnDropHandle<()>>,
        /// This member's chat broadcast.
        chat_writer: chat::Writer,
        /// Wakes the window when the room changes.
        _wake: AbortOnDropHandle<()>,
        ctx: egui::Context,
        /// The room's ticket, shown in the top bar.
        ticket: String,
        /// The name this node announced, used to label its own chat lines.
        display_name: String,
        /// The other members' broadcasts on screen, one tile each.
        tiles: Vec<PeerTile>,
        /// The broadcasts being opened, so none is opened twice.
        opening_keys: HashSet<(EndpointId, String)>,
        /// Subscriptions still opening, with their keys.
        opening: JoinSet<(EndpointId, String, Opening)>,
        /// The broadcasts without a media catalog, skipped while listed.
        no_media: HashSet<(EndpointId, String)>,
        /// When to reconcile the grid after a tile dropped or failed to open.
        reconcile_at: Option<Instant>,
        chat: ChatState,
        preview: VideoView,
        /// The speaker every peer plays on.
        speaker: Option<Speaker>,
        render_state: Option<RenderState>,
        /// The playback flags for every peer's broadcast.
        playback: PlaybackArgs,
    }

    /// One participant's broadcast in the grid.
    struct PeerTile {
        remote: EndpointId,
        /// The broadcast name, which tells two tiles of one peer apart.
        name: String,
        view: RemoteView,
        /// Keeps the subscription open and tells when the broadcast closed.
        sub: Subscribed,
    }

    /// A subscribed and playing broadcast, not yet in the grid.
    struct Opened {
        sub: Subscribed,
        player: Player,
    }

    /// How opening a member's broadcast ended.
    enum Opening {
        Opened(Box<Opened>),
        /// The broadcast has no catalog, such as a member's shared state.
        NoMedia,
        /// The broadcast could not be opened, and is retried while listed.
        Failed,
    }

    impl eframe::App for RoomApp {
        /// Follows the room's state and chat, and collects opened subscriptions.
        fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            self.apply_state();
            self.drain_chat();
            self.collect_opened(ctx);
            self.drop_closed(ctx);
        }

        fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
            let ctx = ui.ctx().clone();
            crate::ui::escape_leaves_fullscreen(&ctx);

            egui::Panel::top("room-bar").show(ui, |ui| self.bar_ui(ui, &ctx));
            egui::Panel::bottom("room-chat")
                .resizable(true)
                .default_size(CHAT_HEIGHT)
                .show(ui, |ui| self.chat_ui(ui));
            egui::CentralPanel::default().show(ui, |ui| self.grid_ui(ui));
        }

        fn on_exit(&mut self) {
            info!("exit");
            self.tiles.clear();
            self.teardown.run_blocking();
        }
    }

    impl RoomApp {
        /// Updates the grid, chat readers, and join and leave lines.
        ///
        /// Join and leave lines follow membership changes only. The grid also
        /// catches up when a reconcile is due, because a tile can close while
        /// the membership stays the same.
        fn apply_state(&mut self) {
            let state = self.state.get();
            let changed = state != self.known;
            let due = self.reconcile_at.is_some_and(|at| Instant::now() >= at);
            if !changed && !due {
                return;
            }
            if changed {
                for (remote, peer) in &state.members {
                    if !self.known.members.contains_key(remote) {
                        let name = peer.display_name.clone().unwrap_or_else(|| short(*remote));
                        self.chat.push_system(format!("{name} joined"));
                    }
                }
                for remote in self.known.members.keys() {
                    if !state.members.contains_key(remote) {
                        let name = self.label(*remote);
                        self.chat.push_system(format!("{name} left"));
                    }
                }
                self.known = state;
            }
            self.reconcile_at = None;
            self.reconcile_tiles();
            self.reconcile_chat();
        }

        /// Opens tiles for newly listed broadcasts and drops unlisted ones.
        fn reconcile_tiles(&mut self) {
            let wanted: BTreeSet<(EndpointId, String)> = self
                .known
                .members
                .iter()
                .flat_map(|(remote, peer)| {
                    peer.broadcasts
                        .iter()
                        .filter(|name| *name != chat::NAME)
                        .map(move |name| (*remote, name.clone()))
                })
                .collect();
            self.close_tiles("no longer published", |tile| {
                !wanted.contains(&(tile.remote, tile.name.clone()))
            });
            self.no_media.retain(|key| wanted.contains(key));
            for (remote, name) in wanted {
                let key = (remote, name.clone());
                if self.no_media.contains(&key) {
                    continue;
                }
                let shown = self
                    .tiles
                    .iter()
                    .any(|tile| tile.remote == remote && tile.name == name);
                if shown || !self.opening_keys.insert(key) {
                    continue;
                }
                info!(peer = %short(remote), %name, "subscribing to a member");
                self.opening.spawn(open(
                    self.room.clone(),
                    remote,
                    name,
                    self.playback,
                    self.speaker.clone(),
                ));
            }
        }

        /// Keeps one chat reader per member that publishes chat.
        fn reconcile_chat(&mut self) {
            let members = &self.known.members;
            self.chat_readers.retain(|remote, _| {
                members
                    .get(remote)
                    .is_some_and(|peer| peer.broadcasts.contains(chat::NAME))
            });
            for (remote, peer) in members {
                if peer.broadcasts.contains(chat::NAME) && !self.chat_readers.contains_key(remote) {
                    let reader = read_chat(
                        self.room.clone(),
                        *remote,
                        self.chat_tx.clone(),
                        self.ctx.clone(),
                    );
                    self.chat_readers
                        .insert(*remote, AbortOnDropHandle::new(tokio::spawn(reader)));
                }
            }
        }

        /// Schedules a grid reconcile after [`REOPEN_DELAY`].
        fn reconcile_later(&mut self, ctx: &egui::Context) {
            let at = Instant::now() + REOPEN_DELAY;
            self.reconcile_at = Some(self.reconcile_at.map_or(at, |due| due.min(at)));
            ctx.request_repaint_after(REOPEN_DELAY);
        }

        /// Appends the messages the chat readers handed over.
        fn drain_chat(&mut self) {
            while let Ok(message) = self.chat_rx.try_recv() {
                let sender = self.label(message.from);
                self.chat.push(sender, message.text);
            }
        }

        /// Moves finished subscriptions into the grid.
        fn collect_opened(&mut self, ctx: &egui::Context) {
            while let Some(result) = self.opening.try_join_next() {
                let (remote, name, opened) = match result {
                    Ok(result) => result,
                    Err(err) => {
                        warn!(error = %err, "a peer subscription task panicked");
                        continue;
                    }
                };
                let key = (remote, name.clone());
                self.opening_keys.remove(&key);
                let Opened { sub, player } = match opened {
                    Opening::Opened(opened) => *opened,
                    Opening::NoMedia => {
                        self.no_media.insert(key);
                        continue;
                    }
                    Opening::Failed => {
                        // Retried after a pause if the member still lists it.
                        self.reconcile_later(ctx);
                        continue;
                    }
                };
                if !self
                    .known
                    .members
                    .get(&remote)
                    .is_some_and(|peer| peer.broadcasts.contains(&name))
                {
                    // Withdrawn while opening. Dropping it leaves the session
                    // open, since it also carries the member's chat.
                    continue;
                }
                let view = RemoteView::new(
                    ctx,
                    &format!("{}-{name}", short(remote)),
                    player,
                    self.playback.decoder,
                    self.render_state.as_ref(),
                );
                self.tiles.push(PeerTile {
                    remote,
                    name,
                    view,
                    sub,
                });
            }
        }

        /// Drops tiles whose broadcast closed, to reopen them after a pause.
        ///
        /// A broadcast can end while the membership stays the same, for
        /// example when its session fails. The room drops a gone member only
        /// once its lease runs out, after minutes. Without this check the tile
        /// would freeze.
        ///
        /// The broadcast closes three seconds after no route serves it, which
        /// also covers a failed session.
        fn drop_closed(&mut self, ctx: &egui::Context) {
            let dropped =
                self.close_tiles("the broadcast ended", |tile| tile.sub.broadcast.is_closed());
            if dropped > 0 {
                self.reconcile_later(ctx);
            }
            if !self.tiles.is_empty() {
                // A tile without frames requests no repaints, so check on a
                // timer.
                ctx.request_repaint_after(TILE_CHECK);
            }
        }

        /// Removes the tiles `drop_it` selects and returns how many it removed.
        ///
        /// Dropping a tile stops its player. The session stays open, because
        /// it may carry other broadcasts of the same peer.
        fn close_tiles(&mut self, reason: &str, drop_it: impl Fn(&PeerTile) -> bool) -> usize {
            let mut dropped = 0;
            let mut index = 0;
            while index < self.tiles.len() {
                if !drop_it(&self.tiles[index]) {
                    index += 1;
                    continue;
                }
                let tile = self.tiles.remove(index);
                info!(
                    peer = %short(tile.remote),
                    name = %tile.name,
                    reason,
                    "dropping a peer tile"
                );
                dropped += 1;
            }
            dropped
        }

        /// Returns the display name of `remote`, or its short endpoint id.
        fn label(&self, remote: EndpointId) -> String {
            self.known
                .members
                .get(&remote)
                .and_then(|peer| peer.display_name.clone())
                .unwrap_or_else(|| short(remote))
        }

        /// Draws the top bar: the ticket and the participant count.
        fn bar_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
            ui.horizontal(|ui| {
                ui.label("Room ticket");
                if ui.button("Copy").clicked() {
                    ctx.copy_text(self.ticket.clone());
                }
                ui.separator();
                ui.label(format!("{} participants", self.tiles.len() + 1));
            });
        }

        /// Draws the grid: this node first, then one tile per peer broadcast.
        fn grid_ui(&mut self, ui: &mut egui::Ui) {
            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
            let available = ui.available_size();
            let count = self.tiles.len() + 1;
            let (cols, rows, cell) = layout(count, available);

            ui.add_space(((available.y - cell.y * rows as f32) * 0.5).max(0.0));
            let pad_x = ((available.x - cell.x * cols as f32) * 0.5).max(0.0);
            for row in 0..rows {
                ui.horizontal(|ui| {
                    ui.add_space(pad_x);
                    for col in 0..cols {
                        match row * cols + col {
                            index if index >= count => break,
                            0 => self.draw_self(ui, cell),
                            index => self.draw_peer(ui, index - 1, cell),
                        }
                    }
                });
            }
        }

        /// Draws this node's own picture as the first tile.
        fn draw_self(&mut self, ui: &mut egui::Ui, cell: egui::Vec2) {
            let response = ui.add_sized(cell, self.preview.render());
            tile_label(ui, response.rect, &format!("{} (you)", self.display_name));
        }

        /// Draws one peer's tile: the picture, its label, and the stats bar.
        fn draw_peer(&mut self, ui: &mut egui::Ui, index: usize, cell: egui::Vec2) {
            let Some(remote) = self.tiles.get(index).map(|tile| tile.remote) else {
                return;
            };
            let label = self.label(remote);
            let Some(tile) = self.tiles.get_mut(index) else {
                return;
            };
            let rect = tile.view.draw(ui, cell).rect;
            tile.view.draw_overlay(ui, rect);
            tile_label(ui, rect, &label);
        }

        /// Draws the chat scrollback and the line being typed.
        fn chat_ui(&mut self, ui: &mut egui::Ui) {
            let history = (ui.available_height() - CHAT_INPUT_HEIGHT - 6.0).max(0.0);
            egui::ScrollArea::vertical()
                .max_height(history)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for line in &self.chat.lines {
                        match &line.sender {
                            None => {
                                ui.label(
                                    egui::RichText::new(&line.text)
                                        .italics()
                                        .color(egui::Color32::GRAY),
                                );
                            }
                            Some(sender) => {
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(format!("{sender}:")).strong());
                                    ui.label(&line.text);
                                });
                            }
                        }
                    }
                });

            let response = ui.add_sized(
                [ui.available_width(), CHAT_INPUT_HEIGHT],
                egui::TextEdit::singleline(&mut self.chat.input).hint_text("Message"),
            );
            if response.lost_focus() && ui.input(|state| state.key_pressed(egui::Key::Enter)) {
                self.send_chat();
                // Keep the focus so the next message can be typed right away.
                response.request_focus();
            }
        }

        /// Sends the typed message and shows it locally.
        ///
        /// The chat readers skip this node, so the local copy is the only one
        /// shown.
        fn send_chat(&mut self) {
            let text = self.chat.input.trim().to_string();
            if text.is_empty() {
                return;
            }
            self.chat.input.clear();
            self.chat_writer.send(text.clone());
            self.chat.push(self.display_name.clone(), text);
        }
    }

    /// Reads member `from`'s chat into `tx`, waking the window on each message.
    async fn read_chat(
        room: Room,
        from: EndpointId,
        tx: mpsc::Sender<chat::Message>,
        ctx: egui::Context,
    ) {
        let (read_tx, mut read_rx) = mpsc::channel(1);
        let forward = async move {
            while let Some(message) = read_rx.recv().await {
                if tx.send(message).await.is_err() {
                    return;
                }
                ctx.request_repaint();
            }
        };
        tokio::join!(chat::read(room, from, read_tx), forward);
    }

    /// Wakes the window whenever the room's state changes.
    fn wake_on_room(ctx: &egui::Context, room: &Room) -> AbortOnDropHandle<()> {
        let ctx = ctx.clone();
        let mut state = room.state();
        AbortOnDropHandle::new(tokio::spawn(async move {
            while state.updated().await.is_ok() {
                ctx.request_repaint();
            }
        }))
    }

    /// Subscribes to a member's broadcast and plays it, returning the key with the outcome.
    async fn open(
        room: Room,
        remote: EndpointId,
        name: String,
        playback: PlaybackArgs,
        speaker: Option<Speaker>,
    ) -> (EndpointId, String, Opening) {
        let opened = open_inner(room, remote, &name, playback, speaker).await;
        (remote, name, opened)
    }

    /// Subscribes to `name` of `remote` and starts playing it.
    ///
    /// Fails when the broadcast cannot be reached or produces no catalog
    /// within [`PEER_TIMEOUT`], and finds no media when its publisher has no
    /// catalog track.
    async fn open_inner(
        room: Room,
        remote: EndpointId,
        name: &str,
        playback: PlaybackArgs,
        speaker: Option<Speaker>,
    ) -> Opening {
        let config = crate::playback::player_config(&playback, speaker.as_ref());
        // A member may announce a name it never publishes.
        let opened = tokio::time::timeout(PEER_TIMEOUT, async {
            let subscription = room.subscribe(remote, name).await?;
            if lacks_catalog(&subscription.broadcast()).await {
                return n0_error::Ok(None);
            }
            crate::playback::open(Subscribed::open(subscription), config)
                .await
                .map(Some)
        });
        match opened.await {
            Ok(Ok(Some((sub, player)))) => Opening::Opened(Box::new(Opened { sub, player })),
            Ok(Ok(None)) => {
                info!(peer = %short(remote), %name, "peer broadcast has no catalog, not showing it");
                Opening::NoMedia
            }
            Ok(Err(err)) => {
                warn!(peer = %short(remote), %name, error = format_args!("{err:#}"), "peer broadcast failed to open");
                Opening::Failed
            }
            Err(_) => {
                warn!(peer = %short(remote), %name, "peer broadcast produced no catalog");
                Opening::Failed
            }
        }
    }

    /// Reports whether the publisher of `broadcast` has no catalog track, so it carries no media.
    ///
    /// The publisher answers at once. A player asks again for a missing
    /// catalog instead, since it may come later.
    async fn lacks_catalog(broadcast: &moq_net::broadcast::Consumer) -> bool {
        use moq_net::{Error, StreamError};
        matches!(
            moq_mux::catalog::Consumer::<()>::new(broadcast, Default::default()).await,
            Err(moq_mux::Error::Moq(
                Error::NotFound | Error::Stream(StreamError::NotFound)
            ))
        )
    }

    /// Returns columns, rows, and cell size for `count` tiles in `available`.
    ///
    /// The column count is the square root rounded up, which keeps the grid
    /// close to square. Cells are 16:9 and the views letterbox into them.
    fn layout(count: usize, available: egui::Vec2) -> (usize, usize, egui::Vec2) {
        let cols = ((count as f32).sqrt().ceil() as usize).max(1);
        let rows = count.div_ceil(cols).max(1);
        let width = (available.x / cols as f32).min(available.y / rows as f32 * ASPECT);
        (
            cols,
            rows,
            egui::vec2(width.max(1.0), (width / ASPECT).max(1.0)),
        )
    }

    /// Draws a name in the corner of a tile.
    fn tile_label(ui: &egui::Ui, rect: egui::Rect, text: &str) {
        let painter = ui.painter_at(rect);
        let galley = painter.layout_no_wrap(
            text.to_string(),
            egui::FontId::monospace(11.0),
            egui::Color32::WHITE,
        );
        let at = rect.left_top() + egui::vec2(4.0, 4.0);
        painter.rect_filled(
            egui::Rect::from_min_size(at, galley.size() + egui::vec2(6.0, 2.0)),
            2.0,
            egui::Color32::from_black_alpha(160),
        );
        painter.galley(at + egui::vec2(3.0, 1.0), galley, egui::Color32::WHITE);
    }

    /// Returns the short form of an endpoint id.
    fn short(remote: EndpointId) -> String {
        remote.fmt_short().to_string()
    }

    /// The chat scrollback and the line being typed.
    #[derive(Debug, Default)]
    struct ChatState {
        lines: VecDeque<ChatLine>,
        input: String,
    }

    /// One line of the scrollback.
    #[derive(Debug)]
    struct ChatLine {
        /// Who said it, or `None` for a room event.
        sender: Option<String>,
        text: String,
    }

    impl ChatState {
        /// Appends a message from `sender`.
        fn push(&mut self, sender: String, text: String) {
            self.append(ChatLine {
                sender: Some(sender),
                text,
            });
        }

        /// Appends a room event, such as a member joining.
        fn push_system(&mut self, text: String) {
            self.append(ChatLine { sender: None, text });
        }

        /// Appends `line`, dropping the oldest once the scrollback is full.
        fn append(&mut self, line: ChatLine) {
            self.lines.push_back(line);
            if self.lines.len() > MAX_CHAT_LINES {
                self.lines.pop_front();
            }
        }
    }
}
