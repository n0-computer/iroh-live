//! The ticket that identifies a room and bootstraps its gossip topic.

use std::{fmt, str::FromStr};

use iroh::EndpointId;
use iroh_gossip::TopicId;
use iroh_live_node::moq_net::{Path, Prefix};
use serde::{Deserialize, Serialize};

/// The first segment of every room path.
const ROOMS_ROOT: &str = "rooms";

/// Returns `rooms`, the prefix of the rooms peer area.
pub(crate) fn rooms_prefix() -> Prefix {
    Prefix::try_from(ROOMS_ROOT).expect("a valid prefix")
}

/// The key derivation context of a room's gossip topic.
const TOPIC_CONTEXT: &str = "iroh-live room gossip topic v1";

/// The key derivation context of a room's public id.
const ROOM_ID_CONTEXT: &str = "iroh-live room id v1";

/// A ticket to join a room: the room's secret, and the peers to contact first.
///
/// Whoever holds the ticket can join the room, so treat it as a password.
/// The secret is random. Two values are derived from it: the room's gossip
/// topic, which stays secret, and the public [`RoomId`], which appears in the
/// paths of the room's broadcasts. A path never reveals the topic.
///
/// Its string form is an `iroh_tickets` ticket of kind `room3`. The kind is
/// the version of the room's gossip messages and paths, which have no version
/// field of their own. A ticket of an earlier format thus fails to parse,
/// and never joins a room whose messages its peers cannot read.
#[derive(Clone, PartialEq, Eq, derive_more::Display)]
#[display("{}", iroh_tickets::Ticket::encode_string(self))]
pub struct RoomTicket {
    secret: [u8; 32],
    bootstrap: Vec<EndpointId>,
}

impl fmt::Debug for RoomTicket {
    /// Leaves the secret out, since it admits anyone to the room.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoomTicket")
            .field("room_id", &self.room_id())
            .field("bootstrap", &self.bootstrap)
            .finish_non_exhaustive()
    }
}

impl RoomTicket {
    /// Creates a ticket for the room with `secret`, bootstrapping from `bootstrap`.
    fn new(secret: [u8; 32], bootstrap: impl IntoIterator<Item = EndpointId>) -> Self {
        Self {
            secret,
            bootstrap: bootstrap.into_iter().collect(),
        }
    }

    /// Creates a ticket for a new room with a random secret.
    #[must_use]
    pub fn generate() -> Self {
        Self::new(rand::random(), [])
    }

    /// Returns the room's public id, which names the room in broadcast paths.
    #[must_use]
    pub fn room_id(&self) -> RoomId {
        let key = blake3::derive_key(ROOM_ID_CONTEXT, &self.secret);
        RoomId(key[..16].try_into().expect("16 of 32 bytes"))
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
/// The room's broadcasts live under `rooms/<room id>`, and the id reveals
/// neither the secret nor the gossip topic. Its string form is 32 lowercase
/// hex digits, half the length of an endpoint id, so a room id never parses
/// as an endpoint id.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RoomId([u8; 16]);

impl RoomId {
    /// Returns the path every broadcast of the room lives under, `rooms/<room id>`.
    #[must_use]
    pub fn root(&self) -> Path {
        Path::new(&format!("{ROOMS_ROOT}/{self}")).expect("a room id is a valid path segment")
    }

    /// Returns `rooms/<room id>` as a [`Prefix`], to trust a media relay with the room.
    ///
    /// Pass it to [`MediaRelayConfig::with_trusted_prefix`] to send the room's
    /// broadcasts through that media relay, as the [crate docs](crate)
    /// describe.
    ///
    /// [`MediaRelayConfig::with_trusted_prefix`]: iroh_live_node::MediaRelayConfig::with_trusted_prefix
    ///
    /// # Examples
    ///
    /// ```
    /// use iroh_live_node::MediaRelayConfig;
    /// use iroh_live_rooms::RoomTicket;
    ///
    /// let relay = iroh::SecretKey::generate().public();
    /// let room_id = RoomTicket::generate().room_id();
    /// let config = MediaRelayConfig::iroh(relay).with_trusted_prefix(room_id.prefix());
    /// # drop(config);
    /// ```
    #[must_use]
    pub fn prefix(&self) -> Prefix {
        Prefix::try_from(format!("{ROOMS_ROOT}/{self}")).expect("a room root is a valid prefix")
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

/// The binary payload of a room ticket.
#[derive(Serialize, Deserialize)]
struct Wire {
    secret: [u8; 32],
    bootstrap: Vec<EndpointId>,
}

impl FromStr for RoomTicket {
    type Err = iroh_tickets::ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        iroh_tickets::Ticket::decode_string(s)
    }
}

impl iroh_tickets::Ticket for RoomTicket {
    /// Bumped from `room2` when the secret replaced the topic, and paths took the room id.
    const KIND: &'static str = "room3";

    fn encode_bytes(&self) -> Vec<u8> {
        let wire = Wire {
            secret: self.secret,
            bootstrap: self.bootstrap.clone(),
        };
        postcard::to_stdvec(&wire).expect("RoomTicket serialization is infallible")
    }

    fn decode_bytes(bytes: &[u8]) -> Result<Self, iroh_tickets::ParseError> {
        let wire: Wire = postcard::from_bytes(bytes)?;
        Ok(Self::new(wire.secret, wire.bootstrap))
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

    #[test]
    fn a_ticket_round_trips_through_its_string() {
        let peer = iroh::SecretKey::from_bytes(&[5; 32]).public();
        let ticket = RoomTicket::generate().with_bootstrap(peer);
        let parsed: RoomTicket = ticket.to_string().parse().expect("parse");
        assert_eq!(parsed, ticket);
        assert!(ticket.to_string().starts_with("room3"));
        assert_eq!(parsed.bootstrap(), [peer]);
    }

    /// Two tickets with one secret name one room, and the room id hides the topic.
    #[test]
    fn one_secret_gives_one_topic_and_one_room_id() {
        let secret = [3; 32];
        let peer = iroh::SecretKey::from_bytes(&[5; 32]).public();
        let (a, b) = (RoomTicket::new(secret, []), RoomTicket::new(secret, [peer]));
        assert_eq!(a.topic_id(), b.topic_id());
        assert_eq!(a.room_id(), b.room_id());
        assert_ne!(a.room_id(), RoomTicket::new([4; 32], []).room_id());
        let id = a.room_id().to_string();
        assert_eq!(id.len(), 32);
        assert!(!a.topic_id().to_string().contains(&id));
        assert!(!format!("{a:?}").contains(&format!("{:?}", a.secret)));
        let root = a.room_id().root();
        assert_eq!(root.as_str(), format!("rooms/{id}"));
        assert!(!root.as_str().contains(&a.topic_id().to_string()));
    }

    /// A room id never parses as an endpoint id, so no path rule reads it as a member id.
    #[test]
    fn a_room_id_is_no_endpoint_id() {
        for _ in 0..64 {
            let id = RoomTicket::generate().room_id().to_string();
            assert!(id.parse::<EndpointId>().is_err(), "{id}");
        }
    }

    /// A ticket of the earlier `room2` kind fails with a kind error, not a room that cannot talk.
    #[test]
    fn a_ticket_of_the_earlier_format_is_refused_by_kind() {
        let peer = iroh::SecretKey::from_bytes(&[5; 32]).public();
        let ticket = RoomTicket::generate().with_bootstrap(peer);
        // The same bytes under the earlier kind.
        let encoded = ticket.to_string();
        let stale = format!("room2{}", encoded.strip_prefix("room3").expect("the kind"));
        let err = stale.parse::<RoomTicket>().expect_err("a stale ticket");
        assert!(
            matches!(
                err,
                iroh_tickets::ParseError::Kind {
                    expected: "room3",
                    ..
                }
            ),
            "{err}"
        );
    }
}
