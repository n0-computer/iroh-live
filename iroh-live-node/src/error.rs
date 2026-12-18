//! The crate's error type.

use std::sync::Arc;

use iroh::EndpointId;
use moq_net::{Path, Prefix};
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
    /// failed, or the type that [`build`](crate::PublishBuilder::build) makes
    /// could not be built from the broadcast. The broadcast was closed and
    /// never announced.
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
        /// Is [`moq_net::SessionError::Cancel`] if either side closed it.
        #[error(source, std_err)]
        source: moq_net::Error,
    },
    /// A publication already exists at this path.
    #[error("a broadcast is already published at {path}")]
    AlreadyPublished { path: Path },
    /// Two declarations of a [`PeerAreas`](crate::PeerAreas) overlap: `prefix` lies at, above or beneath `other`.
    #[error("the peer area declaration at {prefix} overlaps the declaration at {other}")]
    PeerAreaOverlap { prefix: Prefix, other: Prefix },
    /// A peer area declaration, or the home area, is not valid where it is used.
    #[error("invalid peer area {area}: {reason}")]
    InvalidPeerArea { area: String, reason: &'static str },
    /// A grant publishes above a peer area or a reserved prefix.
    ///
    /// A node and iroh-live-relay refuse such a grant, since a cut would
    /// also take the paths beside the area. `declaration`
    /// names the area or reserved prefix the grant lies above.
    #[error(
        "the grant publishes under {prefix:?}, above {declaration}: grant the area's prefix to \
         let each peer publish at its spot there, and name the paths beside it"
    )]
    GrantAbovePeerArea { prefix: Prefix, declaration: String },
    /// A media relay's trusted prefix lies above a declaration, or inside an ungrouped peer area or a reserved prefix.
    ///
    /// Returned by [`Node::attach_relay`](crate::Node::attach_relay).
    /// `declaration` names the area or reserved prefix.
    #[error(
        "a media relay cannot be trusted for {prefix:?} beside {declaration}: trust it for the \
         declaration's prefix, or a prefix beside it"
    )]
    InvalidTrustedPrefix { prefix: Prefix, declaration: String },
    /// A peer group's root is not a group's peer area.
    ///
    /// Returned by [`Node::peer_group`](crate::Node::peer_group) for a root
    /// that is not one segment beneath the prefix of a declaration per group,
    /// such as `rooms/abc` beneath `rooms/{group}/{peer}`.
    #[error(
        "{root} is no group's peer area; declare one, such as groups/{{group}}/{{peer}}, and use a root beneath it"
    )]
    NotAGroupPeerArea { root: Path },
    /// A broadcast name is empty or holds a `/`.
    ///
    /// Publish a path of several segments with
    /// [`Node::publish_at`](crate::Node::publish_at).
    #[error(
        "invalid broadcast name {name:?}: a name is one segment, not empty and without a `/`. \
         Use publish_at for a path"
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
    /// are the prefixes the grant lets the peer publish. A read also fails
    /// with it when the publisher already holds 64 claimed paths, or 16 KiB
    /// of them, at this node.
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
    /// The read names a publisher other than the path's owner.
    ///
    /// Returned when [`SubscribeBuilder::from`](crate::SubscribeBuilder::from),
    /// or a ticket, names another peer than the one whose spot holds the path
    /// in a peer area.
    #[error("{path} lies in the spot of {}, not {}", owner.fmt_short(), publisher.fmt_short())]
    PublisherMismatch {
        path: Path,
        owner: EndpointId,
        publisher: EndpointId,
    },
    /// The read asks to redial, but never dials.
    ///
    /// Returned for [`SubscribeBuilder::redial`](crate::SubscribeBuilder::redial)
    /// on a read with [`Via::Relays`](crate::Via::Relays), on a read without
    /// a publisher, on a read
    /// [`over`](crate::SubscribeBuilder::over) a session, and on a read of
    /// this node's own path.
    #[error("a read of {path} never dials, so it cannot redial")]
    CannotRedial { path: Path },
    /// The path was not announced before its only link went away.
    #[error("{path} was not announced before the session ended")]
    NotAnnounced { path: Path },
    /// No link may serve the path.
    ///
    /// The read's [`Via`](crate::Via) rules out every way to reach the
    /// path. For example, the read:
    ///
    /// - has no publisher to read from, such as
    ///   [`Via::Direct`](crate::Via::Direct) on a path in no spot, without a
    ///   publisher named, or any read of a path in a group's peer area that
    ///   lies in no spot.
    /// - reads from media relays only, and no media relay that may serve the
    ///   path is attached, such as one trusted for the path when the read
    ///   names its publisher.
    /// - names this node as the publisher of a path it does not publish.
    ///
    /// A read that waits also fails with it when a peer group's root comes to
    /// cover the path, or the root that covered it goes away. That changes
    /// which links the read may trust.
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
    /// A string is not a [`BroadcastTicket`](crate::BroadcastTicket).
    #[error("invalid broadcast ticket: {reason}")]
    InvalidTicket { reason: &'static str },
    /// A live peer group already holds the root.
    ///
    /// `other` is that peer group's root, the same as `root`.
    #[error("the peer group root {root} is held by a live peer group at {other}")]
    RootOverlap { root: Path, other: Prefix },
    /// A publication's path and its peer group audience do not match.
    ///
    /// A path under a peer group's root must have that peer group as its
    /// audience, [`PeerGroup::audience`](crate::PeerGroup::audience).
    /// A peer group audience needs a path under its peer group's root. `root`
    /// is the root that covers the path, or `None` when no peer group's root
    /// does.
    #[error("the publication at {path} does not match its peer group audience")]
    PeerGroupMismatch { path: Path, root: Option<Path> },
    /// The node has shut down.
    #[error("the node has shut down")]
    ShutDown,
}

impl From<moq_transport_iroh::Error> for Error {
    fn from(source: moq_transport_iroh::Error) -> Self {
        n0_error::e!(Self::Transport { source })
    }
}

/// Converts a path that does not parse, so code that builds a path can use `?`.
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
