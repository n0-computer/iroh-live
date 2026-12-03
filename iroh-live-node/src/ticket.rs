//! Tickets that name a broadcast by its publisher and its path.
//!
//! A ticket holds no socket addresses. Subscribers look them up from the
//! endpoint id over pkarr and mDNS, which keeps the ticket short enough for a
//! QR code on a small screen.

use std::{fmt, hash::Hash, str::FromStr};

use iroh::EndpointId;
use moq_net::{Path, auth::Token};
use n0_error::e;
use serde::{Deserialize, Serialize};

use crate::{Error, publish::check_path};

/// The prefix of a ticket string.
///
/// It stays the same across ticket formats: the payload names its own version.
const PREFIX: &str = "irl:";

/// A publisher's endpoint id and the path of one of its broadcasts.
///
/// A ticket may also name a media relay to watch through, and a token the
/// viewer presents there. [`Node::subscribe_ticket`](crate::Node::subscribe_ticket)
/// then reads the broadcast from that relay instead of dialing the publisher.
///
/// The string form is `irl:` and the lowercase, unpadded base32 of a
/// versioned binary payload. Parsing accepts either case, so a QR code may
/// carry it in uppercase. A ticket of a format this build does not know fails
/// with [`Error::NewerTicket`]. Serde uses the string form.
///
/// The string holds the token, since that is what a viewer needs. `Debug`
/// shows only the token's length, and [`without_token`](Self::without_token)
/// returns a ticket to log or to show in a browser link.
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
///     .with_token("a.signed.jwt".parse()?);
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
    /// The most bytes a ticket string may have.
    ///
    /// An rcan chain of the most links a relay accepts fits.
    pub const MAX_LEN: usize = 64 * 1024;

    /// Creates a ticket for the broadcast at `path` of `peer`.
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

    /// Returns this ticket with `token` for the viewer to present to the ticket's relay.
    ///
    /// The token is a JWT or an rcan chain. A ticket without a relay keeps
    /// it, but a viewer presents it nowhere.
    #[must_use]
    pub fn with_token(mut self, token: Token) -> Self {
        self.token = Some(token);
        self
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

/// The binary payload of a ticket string, one variant per format.
///
/// postcard writes the variant's index first, so a decoder reads the format
/// before anything else. New formats are new variants at the end.
#[derive(Serialize, Deserialize)]
enum Wire {
    V1(WireV1),
}

/// The number of formats this build reads.
const FORMATS: u32 = 1;

/// The first ticket format.
#[derive(Serialize, Deserialize)]
struct WireV1 {
    peer: EndpointId,
    path: Vec<Segment>,
    relay: Option<EndpointId>,
    token: Option<String>,
}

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
        Self::V1(WireV1 {
            peer: ticket.peer,
            path,
            relay: ticket.relay,
            token: ticket.token.as_ref().map(|token| token.as_str().to_owned()),
        })
    }
}

impl TryFrom<Wire> for BroadcastTicket {
    type Error = Error;

    fn try_from(wire: Wire) -> Result<Self, Self::Error> {
        let Wire::V1(wire) = wire;
        let own = wire.peer.to_string();
        let mut segments = Vec::with_capacity(wire.path.len());
        for segment in &wire.path {
            match segment {
                Segment::Publisher => segments.push(own.as_str()),
                Segment::Name(name) if name.is_empty() => {
                    return Err(invalid("empty path segment"));
                }
                Segment::Name(name) if name.contains('/') => {
                    return Err(invalid("a path segment holds a slash"));
                }
                Segment::Name(name) => segments.push(name.as_str()),
            }
        }
        let path = Path::new(&segments.join("/")).map_err(|_| invalid("invalid path"))?;
        check_path(&path).map_err(|_| invalid("invalid path"))?;
        let token = wire
            .token
            .map(|token| token.parse::<Token>())
            .transpose()
            .map_err(|_| invalid("empty token"))?;
        Ok(Self {
            peer: wire.peer,
            path,
            relay: wire.relay,
            token,
        })
    }
}

/// Returns the [`Error::InvalidTicket`] for `reason`.
fn invalid(reason: &'static str) -> Error {
    e!(Error::InvalidTicket { reason })
}

impl fmt::Display for BroadcastTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes = postcard::to_stdvec(&Wire::from(self)).map_err(|_| fmt::Error)?;
        let encoded = data_encoding::BASE32_NOPAD
            .encode(&bytes)
            .to_ascii_lowercase();
        write!(f, "{PREFIX}{encoded}")
    }
}

impl FromStr for BroadcastTicket {
    type Err = Error;

    /// Parses the string form, in either case.
    ///
    /// Fails with [`Error::NewerTicket`] for a ticket of a format this build
    /// does not know, and with [`Error::InvalidTicket`] if the string is no
    /// ticket, is longer than [`MAX_LEN`](Self::MAX_LEN), or names an invalid
    /// path.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s.len() > Self::MAX_LEN {
            return Err(invalid("ticket is too long"));
        }
        let encoded = s
            .get(..PREFIX.len())
            .filter(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
            .map(|_| &s[PREFIX.len()..])
            .ok_or_else(|| invalid("missing irl: prefix"))?;
        let bytes = data_encoding::BASE32_NOPAD
            .decode(encoded.to_ascii_uppercase().as_bytes())
            .map_err(|_| invalid("not base32"))?;
        let (format, _) =
            postcard::take_from_bytes::<u32>(&bytes).map_err(|_| invalid("empty payload"))?;
        if format >= FORMATS {
            return Err(e!(Error::NewerTicket {
                version: format + 1
            }));
        }
        let (wire, rest) =
            postcard::take_from_bytes::<Wire>(&bytes).map_err(|_| invalid("malformed payload"))?;
        if !rest.is_empty() {
            return Err(invalid("trailing bytes"));
        }
        Self::try_from(wire)
    }
}

impl Serialize for BroadcastTicket {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for BroadcastTicket {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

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

    #[test]
    fn a_ticket_round_trips() {
        let peer = id();
        let plain = ticket(peer, &format!("live/{peer}/studio"));
        assert_eq!(round_trip(&plain), plain);
        let relayed = plain.clone().with_relay(id());
        assert_eq!(round_trip(&relayed), relayed);
        let with_token = relayed.clone().with_token(token("a.signed.jwt"));
        let parsed = round_trip(&with_token);
        assert_eq!(parsed, with_token);
        assert_eq!(parsed.token().map(Token::as_str), Some("a.signed.jwt"));
        assert_eq!(parsed.relay(), relayed.relay());
        assert_eq!(with_token.without_token(), relayed);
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
            vec!["s"; 31].join("/"),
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
    }

    #[test]
    fn the_token_stays_out_of_debug() {
        let secret = "eyJhbGciOiJIUzI1NiJ9.secret.signature";
        let ticket = ticket(id(), "cam")
            .with_relay(id())
            .with_token(token(secret));
        let debug = format!("{ticket:?}");
        assert!(!debug.contains(secret), "{debug}");
        assert!(debug.contains("bytes"), "{debug}");
        assert!(!ticket.without_token().to_string().is_empty());
        let shared = ticket.without_token().to_string();
        let parsed: BroadcastTicket = shared.parse().expect("parse");
        assert!(parsed.token().is_none());
    }

    /// Encodes `wire` as a ticket string.
    fn encode<T: Serialize>(wire: &T) -> String {
        let bytes = postcard::to_stdvec(wire).expect("encodes");
        format!("irl:{}", data_encoding::BASE32_NOPAD.encode(&bytes))
    }

    /// A later format, as a newer build would write it.
    #[derive(Serialize)]
    enum Later {
        _V1(WireV1),
        V2 { peer: EndpointId, extra: String },
    }

    #[test]
    fn a_ticket_of_a_later_format_asks_for_an_upgrade() {
        let text = encode(&Later::V2 {
            peer: id(),
            extra: "a field this build does not know".to_owned(),
        });
        let err = text.parse::<BroadcastTicket>().expect_err("a later format");
        assert!(
            matches!(err, Error::NewerTicket { version: 2, .. }),
            "{err}"
        );
        assert!(err.to_string().contains("newer iroh-live"), "{err}");
    }

    #[test]
    fn garbage_is_rejected() {
        let peer = id();
        let good = ticket(peer, "a/b").to_string();
        let empty_segment = WireV1 {
            peer,
            path: vec![Segment::Name("a".into()), Segment::Name(String::new())],
            relay: None,
            token: None,
        };
        let slash = WireV1 {
            peer,
            path: vec![Segment::Name("a/b".into())],
            relay: None,
            token: None,
        };
        let wildcard = WireV1 {
            peer,
            path: vec![Segment::Name("*".into())],
            relay: None,
            token: None,
        };
        let empty_token = WireV1 {
            peer,
            path: vec![Segment::Name("a".into())],
            relay: Some(peer),
            token: Some(String::new()),
        };
        for bad in [
            "not-a-ticket".to_string(),
            "irl:".to_string(),
            "irl:!!!".to_string(),
            "ilv1:abc/x".to_string(),
            format!("{good}aa"),
            good[..good.len() - 4].to_string(),
            encode(&Wire::V1(empty_segment)),
            encode(&Wire::V1(slash)),
            encode(&Wire::V1(wildcard)),
            encode(&Wire::V1(empty_token)),
            format!("irl:{}", "a".repeat(BroadcastTicket::MAX_LEN)),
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
