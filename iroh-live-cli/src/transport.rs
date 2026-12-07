//! Shared transport setup: binding, subscribing, and advertising.

use std::{ops::Deref, sync::Arc, time::Duration};

use iroh::{EndpointId, protocol::Router};
use iroh_live::{
    BroadcastTicket, EndpointConfig, Mdns, Node, RelayConfig, RelayLink, RelayStatus, Subscription,
    layout::LiveLayout,
    media::{RemoteBroadcast, SubscriptionExt},
    node::Refusal,
};
use n0_error::Result;
use n0_watcher::Watcher;
use tracing::{info, warn};

use crate::args::TransportArgs;

/// How long a window waits for a peer before giving up.
///
/// Covers a dial that never completes and a catalog that never arrives. A
/// window cannot be interrupted like a terminal, so `irl call` and `irl room`
/// stop waiting.
pub(crate) const PEER_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a shutdown waits for the endpoint to close.
///
/// Closing the endpoint waits until every peer has acknowledged that its
/// connection closed. A live peer does so within a round trip. A peer that
/// vanished never does, and the endpoint then waits out the drain period,
/// which took up to five seconds in tests against a killed peer. Such a peer
/// learns nothing from the wait.
const ENDPOINT_CLOSE: Duration = Duration::from_secs(2);

/// How long a subscription waits before saying nothing arrived yet.
///
/// It keeps waiting afterwards, since starting a subscriber before its
/// publisher is normal.
const QUIET_SUBSCRIBE: Duration = Duration::from_secs(10);

/// A live node and the router on its endpoint.
///
/// Shared by the windows of a command, and shut down by whichever ends it.
pub(crate) type SharedNode = Arc<Bound>;

/// A node and its router, which accepts the node's sessions if it serves.
///
/// A node that does not serve gets a router with nothing mounted, so that
/// [`shutdown`](Self::shutdown) closes the endpoint either way.
#[derive(Debug)]
pub(crate) struct Bound {
    pub(crate) node: Node,
    pub(crate) router: Router,
}

impl Bound {
    /// Shuts the node down, then the router and the endpoint.
    ///
    /// Waits at most [`ENDPOINT_CLOSE`] for the endpoint to close.
    pub(crate) async fn shutdown(&self) {
        // The router shuts down only the handlers mounted on it.
        crate::shutdown::step("shutting the node down");
        self.node.shutdown().await;
        crate::shutdown::step("closing the endpoint");
        match tokio::time::timeout(ENDPOINT_CLOSE, self.router.shutdown()).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => warn!(
                error = format_args!("{err:#}"),
                "the router failed to shut down"
            ),
            Err(_) => info!(
                waited = ?ENDPOINT_CLOSE,
                "stopped waiting for peers to acknowledge the closed connections"
            ),
        }
    }
}

impl Deref for Bound {
    type Target = Node;

    fn deref(&self) -> &Node {
        &self.node
    }
}

/// Whether a node accepts sessions that peers open to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Inbound {
    /// Accepts subscribers, and announces itself over mDNS.
    Accept,
    /// Only dials out, and only looks others up over mDNS.
    Refuse,
}

/// Binds an endpoint and starts the MoQ transport on it.
pub(crate) async fn bind_node(inbound: Inbound) -> Result<SharedNode> {
    bind_node_with(EndpointConfig::from_env()?, inbound).await
}

/// Binds an endpoint for `args`, with the stored key `--key` names if set.
pub(crate) async fn bind_transport(args: &TransportArgs) -> Result<SharedNode> {
    let config = match &args.key {
        Some(name) => {
            EndpointConfig::default().with_secret_key(crate::keys::stored_secret_key(name)?)
        }
        None => EndpointConfig::from_env()?,
    };
    bind_node_with(config, args.inbound()).await
}

/// Binds an endpoint with `config` and starts the MoQ transport on it.
///
/// A ticket carries no addresses, so the endpoint uses mDNS on top of the
/// preset's pkarr and DNS lookup.
pub(crate) async fn bind_node_with(config: EndpointConfig, inbound: Inbound) -> Result<SharedNode> {
    let mdns = match inbound {
        Inbound::Accept => Mdns::Announce,
        Inbound::Refuse => Mdns::Lookup,
    };
    let endpoint = config.with_mdns(mdns).bind().await?;
    let node = Node::new(endpoint.clone(), LiveLayout::default().config());
    let router = Router::builder(endpoint);
    let router = match inbound {
        Inbound::Accept => node.mount(router),
        Inbound::Refuse => router,
    };
    let router = router.spawn();
    Ok(Arc::new(Bound { node, router }))
}

/// Runs `setup` against a bound endpoint, closing it if the setup fails.
///
/// A [`Bound`] dropped without [`Bound::shutdown`] leaves its peers to time
/// out.
pub(crate) async fn with_node<T>(
    node: SharedNode,
    setup: impl AsyncFnOnce(&SharedNode) -> Result<T>,
) -> Result<(SharedNode, T)> {
    match setup(&node).await {
        Ok(value) => Ok((node, value)),
        Err(err) => {
            node.shutdown().await;
            Err(err)
        }
    }
}

/// A subscription and the media broadcast read through it.
#[derive(Debug, Clone)]
pub(crate) struct Subscribed {
    /// The subscription the broadcast arrives over.
    pub(crate) subscription: Subscription,
    pub(crate) broadcast: RemoteBroadcast,
}

impl Subscribed {
    /// Starts reading `subscription`'s broadcast.
    ///
    /// [`crate::playback::catalog`] waits for the catalog.
    pub(crate) fn open(subscription: Subscription) -> Self {
        let broadcast = subscription.remote_broadcast();
        Self {
            subscription,
            broadcast,
        }
    }

    /// Closes the session that served the broadcast.
    ///
    /// The session is shared with everything else open to the same peer, so
    /// only a command that reads nothing else from the peer calls this. A room
    /// tile or a call must not: other tiles, the chat or the next call use the
    /// same session.
    pub(crate) fn close(&self) {
        if let Some(session) = self.subscription.session() {
            session.close(moq_net::Error::Cancel);
        }
    }
}

/// Returns the progress line for watching `ticket`, without the ticket's token.
///
/// The token is the viewer's credential, and output is often captured.
fn connecting(ticket: &BroadcastTicket) -> String {
    let shown = ticket.without_token();
    match ticket.relay() {
        Some(relay) => format!(
            "connecting to {shown} through media relay {} ...",
            relay.fmt_short()
        ),
        None => format!("connecting to {shown} ..."),
    }
}

/// Subscribes to `ticket`, printing progress.
///
/// Prints a notice if the broadcast takes long to appear. Returns once a route
/// is found, before the catalog arrives.
pub(crate) async fn subscribe(node: &Node, ticket: &BroadcastTicket) -> Result<Subscribed> {
    println!("{}", connecting(ticket));
    let mut subscribing = std::pin::pin!(async {
        let subscription = node.subscribe_ticket(ticket).await?;
        n0_error::Ok(Subscribed::open(subscription))
    });

    let sub = match tokio::time::timeout(QUIET_SUBSCRIBE, subscribing.as_mut()).await {
        Ok(result) => result?,
        Err(_) => {
            warn!(
                peer = %ticket.peer().fmt_short(),
                broadcast = %ticket.path(),
                seconds = QUIET_SUBSCRIBE.as_secs(),
                "still waiting for the broadcast"
            );
            println!(
                "still waiting for '{}' on {}: is the publisher running? \
                 press Ctrl+C to give up",
                ticket.path(),
                ticket.peer().fmt_short()
            );
            subscribing.await?
        }
    };
    info!(
        peer = %ticket.peer().fmt_short(),
        broadcast = %ticket.path(),
        path = %sub.subscription.path(),
        "subscribed"
    );
    Ok(sub)
}

/// Advertises this node's broadcast and returns its ticket.
///
/// Prints the ticket unless nothing can reach the broadcast, and attaches the
/// media relay if one was named. The ticket then names the media relay, and
/// the viewer token if one was given.
pub(crate) fn advertise(node: &Node, args: &TransportArgs) -> Result<String> {
    let mut ticket = LiveLayout::default().ticket(node.id(), &args.name)?;
    if let Some(relay) = args.relay {
        ticket = ticket.with_relay(relay);
    }
    if let Some(token) = args.viewer_token()? {
        ticket = ticket.with_token(token)?;
    }
    match (args.no_serve, args.relay) {
        (true, None) => warn!(
            "--no-serve without --relay: nothing can reach this broadcast, since \
             this node neither accepts subscribers nor pushes to a media relay"
        ),
        (no_serve, relay) => {
            if no_serve {
                println!("not serving: viewers reach this broadcast through the media relay");
            } else if relay.is_some() {
                println!("viewers of this ticket watch through the media relay");
            }
            println!("publishing at {ticket}");
            print_qr(&ticket.to_qr_string(), args.no_qr);
        }
    }

    if let Some(relay) = args.relay {
        let link = attach_relay(node, relay, &args.name, args.relay_token()?)?;
        exit_on_refusal(link, relay);
    }
    Ok(ticket.to_string())
}

/// Attaches to `relay`, presenting `token` if set, and redialing it if the session drops.
///
/// The media relay receives every public broadcast of this node. The link does not
/// consume, or it would mirror the media relay's whole namespace into the route table.
fn attach_relay(
    node: &Node,
    relay: EndpointId,
    name: &str,
    token: Option<moq_net::auth::Token>,
) -> Result<RelayLink> {
    let mut config = RelayConfig::iroh(relay).with_consume(false);
    if let Some(token) = token {
        config = config.with_token(token);
    }
    let link = node.attach_relay(config)?;
    let path = LiveLayout::default()
        .ticket(node.id(), name)?
        .path()
        .clone();
    info!(relay = %relay.fmt_short(), %path, "pushing to media relay");
    println!("pushing to media relay {relay}: viewers find the broadcast there at {path}");
    Ok(link)
}

/// Ends the process with an error once `relay` refuses the link's token for good.
///
/// A refused link would otherwise redial in silence, which looks like a
/// relay that is down. An expired token ends it at once. Any other refusal
/// ends it only once it lasted [`LASTING_REFUSAL`], since a relay may refuse
/// for a moment while its keys change, and the link redials meanwhile.
fn exit_on_refusal(link: RelayLink, relay: EndpointId) {
    tokio::spawn(async move {
        let mut status = link.status();
        let mut refusals = Refusals::default();
        loop {
            let current = status.get();
            let Some(exit_at) = refusals.exit_at(current, tokio::time::Instant::now()) else {
                if status.updated().await.is_err() {
                    return;
                }
                continue;
            };
            tokio::select! {
                () = tokio::time::sleep_until(exit_at) => {}
                updated = status.updated() => {
                    if updated.is_err() {
                        return;
                    }
                    continue;
                }
            }
            let why = match current {
                RelayStatus::Refused(Refusal::Expired) => "the token expired; sign a fresh one",
                _ => {
                    "it admits only token holders, and does not accept this token, or there \
                     is none; pass one with --relay-token-file"
                }
            };
            warn!(relay = %relay.fmt_short(), status = ?current, "the relay refused the token");
            eprintln!("error: relay {relay} refused this node: {why}");
            crate::shutdown::exit_at_once(1);
        }
    });
}

/// How long a relay's refusal of the token, other than as expired, must last before `irl publish` exits.
///
/// Longer than a few redials with the link's backoff.
const LASTING_REFUSAL: Duration = Duration::from_secs(10);

/// Tracks a relay link's refusals, to tell a lasting one from a passing one.
#[derive(Debug, Default)]
struct Refusals {
    /// When the link started reporting a refusal without a status in between.
    since: Option<tokio::time::Instant>,
}

impl Refusals {
    /// Records that the link reports `status` at `now`, and returns when to exit if it stays.
    ///
    /// An expired token exits at once, any other refusal once it lasted
    /// [`LASTING_REFUSAL`], and any other status not at all.
    fn exit_at(
        &mut self,
        status: RelayStatus,
        now: tokio::time::Instant,
    ) -> Option<tokio::time::Instant> {
        match status {
            RelayStatus::Refused(Refusal::Expired) => Some(now),
            RelayStatus::Refused(_) => Some(*self.since.get_or_insert(now) + LASTING_REFUSAL),
            _ => {
                self.since = None;
                None
            }
        }
    }
}

/// Prints a QR code of `ticket`, unless `no_qr` suppresses it.
///
/// The code holds the uppercase form, which QR's alphanumeric mode packs
/// into fewer modules, and which parses as the lowercase form does. A
/// failure is only logged.
pub(crate) fn print_qr(ticket: &str, no_qr: bool) {
    if !no_qr && let Err(err) = qr2term::print_qr(ticket.to_ascii_uppercase()) {
        warn!(error = %err, "could not print the QR code");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refusal that passes, as while a relay's key file is rewritten, does not exit; a lasting one or an expired token does.
    #[test]
    fn only_a_lasting_refusal_exits() {
        let start = tokio::time::Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let refused = RelayStatus::Refused(Refusal::Unauthorized);
        let mut refusals = Refusals::default();
        assert_eq!(refusals.exit_at(RelayStatus::Connected, at(0)), None);
        assert_eq!(
            refusals.exit_at(refused, at(1)),
            Some(at(1) + LASTING_REFUSAL)
        );
        // Still refused on a redial: the deadline stays where it was.
        assert_eq!(
            refusals.exit_at(refused, at(3)),
            Some(at(1) + LASTING_REFUSAL)
        );
        // A redial that is not refused, such as while the relay cannot read
        // its keys, starts over.
        assert_eq!(refusals.exit_at(RelayStatus::Reconnecting, at(4)), None);
        assert_eq!(
            refusals.exit_at(refused, at(5)),
            Some(at(5) + LASTING_REFUSAL)
        );
        assert_eq!(refusals.exit_at(RelayStatus::Connected, at(6)), None);
        assert_eq!(
            refusals.exit_at(RelayStatus::Refused(Refusal::Expired), at(7)),
            Some(at(7))
        );
    }

    #[test]
    fn the_progress_line_leaves_out_the_tickets_token() {
        let peer = iroh::SecretKey::generate().public();
        let direct = LiveLayout::default()
            .ticket(peer, "cam")
            .expect("a ticket")
            .with_token("a.signed.jwt".parse().expect("a token"))
            .expect("a short token");
        let relayed = direct
            .clone()
            .with_relay(iroh::SecretKey::generate().public());
        for ticket in [direct, relayed] {
            let line = connecting(&ticket);
            assert!(!line.contains(&ticket.to_string()), "{line}");
            assert!(line.contains(&ticket.without_token().to_string()), "{line}");
        }
    }
}
