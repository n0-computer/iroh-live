//! The crate's error type.

use std::sync::Arc;

use iroh::EndpointId;
use moq_net::Path;
use n0_error::{AnyError, stack_error};

/// An error from a [`Node`](crate::Node) or one of its handles.
///
/// moq-net's and the transport's errors stay typed, and the rest carry an
/// [`AnyError`]. The error is cheap to clone, so the callers waiting on one
/// dial each get the same failure.
#[stack_error(derive, add_meta)]
#[derive(Clone)]
#[non_exhaustive]
pub enum Error {
    /// The QUIC connection could not be set up.
    ///
    /// The peer could not be dialed, or it negotiated an ALPN this build does
    /// not speak.
    #[error("the transport failed")]
    Transport {
        #[error(source, std_err)]
        source: moq_transport_iroh::Error,
    },
    /// moq-net refused an operation.
    ///
    /// The MoQ handshake or the session failed, a path did not parse, or the
    /// route table refused to create or announce a broadcast.
    #[error("moq-net failed")]
    Moq {
        #[error(source, std_err)]
        source: moq_net::Error,
    },
    /// The body of a publication could not be built.
    ///
    /// The fill passed to
    /// [`PublishBuilder::build_with`](crate::PublishBuilder::build_with)
    /// failed, or the type [`build`](crate::PublishBuilder::build) builds.
    /// The broadcast was closed and never announced.
    #[error("failed to fill the broadcast")]
    Fill {
        #[error(source, std_err)]
        source: Arc<AnyError>,
    },
    /// The peer refused the session this node opened.
    #[error("the peer refused the session")]
    Refused {
        #[error(source, std_err)]
        source: moq_net::Error,
    },
    /// This node's policy rejected the peer.
    ///
    /// A dial fails with it before it reaches the peer.
    #[error("the policy rejected the session")]
    Rejected {
        #[error(source, std_err)]
        source: crate::policy::Rejection,
    },
    /// The session ended.
    #[error("the session closed")]
    SessionClosed {
        /// Is [`moq_net::Error::Cancel`] if either side closed it.
        #[error(source, std_err)]
        source: moq_net::Error,
    },
    /// A publication already exists at this path.
    #[error("a broadcast is already published at {path}")]
    Duplicate { path: Path },
    /// A broadcast name is empty or holds a `/`.
    ///
    /// [`Node::publish`](crate::Node::publish) takes one segment, which the
    /// node's convention places. Publish a path of several segments with
    /// [`Node::publish_at`](crate::Node::publish_at), or a convention of your
    /// own with [`PublishBuilder::paths`](crate::PublishBuilder::paths).
    #[error(
        "invalid broadcast name {name:?}: a name is one segment, not empty and without a `/`. \
         Use publish_at for a path, or .paths for another convention"
    )]
    InvalidName { name: String },
    /// The path cannot be published or subscribed.
    ///
    /// It is empty, holds a `*`, or has more segments than a path may have.
    #[error("invalid path {path:?}")]
    InvalidPath { path: String },
    /// The session's grant does not cover the path.
    ///
    /// For a subscribe, the peer may not publish the path. `publish_prefixes`
    /// are the prefixes the grant lets the peer publish.
    #[error(
        "the grant of {} does not let it publish {path}, it may publish [{}]",
        peer.fmt_short(),
        list_prefixes(publish_prefixes)
    )]
    NotGranted {
        path: Path,
        peer: EndpointId,
        publish_prefixes: moq_net::Prefixes,
    },
    /// The peer does not own the path, so it cannot be claimed for the peer.
    #[error("{} does not own {path}", peer.fmt_short())]
    NotOwner { path: Path, peer: EndpointId },
    /// The peer already holds as many claimed paths as the node allows.
    #[error("too many claimed paths for {}", peer.fmt_short())]
    TooManyClaims { peer: EndpointId },
    /// The path was not announced before its only link went away.
    #[error("{path} was not announced before the session ended")]
    NotAnnounced { path: Path },
    /// No link can serve the path.
    ///
    /// The reach asks for media relays and none is attached, or names this node as
    /// the publisher of a path it does not publish.
    #[error("no link can reach {path}")]
    NoRoute { path: Path },
    /// The path could not be resolved.
    ///
    /// The peer refused it, or it lies outside what this node may see.
    #[error("{path} could not be resolved")]
    Unresolved {
        path: Path,
        #[error(source, std_err)]
        source: moq_net::Error,
    },
    /// A media relay URL names no media relay this node can attach to.
    #[error("invalid relay URL {url}: {reason}")]
    InvalidRelayUrl {
        url: Box<url::Url>,
        reason: &'static str,
    },
    /// A relay link could not be set up.
    #[error("the relay link failed")]
    Relay {
        #[error(source, std_err)]
        source: Arc<AnyError>,
    },
    /// A string is not a [`Ticket`](crate::Ticket), or not of the kind asked for.
    #[error("invalid ticket: {reason}")]
    InvalidTicket { reason: &'static str },
    /// A ticket is of a kind or version this build does not know, from a newer iroh-live.
    #[error("this ticket needs a newer iroh-live (ticket kind {kind}), please upgrade")]
    NewerTicket { kind: u32 },
    /// A media relay that a ticket names refused the viewer.
    #[error("the media relay {} refused the viewer: {refusal}", relay.fmt_short())]
    RelayRefused {
        relay: EndpointId,
        refusal: crate::Refusal,
    },
    /// The media relay that a ticket names could not be reached.
    #[error("the media relay {} could not be reached", relay.fmt_short())]
    RelayUnreachable { relay: EndpointId },
    /// A dial to the peer with another token is in flight.
    ///
    /// A node keeps its sessions with one peer to one token, and the session
    /// of a newly accepted token replaces the others. Two dials with
    /// different tokens would race to replace each other, so the second
    /// waits for the first to finish.
    #[error("a dial to {} presents another token", peer.fmt_short())]
    TokenConflict { peer: EndpointId },
    /// A peer group exists at the root, with other options.
    ///
    /// [`Node::peer_group_at`](crate::Node::peer_group_at) returns it.
    #[error("a peer group exists at {root} with other options")]
    PeerGroupExists { root: Path },
    /// A peer group's root covers or lies under another peer group's root.
    #[error("the peer group root {root} overlaps the peer group root {other}")]
    PeerGroupOverlap { root: Path, other: Path },
    /// A publication's path and its peer group audience do not match.
    ///
    /// A path under a peer group's root, `root`, needs
    /// [`PeerGroup::audience`](crate::peer_group::PeerGroup::audience). A peer
    /// group audience needs a path under the root of its peer group, and
    /// `root` is `None` when the path lies under no peer group's root.
    #[error("the publication at {path} does not match its peer group audience")]
    NotPeerGroupAudience { path: Path, root: Option<Path> },
    /// A path that a convention of the node reserves.
    ///
    /// [`Node::peer_group`](crate::Node::peer_group) refuses the empty root,
    /// and a root that would overlap the node's own path convention, such
    /// as `live` or `live/<id>` under the default one. A publication under
    /// `<root>/.hint` of a peer group is refused, since the peer group's
    /// hints live there.
    #[error("the path '{path}' is reserved: {reason}")]
    ReservedPath { path: Path, reason: &'static str },
    /// A peer group hint that [`PeerGroup::apply_hint`](crate::peer_group::PeerGroup::apply_hint) refused.
    #[error("invalid peer group hint: {reason}")]
    InvalidHint {
        reason: crate::peer_group::HintError,
    },
    /// The node has shut down.
    #[error("the node has shut down")]
    ShutDown,
}

impl From<moq_transport_iroh::Error> for Error {
    fn from(source: moq_transport_iroh::Error) -> Self {
        n0_error::e!(Self::Transport { source })
    }
}

/// Converts a path that does not parse, so a [`PathConvention`](crate::PathConvention) can use `?`.
impl From<moq_net::path::Error> for Error {
    fn from(source: moq_net::path::Error) -> Self {
        n0_error::e!(Self::Moq {
            source: source.into()
        })
    }
}

/// How many prefixes [`Error::NotGranted`] lists.
const LISTED_PREFIXES: usize = 8;

/// Renders the first few of `prefixes` for an error message.
fn list_prefixes(prefixes: &moq_net::Prefixes) -> String {
    let mut text = prefixes
        .iter()
        .take(LISTED_PREFIXES)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if prefixes.len() > LISTED_PREFIXES {
        text.push_str(&format!(", and {} more", prefixes.len() - LISTED_PREFIXES));
    }
    text
}

impl Error {
    /// Returns the error for `peer` publishing `path` outside `grant`.
    pub(crate) fn not_granted(path: Path, peer: EndpointId, grant: &crate::Grant) -> Self {
        n0_error::e!(Self::NotGranted {
            path,
            peer,
            publish_prefixes: grant.publish.clone(),
        })
    }
}

/// Converts a caller's path, failing like moq-net's own entry points do.
pub(crate) fn to_path(
    path: impl TryInto<moq_net::Path, Error: Into<moq_net::Error>>,
) -> Result<moq_net::Path, Error> {
    path.try_into().map_err(|source| {
        n0_error::e!(Error::Moq {
            source: source.into()
        })
    })
}

#[cfg(test)]
mod tests {
    use moq_net::{Prefix, Prefixes};

    use super::*;

    #[test]
    fn not_granted_lists_at_most_eight_prefixes() {
        let prefixes: Prefixes = (0..12)
            .map(|n| format!("live/p{n}/cam").parse::<Prefix>().expect("prefix"))
            .collect();
        let listed = list_prefixes(&prefixes);
        assert_eq!(listed.matches("/cam").count(), 8, "{listed}");
        assert!(listed.ends_with("and 4 more"), "{listed}");
        assert_eq!(list_prefixes(&Prefixes::new()), "");
    }
}
