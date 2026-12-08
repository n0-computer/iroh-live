//! The resource capability form, read as what a moq node acts on.
//!
//! A capability in this form names resources by key, such as `moq/live/alice/`,
//! and grants a set of verbs over each range of keys. It is stored as the
//! boundaries where the verbs change, in this byte layout:
//!
//! ```text
//! capability = version:u8 (= 1) || admin:u8 || varint(n) || n * boundary
//! boundary   = varint(len) || at[len] || verbs:u8
//! verbs      = read 1, list 2, write 4, destroy 8, use 16, configure 32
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
//! A moq node acts on `read`, `write` and `use` over whole subtrees
//! `moq/P/`, the moq path `P` under [`MOUNT`]. It reads a capability as
//! those three sets of moq prefixes, and ignores the rest: the admin verbs,
//! the other verbs, other resources, and ranges that are no whole subtree. A
//! link keeps the bytes it was signed with, so a chain that carries the rest
//! still round-trips.

use moq_net::{Prefix, Prefixes};
use serde::{Deserialize, Serialize};

use super::{MOUNT, MoqCapability};

/// The version of the byte layout this module reads and writes.
pub(crate) const VERSION: u8 = 1;

/// The most boundaries an encoded capability may carry.
pub(crate) const MAX_BOUNDARIES: usize = 64;

/// The longest key an encoded boundary may carry, in bytes.
pub(crate) const MAX_KEY_LEN: usize = 512;

/// Every admin bit the layout defines.
const ALL_ADMIN: u8 = (1 << 6) - 1;

/// Every verb bit the layout defines.
const ALL_VERBS: u8 = (1 << 6) - 1;

/// The verb that lets a moq holder subscribe.
const READ: u8 = 1;

/// The verb that lets a moq holder publish.
const WRITE: u8 = 1 << 2;

/// The verb that, with [`READ`], lets a moq holder have a node pull.
const USE: u8 = 1 << 4;

/// A capability in the resource form, as the moq prefixes it grants.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "Wire", try_from = "Wire")]
pub(crate) struct ResourceCap(pub(crate) MoqCapability);

/// The byte layout of a [`ResourceCap`], as postcard writes a tuple struct.
#[derive(Serialize, Deserialize)]
struct Wire(u8, u8, Vec<(Vec<u8>, u8)>);

impl From<ResourceCap> for Wire {
    /// Writes the canonical boundaries of the capability's three verbs, without admin verbs.
    fn from(ResourceCap(cap): ResourceCap) -> Self {
        let grants = [
            (&cap.subscribe, READ),
            (&cap.publish, WRITE),
            (&cap.pull, USE),
        ];
        // The verbs change only where a granted subtree starts or ends.
        let mut keys: Vec<Vec<u8>> = grants
            .iter()
            .flat_map(|(prefixes, _)| prefixes.iter())
            .map(moq_resource)
            .flat_map(|start| successor(&start).into_iter().chain([start]))
            .collect();
        keys.sort();
        keys.dedup();
        let mut boundaries: Vec<(Vec<u8>, u8)> = Vec::new();
        for at in keys {
            let verbs = grants
                .iter()
                .filter(|(prefixes, _)| {
                    prefixes
                        .iter()
                        .any(|prefix| at.starts_with(&moq_resource(prefix)))
                })
                .fold(0, |verbs, (_, verb)| verbs | verb);
            match boundaries.last() {
                None if verbs == 0 => {}
                Some((_, previous)) if *previous == verbs => {}
                _ => boundaries.push((at, verbs)),
            }
        }
        Self(VERSION, 0, boundaries)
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
        let mut before: Option<&(Vec<u8>, u8)> = None;
        for boundary in &boundaries {
            let (at, verbs) = boundary;
            if at.len() > MAX_KEY_LEN {
                return Err("boundary key too long");
            }
            if verbs & !ALL_VERBS != 0 {
                return Err("unknown verb bit");
            }
            match before {
                None if *verbs == 0 => return Err("leading boundary grants nothing"),
                Some((previous, _)) if at <= previous => {
                    return Err("boundaries are not strictly increasing");
                }
                Some((_, previous)) if previous == verbs => {
                    return Err("adjacent boundaries share their verbs");
                }
                _ => {}
            }
            before = Some(boundary);
        }
        Ok(Self(MoqCapability {
            subscribe: moq_prefixes(&boundaries, READ),
            publish: moq_prefixes(&boundaries, WRITE),
            pull: moq_prefixes(&boundaries, READ | USE),
        }))
    }
}

impl rcan::Capability for ResourceCap {
    fn permits(&self, other: &Self) -> bool {
        Self::permits(self, other)
    }
}

impl ResourceCap {
    /// Returns `capability` as a link carries it: with pulls only where it also subscribes.
    ///
    /// A link stores `use` next to `read`, and reads back a pull only where
    /// both hold, so a chain in memory grants what its token decodes to.
    pub(crate) fn new(mut capability: MoqCapability) -> Self {
        capability.pull = capability.pull.intersect(&capability.subscribe);
        Self(capability)
    }

    /// Reports whether this capability grants every moq prefix `other` does.
    pub(crate) fn permits(&self, other: &Self) -> bool {
        let (ours, theirs) = (&self.0, &other.0);
        ours.subscribe.covers(&theirs.subscribe)
            && ours.publish.covers(&theirs.publish)
            && ours.pull.covers(&theirs.pull)
    }

    /// Returns what both this capability and `other` grant.
    pub(crate) fn meet(&self, other: &Self) -> Self {
        let (ours, theirs) = (&self.0, &other.0);
        Self(MoqCapability {
            subscribe: ours.subscribe.intersect(&theirs.subscribe),
            publish: ours.publish.intersect(&theirs.publish),
            pull: ours.pull.intersect(&theirs.pull),
        })
    }
}

/// Returns the moq prefixes where every verb of `mask` holds, among `boundaries`.
///
/// A key interval maps to `P` only if it starts at `moq/P/` and covers that
/// whole subtree, or to every path if it covers `moq/`. Any other range maps
/// to less than it covers, never to more.
fn moq_prefixes(boundaries: &[(Vec<u8>, u8)], mask: u8) -> Prefixes {
    let mut prefixes = Prefixes::new();
    let mut start: Option<&[u8]> = None;
    for (at, verbs) in boundaries {
        match (start, verbs & mask == mask) {
            (None, true) => start = Some(at),
            (Some(from), false) => {
                if let Some(prefix) = moq_prefix(from, Some(at)) {
                    prefixes.insert(prefix);
                }
                start = None;
            }
            _ => {}
        }
    }
    if let Some(prefix) = start.and_then(|from| moq_prefix(from, None)) {
        prefixes.insert(prefix);
    }
    prefixes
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

/// Returns the resource key of the moq prefix `prefix`: `moq/P/`, or `moq/`.
pub(crate) fn moq_resource(prefix: &Prefix) -> Vec<u8> {
    match prefix.as_str() {
        "" => format!("{MOUNT}/").into_bytes(),
        path => format!("{MOUNT}/{path}/").into_bytes(),
    }
}

/// Returns the moq prefix the keys from `start` up to `end` grant, if any.
fn moq_prefix(start: &[u8], end: Option<&[u8]>) -> Option<Prefix> {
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
    let root = format!("{MOUNT}/");
    if holds_subtree(root.as_bytes()) {
        return Some(Prefix::all());
    }
    let path = start.strip_prefix(root.as_bytes())?.strip_suffix(b"/")?;
    let prefix: Prefix = std::str::from_utf8(path).ok()?.parse().ok()?;
    (!prefix.is_empty() && holds_subtree(start)).then_some(prefix)
}

/// Returns the encoding of a capability with these fields, canonical or not.
#[cfg(test)]
pub(crate) fn wire(version: u8, admin: u8, boundaries: &[(&[u8], u8)]) -> Vec<u8> {
    let varint = |n: usize, out: &mut Vec<u8>| {
        out.extend_from_slice(&postcard::to_stdvec(&(n as u64)).expect("a varint"));
    };
    let mut out = vec![version, admin];
    varint(boundaries.len(), &mut out);
    for (at, verbs) in boundaries {
        varint(at.len(), &mut out);
        out.extend_from_slice(at);
        out.push(*verbs);
    }
    out
}

#[cfg(test)]
mod tests {
    use rcan::CapabilityEncoding;

    use super::*;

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

    /// Returns the capability that grants `subscribe`, `publish` and `pull`.
    fn cap(subscribe: &[&str], publish: &[&str], pull: &[&str]) -> ResourceCap {
        let set = |list: &[&str]| list.iter().map(|text| prefix(text)).collect::<Prefixes>();
        ResourceCap(
            MoqCapability::new()
                .with_subscribe(set(subscribe))
                .with_publish(set(publish))
                .with_pull(set(pull)),
        )
    }

    /// A moq grant of `read,write:moq/live/alice/` has the bytes another tool writes for it, which read back with an admin bit too.
    #[test]
    fn golden_moq_grant() {
        let alice = cap(&["live/alice"], &["live/alice"], &[]);
        let mut expected = vec![1, 0, 2, 15];
        expected.extend_from_slice(b"moq/live/alice/");
        expected.extend_from_slice(&[0x05, 15]);
        expected.extend_from_slice(b"moq/live/alice0");
        expected.push(0);
        assert_eq!(encode(&alice), expected);
        assert_eq!(decode(&expected), Some(alice.clone()));
        expected[1] = 0x01;
        assert_eq!(decode(&expected), Some(alice));
    }

    /// Nested grants of different verbs encode as the boundaries where the verbs change.
    #[test]
    fn nested_grants_encode_canonically() {
        let team = cap(&["live"], &["live/alice"], &["live/alice"]);
        let encoded = encode(&team);
        assert_eq!(
            encoded,
            wire(
                VERSION,
                0,
                &[
                    (b"moq/live/", READ),
                    (b"moq/live/alice/", READ | WRITE | USE),
                    (b"moq/live/alice0", READ),
                    (b"moq/live0", 0),
                ]
            )
        );
        assert_eq!(decode(&encoded), Some(team));
        let all = cap(&[""], &[""], &[]);
        assert_eq!(
            encode(&all),
            wire(VERSION, 0, &[(b"moq/", READ | WRITE), (b"moq0", 0)])
        );
        assert_eq!(encode(&ResourceCap::default()), wire(VERSION, 0, &[]));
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
        let team = cap(&["live"], &["live/alice"], &[]);
        let camera = cap(&[], &["live/alice/cam"], &[]);
        let meet = team.meet(&camera);
        assert_eq!(meet, camera);
        assert!(team.permits(&meet) && camera.permits(&meet));
        assert!(!camera.permits(&team));
        // A meet decodes as itself, so a link can carry it.
        assert_eq!(decode(&encode(&meet)), Some(meet));
        assert_eq!(team.meet(&ResourceCap::default()), ResourceCap::default());
    }

    #[test]
    fn a_subtree_under_the_mount_maps_to_its_prefix() {
        let read = |boundaries: &[(&[u8], u8)]| {
            decode_boundaries(boundaries)
                .expect("canonical")
                .0
                .subscribe
        };
        assert_eq!(
            read(&[(b"moq/live/", READ), (b"moq/live0", 0)]),
            Prefixes::from(prefix("live"))
        );
        // The mount itself, and every key, are every path.
        assert_eq!(read(&[(b"moq/", READ), (b"moq0", 0)]), Prefixes::all());
        assert_eq!(read(&[(b"", READ)]), Prefixes::all());
        // Another mount grants nothing here.
        assert!(read(&[(b"moq-eu/live/", READ), (b"moq-eu/live0", 0)]).is_empty());
    }

    /// Other verbs, admin verbs and other resources ride along, and grant nothing.
    #[test]
    fn grants_a_moq_node_does_not_act_on_are_ignored() {
        let ignored = decode(&wire(
            VERSION,
            ALL_ADMIN,
            &[
                (b"app/", ALL_VERBS),
                (b"app0", 0),
                (b"moq/live/", 2 | 8 | 32),
                (b"moq/live0", 0),
            ],
        ))
        .expect("canonical");
        assert_eq!(ignored, ResourceCap::default());
    }

    /// A grant without the trailing slash names one key, which is no moq path.
    #[test]
    fn a_grant_without_the_trailing_slash_grants_nothing() {
        let single =
            decode_boundaries(&[(b"moq/live/alice", READ | WRITE), (b"moq/live/alicf", 0)])
                .expect("canonical");
        assert_eq!(single, ResourceCap::default());
        let key = decode_boundaries(&[(b"moq/live/alice", READ), (b"moq/live/alice\0", 0)])
            .expect("canonical");
        assert_eq!(key, ResourceCap::default());
        // Nor does a prefix `moq/live/alice` reach `moq/live/alicea/`.
        assert!(
            !cap(&["live/alice"], &[], &[])
                .0
                .subscribe
                .matches("live/alicea")
        );
    }

    /// A range that is no clean subtree maps to less than it covers, never to more.
    #[test]
    fn an_odd_range_maps_to_less() {
        let read = |boundaries: &[(&[u8], u8)]| {
            decode_boundaries(boundaries)
                .expect("canonical")
                .0
                .subscribe
        };
        assert_eq!(
            read(&[(b"moq/a/", READ), (b"moq/c/", 0)]),
            Prefixes::from(prefix("a"))
        );
        assert!(read(&[(b"moq/a/", READ), (b"moq/a/m", 0)]).is_empty());
        assert!(read(&[(b"", READ), (b"moq/b", 0)]).is_empty());
        assert!(read(&[(b"moq/a//b/", READ), (b"moq/a//b0", 0)]).is_empty());
    }

    #[test]
    fn the_pull_verb_needs_read_too() {
        let cap = decode_boundaries(&[
            (b"moq/live/", READ),
            (b"moq/live/alice/", READ | USE),
            (b"moq/live/alice0", READ),
            (b"moq/live0", 0),
            (b"moq/other/", USE),
            (b"moq/other0", 0),
        ])
        .expect("canonical");
        assert_eq!(cap.0.pull, Prefixes::from(prefix("live/alice")));
    }

    #[test]
    fn a_resource_is_the_mount_and_the_path_with_a_slash() {
        assert_eq!(moq_resource(&Prefix::all()), b"moq/");
        assert_eq!(moq_resource(&prefix("live/a")), b"moq/live/a/");
    }

    /// Parses `text`, which must be a valid prefix.
    fn prefix(text: &str) -> Prefix {
        text.parse().expect("a prefix")
    }
}
