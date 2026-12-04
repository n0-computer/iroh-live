//! The task that runs a group with forwarding on: it publishes this node's
//! hint, reads the other members' hints, follows the paths under the root,
//! and holds the forwarder sessions the plan names.

// TODO(groups): metrics: `ingress_roles`, `forwarded_readers` and
// `hints_rejected{reason}`.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use iroh::EndpointId;
use moq_ext_access::PeerGroupId;
use moq_net::{Path, Prefix, Prefixes, Timestamp, announce, frame::Frame, track};
use n0_error::{Result, StdResultExt, anyerr};
use n0_future::task::AbortOnDropHandle;
use n0_watcher::{Watchable, Watcher};
use tokio::sync::mpsc;
use tracing::{Instrument, debug, debug_span, info, warn};

use super::{
    ForwardingPlan, HINT_SEGMENT,
    hint::{self, Hint, Hints},
    is_hint_path,
    plan::PlanInput,
    site::{self, SiteId},
};
use crate::{
    Audience, ConnectOptions, Error, Publication, Token,
    node::Shared,
    publish::{self, Publisher},
};

/// How often this node signs its hint anew.
///
/// Well inside [`hint::HINT_LIFETIME`], so a hint never expires while its
/// member lives.
const RENEW_INTERVAL: Duration = Duration::from_secs(30);

/// The name of the track a member's hint travels in.
///
/// Each group of the track holds one frame: the signed hint, as
/// [`Hint::sign`] encodes it.
const HINT_TRACK: &str = "hint";

/// How many hints may wait for the driver.
///
/// Absorbs a burst of members joining at once.
pub(super) const HINT_QUEUE: usize = 64;

/// How long a hint reader waits for the session to close after a failed read, to tell a refusal.
const REFUSAL_WAIT: Duration = Duration::from_millis(500);

/// The first and the longest pause before a hint reader tries a member again.
const RETRY: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(30));

/// How the peer group dials its members.
#[derive(Debug, Clone)]
struct Dial {
    /// The token presented on every dial, from [`PeerGroupOptions::token`](super::PeerGroupOptions::token).
    token: Option<Token>,
    /// Whether a member refused a dial already, so later refusals log quietly.
    refused: Arc<AtomicBool>,
}

impl Dial {
    /// Returns the options of a plain dial.
    fn options(&self) -> ConnectOptions {
        ConnectOptions {
            token: self.token.clone(),
            ..Default::default()
        }
    }

    /// Logs a failed dial of `member`: the first refusal at `warn`, the rest at `debug`.
    fn failed(&self, member: EndpointId, what: &str, err: &Error, pause: Duration) {
        if is_refusal(err) && !self.refused.swap(true, Ordering::Relaxed) {
            warn!(
                member = %member.fmt_short(),
                error = %err,
                has_token = self.token.is_some(),
                "a member refused the peer group's {what}, check the token the peer group presents",
            );
        } else {
            debug!(member = %member.fmt_short(), error = %err, ?pause, "cannot dial the {what}, retrying");
        }
    }
}

/// Reports whether `err` says that the peer refused the session.
///
/// A peer refuses before the handshake, or closes the session with
/// [`moq_net::Error::Unauthorized`] right after it.
fn is_refusal(err: &Error) -> bool {
    match err {
        Error::Refused { .. } => true,
        Error::SessionClosed { source, .. } => matches!(
            source,
            moq_net::Error::Unauthorized
                | moq_net::Error::Session(moq_net::SessionError::Unauthorized)
        ),
        _ => false,
    }
}

/// A group's forwarding, before it runs.
pub(super) struct Driver {
    pub(super) shared: Weak<Shared>,
    pub(super) id: PeerGroupId,
    pub(super) root: Path,
    /// The token presented on every dial.
    pub(super) token: Option<Token>,
    pub(super) members: Watchable<BTreeSet<EndpointId>>,
    pub(super) plan: Watchable<ForwardingPlan>,
    /// The channel that hint readers and [`PeerGroup::apply_hint`](super::PeerGroup::apply_hint) send on.
    pub(super) hints: (mpsc::Sender<HintEvent>, mpsc::Receiver<HintEvent>),
    /// Where this node's sealed hint goes when the application carries the hints.
    pub(super) app_hint: Option<Watchable<Bytes>>,
}

/// Where this node's hint goes.
#[expect(
    clippy::large_enum_variant,
    reason = "one per driver, so the size of the larger variant does not matter"
)]
enum HintOut {
    /// A track the other members read, one group per hint.
    Track {
        track: track::Producer,
        /// The publication of the track, unpublished when the driver drops it.
        _publication: Publication<track::Producer>,
    },
    /// The application, which sends it to the other members.
    App(Watchable<Bytes>),
}

/// What the driver knows while it runs.
struct Running {
    shared: Arc<Shared>,
    id: PeerGroupId,
    root: Path,
    own: EndpointId,
    dial: Dial,
    plan_out: Watchable<ForwardingPlan>,
    members: BTreeSet<EndpointId>,
    hints: Hints,
    site: Option<SiteId>,
    paths: BTreeSet<Path>,
    /// Reads each other member's hint, by member.
    readers: BTreeMap<EndpointId, AbortOnDropHandle<()>>,
    /// Holds a forwarder session with each member the plan names, by member.
    forwarders: BTreeMap<EndpointId, AbortOnDropHandle<()>>,
    /// The hint readers' channel to the driver.
    hint_tx: mpsc::Sender<HintEvent>,
    /// Where this node's hint goes.
    hint_out: HintOut,
    /// When this node's last hint was issued, in milliseconds since the Unix epoch.
    ///
    /// Each hint, and so each group of the hint track, is issued later than
    /// the one before.
    hint_ms: u64,
}

impl Driver {
    /// Runs the group's forwarding until the node shuts down or the group ends.
    pub(super) async fn run(self) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        let shutdown = shared.shutdown.clone();
        let mut members = self.members.watch();
        let mut public = site::watch_public_v4(&shared.endpoint);
        let mut paths = match cursor(&shared, &self.root) {
            Ok(paths) => paths,
            Err(err) => {
                warn!(error = %err, "cannot follow the peer group's paths, forwarding stays off");
                return;
            }
        };
        let (hint_tx, mut hint_rx) = self.hints;
        let hint_out = match self.app_hint {
            Some(local) => HintOut::App(local),
            None => match publish_hint(&shared, &self.root, &self.members) {
                Ok(publication) => HintOut::Track {
                    track: publication.broadcast().clone(),
                    _publication: publication,
                },
                Err(err) => {
                    warn!(error = %err, "cannot publish this node's hint, forwarding stays off");
                    return;
                }
            },
        };
        let own = shared.id;
        let mut running = Running {
            shared,
            id: self.id,
            root: self.root,
            own,
            dial: Dial {
                token: self.token,
                refused: Arc::default(),
            },
            plan_out: self.plan,
            members: BTreeSet::new(),
            hints: Hints::default(),
            site: None,
            paths: BTreeSet::new(),
            readers: BTreeMap::new(),
            forwarders: BTreeMap::new(),
            hint_tx,
            hint_out,
            hint_ms: 0,
        };
        info!("peer group forwarding started");
        running.set_site(public.get());
        running.set_members(members.get());
        let mut renew = tokio::time::interval(RENEW_INTERVAL);
        renew.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let expiry = running.next_expiry();
            tokio::select! {
                () = shutdown.cancelled() => break,
                updated = members.updated() => match updated {
                    Ok(updated) => running.set_members(updated),
                    Err(_) => break,
                },
                updated = public.updated() => match updated {
                    Ok(updated) => running.set_site(updated),
                    Err(_) => break,
                },
                Some(event) = hint_rx.recv() => match event {
                    HintEvent::Signed(member, signed) => running.received(member, &signed),
                    HintEvent::Ended(member) => running.ended(member),
                },
                event = paths.next() => match event {
                    Some(event) => running.path_event(event),
                    None => break,
                },
                _ = renew.tick() => running.sign_hint(),
                () = tokio::time::sleep(expiry) => running.expire(),
            }
        }
        info!("peer group forwarding stopped");
    }
}

impl Running {
    /// Applies a new public address of this node.
    fn set_site(&mut self, public: Option<Ipv4Addr>) {
        let site = public.map(|addr| SiteId::new(self.id, addr));
        if site == self.site {
            return;
        }
        info!(?site, has_public_v4 = public.is_some(), "site changed");
        self.site = site;
        self.sign_hint();
        self.replan();
    }

    /// Applies a new member list, and reads the hint track of every other member.
    ///
    /// No hint tracks are read while the application carries the hints.
    fn set_members(&mut self, members: BTreeSet<EndpointId>) {
        self.readers.retain(|member, _| members.contains(member));
        let reads_tracks = matches!(self.hint_out, HintOut::Track { .. });
        for member in &members {
            if !reads_tracks || *member == self.own || self.readers.contains_key(member) {
                continue;
            }
            let reader = read_hints(
                Arc::downgrade(&self.shared),
                self.dial.clone(),
                *member,
                hint_path(&self.root, member),
                self.hint_tx.clone(),
            )
            .instrument(debug_span!("hints", member = %member.fmt_short()));
            self.readers
                .insert(*member, AbortOnDropHandle::new(tokio::spawn(reader)));
        }
        debug!(members = members.len(), "member list changed");
        self.hints
            .retain(hint::now_ms(), |member| members.contains(member));
        self.members = members;
        self.replan();
    }

    /// Signs this node's hint anew, and writes it to the hint track or hands it to the application.
    // TODO(groups): the forwarder's `ingress` sample for hop-aware adaptation.
    fn sign_hint(&mut self) {
        let now = hint::now_ms().max(self.hint_ms + 1);
        self.hint_ms = now;
        let hint = Hint::new(self.id, self.site, now);
        let signed = hint.sign(self.shared.endpoint.secret_key());
        match &mut self.hint_out {
            HintOut::App(local) => {
                local.set(Bytes::from(hint::seal(&self.own, &signed))).ok();
            }
            HintOut::Track { track, .. } => {
                let Ok(at) = Timestamp::from_millis(now) else {
                    warn!(
                        now,
                        "the clock is out of range, not writing this node's hint"
                    );
                    return;
                };
                if let Err(err) = track.write_frame(Frame::new(at, signed)) {
                    warn!(error = %err, "failed to write this node's hint");
                }
            }
        }
    }

    /// Verifies a hint that a reader of `member` received, and keeps it.
    fn received(&mut self, member: EndpointId, signed: &[u8]) {
        if !self.members.contains(&member) {
            return;
        }
        match hint::verify(signed, self.id, &member, hint::now_ms()) {
            Ok(hint) => {
                if self.hints.offer(member, hint) {
                    debug!(member = %member.fmt_short(), "hint accepted");
                    self.replan();
                }
            }
            Err(reason) => {
                debug!(member = %member.fmt_short(), %reason, "hint rejected");
            }
        }
    }

    /// Applies a change of the paths under the root.
    fn path_event(&mut self, event: announce::Event) {
        let (path, present) = match event {
            announce::Event::Present(announce) => (announce.prefix, true),
            announce::Event::Absent(announce) => (announce.prefix, false),
            _ => return,
        };
        if is_hint_path(&self.root, &path) {
            return;
        }
        let changed = match present {
            true => self.paths.insert(path),
            false => self.paths.remove(&path),
        };
        if changed {
            self.replan();
        }
    }

    /// Drops `member`'s hint once its hint track ended.
    ///
    /// A member whose peer group ended would otherwise stay planned as an
    /// ingress until its hint expires.
    fn ended(&mut self, member: EndpointId) {
        if self.hints.remove(&member) {
            debug!(member = %member.fmt_short(), "the member's hint track ended, dropping its hint");
            self.replan();
        }
    }

    /// Drops the hints that expired.
    fn expire(&mut self) {
        let members = &self.members;
        if self
            .hints
            .retain(hint::now_ms(), |member| members.contains(member))
        {
            debug!("a member's hint expired");
            self.replan();
        }
    }

    /// Returns how long until the first kept hint expires.
    fn next_expiry(&self) -> Duration {
        match self.hints.next_expiry() {
            Some(expires) => Duration::from_millis(expires.saturating_sub(hint::now_ms())),
            None => RENEW_INTERVAL,
        }
    }

    /// Computes the plan, and hands it to the node's grants and the plan's watchers.
    fn replan(&mut self) {
        let input = PlanInput {
            own: self.own,
            site: self.site,
            members: &self.members,
            hints: &self.hints,
            paths: &self.paths,
        };
        let plan = input.plan();
        let forwarded: BTreeSet<EndpointId> = self
            .members
            .iter()
            .filter(|member| input.dials_forwarder(&plan, member))
            .copied()
            .collect();
        self.hold_forwarders(&forwarded);
        self.shared
            .state
            .lock()
            .expect("poisoned")
            .set_peer_group_view(
                self.id,
                self.hints.clone(),
                self.site,
                plan.ingress_paths.clone(),
            );
        if let Ok(previous) = self.plan_out.set(plan.clone()) {
            debug!(
                site = ?plan.site_members.iter().map(|id| id.fmt_short().to_string()).collect::<Vec<_>>(),
                ingress = ?plan.ingress_paths.iter().map(Path::as_str).collect::<Vec<_>>(),
                previous_ingress = previous.ingress_paths.len(),
                paths = self.paths.len(),
                hints = self.hints.signers().count(),
                "plan changed",
            );
        }
    }
}

impl Running {
    /// Holds a forwarder session with each of `members`, and stops redialing the others.
    // TODO(groups): close forwarder sessions with removed or same-site
    // members; today they only stop being redialed.
    fn hold_forwarders(&mut self, members: &BTreeSet<EndpointId>) {
        self.forwarders.retain(|member, _| members.contains(member));
        for member in members {
            if self.forwarders.contains_key(member) {
                continue;
            }
            debug!(member = %member.fmt_short(), "holding a forwarder session");
            let task = hold_forwarder(Arc::downgrade(&self.shared), self.dial.clone(), *member)
                .instrument(debug_span!("forwarder", member = %member.fmt_short()));
            self.forwarders
                .insert(*member, AbortOnDropHandle::new(tokio::spawn(task)));
        }
    }
}

/// Keeps a forwarder session with `member` open, dialing it again whenever it ends.
async fn hold_forwarder(shared: Weak<Shared>, dial: Dial, member: EndpointId) {
    let mut pause = RETRY.0;
    loop {
        let Some(connect) = shared
            .upgrade()
            .map(|shared| shared.connect_forwarder(member, dial.token.clone()))
        else {
            return;
        };
        match connect.await {
            Ok(session) => {
                let reason = session.closed().await;
                if is_refusal(&reason) {
                    dial.failed(member, "forwarder session", &reason, pause);
                } else {
                    pause = RETRY.0;
                    debug!(link = %session.inner.link, %reason, "forwarder session ended");
                }
            }
            Err(err) => dial.failed(member, "forwarder session", &err, pause),
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(RETRY.1);
    }
}

/// Returns the path of `member`'s hint broadcast in the group at `root`.
fn hint_path(root: &Path, member: &EndpointId) -> Path {
    root.join(&Path::new(&format!("{HINT_SEGMENT}/{member}")).expect("a valid path"))
        .expect("a hint path is two segments below a valid root")
}

/// Returns a listing of the paths under `root` in the node's route table.
///
/// On a forwarder session, which moq treats as a client on a local link, the
/// listing is also what makes the session ask its peer about the root.
fn cursor(shared: &Shared, root: &Path) -> Result<announce::Consumer> {
    let prefix: Prefix = root.as_str().parse().std_context("a root prefix")?;
    let scoped = shared
        .table
        .consume()
        .scope("", &Prefixes::from(prefix))
        .std_context("scoping the route table to the root")?;
    Ok(scoped.announced())
}

/// Publishes this node's hint track, for the members of the group at `root`.
///
/// A `Peers` audience never reaches a forwarder, so a hint never transits.
fn publish_hint(
    shared: &Arc<Shared>,
    root: &Path,
    members: &Watchable<BTreeSet<EndpointId>>,
) -> Result<Publication<track::Producer>> {
    let path = hint_path(root, &shared.id);
    let publication = publish::publish_owned(
        shared,
        path,
        Audience::Peers(members.clone()),
        Publisher::PeerGroup,
        |broadcast| {
            let info = track::Info::default().with_timescale(moq_net::Timescale::MILLI);
            broadcast
                .create_track(HINT_TRACK, info)
                .ok_or(moq_net::Error::Duplicate)
        },
    )?;
    Ok(publication)
}

/// Reads `member`'s hints on a plain session and hands them to the driver, retrying until aborted.
// TODO(groups): close the bootstrap plain session once both forwarder
// sessions exist and no `Peers` publication needs it.
async fn read_hints(
    shared: Weak<Shared>,
    dial: Dial,
    member: EndpointId,
    path: Path,
    hints: mpsc::Sender<HintEvent>,
) {
    let mut pause = RETRY.0;
    loop {
        match read_hints_once(&shared, &dial, member, &path, &hints).await {
            Ok(()) => pause = RETRY.0,
            Err(ReadError::Dial(err)) => dial.failed(member, "session for hints", &err, pause),
            Err(ReadError::Read(err)) => {
                debug!(error = %err, ?pause, "cannot read the member's hint, retrying");
            }
        }
        if hints.send(HintEvent::Ended(member)).await.is_err() || shared.strong_count() == 0 {
            return;
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(RETRY.1);
    }
}

/// Reads `member`'s hints until its hint track or its session ends.
async fn read_hints_once(
    shared: &Weak<Shared>,
    dial: &Dial,
    member: EndpointId,
    path: &Path,
    hints: &mpsc::Sender<HintEvent>,
) -> Result<(), ReadError> {
    let connect = {
        let shared = shared
            .upgrade()
            .ok_or_else(|| ReadError::Read(anyerr!("the node is gone")))?;
        shared.connect(member.into(), dial.options())
    };
    let session = connect.await.map_err(ReadError::Dial)?;
    let Err(err) = read_from(&session, member, path, hints).await else {
        return Ok(());
    };
    // A refusing peer closes the session, which ends the read. The close
    // may reach this task a moment after the read fails.
    match tokio::time::timeout(REFUSAL_WAIT, session.closed()).await {
        Ok(closed) if is_refusal(&closed) => Err(ReadError::Dial(closed)),
        _ => Err(ReadError::Read(err)),
    }
}

/// What a hint reader, or [`PeerGroup::apply_hint`](super::PeerGroup::apply_hint), tells the driver.
#[derive(Debug)]
pub(super) enum HintEvent {
    /// The member wrote a signed hint.
    Signed(EndpointId, Bytes),
    /// The member's hint track ended, with its peer group or its session.
    Ended(EndpointId),
}

/// Why reading a member's hints stopped.
enum ReadError {
    /// The session with the member could not be dialed.
    Dial(Error),
    /// The hint track could not be read.
    Read(n0_error::AnyError),
}

/// Reads `member`'s hints on `session` until its hint track or the session ends.
async fn read_from(
    session: &crate::Session,
    member: EndpointId,
    path: &Path,
    hints: &mpsc::Sender<HintEvent>,
) -> Result<()> {
    let subscription = session.subscribe(path.clone()).await?;
    let latest =
        track::Subscription::default().with_ranges([track::Range::from(track::Start::LATEST)]);
    let mut groups = subscription
        .broadcast()
        .track(HINT_TRACK)
        .std_context("opening the hint track")?
        .subscribe(latest)
        .await
        .std_context("subscribing to the hint track")?;
    debug!(link = %session.inner.link, "reading the member's hint");
    while let Some(mut group) = groups
        .recv_group()
        .await
        .std_context("reading the hint track")?
    {
        let Some(frame) = group
            .read_frame()
            .await
            .std_context("reading a hint group")?
        else {
            continue;
        };
        if hints
            .send(HintEvent::Signed(member, frame.payload))
            .await
            .is_err()
        {
            return Ok(());
        }
    }
    Ok(())
}
