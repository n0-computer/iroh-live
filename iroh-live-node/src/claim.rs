//! Path claims, which let a peer publish the one path this node reads from it.
//!
//! A peer announces into a node only what its grant allows. A read of a path
//! its publisher owns claims that path for the publisher for as long as it
//! reads, so two nodes read each other whatever their policies grant.

use std::sync::{Arc, PoisonError, Weak};

use iroh::EndpointId;
use moq_net::Path;
use n0_error::e;
use tracing::{debug, warn};

use crate::{Error, Node, node::Shared, state::ClaimRefused};

/// A claim that lets a peer publish one path into this node while the claim lives.
///
/// Dropping the last claim on a path narrows the peer's sessions again.
#[derive(derive_more::Debug)]
#[debug("PathClaim({}, {})", peer.fmt_short(), path)]
pub(crate) struct PathClaim {
    peer: EndpointId,
    path: Path,
    #[debug(skip)]
    shared: Weak<Shared>,
}

impl Drop for PathClaim {
    fn drop(&mut self) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        // A panic elsewhere may have poisoned the lock. Release the claim
        // anyway, without panicking again, or it would widen the peer's
        // sessions for the node's lifetime.
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.release_path(&self.peer, &self.path);
        debug!(peer = %self.peer.fmt_short(), path = %self.path, "read claim released");
    }
}

impl Node {
    /// Lets `peer` publish at `path`, which it owns, for as long as the returned claim lives.
    ///
    /// Returns `None` for this node itself, which needs no claim. The claim covers every
    /// path beneath `path` too, and widens every session with the peer,
    /// including sessions that start later.
    ///
    /// The caller checks with [`owns_path`](moq_ext_access::owns_path) that
    /// `peer` owns `path`.
    pub(crate) fn claim_path(
        &self,
        peer: EndpointId,
        path: &Path,
    ) -> Result<Option<PathClaim>, Error> {
        if self.shared.shutdown.is_cancelled() {
            return Err(e!(Error::ShutDown));
        }
        if peer == self.shared.id {
            return Ok(None);
        }
        let mut state = self.shared.state.lock().expect("poisoned");
        match state.claim_path(peer, path) {
            Ok(()) => {}
            Err(ClaimRefused::Closed) => return Err(e!(Error::ShutDown)),
            Err(ClaimRefused::TooMany) => {
                warn!(peer = %peer.fmt_short(), %path, "the peer holds too many claimed paths");
                let publish_prefixes = state
                    .newest_admitted_grant(&peer)
                    .map(|grant| state.clamp(&peer, grant).publish)
                    .unwrap_or_default();
                return Err(e!(Error::NotGranted {
                    path: path.clone(),
                    peer,
                    publish_prefixes
                }));
            }
        }
        debug!(peer = %peer.fmt_short(), %path, "read claim taken");
        Ok(Some(PathClaim {
            peer,
            path: path.clone(),
            shared: Arc::downgrade(&self.shared),
        }))
    }
}
