//! Shows one camera tile per member of an iroh-live room, with sound.
//!
//! Every member publishes its camera and microphone as the `cam` broadcast and
//! plays the broadcast of every other member. The tiles sit in a grid that
//! changes its layout as members join and leave. Each tile has a thin frame,
//! a tile under the pointer grows and sways a little, and a shader draws a slow
//! drift of light behind the grid.
//!
//! ```sh
//! cargo run --manifest-path moq-ext-bevy/Cargo.toml --example room -- --name a
//! # in a second terminal, with the ticket the first one printed
//! cargo run --manifest-path moq-ext-bevy/Cargo.toml --example room -- <TICKET> --name b
//! ```

use bevy::{
    asset::embedded_asset, camera::ScalingMode, log::LogPlugin, prelude::*, reflect::TypePath,
    render::render_resource::AsBindGroup, shader::ShaderRef,
};
use clap::Parser;
use iroh::EndpointId;
use iroh_live::{
    EndpointConfig, RoomsNode,
    media::{
        AudioMode, AudioSource, LocalBroadcast, Player, PlayerConfig, RoomExt, VideoEncoding,
        VideoRendition,
        audio::{aec, capture, playback::Engine},
        audio_encoding,
        spec::{
            AudioSourceSpec, MediaSpec, TestPattern, TestTone, VideoOpenOptions, VideoSourceSpec,
        },
        video,
    },
    rooms::{MemberConnection, Room, RoomTicket},
};
use moq_ext_bevy::{VideoTexture, VideoTexturePlugin};
use n0_error::{Result, StdResultExt};
use n0_watcher::Watcher;
use tokio::runtime;
use tracing::{info, warn};

/// The broadcast each member publishes its camera and microphone on.
const CAM: &str = "cam";
/// The part of the world the camera always shows, which the grid fills.
const VIEW: Vec2 = Vec2::new(16.0, 9.0);

#[derive(Debug, Parser)]
#[command(about = "Shows the camera of every member of an iroh-live room")]
struct Args {
    /// The room to join. Without one, a new room is opened.
    ticket: Option<RoomTicket>,
    /// The name the others see.
    #[arg(long)]
    name: Option<String>,
    /// Sends a test pattern and beeps instead of the camera and microphone.
    #[arg(long)]
    test: bool,
}

/// The joined room, and what this member publishes into it.
#[derive(Resource)]
struct RoomView {
    tokio: runtime::Handle,
    room: Room,
    /// How remote members play: on the speaker if one opened.
    playback: PlayerConfig,
    /// The camera and microphone, published while this lives.
    cam: LocalBroadcast,
}

/// A member's tile and its name label.
#[derive(Component)]
struct Tile {
    /// The member the tile shows, `None` for this member.
    peer: Option<EndpointId>,
    label: Entity,
    /// The player of a remote member, which plays its audio too.
    _player: Option<Player>,
}

/// The material of the plane behind the tiles, drawn by `backdrop.wesl` next to this file.
#[derive(Debug, Clone, Asset, TypePath, AsBindGroup)]
struct Backdrop {}

impl Material for Backdrop {
    fn fragment_shader() -> ShaderRef {
        "embedded://room/backdrop.wesl".into()
    }
}

fn main() -> Result<()> {
    let rt = runtime::Runtime::new().std_context("starting tokio")?;
    let (node, view) = rt.block_on(join(&Args::parse()))?;
    // Bevy runs its systems on its own threads, which enter `RoomView::tokio`.
    let _guard = rt.enter();
    let mut app = App::new();
    app.add_plugins(DefaultPlugins.set(LogPlugin {
        filter: "warn,wgpu=error,room=info".into(),
        ..default()
    }));
    // The shader lives in the binary, so it loads from any working directory.
    // It goes in before the material's plugin, which loads it when added.
    embedded_asset!(app, "examples", "backdrop.wesl");
    app.add_plugins((
        VideoTexturePlugin::default(),
        MaterialPlugin::<Backdrop>::default(),
    ))
    .insert_resource(view)
    .add_systems(Startup, setup)
    .add_systems(Update, (sync_tiles, animate).chain())
    .run();
    // `run` drops `RoomView`, which leaves the room; the shutdown waits for that.
    rt.block_on(node.shutdown());
    Ok(())
}

/// Binds a node, joins the room, publishes the camera and microphone, and opens the speaker.
async fn join(args: &Args) -> Result<(RoomsNode, RoomView)> {
    let node = RoomsNode::bind(EndpointConfig::from_env()?).await?;
    let ticket = args.ticket.clone().unwrap_or_else(RoomTicket::generate);
    let room = node.rooms.join(&ticket, args.name.clone()).await?;
    println!("room ticket: {}", room.ticket());

    let speaker = Engine::open(Default::default())
        .await
        .inspect_err(|err| warn!(error = %err, "no audio output, members play without sound"))
        .ok();
    let cam: LocalBroadcast = room.publish(CAM)?;
    let spec = if args.test {
        MediaSpec::new(VideoSourceSpec::Test(TestPattern::Bounce))
            .with_audio(AudioSourceSpec::Test(TestTone::Beeps))
    } else {
        MediaSpec::new(VideoSourceSpec::Camera(None))
    };
    let options = VideoOpenOptions::default().with_size(video::Size::new(640, 360));
    let encoding = VideoEncoding::single(VideoRendition::p360());
    cam.set_spec(&spec, &options, encoding).await?;
    // A spec opens the microphone without echo cancellation, so it opens here
    // with the speaker's canceller, and the others do not hear themselves.
    if !args.test {
        let mut mic = capture::Config::default();
        let canceller = speaker
            .as_ref()
            .map(|engine| engine.canceller(aec::Config::default()));
        mic.aec = canceller.transpose().std_context("cancelling the echo")?;
        cam.set_audio(AudioSource::microphone(mic).await?, audio_encoding::voice())?;
    }
    let view = RoomView {
        tokio: runtime::Handle::current(),
        playback: PlayerConfig::default().with_audio(AudioMode::play_or_decode(speaker)),
        room,
        cam,
    };
    Ok((node, view))
}

/// Spawns the camera, which shows the grid head-on, and the backdrop behind the grid.
fn setup(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut backdrops: ResMut<Assets<Backdrop>>,
) {
    let projection = OrthographicProjection {
        scaling_mode: ScalingMode::AutoMin {
            min_width: VIEW.x + 1.0,
            min_height: VIEW.y + 1.0,
        },
        ..OrthographicProjection::default_3d()
    };
    let camera = Transform::from_xyz(0.0, 0.0, 10.0);
    commands.spawn((Camera3d::default(), Projection::from(projection), camera));
    // Large enough to fill a window of any shape.
    commands.spawn((
        Mesh3d(meshes.add(Rectangle::from_size(VIEW * 4.0))),
        MeshMaterial3d(backdrops.add(Backdrop {})),
        Transform::from_xyz(0.0, 0.0, -1.0),
    ));
}

/// Adds a tile for each member that joined, removes the tiles of members that left, and names them.
///
/// This member's own tile shows the camera before encoding. A member whose
/// last direct session closed counts as gone, which is sooner than the room
/// drops it.
fn sync_tiles(
    mut commands: Commands,
    view: Res<RoomView>,
    tiles: Query<(Entity, &Tile)>,
    mut labels: Query<&mut Text>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    let state = view.room.state().get();
    let here = |peer: &EndpointId| {
        let member = state.members.get(peer);
        member.is_some_and(|m| !matches!(m.connection, MemberConnection::Disconnected { .. }))
    };
    for (entity, tile) in &tiles {
        if let Some(peer) = tile.peer.filter(|peer| !here(peer)) {
            info!(peer = %peer.fmt_short(), "a member left");
            commands.entity(entity).despawn();
            commands.entity(tile.label).despawn();
        } else if let Ok(mut text) = labels.get_mut(tile.label) {
            let name = tile.peer.map(|peer| state.member_name(peer));
            text.set_if_neq(Text(name.unwrap_or_else(|| "you".into())));
        }
    }
    // Watching subscribes from a task on the runtime.
    let _runtime = view.tokio.enter();
    let peers = state.members.keys().filter(|peer| here(peer)).copied();
    for peer in std::iter::once(None).chain(peers.map(Some)) {
        if tiles.iter().any(|(_, tile)| tile.peer == peer) {
            continue;
        }
        let (frames, player) = match peer {
            None => (view.cam.video_source().map(|source| source.frames()), None),
            Some(peer) => match view.room.watch(peer, CAM).play(view.playback.clone()) {
                Ok(player) => (Some(player.video_frames()), Some(player)),
                Err(err) => {
                    warn!(peer = %peer.fmt_short(), error = %err, "could not play the member");
                    continue;
                }
            },
        };
        info!(peer = ?peer.map(|peer| peer.fmt_short().to_string()), "a tile joined");
        let label = commands
            .spawn((
                Text::default(),
                TextFont::from_font_size(14.0),
                BackgroundColor(Color::srgba(0.0, 0.0, 0.0, 0.5)),
                bevy::ui::Node {
                    position_type: PositionType::Absolute,
                    padding: UiRect::axes(px(6), px(2)),
                    ..default()
                },
            ))
            .id();
        let mut unlit = |base_color| {
            MeshMaterial3d(materials.add(StandardMaterial {
                base_color,
                unlit: true,
                ..default()
            }))
        };
        let quad = meshes.add(Rectangle::new(1.0, 1.0));
        let mut tile = commands.spawn((
            Tile {
                peer,
                label,
                _player: player,
            },
            Mesh3d(quad.clone()),
            unlit(Color::WHITE),
            // It grows in from the middle.
            Transform::from_scale(Vec3::ZERO),
            // A thin frame behind the picture, about as wide on all sides of a 16:9 one.
            children![(
                Mesh3d(quad),
                unlit(Color::srgb(0.20, 0.17, 0.34)),
                Transform::from_xyz(0.0, 0.0, -0.01).with_scale(Vec3::new(1.02, 1.035, 1.0)),
            )],
        ));
        if let Some(frames) = frames {
            tile.insert(VideoTexture::new(frames));
        }
    }
}

/// Moves the tiles to their grid cells and keeps the name labels at their corners.
///
/// The own tile comes first. Each tile takes the shape of its picture, and
/// the tile under the pointer grows and sways.
fn animate(
    time: Res<Time>,
    window: Single<&Window>,
    camera: Single<(&Camera, &GlobalTransform)>,
    mut tiles: Query<(&Tile, &mut Transform, Option<&VideoTexture>)>,
    mut labels: Query<&mut bevy::ui::Node>,
) {
    let (camera, eye) = *camera;
    let cursor = window.cursor_position();
    let cursor = cursor.and_then(|at| camera.viewport_to_world(eye, at).ok());
    let cursor = cursor.map(|ray| ray.origin.truncate());
    let mut tiles: Vec<_> = tiles.iter_mut().collect();
    tiles.sort_by_key(|(tile, ..)| tile.peer);
    // As many columns as rows or one more, so the grid stays wide.
    let cols = (tiles.len() as f32).sqrt().ceil().max(1.0);
    let rows = (tiles.len() as f32 / cols).ceil();
    let cell = VIEW / cols;
    let step = 1.0 - (-10.0 * time.delta_secs()).exp();
    for (i, (tile, mut transform, video)) in tiles.into_iter().enumerate() {
        let (col, row) = (i as f32 % cols, (i as f32 / cols).floor());
        let home = Vec2::new(col - (cols - 1.0) / 2.0, (rows - 1.0) / 2.0 - row) * cell;
        let hovered = cursor.is_some_and(|at| (at - home).abs().cmplt(cell / 2.0).all());
        let hover = if hovered { 1.0 } else { 0.0 };
        // The largest size of the picture's shape that fits the cell, 16:9 before the first frame.
        let size = video.map(|video| video.size().as_vec2());
        let size = size.filter(|size| size.y > 0.0).unwrap_or(VIEW);
        let aspect = size.x / size.y;
        let inner = cell * 0.92;
        let fit = Vec2::new(inner.x.min(inner.y * aspect), inner.y.min(inner.x / aspect));
        transform.translation = transform.translation.lerp(home.extend(hover), step);
        let (grow, sway) = (
            1.0 + 0.04 * hover,
            (time.elapsed_secs() * 3.0).sin() * 0.01 * hover,
        );
        transform.scale = transform.scale.lerp((fit * grow).extend(1.0), step);
        transform.rotation = Quat::from_rotation_z(sway);

        let corner = transform.translation - transform.scale / 2.0;
        if let Ok(at) = camera.world_to_viewport(eye, corner.with_z(0.0))
            && let Ok(mut node) = labels.get_mut(tile.label)
        {
            node.left = px(at.x + 6.0);
            node.top = px(at.y - 26.0);
        }
    }
}
