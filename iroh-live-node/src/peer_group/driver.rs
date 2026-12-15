//! The site forwarding driver of one peer group.
//!
//! It recomputes the plan and the site rule's answers whenever an input
//! changes: this node's addresses, the members, their hints, the sessions
//! with them and the paths those sessions send on.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use iroh::{EndpointAddr, EndpointId, endpoint::PathEventStream};
use moq_ext_access::PeerGroupId;
use moq_net::Path;
use n0_future::{MergeUnbounded, StreamExt};
use n0_watcher::{Watchable, Watcher};
use tokio::{sync::Notify, time::Instant};
use tracing::{debug, info};

use super::{
    SiteView,
    hint::{Hint, HintError},
    plan::PlanInput,
    site::{LinkView, SiteContext, SiteRule},
};
use crate::{Session, node::Shared};

/// What the driver of one peer group shares with the peer group's handles.
#[derive(derive_more::Debug)]
pub(crate) struct Site {
    pub(crate) rule: Arc<dyn SiteRule>,
    /// Whether this node may serve remote members' broadcasts to its site, as its hint says.
    willing: bool,
    #[debug(skip)]
    inputs: Mutex<Inputs>,
    /// Wakes the driver to recompute.
    #[debug(skip)]
    kick: Notify,
    /// This node's hint, encoded.
    #[debug(skip)]
    pub(crate) local_hint: Watchable<Vec<u8>>,
    #[debug(skip)]
    pub(crate) view: Watchable<SiteView>,
}

/// The hints the plan reads.
#[derive(Debug)]
struct Inputs {
    own: Hint,
    hints: BTreeMap<EndpointId, Hint>,
}

/// How far ahead of this node's clock a member's hint may be dated.
const HINT_CLOCK_SLACK: Duration = Duration::from_secs(5 * 60);

impl Site {
    /// Returns the shared part of a driver with `rule`, whose hint says whether this node is `willing` to pull for its site.
    pub(crate) fn new(
        rule: Arc<dyn SiteRule>,
        willing: bool,
        root: &Path,
        addr: &EndpointAddr,
    ) -> Self {
        let own = Hint::next(
            rule.local_site(&SiteContext::new(root, addr)),
            willing,
            None,
        );
        Self {
            rule,
            willing,
            local_hint: Watchable::new(own.encode()),
            inputs: Mutex::new(Inputs {
                own,
                hints: BTreeMap::new(),
            }),
            kick: Notify::new(),
            view: Watchable::default(),
        }
    }

    /// Takes `member`'s hint if it is newer than the last one, or drops the member's hint for an empty one.
    pub(crate) fn apply_hint(&self, member: EndpointId, bytes: &[u8]) -> Result<(), HintError> {
        let mut inputs = self.inputs.lock().expect("poisoned");
        // Dropping the hint forgets its sequence number, which is safe for
        // rooms: the gossip map refuses signed values past its expiry
        // horizon, so an expired hint cannot come back.
        if bytes.is_empty() {
            if inputs.hints.remove(&member).is_some() {
                debug!(member = %member.fmt_short(), "hint dropped");
                drop(inputs);
                self.recheck();
            }
            return Ok(());
        }
        let hint = Hint::decode(bytes)?;
        if hint.is_ahead(HINT_CLOCK_SLACK) {
            return Err(HintError::Ahead);
        }
        if let Some(last) = inputs.hints.get(&member)
            && last.seq >= hint.seq
        {
            return match last.seq == hint.seq && *last == hint {
                // The same hint again, as gossip repeats it.
                true => Ok(()),
                false => Err(HintError::Stale),
            };
        }
        debug!(member = %member.fmt_short(), ?hint, "hint applied");
        inputs.hints.insert(member, hint);
        drop(inputs);
        self.recheck();
        Ok(())
    }

    /// Asks the driver to recompute.
    pub(crate) fn recheck(&self) {
        self.kick.notify_one();
    }
}

/// The least time between two recomputes.
///
/// Inputs that flap, such as a member's hint, then move the grants and the
/// reads over the site's ingress at most this often.
const RECOMPUTE_PAUSE: Duration = Duration::from_secs(1);

/// Runs the driver of peer group `id` at `root` until the peer group or the node goes.
pub(crate) async fn run(site: Arc<Site>, id: PeerGroupId, root: Path, shared: Weak<Shared>) {
    let Some((mut addr, mut sessions)) = shared
        .upgrade()
        .map(|shared| (shared.endpoint.watch_addr(), shared.sessions.watch()))
    else {
        return;
    };
    loop {
        let recomputed_at = Instant::now();
        let Some(node) = shared.upgrade() else {
            return;
        };
        let Some(watched) = recompute(&node, &site, id, &root, &addr.get()) else {
            return;
        };
        drop(node);
        let mut paths: MergeUnbounded<_> = watched.into_iter().collect();
        let path_changed = async {
            if paths.next().await.is_none() {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            () = site.kick.notified() => {}
            () = path_changed => debug!(%root, "a site member's path changed"),
            updated = addr.updated() => if updated.is_err() {
                return;
            },
            updated = sessions.updated() => if updated.is_err() {
                return;
            },
        }
        tokio::time::sleep_until(recomputed_at + RECOMPUTE_PAUSE).await;
    }
}

/// Returns the open session with `peer`, the newest if there are several.
fn open_session(sessions: &[Session], peer: EndpointId) -> Option<&Session> {
    sessions
        .iter()
        .rfind(|session| session.peer() == peer && !session.is_closing())
}

/// Recomputes the plan and the rule's answers, and returns the path events of the connections they read, or `None` once the peer group is gone.
fn recompute(
    shared: &Shared,
    site: &Site,
    id: PeerGroupId,
    root: &Path,
    addr: &EndpointAddr,
) -> Option<Vec<PathEventStream>> {
    let members = shared
        .state
        .lock()
        .expect("poisoned")
        .peer_groups
        .get(&id)
        .map(|peer_group| peer_group.members.clone())?;
    let ctx = SiteContext::new(root, addr);
    let local_site = site.rule.local_site(&ctx);
    // Copied out, so the rule runs without the lock.
    let (own, hints) = {
        let mut inputs = site.inputs.lock().expect("poisoned");
        inputs.hints.retain(|member, _| members.contains(member));
        if inputs.own.site != local_site {
            info!(%root, site = ?local_site, "this node's site changed");
            inputs.own = Hint::next(local_site, site.willing, Some(&inputs.own));
            site.local_hint.set(inputs.own.encode()).ok();
        }
        (inputs.own, inputs.hints.clone())
    };
    let input = PlanInput {
        root,
        own: shared.id,
        own_hint: &own,
        members: &members,
        hints: &hints,
    };
    let site_members = input.site_members();
    let sessions = shared.sessions.get();
    let mut watched = Vec::new();
    let mut admitted = BTreeSet::new();
    for member in &site_members {
        let selected = open_session(&sessions, *member).and_then(|session| {
            let connection = session.connection();
            // Subscribed before the paths are read, so a switch in between
            // still wakes the driver.
            watched.push(connection.path_events());
            let paths = connection.paths();
            let selected = paths.iter().find(|path| path.is_selected());
            selected.map(|path| path.remote_addr().clone())
        });
        if site
            .rule
            .shares_site(*member, &LinkView::new(selected.as_ref()), &ctx)
        {
            admitted.insert(*member);
        }
    }
    let ingress = input.plan(&admitted);
    let serves: BTreeSet<EndpointId> = ingress
        .iter()
        .filter(|(_, ingress)| **ingress == shared.id)
        .map(|(remote, _)| *remote)
        .collect();
    let view = SiteView {
        site: local_site,
        members: admitted,
        ingress_for: serves,
    };
    if site.view.get() != view {
        debug!(%root, ?view, "site view changed");
        site.view.set(view).ok();
    }
    Some(watched)
}
