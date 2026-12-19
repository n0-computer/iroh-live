//! Policies that decide who may hold a session with a node, and with which rights.
//!
//! The types are [`moq_ext_access::policy`]'s, with the peer fixed to an
//! iroh [`EndpointId`]. Set a node's policy with
//! [`NodeConfig::with_policy`](crate::NodeConfig::with_policy). The node asks
//! it when it accepts a session, after the peer's MoQ SETUP, and before it
//! dials a peer. It decides each session on its own.
//!
//! The node refuses a grant that publishes above a peer area, and cuts the
//! rest down to the peer's spots in its peer areas, as the [crate docs](crate)
//! explain. A member of a [peer group](crate::PeerGroup) may always publish
//! at its spot under the group's root, so reject the member's session to
//! keep it out.
//!
//! A subscription of this node widens a grant too: it lets the publisher
//! publish the path it reads, in the publisher's spot or outside every peer
//! area (see [`Node::subscribe`](crate::Node::subscribe)). Reject the session
//! to keep a peer from publishing even what this node reads.
//!
//! To decide in the application, as a person who answers a call does, use a
//! [`Queue`] and answer each [`Pending`] it yields. Raise
//! [`NodeConfig::with_decide_timeout`](crate::NodeConfig::with_decide_timeout) then,
//! since the node rejects a session whose decision takes longer.
//!
//! To admit the peers that present a token, wrap a [`TokenVerifier`] in a
//! [`Verify`]. The `jwt` feature adds `JwtVerifier` for moq-relay's JWTs,
//! and the default `rcan` feature adds `RcanVerifier` for key-bound
//! capability chains. A dial carries no token, so it gets the verifier's
//! fallback: with the default [`Closed`], every dial of the node fails with
//! [`Error::Rejected`](crate::Error::Rejected). Give a node that dials a
//! fallback, or check `request.direction()` in it.
//!
//! # Examples
//!
//! Admit only known peers, and let each publish under its own id:
//!
//! ```
//! use std::collections::BTreeSet;
//!
//! use iroh::EndpointId;
//! use iroh_live_node::{
//!     Grant, NodeConfig,
//!     moq_net::Prefix,
//!     policy::{self, PeerRequest, Rejection},
//! };
//!
//! let known: BTreeSet<EndpointId> = BTreeSet::new();
//! let config =
//!     NodeConfig::default().with_policy(policy::from_fn(move |request: &PeerRequest| {
//!         let peer = request.peer();
//!         if !known.contains(peer) {
//!             return Err(Rejection::new("unknown peer"));
//!         }
//!         let own: Prefix = format!("live/{peer}").parse().expect("a prefix");
//!         Ok(Grant::publish_under(own).into())
//!     }));
//! # drop(config);
//! ```

use iroh::EndpointId;
#[cfg(feature = "jwt")]
pub use moq_ext_access::policy::JwtVerifier;
#[cfg(feature = "rcan")]
pub use moq_ext_access::policy::{
    Chain, ChainError, MAX_LINK_BYTES, MAX_LINKS, MoqCapability, Purpose, RcanVerifier,
};
pub use moq_ext_access::policy::{
    Closed, Decision, DynPolicy, Event, Filter, FromFn, Open, Policy, Rejection, TokenVerifier,
    Verify, from_fn,
};

/// A peer's request for a session with this node, as a policy sees it.
pub type PeerRequest = moq_ext_access::policy::PeerRequest<EndpointId>;

/// A policy that hands each decision about a peer to the application.
pub type Queue = moq_ext_access::policy::Queue<EndpointId>;

/// A request about a peer, waiting in a [`Queue`] for the application's answer.
pub type Pending = moq_ext_access::policy::Pending<EndpointId>;
