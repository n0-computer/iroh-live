//! The site forwarding driver of one peer group.
//!
//! It recomputes the plan and the rule's answers when an input changes, hands
//! the grants to the node's state, dials site members so the rule can
//! observe them, and serves the site the remote members it pulls.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError, Weak},
    time::Duration,
};

use iroh::{EndpointAddr, EndpointId, TransportAddr, endpoint::PathEventStream};
use moq_ext_access::PeerGroupId;
use moq_net::{
    Path,
    origin::{self, RouteEvent, RouteOptions},
};
use n0_future::{
    BufferedStreamExt, FuturesUnordered, MergeUnbounded, StreamExt, task::AbortOnDropHandle,
};
use n0_watcher::{Watchable, Watcher};
use tokio::{sync::Notify, time::Instant};
use tracing::{Instrument, debug, info, info_span, warn};

use super::{
    SiteView,
    hint::{Hint, HintError},
    plan::{PlanInput, pick},
    site::{LinkView, SiteContext, SiteRule},
};
use crate::{
    ConnectOpts, LinkId, Node, Session,
    node::{Shared, Tasks as NodeTasks},
    route::{self, Relays},
    state::SiteGrants,
};

/// What the driver of one peer group shares with the peer group's handles.
#[derive(derive_more::Debug)]
pub(crate) struct Site {
    pub(crate) rule: Arc<dyn SiteRule>,
    /// Whether this node may serve remote members' broadcasts to its site, as its hint says.
    willing: bool,
    /// Whether the members at other sites may read this node through their ingress, as its hint says.
    forwarded: bool,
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
    /// Returns the shared part of a driver with `rule`, whose hint says whether this node is `willing` to pull and may be `forwarded`.
    pub(crate) fn new(
        rule: Arc<dyn SiteRule>,
        willing: bool,
        forwarded: bool,
        root: &Path,
        addr: &EndpointAddr,
    ) -> Self {
        let own = Hint::next(
            rule.local_site(&SiteContext::new(root, addr)),
            willing,
            forwarded,
            None,
        );
        Self {
            rule,
            willing,
            forwarded,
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
    ///
    /// A hint this node cannot use, being of an unknown version, malformed or
    /// dated too far ahead, replaces the last one with a hint that names no
    /// site and keeps its sequence number. The member is then read directly
    /// rather than by a consent it may have taken back.
    pub(crate) fn apply_hint(&self, member: EndpointId, bytes: &[u8]) -> Result<(), HintError> {
        let mut inputs = self.inputs.lock().expect("poisoned");
        // Forgetting the sequence number is safe for rooms, since the gossip
        // map refuses signed values past their expiry.
        if bytes.is_empty() {
            if inputs.hints.remove(&member).is_some() {
                debug!(member = %member.fmt_short(), "hint dropped");
                drop(inputs);
                self.recheck();
            }
            return Ok(());
        }
        let hint = Hint::decode(bytes).and_then(|hint| match hint.is_ahead(HINT_CLOCK_SLACK) {
            true => Err(HintError::Ahead),
            false => Ok(hint),
        });
        let hint = match hint {
            Ok(hint) => hint,
            Err(err) => {
                if let Some(last) = inputs.hints.get_mut(&member) {
                    let blank = Hint {
                        site: None,
                        willing: false,
                        forwarded: false,
                        seq: last.seq,
                    };
                    if *last != blank {
                        debug!(member = %member.fmt_short(), error = %err, "unusable hint, reading the member directly");
                        *last = blank;
                        drop(inputs);
                        self.recheck();
                    }
                }
                return Err(err);
            }
        };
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

    /// Withdraws this node's offer to pull for its site and clears the view, once the driver has ended.
    fn stand_down(&self) {
        let mut inputs = self.inputs.lock().unwrap_or_else(PoisonError::into_inner);
        if inputs.own.willing {
            inputs.own = Hint::next(inputs.own.site, false, self.forwarded, Some(&inputs.own));
            self.local_hint.set(inputs.own.encode()).ok();
        }
        drop(inputs);
        self.view.set(SiteView::default()).ok();
    }
}

/// The least time between two recomputes, so flapping inputs move grants and reads at most this often.
const RECOMPUTE_PAUSE: Duration = Duration::from_secs(1);

/// How long the driver waits before it dials a member again, at first.
const DIAL_PAUSE: Duration = Duration::from_secs(5);

/// The longest pause between two dials of a member.
const MAX_DIAL_PAUSE: Duration = Duration::from_secs(60);

/// One task per member, for as long as the driver wants it.
type Tasks = BTreeMap<EndpointId, AbortOnDropHandle<()>>;

/// What one recompute found.
struct Recomputed {
    /// The path events of the connections whose paths the site rule read.
    watched: Vec<PathEventStream>,
    /// The members to hold a session with: admitted, pulled, and those to dial for the rule.
    sessions: BTreeSet<EndpointId>,
    /// The remote members this node pulls, while its site has members it admits.
    pulls: BTreeSet<EndpointId>,
    grants: SiteGrants,
}

/// Runs the driver of peer group `id` at `root` until the peer group or the node goes.
pub(crate) async fn run(
    site: Arc<Site>,
    id: PeerGroupId,
    root: Path,
    shared: Weak<Shared>,
    tasks: Weak<NodeTasks>,
) {
    let _withdraw = WithdrawGrants {
        shared: shared.clone(),
        site: site.clone(),
        id,
    };
    let Some((mut addr, mut sessions)) = shared
        .upgrade()
        .map(|shared| (shared.endpoint.watch_addr(), shared.sessions.watch()))
    else {
        return;
    };
    let (mut mirrors, mut dialers) = (Tasks::new(), Tasks::new());
    loop {
        let recomputed_at = Instant::now();
        let Some(node) = shared.upgrade() else {
            return;
        };
        let Some(recomputed) = recompute(&node, &site, id, &root, &addr.get()) else {
            return;
        };
        // Dropping a mirror does not end the reads it served, but the grants
        // below do, so both change in one step with no await in between.
        keep_tasks(&mut mirrors, &recomputed.pulls, |remote| {
            // A checked root and an endpoint id always form a path.
            let prefix = Path::new(&format!("{root}/{remote}")).expect("a path");
            info!(%prefix, "pulling a remote member for the site");
            let mirror = mirror(
                node.table.clone(),
                prefix,
                Node::weak(&node, &tasks),
                remote,
            );
            mirror.instrument(info_span!("ingress", remote = %remote.fmt_short()))
        });
        keep_tasks(&mut dialers, &recomputed.sessions, |member| {
            hold_session(shared.clone(), member).in_current_span()
        });
        node.state
            .lock()
            .expect("poisoned")
            .set_site_grants(id, Some(recomputed.grants));
        drop(node);
        let mut paths: MergeUnbounded<_> = recomputed.watched.into_iter().collect();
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

/// Withdraws the site grants of peer group `id` when its driver ends while the peer group lives.
///
/// Only the driver updates them, so without this a panic in the site rule
/// would leave its last grants in force for the peer group's lifetime. It
/// also takes back this node's offer to pull, so the site stops picking it.
struct WithdrawGrants {
    shared: Weak<Shared>,
    site: Arc<Site>,
    id: PeerGroupId,
}

impl Drop for WithdrawGrants {
    fn drop(&mut self) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        // A panic may have poisoned the lock. Withdraw the grants anyway.
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(granted) = state
            .peer_groups
            .get(&self.id)
            .map(|peer_group| peer_group.site.is_some())
        else {
            return;
        };
        if !state.closed {
            warn!(
                "the site forwarding driver ended while its peer group lives, withdrawing its grants"
            );
        }
        if granted {
            state.set_site_grants(self.id, None);
        }
        drop(state);
        self.site.stand_down();
    }
}

/// Keeps one task per member of `wanted` in `tasks`, spawning `task` for each new one and dropping the others.
fn keep_tasks<F>(
    tasks: &mut Tasks,
    wanted: &BTreeSet<EndpointId>,
    mut task: impl FnMut(EndpointId) -> F,
) where
    F: Future<Output = ()> + Send + 'static,
{
    tasks.retain(|member, _| wanted.contains(member));
    for member in wanted {
        tasks
            .entry(*member)
            .or_insert_with(|| AbortOnDropHandle::new(tokio::spawn(task(*member))));
    }
}

/// Holds a session with `member`: dials it, and again once the session closes.
///
/// The pause after a failed dial doubles up to [`MAX_DIAL_PAUSE`].
async fn hold_session(shared: Weak<Shared>, member: EndpointId) {
    let mut pause = DIAL_PAUSE;
    loop {
        let Some(node) = shared.upgrade() else {
            return;
        };
        let session = node.connect(member.into(), ConnectOpts::default()).await;
        drop(node);
        match session {
            Ok(session) => {
                pause = DIAL_PAUSE;
                session.closed().await;
            }
            Err(err) => {
                debug!(member = %member.fmt_short(), error = %err, "dialing a member failed");
                pause = (pause * 2).min(MAX_DIAL_PAUSE);
            }
        }
        tokio::time::sleep(pause).await;
    }
}

/// How often the ingress asks the links its mirrored paths came over whether they still serve them.
const MIRROR_RECHECK: Duration = Duration::from_secs(5);

/// How long the ingress waits for a link's track listing before it keeps the path as it is.
const PROBE_WAIT: Duration = Duration::from_secs(2);

/// The most paths of one remote member the ingress mirrors.
const MAX_MIRRORED: usize = 64;

/// How many of a remote member's paths the ingress asks about at once.
const PROBES_AT_ONCE: usize = 8;

/// Claims each path the remote member announces under `prefix`, for the links of the site.
///
/// A claim per path, not one at the prefix, since the most specific route
/// wins. The claim hides the member's own route, so every [`MIRROR_RECHECK`]
/// the mirror asks the route's link whether it still serves the path, and
/// withdraws the claims it refuses. A route that comes back announces the
/// same claim again, so the site's readers keep their reads.
async fn mirror(
    table: origin::Producer,
    prefix: Path,
    node: (Weak<Shared>, Weak<NodeTasks>),
    remote: EndpointId,
) {
    let mut routes = match route::routes_under(&table.consume(), &prefix) {
        Ok(routes) => routes,
        Err(err) => {
            warn!(%prefix, error = %err, "cannot follow a remote member's paths");
            return;
        }
    };
    let mut recheck = tokio::time::interval(MIRROR_RECHECK);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut mirror = Mirror::new(table, node.clone(), remote);
    // At most one round of probes at a time.
    let mut probes = FuturesUnordered::new();
    loop {
        tokio::select! {
            event = routes.next() => {
                let Some(event) = event else {
                    return;
                };
                let path = event.announce.prefix.clone();
                if path == prefix {
                    continue;
                }
                match carried(&node, remote, &event) {
                    Some(link) => mirror.carried(path, link),
                    None if route::live_route(&event).is_none() => mirror.ended(&path),
                    // This node's own claim, or a route the mirror leaves out.
                    None => {}
                }
            }
            _ = recheck.tick(), if probes.is_empty() && !mirror.paths.is_empty() => {
                probes.push(refused(node.clone(), mirror.announced()));
            }
            Some(refused) = probes.next() => {
                for path in refused {
                    mirror.withdraw(&path);
                }
            }
        }
    }
}

/// The claims of one remote member's paths that the ingress holds.
struct Mirror {
    table: origin::Producer,
    node: (Weak<Shared>, Weak<NodeTasks>),
    remote: EndpointId,
    paths: BTreeMap<Path, Mirrored>,
    /// The paths past [`MAX_MIRRORED`], with the link each came over, claimed once a slot frees.
    waiting: BTreeMap<Path, LinkId>,
}

/// One mirrored path.
struct Mirrored {
    /// Kept while withdrawn, so announcing it again keeps its identity.
    claim: origin::Claim,
    /// The link the remote member's route to the path came over.
    link: LinkId,
    _answers: AbortOnDropHandle<()>,
}

impl Mirror {
    fn new(
        table: origin::Producer,
        node: (Weak<Shared>, Weak<NodeTasks>),
        remote: EndpointId,
    ) -> Self {
        Self {
            table,
            node,
            remote,
            paths: BTreeMap::new(),
            waiting: BTreeMap::new(),
        }
    }

    /// Takes the remote member's route to `path` over `link`: claims the path, or announces its withdrawn claim again.
    fn carried(&mut self, path: Path, link: LinkId) {
        if let Some(mirrored) = self.paths.get_mut(&path) {
            mirrored.link = link;
            if !mirrored.claim.is_announced() {
                debug!(%path, "the remote member's route is back, announcing the path again");
                if let Err(err) = mirrored.claim.announce() {
                    warn!(%path, error = %err, "cannot announce a remote member's path again");
                }
            }
            return;
        }
        if self.paths.len() >= MAX_MIRRORED {
            if self.waiting.is_empty() {
                warn!(%path, max = MAX_MIRRORED, "a remote member announces too many paths, routing the rest for the site once others go");
            }
            self.waiting.insert(path, link);
            return;
        }
        let claim = match self.table.claim(path.clone(), RouteOptions::default()) {
            Ok(claim) => claim,
            Err(err) => {
                warn!(%path, error = %err, "cannot route a remote member's path for the site");
                return;
            }
        };
        debug!(%path, "routing a remote member's path for the site");
        let answers = answer_requests(claim.clone(), path.clone(), self.node.clone(), self.remote);
        let answers = AbortOnDropHandle::new(tokio::spawn(answers.in_current_span()));
        self.paths.insert(
            path,
            Mirrored {
                claim,
                link,
                _answers: answers,
            },
        );
    }

    /// Withdraws the claim of `path`, keeping it for when the route comes back.
    fn withdraw(&mut self, path: &Path) {
        if let Some(mirrored) = self.paths.get(path) {
            debug!(%path, "the link no longer serves the path, withdrawing it");
            mirrored.claim.withdraw();
        }
    }

    /// Forgets `path` once no route covers it, and claims a waiting path in its place.
    fn ended(&mut self, path: &Path) {
        self.waiting.remove(path);
        if self
            .paths
            .get(path)
            .is_some_and(|mirrored| !mirrored.claim.is_announced())
        {
            self.paths.remove(path);
            if let Some((path, link)) = self.waiting.pop_first() {
                self.carried(path, link);
            }
        }
    }

    /// Returns the announced paths and the links their routes came over.
    fn announced(&self) -> Vec<(Path, LinkId)> {
        self.paths
            .iter()
            .filter(|(_, mirrored)| mirrored.claim.is_announced())
            .map(|(path, mirrored)| (path.clone(), mirrored.link))
            .collect()
    }
}

/// Returns the link `event`'s route came over, if that is `remote`'s own session or a media relay this node trusts with the path.
fn carried(
    node: &(Weak<Shared>, Weak<NodeTasks>),
    remote: EndpointId,
    event: &RouteEvent,
) -> Option<LinkId> {
    let hop = route::live_route(event)?.route.peer_node()?;
    let shared = node.0.upgrade()?;
    let state = shared.state.lock().expect("poisoned");
    let link = state.link_with_hop(hop)?;
    let trusted = match state.links.get(&link)?.peer() {
        Some(peer) => *peer == remote,
        None => state.may_serve(link, &event.announce.prefix, Relays::Trusted),
    };
    trusted.then_some(link)
}

/// Returns the remote address of the path iroh sends to `peer` on now, and watches each open session's paths in `watched`.
///
/// Two peers that dial each other at once hold two sessions. iroh selects
/// one path per peer and marks it only on the connections that have that
/// path, and only the dialing side opens a path, so one of the two
/// connections may never show a selected path. Hence any open session
/// counts, the newest first.
///
/// iroh sends no path event when it clears a connection's selection because
/// the peer's selected path moved to another connection, such as one outside
/// the node's sessions, so the driver sees that move only at its next
/// recompute.
fn selected_path(
    sessions: &[Session],
    peer: EndpointId,
    watched: &mut Vec<PathEventStream>,
) -> Option<TransportAddr> {
    let mut selected = None;
    let open = sessions
        .iter()
        .rev()
        .filter(|session| session.peer() == peer && !session.is_closing());
    for session in open {
        let connection = session.connection();
        // Subscribed before the paths are read, so a switch in between
        // still wakes the driver.
        watched.push(connection.path_events());
        if selected.is_none() {
            let paths = connection.paths();
            selected = paths
                .iter()
                .find(|path| path.is_selected())
                .map(|path| path.remote_addr().clone());
        }
    }
    selected
}

/// Returns the paths of `paths` whose link refuses them now.
///
/// A link that is gone or silent for [`PROBE_WAIT`] refuses nothing.
async fn refused(node: (Weak<Shared>, Weak<NodeTasks>), paths: Vec<(Path, LinkId)>) -> Vec<Path> {
    let Some(shared) = node.0.upgrade() else {
        return Vec::new();
    };
    let sessions = shared.sessions.get();
    let probes: Vec<_> = {
        let state = shared.state.lock().expect("poisoned");
        paths
            .into_iter()
            .filter_map(|(path, link)| {
                let session = match sessions.iter().find(|session| session.inner.link == link) {
                    Some(session) => session.moq().clone(),
                    None => state
                        .relay_sessions_for(&path, Relays::Trusted)
                        .into_iter()
                        .find_map(|(id, session)| (id == link).then_some(session))?,
                };
                Some((path, session))
            })
            .collect()
    };
    drop(shared);
    n0_future::stream::iter(probes)
        .map(|(path, session)| async move {
            let mut tracks = session
                .consume_broadcast(path.clone())
                .ok()?
                .tracks()
                .ok()?;
            let listed = tokio::time::timeout(PROBE_WAIT, tracks.next()).await.ok()?;
            let refused = matches!(
                listed,
                Ok(None)
                    | Err(moq_net::Error::Stream(
                        moq_net::StreamError::NotFound | moq_net::StreamError::Unauthorized
                    ))
            );
            refused.then_some(path)
        })
        .buffered_unordered(PROBES_AT_ONCE)
        .filter_map(|refused| refused)
        .collect()
        .await
}

/// Answers each request for `path`, which `claim` holds, by reading it from its owner, `remote`.
///
/// Refuses a request for a path beneath `path`, which the claim covers too.
/// Each would take one of the node's read claims for `remote`, so a member
/// at the site could use them all up and block this node's reads of it.
async fn answer_requests(
    claim: origin::Claim,
    path: Path,
    node: (Weak<Shared>, Weak<NodeTasks>),
    remote: EndpointId,
) {
    let mut answers = FuturesUnordered::new();
    loop {
        tokio::select! {
            request = claim.requested() => match request {
                Some(request) if *request.path() != path => {
                    debug!(%path, requested = %request.path(), "refusing a request beneath a mirrored path");
                    request.reject(moq_net::StreamError::NotFound.into());
                }
                Some(request) => answers.push(answer(request, node.clone(), remote)),
                None => return,
            },
            Some(()) = answers.next() => {}
        }
    }
}

/// Answers `request` with `remote`'s broadcast, read as any read of it, or refuses it.
async fn answer(
    request: origin::Request,
    node: (Weak<Shared>, Weak<NodeTasks>),
    remote: EndpointId,
) {
    let path = request.path().clone();
    let Some(node) = Node::upgrade(&node) else {
        request.reject(moq_net::Error::Closed);
        return;
    };
    let owner = node.shared.state.lock().expect("poisoned").owner_of(&path);
    if owner != Some(remote) {
        debug!(%path, "refusing a request outside the remote member's paths");
        request.reject(moq_net::StreamError::NotFound.into());
        return;
    }
    let read = tokio::select! {
        read = node.subscribe(path.clone()) => read,
        () = request.unwanted() => {
            debug!(%path, "nobody waits for the read any more");
            return;
        }
    };
    match read {
        Ok(subscription) => {
            debug!(%path, link = ?subscription.serving_link().map(|serving| serving.id), "serving a remote member's broadcast to the site");
            request.serve(subscription.broadcast());
        }
        Err(err) => {
            debug!(%path, error = %err, "cannot read a remote member's broadcast for the site");
            request.reject(moq_net::StreamError::NotFound.into());
        }
    }
}

/// Recomputes the plan and the rule's answers, or returns `None` once the peer group is gone.
fn recompute(
    shared: &Shared,
    site: &Site,
    id: PeerGroupId,
    root: &Path,
    addr: &EndpointAddr,
) -> Option<Recomputed> {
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
            inputs.own = Hint::next(local_site, site.willing, site.forwarded, Some(&inputs.own));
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
        let selected = selected_path(&sessions, *member, &mut watched);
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
    // Only the willing admitted member ranked first dials a member that claims
    // the site but is not admitted yet, so the whole site does not dial it.
    let willing = |member: &EndpointId| hints.get(member).is_some_and(|hint| hint.willing);
    let dialers: Vec<EndpointId> = admitted
        .iter()
        .copied()
        .filter(willing)
        .chain(own.willing.then_some(shared.id))
        .collect();
    let dials: BTreeSet<EndpointId> = site_members
        .difference(&admitted)
        .filter(|member| pick(root, member, &dialers) == Some(shared.id))
        .copied()
        .collect();
    let pulls = match admitted.is_empty() {
        true => BTreeSet::new(),
        false => serves.clone(),
    };
    let view = SiteView {
        site: local_site,
        members: admitted.clone(),
        ingress_for: serves.clone(),
    };
    if site.view.get() != view {
        debug!(%root, ?view, "site view changed");
        site.view.set(view).ok();
    }
    Some(Recomputed {
        watched,
        sessions: &(&admitted | &pulls) | &dials,
        pulls,
        grants: SiteGrants {
            admitted,
            serves,
            through: ingress
                .into_iter()
                .filter(|(_, ingress)| *ingress != shared.id)
                .collect(),
        },
    })
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;

    /// Returns a mirror over a table of its own, which must outlive it.
    fn mirror() -> (Mirror, AbortOnDropHandle<()>) {
        let (table, driver) = route::spawn_table(origin::Config::default());
        let remote = SecretKey::generate().public();
        (
            Mirror::new(table, (Weak::new(), Weak::new()), remote),
            driver,
        )
    }

    fn path(name: &str) -> Path {
        Path::new(&format!("party/carol/{name}")).expect("a path")
    }

    /// A refused path is withdrawn, and the same claim comes back when its route does, so readers keep their reads.
    #[tokio::test]
    async fn a_withdrawn_path_comes_back_with_its_identity() {
        let (mut mirror, _driver) = mirror();
        let cam = path("cam");
        mirror.carried(cam.clone(), LinkId(1));
        let identity = mirror.paths[&cam].claim.identity();
        assert!(mirror.paths[&cam].claim.is_announced());

        mirror.withdraw(&cam);
        assert!(!mirror.paths[&cam].claim.is_announced());
        assert!(mirror.announced().is_empty(), "not probed while withdrawn");

        mirror.carried(cam.clone(), LinkId(2));
        let back = &mirror.paths[&cam];
        assert!(back.claim.is_announced());
        assert_eq!(back.claim.identity(), identity, "the same claim");
        assert_eq!(
            back.link,
            LinkId(2),
            "probed over the link the route came over"
        );
    }

    /// A withdrawn path whose route ended goes, and a path past the cap takes its slot.
    #[tokio::test]
    async fn paths_past_the_cap_wait_for_a_slot() {
        let (mut mirror, _driver) = mirror();
        for n in 0..=MAX_MIRRORED {
            mirror.carried(path(&n.to_string()), LinkId(1));
        }
        let last = path(&MAX_MIRRORED.to_string());
        assert_eq!(mirror.paths.len(), MAX_MIRRORED);
        assert!(mirror.waiting.contains_key(&last));

        let first = path("0");
        mirror.ended(&first);
        assert!(
            mirror.paths.contains_key(&first),
            "an announced claim hides the route, so its end is not the route's"
        );
        mirror.withdraw(&first);
        mirror.ended(&first);
        assert!(!mirror.paths.contains_key(&first));
        assert!(
            mirror.paths.contains_key(&last),
            "the waiting path is claimed"
        );
        assert!(mirror.waiting.is_empty());
    }
}
