//! Sites: the members of a peer group behind one network egress, and the rule that decides them.

use std::{
    fmt::Debug,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

use iroh::{EndpointAddr, EndpointId, TransportAddr};
use moq_net::Path;

/// The site of a peer group member, as its hint names it.
///
/// Every member of a site computes the same id, salted with the peer group's
/// root. The id is public: hashing every IPv4 address recovers a
/// [`DirectLan`] id in minutes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SiteId([u8; 8]);

impl SiteId {
    /// Returns the site id with these bytes, as a hint carries them.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 8]) -> Self {
        Self(bytes)
    }

    /// Returns the bytes of the site id.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 8] {
        &self.0
    }

    /// Returns the site id of the site an application names `name`, in the peer group at `root`.
    ///
    /// # Examples
    ///
    /// ```
    /// use iroh_live_node::{moq_net::Path, site::SiteId};
    ///
    /// let root = Path::new("rooms/abc")?;
    /// let berlin = SiteId::named(&root, "berlin-office");
    /// assert_eq!(berlin, SiteId::named(&root, "berlin-office"));
    /// assert_ne!(
    ///     berlin,
    ///     SiteId::named(&Path::new("rooms/xyz")?, "berlin-office")
    /// );
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn named(root: &Path, name: &str) -> Self {
        Self::derive(root, b"name", name.as_bytes())
    }

    /// Returns the site id of public address `addr`, in the peer group at `root`.
    fn public(root: &Path, addr: Ipv4Addr) -> Self {
        Self::derive(root, b"ipv4", &addr.octets())
    }

    /// Hashes `material` of `kind` with the root.
    fn derive(root: &Path, kind: &[u8], material: &[u8]) -> Self {
        let mut hasher = blake3::Hasher::new_derive_key("iroh-live peer group site v1");
        // Lengths first, so no two inputs hash alike.
        for part in [root.as_str().as_bytes(), kind, material] {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        let hash = hasher.finalize();
        Self(hash.as_bytes()[..8].try_into().expect("a hash is 32 bytes"))
    }
}

/// What a [`SiteRule`] knows about this node and its peer group.
#[derive(Debug, Clone, Copy)]
pub struct SiteContext<'a> {
    root: &'a Path,
    addr: &'a EndpointAddr,
}

impl<'a> SiteContext<'a> {
    /// Returns the context of the peer group at `root` on a node with addresses `addr`, for tests of a rule.
    #[must_use]
    pub fn new(root: &'a Path, addr: &'a EndpointAddr) -> Self {
        Self { root, addr }
    }

    /// Returns the root of the peer group.
    #[must_use]
    pub fn root(&self) -> &'a Path {
        self.root
    }

    /// Returns this node's addresses as iroh observes them, its public ones included once known.
    #[must_use]
    pub fn addr(&self) -> &'a EndpointAddr {
        self.addr
    }
}

/// What this node observes of its connection with a peer, for [`SiteRule::shares_site`].
#[derive(Debug, Clone, Copy)]
pub struct LinkView<'a> {
    selected: Option<&'a TransportAddr>,
}

impl<'a> LinkView<'a> {
    /// Returns the view of a connection whose selected path goes to `selected`, for tests of a rule.
    #[must_use]
    pub fn new(selected: Option<&'a TransportAddr>) -> Self {
        Self { selected }
    }

    /// Returns the remote address of the path the connection sends on now, or `None` without a connection.
    #[must_use]
    pub fn selected(&self) -> Option<&'a TransportAddr> {
        self.selected
    }

    /// Returns the remote IP address of the selected path, or `None` for a path through an iroh relay.
    #[must_use]
    pub fn direct_ip(&self) -> Option<IpAddr> {
        match self.selected? {
            TransportAddr::Ip(addr) => Some(addr.ip()),
            _ => None,
        }
    }
}

/// Decides which members of a peer group share this node's site.
///
/// [`local_site`] names the site this node plans with and travels in its
/// hint. Every member of a site must give the same answer, but a wrong one
/// only costs bandwidth. [`shares_site`] gates trust:
///
/// - True means this node accepts `peer`'s copies of the remote broadcasts
///   its plan assigns to `peer`, and serves `peer` the ones it pulls. `peer`
///   can then withhold, alter or invent broadcasts at those paths, and can
///   choose its endpoint id so that the plan assigns it any remote member.
/// - The answer must rest on this node's own observation of the connection or
///   the application's records of `peer`'s endpoint id, never on what `peer`
///   says about itself, its hint included.
/// - The node asks only about members whose hint names this node's site, and
///   applies a true answer only to the spots its plan assigns, so a rule never
///   lets a member publish anywhere else in the group's peer area.
/// - False is always safe: the node reads from the owners.
///
/// The node calls the rule synchronously, so it must be cheap and must not
/// block or call back into the node: a rule that blocks holds a runtime
/// worker and keeps its last grants in force. A panic in the rule ends site
/// forwarding for the peer group and withdraws its grants, and a panic
/// while the peer group is created reaches the caller of
/// [`Node::peer_group_with`](crate::Node::peer_group_with). The node asks
/// again when addresses, members, hints or connection paths change, and on
/// [`PeerGroup::recheck_sites`](super::PeerGroup::recheck_sites).
///
/// [`local_site`]: Self::local_site
/// [`shares_site`]: Self::shares_site
///
/// # Examples
///
/// A rule that takes the sites from the application's own directory:
///
/// ```
/// use std::collections::BTreeMap;
///
/// use iroh::EndpointId;
/// use iroh_live_node::site::{LinkView, SiteContext, SiteId, SiteRule};
///
/// #[derive(Debug)]
/// struct Offices {
///     me: EndpointId,
///     office: BTreeMap<EndpointId, String>,
/// }
///
/// impl SiteRule for Offices {
///     fn local_site(&self, ctx: &SiteContext<'_>) -> Option<SiteId> {
///         let office = self.office.get(&self.me)?;
///         Some(SiteId::named(ctx.root(), office))
///     }
///
///     fn shares_site(
///         &self,
///         peer: EndpointId,
///         _link: &LinkView<'_>,
///         _ctx: &SiteContext<'_>,
///     ) -> bool {
///         self.office.get(&peer).is_some() && self.office.get(&peer) == self.office.get(&self.me)
///     }
/// }
/// ```
pub trait SiteRule: Debug + Send + Sync + 'static {
    /// Returns this node's site in the peer group, or `None` to plan alone.
    fn local_site(&self, ctx: &SiteContext<'_>) -> Option<SiteId>;

    /// Reports whether `peer`, a member whose hint names this node's site, shares it.
    fn shares_site(&self, peer: EndpointId, link: &LinkView<'_>, ctx: &SiteContext<'_>) -> bool;
}

/// The built-in [`SiteRule`]: one public IPv4 address is one site, and a direct LAN path proves it.
///
/// The site is the smallest public IPv4 address iroh observed for this node,
/// hashed with the root. Without one the node plans alone.
///
/// A peer shares the site while the connection sends over a direct path to
/// a LAN address: private or link-local IPv4, link-local IPv6, `fd00::/8`,
/// loopback, or a global IPv6 address in one of this node's `/64`s. Relay
/// paths, carrier-grade NAT, Tailscale's ranges, `fc00::/8`, Teredo and 6to4
/// do not count.
///
/// An address cannot tell a LAN from a VPN, cloud network, container bridge,
/// shared Wi-Fi or a `/64` a provider shares between customers, so the rule
/// admits members reached directly over any of those. It also admits a
/// distant member that receives at a LAN address, such as through a UDP
/// forwarder there, and, behind a NAT or proxy that rewrites inbound source
/// addresses into private space, every member that reaches the node
/// directly. Port forwards with masquerading, rootless container port
/// publishing and Kubernetes services with the `Cluster` traffic policy do
/// that. An application in such a deployment passes its own [`SiteRule`].
#[derive(Debug, Clone, Copy, Default)]
pub struct DirectLan;

impl SiteRule for DirectLan {
    fn local_site(&self, ctx: &SiteContext<'_>) -> Option<SiteId> {
        let addr = public_v4(ctx.addr().ip_addrs().map(|addr| addr.ip()))?;
        Some(SiteId::public(ctx.root(), addr))
    }

    fn shares_site(&self, _peer: EndpointId, link: &LinkView<'_>, ctx: &SiteContext<'_>) -> bool {
        // TODO(upstream): the own addresses come from `watch_addr()`, which
        // mixes interface addresses with relay-reported (QAD) and port-mapped
        // ones, so a lying iroh relay could name a /64. An iroh accessor that
        // keeps `DirectAddrType` would let us count only the local ones.
        link.direct_ip().is_some_and(|addr| {
            is_lan(addr) || on_own_subnet(addr, ctx.addr().ip_addrs().map(|own| own.ip()))
        })
    }
}

/// Returns the smallest public IPv4 address of `addrs`.
///
/// The benchmarking range 198.18.0.0/15 counts as public, as network labs use it.
fn public_v4(addrs: impl IntoIterator<Item = IpAddr>) -> Option<Ipv4Addr> {
    addrs
        .into_iter()
        .filter_map(|addr| match addr {
            IpAddr::V4(addr) => Some(addr),
            IpAddr::V6(addr) => addr.to_ipv4_mapped(),
        })
        .filter(|addr| is_public(*addr))
        .min()
}

/// Reports whether `addr` is a public IPv4 address, as [`public_v4`] counts them.
fn is_public(addr: Ipv4Addr) -> bool {
    !(addr.is_private()
        || addr.is_loopback()
        || addr.is_link_local()
        || addr.is_unspecified()
        || addr.is_broadcast()
        || addr.is_multicast()
        || is_carrier_nat(addr))
}

/// Reports whether `addr` lies in carrier-grade NAT's shared range, 100.64.0.0/10.
fn is_carrier_nat(addr: Ipv4Addr) -> bool {
    let [first, second, ..] = addr.octets();
    first == 100 && (second & 0b1100_0000) == 64
}

/// Reports whether `addr` is a LAN address, as [`DirectLan`] counts them.
fn is_lan(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(addr) => addr.is_private() || addr.is_link_local() || addr.is_loopback(),
        IpAddr::V6(addr) => match addr.to_ipv4_mapped() {
            Some(addr) => is_lan(IpAddr::V4(addr)),
            None => {
                let [first, second, third, ..] = addr.segments();
                let tailscale = (first, second, third) == (0xfd7a, 0x115c, 0xa1e0);
                let assigned_ula = first & 0xff00 == 0xfd00;
                addr.is_loopback() || addr.is_unicast_link_local() || (assigned_ula && !tailscale)
            }
        },
    }
}

/// Reports whether `addr` is a global unicast IPv6 address in the `/64` subnet of one of `own`.
fn on_own_subnet(addr: IpAddr, own: impl IntoIterator<Item = IpAddr>) -> bool {
    let IpAddr::V6(addr) = addr else {
        return false;
    };
    is_global_unicast(addr)
        && own.into_iter().any(|own| match own {
            IpAddr::V6(own) => subnet(own) == subnet(addr),
            IpAddr::V4(_) => false,
        })
}

/// Reports whether `addr` is a global unicast address whose `/64` may be one link.
///
/// Leaves out Teredo and 6to4, whose `/64`s hold the clients of one relay.
fn is_global_unicast(addr: Ipv6Addr) -> bool {
    let [first, second, ..] = addr.segments();
    let teredo = (first, second) == (0x2001, 0);
    first & 0xe000 == 0x2000 && !teredo && first != 0x2002
}

/// Returns the `/64` subnet prefix of `addr`.
fn subnet(addr: Ipv6Addr) -> [u16; 4] {
    let [a, b, c, d, ..] = addr.segments();
    [a, b, c, d]
}

#[cfg(test)]
mod tests {
    use iroh::{RelayUrl, SecretKey};

    use super::*;

    fn ip(addr: &str) -> IpAddr {
        addr.parse().expect("an address")
    }

    fn root(root: &str) -> Path {
        Path::new(root).expect("a path")
    }

    #[test]
    fn non_public_addresses_are_left_out() {
        for addr in [
            "10.0.0.1",
            "172.16.4.2",
            "192.168.1.10",
            "100.64.0.1",
            "100.127.255.254",
            "169.254.3.3",
            "127.0.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
        ] {
            assert_eq!(public_v4([ip(addr)]), None, "{addr}");
        }
        assert!(public_v4([ip("::1"), ip("fe80::1")]).is_none());
    }

    #[test]
    fn the_smallest_public_address_wins() {
        let addrs = [
            ip("192.168.1.10"),
            ip("203.0.113.9"),
            ip("198.18.0.7"),
            ip("100.128.0.1"),
        ];
        assert_eq!(public_v4(addrs), Some(Ipv4Addr::new(100, 128, 0, 1)));
        assert_eq!(
            public_v4([ip("::ffff:198.18.0.7")]),
            Some(Ipv4Addr::new(198, 18, 0, 7)),
            "an IPv4-mapped address counts"
        );
        assert_eq!(public_v4([ip("10.1.2.3"), ip("2001:db8::1")]), None);
    }

    #[test]
    fn one_address_in_two_peer_groups_gives_two_sites() {
        let addr = Ipv4Addr::new(198, 18, 0, 7);
        let (one, two) = (root("one"), root("two"));
        assert_eq!(SiteId::public(&one, addr), SiteId::public(&one, addr));
        assert_ne!(SiteId::public(&one, addr), SiteId::public(&two, addr));
        assert_ne!(
            SiteId::public(&one, addr),
            SiteId::public(&one, Ipv4Addr::new(198, 18, 0, 8))
        );
    }

    #[test]
    fn a_named_site_is_stable_and_salted_by_the_root() {
        let party = root("party");
        assert_eq!(SiteId::named(&party, "lab"), SiteId::named(&party, "lab"));
        assert_ne!(
            SiteId::named(&party, "lab"),
            SiteId::named(&party, "office")
        );
        assert_ne!(
            SiteId::named(&party, "lab"),
            SiteId::named(&root("other"), "lab")
        );
        // A name never collides with the address that spells the same bytes.
        let addr = Ipv4Addr::new(108, 97, 98, 0);
        assert_ne!(SiteId::named(&party, "lab\0"), SiteId::public(&party, addr));
    }

    #[test]
    fn direct_lan_names_the_site_by_the_public_address() {
        let party = root("party");
        let id = SecretKey::generate().public();
        let behind_nat = EndpointAddr::from_parts(
            id,
            [
                TransportAddr::Ip("192.168.1.10:4433".parse().expect("addr")),
                TransportAddr::Ip("198.18.0.7:61000".parse().expect("addr")),
            ],
        );
        assert_eq!(
            DirectLan.local_site(&SiteContext::new(&party, &behind_nat)),
            Some(SiteId::public(&party, Ipv4Addr::new(198, 18, 0, 7)))
        );
        let private_only = EndpointAddr::from_parts(
            id,
            [TransportAddr::Ip(
                "192.168.1.10:4433".parse().expect("addr"),
            )],
        );
        assert_eq!(
            DirectLan.local_site(&SiteContext::new(&party, &private_only)),
            None
        );
    }

    #[test]
    fn direct_lan_shares_a_site_only_over_a_direct_local_path() {
        let party = root("party");
        let addr = EndpointAddr::from_parts(SecretKey::generate().public(), []);
        let ctx = SiteContext::new(&party, &addr);
        let peer = SecretKey::generate().public();
        let shares = |selected: Option<TransportAddr>| {
            DirectLan.shares_site(peer, &LinkView::new(selected.as_ref()), &ctx)
        };
        for local in [
            "192.168.1.20:4433",
            "10.0.0.2:1",
            "172.31.0.9:1",
            "169.254.1.1:1",
            "127.0.0.1:1",
            "[::1]:1",
            "[fd12:3456::1]:1",
            "[fe80::1]:1",
            "[::ffff:192.168.1.20]:1",
        ] {
            let selected = TransportAddr::Ip(local.parse().expect("addr"));
            assert!(shares(Some(selected)), "{local}");
        }
        for remote in [
            "203.0.113.9:1",
            "100.64.0.1:1",
            "100.101.102.103:1",
            "[2001:db8::1]:1",
            "[fd7a:115c:a1e0::1]:1",
            "[fc00::1]:1",
            "[fcab:cdef::1]:1",
        ] {
            let selected = TransportAddr::Ip(remote.parse().expect("addr"));
            assert!(!shares(Some(selected)), "{remote}");
        }
        let relay: RelayUrl = "https://relay.example./".parse().expect("a url");
        assert!(
            !shares(Some(TransportAddr::Relay(relay))),
            "an iroh relay path"
        );
        assert!(!shares(None), "no connection");
    }

    #[test]
    fn direct_lan_shares_a_site_over_a_global_ipv6_path_in_its_own_subnet() {
        let party = root("party");
        let own = EndpointAddr::from_parts(
            SecretKey::generate().public(),
            [
                TransportAddr::Ip("192.168.1.10:4433".parse().expect("addr")),
                TransportAddr::Ip("[2001:db8:1:2::10]:4433".parse().expect("addr")),
                TransportAddr::Ip("[fe80::10]:4433".parse().expect("addr")),
            ],
        );
        let ctx = SiteContext::new(&party, &own);
        let peer = SecretKey::generate().public();
        let shares = |selected: &str| {
            let selected = TransportAddr::Ip(selected.parse().expect("addr"));
            DirectLan.shares_site(peer, &LinkView::new(Some(&selected)), &ctx)
        };
        assert!(shares("[2001:db8:1:2::20]:1"), "a peer in this node's /64");
        assert!(shares("[2001:db8:1:2:abcd:ef01:2345:6789]:1"));
        for remote in [
            "[2001:db8:1:3::20]:1",
            "[2001:db8:2:2::20]:1",
            "[2a00:1450::1]:1",
            "[fc00::20]:1",
            "[fd7a:115c:a1e0::20]:1",
        ] {
            assert!(!shares(remote), "{remote}");
        }
        let v4_only = EndpointAddr::from_parts(
            SecretKey::generate().public(),
            [TransportAddr::Ip(
                "192.168.1.10:4433".parse().expect("addr"),
            )],
        );
        let selected = TransportAddr::Ip("[2001:db8:1:2::20]:1".parse().expect("addr"));
        assert!(
            !DirectLan.shares_site(
                peer,
                &LinkView::new(Some(&selected)),
                &SiteContext::new(&party, &v4_only)
            ),
            "no own address in the peer's /64"
        );
    }

    #[test]
    fn only_a_global_unicast_address_counts_for_the_subnet() {
        let own = [
            ip("fd7a:115c:a1e0::1"),
            ip("fc00::1"),
            ip("::ffff:10.0.0.1"),
        ];
        for (addr, own) in [
            ("fd7a:115c:a1e0::2", own[0]),
            ("fc00::2", own[1]),
            ("::ffff:10.0.0.2", own[2]),
        ] {
            assert!(!on_own_subnet(ip(addr), [own]), "{addr}");
        }
        assert!(on_own_subnet(ip("2001:db8::2"), [ip("2001:db8::1")]));
        for (addr, own) in [
            ("2001:0:4136:e378:8000::2", "2001:0:4136:e378:8000::1"),
            ("2002:c000:204::2", "2002:c000:204::1"),
            ("64:ff9b::c000:202", "64:ff9b::c000:201"),
        ] {
            assert!(!on_own_subnet(ip(addr), [ip(own)]), "{addr}");
        }
        assert!(!on_own_subnet(ip("10.0.0.2"), [ip("10.0.0.1")]));
    }
}
