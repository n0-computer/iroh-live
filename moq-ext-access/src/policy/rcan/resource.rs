//! The resource capability form: verbs over byte ranges of resource names.
//!
//! A capability in this form names resources by key, such as `moq/live/alice/`,
//! and grants a set of verbs over each range of keys. It is stored as the
//! boundaries where the verbs change, in this byte layout:
//!
//! ```text
//! capability = version:u8 (= 1) || admin:u8 || varint(n) || n * boundary
//! boundary   = varint(len) || at[len] || verbs:u8
//! verbs      = read 1, list 2, write 4, destroy 8, use 16, configure 32, see Verbs
//! ```
//!
//! Varints are postcard's. A boundary says that from the key `at` up to the
//! next boundary, or to the end of the keyspace, the holder has `verbs`. The
//! text form of one grant is `verbs:resource`: a resource with a trailing `/`
//! is the subtree of keys starting with it, one without is that single key,
//! and `*` is every key. `read,write:moq/live/` is the boundaries
//! `(moq/live/, read|write)` and `(moq/live0, nothing)`.
//!
//! Decoding refuses another version, unknown bits, more than
//! [`MAX_BOUNDARIES`] boundaries, keys over [`MAX_KEY_LEN`] bytes, keys out of
//! order, two neighbours with the same verbs, and a leading boundary that
//! grants nothing, so every capability has one boundary list.
//!
//! A moq path `P` is the resource `<mount>/P/`.

use std::{cmp::Ordering, collections::BTreeMap, fmt};

use moq_net::{Prefix, Prefixes};
use serde::{Deserialize, Serialize};

/// The version of the byte layout this module reads and writes.
pub(crate) const VERSION: u8 = 1;

/// The most boundaries an encoded capability may carry.
pub(crate) const MAX_BOUNDARIES: usize = 64;

/// The longest key an encoded boundary may carry, in bytes.
pub(crate) const MAX_KEY_LEN: usize = 512;

/// Every admin bit the layout defines.
const ALL_ADMIN: u8 = (1 << 6) - 1;

bitflags::bitflags! {
    /// A set of the resource form's verbs, with the bit each sets in a boundary.
    ///
    /// A moq node acts on `read`, `write` and `use`. It still decodes and spells
    /// the others, so a chain that carries them round-trips and shows them.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
    pub(crate) struct Verbs: u8 {
        /// Reads a resource, which lets a moq holder subscribe.
        const READ = 1;
        /// Lists resources, which a moq node ignores.
        const LIST = 1 << 1;
        /// Writes a resource, which lets a moq holder publish.
        const WRITE = 1 << 2;
        /// Destroys a resource, which a moq node ignores.
        const DESTROY = 1 << 3;
        /// Has a service act with a resource, which with `read` lets a moq holder have a node pull.
        const USE = 1 << 4;
        /// Configures a resource, which a moq node ignores.
        const CONFIGURE = 1 << 5;
    }
}

impl fmt::Display for Verbs {
    /// Spells the set as the text form does: `all`, or the verbs joined by commas.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_all() {
            return f.write_str("all");
        }
        for (nth, (name, _)) in self.iter_names().enumerate() {
            if nth > 0 {
                f.write_str(",")?;
            }
            f.write_str(&name.to_ascii_lowercase())?;
        }
        Ok(())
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
    pub(crate) fn prefix(prefix: &[u8], verbs: Verbs) -> Self {
        let mut cap = Self::default();
        cap.grant_prefix(prefix, verbs);
        cap
    }

    /// Adds `verbs` over every key starting with `prefix`, on top of what the capability grants.
    pub(crate) fn grant_prefix(&mut self, prefix: &[u8], verbs: Verbs) {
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
                verbs: Verbs::empty(),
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
        let (mut left, mut right) = (Verbs::empty(), Verbs::empty());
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

    /// Returns the maximal key intervals where every verb of `mask` holds, with exclusive ends.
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
    /// An interval maps to `P` only if it starts at `<mount>/P/` and covers
    /// that whole subtree, or to every path if it covers `<mount>/`. Any other
    /// range maps to less than it covers, never to more.
    pub(crate) fn moq_prefixes(&self, mount: &str, mask: Verbs) -> Prefixes {
        self.intervals(mask)
            .iter()
            .filter_map(|(start, end)| moq_prefix(mount, start, end.as_deref()))
            .collect()
    }

    /// Returns each grant in the text form, with whether it names a moq path under `mount`.
    ///
    /// Each verb's maximal intervals are spelled once, so `read:moq/live/`
    /// with `read,write:moq/live/alice/` spells as `read:moq/live/` and
    /// `write:moq/live/alice/`.
    pub(crate) fn spell(&self, mount: &str) -> Vec<(String, bool)> {
        let mut grants: BTreeMap<(Vec<u8>, Option<Vec<u8>>), Verbs> = BTreeMap::new();
        for verb in Verbs::all().iter() {
            for interval in self.intervals(verb) {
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

/// Returns the first key after every key that starts with `prefix`, or `None` if none does.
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

/// Spells the keys from `from` up to `to` as a resource, or as a range if no resource fits.
fn spell_resource(from: &[u8], to: Option<&[u8]>) -> String {
    // A chain comes from anyone, so control characters never reach a terminal.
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

    /// Decodes these boundaries, canonical or not, without admin verbs.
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
        let mut cap = ResourceCap::prefix(b"kv/", Verbs::READ | Verbs::LIST);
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
        let cap = ResourceCap::prefix(b"moq/live/alice/", Verbs::READ | Verbs::WRITE);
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
        let mut team = ResourceCap::prefix(b"moq/live/", Verbs::READ);
        team.grant_prefix(b"moq/live/alice/", Verbs::READ | Verbs::WRITE);
        let camera = ResourceCap::prefix(b"moq/live/alice/cam/", Verbs::WRITE);
        let meet = team.meet(&camera);
        assert_eq!(
            meet,
            ResourceCap::prefix(b"moq/live/alice/cam/", Verbs::WRITE)
        );
        assert!(team.permits(&meet) && camera.permits(&meet));
        assert!(!camera.permits(&team));
        // A meet decodes as itself, so a link can carry it.
        assert_eq!(decode(&encode(&meet)), Some(meet));
        assert_eq!(team.meet(&ResourceCap::default()), ResourceCap::default());
    }

    #[test]
    fn a_grant_spells_as_the_text_form() {
        let mut cap = ResourceCap::prefix(b"moq/live/", Verbs::READ);
        cap.grant_prefix(b"moq/live/alice/", Verbs::READ | Verbs::WRITE);
        cap.grant_prefix(b"secret/app/", Verbs::READ | Verbs::LIST);
        assert_eq!(
            cap.spell("moq"),
            [
                ("read:moq/live/".to_owned(), true),
                ("write:moq/live/alice/".to_owned(), true),
                ("read,list:secret/app/".to_owned(), false),
            ]
        );
        assert_eq!(
            ResourceCap::prefix(b"", Verbs::all()).spell("moq"),
            [("all:*".to_owned(), true)]
        );
        let odd = decode_boundaries(&[(b"moq/a/", Verbs::READ.bits()), (b"moq/c/", 0)])
            .expect("canonical");
        assert_eq!(
            odd.spell("moq"),
            [("read:[moq/a/, moq/c/)".to_owned(), true)]
        );
    }

    /// Each verb keeps its bit of the shared layout and its name in the text form.
    #[test]
    fn verbs_keep_their_bits_and_text() {
        assert_eq!(Verbs::all().bits(), (1 << 6) - 1);
        assert_eq!(
            Verbs::all()
                .iter()
                .map(|verb| verb.bits())
                .collect::<Vec<_>>(),
            [1, 2, 4, 8, 16, 32]
        );
        assert_eq!(
            (Verbs::LIST | Verbs::DESTROY | Verbs::CONFIGURE).to_string(),
            "list,destroy,configure"
        );
        assert_eq!((Verbs::READ | Verbs::USE).to_string(), "read,use");
        assert_eq!(Verbs::all().to_string(), "all");
    }

    #[test]
    fn a_control_character_is_spelled_escaped() {
        let cap = ResourceCap::prefix(b"moq/a\x1b[2J/", Verbs::READ);
        assert_eq!(
            cap.spell("moq"),
            [("read:moq/a\\u{1b}[2J/".to_owned(), true)]
        );
    }

    #[test]
    fn a_subtree_under_the_mount_maps_to_its_prefix() {
        let prefixes = |cap: &ResourceCap, mask| cap.moq_prefixes("moq", mask);
        let mut cap = ResourceCap::prefix(b"moq/live/", Verbs::READ);
        cap.grant_prefix(b"moq/live/alice/", Verbs::READ | Verbs::WRITE);
        assert_eq!(prefixes(&cap, Verbs::READ), Prefixes::from(prefix("live")));
        assert_eq!(
            prefixes(&cap, Verbs::WRITE),
            Prefixes::from(prefix("live/alice"))
        );
        // The mount itself, and every key, are every path.
        assert_eq!(
            prefixes(&ResourceCap::prefix(b"moq/", Verbs::READ), Verbs::READ),
            Prefixes::all()
        );
        assert_eq!(
            prefixes(&ResourceCap::prefix(b"", Verbs::READ), Verbs::READ),
            Prefixes::all()
        );
        // Another mount grants nothing here.
        assert!(
            prefixes(
                &ResourceCap::prefix(b"moq-eu/live/", Verbs::READ),
                Verbs::READ
            )
            .is_empty()
        );
        assert_eq!(
            ResourceCap::prefix(b"moq-eu/live/", Verbs::READ).moq_prefixes("moq-eu", Verbs::READ),
            Prefixes::from(prefix("live"))
        );
    }

    /// A grant without the trailing slash names one key, which is no moq path.
    #[test]
    fn a_grant_without_the_trailing_slash_grants_nothing() {
        let cap = ResourceCap::prefix(b"moq/live/alice", Verbs::READ | Verbs::WRITE);
        assert!(cap.moq_prefixes("moq", Verbs::READ).is_empty());
        let single = decode_boundaries(&[
            (b"moq/live/alice", Verbs::READ.bits()),
            (b"moq/live/alice\0", 0),
        ])
        .expect("canonical");
        assert!(single.moq_prefixes("moq", Verbs::READ).is_empty());
        assert_eq!(
            single.spell("moq"),
            [("read:moq/live/alice".to_owned(), false)]
        );
        // Nor does a prefix `moq/live/alice` reach `moq/live/alicea/`.
        assert!(
            !ResourceCap::prefix(b"moq/live/alice/", Verbs::READ)
                .moq_prefixes("moq", Verbs::READ)
                .matches("live/alicea")
        );
    }

    /// A range that is no clean subtree maps to less than it covers, never to more.
    #[test]
    fn an_odd_range_maps_to_less() {
        let range = decode_boundaries(&[(b"moq/a/", Verbs::READ.bits()), (b"moq/c/", 0)])
            .expect("canonical");
        assert_eq!(
            range.moq_prefixes("moq", Verbs::READ),
            Prefixes::from(prefix("a"))
        );
        let partial = decode_boundaries(&[(b"moq/a/", Verbs::READ.bits()), (b"moq/a/m", 0)])
            .expect("canonical");
        assert!(partial.moq_prefixes("moq", Verbs::READ).is_empty());
        let before =
            decode_boundaries(&[(b"", Verbs::READ.bits()), (b"moq/b", 0)]).expect("canonical");
        assert!(before.moq_prefixes("moq", Verbs::READ).is_empty());
        let invalid = ResourceCap::prefix(b"moq/a//b/", Verbs::READ);
        assert!(invalid.moq_prefixes("moq", Verbs::READ).is_empty());
    }

    #[test]
    fn the_pull_verb_needs_read_too() {
        let mut cap = ResourceCap::prefix(b"moq/live/", Verbs::READ);
        cap.grant_prefix(b"moq/live/alice/", Verbs::READ | Verbs::USE);
        cap.grant_prefix(b"moq/other/", Verbs::USE);
        assert_eq!(
            cap.moq_prefixes("moq", Verbs::READ | Verbs::USE),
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
