//! Which paths name an iroh publisher, and who may publish at them.
//!
//! A viewer takes a broadcast at `live/<id>/...` or `rooms/<id>/...` as
//! published by `<id>`, so only that publisher may publish there: these are
//! its *own paths*.

use iroh::EndpointId;
use iroh_live_node::{
    BroadcastTicket,
    layout::{self, Layout, LiveLayout},
    policy::Policy,
};
use iroh_live_rooms::RoomsLayout;
use moq_net::{Prefix, Prefixes};

/// The roots under which every path names its owner, as [`ownership`] reads them.
pub(crate) const OWNED_ROOTS: [&str; 2] = ["live", "rooms"];

/// Returns the layouts whose paths name their owner: `live/<id>/...` and the room paths.
pub(crate) fn ownership() -> (LiveLayout, RoomsLayout) {
    (LiveLayout::default(), RoomsLayout)
}

/// Returns the policy of an open relay for iroh clients.
///
/// Every client reads everything and publishes at its own paths.
#[must_use]
pub fn relay_policy() -> impl Policy<EndpointId> + Clone {
    layout::policy(ownership())
}

/// Returns the own paths of `peer`, the prefixes under the [`OWNED_ROOTS`] that name it.
pub(crate) fn own_paths(peer: EndpointId) -> Prefixes {
    layout::grant(&ownership(), peer).publish
}

/// Reports whether the peer `ticket` names owns the ticket's path, so the media relay may serve it.
pub(crate) fn owns(ticket: &BroadcastTicket) -> bool {
    ownership().owner(ticket.path().as_str()) == Some(ticket.peer())
}

/// Reports whether `prefix` covers a path beneath one of the [`OWNED_ROOTS`].
pub(crate) fn reaches_owned(prefix: &Prefix) -> bool {
    OWNED_ROOTS.iter().any(|root| prefix.overlaps(root))
}

/// Returns the [`OWNED_ROOTS`] for a message, joined by `conjunction`, as in `live/ and rooms/`.
pub(crate) fn owned_roots(conjunction: &str) -> String {
    OWNED_ROOTS
        .iter()
        .map(|root| format!("{root}/"))
        .collect::<Vec<_>>()
        .join(&format!(" {conjunction} "))
}

/// Returns `publish`, relative to `root`, with every prefix that reaches the [`OWNED_ROOTS`] limited to `peer`'s own paths.
///
/// Prefixes outside the roots stay; without a `peer` nothing under the roots
/// stays. A prefix above the roots, such as `""`, keeps only the own paths,
/// since a prefix set cannot express "everything but these roots". `root` is
/// `""` for an absolute grant.
pub(crate) fn own_publish(publish: &Prefixes, root: &str, peer: Option<EndpointId>) -> Prefixes {
    let own = peer.map(own_paths).unwrap_or_default();
    let mut kept = Prefixes::new();
    for prefix in publish.iter() {
        let Ok(absolute) = prefix.rooted(root) else {
            continue;
        };
        if !reaches_owned(&absolute) {
            kept.insert(prefix.clone());
            continue;
        }
        let cut = Prefixes::from(absolute).intersect(&own).rebase(root);
        for prefix in cut.iter() {
            kept.insert(prefix.clone());
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(seed: u8) -> EndpointId {
        iroh::SecretKey::from_bytes(&[seed; 32]).public()
    }

    fn prefixes(list: &[&str]) -> Prefixes {
        list.iter()
            .map(|prefix| prefix.parse::<Prefix>().expect("a prefix"))
            .collect()
    }

    /// The roots list is the one the layouts name owners under.
    #[test]
    fn the_owned_roots_are_the_layouts_roots() {
        let id = peer(1);
        let own = own_paths(id);
        assert_eq!(own.len(), OWNED_ROOTS.len());
        for (prefix, root) in own.iter().zip(OWNED_ROOTS) {
            assert_eq!(prefix.as_str(), format!("{root}/{id}"));
        }
        assert_eq!(owned_roots("and"), "live/ and rooms/");
    }

    /// Under the roots an identified client keeps only its own paths, an unidentified one nothing.
    #[test]
    fn a_publish_grant_reaches_the_roots_only_at_own_paths() {
        let (me, other) = (peer(1), peer(2));
        let mine = format!("live/{me}/cam");
        let my_room = format!("rooms/{me}/topic/cam");
        let theirs = format!("live/{other}/cam");
        for grant in [&[""][..], &["live", "rooms"], &["live", "rooms", "studio"]] {
            let cut = own_publish(&prefixes(grant), "", Some(me));
            assert!(cut.matches(&mine) && cut.matches(&my_room), "{grant:?}");
            assert!(!cut.matches(&theirs), "{grant:?}");
            assert!(
                !cut.matches(&format!("rooms/{other}/topic/cam")),
                "{grant:?}"
            );
            let unidentified = own_publish(&prefixes(grant), "", None);
            assert!(
                !unidentified.matches(&mine) && !unidentified.matches(&my_room),
                "{grant:?}"
            );
        }
        // A prefix outside the roots stays, for an unidentified client too.
        let studio = prefixes(&["studio", "live"]);
        assert_eq!(own_publish(&studio, "", None), prefixes(&["studio"]));
        // `""` is cut to the own paths alone, since a set cannot leave the roots out.
        let all = own_publish(&Prefixes::all(), "", Some(me));
        assert!(!all.matches("studio/cam"));
        // A grant at another publisher's own path keeps nothing.
        assert!(own_publish(&prefixes(&[&theirs]), "", Some(me)).is_empty());
        assert_eq!(
            own_publish(&prefixes(&[&mine]), "", Some(me)),
            prefixes(&[&mine])
        );
    }

    /// A grant rooted at the dialed path is limited where it lands and stays relative.
    #[test]
    fn a_rooted_grant_is_cut_where_it_lands() {
        let me = peer(1);
        let at_live = own_publish(&Prefixes::all(), "/live", Some(me));
        assert_eq!(at_live, prefixes(&[&me.to_string()]));
        assert!(own_publish(&Prefixes::all(), "/live", None).is_empty());
        assert!(own_publish(&Prefixes::all(), &format!("/live/{}", peer(2)), Some(me)).is_empty());
        assert_eq!(
            own_publish(&Prefixes::all(), "/studio", None),
            Prefixes::all()
        );
    }
}
