//! The resource capability form: verbs over byte ranges of resource names.
//!
//! A capability in this form names resources by key, such as `moq/live/alice/`,
//! and grants a set of verbs over each range of keys. It is stored as the
//! boundaries where the verbs change, in this byte layout:
//!
//! ```text
//! capability = version:u8 (= 1) || admin:u8 || varint(n) || n * boundary
//! boundary   = varint(len) || at[len] || verbs:u8
//! verbs      = read 1, list 2, write 4, destroy 8, use 16, configure 32, see Verb
//! ```
//!
//! Varints are postcard's. A boundary says that from the key `at` up to the
//! next boundary, or to the end of the keyspace, the holder has `verbs`. The
//! text form of one grant is `verbs:resource`: a resource with a trailing `/`
//! is the subtree of keys starting with it, one without is that single key,
//! and `*` is every key. `read,write:moq/live/` is the boundaries
//! `(moq/live/, read|write)` and `(moq/live0, nothing)`.
//!
//! Decoding refuses another version, unknown verb or admin bits, more than
//! [`MAX_BOUNDARIES`] boundaries, keys over [`MAX_KEY_LEN`] bytes, keys out of
//! order, two neighbours with the same verbs, and a first boundary that grants
//! nothing, so every capability has exactly one encoding.
//!
//! A moq path `P` is the resource `<mount>/P/`: `read` lets the holder
//! subscribe under `P`, `write` publish under it, and `use` together with
//! `read` have a node pull a ticket under it. The admin byte and the other
//! verbs mean nothing to a moq node.

use std::{
    cmp::Ordering,
    collections::BTreeMap,
    fmt,
    ops::{BitAnd, BitOr},
    str::FromStr,
};

use moq_net::{Prefix, Prefixes};
use serde::{Deserialize, Serialize};
use strum::{Display, EnumIter, EnumString, IntoEnumIterator};

/// The version of the byte layout this module reads and writes.
pub(crate) const VERSION: u8 = 1;

/// The most boundaries an encoded capability may carry.
pub(crate) const MAX_BOUNDARIES: usize = 64;

/// The longest key an encoded boundary may carry, in bytes.
pub(crate) const MAX_KEY_LEN: usize = 512;

/// Every admin bit the layout defines.
const ALL_ADMIN: u8 = (1 << 6) - 1;

/// A verb of the resource form, with the bit it sets in a boundary.
///
/// A moq node acts on `read`, `write` and `use`. It still decodes and spells
/// the others, so a chain that carries them round-trips and shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, Display, EnumString)]
#[strum(serialize_all = "lowercase")]
#[repr(u8)]
pub(crate) enum Verb {
    /// Reads a resource, which lets a moq holder subscribe.
    Read = 1,
    /// Lists resources, which a moq node ignores.
    List = 1 << 1,
    /// Writes a resource, which lets a moq holder publish.
    Write = 1 << 2,
    /// Destroys a resource, which a moq node ignores.
    Destroy = 1 << 3,
    /// Has a service act with a resource, which with `read` lets a moq holder have a node pull.
    Use = 1 << 4,
    /// Configures a resource, which a moq node ignores.
    Configure = 1 << 5,
}

/// A set of [`Verb`]s, stored as their bits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Verbs(u8);

impl Verbs {
    /// Every verb the layout defines.
    const ALL: Self = Self((1 << 6) - 1);

    /// Returns the set with these bits, or `None` if a bit names no verb.
    fn from_bits(bits: u8) -> Option<Self> {
        (bits & !Self::ALL.0 == 0).then_some(Self(bits))
    }

    /// Returns the bits of the set, as a boundary stores them.
    pub(crate) fn bits(self) -> u8 {
        self.0
    }

    /// Reports whether the set holds every verb of `other`.
    pub(crate) fn contains(self, other: impl Into<Self>) -> bool {
        let other = other.into();
        self.0 & other.0 == other.0
    }

    /// Adds `verb` to the set.
    pub(crate) fn insert(&mut self, verb: Verb) {
        self.0 |= verb as u8;
    }

    /// Reports whether the set holds no verb.
    fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns the verbs of the set, in the order of their bits.
    pub(crate) fn iter(self) -> impl Iterator<Item = Verb> {
        Verb::iter().filter(move |verb| self.contains(*verb))
    }
}

impl From<Verb> for Verbs {
    fn from(verb: Verb) -> Self {
        Self(verb as u8)
    }
}

impl<T: Into<Self>> BitOr<T> for Verbs {
    type Output = Self;

    fn bitor(self, other: T) -> Self {
        Self(self.0 | other.into().0)
    }
}

impl<T: Into<Verbs>> BitOr<T> for Verb {
    type Output = Verbs;

    fn bitor(self, other: T) -> Verbs {
        Verbs::from(self) | other
    }
}

impl BitAnd for Verbs {
    type Output = Self;

    fn bitand(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

impl fmt::Display for Verbs {
    /// Spells the set as the text form does: `all`, or the verbs joined by commas.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Self::ALL {
            return f.write_str("all");
        }
        for (nth, verb) in self.iter().enumerate() {
            if nth > 0 {
                f.write_str(",")?;
            }
            write!(f, "{verb}")?;
        }
        Ok(())
    }
}

impl FromStr for Verbs {
    type Err = strum::ParseError;

    /// Parses the text form: `all`, or verbs joined by commas.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text == "all" {
            return Ok(Self::ALL);
        }
        text.split(',')
            .try_fold(Self::default(), |mut verbs, name| {
                verbs.insert(name.parse()?);
                Ok(verbs)
            })
    }
}

/// A capability in the resource form, always canonical.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "Wire", try_from = "Wire")]
pub(crate) struct ResourceCap {
    /// The admin verbs, which a moq node ignores.
    admin: u8,
    /// Where the verbs change, strictly increasing, with no two neighbours alike.
    boundaries: Vec<Boundary>,
}

/// A key and the verbs that hold from it up to the next boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Boundary {
    at: Vec<u8>,
    verbs: Verbs,
}

/// The byte layout of a [`ResourceCap`], as postcard writes a tuple struct.
#[derive(Serialize, Deserialize)]
struct Wire(u8, u8, Vec<(Vec<u8>, u8)>);

impl From<ResourceCap> for Wire {
    fn from(cap: ResourceCap) -> Self {
        let boundaries = cap
            .boundaries
            .into_iter()
            .map(|boundary| (boundary.at, boundary.verbs.bits()))
            .collect();
        Self(VERSION, cap.admin, boundaries)
    }
}

impl TryFrom<Wire> for ResourceCap {
    type Error = &'static str;

    fn try_from(Wire(version, admin, boundaries): Wire) -> Result<Self, Self::Error> {
        if version != VERSION {
            return Err("unsupported capability version");
        }
        if admin & !ALL_ADMIN != 0 {
            return Err("unknown admin verb bit");
        }
        if boundaries.len() > MAX_BOUNDARIES {
            return Err("too many boundaries");
        }
        let mut checked: Vec<Boundary> = Vec::with_capacity(boundaries.len());
        for (at, verbs) in boundaries {
            if at.len() > MAX_KEY_LEN {
                return Err("boundary key too long");
            }
            let verbs = Verbs::from_bits(verbs).ok_or("unknown verb bit")?;
            match checked.last() {
                None if verbs.is_empty() => return Err("leading boundary grants nothing"),
                Some(before) if at <= before.at => {
                    return Err("boundaries are not strictly increasing");
                }
                Some(before) if before.verbs == verbs => {
                    return Err("adjacent boundaries share their verbs");
                }
                _ => {}
            }
            checked.push(Boundary { at, verbs });
        }
        Ok(Self {
            admin,
            boundaries: checked,
        })
    }
}

impl rcan::Capability for ResourceCap {
    fn permits(&self, other: &Self) -> bool {
        Self::permits(self, other)
    }
}

impl ResourceCap {
    /// Returns a capability that grants `verbs` over every key starting with `prefix`.
    ///
    /// The empty prefix is every key.
    #[cfg(test)]
    pub(crate) fn prefix(prefix: &[u8], verbs: impl Into<Verbs>) -> Self {
        let mut cap = Self::default();
        cap.grant_prefix(prefix, verbs);
        cap
    }

    /// Adds `verbs` over every key starting with `prefix`, on top of what the capability grants.
    pub(crate) fn grant_prefix(&mut self, prefix: &[u8], verbs: impl Into<Verbs>) {
        let verbs = verbs.into();
        if verbs.is_empty() {
            return;
        }
        let mut mask = vec![Boundary {
            at: prefix.to_vec(),
            verbs,
        }];
        if let Some(end) = successor(prefix) {
            mask.push(Boundary {
                at: end,
                verbs: Verbs::default(),
            });
        }
        *self = self.join(&Self {
            admin: 0,
            boundaries: mask,
        });
    }

    /// Reports whether this capability grants everything `other` does.
    pub(crate) fn permits(&self, other: &Self) -> bool {
        self.admin & other.admin == other.admin
            && self.zip(other).all(|(_, have, need)| have.contains(need))
    }

    /// Returns what both this capability and `other` grant.
    pub(crate) fn meet(&self, other: &Self) -> Self {
        Self {
            admin: self.admin & other.admin,
            boundaries: canonical(self.zip(other).map(|(at, a, b)| (at, a & b))),
        }
    }

    /// Returns what either this capability or `other` grants.
    fn join(&self, other: &Self) -> Self {
        Self {
            admin: self.admin | other.admin,
            boundaries: canonical(self.zip(other).map(|(at, a, b)| (at, a | b))),
        }
    }

    /// Walks the boundaries of both sides in key order, with the verbs each side has from there.
    fn zip<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = (Vec<u8>, Verbs, Verbs)> + 'a {
        let (a, b) = (&self.boundaries, &other.boundaries);
        let (mut i, mut j) = (0, 0);
        let (mut left, mut right) = (Verbs::default(), Verbs::default());
        std::iter::from_fn(move || {
            let at = match (a.get(i), b.get(j)) {
                (None, None) => return None,
                (Some(x), None) => {
                    left = x.verbs;
                    i += 1;
                    x.at.clone()
                }
                (None, Some(y)) => {
                    right = y.verbs;
                    j += 1;
                    y.at.clone()
                }
                (Some(x), Some(y)) => match x.at.cmp(&y.at) {
                    Ordering::Less => {
                        left = x.verbs;
                        i += 1;
                        x.at.clone()
                    }
                    Ordering::Greater => {
                        right = y.verbs;
                        j += 1;
                        y.at.clone()
                    }
                    Ordering::Equal => {
                        left = x.verbs;
                        right = y.verbs;
                        i += 1;
                        j += 1;
                        x.at.clone()
                    }
                },
            };
            Some((at, left, right))
        })
    }

    /// Returns the maximal key intervals where every verb of `mask` holds.
    ///
    /// Each is a start key and an exclusive end, `None` for the end of the keyspace.
    fn intervals(&self, mask: Verbs) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        let mut out = Vec::new();
        let mut start: Option<&[u8]> = None;
        for boundary in &self.boundaries {
            let holds = boundary.verbs.contains(mask);
            match (start, holds) {
                (None, true) => start = Some(&boundary.at),
                (Some(from), false) => {
                    out.push((from.to_vec(), Some(boundary.at.clone())));
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(from) = start {
            out.push((from.to_vec(), None));
        }
        out
    }

    /// Returns the moq prefixes under `mount` where every verb of `mask` holds.
    ///
    /// A key interval that holds all of `<mount>/` grants every path. One
    /// that starts at `<mount>/P/` and holds all of it grants the prefix `P`.
    /// Any other interval grants nothing, so a range that is no clean subtree
    /// maps to less than it covers, never to more.
    pub(crate) fn moq_prefixes(&self, mount: &str, mask: impl Into<Verbs>) -> Prefixes {
        self.intervals(mask.into())
            .iter()
            .filter_map(|(start, end)| moq_prefix(mount, start, end.as_deref()))
            .collect()
    }

    /// Returns each grant in the text form, such as `read,write:moq/live/`.
    ///
    /// Each verb's maximal key intervals are spelled once, and intervals that
    /// several verbs share are joined, so `read:moq/live/` together with
    /// `read,write:moq/live/alice/` spells as `read:moq/live/` and
    /// `write:moq/live/alice/`, which grant the same. Each grant comes with
    /// whether it names a moq path under `mount`. One that does not, such as
    /// a grant over another mount or over a single key without a trailing
    /// `/`, grants nothing on a moq node.
    pub(crate) fn spell(&self, mount: &str) -> Vec<(String, bool)> {
        let mut grants: BTreeMap<(Vec<u8>, Option<Vec<u8>>), Verbs> = BTreeMap::new();
        for verb in Verb::iter() {
            for interval in self.intervals(verb.into()) {
                grants.entry(interval).or_default().insert(verb);
            }
        }
        grants
            .into_iter()
            .map(|((start, end), verbs)| {
                let text = format!("{verbs}:{}", spell_resource(&start, end.as_deref()));
                (text, moq_prefix(mount, &start, end.as_deref()).is_some())
            })
            .collect()
    }
}

/// Returns the canonical boundaries for `values`, whose keys strictly increase.
fn canonical(values: impl Iterator<Item = (Vec<u8>, Verbs)>) -> Vec<Boundary> {
    let mut out: Vec<Boundary> = Vec::new();
    for (at, verbs) in values {
        match out.last() {
            None if verbs.is_empty() => continue,
            Some(previous) if previous.verbs == verbs => continue,
            _ => out.push(Boundary { at, verbs }),
        }
    }
    out
}

/// Returns the first key after every key that starts with `prefix`.
///
/// Increments the last byte below `0xFF` and drops the `0xFF`s after it.
/// Returns `None` when no key follows them all, for an empty prefix or one of
/// `0xFF`s only.
fn successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut out = prefix.to_vec();
    while let Some(last) = out.last_mut() {
        if *last == u8::MAX {
            out.pop();
        } else {
            *last += 1;
            return Some(out);
        }
    }
    None
}

/// Returns the resource key of the moq prefix `prefix` under `mount`: `<mount>/P/`, or `<mount>/`.
pub(crate) fn moq_resource(mount: &str, prefix: &Prefix) -> Vec<u8> {
    match prefix.as_str() {
        "" => format!("{mount}/").into_bytes(),
        path => format!("{mount}/{path}/").into_bytes(),
    }
}

/// Returns the moq prefix the keys from `start` up to `end` grant under `mount`, if any.
///
/// See [`ResourceCap::moq_prefixes`].
fn moq_prefix(mount: &str, start: &[u8], end: Option<&[u8]>) -> Option<Prefix> {
    // The interval holds the whole subtree of `key` if it starts at or
    // before `key` and ends at or after the key that follows the subtree.
    let holds_subtree = |key: &[u8]| {
        start <= key
            && match (end, successor(key)) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(end), Some(after)) => end >= after.as_slice(),
            }
    };
    let root = format!("{mount}/");
    if holds_subtree(root.as_bytes()) {
        return Some(Prefix::all());
    }
    let path = start.strip_prefix(root.as_bytes())?.strip_suffix(b"/")?;
    let prefix: Prefix = std::str::from_utf8(path).ok()?.parse().ok()?;
    (!prefix.is_empty() && holds_subtree(start)).then_some(prefix)
}

/// Spells the keys from `from` up to `to` as a resource, or as a range when no resource names exactly them.
fn spell_resource(from: &[u8], to: Option<&[u8]>) -> String {
    // A chain comes from anyone, so a control character is escaped rather
    // than reaching a terminal.
    let text = |bytes: &[u8]| {
        let mut out = String::new();
        for c in String::from_utf8_lossy(bytes).chars() {
            if c.is_control() {
                out.extend(c.escape_default());
            } else {
                out.push(c);
            }
        }
        out
    };
    match to {
        None if from.is_empty() => "*".to_owned(),
        Some(to) if to.strip_suffix(&[0]) == Some(from) => text(from),
        Some(to) if from.ends_with(b"/") && successor(from).as_deref() == Some(to) => text(from),
        Some(to) => format!("[{}, {})", text(from), text(to)),
        None => format!("[{}, )", text(from)),
    }
}

#[cfg(test)]
mod tests {
    use rcan::CapabilityEncoding;

    use super::*;

    /// Writes `n` as a postcard varint.
    fn varint(n: u64, out: &mut Vec<u8>) {
        out.extend_from_slice(&postcard::to_stdvec(&n).expect("a varint"));
    }

    /// Returns the encoding of a capability with these fields, canonical or not.
    fn wire(version: u8, admin: u8, boundaries: &[(&[u8], u8)]) -> Vec<u8> {
        let mut out = vec![version, admin];
        varint(boundaries.len() as u64, &mut out);
        for (at, verbs) in boundaries {
            varint(at.len() as u64, &mut out);
            out.extend_from_slice(at);
            out.push(*verbs);
        }
        out
    }

    /// Decodes `bytes` as rcan does, refusing trailing bytes.
    fn decode(bytes: &[u8]) -> Option<ResourceCap> {
        ResourceCap::decode(bytes).ok()
    }

    /// Decodes the canonical-or-not boundaries at version 1 without admin verbs.
    fn decode_boundaries(boundaries: &[(&[u8], u8)]) -> Option<ResourceCap> {
        decode(&wire(VERSION, 0, boundaries))
    }

    /// Returns the encoding of `cap`, as a link stores it.
    fn encode(cap: &ResourceCap) -> Vec<u8> {
        let mut out = Vec::new();
        cap.encode_into(&mut out);
        out
    }

    /// The layout is the shared one: version, admin, then each boundary's key and verbs.
    #[test]
    fn golden_layout() {
        let mut cap = ResourceCap::prefix(b"kv/", Verb::Read | Verb::List);
        cap.admin = 0x01;
        let bytes = encode(&cap);
        assert_eq!(
            bytes,
            [
                1, 0x01, 2, 3, b'k', b'v', b'/', 0x03, 3, b'k', b'v', b'0', 0x00
            ]
        );
        assert_eq!(bytes, wire(VERSION, 0x01, &[(b"kv/", 0x03), (b"kv0", 0)]));
        assert_eq!(decode(&bytes), Some(cap));
    }

    /// A moq grant of `read,write:moq/live/alice/` has the bytes another tool writes for it.
    #[test]
    fn golden_moq_grant() {
        let cap = ResourceCap::prefix(b"moq/live/alice/", Verb::Read | Verb::Write);
        let mut expected = vec![1, 0, 2, 15];
        expected.extend_from_slice(b"moq/live/alice/");
        expected.extend_from_slice(&[0x05, 15]);
        expected.extend_from_slice(b"moq/live/alice0");
        expected.push(0);
        assert_eq!(encode(&cap), expected);
    }

    #[test]
    fn accepts_canonical() {
        assert_eq!(decode_boundaries(&[]), Some(ResourceCap::default()));
        assert!(decode_boundaries(&[(b"q/", 2), (b"q0", 0)]).is_some());
        assert!(decode_boundaries(&[(b"", 1), (b"app/", 0x3F), (b"app0", 1)]).is_some());
    }

    #[test]
    fn rejects_another_version() {
        assert!(decode(&wire(VERSION + 1, 0, &[(b"a", 1)])).is_none());
        assert!(decode(&wire(0, 0, &[(b"a", 1)])).is_none());
    }

    #[test]
    fn rejects_unknown_bits() {
        assert!(decode(&wire(VERSION, ALL_ADMIN, &[])).is_some());
        assert!(decode(&wire(VERSION, 1 << 6, &[])).is_none());
        assert!(decode_boundaries(&[(b"a", 1 << 6)]).is_none());
        assert!(decode_boundaries(&[(b"a", u8::MAX)]).is_none());
    }

    #[test]
    fn enforces_the_bounds() {
        let alternating = |n: usize| -> Vec<(Vec<u8>, u8)> {
            (0..n)
                .map(|i| {
                    let key = u16::try_from(i).expect("small").to_be_bytes().to_vec();
                    (key, if i % 2 == 0 { 1 } else { 2 })
                })
                .collect()
        };
        let borrowed = |owned: &[(Vec<u8>, u8)]| -> Vec<u8> {
            let refs: Vec<(&[u8], u8)> = owned.iter().map(|(at, v)| (at.as_slice(), *v)).collect();
            wire(VERSION, 0, &refs)
        };
        assert!(decode(&borrowed(&alternating(MAX_BOUNDARIES))).is_some());
        assert!(decode(&borrowed(&alternating(MAX_BOUNDARIES + 1))).is_none());
        assert!(decode_boundaries(&[(&[b'a'; MAX_KEY_LEN], 1)]).is_some());
        assert!(decode_boundaries(&[(&[b'a'; MAX_KEY_LEN + 1], 1)]).is_none());
    }

    #[test]
    fn rejects_non_canonical_boundaries() {
        // Out of order, and equal keys.
        assert!(decode_boundaries(&[(b"z", 3), (b"a", 1)]).is_none());
        assert!(decode_boundaries(&[(b"a", 1), (b"a", 2)]).is_none());
        // Two neighbours with the same verbs.
        assert!(decode_boundaries(&[(b"a", 1), (b"b", 1)]).is_none());
        // A first boundary that grants nothing.
        assert!(decode_boundaries(&[(b"a", 0), (b"b", 3)]).is_none());
    }

    #[test]
    fn rejects_trailing_bytes_and_truncation() {
        let mut bytes = wire(VERSION, 0, &[(b"a", 1)]);
        assert!(decode(&bytes[..bytes.len() - 1]).is_none());
        bytes.push(0);
        assert!(decode(&bytes).is_none());
    }

    #[test]
    fn a_meet_grants_what_both_grant() {
        let mut team = ResourceCap::prefix(b"moq/live/", Verb::Read);
        team.grant_prefix(b"moq/live/alice/", Verb::Read | Verb::Write);
        let camera = ResourceCap::prefix(b"moq/live/alice/cam/", Verb::Write);
        let meet = team.meet(&camera);
        assert_eq!(
            meet,
            ResourceCap::prefix(b"moq/live/alice/cam/", Verb::Write)
        );
        assert!(team.permits(&meet) && camera.permits(&meet));
        assert!(!camera.permits(&team));
        // A meet decodes as itself, so a link can carry it.
        assert_eq!(decode(&encode(&meet)), Some(meet));
        assert_eq!(team.meet(&ResourceCap::default()), ResourceCap::default());
    }

    #[test]
    fn a_grant_spells_as_the_text_form() {
        let mut cap = ResourceCap::prefix(b"moq/live/", Verb::Read);
        cap.grant_prefix(b"moq/live/alice/", Verb::Read | Verb::Write);
        cap.grant_prefix(b"secret/app/", Verb::Read | Verb::List);
        assert_eq!(
            cap.spell("moq"),
            [
                ("read:moq/live/".to_owned(), true),
                ("write:moq/live/alice/".to_owned(), true),
                ("read,list:secret/app/".to_owned(), false),
            ]
        );
        assert_eq!(
            ResourceCap::prefix(b"", Verbs::ALL).spell("moq"),
            [("all:*".to_owned(), true)]
        );
        let odd =
            decode_boundaries(&[(b"moq/a/", Verb::Read as u8), (b"moq/c/", 0)]).expect("canonical");
        assert_eq!(
            odd.spell("moq"),
            [("read:[moq/a/, moq/c/)".to_owned(), true)]
        );
    }

    /// Each verb keeps its bit of the shared layout, and a set spells and parses as the text form.
    #[test]
    fn verbs_keep_their_bits_and_text() {
        let bits: Vec<(String, u8)> = Verb::iter()
            .map(|verb| (verb.to_string(), verb as u8))
            .collect();
        let expected = [
            ("read", 1),
            ("list", 2),
            ("write", 4),
            ("destroy", 8),
            ("use", 16),
            ("configure", 32),
        ]
        .map(|(name, bit)| (name.to_owned(), bit));
        assert_eq!(bits, expected);
        let set = Verb::Read | Verb::Use;
        assert_eq!(set.to_string(), "read,use");
        assert_eq!("read,use".parse::<Verbs>().ok(), Some(set));
        assert_eq!("all".parse::<Verbs>().ok(), Some(Verbs::ALL));
        assert_eq!(Verbs::ALL.to_string(), "all");
        assert!("read,own".parse::<Verbs>().is_err());
        assert!(set.contains(Verb::Use) && !set.contains(Verb::Read | Verb::Write));
        assert_eq!(set.iter().collect::<Vec<_>>(), [Verb::Read, Verb::Use]);
    }

    /// A control character in a resource is spelled escaped.
    #[test]
    fn a_control_character_is_spelled_escaped() {
        let cap = ResourceCap::prefix(b"moq/a\x1b[2J/", Verb::Read);
        assert_eq!(
            cap.spell("moq"),
            [("read:moq/a\\u{1b}[2J/".to_owned(), true)]
        );
    }

    #[test]
    fn a_subtree_under_the_mount_maps_to_its_prefix() {
        let prefixes = |cap: &ResourceCap, mask| cap.moq_prefixes("moq", mask);
        let mut cap = ResourceCap::prefix(b"moq/live/", Verb::Read);
        cap.grant_prefix(b"moq/live/alice/", Verb::Read | Verb::Write);
        assert_eq!(prefixes(&cap, Verb::Read), Prefixes::from(prefix("live")));
        assert_eq!(
            prefixes(&cap, Verb::Write),
            Prefixes::from(prefix("live/alice"))
        );
        // The mount itself, and every key, are every path.
        assert_eq!(
            prefixes(&ResourceCap::prefix(b"moq/", Verb::Read), Verb::Read),
            Prefixes::all()
        );
        assert_eq!(
            prefixes(&ResourceCap::prefix(b"", Verb::Read), Verb::Read),
            Prefixes::all()
        );
        // Another mount grants nothing here.
        assert!(
            prefixes(
                &ResourceCap::prefix(b"moq-eu/live/", Verb::Read),
                Verb::Read
            )
            .is_empty()
        );
        assert_eq!(
            ResourceCap::prefix(b"moq-eu/live/", Verb::Read).moq_prefixes("moq-eu", Verb::Read),
            Prefixes::from(prefix("live"))
        );
    }

    /// A grant without the trailing slash names one key, which is no moq path.
    #[test]
    fn a_grant_without_the_trailing_slash_grants_nothing() {
        let cap = ResourceCap::prefix(b"moq/live/alice", Verb::Read | Verb::Write);
        assert!(cap.moq_prefixes("moq", Verb::Read).is_empty());
        let single = decode_boundaries(&[
            (b"moq/live/alice", Verb::Read as u8),
            (b"moq/live/alice\0", 0),
        ])
        .expect("canonical");
        assert!(single.moq_prefixes("moq", Verb::Read).is_empty());
        assert_eq!(
            single.spell("moq"),
            [("read:moq/live/alice".to_owned(), false)]
        );
        // Nor does a prefix `moq/live/alice` reach `moq/live/alicea/`.
        assert!(
            !ResourceCap::prefix(b"moq/live/alice/", Verb::Read)
                .moq_prefixes("moq", Verb::Read)
                .matches("live/alicea")
        );
    }

    /// A range that is no clean subtree maps to less than it covers, never to more.
    #[test]
    fn an_odd_range_maps_to_less() {
        let range =
            decode_boundaries(&[(b"moq/a/", Verb::Read as u8), (b"moq/c/", 0)]).expect("canonical");
        assert_eq!(
            range.moq_prefixes("moq", Verb::Read),
            Prefixes::from(prefix("a"))
        );
        let partial = decode_boundaries(&[(b"moq/a/", Verb::Read as u8), (b"moq/a/m", 0)])
            .expect("canonical");
        assert!(partial.moq_prefixes("moq", Verb::Read).is_empty());
        let before =
            decode_boundaries(&[(b"", Verb::Read as u8), (b"moq/b", 0)]).expect("canonical");
        assert!(before.moq_prefixes("moq", Verb::Read).is_empty());
        let invalid = ResourceCap::prefix(b"moq/a//b/", Verb::Read);
        assert!(invalid.moq_prefixes("moq", Verb::Read).is_empty());
    }

    /// Pulls need `read` and `use` together.
    #[test]
    fn the_pull_verb_needs_read_too() {
        let mut cap = ResourceCap::prefix(b"moq/live/", Verb::Read);
        cap.grant_prefix(b"moq/live/alice/", Verb::Read | Verb::Use);
        cap.grant_prefix(b"moq/other/", Verb::Use);
        assert_eq!(
            cap.moq_prefixes("moq", Verb::Read | Verb::Use),
            Prefixes::from(prefix("live/alice"))
        );
    }

    #[test]
    fn a_resource_is_the_mount_and_the_path_with_a_slash() {
        assert_eq!(moq_resource("moq", &Prefix::all()), b"moq/");
        assert_eq!(moq_resource("moq", &prefix("live/a")), b"moq/live/a/");
    }

    /// Parses `text`, which must be a valid prefix.
    fn prefix(text: &str) -> Prefix {
        text.parse().expect("a prefix")
    }
}
