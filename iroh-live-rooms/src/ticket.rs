//! The ticket that identifies a room and bootstraps its gossip topic.

use std::str::FromStr;

use iroh::EndpointId;
use iroh_gossip::TopicId;
use serde::{Deserialize, Serialize};

/// A room: its gossip topic and the peers to contact first.
///
/// Its string form is an `iroh_tickets` ticket of kind `room:`. The payload
/// is a versioned enum whose variant also names the format of the room's
/// gossip messages, which carry no version of their own. A ticket of a later
/// format fails to parse with a request to upgrade, instead of joining a room
/// whose messages its peers cannot read.
#[derive(Debug, Clone, PartialEq, Eq, derive_more::Display)]
#[display("{}", iroh_tickets::Ticket::encode_string(self))]
pub struct RoomTicket {
    bootstrap: Vec<EndpointId>,
    topic_id: TopicId,
}

/// The binary payload of a room ticket, one variant per format.
///
/// postcard writes the variant's index first. New formats are new variants
/// at the end.
#[derive(Serialize, Deserialize)]
enum Wire {
    V1 {
        bootstrap: Vec<EndpointId>,
        topic_id: TopicId,
    },
}

/// The number of formats this build reads.
const FORMATS: u32 = 1;

impl RoomTicket {
    /// Creates a ticket for `topic_id`, bootstrapping from `bootstrap`.
    #[must_use]
    pub fn new(topic_id: TopicId, bootstrap: impl IntoIterator<Item = EndpointId>) -> Self {
        Self {
            bootstrap: bootstrap.into_iter().collect(),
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

impl FromStr for RoomTicket {
    type Err = iroh_tickets::ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        iroh_tickets::Ticket::decode_string(s)
    }
}

impl iroh_tickets::Ticket for RoomTicket {
    const KIND: &'static str = "room:";

    fn encode_bytes(&self) -> Vec<u8> {
        let wire = Wire::V1 {
            bootstrap: self.bootstrap.clone(),
            topic_id: self.topic_id,
        };
        postcard::to_stdvec(&wire).expect("RoomTicket serialization is infallible")
    }

    fn decode_bytes(bytes: &[u8]) -> Result<Self, iroh_tickets::ParseError> {
        let (format, _) = postcard::take_from_bytes::<u32>(bytes)?;
        if format >= FORMATS {
            return Err(iroh_tickets::ParseError::verification_failed(
                "this room ticket needs a newer iroh-live, please upgrade",
            ));
        }
        let Wire::V1 {
            bootstrap,
            topic_id,
        } = postcard::from_bytes(bytes)?;
        Ok(Self::new(topic_id, bootstrap))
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
        assert!(ticket.to_string().starts_with("room:"));
        assert_eq!(parsed.bootstrap(), [peer]);
    }

    /// A ticket of the earlier `room2` kind fails with a kind error, not a room that cannot talk.
    #[test]
    fn a_ticket_of_the_earlier_kind_is_refused() {
        let ticket = RoomTicket::generate().to_string();
        let stale = format!("room2{}", ticket.strip_prefix("room:").expect("the kind"));
        let err = stale.parse::<RoomTicket>().expect_err("a stale ticket");
        assert!(
            matches!(
                err,
                iroh_tickets::ParseError::Kind {
                    expected: "room:",
                    ..
                }
            ),
            "{err}"
        );
    }

    /// A later format, as a newer build would write it.
    #[derive(Serialize)]
    enum Later {
        _V1 {
            bootstrap: Vec<EndpointId>,
            topic_id: TopicId,
        },
        V2 {
            topic_id: TopicId,
        },
    }

    #[test]
    fn a_ticket_of_a_later_format_asks_for_an_upgrade() {
        let bytes = postcard::to_stdvec(&Later::V2 {
            topic_id: TopicId::from_bytes([1; 32]),
        })
        .expect("encodes");
        let text = format!(
            "room:{}",
            data_encoding::BASE32_NOPAD
                .encode(&bytes)
                .to_ascii_lowercase()
        );
        let err = text.parse::<RoomTicket>().expect_err("a later format");
        assert!(err.to_string().contains("newer iroh-live"), "{err}");
    }
}
