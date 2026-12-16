//! Media over QUIC publish and subscribe between iroh endpoints, directly or through media relays.
//!
//! [Media over QUIC](https://moq.dev/) (MoQ) moves *broadcasts*: named
//! bundles of tracks, such as a camera's video and audio. Each broadcast lives
//! at a *path*, such as `live/<endpoint id>/camera`. A [`Node`] runs MoQ on an
//! iroh [`Endpoint`](iroh::Endpoint). It publishes the broadcasts this process
//! writes, and subscribes to the broadcasts that other nodes publish. Nothing
//! here knows about media: a broadcast holds whatever tracks you write.
//!
//! This example publishes a broadcast, and reads a broadcast of a peer:
//!
//! ```no_run
//! use iroh::{EndpointId, protocol::Router};
//! use iroh_live_node::{MoqPreset, Node, NodeConfig, Publication};
//!
//! # async fn run(peer: EndpointId) -> Result<(), Box<dyn std::error::Error>> {
//! let endpoint = iroh::Endpoint::bind(MoqPreset).await?;
//! let node = Node::new(endpoint.clone(), NodeConfig::default());
//! // Without a router, the node cannot accept sessions from peers.
//! let _router = node.mount(Router::builder(endpoint)).spawn();
//!
//! // Publishes at live/<this node's id>/studio while `publication` lives.
//! let publication: Publication = node.publish("studio").build()?;
//! let _track = publication
//!     .broadcast()
//!     .create_track("video", None)
//!     .ok_or("the track exists")?;
//!
//! // Reads live/<peer>/camera, and dials the peer if no route to it exists yet.
//! let subscription = node.subscribe(node.path_for(peer, "camera")?).await?;
//! let remote = subscription.broadcast();
//! # drop(remote);
//! # Ok(())
//! # }
//! ```
//!
//! A node reaches other nodes over *links*. A link is a direct [`Session`]
//! with a peer, or a [`MediaRelayLink`] to a *media relay*: a server that fans
//! broadcasts out to many readers. A media relay is not one of iroh's relays,
//! which only help two endpoints connect. [`Node::connect`] dials a session,
//! and the node accepts sessions once [mounted](Node::mount) on a router.
//! [`Node::attach_relay`] attaches the node to a media relay.
//!
//! Each link announces the paths it can serve into the node's *route table*.
//! [`Node::subscribe`] looks a path up there and reads from the cheapest
//! route, and dials the publisher first if no route exists yet. When that
//! route fails, moq moves the subscription to another route of the same
//! broadcast, such as from a session to a media relay. A node serves its
//! links only its own publications. It never passes a broadcast that it reads
//! from one link on to another link.
//!
//! The main types:
//!
//! - [`Node`]: the node. Mount it on a [`Router`](iroh::protocol::Router) with
//!   [`Node::mount`].
//! - [`Publication`]: a broadcast this node publishes, from [`Node::publish`]
//!   and its [`PublishBuilder`]. It stays published until its last handle
//!   drops. Its [`Audience`] says which peers see it.
//! - [`Subscription`]: a broadcast this node reads, from [`Node::subscribe`]
//!   and its [`SubscribeBuilder`]. Its [`Via`] says which carriers may bring
//!   it.
//! - [`Session`]: a direct session with a peer. Its [`Grant`] says what the
//!   peer may read from this node and publish into it.
//! - [`MediaRelayLink`]: a media relay the node stays attached to.
//! - [`PeerGroup`]: a member list under a path root,
//!   such as the participants of a call.
//! - [`MoqPreset`]: iroh's N0 preset with BBR3 congestion control, to bind the
//!   node's endpoint with. [`Congestion`] names other controllers to compare
//!   it with. [`EndpointConfig`] binds an endpoint with the preset, a secret
//!   key and, with the `mdns` feature, mDNS.
//! - [`crypto_provider`]: the rustls crypto provider that iroh and moq share,
//!   which the `crypto-*` features select. [`MinimalPreset`] sets only it.
//!
//! A path usually names its owner. [`Node::publish`]`("camera")` publishes at
//! `live/<this node's id>/camera`, and [`Node::path_for`] returns the same
//! path for another peer. This *path convention*, [`LivePaths`] unless
//! [`NodeConfig::with_paths`] sets another, is also the node's *ownership
//! rule*, a [`PathOwnership`]: a peer owns `live/<its id>` and every path
//! beneath it, its *own paths*. Inside
//! `live/`, a peer may publish only at the paths it owns, so no peer can
//! publish a broadcast in the name of another. [`Node::publish_at`] publishes
//! at a path outside the convention, such as `studio/main`, which no peer
//! owns. [`Reserved`] keeps every peer out of an area, and [`PeerGroupRoots`]
//! is the rule a media relay applies to an area of [peer group](PeerGroup)
//! roots, such as `rooms`.
//!
//! Each session has a [`Grant`]: the path prefixes the peer may read from
//! this node, and the prefixes it may publish into this node. In MoQ a peer
//! offers its broadcasts by publishing them on the session, so a node that
//! reads a peer's broadcast must let that peer publish it. The node's
//! [`policy`] decides the grant when a session opens, in either direction,
//! and again when the grant expires and on [`Node::reauthorize`]. Without a
//! policy, every peer may read anything and publish nothing. The node then
//! cuts what the grant lets a peer publish down to the ownership rule: inside
//! `live/`, only the peer's own paths remain.
//! [`NodeConfig::with_publish_own_paths`] adds each peer's own paths to its
//! grant.
//!
//! Reading a peer's path lets the peer publish it. Unless it reads from media
//! relays only, a subscription to `live/<bob>/camera` takes a [`PathClaim`]
//! for Bob on that path, which adds the path to Bob's grant for as long as
//! the subscription lives. So the read works with the default policy too. A
//! peer can claim only paths it owns, so a claim never lets one peer stand in
//! for another. [`Node::claim_path`] takes a claim directly.
//!
//! The [`Audience`] of a publication says who sees it: every peer whose grant
//! lets it read the path ([`Audience::Granted`], the default), a set of
//! peers, or the members of a [peer group](PeerGroup). The node authorizes every
//! session again when a publication, an audience or a grant changes. A peer
//! taken out of an audience loses the path at once, and its reads there end
//! with [`moq_net::StreamError::Unauthorized`].
//!
//! A route is only as trustworthy as the link it came from. Each new
//! broadcast gets a random *instance* id. moq treats routes with the same
//! instance as the same broadcast, and moves a reader between them. A link
//! that announced the path and instance of another publisher could thus take
//! over that publisher's readers. The node prevents this as follows:
//!
//! - A direct peer announces only the paths that its grant lets it publish.
//! - An instance id reaches only the links that may see the publication.
//! - A media relay is trusted with every path it forwards. Attach only media
//!   relays that keep each publisher to its own paths, as `iroh-live-relay`
//!   and the tokens of moq-relay do.
//!
//! A reader that trusts no media relay subscribes with [`Via::Direct`],
//! which reads only over a session with the publisher.
//!
//! [`SubscribeBuilder::from`] and a [`BroadcastTicket`] name the publisher
//! of a read. On a path the publisher owns, the ownership rule keeps other
//! peers off the path, so a media relay this node trusts may serve the read
//! too. On a path that no peer owns, any peer with a grant may publish, so
//! only the sessions of the named publisher serve the read, as with
//! [`Via::Direct`]. A publisher that serves the broadcast of another peer
//! vouches for it.
//!
//! Under the root of a [peer group](PeerGroup), a read never takes a route that
//! another peer or an untrusted media relay announced. It reads over the
//! session of the member that owns the path, or of a media relay
//! [trusted](MediaRelayConfig::trusted_roots) under the root.
//!
//! Every link runs a connection monitor. [`Subscription::serving_link`]
//! returns the link that serves a subscription, with its latest
//! [`NetworkSample`] of round trip, loss and rates. [`Subscription::session`]
//! returns the direct session that serves a subscription now, and
//! [`Session::sample`] reads the monitor of a session. [`Session::moq`]
//! returns the moq-net session with its raw statistics, and
//! [`Session::connection`] the iroh connection with its paths.
//!
//! The futures differ in what dropping them leaves behind:
//!
//! | Future | Cancellation safe | When dropped |
//! |---|---|---|
//! | [`Node::connect`], [`Node::connect_with_opts`], awaiting a [`SubscribeBuilder`] | yes | a dial it started continues for other callers |
//! | [`policy::Queue::next`] | yes | loses nothing |
//! | [`MediaRelayLink::detach`] | yes | the link's task finishes the close |
//! | [`Publication::withdrawn`], [`Subscription::closed`], [`Session::closed`] | yes | loses nothing |
//! | [`ValueReader::latest`], [`ValueReader::next`] | yes | loses nothing |
//! | [`Node::closed`] | yes | loses nothing |
//! | `next()` on [`Node::accepted`] | yes | loses nothing |
//! | [`Node::shutdown`] | no | call it again to finish |

#![forbid(unsafe_code)]

mod actor;
mod admission;
mod claim;
mod crypto;
mod endpoint;
mod error;
mod handshake;
mod link;
mod node;
mod paths;
mod peer_group;
pub mod policy;
mod preset;
mod publish;
mod reauth;
mod relay;
mod route;
mod session;
mod state;
#[cfg(feature = "test-util")]
pub mod test_util;
mod ticket;
mod value;

pub use moq_ext_access::{Direction, LinkKind, PathOwnership, PeerGroupId, Reserved};
pub use moq_ext_adaptive::NetworkSample;
pub use moq_ext_json::{ValueError, ValueOpts, ValueWriter};
/// Typed JSON tracks, as [`PublishBuilder::build_value`] and [`Subscription::value_track`] use them.
pub use moq_json as json;
/// The moq-net this crate builds against.
pub use moq_net;
/// A token to present to a peer or a media relay: a JWT or an rcan chain.
pub use moq_net::auth::Token;
use moq_transport_iroh as transport;
pub use moq_transport_iroh::{ALPN, HANDSHAKE_TIMEOUT};

#[cfg(feature = "mdns")]
pub use self::endpoint::Mdns;
pub use self::{
    admission::{ConnectOpts, Grant, SessionRequest},
    claim::PathClaim,
    crypto::{MinimalPreset, crypto_provider},
    endpoint::{EndpointConfig, EndpointError, load_or_create_secret_key},
    error::Error,
    link::{LinkId, NetworkPath, NetworkPathKind, ServingLink},
    node::{DECIDE_TIMEOUT, Node, NodeConfig},
    paths::{LivePaths, PathConvention, PeerGroupRoots},
    peer_group::PeerGroup,
    preset::{Congestion, MoqPreset, UnknownCongestion},
    publish::{Audience, Publication, PublishBuilder, WeakPublication},
    relay::{MediaRelayConfig, MediaRelayLink, MediaRelayMode, MediaRelayStatus, Refusal},
    route::{SubscribeBuilder, Subscription, Via},
    session::Session,
    ticket::BroadcastTicket,
    value::ValueReader,
};
