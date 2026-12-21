//! The actor behind a room: it announces this member and follows the others.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use iroh::EndpointId;
use iroh_live_node::{PeerGroup, Session};
use iroh_smol_kv::{Filter, SignedValue, Subscribe, SubscribeItem, SubscribeMode, WriteScope};
use n0_future::{StreamExt, task::AbortOnDropHandle};
use n0_watcher::{Watchable, Watcher};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tracing::{Instrument, debug, info, trace, warn};

use crate::room::{Inner, MemberConnection, RoomMember, RoomState};

/// The key a member's announcement is stored under in the room's gossip map.
pub(crate) const ANNOUNCEMENT_KEY: &[u8] = b"s";

/// The key a member's site forwarding hint is stored under in the room's gossip map.
pub(crate) const HINT_KEY: &[u8] = b"site/1";

/// How long a member's announcement lives in the gossip map without renewal.
///
/// iroh-smol-kv 0.5 sweeps every 30 seconds, so a vanished member drops off two
/// to two and a half minutes after its last renewal. The age is measured by the
/// member's own clock: a member whose clock runs more than this far behind is
/// never seen.
pub(crate) const STATE_HORIZON: Duration = Duration::from_secs(2 * 60);

/// How often a member rewrites its announcement to renew its lease.
pub(crate) const STATE_REFRESH: Duration = Duration::from_secs(30);

/// How often the gossip map should look for announcements past the horizon.
///
/// iroh-smol-kv 0.5 ignores it and sweeps every 30 seconds.
pub(crate) const EXPIRY_CHECK_INTERVAL: Duration = Duration::from_secs(10);

/// How long leaving waits for each step that needs the network.
///
/// Telling the others and stopping the gossip map wait on peers, who may be
/// gone.
pub(crate) const LEAVE_STEP_TIMEOUT: Duration = Duration::from_secs(5);

/// How many times in a row the room resubscribes to its gossip map.
///
/// smol-kv ends a subscription that falls behind, and a fresh one replays the
/// map. One that keeps ending means the map is gone.
pub(crate) const MAP_RESUBSCRIBES: u32 = 3;

/// A member's announcement in the room's gossip map.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Announcement {
    /// The member's name and broadcasts.
    member: AnnouncedMember,
    /// Whether the member left, so the others drop it before its lease runs out.
    left: bool,
}

/// What a member says about itself, the wire half of a [`RoomMember`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct AnnouncedMember {
    /// The name the member announced, if any.
    display_name: Option<String>,
    /// The broadcasts the member publishes into the room, by name.
    broadcasts: BTreeSet<String>,
}

impl Announcement {
    /// Returns the announcement as the gossip map stores it.
    fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("an announcement serializes")
    }
}

/// How a room's actor stops.
enum Exit {
    /// Stops without telling the others, as when the rooms shut down.
    Stop,
    /// Tells the others this member left, then answers a waiting [`Room::leave`](crate::Room::leave).
    Leave(Option<oneshot::Sender<()>>),
}

/// The task behind a room: it announces this member and follows the others.
pub(crate) struct Actor {
    pub(crate) inner: Arc<Inner>,
    pub(crate) kv: iroh_smol_kv::Client,
    /// Writes this member's announcement into the gossip map.
    pub(crate) writer: WriteScope,
    /// The other members, as their announcements last said.
    pub(crate) members: BTreeMap<EndpointId, RoomMember>,
    /// The peers the node has a direct session with.
    pub(crate) sessions: BTreeSet<EndpointId>,
    /// The latest site forwarding hint of each writer in the gossip map.
    ///
    /// Kept for writers that are not members yet, until the map expires them
    /// or they leave.
    pub(crate) hints: BTreeMap<EndpointId, Bytes>,
    /// The members the replay after a resubscription has shown so far.
    pub(crate) resync: Option<BTreeSet<EndpointId>>,
    /// Set once the [`RoomService`](crate::RoomService) this room belongs to shut down.
    pub(crate) rooms_closing: Arc<AtomicBool>,
}

impl Drop for Actor {
    /// Empties the peer group's member list, then lets [`Room::leave`](crate::Room::leave) return.
    ///
    /// Runs however the actor stops, including a panic or an abort. The
    /// room's publications stay published while their handles live, but
    /// reach nobody. A new join of the same room waits for this, so this
    /// never empties the member list of the room joined next.
    fn drop(&mut self) {
        self.inner.peer_group.set_members([]);
        self.inner.done.set(true).ok();
    }
}

impl Actor {
    /// Runs until the room is left, the rooms shut down, or the gossip map ends.
    ///
    /// `dropped` resolves once the room's last handle drops, which leaves the
    /// room as a request in `inbox` does. `restarts` asks the actor to
    /// resubscribe to the gossip map, for tests.
    pub(crate) async fn run(
        mut self,
        mut inbox: mpsc::Receiver<oneshot::Sender<()>>,
        mut dropped: oneshot::Receiver<()>,
        mut restarts: mpsc::Receiver<oneshot::Sender<()>>,
    ) {
        let mut updates = Self::subscribe_map(self.kv.clone());

        // One writer, so announcements go out in the order they were decided.
        let desired = Watchable::new(self.announcement(false).encode());
        let announcer = AbortOnDropHandle::new(tokio::spawn(
            announce(
                self.writer.clone(),
                ANNOUNCEMENT_KEY,
                desired.watch(),
                self.rooms_closing.clone(),
            )
            .in_current_span(),
        ));
        // Empty while site forwarding is off, which replaces a hint from an
        // earlier join of this room.
        let hint_announcer = AbortOnDropHandle::new(tokio::spawn(
            announce(
                self.writer.clone(),
                HINT_KEY,
                self.inner.peer_group.local_hint(),
                self.rooms_closing.clone(),
            )
            .in_current_span(),
        ));
        // This member's room broadcasts are the node's publications under its
        // own room paths, so a change there changes the announcement. Yields
        // the current set first.
        let mut publications = self.inner.node.published_paths().stream();
        // Yields the current list first.
        let mut sessions = self.inner.node.sessions().stream();
        let mut display_name = self.inner.display_name.watch();
        let mut resubscribes = 0;

        let exit = loop {
            let mut ended = false;
            let mut restarted = None;
            tokio::select! {
                update = updates.next() => match update {
                    None => ended = true,
                    Some(Err(err)) if self.closing() => {
                        debug!(error = %err, "gossip map update failed while the rooms shut down");
                    }
                    Some(Err(err)) => warn!(error = %err, "gossip map update failed"),
                    Some(Ok(item)) => {
                        resubscribes = 0;
                        self.apply_item(item);
                    }
                },
                Some(_) = publications.next() => {
                    desired.set(self.announcement(false).encode()).ok();
                }
                changed = display_name.updated() => {
                    if changed.is_err() {
                        break Exit::Stop;
                    }
                    desired.set(self.announcement(false).encode()).ok();
                }
                Some(list) = sessions.next() => self.apply_sessions(&list),
                reply = inbox.recv() => break reply.map_or(Exit::Stop, |reply| Exit::Leave(Some(reply))),
                // The sender never sends: this resolves once it drops.
                _ = &mut dropped => {
                    debug!("the last room handle dropped, leaving");
                    break Exit::Leave(None);
                }
                Some(reply) = restarts.recv() => {
                    ended = true;
                    restarted = Some(reply);
                }
            }
            if ended {
                // The gossip stopped under the map, which is how the rooms
                // shut down a room nobody left.
                if self.closing() {
                    debug!("the rooms shut down, stopping the room");
                    break Exit::Stop;
                }
                if resubscribes == MAP_RESUBSCRIBES {
                    warn!("the room's gossip map ended");
                    break Exit::Stop;
                }
                resubscribes += 1;
                warn!(
                    attempt = resubscribes,
                    "gossip map subscription ended, resubscribing"
                );
                updates = Self::subscribe_map(self.kv.clone());
                self.resync = Some(BTreeSet::new());
                if let Some(reply) = restarted {
                    reply.send(()).ok();
                }
            }
        };
        // Closing the inbox marks the room as leaving. `RoomService::join` then joins
        // anew and does not return this room, and later leave requests wait
        // on `done`.
        drop(inbox);
        // Stopped first, so a refresh cannot write over the announcement that
        // says this member left.
        drop(announcer);
        drop(hint_announcer);
        match exit {
            Exit::Stop => self.shut_down(false).await,
            Exit::Leave(reply) => {
                self.shut_down(true).await;
                if let Some(reply) = reply {
                    reply.send(()).ok();
                }
            }
        }
    }

    /// Returns whether the [`RoomService`](crate::RoomService) this room belongs to is shutting down.
    fn closing(&self) -> bool {
        self.rooms_closing.load(Ordering::Relaxed)
    }

    /// Subscribes to the gossip map: every entry there is now, then changes.
    fn subscribe_map(
        kv: iroh_smol_kv::Client,
    ) -> std::pin::Pin<
        Box<impl n0_future::Stream<Item = Result<SubscribeItem, impl std::fmt::Display>> + Send>,
    > {
        // The raw stream rather than `stream()`, which drops the expiry items
        // membership is read out of.
        Box::pin(
            kv.subscribe_with_opts(Subscribe {
                mode: SubscribeMode::Both,
                filter: Filter::ALL,
            })
            .stream_raw(),
        )
    }

    /// Tells the other members if `leaving`, and clears the member list.
    async fn shut_down(&mut self, leaving: bool) {
        if leaving {
            info!("leaving the room");
            let told = tokio::time::timeout(
                LEAVE_STEP_TIMEOUT,
                put(
                    &self.writer,
                    ANNOUNCEMENT_KEY,
                    &self.announcement(true).encode(),
                    &self.rooms_closing,
                ),
            )
            .await;
            if told.is_err() {
                warn!(
                    "could not tell the others in time. They drop this member when its lease ends"
                );
            }
        }
        self.members.clear();
        self.publish_members();
        match tokio::time::timeout(LEAVE_STEP_TIMEOUT, self.kv.shutdown()).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => debug!(error = %err, "gossip map already stopped"),
            Err(_) => warn!("the gossip map did not stop in time"),
        }
    }

    /// Returns this member's announcement as it stands.
    fn announcement(&self, left: bool) -> Announcement {
        let broadcasts = if left {
            BTreeSet::new()
        } else {
            self.inner.local_names()
        };
        Announcement {
            member: AnnouncedMember {
                display_name: self.inner.display_name.get(),
                broadcasts,
            },
            left,
        }
    }

    /// Applies one change of the gossip map to the membership.
    fn apply_item(&mut self, item: SubscribeItem) {
        match item {
            SubscribeItem::Entry(entry) => self.apply_entry(entry),
            SubscribeItem::Expired((peer, key, _timestamp)) => {
                if key == HINT_KEY {
                    // An empty hint drops the member's hint from the plan.
                    if self.hints.remove(&peer).is_some() && self.members.contains_key(&peer) {
                        hand_hint(&self.inner.peer_group, peer, &[]);
                    }
                } else if peer != self.inner.me
                    && key == ANNOUNCEMENT_KEY
                    && self.members.remove(&peer).is_some()
                {
                    info!(
                        peer = %peer.fmt_short(),
                        horizon = ?STATE_HORIZON,
                        "member stopped announcing, treating it as gone",
                    );
                    self.publish_members();
                }
            }
            // The replay is complete. After a resubscription, a member it did
            // not show expired in the meantime.
            SubscribeItem::CurrentDone => {
                if let Some(seen) = self.resync.take() {
                    let before = self.members.len();
                    self.members.retain(|peer, _| seen.contains(peer));
                    if self.members.len() != before {
                        info!(
                            gone = before - self.members.len(),
                            "members expired while resubscribing"
                        );
                        self.publish_members();
                    }
                }
            }
        }
    }

    /// Applies a member's announcement to the membership.
    fn apply_entry(&mut self, (peer, key, value): (EndpointId, Bytes, SignedValue)) {
        if peer == self.inner.me {
            return;
        }
        if key == HINT_KEY {
            self.apply_hint(peer, value.value);
            return;
        }
        if key != ANNOUNCEMENT_KEY {
            return;
        }
        let Ok(announcement) = postcard::from_bytes::<Announcement>(&value.value) else {
            warn!(
                peer = %peer.fmt_short(),
                len = value.value.len(),
                "member announcement does not decode",
            );
            return;
        };
        if announcement.left {
            // A hint from before the leave says nothing about the member's
            // next join, which may take back its consent to be forwarded.
            self.hints.remove(&peer);
            if self.members.remove(&peer).is_some() {
                info!(peer = %peer.fmt_short(), "member left the room");
                self.publish_members();
            }
            return;
        }
        if let Some(seen) = self.resync.as_mut() {
            seen.insert(peer);
        }
        // Every member rewrites its announcement to renew its lease, so most of
        // these say nothing new.
        let AnnouncedMember {
            display_name,
            broadcasts,
        } = announcement.member;
        match self.members.get_mut(&peer) {
            Some(known) if known.display_name == display_name && known.broadcasts == broadcasts => {
                trace!(peer = %peer.fmt_short(), "announcement renewed");
            }
            Some(known) => {
                debug!(
                    peer = %peer.fmt_short(),
                    ?broadcasts,
                    "member announcement changed",
                );
                known.display_name = display_name;
                known.broadcasts = broadcasts;
                self.publish_state();
            }
            None => {
                let connection = if self.sessions.contains(&peer) {
                    MemberConnection::Connected
                } else {
                    MemberConnection::Unknown
                };
                info!(
                    peer = %peer.fmt_short(),
                    ?display_name,
                    ?connection,
                    "member joined the room",
                );
                self.members.insert(
                    peer,
                    RoomMember {
                        display_name,
                        broadcasts,
                        connection,
                    },
                );
                self.publish_members();
            }
        }
    }

    /// Keeps `peer`'s site forwarding hint, and hands it to the peer group once `peer` is a member.
    fn apply_hint(&mut self, peer: EndpointId, hint: Bytes) {
        if self.members.contains_key(&peer) {
            hand_hint(&self.inner.peer_group, peer, &hint);
        }
        if hint.is_empty() {
            self.hints.remove(&peer);
        } else {
            self.hints.insert(peer, hint);
        }
    }

    /// Updates each member's connection from the node's open sessions.
    ///
    /// A member with a session open is connected. One whose last session
    /// closed is disconnected from now on, and one that never had a session
    /// stays unknown.
    fn apply_sessions(&mut self, sessions: &[Session]) {
        self.sessions = sessions.iter().map(Session::peer).collect();
        let now = Instant::now();
        let mut changed = false;
        for (peer, member) in &mut self.members {
            let connection = match (self.sessions.contains(peer), member.connection) {
                (true, _) => MemberConnection::Connected,
                (false, MemberConnection::Connected) => {
                    MemberConnection::Disconnected { since: now }
                }
                (false, other) => other,
            };
            if connection != member.connection {
                info!(peer = %peer.fmt_short(), ?connection, "member connection changed");
                member.connection = connection;
                changed = true;
            }
        }
        if changed {
            self.publish_state();
        }
    }

    /// Sets the peer group's member list, then publishes the state.
    ///
    /// The peer group comes first, so a [`Room::subscribe`](crate::Room::subscribe)
    /// that sees a member in the state finds the member already allowed to
    /// publish into this node.
    fn publish_members(&mut self) {
        self.inner
            .peer_group
            .set_members(self.members.keys().copied());
        // The peer group takes the same hint again without complaint.
        for (peer, hint) in &self.hints {
            if self.members.contains_key(peer) {
                hand_hint(&self.inner.peer_group, *peer, hint);
            }
        }
        self.publish_state();
    }

    /// Publishes the members, their broadcasts and their connections as the room state.
    fn publish_state(&self) {
        self.inner
            .state
            .set(RoomState {
                members: self.members.clone(),
            })
            .ok();
    }
}

/// Hands `peer`'s site forwarding hint to the room's peer group.
fn hand_hint(peer_group: &PeerGroup, peer: EndpointId, hint: &[u8]) {
    if let Err(err) = peer_group.apply_hint(peer, hint) {
        debug!(peer = %peer.fmt_short(), error = %err, "site forwarding hint refused");
    }
}

/// Writes `desired` under `key` whenever it changes, and every [`STATE_REFRESH`].
///
/// Writes an empty `desired` only for the first [`STATE_HORIZON`]. That
/// replaces a value this member wrote on an earlier join everywhere, even
/// where the gossip drops a write, and the map expires such a value by then.
async fn announce(
    writer: WriteScope,
    key: &'static [u8],
    mut desired: n0_watcher::Direct<Vec<u8>>,
    rooms_closing: Arc<AtomicBool>,
) {
    let mut refresh = tokio::time::interval(STATE_REFRESH);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let replaces_old = tokio::time::Instant::now() + STATE_HORIZON;
    loop {
        let bytes = desired.get();
        if !bytes.is_empty() || tokio::time::Instant::now() < replaces_old {
            put(&writer, key, &bytes, &rooms_closing).await;
        }
        tokio::select! {
            changed = desired.updated() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = refresh.tick() => trace!("renewing the announcement"),
        }
    }
}

/// Writes `bytes` under `key`.
///
/// A failure while the rooms shut down is expected, and logs at DEBUG only.
async fn put(writer: &WriteScope, key: &'static [u8], bytes: &[u8], rooms_closing: &AtomicBool) {
    if let Err(err) = writer.put(key, bytes.to_vec()).await {
        let key = String::from_utf8_lossy(key);
        if rooms_closing.load(Ordering::Relaxed) {
            debug!(%key, error = %err, "could not write to the gossip map while the rooms shut down");
        } else {
            warn!(%key, error = %err, "failed to write to the gossip map");
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    /// A member survives two missed refreshes.
    #[test]
    fn several_refreshes_fit_inside_the_expiry_horizon() {
        assert!(STATE_REFRESH * 3 <= STATE_HORIZON);
        assert!(EXPIRY_CHECK_INTERVAL < STATE_REFRESH);
    }

    /// A member leaving says so, and the flag survives the wire.
    #[test]
    fn a_leaving_announcement_decodes_as_left() {
        let announcement = Announcement {
            left: true,
            ..Announcement::default()
        };
        let bytes = postcard::to_stdvec(&announcement).expect("encode");
        let decoded: Announcement = postcard::from_bytes(&bytes).expect("decode");
        assert_eq!(decoded, announcement);
    }
}
