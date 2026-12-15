//! Ticket claims: widening a peer's grant to the one path a ticket names.

use std::sync::{Arc, Weak};

use iroh::EndpointId;
use moq_ext_access::may_claim;
use moq_net::Path;
use n0_error::e;
use tracing::debug;

use crate::{Error, Node, node::Shared, publish::check_path, state::ClaimRefused};

/// A claim on one path of one peer, held for as long as it widens the peer's grant.
///
/// Created by [`Node::claim_path`]. Dropping the last claim on a path narrows
/// the peer's sessions again. Not `Clone`: share it in an `Arc`.
#[derive(derive_more::Debug)]
#[debug("PathClaim({}, {})", peer.fmt_short(), path)]
pub struct PathClaim {
    peer: EndpointId,
    path: Path,
    /// `None` for a claim on the node's own paths, which widens nothing.
    #[debug(skip)]
    shared: Option<Weak<Shared>>,
}

impl PathClaim {
    /// Returns the peer the claim is for.
    #[must_use]
    pub fn peer(&self) -> EndpointId {
        self.peer
    }

    /// Returns the claimed path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PathClaim {
    fn drop(&mut self) {
        let Some(shared) = self.shared.as_ref().and_then(Weak::upgrade) else {
            return;
        };
        // A panic elsewhere may have poisoned the lock. Do not panic again.
        if let Ok(mut state) = shared.state.lock() {
            state.release_path(&self.peer, &self.path);
            debug!(peer = %self.peer.fmt_short(), path = %self.path, "ticket claim released");
        }
    }
}

impl Node {
    /// Widens what `peer` may publish on this node to `path`, for as long as the claim lives.
    ///
    /// moq grants are prefixes, so the claim covers every path beneath `path`
    /// too. This is how [`subscribe`](Self::subscribe) and
    /// [`subscribe_ticket`](Self::subscribe_ticket) read a path the node's
    /// grant would not let the peer publish. The claim is added on top of each session's
    /// grant, on every session with the peer, including ones that
    /// start later. Dropping the last claim on a path narrows the grant again,
    /// and moq then ends what local readers read at the path from the peer.
    ///
    /// A live session applies the wider grant a moment after this returns, so
    /// a read of the path that starts at once may still be refused.
    ///
    /// Which paths a peer may claim:
    ///
    /// - A path of this node's own id: the claim is a no-op.
    /// - A path the peer owns by the node's
    ///   [`paths`](crate::NodeConfig::paths), as
    ///   [`may_claim`](moq_ext_access::may_claim) checks. The claim is
    ///   recorded even while the peer's grant already lets it publish there,
    ///   so it keeps the path if a re-decide narrows the grant.
    /// - A path the peer does not own but may publish at after the ownership
    ///   clamp: the claim is a no-op.
    ///
    /// Nothing else is claimable: not a bare `live/<id>`, not a path outside
    /// the rule's domain, and not a member's path under a
    /// [`PeerGroupRoots`](crate::PeerGroupRoots) area.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NotOwner`] if the peer neither owns the path nor
    /// may publish there, [`Error::TooManyClaims`] if the peer already holds
    /// 64 claimed paths or 16 KiB of them, and [`Error::ShutDown`] once the
    /// node has shut down.
    pub fn claim_path(&self, peer: EndpointId, path: &Path) -> Result<PathClaim, Error> {
        if self.shared.shutdown.is_cancelled() {
            return Err(e!(Error::ShutDown));
        }
        check_path(path)?;
        // Only the grant the peer holds now counts here: the policy is
        // async, and a claim must not wait for it. A lapsed grant allows
        // nothing.
        let granted = || {
            let state = self.shared.state.lock().expect("poisoned");
            state
                .newest_admitted_grant(&peer)
                .map(|grant| state.clamp(&peer, grant))
                .is_some_and(|grant| grant.allows_publish(path.as_str()))
        };
        let unrecorded = || PathClaim {
            peer,
            path: path.clone(),
            shared: None,
        };
        if peer == self.shared.id {
            return Ok(unrecorded());
        }
        if !may_claim(&*self.shared.paths, &peer, path.as_str()) {
            // The grant alone allows the path, so there is nothing to keep.
            if granted() {
                return Ok(unrecorded());
            }
            return Err(e!(Error::NotOwner {
                path: path.clone(),
                peer
            }));
        }
        self.shared
            .state
            .lock()
            .expect("poisoned")
            .claim_path(peer, path)
            .map_err(|refused| match refused {
                ClaimRefused::Closed => e!(Error::ShutDown),
                ClaimRefused::TooMany => e!(Error::TooManyClaims { peer }),
            })?;
        debug!(peer = %peer.fmt_short(), %path, "ticket path claimed");
        Ok(PathClaim {
            peer,
            path: path.clone(),
            shared: Some(Arc::downgrade(&self.shared)),
        })
    }
}
