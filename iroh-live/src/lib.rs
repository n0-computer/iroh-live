//! Live audio and video over iroh.
//!
//! A [`Node`] publishes and subscribes to broadcasts at paths, over a direct
//! session with a peer or an attached relay. [`node`] re-exports
//! iroh-live-node, the layer under the facade, and [`moq_net`] the moq-net it
//! builds on. `media` and `rooms` gather the media and rooms crates, each behind
//! its feature.
//!
//! The moq crates are pinned to a git rev of moq-dev/moq `main`, so this crate
//! is not on crates.io yet.
//!
//! The node takes any path. iroh-live ships one convention,
//! [`layout::LiveLayout`], which publishes a peer's broadcasts at
//! `<root>/<peer>/<name>` (the root is `live` by default) and lets each peer
//! publish only under its own id. An application with its own scheme passes
//! its own paths and policy, see [`NodeConfig::with_policy`].
//!
//! A [`BroadcastTicket`] names a peer and the path it publishes at, whatever
//! the layout. [`Node::subscribe_ticket`] grants the ticket's publisher that
//! one path while the subscription lives, so a viewer needs no layout.
#![cfg_attr(
    all(feature = "player", feature = "publisher"),
    doc = r#"
This publishes a test pattern and plays someone else's broadcast:

```no_run
use iroh::protocol::Router;
use iroh_live::{
    BroadcastTicket, EndpointConfig, Node,
    layout::LiveLayout,
    media::{
        LocalBroadcast, PlayerConfig, SubscriptionExt, VideoEncoding, VideoRendition,
        VideoSource, video,
    },
};

# async fn run(ticket: BroadcastTicket) -> Result<(), Box<dyn std::error::Error>> {
let layout = LiveLayout::default();
let endpoint = EndpointConfig::from_env()?.bind().await?;
let node = Node::new(endpoint.clone(), layout.config());
// Accepts the peers that read the broadcast. Keep the router alive.
let router = node.mount(Router::builder(endpoint)).spawn();

// Created in the node's route table: peers read it without a copy.
let broadcast: LocalBroadcast = layout.publish(&node, "studio")?;
let source = VideoSource::test_pattern(
    video::Size::new(1280, 720),
    video::FrameRate::new(30, 1).expect("a valid rate"),
)?;
broadcast.set_video(
    source,
    VideoEncoding::ladder([VideoRendition::p360(), VideoRendition::p720()]),
)?;
println!("share {}", layout.ticket(node.id(), "studio")?);

let subscription = node.subscribe_ticket(&ticket).await?;
let player = subscription.remote_broadcast().play(PlayerConfig::default())?;
let mut frames = player.video_frames();
while let Some(frame) = frames.next().await {
    // hand `frame` to a renderer
#   drop(frame);
}

// Shuts the node down and every mounted service, then closes the endpoint.
router.shutdown().await?;
# Ok(())
# }
```
"#
)]
//!
//! [`EndpointConfig::apply`] composes with your own endpoint builder, and
//! [`calls::Calls`] places and answers one-to-one calls over a layout.
//!
//! The main types:
//!
//! - [`Node`]: the node, mounted on the application's router with
//!   [`Node::mount`].
//! - [`layout::LiveLayout`]: the `<root>/<peer>/<name>` path convention.
//! - [`BroadcastTicket`]: a publisher's endpoint id and the path of a broadcast.
//! - [`calls::Calls`]: one-to-one calls.
#![cfg_attr(
    feature = "rooms",
    doc = "- [`RoomsNode`]: a node that serves live broadcasts and rooms, bound in one call."
)]
#![cfg_attr(
    feature = "publisher",
    doc = "- [`LocalBroadcast`](media::LocalBroadcast): a broadcast this node publishes, from [`media`]."
)]
#![cfg_attr(
    feature = "player",
    doc = "- [`RemoteBroadcast`](media::RemoteBroadcast): a broadcast this node plays, from [`media`]."
)]
//!
//! The futures differ in what dropping them leaves behind:
//!
//! | Future | Cancellation safe | Dropping it |
//! |---|---|---|
//! | [`EndpointConfig::bind`] | yes | nothing is bound |
//! | [`Node::subscribe`], [`Node::subscribe_ticket`] | yes | abandons the wait, and a dial it started continues for other callers |
//! | [`calls::Calls::call`], [`calls::Calls::answer`] | yes | hangs up |
//! | [`EndpointConfig::apply`] | yes | the builder is lost, nothing is bound |
//! | [`Node::shutdown`] | no, idempotent | call again to finish |
//!
//! [`Node::shutdown`] does not close the endpoint. Whoever binds it closes
//! it, directly or through `Router::shutdown`.
//!
//! `media`, [`node`] and `rooms` list their own futures.
//! No public call takes a deadline. Bound a wait with `tokio::time::timeout`.
//!
//! Each call returns the error of the crate that runs it: [`node::Error`] from
//! the node and the layout, [`EndpointError`] from [`EndpointConfig`],
//! `media::Error` from sources, publishing and playback, `rooms::Error` from
//! rooms, and [`calls::Error`] from calls. Each one converts into [`Error`], so
//! `?` works in a function that returns it.
//!
//! Only `crypto-aws-lc-rs` is on by default. `crypto-rind`, `crypto-ring` and
//! `crypto-aws-lc-rs` pick the rustls backend that iroh and moq share, see
//! [`crypto_provider`]. With more than one on, ring wins over aws-lc-rs and
//! both over rind, so `crypto-rind` needs default features off. The default
//! moves to `crypto-rind` once rind releases per-path QUIC keys.
//!
//! `player` builds the receive side of `media`, `publisher` the send side,
//! and `media` both. Device features turn on their side: `capture`, `file`
//! and `rpicam` imply `publisher`, `playback`, `render` and `record` imply
//! `player`. `pipewire`, `pulseaudio` and the hardware codecs apply to
//! whichever side is on; `pipewire` with `publisher` also builds device
//! capture.
//! `full` is the usual app set, and `rooms` re-exports `iroh-live-rooms`
//! and adds `RoomsNode`.
//! Without a side the crate is the node, the layout, calls and endpoint
//! setup.

#![forbid(unsafe_code)]

pub mod calls;
mod error;
#[cfg(feature = "player")]
mod network;
#[cfg(all(feature = "player", feature = "rooms"))]
mod room;
#[cfg(feature = "rooms")]
mod rooms_node;

/// Sources, broadcasts and players, with the codec stacks they sit on.
///
/// The `player` feature brings the player and the decoders, `publisher` the
/// publisher, the encoders and the sources. `media` turns on both.
#[cfg(any(feature = "player", feature = "publisher"))]
pub mod media {
    pub use moq_audio as audio;
    #[cfg(feature = "player")]
    pub use moq_ext_player::{
        Adaptation, AudioFrame, AudioFrames, AudioMode, AudioPlaybackStats, Catalog,
        DEFAULT_LATENCY, Delay, FrameTiming, IMMEDIATE_LATENCY, MediaKind, NetworkSample,
        PlaybackStats, Player, PlayerConfig, PlayerStatus, RemoteBroadcast, RenditionMode,
        VideoBacklog, VideoPlaybackStats, video_rendition,
    };
    #[cfg(feature = "publisher")]
    pub use moq_ext_publisher::{
        AudioEncodeStats, AudioEncoding, EncodeStats, LocalBroadcast, MediaEncoding, PublishStats,
        PublishStatus, RenditionState, VideoEncoding, VideoRendition, audio_encoding,
    };
    #[cfg(all(target_os = "linux", feature = "pipewire", feature = "publisher"))]
    pub use moq_ext_sources::PortalGrant;
    #[cfg(any(feature = "capture", all(feature = "pipewire", feature = "publisher")))]
    pub use moq_ext_sources::screen_source;
    pub use moq_ext_sources::{
        AudioFormat, Backend, Error, SlotState, SourceClosed, UnknownBackend, VideoFormat,
        VideoFrames,
    };
    #[cfg(feature = "file")]
    pub use moq_ext_sources::{AudioInfo, MediaFile, MediaInfo, VideoFileConfig, VideoInfo};
    #[cfg(feature = "publisher")]
    pub use moq_ext_sources::{
        AudioSource, BouncePattern, EncodedAudio, EncodedFrame, EncodedVideo, FileEnd, FrameSender,
        VideoSource, VideoSwitch, spec,
    };
    #[cfg(all(target_os = "linux", feature = "rpicam"))]
    pub use moq_ext_sources::{RpicamConfig, rpicam_h264};
    pub use moq_net::bandwidth::Rate;
    pub use moq_video as video;
    /// The `wgpu` crate that [`video::render`] draws with.
    ///
    /// Name `wgpu` types through it, so they always match the renderer's
    /// version, instead of depending on `wgpu` directly.
    #[cfg(feature = "render")]
    pub use wgpu;

    #[cfg(feature = "player")]
    pub use crate::network::SubscriptionExt;
    #[cfg(all(feature = "player", feature = "rooms"))]
    pub use crate::room::RoomExt;
}
pub use iroh_live_node as node;
/// The moq-net this crate builds against.
pub use iroh_live_node::moq_net;
// A type that a top-level item's method takes or returns is top-level too,
// so a caller never has to guess which path holds it.
#[cfg(feature = "rooms")]
pub use self::rooms_node::RoomsNode;
pub use iroh_live_node::{
    Audience, BroadcastTicket, Congestion, ConnectOptions, EndpointConfig, EndpointError, Grant,
    LinkKind, Mdns, MinimalPreset, MoqPreset, NetworkPath, NetworkPathKind, NetworkSample, Node,
    NodeConfig, Publication, Reach, RelayConfig, RelayLink, RelayStatus, ServingLink, Session,
    Subscription, UnpublishOnDrop, ValueError, ValueReader, ValueWriter, crypto_provider, layout,
    load_or_create_secret_key,
};
#[cfg(feature = "rooms")]
pub use iroh_live_rooms as rooms;
/// Typed JSON tracks over moq-net, including a latest-value track.
///
/// [`snapshot`](json::snapshot) is the latest-value track, for state such
/// as a setting. [`Consumer::latest`](json::snapshot::Consumer::latest) skips
/// to the newest value. A track keeps its newest group, so a late reader gets
/// the current value at once without the writer repeating it.
/// [`stream`](json::stream) is the lossless log, for records that must all
/// arrive.
///
/// [`Node::publish_value`] publishes a broadcast with one latest-value track,
/// and [`Subscription::value_track`] reads it with a [`ValueReader`] that
/// follows the subscription to a restarted publisher. In a room,
/// `Room::publish_value` publishes one to the members, and
/// `Room::read_values` reads it from each of them. A track next to media
/// goes through `LocalBroadcast::value_track`, and any other through
/// [`ValueWriter::new`] on a track of your own. The track counts
/// milliseconds, and the [`ValueWriter`] stamps each update with the time it
/// is made. This publishes a latency in milliseconds and reads it back:
///
/// ```no_run
/// use iroh_live::{Audience, Node, Reach, layout::LiveLayout};
///
/// # async fn run(node: Node, other: Node) -> Result<(), Box<dyn std::error::Error>> {
/// let path = LiveLayout::default().path(node.id(), "control")?;
/// let (_publication, latency) =
///     node.publish_value::<u64>(path.clone(), Audience::Granted, "latency")?;
/// latency.update(&150)?;
///
/// // On another node.
/// let subscription = other.subscribe(&path, Reach::Direct(node.id())).await?;
/// let mut latency = subscription.value_track::<u64>("latency")?;
/// while let Some(newest) = latency.latest().await? {
///     println!("latency {} ms", newest.value);
/// }
/// # Ok(())
/// # }
/// ```
pub use moq_json as json;

pub use self::error::Error;

/// The Rust programs of the guide in `docs/`, compiled as doctests.
///
/// Each page's `rust` blocks build against the current API, so a guide
/// program cannot drift from the code. A block marked `ignore` is a fragment
/// and is not compiled.
#[cfg(all(
    doctest,
    feature = "full",
    feature = "file",
    feature = "jwt",
    feature = "rooms"
))]
mod guide {
    macro_rules! pages {
        ($($(#[$attr:meta])* $name:ident => $path:literal),* $(,)?) => {
            $(
                $(#[$attr])*
                #[doc = include_str!(concat!("../../docs/", $path))]
                mod $name {}
            )*
        };
    }

    pages! {
        library_quickstart => "getting-started/library-quickstart.md",
        publish => "guides/publish.md",
        audio => "guides/audio.md",
        watch => "guides/watch.md",
        call => "guides/call.md",
        rooms => "guides/rooms.md",
        custom_paths => "advanced/custom-paths.md",
        publish_through_relay => "guides/publish-through-relay.md",
        data => "advanced/data.md",
        record => "advanced/record.md",
        tune => "advanced/tune.md",
        control_access => "advanced/control-access.md",
        tokens => "advanced/tokens.md",
        concepts_nodes => "advanced/nodes.md",
        concepts_paths => "advanced/paths.md",
        reference_player => "reference/player.md",
        // The tutorial cancels the speaker's echo.
        #[cfg(feature = "aec")]
        call_app => "advanced/call-app.md",
    }
}

/// Compiles the examples in `README.md` as doctests.
#[cfg(all(doctest, feature = "capture", feature = "player"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
