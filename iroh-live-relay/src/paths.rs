//! Which paths name an iroh publisher, and who may publish at them.

use std::sync::Arc;

use iroh::EndpointId;
use iroh_live_node::{LivePaths, PathOwnership, PeerGroupRoots};
use moq_ext_access::clamp_publish;
use moq_net::Prefixes;

/// Returns the relay's default [`PathOwnership`] rule, for the paths under `live/` and `rooms/`.
///
/// An iroh client owns `live/<its id>/...`, and in each room
/// `rooms/<room id>/<its id>/...`. The relay cuts every publish grant under
/// `live/` and `rooms/` to the client's own paths, and a client publishes in
/// a room only with a grant that names the room, see [`PeerGroupRoots`]. A
/// pull serves a ticket only under `live/`, from the peer that owns its path.
#[must_use]
pub fn default_paths() -> Arc<dyn PathOwnership<EndpointId>> {
    Arc::new((
        LivePaths::default(),
        PeerGroupRoots::new("rooms".parse().expect("a valid prefix")),
    ))
}

/// Returns the prefixes of `rule`'s domain for a message, as in `live/ and rooms/` for `and`.
pub(crate) fn domain_roots(rule: &dyn PathOwnership<EndpointId>, conjunction: &str) -> String {
    rule.domain()
        .iter()
        .map(|root| format!("{}/", root.as_str()))
        .collect::<Vec<_>>()
        .join(&format!(" {conjunction} "))
}

/// Returns `publish`, a grant relative to `root`, cut to `own` inside `rule`'s domain.
///
/// `root` is `""` for an absolute grant, and a prefix that makes no valid
/// path under it is dropped. `own` holds the client's own paths, and is
/// empty for an unidentified client.
///
/// Work `own` out with [`owned_paths_in`](PathOwnership::owned_paths_in)
/// from the grant as decided at `/`, never from the grant relative to the
/// dialed path. A token for every path, dialed at `/rooms/abc`, grants
/// `rooms/abc` there although it names no room, so own paths taken from that
/// grant would let the client publish in any room it dials.
pub(crate) fn own_publish(
    rule: &dyn PathOwnership<EndpointId>,
    publish: &Prefixes,
    root: &str,
    own: &Prefixes,
) -> Prefixes {
    let absolute: Prefixes = publish
        .iter()
        .filter_map(|prefix| prefix.rooted(root).ok())
        .collect();
    clamp_publish(&absolute, &rule.domain(), own).rebase(root)
}

#[cfg(test)]
mod tests {
    use moq_net::Prefix;

    use super::*;

    fn peer(seed: u8) -> EndpointId {
        iroh::SecretKey::from_bytes(&[seed; 32]).public()
    }

    fn prefixes(list: &[&str]) -> Prefixes {
        list.iter()
            .map(|prefix| prefix.parse::<Prefix>().expect("a prefix"))
            .collect()
    }

    #[test]
    fn the_domain_roots_are_the_rules_domain() {
        let id = peer(1);
        let rule = default_paths();
        let own: Vec<String> = rule
            .owned_paths(&id)
            .iter()
            .map(|p| p.to_string())
            .collect();
        assert_eq!(own, [format!("live/{id}")], "nobody owns a room path");
        assert_eq!(domain_roots(&*rule, "and"), "live/ and rooms/");
        let studio = LivePaths::with_root("studio".parse().expect("a prefix"));
        assert_eq!(domain_roots(&studio, "or"), "studio/");
        let cut = own_publish(
            &studio,
            &prefixes(&["studio", "live"]),
            "",
            &Prefixes::new(),
        );
        assert_eq!(cut, prefixes(&["live"]));
    }

    /// Returns `peer`'s own paths beneath `named`, the grant as decided at `/`, or none without a peer.
    fn own(
        rule: &dyn PathOwnership<EndpointId>,
        peer: Option<EndpointId>,
        named: &Prefixes,
    ) -> Prefixes {
        peer.map(|peer| rule.owned_paths_in(&peer, named))
            .unwrap_or_default()
    }

    /// A grant rooted at the dialed path is limited where it lands and stays relative.
    #[test]
    fn a_rooted_grant_is_cut_where_it_lands() {
        let rule = default_paths();
        let cut = |root: &str, peer| {
            let own = own(&*rule, peer, &Prefixes::all());
            own_publish(&*rule, &Prefixes::all(), root, &own)
        };
        let me = peer(1);
        assert_eq!(cut("/live", Some(me)), prefixes(&[&me.to_string()]));
        assert!(cut("/live", None).is_empty());
        assert!(cut(&format!("/live/{}", peer(2)), Some(me)).is_empty());
        assert_eq!(cut("/studio", None), Prefixes::all());
    }

    /// A grant that names a room publishes at the holder's own paths there, and any other grant at none under `rooms/`.
    #[test]
    fn a_grant_reaches_a_room_only_where_it_names_it() {
        let rule = default_paths();
        let (me, other) = (peer(1), peer(2));
        let cut = |grant: &[&str], peer| {
            let grant = prefixes(grant);
            own_publish(&*rule, &grant, "", &own(&*rule, peer, &grant))
        };
        assert_eq!(
            cut(&["rooms/abc", "studio"], Some(me)),
            prefixes(&[&format!("rooms/abc/{me}"), "studio"])
        );
        assert_eq!(
            cut(&[&format!("rooms/abc/{me}/cam")], Some(me)),
            prefixes(&[&format!("rooms/abc/{me}/cam")])
        );
        assert!(cut(&[&format!("rooms/abc/{other}")], Some(me)).is_empty());
        assert!(cut(&["rooms/abc"], None).is_empty(), "unidentified");
        for grant in [&["rooms"][..], &[""], &["live", "rooms"]] {
            let kept = cut(grant, Some(me));
            assert!(!kept.overlaps("rooms"), "{grant:?} kept {kept:?}");
        }
    }

    /// A grant dialed at a room reaches it only when the grant as decided at `/` names the room.
    #[test]
    fn a_dialed_room_takes_its_own_paths_from_the_grant_at_the_root() {
        let rule = default_paths();
        let me = peer(1);
        let dialed = |named: &[&str]| {
            let own = own(&*rule, Some(me), &prefixes(named));
            own_publish(&*rule, &Prefixes::all(), "/rooms/abc", &own)
        };
        assert_eq!(dialed(&["rooms/abc"]), prefixes(&[&me.to_string()]));
        for named in [&[""][..], &["rooms"], &["rooms/xyz"]] {
            assert!(dialed(named).is_empty(), "{named:?}");
        }
    }
}
