//! Tickets: the strings that name a broadcast to watch or a room to join.
//!
//! A ticket holds no socket addresses. Subscribers look them up from the
//! endpoint id over pkarr and, with the `mdns` feature, mDNS, which keeps the
//! ticket short enough for a QR code on a small screen.

use std::{fmt, str::FromStr};

use iroh::EndpointId;
use moq_net::Path;
use n0_error::e;
use serde::{Deserialize, Serialize};

use crate::{Error, publish::check_path};

/// The prefix of every ticket string.
///
/// It stays the same across kinds and versions: the payload names its own.
const PREFIX: &str = "irl:";

/// The prefixes of the ticket strings of earlier iroh-live versions.
const OLD_PREFIXES: [&str; 3] = ["ilv1:", "room2", "room:"];

/// Any iroh-live ticket: a broadcast to watch, or a room to join.
///
/// The string form is `irl:` and the lowercase, unpadded base32 of a binary
/// payload whose first field names the kind of ticket and the version of
/// its fields. Parsing accepts either case, so a QR code may carry it in
/// uppercase. A ticket of a kind or version this build does not know fails
/// with [`Error::NewerTicket`]. Serde uses the string form.
///
/// [`BroadcastTicket`] and the rooms crate's `RoomTicket` parse and print
/// the same strings, each refusing the other's kind.
///
/// # Examples
///
/// ```
/// use iroh_live_node::{BroadcastTicket, Ticket};
/// use moq_net::Path;
///
/// let peer = iroh::SecretKey::generate().public();
/// let ticket = BroadcastTicket::at(peer, Path::new(&format!("live/{peer}/cam"))?);
/// let parsed: Ticket = ticket.to_string().parse()?;
/// assert_eq!(parsed, Ticket::Broadcast(ticket));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Ticket {
    /// A broadcast to watch.
    Broadcast(BroadcastTicket),
    /// A room to join.
    Room {
        /// The gossip topic that identifies the room.
        topic: [u8; 32],
        /// The peers a joiner contacts first.
        ///
        /// The string form holds the first [`MAX_BOOTSTRAP`](Self::MAX_BOOTSTRAP) of them.
        bootstrap: Vec<EndpointId>,
    },
}

/// A publisher's endpoint id and the path of one of its broadcasts.
///
/// The string form is a [`Ticket`] of the broadcast kind, and parsing
/// refuses any other kind. Serde uses the string form.
///
/// A ticket says nothing about layouts: the path is whatever the publisher
/// published at.
///
/// # Examples
///
/// ```
/// use iroh_live_node::BroadcastTicket;
/// use moq_net::Path;
///
/// let peer = iroh::SecretKey::generate().public();
/// let ticket = BroadcastTicket::at(peer, Path::new(&format!("live/{peer}/studio"))?);
/// assert!(ticket.to_string().starts_with("irl:"));
/// let parsed: BroadcastTicket = ticket.to_string().parse()?;
/// assert_eq!(parsed, ticket);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BroadcastTicket {
    peer: EndpointId,
    path: Path,
}

impl BroadcastTicket {
    /// Creates a ticket for the broadcast at `path` of `peer`.
    ///
    /// A path whose string form is longer than [`Ticket::MAX_LEN`] still
    /// displays, but does not parse back.
    #[must_use]
    pub fn at(peer: EndpointId, path: Path) -> Self {
        Self { peer, path }
    }

    /// Returns the publisher's endpoint id.
    #[must_use]
    pub fn peer(&self) -> EndpointId {
        self.peer
    }

    /// Returns the path the broadcast is published at.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the string form in uppercase, for a QR code.
    ///
    /// QR's alphanumeric mode holds uppercase letters, digits and `:` in
    /// fewer modules than bytes, so the code is smaller. It parses as the
    /// lowercase form does.
    #[must_use]
    pub fn to_qr_string(&self) -> String {
        self.to_string().to_ascii_uppercase()
    }
}

impl Ticket {
    /// The most bytes a ticket string may have.
    ///
    /// A media relay mounts a broadcast ticket's string as one path, and moq
    /// allows 4096 bytes in one. A room ticket with
    /// [`MAX_BOOTSTRAP`](Self::MAX_BOOTSTRAP) peers fits.
    pub const MAX_LEN: usize = 4000;

    /// The most bootstrap peers a room ticket may name.
    pub const MAX_BOOTSTRAP: usize = 64;
}

/// The binary payload of a ticket string, one variant per kind and version.
///
/// postcard writes the variant's index first, so a decoder reads the kind
/// before anything else. A new kind, or a new field of a kind, is a new
/// variant at the end.
#[derive(Serialize, Deserialize)]
enum Wire {
    BroadcastV1 {
        peer: EndpointId,
        path: Vec<Segment>,
    },
    RoomV1 {
        topic: [u8; 32],
        bootstrap: Vec<EndpointId>,
    },
}

/// The number of [`Wire`] variants this build reads.
const KINDS: u32 = 2;

/// One segment of a ticket's path.
#[derive(Serialize, Deserialize)]
enum Segment {
    /// The publisher's own endpoint id, which paths such as `live/<id>/cam` hold.
    Publisher,
    Name(String),
}

impl From<&BroadcastTicket> for Wire {
    fn from(ticket: &BroadcastTicket) -> Self {
        let own = ticket.peer.to_string();
        let path = ticket
            .path
            .as_str()
            .split('/')
            .map(|segment| {
                if segment == own {
                    Segment::Publisher
                } else {
                    Segment::Name(segment.to_owned())
                }
            })
            .collect();
        Self::BroadcastV1 {
            peer: ticket.peer,
            path,
        }
    }
}

impl TryFrom<Wire> for Ticket {
    type Error = Error;

    fn try_from(wire: Wire) -> Result<Self, Self::Error> {
        let (peer, path) = match wire {
            Wire::RoomV1 { bootstrap, .. } if bootstrap.len() > Self::MAX_BOOTSTRAP => {
                return Err(invalid("too many bootstrap peers"));
            }
            Wire::RoomV1 { topic, bootstrap } => return Ok(Self::Room { topic, bootstrap }),
            Wire::BroadcastV1 { peer, path } => (peer, path),
        };
        if path.len() > Path::MAX_PARTS {
            return Err(invalid("too many path segments"));
        }
        let own = peer.to_string();
        let mut segments = Vec::with_capacity(path.len());
        for segment in &path {
            match segment {
                Segment::Publisher => segments.push(own.as_str()),
                Segment::Name(name) if name.is_empty() => {
                    return Err(invalid("empty path segment"));
                }
                Segment::Name(name) if name.contains('/') => {
                    return Err(invalid("a path segment holds a slash"));
                }
                // The publisher's id is always written as such, so one spelling remains.
                Segment::Name(name) if *name == own => {
                    return Err(invalid("not the canonical form of the ticket"));
                }
                Segment::Name(name) => segments.push(name.as_str()),
            }
        }
        let path = Path::new(&segments.join("/")).map_err(|_| invalid("invalid path"))?;
        check_path(&path).map_err(|_| invalid("invalid path"))?;
        Ok(Self::Broadcast(BroadcastTicket { peer, path }))
    }
}

/// Returns the [`Error::InvalidTicket`] for `reason`.
fn invalid(reason: &'static str) -> Error {
    e!(Error::InvalidTicket { reason })
}

/// Writes `wire` as a ticket string.
fn write_wire(wire: &Wire, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let bytes = postcard::to_stdvec(wire).map_err(|_| fmt::Error)?;
    let encoded = data_encoding::BASE32_NOPAD
        .encode(&bytes)
        .to_ascii_lowercase();
    write!(f, "{PREFIX}{encoded}")
}

impl fmt::Display for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Broadcast(ticket) => ticket.fmt(f),
            // Parsing refuses more, so the string leaves the rest out.
            Self::Room { topic, bootstrap } => write_wire(
                &Wire::RoomV1 {
                    topic: *topic,
                    bootstrap: bootstrap
                        .iter()
                        .take(Self::MAX_BOOTSTRAP)
                        .copied()
                        .collect(),
                },
                f,
            ),
        }
    }
}

impl fmt::Display for BroadcastTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_wire(&Wire::from(self), f)
    }
}

impl FromStr for Ticket {
    type Err = Error;

    /// Parses the string form, in either case.
    ///
    /// Fails with [`Error::NewerTicket`] for a ticket of a kind or version
    /// this build does not know, and with [`Error::InvalidTicket`] if the
    /// string is no ticket, comes from an earlier iroh-live, is longer than
    /// [`MAX_LEN`](Self::MAX_LEN), names an invalid path, has more
    /// bootstrap peers than [`MAX_BOOTSTRAP`](Self::MAX_BOOTSTRAP), or spells
    /// its payload other than this build writes it.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s.len() > Self::MAX_LEN {
            return Err(invalid("ticket is too long"));
        }
        let has_prefix = |prefix: &str| {
            s.get(..prefix.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        };
        if OLD_PREFIXES.into_iter().any(has_prefix) {
            return Err(invalid(
                "a ticket from an earlier iroh-live; ask its sender for a new one",
            ));
        }
        if !has_prefix(PREFIX) {
            return Err(invalid("missing irl: prefix"));
        }
        let bytes = data_encoding::BASE32_NOPAD
            .decode(s[PREFIX.len()..].to_ascii_uppercase().as_bytes())
            .map_err(|_| invalid("not base32"))?;
        let (kind, _) =
            postcard::take_from_bytes::<u32>(&bytes).map_err(|_| invalid("empty payload"))?;
        if kind >= KINDS {
            return Err(e!(Error::NewerTicket { kind }));
        }
        let (wire, rest) =
            postcard::take_from_bytes::<Wire>(&bytes).map_err(|_| invalid("malformed payload"))?;
        if !rest.is_empty() {
            return Err(invalid("trailing bytes"));
        }
        let ticket = Self::try_from(wire)?;
        // One ticket has one string, up to case, so what keys on the string
        // keys on the ticket. A respelled payload, such as an overlong
        // varint, reads back as another string.
        if !ticket.to_string()[PREFIX.len()..].eq_ignore_ascii_case(&s[PREFIX.len()..]) {
            return Err(invalid("not the canonical form of the ticket"));
        }
        Ok(ticket)
    }
}

impl FromStr for BroadcastTicket {
    type Err = Error;

    /// Parses the string form, as [`Ticket`] does, and refuses a ticket of another kind.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.parse::<Ticket>()? {
            Ticket::Broadcast(ticket) => Ok(ticket),
            _ => Err(invalid("a room ticket, not a broadcast ticket")),
        }
    }
}

/// Implements serde for a ticket type through its string form.
macro_rules! serde_as_string {
    ($($ticket:ty),*) => {$(
        impl Serialize for $ticket {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $ticket {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let s = String::deserialize(deserializer)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }
    )*};
}

serde_as_string!(Ticket, BroadcastTicket);

#[cfg(test)]
mod tests {
    use iroh::SecretKey;
    use serde::de::{IntoDeserializer, value::Error as ValueError};

    use super::*;

    fn ticket(peer: EndpointId, path: &str) -> BroadcastTicket {
        BroadcastTicket::at(peer, Path::new(path).expect("a path"))
    }

    fn id() -> EndpointId {
        SecretKey::generate().public()
    }

    fn round_trip(ticket: &BroadcastTicket) -> BroadcastTicket {
        let text = ticket.to_string();
        assert!(text.starts_with("irl:"), "{text}");
        assert!(text.is_ascii(), "{text}");
        text.parse().expect(&text)
    }

    /// Encodes `wire` as a ticket string.
    fn encode<T: Serialize>(wire: &T) -> String {
        let bytes = postcard::to_stdvec(wire).expect("encodes");
        format!("irl:{}", data_encoding::BASE32_NOPAD.encode(&bytes))
    }

    /// Reports whether `text` fails to parse as a ticket with `reason`.
    fn refused(text: &str, reason: &str) -> bool {
        matches!(
            text.parse::<Ticket>(),
            Err(Error::InvalidTicket { reason: got, .. }) if got.contains(reason)
        )
    }

    #[test]
    fn a_ticket_round_trips() {
        let peer = id();
        let plain = ticket(peer, &format!("live/{peer}/studio"));
        assert_eq!(round_trip(&plain), plain);
        let parsed: Ticket = plain.to_string().parse().expect("a ticket");
        assert_eq!(parsed, Ticket::Broadcast(plain));
    }

    #[test]
    fn a_ticket_beyond_the_bounds_is_refused() {
        let peer = id();
        let segments = (0..=Path::MAX_PARTS)
            .map(|n| Segment::Name(format!("s{n}")))
            .collect();
        let long_path = Wire::BroadcastV1 {
            peer,
            path: segments,
        };
        assert!(refused(&encode(&long_path), "too many path segments"));

        let room = Wire::RoomV1 {
            topic: [7; 32],
            bootstrap: (0..=Ticket::MAX_BOOTSTRAP).map(|_| peer).collect(),
        };
        assert!(refused(&encode(&room), "too many bootstrap peers"));

        let long = format!("irl:{}", "a".repeat(Ticket::MAX_LEN));
        assert!(refused(&long, "too long"));
    }

    /// A room ticket prints at most as many peers as parsing accepts, so it parses back.
    #[test]
    fn a_room_ticket_that_builds_parses() {
        let room = Ticket::Room {
            topic: [7; 32],
            bootstrap: (0..=Ticket::MAX_BOOTSTRAP).map(|_| id()).collect(),
        };
        let text = room.to_string();
        assert!(text.len() <= Ticket::MAX_LEN, "{} bytes", text.len());
        match text.parse::<Ticket>().expect("a room") {
            Ticket::Room { bootstrap, .. } => assert_eq!(bootstrap.len(), Ticket::MAX_BOOTSTRAP),
            other => panic!("not a room: {other:?}"),
        }
    }

    #[test]
    fn a_ticket_has_one_spelling_up_to_case() {
        let peer = id();
        let plain = ticket(peer, &format!("live/{peer}/cam"));
        let text = plain.to_string();
        let mixed: String = text
            .chars()
            .enumerate()
            .map(|(n, c)| {
                if n % 2 == 0 {
                    c.to_ascii_uppercase()
                } else {
                    c
                }
            })
            .collect();
        assert_eq!(mixed.parse::<BroadcastTicket>().expect("mixed case"), plain);

        // The publisher's id spelled as a name, where the canonical form names the publisher.
        let respelled = Wire::BroadcastV1 {
            peer,
            path: vec![
                Segment::Name("live".into()),
                Segment::Name(peer.to_string()),
                Segment::Name("cam".into()),
            ],
        };
        assert!(refused(&encode(&respelled), "canonical"));

        // An overlong varint for the kind: 0 as two bytes.
        let bytes = data_encoding::BASE32_NOPAD
            .decode(text[PREFIX.len()..].to_ascii_uppercase().as_bytes())
            .expect("base32");
        let overlong = [&[0x80, 0x00][..], &bytes[1..]].concat();
        let overlong = format!("irl:{}", data_encoding::BASE32_NOPAD.encode(&overlong));
        assert!(overlong.parse::<Ticket>().is_err(), "{overlong}");
    }

    #[test]
    fn a_room_ticket_round_trips_and_is_no_broadcast_ticket() {
        let room = Ticket::Room {
            topic: [7; 32],
            bootstrap: vec![id(), id()],
        };
        let text = room.to_string();
        assert!(text.starts_with("irl:"), "{text}");
        assert_eq!(text.parse::<Ticket>().expect("a room"), room);
        let err = text.parse::<BroadcastTicket>().expect_err("a room");
        assert!(err.to_string().contains("room ticket"), "{err}");
    }

    #[test]
    fn a_plain_ticket_is_short() {
        let peer = id();
        let text = ticket(peer, &format!("live/{peer}/studio")).to_string();
        // About what the publisher's id alone takes in base32.
        assert!(text.len() < 100, "{} bytes: {text}", text.len());
    }

    #[test]
    fn unusual_paths_round_trip() {
        let peer = id();
        let other = id();
        for path in [
            "a/b c/d%e".to_string(),
            "tilde/~/x".to_string(),
            "uni/caf\u{e9}/\u{1f600}".to_string(),
            format!("rooms/{other}/{peer}/cam"),
            "q/a?b=c#d/e+f".to_string(),
            vec!["s"; Path::MAX_PARTS].join("/"),
        ] {
            let original = ticket(peer, &path);
            assert_eq!(round_trip(&original), original, "{path}");
        }
    }

    #[test]
    fn the_string_reads_in_either_case() {
        let original = ticket(id(), "a/b");
        let upper = original.to_string().to_ascii_uppercase();
        assert!(upper.starts_with("IRL:"));
        assert_eq!(upper.parse::<BroadcastTicket>().expect(&upper), original);
        assert_eq!(original.to_qr_string(), upper);
    }

    /// A later kind, as a newer build would write it.
    #[derive(Serialize)]
    enum Later {
        _BroadcastV1,
        _RoomV1,
        BroadcastV2 { peer: EndpointId, extra: String },
    }

    #[test]
    fn a_ticket_of_a_later_kind_asks_for_an_upgrade() {
        let text = encode(&Later::BroadcastV2 {
            peer: id(),
            extra: "a field this build does not know".to_owned(),
        });
        let err = text.parse::<Ticket>().expect_err("a later kind");
        assert!(matches!(err, Error::NewerTicket { kind: 2, .. }), "{err}");
        assert!(err.to_string().contains("newer iroh-live"), "{err}");
    }

    #[test]
    fn a_ticket_of_an_earlier_iroh_live_is_refused_clearly() {
        let peer = id();
        for old in [
            format!("ilv1:{peer}/live/~/cam"),
            "room2aaaa".to_owned(),
            "room:aaaa".to_owned(),
            "ROOM:AAAA".to_owned(),
        ] {
            let err = old.parse::<Ticket>().expect_err(&old);
            assert!(
                err.to_string().contains("earlier iroh-live"),
                "{old}: {err}"
            );
        }
    }

    #[test]
    fn garbage_is_rejected() {
        let peer = id();
        let good = ticket(peer, "a/b").to_string();
        let broadcast = |path: Vec<Segment>| Wire::BroadcastV1 { peer, path };
        for bad in [
            "not-a-ticket".to_string(),
            "irl:".to_string(),
            "irl:!!!".to_string(),
            format!("{good}aa"),
            good[..good.len() - 4].to_string(),
            encode(&broadcast(vec![
                Segment::Name("a".into()),
                Segment::Name(String::new()),
            ])),
            encode(&broadcast(vec![Segment::Name("a/b".into())])),
            encode(&broadcast(vec![Segment::Name("*".into())])),
        ] {
            let err = bad.parse::<BroadcastTicket>().expect_err(&bad);
            assert!(matches!(err, Error::InvalidTicket { .. }), "{bad}: {err}");
        }
    }

    #[test]
    fn serde_reads_the_string_form() {
        let original = ticket(id(), "cam");
        let text = original.to_string();
        let back = BroadcastTicket::deserialize(IntoDeserializer::<ValueError>::into_deserializer(
            text.as_str(),
        ))
        .expect("deserialize");
        assert_eq!(back, original);
    }
}
