//! The plan of a peer group: which member of this node's site pulls each remote member's broadcasts.
//!
//! The plan depends only on the member list, the hints and the site rule's
//! answers, so honest members of a site agree on it without talking.

use std::collections::{BTreeMap, BTreeSet};

use iroh::EndpointId;
use moq_net::Path;

use super::hint::Hint;

/// What a member knows when it plans.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlanInput<'a> {
    /// The peer group's root, which salts the scores.
    pub(crate) root: &'a Path,
    /// This node's id.
    pub(crate) own: EndpointId,
    /// This node's own hint.
    pub(crate) own_hint: &'a Hint,
    /// The member list, without this node.
    pub(crate) members: &'a BTreeSet<EndpointId>,
    /// The members' hints.
    pub(crate) hints: &'a BTreeMap<EndpointId, Hint>,
}

impl PlanInput<'_> {
    /// Returns the members whose hint names this node's site, none without a site.
    pub(crate) fn site_members(&self) -> BTreeSet<EndpointId> {
        let Some(site) = self.own_hint.site else {
            return BTreeSet::new();
        };
        self.members
            .iter()
            .filter(|member| {
                self.hints
                    .get(*member)
                    .is_some_and(|hint| hint.site == Some(site))
            })
            .copied()
            .collect()
    }

    /// Returns the ingress of each remote member: this node, or a willing member of `admitted`.
    ///
    /// `admitted` are the members of the site this node's rule admits. Members
    /// whose hint names another site and lets them be forwarded are remote,
    /// and the others are read directly. The willing admitted member with the
    /// highest rendezvous score is a remote member's ingress, so a member the
    /// rule refuses never wins. A node alone at its site plans nothing.
    pub(crate) fn plan(&self, admitted: &BTreeSet<EndpointId>) -> BTreeMap<EndpointId, EndpointId> {
        let site_members = self.site_members();
        if site_members.is_empty() {
            return BTreeMap::new();
        }
        let willing =
            |member: &&EndpointId| self.hints.get(*member).is_some_and(|hint| hint.willing);
        let candidates: Vec<EndpointId> = site_members
            .intersection(admitted)
            .filter(willing)
            .copied()
            .chain(self.own_hint.willing.then_some(self.own))
            .collect();
        let forwarded = |member: &&EndpointId| {
            self.hints
                .get(*member)
                .is_some_and(|hint| hint.forwarded && hint.site.is_some())
        };
        self.members
            .difference(&site_members)
            .filter(forwarded)
            .filter_map(|remote| Some((*remote, pick(self.root, remote, &candidates)?)))
            .collect()
    }
}

/// Returns the member of `candidates` with the highest rendezvous score for `target` under `root`.
pub(crate) fn pick(
    root: &Path,
    target: &EndpointId,
    candidates: &[EndpointId],
) -> Option<EndpointId> {
    candidates
        .iter()
        .max_by_key(|member| score(root, target, member))
        .copied()
}

/// Returns the rendezvous score of `member` for pulling `remote`'s broadcasts under `root`.
fn score(root: &Path, remote: &EndpointId, member: &EndpointId) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key("iroh-live site ingress v1");
    hasher.update(&(root.as_str().len() as u64).to_le_bytes());
    hasher.update(root.as_str().as_bytes());
    hasher.update(remote.as_bytes());
    hasher.update(member.as_bytes());
    *hasher.finalize().as_bytes()
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;
    use crate::peer_group::SiteId;

    /// The ingress of each remote member, as one member plans it.
    type Plan = BTreeMap<EndpointId, EndpointId>;

    /// A peer group whose members each sit at a numbered site or none.
    #[derive(Clone)]
    struct Fixture {
        root: Path,
        ids: Vec<EndpointId>,
        hints: BTreeMap<EndpointId, Hint>,
    }

    impl Fixture {
        /// Creates members at `sites`, each willing, with a hint.
        fn new(sites: &[Option<u8>]) -> Self {
            let mut fixture = Self {
                root: Path::new("party").expect("a path"),
                ids: Vec::new(),
                hints: BTreeMap::new(),
            };
            for site in sites {
                let id = SecretKey::generate().public();
                fixture.ids.push(id);
                fixture.hints.insert(
                    id,
                    Hint {
                        site: site.map(|site| SiteId::from_bytes([site; 8])),
                        willing: true,
                        forwarded: true,
                        seq: 1,
                    },
                );
            }
            fixture
        }

        /// Returns member `n`'s plan, its rule admitting every member at its site but `refused`.
        fn plan_refusing(&self, n: usize, refused: &[EndpointId]) -> Plan {
            let own = self.ids[n];
            let members: BTreeSet<EndpointId> =
                self.ids.iter().copied().filter(|id| *id != own).collect();
            let input = PlanInput {
                root: &self.root,
                own,
                own_hint: &self.hints[&own],
                members: &members,
                hints: &self.hints,
            };
            let mut admitted = input.site_members();
            admitted.retain(|member| !refused.contains(member));
            input.plan(&admitted)
        }

        /// Returns member `n`'s plan, its rule admitting every member at its site.
        fn plan(&self, n: usize) -> Plan {
            self.plan_refusing(n, &[])
        }
    }

    #[test]
    fn every_member_of_a_site_names_one_ingress_per_remote_member() {
        let fixture = Fixture::new(&[Some(1), Some(1), Some(1), Some(2), Some(2)]);
        let plans: Vec<Plan> = (0..3).map(|n| fixture.plan(n)).collect();
        assert_eq!(plans[0], plans[1]);
        assert_eq!(plans[0], plans[2]);
        let remote: BTreeSet<EndpointId> = plans[0].keys().copied().collect();
        assert_eq!(remote, fixture.ids[3..].iter().copied().collect());
        let site: BTreeSet<EndpointId> = fixture.ids[..3].iter().copied().collect();
        assert!(plans[0].values().all(|ingress| site.contains(ingress)));
    }

    #[test]
    fn a_lone_member_and_a_member_without_a_site_plan_nothing() {
        let fixture = Fixture::new(&[Some(1), Some(2), None, None]);
        for n in 0..4 {
            assert_eq!(fixture.plan(n), Plan::default(), "member {n}");
        }
    }

    /// A member without a hint, without a site, or that does not let itself be forwarded is read directly.
    #[test]
    fn only_a_forwarded_member_at_another_site_is_remote() {
        let mut fixture = Fixture::new(&[Some(1), Some(1), Some(2), Some(2), None, None]);
        let direct = fixture.ids[3];
        fixture.hints.get_mut(&direct).expect("a hint").forwarded = false;
        fixture.hints.remove(&fixture.ids[5]);
        let remote: BTreeSet<EndpointId> = fixture.plan(0).into_keys().collect();
        assert_eq!(remote, BTreeSet::from([fixture.ids[2]]));
    }

    #[test]
    fn an_unwilling_member_is_never_an_ingress() {
        let mut fixture = Fixture::new(&[Some(1), Some(1), Some(2), Some(2), Some(2)]);
        let unwilling = fixture.ids[1];
        fixture.hints.get_mut(&unwilling).expect("a hint").willing = false;
        for n in [0, 1] {
            let plan = fixture.plan(n);
            assert_eq!(plan.len(), 3);
            assert!(plan.values().all(|ingress| *ingress == fixture.ids[0]));
        }
    }

    /// A member that claims the site but that the rule refuses never wins, however many remote members there are.
    #[test]
    fn a_member_the_rule_refuses_is_never_an_ingress() {
        let sites: Vec<Option<u8>> = [1; 3].into_iter().chain([2; 12]).map(Some).collect();
        let fixture = Fixture::new(&sites);
        let claimer = fixture.ids[2];
        let plans = [
            fixture.plan_refusing(0, &[claimer]),
            fixture.plan_refusing(1, &[claimer]),
        ];
        assert_eq!(plans[0], plans[1], "the admitted members still agree");
        assert_eq!(plans[0].len(), 12);
        assert!(plans[0].values().all(|ingress| *ingress != claimer));
        assert!(
            !plans[0].contains_key(&claimer),
            "a member that claims the site is not remote"
        );
    }

    #[test]
    fn removing_a_member_moves_only_its_share() {
        let sites: Vec<Option<u8>> = [1; 4].into_iter().chain([2; 12]).map(Some).collect();
        let fixture = Fixture::new(&sites);
        let before = fixture.plan(0);
        let gone = fixture.ids[3];
        let mut fewer = fixture.clone();
        fewer.ids.retain(|id| *id != gone);
        fewer.hints.remove(&gone);
        let after = fewer.plan(0);
        for (remote, ingress) in &before {
            if *ingress != gone {
                assert_eq!(after.get(remote), Some(ingress), "a share moved");
            }
        }
        assert!(after.values().all(|ingress| *ingress != gone));
    }

    #[test]
    fn the_root_salts_the_choice() {
        let (remote, member) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        let (one, two) = (
            Path::new("one").expect("a path"),
            Path::new("two").expect("a path"),
        );
        assert_eq!(score(&one, &remote, &member), score(&one, &remote, &member));
        assert_ne!(score(&one, &remote, &member), score(&two, &remote, &member));
    }
}
