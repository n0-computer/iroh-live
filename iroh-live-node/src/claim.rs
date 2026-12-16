//! Path claims, which let a peer publish the one path this node reads from it.
//!
//! Every admitted peer publishes at its own paths, so a read needs no claim,
//! except on a node in the media relay role, which turns own paths off. There
//! a read of a path its publisher owns claims that path for as long as it
//! reads.

use std::sync::{Arc, Weak};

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
        // A panic elsewhere may have poisoned the lock. Do not panic again.
        if let Ok(mut state) = shared.state.lock() {
            state.release_path(&self.peer, &self.path);
            debug!(peer = %self.peer.fmt_short(), path = %self.path, "read claim released");
        }
    }
}

impl Node {
    /// Lets `peer` publish at `path`, which it owns, for as long as the returned claim lives.
    ///
    /// Returns `None` where no claim is needed: on a node whose peers publish
    /// at their own paths, and for this node itself. The claim covers every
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
        let mut state = self.shared.state.lock().expect("poisoned");
        if peer == self.shared.id || state.publishes_own_paths() {
            return Ok(None);
        }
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
