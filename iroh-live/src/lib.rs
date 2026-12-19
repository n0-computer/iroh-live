//! Live audio and video over iroh.
//!
//! A [`Node`] publishes and subscribes to broadcasts at paths, over a direct
//! session with a peer or through a media relay, a server that fans
//! broadcasts out to many readers. [`node`] re-exports iroh-live-node, the
//! layer under the facade, and [`moq_net`] the moq-net it builds on. `media`
//! and `rooms` gather the media and rooms crates, each behind its feature.
//!
//! The moq crates are pinned to a git rev of moq-dev/moq `main`, so this crate
//! is not on crates.io yet.
//!
//! Every broadcast lives at a path. [`Node::publish`] puts a broadcast `name`
//! at `live/<this node's id>/<name>`, as the default path convention,
//! [`LivePaths`], places it. [`NodeConfig::with_paths`] sets another
//! convention, and [`Node::publish_at`] takes any path. Both return a
//! [`PublishBuilder`], whose [`Publication`] keeps the broadcast published
//! while it lives.
//!
//! A [`BroadcastTicket`] holds a publisher's endpoint id and the path of one
//! of its broadcasts, and [`Node::subscribe_ticket`] reads that broadcast.
//! Both nodes must use the same path convention, such as the default: the
//! reader's node lets the publisher send the broadcast in only at a path that
//! the reader's convention gives the publisher.
//!
//! The [`node`] crate docs explain the concepts behind these calls: links and
//! the route table, the grant of each session, the ownership rule that keeps
//! each peer to its own paths, path claims, audiences and peer groups. The
//! rooms crate builds multi-party rooms on peer groups, and iroh-live-relay is
//! the media relay that serves these broadcasts to iroh nodes and browsers.
#![cfg_attr(
    all(feature = "player", feature = "publisher"),
    doc = r#"
This publishes a test pattern and plays someone else's broadcast:

```no_run
use iroh::protocol::Router;
use iroh_live::{
    BroadcastTicket, EndpointConfig, Node, NodeConfig, Publication,
    media::{
        LocalBroadcast, PlayerConfig, SubscriptionExt, VideoEncoding, VideoRendition,
        VideoSource, video,
    },
};

# async fn run(ticket: BroadcastTicket) -> Result<(), Box<dyn std::error::Error>> {
let endpoint = EndpointConfig::from_env()?.bind().await?;
let node = Node::new(endpoint.clone(), NodeConfig::default());
// Accepts the peers that read the broadcast. Keep the router alive.
let router = node.mount(Router::builder(endpoint)).spawn();

// Publishes at live/<this node's id>/studio while `publication` lives.
let publication: Publication<LocalBroadcast> = node.publish("studio").build()?;
let broadcast = publication.broadcast();
let source = VideoSource::test_pattern(
    video::Size::new(1280, 720),
    video::FrameRate::new(30, 1).expect("a valid rate"),
)?;
broadcast.set_video(
    source,
    VideoEncoding::ladder([VideoRendition::p360(), VideoRendition::p720()]),
)?;
println!("share {}", publication.ticket());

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
//! [`calls::CallService`] places and answers one-to-one calls.
//!
//! The main types:
//!
//! - [`Node`]: the node, mounted on the application's router with
//!   [`Node::mount`].
//! - [`Publication`]: a published broadcast, from [`Node::publish`].
//! - [`LivePaths`]: the default `<root>/<peer>/<name>` path convention.
//! - [`BroadcastTicket`]: a publisher's endpoint id and the path of a broadcast.
//! - [`calls::CallService`]: one-to-one calls.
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
//! | [`calls::CallService::call`], [`calls::CallService::answer`] | yes | hangs up |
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
//! the node and its paths, [`EndpointError`] from [`EndpointConfig`],
//! `media::Error` from sources, publishing and playback, `rooms::Error` from
//! rooms, and [`calls::Error`] from calls. Each one converts into [`Error`], so
//! `?` works in a function that returns it.
//!
//! `crypto-aws-lc-rs`, `rcan`, `mdns`, `portmapper` and `openh264` are on by
//! default. `crypto-rind`, `crypto-ring` and `crypto-aws-lc-rs` pick the
//! rustls backend that iroh and moq share, see [`crypto_provider`]. With more
//! than one on, aws-lc-rs wins over ring and both over rind, so `crypto-ring`
//! and `crypto-rind` need default features off. With none on, the application
//! installs a provider itself, or binding an endpoint fails.
//!
//! `player` builds the receive side of `media`, `publisher` the send side,
//! and `media` both. Device features turn on their side: `capture`, `file`
//! and `rpicam` imply `publisher`, `playback`, `render` and `record` imply
//! `player`. `pipewire`, `pulseaudio`, the hardware codecs and `openh264`
//! apply to whichever side is on. `pipewire` with `publisher` also builds
//! device capture. `full` is the usual app set, and `rooms` re-exports
//! `iroh-live-rooms` and adds `RoomsNode`. Without a side the crate is the
//! node, paths, calls and endpoint setup.
//!
//! `mdns`, on by default, adds `Mdns` and finds peers on the local network
//! without internet access. `portmapper`, on by default, asks the local router
//! for port mappings over UPnP, PCP and NAT-PMP; without it, connections rely
//! on hole punching and iroh relays. `openh264`, on by default, builds the
//! OpenH264 software codec that H.264 falls back to where no hardware codec
//! opens; without it, a host without hardware H.264 can neither play nor
//! publish H.264.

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
        DEFAULT_LATENCY, Delay, IMMEDIATE_LATENCY, MediaKind, NetworkSample, PlaybackStats, Player,
        PlayerConfig, PlayerStatus, PlayoutTiming, RemoteBroadcast, RenditionMode, VideoBacklog,
        VideoPlaybackStats, video_rendition,
    };
    #[cfg(feature = "publisher")]
    pub use moq_ext_publisher::{
        AudioEncodeStats, AudioEncoding, AudioFrameTiming, AudioTimings, EncodeStats,
        LocalBroadcast, MediaSpec, PublishStats, PublishStatus, PublishTiming, RenditionState,
        Timings, VideoEncoding, VideoFrameTiming, VideoRendition, VideoTimings,
    };
    #[cfg(all(target_os = "linux", feature = "pipewire", feature = "publisher"))]
    pub use moq_ext_sources::PortalGrant;
    #[cfg(any(feature = "capture", all(feature = "pipewire", feature = "publisher")))]
    pub use moq_ext_sources::screen_source;
    pub use moq_ext_sources::{
        AudioFormat, CodecBackend, Error, SlotState, SourceClosed, UnknownCodecBackend,
        VideoFormat, VideoFrames,
    };
    #[cfg(feature = "file")]
    pub use moq_ext_sources::{AudioInfo, MediaFile, MediaInfo, VideoFileConfig, VideoInfo};
    #[cfg(feature = "publisher")]
    pub use moq_ext_sources::{
        AudioRing, AudioSource, BouncePattern, EncodedAudio, EncodedFrame, EncodedVideo, FileEnd,
        FrameSender, PushError, VideoSource, spec,
        spec::{AudioSourceSpec, OpenOpts, VideoSourceSpec},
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
#[cfg(feature = "mdns")]
pub use iroh_live_node::Mdns;
/// The moq-net this crate builds against.
pub use iroh_live_node::moq_net;
pub use iroh_live_node::{
    Audience, BroadcastTicket, Congestion, ConnectOpts, EndpointConfig, EndpointError, Grant,
    LinkKind, LivePaths, MediaRelayConfig, MediaRelayLink, MediaRelayMode, MediaRelayStatus,
    MinimalPreset, MoqPreset, NetworkPath, NetworkPathKind, NetworkSample, Node, NodeConfig,
    PathConvention, PathOwnership, PeerGroup, PeerGroupId, PeerGroupRoots, Publication,
    PublishBuilder, Reserved, ServingLink, Session, SubscribeBuilder, Subscription, Token,
    ValueError, ValueOpts, ValueReader, ValueWriter, Via, WeakPublication, crypto_provider,
    load_or_create_secret_key, policy,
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
/// [`PublishBuilder::build_value`] publishes a broadcast with one latest-value
/// track, and [`Subscription::value_track`] reads it with a [`ValueReader`]
/// that follows the subscription to a restarted publisher. In a room,
/// `room.publish(name)?.build_value(track)` publishes one to the members, and
/// `Room::member_values` reads it from each of them. A track next to media
/// goes through `LocalBroadcast::value_track`, and any other through
/// [`ValueWriter::new`] in the fill of [`PublishBuilder::build_with`]. This
/// publishes a latency in milliseconds and reads it back:
///
/// ```no_run
/// use iroh_live::Node;
///
/// # async fn run(node: Node, other: Node) -> Result<(), Box<dyn std::error::Error>> {
/// let publication = node.publish("control").build_value::<u64>("latency")?;
/// publication.broadcast().update(&150)?;
///
/// // On another node, which lets `node` publish into it.
/// let subscription = other.subscribe(publication.path()).await?;
/// let mut latency = subscription.value_track::<u64>("latency")?;
/// while let Some(newest) = latency.latest().await? {
///     println!("latency {} ms", newest.value);
/// }
/// # Ok(())
/// # }
/// ```
pub use moq_json as json;

pub use self::error::Error;
// A type that a top-level item's method takes or returns is top-level too,
// so a caller never has to guess which path holds it.
#[cfg(feature = "rooms")]
pub use self::rooms_node::RoomsNode;
