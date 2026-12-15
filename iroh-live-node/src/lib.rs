//! MoQ over iroh.
//!
//! A [`Node`] publishes broadcasts at paths and subscribes to paths. It
//! keeps one route table fed by every link it has: direct sessions with peers,
//! and media relays it is attached to. A path resolves to its cheapest route,
//! and moq moves a subscription to another route of the same instance when
//! that route dies.
//!
//! ```no_run
//! use iroh::EndpointId;
//! use iroh_live_node::{MoqPreset, Node, NodeConfig, Publication};
//!
//! # async fn run(peer: EndpointId) -> Result<(), Box<dyn std::error::Error>> {
//! let endpoint = iroh::Endpoint::bind(MoqPreset).await?;
//! let node = Node::new(endpoint, NodeConfig::default());
//!
//! // Publish a broadcast this process writes, created in the route table at
//! // live/<this node's id>/studio. It stays published while `publication` lives.
//! let publication: Publication = node.publish("studio").build()?;
//! let _track = publication
//!     .broadcast()
//!     .create_track("video", None)
//!     .ok_or("the track exists")?;
//!
//! // Resolve a peer's broadcast, dialing the peer the path names if no route
//! // exists yet.
//! let subscription = node.subscribe(node.path_for(peer, "camera")?).await?;
//! let remote = subscription.broadcast();
//! # drop(remote);
//! # Ok(())
//! # }
//! ```
//!
//! The main types:
//!
//! - [`Node`]: the node. Mount it on a [`Router`](iroh::protocol::Router) with
//!   [`Node::mount`].
//! - [`Publication`]: a published broadcast, from [`Node::publish`] and its
//!   [`PublishBuilder`], or from [`PeerGroup::publish`](peer_group::PeerGroup::publish)
//!   for a peer group's members. Its [`Audience`] says who sees it, and its
//!   last handle to drop unpublishes it.
//! - [`Subscription`]: a path resolved in the route table, from [`Node::subscribe`]
//!   and its [`SubscribeBuilder`]. Its [`Source`] says which routes may serve it.
//! - [`Session`]: a direct session with a peer. Its [`Grant`] says what the
//!   peer may subscribe to and publish.
//! - [`RelayLink`]: a media relay the node stays attached to.
//! - [`MoqPreset`]: iroh's N0 preset with BBR3, to bind the node's endpoint
//!   with. [`Congestion`] names the controllers to compare it against.
//!   [`EndpointConfig`] binds an endpoint with it, a secret key and, with
//!   the `mdns` feature, mDNS.
//! - [`crypto_provider`]: the rustls crypto provider iroh and moq share,
//!   picked by the `crypto-*` features. [`MinimalPreset`] sets only it.
//! - [`LivePaths`]: the `<root>/<peer>/<name>` [`PathConvention`], which a
//!   node uses unless [`NodeConfig::with_paths`] sets another.
//!   [`PeerGroupRoots`] is the ownership rule of an area of peer group
//!   roots, such as `rooms`, for a media relay that serves their members.
//!
//! Every link runs a connection monitor, and [`Subscription::serving_link`]
//! returns its latest [`NetworkSample`], with the rates bytes arrive and leave
//! at. [`Subscription::session`] returns the direct session that serves a
//! subscription now, and [`Session::sample`] the same reading for a session
//! the application holds. [`Session::moq`] gives the moq-net session itself,
//! with its raw statistics, and [`Session::connection`] the iroh connection,
//! with its paths.
//!
//! Every link serves only this node's own publications, never a route it
//! learned from another link. A peer sees the paths of the publications whose
//! audience includes it, within its [`Grant`]. The node re-authorizes every
//! session when a publication or an audience changes, so a peer taken out of
//! an audience loses the path at once, and what it read there ends with
//! [`moq_net::StreamError::Unauthorized`].
//!
//! A [`policy`] decides who may hold a session and with which grant, on accept
//! and on dial (see [`NodeConfig::policy`]). The node asks it again when a
//! grant expires, and on [`Node::reauthorize`].
//!
//! The node then clamps every session grant to its ownership rule. The rule
//! covers the node's [`paths`](NodeConfig::paths) and every
//! [`peer_group`]'s root. Inside them a peer publishes only at its own paths,
//! so it cannot stand in for another peer.
//! [`NodeConfig::with_publish_own_paths`] adds those own paths to what the
//! policy grants.
//!
//! [`Node::subscribe`] widens the publisher's grant to the path it reads
//! with a claim, [`Node::claim_path`], for as long as it lives. The peer
//! has to own the path, so a claim never overlaps another peer's paths.
//!
//! The grants also keep one publisher from taking over another's readers. moq
//! moves a reader between routes that claim the same instance. A peer or
//! media relay that announced another publisher's instance could thus take
//! over its readers. The table's contents prevent it:
//!
//! - A direct peer announces only paths its grant lets it publish.
//! - An instance is a random string that only reaches the links whose grant
//!   lets them see the publication.
//! - A media relay is trusted with the paths it forwards. Attach only media relays that
//!   keep each publisher to its own paths, as moq-relay's tokens do.
//!
//! A reader that trusts no media relay reads with [`Source::Direct`], which
//! takes the broadcast only over a session with the publisher.
//!
//! [`SubscribeBuilder::from`], and a ticket, name the peer whose sessions
//! answer the read. On an owned path the rule keeps other peers off it, so a
//! media relay this node trusts there may answer too. On a path no peer owns,
//! outside the rule, any granted peer may publish, so only the named peer's
//! own sessions answer, as with [`Source::Direct`]. A peer that forwards
//! broadcasts of others vouches for what it serves.
//!
//! Under a [`peer_group`]'s root every read goes over a session. That is the
//! member's own session, or that of a media relay
//! [trusted](RelayConfig::trusted_roots) under the root. A route another peer
//! or another media relay announced there never serves a read.
//!
//! The futures differ in what dropping them leaves behind:
//!
//! | Future | Cancellation safe | When dropped |
//! |---|---|---|
//! | [`Node::connect`], [`Node::connect_with`], awaiting a [`SubscribeBuilder`] | yes | a dial it started continues for other callers |
//! | [`policy::Queue::next`] | yes | loses nothing |
//! | [`RelayLink::detach`] | yes | the link's task finishes the close |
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
pub mod peer_group;
pub mod policy;
mod preset;
mod publish;
mod reauth;
mod relay;
mod route;
mod session;
mod state;
// Helpers for this workspace's tests, not part of the public API.
#[cfg(feature = "test-util")]
#[doc(hidden)]
pub mod test_util;
mod ticket;
mod value;

pub use moq_ext_access::{Direction, LinkKind, PathOwnership, Reserved};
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
    admission::{ConnectOptions, Grant, SessionRequest},
    claim::PathClaim,
    crypto::{MinimalPreset, crypto_provider},
    endpoint::{EndpointConfig, EndpointError, load_or_create_secret_key},
    error::Error,
    link::{LinkId, NetworkPath, NetworkPathKind, ServingLink},
    node::{DECIDE_TIMEOUT, Node, NodeConfig},
    paths::{LivePaths, PathConvention, PeerGroupRoots},
    preset::{Congestion, MoqPreset, UnknownCongestion},
    publish::{Audience, Publication, PublishBuilder, WeakPublication},
    relay::{Refusal, RelayConfig, RelayLink, RelayStatus},
    route::{Source, SubscribeBuilder, Subscription},
    session::Session,
    ticket::BroadcastTicket,
    value::ValueReader,
};
