//! Which paths name an iroh publisher, and who may publish at them.
//!
//! A viewer takes a broadcast at a path the relay's ownership rule gives a
//! publisher, `live/<id>/...` by default, for that publisher, so the relay
//! lets only that publisher put one there. These are the publisher's *own
//! paths*. The rule is a value, [`Config::path_ownership`](crate::Config::path_ownership).
//! Its [`domain`](PathOwnership::domain) is where paths name their owner,
//! and this module cuts any grant there to its holder's own paths.

use std::sync::Arc;

use iroh::EndpointId;
use iroh_live_node::{BroadcastTicket, LivePaths, PathOwnership, Reserved};
use moq_net::{Prefix, Prefixes};

/// The relay's ownership rule, which [`Config::path_ownership`](crate::Config::path_ownership) holds.
pub type Ownership = Arc<dyn PathOwnership<EndpointId>>;

/// Returns the relay's default ownership rule: `live/<id>/...`, and `rooms/` reserved.
///
/// Room broadcasts go to the members of a room's peer group only, never to
/// a media relay, so nobody owns a path under `rooms/` here: no own-path
/// rule, token grant or public prefix reaches it.
///
/// An open relay admits every iroh client with
/// [`PublishOwnPaths`](iroh_live_node::policy::PublishOwnPaths) over it: the
/// client reads the whole cluster and publishes at its own paths. The
/// own-path setting of a private relay adds the publish half, and every
/// grant is cut to the holder's own paths inside the rule's domain. A pull
/// claims a ticket's path only for the peer this rule names.
#[must_use]
pub fn default_path_ownership() -> Ownership {
    Arc::new((
        LivePaths::default(),
        Reserved("rooms".parse().expect("a valid prefix")),
    ))
}

/// Reports whether the peer `ticket` names owns the ticket's path by `rule`, so the media relay may serve it.
pub(crate) fn owns(rule: &dyn PathOwnership<EndpointId>, ticket: &BroadcastTicket) -> bool {
    rule.owner_of(ticket.path().as_str()) == Some(ticket.peer())
}

/// Reports whether `prefix` reaches into the domain of `rule`.
pub(crate) fn reaches_owned(rule: &dyn PathOwnership<EndpointId>, prefix: &Prefix) -> bool {
    rule.domain()
        .iter()
        .any(|root| prefix.overlaps(root.as_str()))
}

/// Returns the roots of `rule`'s domain for a message, each with its slash, joined by `conjunction`: `live/ and rooms/`.
pub(crate) fn owned_roots(rule: &dyn PathOwnership<EndpointId>, conjunction: &str) -> String {
    rule.domain()
        .iter()
        .map(|root| format!("{}/", root.as_str()))
        .collect::<Vec<_>>()
        .join(&format!(" {conjunction} "))
}

/// Returns `publish`, rooted at `root`, with every prefix that reaches `rule`'s domain cut to `peer`'s own paths.
///
/// A prefix outside the domain stays. One that reaches it keeps only the
/// part of `peer`'s own paths it covers, and a session without a peer, a
/// browser or another unidentified client, keeps nothing of it. A prefix
/// set cannot hold "everything but the domain", so a prefix above it, such
/// as `""`, is cut to the own paths alone. `root` is the path the prefixes
/// are relative to, `""` for an absolute grant. A prefix that does not fit
/// under `root` is dropped.
pub(crate) fn own_publish(
    rule: &dyn PathOwnership<EndpointId>,
    publish: &Prefixes,
    root: &str,
    peer: Option<EndpointId>,
) -> Prefixes {
    let own = peer.map(|peer| rule.owned_paths(&peer)).unwrap_or_default();
    let mut kept = Prefixes::new();
    for prefix in publish.iter() {
        let Ok(absolute) = prefix.rooted(root) else {
            continue;
        };
        if !reaches_owned(rule, &absolute) {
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

    /// The roots in messages are the domain of the rule, and a rule of another root moves them.
    #[test]
    fn the_owned_roots_are_the_rules_domain() {
        let id = peer(1);
        let rule = default_path_ownership();
        let own: Vec<String> = rule
            .owned_paths(&id)
            .iter()
            .map(|p| p.to_string())
            .collect();
        assert_eq!(own, [format!("live/{id}")], "nobody owns a room path");
        assert_eq!(owned_roots(&*rule, "and"), "live/ and rooms/");
        let studio = LivePaths::with_root("studio".parse().expect("a prefix"));
        assert_eq!(owned_roots(&studio, "or"), "studio/");
        let cut = own_publish(&studio, &prefixes(&["studio", "live"]), "", None);
        assert_eq!(cut, prefixes(&["live"]));
    }

    /// An identified client's grant reaches the roots only at its own paths, and an unidentified one's not at all.
    #[test]
    fn a_publish_grant_reaches_the_roots_only_at_own_paths() {
        let (me, other) = (peer(1), peer(2));
        let mine = format!("live/{me}/cam");
        let my_room = format!("rooms/{me}/topic/cam");
        let theirs = format!("live/{other}/cam");
        for grant in [&[""][..], &["live", "rooms"], &["live", "rooms", "studio"]] {
            let cut = own_publish(&*default_path_ownership(), &prefixes(grant), "", Some(me));
            assert!(cut.matches(&mine), "{grant:?}");
            assert!(!cut.matches(&my_room), "rooms are reserved: {grant:?}");
            assert!(!cut.matches(&theirs), "{grant:?}");
            assert!(
                !cut.matches(&format!("rooms/{other}/topic/cam")),
                "{grant:?}"
            );
            let unidentified = own_publish(&*default_path_ownership(), &prefixes(grant), "", None);
            assert!(
                !unidentified.matches(&mine) && !unidentified.matches(&my_room),
                "{grant:?}"
            );
        }
        // A prefix outside the roots stays, for an unidentified client too.
        let studio = prefixes(&["studio", "live"]);
        assert_eq!(
            own_publish(&*default_path_ownership(), &studio, "", None),
            prefixes(&["studio"])
        );
        // `""` is cut to the own paths alone, since a set cannot leave the roots out.
        let all = own_publish(&*default_path_ownership(), &Prefixes::all(), "", Some(me));
        assert!(!all.matches("studio/cam"));
        // A grant at another publisher's own path keeps nothing.
        assert!(
            own_publish(
                &*default_path_ownership(),
                &prefixes(&[&theirs]),
                "",
                Some(me)
            )
            .is_empty()
        );
        assert_eq!(
            own_publish(
                &*default_path_ownership(),
                &prefixes(&[&mine]),
                "",
                Some(me)
            ),
            prefixes(&[&mine])
        );
    }

    /// A grant rooted at the dialed path is cut where it lands, and stays relative to that path.
    #[test]
    fn a_rooted_grant_is_cut_where_it_lands() {
        let me = peer(1);
        let at_live = own_publish(
            &*default_path_ownership(),
            &Prefixes::all(),
            "/live",
            Some(me),
        );
        assert_eq!(at_live, prefixes(&[&me.to_string()]));
        assert!(
            own_publish(&*default_path_ownership(), &Prefixes::all(), "/live", None).is_empty()
        );
        assert!(
            own_publish(
                &*default_path_ownership(),
                &Prefixes::all(),
                &format!("/live/{}", peer(2)),
                Some(me)
            )
            .is_empty()
        );
        assert_eq!(
            own_publish(
                &*default_path_ownership(),
                &Prefixes::all(),
                "/studio",
                None
            ),
            Prefixes::all()
        );
    }
}
