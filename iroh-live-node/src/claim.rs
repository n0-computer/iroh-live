//! Path claims, which let a peer publish the one path this node reads from it.

use std::sync::{Arc, Weak};

use iroh::EndpointId;
use moq_ext_access::may_claim;
use moq_net::Path;
use n0_error::e;
use tracing::debug;

use crate::{Error, Node, node::Shared, publish::check_path, state::ClaimRefused};

/// A claim that lets a peer publish one path into this node while the claim lives.
///
/// Created by [`Node::claim_path`], which [`Node::subscribe`] calls for a
/// path its publisher owns. Dropping the last claim on a path narrows the
/// peer's sessions again. Not `Clone`: share it in an `Arc`.
#[derive(derive_more::Debug)]
#[debug("PathClaim({}, {})", peer.fmt_short(), path)]
pub struct PathClaim {
    peer: EndpointId,
    path: Path,
    /// `None` for a claim that widens nothing, which has nothing to release.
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
    /// Lets `peer` publish at `path` on this node for as long as the returned claim lives.
    ///
    /// A peer may publish into this node only what its
    /// [`Grant`](crate::Grant) allows. To read a peer's path, this node needs
    /// the peer to announce it, so [`subscribe`](Self::subscribe) and
    /// [`subscribe_ticket`](Self::subscribe_ticket) claim the path for the
    /// publisher even where the policy grants it nothing. moq grants are path
    /// prefixes, so the claim covers every path beneath `path` too.
    ///
    /// The claim widens the grant of every session with the peer, including
    /// sessions that start later. A live session applies the wider grant a
    /// moment after this returns, so a read of the path that starts at once
    /// may still be refused. Dropping the last claim on a path narrows the
    /// grant again, and moq then ends what local readers read at the path
    /// from the peer.
    ///
    /// Which claims succeed:
    ///
    /// - A claim for this node itself is a no-op.
    /// - A claim on a path the peer owns under the node's
    ///   [`paths`](crate::NodeConfig::with_paths), such as `live/<peer>/cam`, as
    ///   [`may_claim`](moq_ext_access::may_claim) checks. The claim is
    ///   recorded even while the peer's grant already lets it publish there,
    ///   so the peer keeps the path if a new policy decision narrows the
    ///   grant.
    /// - A claim on a path the peer does not own, but may publish at within
    ///   the node's ownership rule, is a no-op.
    ///
    /// Nothing else can be claimed: not a bare `live/<id>`, not a path
    /// outside the convention's domain, and not a member's path under a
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
        // async, and a claim must not wait for it. A expired grant allows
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
