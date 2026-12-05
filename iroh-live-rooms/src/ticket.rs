//! The ticket that identifies a room and bootstraps its gossip topic.

use std::{fmt, str::FromStr};

use iroh::{EndpointId, PublicKey};
use iroh_gossip::TopicId;
use iroh_live_node::{Ticket, moq_net::Path};
use serde::{Deserialize, Serialize};

/// The first segment of every room path.
const ROOMS_ROOT: &str = "rooms";

/// The key derivation context of a room's gossip topic.
const TOPIC_CONTEXT: &str = "iroh-live room gossip topic v1";

/// The key derivation context of a room's public id.
const ROOM_ID_CONTEXT: &str = "iroh-live room id v1";

/// A room: its secret, its owner if it has one, and the peers to contact first.
///
/// The secret is random. Two values are derived from it: the gossip topic,
/// which stays secret, and the public [`RoomId`], which names the room in
/// broadcast paths. A path never reveals the topic.
///
/// Its string form is an iroh-live [`Ticket`] of the room kind, and parsing
/// refuses any other kind. The ticket's kind and version also name the
/// format of the room's gossip messages, which carry no version of their
/// own, so a ticket from a newer iroh-live fails to parse instead of joining
/// a room whose messages its peers cannot read.
#[derive(Clone, PartialEq, Eq)]
pub struct RoomTicket {
    secret: [u8; 32],
    owner: Option<PublicKey>,
    bootstrap: Vec<EndpointId>,
}

impl fmt::Debug for RoomTicket {
    /// Leaves the secret out, since it admits anyone to the room.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoomTicket")
            .field("room_id", &self.room_id())
            .field("owner", &self.owner)
            .field("bootstrap", &self.bootstrap)
            .finish_non_exhaustive()
    }
}

impl RoomTicket {
    /// Creates a ticket for the room with `secret`, bootstrapping from `bootstrap`.
    ///
    /// The secret admits anyone who holds it, so draw it at random, as
    /// [`generate`](Self::generate) does, and never from a passphrase. It
    /// keeps the first [`Ticket::MAX_BOOTSTRAP`] peers, as many as a ticket
    /// string holds, so every ticket that builds parses.
    #[must_use]
    pub fn new(secret: [u8; 32], bootstrap: impl IntoIterator<Item = EndpointId>) -> Self {
        Self {
            secret,
            owner: None,
            bootstrap: bootstrap.into_iter().take(Ticket::MAX_BOOTSTRAP).collect(),
        }
    }

    /// Creates a ticket for a new room with a random secret.
    #[must_use]
    pub fn generate() -> Self {
        Self::new(rand::random(), [])
    }

    /// Returns this ticket with `owner` as the room's owner.
    ///
    /// A room with an owner is not supported yet: [`Rooms::join`] fails with
    /// [`Error::OwnerModeUnsupported`] for it. The ticket carries the owner
    /// already, so its format stays the same once owners are supported.
    ///
    /// [`Rooms::join`]: crate::Rooms::join
    /// [`Error::OwnerModeUnsupported`]: crate::Error::OwnerModeUnsupported
    #[must_use]
    pub fn with_owner(mut self, owner: PublicKey) -> Self {
        self.owner = Some(owner);
        self
    }

    /// Returns the public room id, the path segment of the room's root.
    #[must_use]
    pub fn room_id(&self) -> RoomId {
        RoomId(blake3::derive_key(ROOM_ID_CONTEXT, &self.secret))
    }

    /// Returns the room's owner, if it has one.
    #[must_use]
    pub fn owner(&self) -> Option<PublicKey> {
        self.owner
    }

    /// Returns the peers a joiner contacts first.
    #[must_use]
    pub fn bootstrap(&self) -> &[EndpointId] {
        &self.bootstrap
    }

    /// Returns the gossip topic of the room, which only ticket holders know.
    pub(crate) fn topic_id(&self) -> TopicId {
        TopicId::from_bytes(blake3::derive_key(TOPIC_CONTEXT, &self.secret))
    }

    /// Returns this ticket with `peer` as its only bootstrap peer.
    pub(crate) fn with_bootstrap(&self, peer: EndpointId) -> Self {
        Self {
            bootstrap: vec![peer],
            ..self.clone()
        }
    }
}

/// The public id of a room, derived from its ticket's secret.
///
/// It names the room's root, `rooms/<room id>`, and reveals neither the
/// secret nor the gossip topic. Its string form is 64 lowercase hex digits.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RoomId([u8; 32]);

impl RoomId {
    /// Returns the root of the room's broadcasts, `rooms/<room id>`.
    ///
    /// The room's peer group lies there, and a member publishes under
    /// `rooms/<room id>/<member id>/`.
    #[must_use]
    pub fn root(&self) -> Path {
        Path::new(&format!("{ROOMS_ROOT}/{self}")).expect("a room id is a valid path segment")
    }

    /// Returns the id's bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for RoomId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for RoomId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RoomId({self})")
    }
}

impl From<RoomTicket> for Ticket {
    fn from(ticket: RoomTicket) -> Self {
        Self::Room {
            secret: ticket.secret,
            owner: ticket.owner,
            bootstrap: ticket.bootstrap,
        }
    }
}

impl fmt::Display for RoomTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Ticket::from(self.clone()).fmt(f)
    }
}

impl FromStr for RoomTicket {
    type Err = iroh_live_node::Error;

    /// Parses the string form, as [`Ticket`] does, and refuses a ticket of another kind.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.parse::<Ticket>()? {
            Ticket::Room {
                secret,
                owner,
                bootstrap,
            } => Ok(Self {
                secret,
                owner,
                bootstrap,
            }),
            _ => Err(n0_error::e!(iroh_live_node::Error::InvalidTicket {
                reason: "a broadcast ticket, not a room ticket",
            })),
        }
    }
}

impl Serialize for RoomTicket {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for RoomTicket {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ticket keeps as many bootstrap peers as its string holds, so it parses back as it was built.
    #[test]
    fn a_ticket_with_many_peers_parses_back() {
        let peers = (0..=Ticket::MAX_BOOTSTRAP)
            .map(|_| iroh::SecretKey::generate().public())
            .collect::<Vec<_>>();
        let ticket = RoomTicket::new(rand::random(), peers.clone());
        assert_eq!(ticket.bootstrap(), &peers[..Ticket::MAX_BOOTSTRAP]);
        let parsed: RoomTicket = ticket.to_string().parse().expect("parse");
        assert_eq!(parsed, ticket);
    }

    #[test]
    fn a_ticket_round_trips_through_its_string() {
        let peer = iroh::SecretKey::from_bytes(&[5; 32]).public();
        let owner = iroh::SecretKey::from_bytes(&[6; 32]).public();
        let ticket = RoomTicket::generate()
            .with_owner(owner)
            .with_bootstrap(peer);
        let parsed: RoomTicket = ticket.to_string().parse().expect("parse");
        assert_eq!(parsed, ticket);
        assert!(ticket.to_string().starts_with("irl:"));
        assert_eq!(parsed.bootstrap(), [peer]);
        assert_eq!(parsed.owner(), Some(owner));
    }

    /// Two tickets of one secret name one room, and the room id hides the topic.
    #[test]
    fn one_secret_gives_one_topic_and_one_room_id() {
        let secret = [3; 32];
        let peer = iroh::SecretKey::from_bytes(&[5; 32]).public();
        let (a, b) = (RoomTicket::new(secret, []), RoomTicket::new(secret, [peer]));
        assert_eq!(a.topic_id(), b.topic_id());
        assert_eq!(a.room_id(), b.room_id());
        assert_ne!(a.room_id().as_bytes(), a.topic_id().as_bytes());
        assert_ne!(a.room_id(), RoomTicket::new([4; 32], []).room_id());
        let id = a.room_id().to_string();
        assert_eq!(id.len(), 64);
        assert!(!id.contains(&a.topic_id().to_string()));
        assert!(!format!("{a:?}").contains(&format!("{:?}", a.secret)));
        let root = a.room_id().root();
        assert_eq!(root.as_str(), format!("rooms/{id}"));
        assert!(!root.as_str().contains(&a.topic_id().to_string()));
    }

    /// A broadcast ticket is no room ticket, and a ticket of the earlier `room2` kind fails clearly.
    #[test]
    fn another_kind_and_an_earlier_ticket_are_refused() {
        let peer = iroh::SecretKey::from_bytes(&[5; 32]).public();
        let path = moq_net::Path::new("cam").expect("a path");
        let broadcast = iroh_live_node::BroadcastTicket::at(peer, path).to_string();
        let err = broadcast.parse::<RoomTicket>().expect_err("a broadcast");
        assert!(err.to_string().contains("not a room ticket"), "{err}");
        let err = "room2aaaa"
            .parse::<RoomTicket>()
            .expect_err("an earlier ticket");
        assert!(err.to_string().contains("earlier iroh-live"), "{err}");
    }
}
