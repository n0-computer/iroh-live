//! Tickets: the strings that name a broadcast to watch or a room to join.
//!
//! A ticket holds no socket addresses. Subscribers look them up from the
//! endpoint id over pkarr and, with the `mdns` feature, mDNS, which keeps the
//! ticket short enough for a QR code on a small screen.

use std::{fmt, hash::Hash, str::FromStr};

use iroh::EndpointId;
use moq_ext_access::token::{MAX_CHAIN_BYTES, chain_bytes, chain_token};
use moq_net::{Path, auth::Token};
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
/// A ticket may also name a media relay to watch through, and a token the
/// viewer presents there. [`Node::subscribe_ticket`](crate::Node::subscribe_ticket)
/// then reads the broadcast from that relay instead of dialing the publisher.
///
/// The string form is a [`Ticket`] of the broadcast kind, and parsing
/// refuses any other kind. Serde uses the string form. A ticket without a
/// relay and a token is written as the first broadcast version, which
/// earlier builds read.
///
/// The string holds the token, in its binary form for an rcan chain, since
/// that is what a viewer needs. `Debug` shows only the token's length, and
/// [`without_token`](Self::without_token) returns a ticket to log or to show
/// in a browser link.
///
/// # Examples
///
/// ```
/// use iroh_live_node::BroadcastTicket;
/// use moq_net::Path;
///
/// let peer = iroh::SecretKey::generate().public();
/// let relay = iroh::SecretKey::generate().public();
/// let path = Path::new(&format!("live/{peer}/studio"))?;
/// let ticket = BroadcastTicket::at(peer, path)
///     .with_relay(relay)
///     .with_token("a.signed.jwt".parse()?)?;
/// assert!(ticket.to_string().starts_with("irl:"));
/// let parsed: BroadcastTicket = ticket.to_string().parse()?;
/// assert_eq!(parsed, ticket);
/// assert!(!format!("{ticket:?}").contains("a.signed.jwt"));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BroadcastTicket {
    peer: EndpointId,
    path: Path,
    relay: Option<EndpointId>,
    token: Option<Token>,
}

impl BroadcastTicket {
    /// Creates a ticket for the broadcast at `path` of `peer`.
    ///
    /// A path whose string form is longer than [`Ticket::MAX_LEN`] still
    /// displays, but does not parse back.
    #[must_use]
    pub fn at(peer: EndpointId, path: Path) -> Self {
        Self {
            peer,
            path,
            relay: None,
            token: None,
        }
    }

    /// Returns this ticket naming the media relay `relay` to watch through.
    ///
    /// A viewer then asks the relay for the broadcast, and does not dial the
    /// publisher.
    #[must_use]
    pub fn with_relay(mut self, relay: EndpointId) -> Self {
        self.relay = Some(relay);
        self
    }

    /// Returns this ticket with `token` for the viewer to present.
    ///
    /// The token is a JWT or an rcan chain. The viewer presents it to the
    /// ticket's relay, or, for a ticket without a relay, to the publisher
    /// when it dials it, as [`ConnectOptions::with_token`](crate::ConnectOptions::with_token) does.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidTicket`] for a token longer than parsing
    /// accepts: a JWT over 8 KiB, or an rcan chain larger than a verifier
    /// takes. Every ticket that builds thus parses. A verifier refuses a
    /// chain of too many links when it decodes it.
    pub fn with_token(mut self, token: Token) -> Result<Self, Error> {
        check_token(&WireToken::from(&token))?;
        self.token = Some(token);
        Ok(self)
    }

    /// Returns a copy of this ticket without its token, to log or to share in a browser link.
    #[must_use]
    pub fn without_token(&self) -> Self {
        Self {
            token: None,
            ..self.clone()
        }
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

    /// Returns the media relay to watch through, if the ticket names one.
    #[must_use]
    pub fn relay(&self) -> Option<EndpointId> {
        self.relay
    }

    /// Returns the token the viewer presents to the ticket's relay, if any.
    #[must_use]
    pub fn token(&self) -> Option<&Token> {
        self.token.as_ref()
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

impl Hash for BroadcastTicket {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.peer.hash(state);
        self.path.hash(state);
        self.relay.hash(state);
        self.token.as_ref().map(Token::as_str).hash(state);
    }
}

impl Ticket {
    /// The most bytes a ticket string may have.
    ///
    /// A broadcast ticket with an rcan chain of the most links a relay
    /// accepts fits. A media relay refuses a ticket with a token as a
    /// path, so the string of one it mounts stays well within moq's 4096
    /// bytes.
    pub const MAX_LEN: usize = 64 * 1024;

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
    /// A broadcast ticket that names a relay or holds a token.
    ///
    /// One with neither is written as [`BroadcastV1`](Self::BroadcastV1).
    BroadcastV2 {
        peer: EndpointId,
        path: Vec<Segment>,
        relay: Option<EndpointId>,
        token: Option<WireToken>,
    },
}

/// The number of [`Wire`] variants this build reads.
const KINDS: u32 = 3;

/// The most bytes of a token in a broadcast ticket that is no rcan chain, such as a JWT.
const MAX_TEXT_TOKEN: usize = 8 * 1024;

/// One segment of a ticket's path.
#[derive(Serialize, Deserialize)]
enum Segment {
    /// The publisher's own endpoint id, which paths such as `live/<id>/cam` hold.
    Publisher,
    Name(String),
}

/// A ticket's token, in its shortest form.
#[derive(Serialize, Deserialize)]
enum WireToken {
    /// A JWT, or any token that is not an rcan chain, as its text.
    Text(String),
    /// An rcan chain in its binary form, which its token spells in base32 after `rcan2:`.
    RcanChain(Vec<u8>),
}

impl From<&Token> for WireToken {
    fn from(token: &Token) -> Self {
        let text = token.as_str();
        // Only a token that spells its bytes as a chain token does, so it reads back the same.
        let chain = chain_bytes(text).filter(|bytes| chain_token(bytes) == text);
        match chain {
            Some(bytes) => Self::RcanChain(bytes),
            None => Self::Text(text.to_owned()),
        }
    }
}

impl TryFrom<WireToken> for Token {
    type Error = Error;

    fn try_from(token: WireToken) -> Result<Self, Self::Error> {
        check_token(&token)?;
        let text = match token {
            WireToken::Text(text) => text,
            WireToken::RcanChain(bytes) => chain_token(&bytes),
        };
        text.parse().map_err(|_| invalid("empty token"))
    }
}

/// Refuses a token longer than a ticket may hold.
fn check_token(token: &WireToken) -> Result<(), Error> {
    let long = match token {
        WireToken::Text(text) => text.len() > MAX_TEXT_TOKEN,
        WireToken::RcanChain(bytes) => bytes.len() > MAX_CHAIN_BYTES,
    };
    if long {
        return Err(invalid("the token is too long"));
    }
    Ok(())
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
        if ticket.relay.is_none() && ticket.token.is_none() {
            return Self::BroadcastV1 {
                peer: ticket.peer,
                path,
            };
        }
        Self::BroadcastV2 {
            peer: ticket.peer,
            path,
            relay: ticket.relay,
            token: ticket.token.as_ref().map(WireToken::from),
        }
    }
}

impl TryFrom<Wire> for Ticket {
    type Error = Error;

    fn try_from(wire: Wire) -> Result<Self, Self::Error> {
        let (peer, path, relay, token) = match wire {
            Wire::RoomV1 { bootstrap, .. } if bootstrap.len() > Self::MAX_BOOTSTRAP => {
                return Err(invalid("too many bootstrap peers"));
            }
            Wire::RoomV1 { topic, bootstrap } => return Ok(Self::Room { topic, bootstrap }),
            Wire::BroadcastV1 { peer, path } => (peer, path, None, None),
            Wire::BroadcastV2 {
                peer,
                path,
                relay,
                token,
            } => (peer, path, relay, token),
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
        Ok(Self::Broadcast(BroadcastTicket {
            peer,
            path,
            relay,
            token: token.map(Token::try_from).transpose()?,
        }))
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
    /// bootstrap peers than [`MAX_BOOTSTRAP`](Self::MAX_BOOTSTRAP) or a token
    /// longer than a verifier accepts, or spells its payload other than this
    /// build writes it.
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

    fn token(text: &str) -> Token {
        text.parse().expect("not empty")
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
        assert_eq!(parsed, Ticket::Broadcast(plain.clone()));
        let relayed = plain.clone().with_relay(id());
        assert_eq!(round_trip(&relayed), relayed);
        let with_token = relayed
            .clone()
            .with_token(token("a.signed.jwt"))
            .expect("a short token");
        let parsed = round_trip(&with_token);
        assert_eq!(parsed, with_token);
        assert_eq!(parsed.token().map(Token::as_str), Some("a.signed.jwt"));
        assert_eq!(parsed.relay(), relayed.relay());
        assert_eq!(with_token.without_token(), relayed);
    }

    /// A ticket without a relay and a token is written as the first broadcast version, and only so.
    #[test]
    fn a_plain_ticket_keeps_the_first_version() {
        let peer = id();
        let plain = ticket(peer, &format!("live/{peer}/cam"));
        let bytes = data_encoding::BASE32_NOPAD
            .decode(
                plain.to_string()[PREFIX.len()..]
                    .to_ascii_uppercase()
                    .as_bytes(),
            )
            .expect("base32");
        assert_eq!(bytes[0], 0, "BroadcastV1");
        let relayed = plain.clone().with_relay(id()).to_string();
        let bytes = data_encoding::BASE32_NOPAD
            .decode(relayed[PREFIX.len()..].to_ascii_uppercase().as_bytes())
            .expect("base32");
        assert_eq!(bytes[0], 2, "BroadcastV2");
        let respelled = Wire::BroadcastV2 {
            peer,
            path: vec![
                Segment::Name("live".into()),
                Segment::Publisher,
                Segment::Name("cam".into()),
            ],
            relay: None,
            token: None,
        };
        assert!(refused(&encode(&respelled), "canonical"));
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

        let with_token = |token| Wire::BroadcastV2 {
            peer,
            path: vec![Segment::Name("cam".into())],
            relay: None,
            token: Some(token),
        };
        let jwt = with_token(WireToken::Text("j".repeat(MAX_TEXT_TOKEN + 1)));
        assert!(refused(&encode(&jwt), "too long"));
        let chain = with_token(WireToken::RcanChain(vec![0; MAX_CHAIN_BYTES + 1]));
        assert!(refused(&encode(&chain), "too long"));
    }

    /// Building keeps to the token bounds parsing holds, so every ticket with a token that prints parses.
    #[test]
    fn a_ticket_with_a_token_that_builds_parses() {
        let peer = id();
        let at = || ticket(peer, &format!("live/{peer}/cam"));
        let jwt = at()
            .with_token(token(&"j".repeat(MAX_TEXT_TOKEN)))
            .expect("at the bound");
        assert_eq!(round_trip(&jwt), jwt);
        let err = at()
            .with_token(token(&"j".repeat(MAX_TEXT_TOKEN + 1)))
            .expect_err("a JWT past the bound");
        assert!(matches!(err, Error::InvalidTicket { .. }), "{err}");
        let chain = chain_token(&vec![0; MAX_CHAIN_BYTES + 1]);
        let err = at()
            .with_token(token(&chain))
            .expect_err("a chain past the bound");
        assert!(matches!(err, Error::InvalidTicket { .. }), "{err}");
    }

    /// A chain rides in its binary form, so its ticket is shorter than its token's base32 alone.
    #[test]
    fn a_chain_token_is_stored_in_its_binary_form() {
        let chain: Vec<u8> = (0..=255).cycle().take(600).collect();
        let chain_text = chain_token(&chain);
        let peer = id();
        let with_chain = ticket(peer, &format!("live/{peer}/cam"))
            .with_relay(id())
            .with_token(token(&chain_text))
            .expect("a short chain");
        let parsed = round_trip(&with_chain);
        assert_eq!(parsed.token().map(Token::as_str), Some(chain_text.as_str()));
        let text = with_chain.to_string();
        let token_in_base32 = data_encoding::BASE32_NOPAD.encode_len(chain_text.len());
        assert!(
            text.len() < token_in_base32,
            "{} bytes, the token alone in base32 takes {token_in_base32}",
            text.len()
        );
        // A token that only looks like a chain keeps its exact text.
        let upper = format!("rcan2:{}", chain_text[6..].to_ascii_uppercase());
        let kept = ticket(peer, "cam")
            .with_token(token(&upper))
            .expect("a short token");
        assert_eq!(round_trip(&kept), kept);
    }

    #[test]
    fn the_token_stays_out_of_debug() {
        let secret = "eyJhbGciOiJIUzI1NiJ9.secret.signature";
        let ticket = ticket(id(), "cam")
            .with_relay(id())
            .with_token(token(secret))
            .expect("a short token");
        let debug = format!("{ticket:?}");
        assert!(!debug.contains(secret), "{debug}");
        assert!(debug.contains("bytes"), "{debug}");
        let shared = ticket.without_token().to_string();
        let parsed: BroadcastTicket = shared.parse().expect("parse");
        assert!(parsed.token().is_none());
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
        let original = ticket(id(), "a/b").with_relay(id());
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
        _BroadcastV2,
        BroadcastV3 { peer: EndpointId, extra: String },
    }

    #[test]
    fn a_ticket_of_a_later_kind_asks_for_an_upgrade() {
        let text = encode(&Later::BroadcastV3 {
            peer: id(),
            extra: "a field this build does not know".to_owned(),
        });
        let err = text.parse::<Ticket>().expect_err("a later kind");
        assert!(matches!(err, Error::NewerTicket { kind: 3, .. }), "{err}");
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
            encode(&Wire::BroadcastV2 {
                peer,
                path: vec![Segment::Name("a".into())],
                relay: None,
                token: Some(WireToken::Text(String::new())),
            }),
        ] {
            let err = bad.parse::<BroadcastTicket>().expect_err(&bad);
            assert!(matches!(err, Error::InvalidTicket { .. }), "{bad}: {err}");
        }
    }

    #[test]
    fn serde_reads_the_string_form() {
        let original = ticket(id(), "cam").with_relay(id());
        let text = original.to_string();
        let back = BroadcastTicket::deserialize(IntoDeserializer::<ValueError>::into_deserializer(
            text.as_str(),
        ))
        .expect("deserialize");
        assert_eq!(back, original);
    }
}
