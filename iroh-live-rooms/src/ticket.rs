//! The ticket that identifies a room and bootstraps its gossip topic.

use std::{fmt, str::FromStr};

use iroh::EndpointId;
use iroh_gossip::TopicId;
use iroh_live_node::Ticket;
use serde::{Deserialize, Serialize};

/// A room: its gossip topic and the peers to contact first.
///
/// Its string form is an iroh-live [`Ticket`] of the room kind, and parsing
/// refuses any other kind. The ticket's kind and version also name the
/// format of the room's gossip messages, which carry no version of their
/// own, so a ticket from a newer iroh-live fails to parse instead of joining
/// a room whose messages its peers cannot read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomTicket {
    bootstrap: Vec<EndpointId>,
    topic_id: TopicId,
}

impl RoomTicket {
    /// Creates a ticket for `topic_id`, bootstrapping from `bootstrap`.
    ///
    /// It keeps the first [`Ticket::MAX_BOOTSTRAP`] peers, as many as a
    /// ticket string holds, so every ticket that builds parses.
    #[must_use]
    pub fn new(topic_id: TopicId, bootstrap: impl IntoIterator<Item = EndpointId>) -> Self {
        Self {
            bootstrap: bootstrap.into_iter().take(Ticket::MAX_BOOTSTRAP).collect(),
            topic_id,
        }
    }

    /// Creates a ticket for a new room with a random topic.
    #[must_use]
    pub fn generate() -> Self {
        Self::new(TopicId::from_bytes(rand::random()), [])
    }

    /// Returns the gossip topic that identifies the room.
    #[must_use]
    pub fn topic_id(&self) -> TopicId {
        self.topic_id
    }

    /// Returns the peers a joiner contacts first.
    #[must_use]
    pub fn bootstrap(&self) -> &[EndpointId] {
        &self.bootstrap
    }

    /// Returns this ticket with `peer` as its only bootstrap peer.
    pub(crate) fn with_bootstrap(&self, peer: EndpointId) -> Self {
        Self::new(self.topic_id, [peer])
    }
}

impl From<RoomTicket> for Ticket {
    fn from(ticket: RoomTicket) -> Self {
        Self::Room {
            topic: *ticket.topic_id.as_bytes(),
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
            Ticket::Room { topic, bootstrap } => {
                Ok(Self::new(TopicId::from_bytes(topic), bootstrap))
            }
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
        let ticket = RoomTicket::new(RoomTicket::generate().topic_id(), peers.clone());
        assert_eq!(ticket.bootstrap(), &peers[..Ticket::MAX_BOOTSTRAP]);
        let parsed: RoomTicket = ticket.to_string().parse().expect("parse");
        assert_eq!(parsed, ticket);
    }

    #[test]
    fn a_ticket_round_trips_through_its_string() {
        let peer = iroh::SecretKey::from_bytes(&[5; 32]).public();
        let ticket = RoomTicket::generate().with_bootstrap(peer);
        let parsed: RoomTicket = ticket.to_string().parse().expect("parse");
        assert_eq!(parsed, ticket);
        assert!(ticket.to_string().starts_with("irl:"));
        assert_eq!(parsed.bootstrap(), [peer]);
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
