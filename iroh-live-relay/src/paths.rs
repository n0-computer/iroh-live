//! Which paths name an iroh publisher, and who may publish at them.

use std::sync::Arc;

use iroh::EndpointId;
use iroh_live_node::{BroadcastTicket, LivePaths, PathOwnership, Reserved};
use moq_ext_access::clamp_publish;
use moq_net::Prefixes;

/// Returns the relay's default ownership rule: `live/<id>/...`, and `rooms/` reserved.
///
/// Room broadcasts go to the members of a room's peer group only, never to
/// a media relay, so nobody owns a path under `rooms/` here: no own-path
/// rule, token grant or public prefix reaches it.
///
/// Inside the rule's domain every grant is cut to the holder's own paths, and
/// a pull claims a ticket's path only for the peer the rule names.
#[must_use]
pub fn default_paths() -> Arc<dyn PathOwnership<EndpointId>> {
    Arc::new((
        LivePaths::default(),
        Reserved("rooms".parse().expect("a valid prefix")),
    ))
}

/// Reports whether the peer `ticket` names owns the ticket's path by `rule`, so the media relay may serve it.
pub(crate) fn owns(rule: &dyn PathOwnership<EndpointId>, ticket: &BroadcastTicket) -> bool {
    rule.owner_of(ticket.path().as_str()) == Some(ticket.peer())
}

/// Returns the roots of `rule`'s domain for a message, each with its slash, joined by `conjunction`: `live/ and rooms/`.
pub(crate) fn domain_roots(rule: &dyn PathOwnership<EndpointId>, conjunction: &str) -> String {
    rule.domain()
        .iter()
        .map(|root| format!("{}/", root.as_str()))
        .collect::<Vec<_>>()
        .join(&format!(" {conjunction} "))
}

/// Returns `publish`, relative to `root`, clamped to `peer`'s own paths inside `rule`'s domain.
///
/// Without a `peer` nothing in the domain stays. `root` is `""` for an
/// absolute grant, and a prefix that does not fit under it is dropped.
pub(crate) fn own_publish(
    rule: &dyn PathOwnership<EndpointId>,
    publish: &Prefixes,
    root: &str,
    peer: Option<EndpointId>,
) -> Prefixes {
    let own = peer.map(|peer| rule.owned_paths(&peer)).unwrap_or_default();
    let absolute: Prefixes = publish
        .iter()
        .filter_map(|prefix| prefix.rooted(root).ok())
        .collect();
    clamp_publish(&absolute, &rule.domain(), &own).rebase(root)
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
        let cut = own_publish(&studio, &prefixes(&["studio", "live"]), "", None);
        assert_eq!(cut, prefixes(&["live"]));
    }

    /// A grant rooted at the dialed path is limited where it lands and stays relative.
    #[test]
    fn a_rooted_grant_is_cut_where_it_lands() {
        let rule = default_paths();
        let cut = |root: &str, peer| own_publish(&*rule, &Prefixes::all(), root, peer);
        let me = peer(1);
        assert_eq!(cut("/live", Some(me)), prefixes(&[&me.to_string()]));
        assert!(cut("/live", None).is_empty());
        assert!(cut(&format!("/live/{}", peer(2)), Some(me)).is_empty());
        assert_eq!(cut("/studio", None), Prefixes::all());
    }
}
