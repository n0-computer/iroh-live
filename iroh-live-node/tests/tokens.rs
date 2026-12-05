//! Tokens: a device publishes into another node's space on a delegated rcan capability.

mod common;

use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use common::{Peer, dial_refused, eventually, publish, read_counter, stays_pending, step};
use ed25519_dalek::SigningKey;
use iroh::EndpointId;
use iroh_live_node::{
    Audience, ConnectOptions, Direction, Error, Grant, Node, NodeConfig, Reach, Session,
    policy::{self, Authorization, Decision, Open, PeerRequest, Policy, Rejection},
};
use moq_ext_access::policy::{Chain, Closed, MoqCapability, RcanVerifier, Verify};
use moq_net::auth::Token;
use n0_future::task::AbortOnDropHandle;
use n0_tracing_test::traced_test;
use n0_watcher::Watcher;

/// Returns the key of the account whose space alice's node shares.
fn alice_account() -> SigningKey {
    SigningKey::from_bytes(&[1; 32])
}

/// Returns the key of bob's account, which delegates to bob's device.
fn bob_account() -> SigningKey {
    SigningKey::from_bytes(&[2; 32])
}

/// Returns a node configuration that verifies chains of alice's account.
///
/// Peers without a token may subscribe.
fn alice_config() -> NodeConfig {
    let verifier = RcanVerifier::new(alice_account().verifying_key()).with_root(spaces_alice());
    NodeConfig::default()
        .with_policy(Verify::new(verifier).with_fallback(Open(Grant::subscribe_only())))
}

/// Returns the space alice's node shares.
fn spaces_alice() -> moq_net::Prefix {
    "spaces/alice".parse().expect("a prefix")
}

/// Returns a chain from alice's account through bob's to `device`, valid for `valid`.
fn chain_to(device: &Peer, valid: Duration) -> String {
    let capability = MoqCapability::new().with_publish(spaces_alice());
    let now = std::time::SystemTime::now();
    Chain::issue(
        &alice_account(),
        bob_account().verifying_key(),
        &capability,
        now + Duration::from_secs(3600),
    )
    .delegate(
        &bob_account(),
        device.id().as_verifying_key(),
        None,
        now + valid,
    )
    .expect("bob holds the chain")
    .to_token()
}

/// Spawns alice with `config`, and bob: a plain node, or with `spawned` one with the default policy of `Peer::spawn`.
async fn pair(config: NodeConfig, spawned: bool) -> (Peer, Peer) {
    let alice = Peer::bare(config).await;
    let bob = match spawned {
        true => Peer::spawn().await,
        false => Peer::bare(NodeConfig::default()).await,
    };
    (alice, bob)
}

/// Shuts `alice` and `bob` down.
async fn shut_down(alice: &Peer, bob: &Peer) {
    alice.shutdown().await;
    bob.shutdown().await;
}

/// Connects `from` to `to` presenting `token`.
async fn connect_with_token(from: &Peer, to: &Peer, token: String) -> Result<(), Error> {
    let options = ConnectOptions::default().with_token(token.parse().expect("a token"));
    step(
        "connect",
        from.node.connect_with(to.endpoint.addr(), options),
    )
    .await
    .map(drop)
}

/// Waits until `node` stores an authorization for `peer`, and returns it.
async fn admitted(node: &Peer, peer: &Peer) -> Authorization {
    eventually("the session registers", || {
        node.node.authorization_for(peer.id()).is_some()
    })
    .await;
    node.node
        .authorization_for(peer.id())
        .expect("an authorization")
}

#[tokio::test]
#[traced_test]
async fn a_delegated_device_publishes_into_the_space() {
    let (alice, bob) = pair(alice_config(), true).await;
    let cam = publish(&bob.node, "spaces/alice/bob/cam", Audience::Granted).expect("publish");
    let elsewhere = publish(&bob.node, "spaces/carol/cam", Audience::Granted).expect("publish");

    connect_with_token(&bob, &alice, chain_to(&bob, Duration::from_secs(3600)))
        .await
        .expect("the chain admits bob's device");
    let grant = admitted(&alice, &bob).await.grant;
    assert!(grant.allows_publish("spaces/alice/bob/cam"));
    assert!(!grant.allows_publish("spaces/carol/cam"));

    let subscription = step(
        "alice reads bob's cam",
        alice.node.subscribe(cam.path(), Reach::Direct(bob.id())),
    )
    .await
    .expect("within the capability");
    read_counter(&subscription.broadcast()).await;
    let err = step(
        "outside the capability",
        alice
            .node
            .subscribe(elsewhere.path(), Reach::Direct(bob.id())),
    )
    .await
    .expect_err("resolved a path outside the capability");
    assert!(matches!(err, Error::NotGranted { .. }), "{err:#}");

    shut_down(&alice, &bob).await;
}

#[tokio::test]
#[traced_test]
async fn a_chain_presented_by_another_device_is_refused() {
    let (alice, bob) = pair(alice_config(), true).await;
    let mallory = Peer::spawn().await;
    match connect_with_token(&mallory, &alice, chain_to(&bob, Duration::from_secs(3600))).await {
        Err(err) => assert!(matches!(err, Error::Refused { .. }), "{err:#}"),
        Ok(()) => {
            eventually("alice drops mallory", || {
                alice.node.authorization_for(mallory.id()).is_none()
                    && alice
                        .node
                        .sessions()
                        .get()
                        .iter()
                        .all(|session| session.peer() != mallory.id())
            })
            .await;
        }
    }
    shut_down(&alice, &bob).await;
    mallory.shutdown().await;
}

#[tokio::test]
#[traced_test]
async fn an_expired_delegation_narrows_the_device_to_the_fallback() {
    let (alice, bob) = pair(alice_config(), true).await;
    connect_with_token(&bob, &alice, chain_to(&bob, Duration::from_secs(2)))
        .await
        .expect("admitted while the chain is valid");
    let authorization = admitted(&alice, &bob).await;
    assert!(authorization.grant.allows_publish("spaces/alice/bob/cam"));
    assert!(
        authorization.expires.is_some(),
        "the chain's expiry is kept"
    );

    eventually("the grant narrows to the fallback", || {
        alice.node.authorization_for(bob.id()) == Some(Authorization::from(Grant::subscribe_only()))
    })
    .await;
    assert!(
        alice
            .node
            .sessions()
            .get()
            .iter()
            .any(|session| session.peer() == bob.id()),
        "narrowed, not closed"
    );

    shut_down(&alice, &bob).await;
}

/// A policy that counts the decisions of the one it wraps.
#[derive(Debug)]
struct Counted<T> {
    inner: T,
    decisions: Arc<AtomicUsize>,
}

impl<T: Policy<EndpointId>> Policy<EndpointId> for Counted<T> {
    async fn decide(&self, request: &PeerRequest) -> Decision {
        let decision = self.inner.decide(request).await;
        self.decisions.fetch_add(1, Ordering::SeqCst);
        decision
    }
}

/// A token widens only the session that presented it, and its re-decide verifies it again.
///
/// Alice dials the device first, so that session holds the token-less
/// fallback. The device's own session with the chain gets the delegated
/// scope, and keeps it when alice decides every session again.
#[tokio::test]
#[traced_test]
async fn a_token_widens_only_its_own_session_and_survives_a_reauthorize() {
    let decisions = Arc::new(AtomicUsize::new(0));
    let verifier = RcanVerifier::new(alice_account().verifying_key()).with_root(spaces_alice());
    let alice = Peer::bare(NodeConfig::default().with_policy(Counted {
        inner: Verify::new(verifier).with_fallback(Open(Grant::subscribe_only())),
        decisions: decisions.clone(),
    }))
    .await;
    let bob = Peer::spawn().await;
    let dialed = step("alice dials bob", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("a dial carries no token, so the fallback admits");
    assert_eq!(dialed.grant(), Grant::subscribe_only());

    // Bob's device opens a session of its own with the chain.
    let tokened = Node::new(bob.endpoint.clone(), NodeConfig::default());
    let options = ConnectOptions::default().with_token(
        chain_to(&bob, Duration::from_secs(3600))
            .parse()
            .expect("a token"),
    );
    step(
        "bob presents the chain",
        tokened.connect_with(alice.endpoint.addr(), options),
    )
    .await
    .expect("admitted");
    let with_token = || {
        alice
            .node
            .sessions()
            .get()
            .into_iter()
            .find(|session| session.peer() == bob.id() && session.request().token().is_some())
    };
    eventually("alice registers the session with the chain", || {
        with_token().is_some()
    })
    .await;
    let with_token = with_token().expect("the session with the chain");
    assert!(with_token.grant().allows_publish("spaces/alice/bob/cam"));
    assert_eq!(dialed.grant(), Grant::subscribe_only(), "the dial stays");

    let before = decisions.load(Ordering::SeqCst);
    alice.node.reauthorize(bob.id());
    eventually("alice decides both sessions again", || {
        decisions.load(Ordering::SeqCst) >= before + 2
    })
    .await;
    assert!(
        with_token.grant().allows_publish("spaces/alice/bob/cam"),
        "the re-decide verified the chain again"
    );
    assert_eq!(dialed.grant(), Grant::subscribe_only());

    tokened.shutdown().await;
    shut_down(&alice, &bob).await;
}

/// Returns a node that admits only peers presenting a chain of alice's account.
fn closed_config() -> NodeConfig {
    let verifier = RcanVerifier::new(alice_account().verifying_key());
    NodeConfig::default().with_policy(Verify::new(verifier).with_fallback(Closed))
}

/// Returns a chain from alice's account to `viewer`, to subscribe to what `publisher` publishes.
fn viewer_token(viewer: &Peer, publisher: &Peer) -> Token {
    viewer_token_under(viewer, &format!("live/{}", publisher.id()))
}

/// Returns a chain from alice's account to `viewer`, to subscribe beneath `prefix`.
fn viewer_token_under(viewer: &Peer, prefix: &str) -> Token {
    let prefix: moq_net::Prefix = prefix.parse().expect("a prefix");
    let capability = MoqCapability::new().with_subscribe(prefix);
    Chain::issue(
        &alice_account(),
        viewer.id().as_verifying_key(),
        &capability,
        std::time::SystemTime::now() + Duration::from_secs(3600),
    )
    .to_token()
    .parse()
    .expect("a token")
}

/// A direct ticket's token reaches the publisher, which admits no viewer without one.
#[tokio::test]
#[traced_test]
async fn a_direct_ticket_presents_its_token() {
    let (alice, bob) = pair(closed_config(), false).await;
    let mallory = Peer::bare(NodeConfig::default()).await;
    let cam = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");

    let ticket = cam
        .ticket()
        .with_token(viewer_token(&bob, &alice))
        .expect("a short token");
    let subscription = step("bob subscribes", bob.node.subscribe_ticket(&ticket))
        .await
        .expect("the token admits bob");
    read_counter(&subscription.broadcast()).await;

    let err = step(
        "mallory subscribes",
        mallory.node.subscribe_ticket(&cam.ticket()),
    )
    .await
    .expect_err("admitted without a token");
    assert!(matches!(err, Error::Refused { .. }), "{err:#}");

    shut_down(&alice, &bob).await;
    mallory.shutdown().await;
}

/// A publisher that wants no token serves a ticket that carries one.
#[tokio::test]
#[traced_test]
async fn a_publisher_without_a_policy_ignores_a_tickets_token() {
    let (alice, bob) = pair(NodeConfig::default(), false).await;
    let cam = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");

    let ticket = cam
        .ticket()
        .with_token(viewer_token(&bob, &alice))
        .expect("a short token");
    let subscription = step("bob subscribes", bob.node.subscribe_ticket(&ticket))
        .await
        .expect("the token is ignored");
    read_counter(&subscription.broadcast()).await;

    shut_down(&alice, &bob).await;
}

/// A token the application presents replaces a session with the publisher that did not present it.
#[tokio::test]
#[traced_test]
async fn an_own_token_replaces_a_session_without_it() {
    let verifier = RcanVerifier::new(alice_account().verifying_key());
    let alice = Peer::bare(
        NodeConfig::default()
            .with_policy(Verify::new(verifier).with_fallback(Open(Grant::nothing()))),
    )
    .await;
    let bob = Peer::bare(NodeConfig::default()).await;
    let cam = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let plain = step("bob dials alice", bob.node.connect(alice.endpoint.addr()))
        .await
        .expect("the fallback admits bob");

    let options = ConnectOptions::default().with_token(viewer_token(&bob, &alice));
    let tokened = step(
        "bob dials alice with a token",
        bob.node.connect_with(alice.endpoint.addr(), options),
    )
    .await
    .expect("the token admits bob");
    step("the session without the token closes", plain.closed()).await;
    // Bob's own grant lets alice publish nothing, so he claims the path.
    let _claim = bob
        .node
        .claim_path(alice.id(), cam.path())
        .expect("alice owns the path");
    let subscription = step("bob subscribes", tokened.subscribe(cam.path().clone()))
        .await
        .expect("the token lets bob read");
    read_counter(&subscription.broadcast()).await;
    eventually("alice keeps only the session with the token", || {
        let sessions: Vec<_> = alice
            .node
            .sessions()
            .get()
            .into_iter()
            .filter(|session| session.peer() == bob.id())
            .collect();
        sessions.len() == 1 && sessions[0].request().token().is_some()
    })
    .await;

    shut_down(&alice, &bob).await;
}

/// A ticket's token leaves the viewer's other sessions with the publisher as they were.
///
/// The publisher accepts the token, which grants less than the viewer's own
/// session: the camera, but not the microphone the viewer reads already. A
/// ticket from someone else so must not take that session over.
#[tokio::test]
#[traced_test]
async fn a_tickets_token_leaves_the_viewers_other_sessions() {
    // Without a token, a viewer may read alice's microphone only, which
    // names alice's id, known once her node runs.
    let fallback = Arc::new(OnceLock::<Grant>::new());
    let decides = fallback.clone();
    let mic_only = policy::from_fn(move |_: &PeerRequest| {
        Ok(decides.get().cloned().unwrap_or_else(Grant::nothing).into())
    });
    let verifier = RcanVerifier::new(alice_account().verifying_key());
    let alice = Peer::bare(
        NodeConfig::default().with_policy(Verify::new(verifier).with_fallback(mic_only)),
    )
    .await;
    let mic_prefix: moq_net::Prefix = alice.path("mic").parse().expect("a prefix");
    fallback
        .set(Grant {
            subscribe: mic_prefix.into(),
            publish: Default::default(),
        })
        .expect("set once");
    let bob = Peer::bare(NodeConfig::default()).await;
    let cam = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let mic = publish(&alice.node, alice.path("mic"), Audience::Granted).expect("publish");
    let plain = step(
        "bob reads the mic",
        bob.node.subscribe_ticket(&mic.ticket()),
    )
    .await
    .expect("the fallback admits bob");
    read_counter(&plain.broadcast()).await;
    let session = plain.session().expect("a direct session");

    let ticket = cam
        .ticket()
        .with_token(viewer_token_under(&bob, &alice.path("cam")))
        .expect("a short token");
    let viewing = step("bob opens the ticket", bob.node.subscribe_ticket(&ticket))
        .await
        .expect("the token admits bob");
    read_counter(&viewing.broadcast()).await;
    let ticket_session = viewing.session().expect("the ticket's session");
    assert_ne!(
        ticket_session, session,
        "the ticket read over the plain session"
    );

    stays_pending(
        "the ticket's token closed the plain session",
        Duration::from_secs(1),
        session.closed(),
    )
    .await;
    read_counter(&plain.broadcast()).await;
    let connected = step("bob connects", bob.node.connect(alice.endpoint.addr()))
        .await
        .expect("a session with alice");
    assert_eq!(connected, session, "a connect got the ticket's session");
    let mic_again = step(
        "bob reads the mic again",
        bob.node
            .subscribe(mic.path().clone(), Reach::Direct(alice.id())),
    )
    .await
    .expect("the plain session still serves the mic");
    read_counter(&mic_again.broadcast()).await;

    // The application's own token is no conflict with the ticket's.
    let own = connect_presenting(&bob, &alice, viewer_token(&bob, &alice).as_str()).await;
    assert!(!conflict(&own), "{own:?}");
    own.expect("the own token admits bob");

    drop(viewing);
    step(
        "the ticket's session closes with its subscription",
        ticket_session.closed(),
    )
    .await;

    shut_down(&alice, &bob).await;
}

/// A policy that admits a session presenting the token `good`, and refuses other peers.
///
/// It admits every session this node dials.
#[derive(Debug, Clone, Copy)]
struct GoodToken;

impl Policy<EndpointId> for GoodToken {
    async fn decide(&self, request: &PeerRequest) -> Decision {
        match (request.direction(), request.token()) {
            (Direction::Dialed, _) | (_, Some("good")) => Ok(Grant::subscribe_only().into()),
            _ => Err(Rejection::new("not the good token")),
        }
    }
}

/// Connects `from` to `to` presenting `token`, without a bound.
async fn connect_presenting(from: &Peer, to: &Peer, token: &str) -> Result<Session, Error> {
    let options = ConnectOptions::default().with_token(token.parse().expect("a token"));
    from.node.connect_with(to.endpoint.addr(), options).await
}

/// Reports whether `result` is a token conflict.
fn conflict<T>(result: &Result<T, Error>) -> bool {
    matches!(result, Err(Error::TokenConflict { .. }))
}

/// Concurrent connects with two tokens for one peer: the second fails at once, the first gets its own answer.
#[tokio::test]
#[traced_test]
async fn concurrent_connects_with_two_tokens_fail_clearly() {
    let alice = Peer::bare(NodeConfig::default().with_policy(GoodToken)).await;

    // The refused token asks first, so a shared dial would fail the good one.
    let bob = Peer::spawn().await;
    let (bad, good) = step("bob's connects", async {
        tokio::join!(
            connect_presenting(&bob, &alice, "bad"),
            connect_presenting(&bob, &alice, "good"),
        )
    })
    .await;
    assert!(conflict(&good), "{good:?}");
    dial_refused(bad).await;

    // The good token asks first, so a shared dial would admit the refused one.
    let carol = Peer::spawn().await;
    let (good, bad) = step("carol's connects", async {
        tokio::join!(
            connect_presenting(&carol, &alice, "good"),
            connect_presenting(&carol, &alice, "bad"),
        )
    })
    .await;
    assert!(conflict(&bad), "{bad:?}");
    let good = good.expect("the good token admits carol");
    assert_eq!(good.direction(), Direction::Dialed);

    shut_down(&alice, &bob).await;
    carol.shutdown().await;
}

/// A policy that admits a session presenting a token that starts with `good`, and refuses other peers.
///
/// It admits every session this node dials.
#[derive(Debug, Clone, Copy)]
struct GoodTokens;

impl Policy<EndpointId> for GoodTokens {
    async fn decide(&self, request: &PeerRequest) -> Decision {
        match (request.direction(), request.token()) {
            (Direction::Dialed, _) => Ok(Grant::subscribe_only().into()),
            (_, Some(token)) if token.starts_with("good") => Ok(Grant::subscribe_only().into()),
            _ => Err(Rejection::new("not a good token")),
        }
    }
}

/// An application rotates its token: the new token's session replaces the old one's once the peer accepts it.
#[tokio::test]
#[traced_test]
async fn a_new_token_replaces_the_session_of_the_old_one() {
    let (alice, bob) = pair(NodeConfig::default().with_policy(GoodTokens), true).await;
    let first = connect_presenting(&bob, &alice, "good-1")
        .await
        .expect("the first token admits bob");
    let second = connect_presenting(&bob, &alice, "good-2").await;
    assert!(!conflict(&second), "{second:?}");
    let second = second.expect("the second token admits bob");
    assert_ne!(first, second);
    step(
        "the first token's session closes once the peer accepted the second",
        first.closed(),
    )
    .await;
    let again = connect_presenting(&bob, &alice, "good-2")
        .await
        .expect("the second token's session");
    assert_eq!(again, second);

    // A token the peer refuses leaves the session it has.
    dial_refused(connect_presenting(&bob, &alice, "bad").await).await;
    stays_pending(
        "a refused token closed the live session",
        Duration::from_secs(1),
        second.closed(),
    )
    .await;

    shut_down(&alice, &bob).await;
}

/// A policy that admits a session presenting a token that starts with `good`, after a delay the token names.
///
/// `good-<ms>` is decided after `<ms>` milliseconds. It admits every session
/// this node dials.
#[derive(Debug, Clone, Copy)]
struct SlowTokens;

impl Policy<EndpointId> for SlowTokens {
    async fn decide(&self, request: &PeerRequest) -> Decision {
        if request.direction() == Direction::Dialed {
            return Ok(Grant::subscribe_only().into());
        }
        let delay = request
            .token()
            .and_then(|token| token.strip_prefix("good-"))
            .and_then(|ms| ms.parse().ok())
            .ok_or_else(|| Rejection::new("not a good token"))?;
        tokio::time::sleep(Duration::from_millis(delay)).await;
        Ok(Grant::subscribe_only().into())
    }
}

/// A rotation stays rotated when the peer accepts the older token after the newer one's session registered.
#[tokio::test]
#[traced_test]
async fn a_late_acceptance_of_an_older_token_keeps_the_newer_session() {
    let (alice, bob) = pair(NodeConfig::default().with_policy(SlowTokens), true).await;
    // The older token is accepted after the newer one's session registers,
    // and before the newer one is accepted.
    let older = connect_presenting(&bob, &alice, "good-500")
        .await
        .expect("a session");
    let newer = connect_presenting(&bob, &alice, "good-1500")
        .await
        .expect("a session");
    assert_ne!(older, newer);
    step("the older token's session closes", older.closed()).await;
    stays_pending(
        "the older token's acceptance closed the newer session",
        Duration::from_secs(1),
        newer.closed(),
    )
    .await;
    shut_down(&alice, &bob).await;
}

/// A ticket's session offers the publisher none of the viewer's publications, though both nodes' policies would let it.
#[tokio::test]
#[traced_test]
async fn a_tickets_session_offers_the_publisher_nothing() {
    // Bob's own policy lets alice read his screen, so only the ticket's
    // session keeps it from her.
    let (alice, bob) = pair(closed_config(), true).await;
    let cam = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let screen = publish(&bob.node, bob.path("screen"), Audience::Granted).expect("publish");
    // A chain that would also let bob publish to alice.
    let capability = MoqCapability::new()
        .with_subscribe(
            alice
                .path("cam")
                .parse::<moq_net::Prefix>()
                .expect("a prefix"),
        )
        .with_publish(
            bob.path("screen")
                .parse::<moq_net::Prefix>()
                .expect("a prefix"),
        );
    let token: Token = Chain::issue(
        &alice_account(),
        bob.id().as_verifying_key(),
        &capability,
        std::time::SystemTime::now() + Duration::from_secs(3600),
    )
    .to_token()
    .parse()
    .expect("a token");
    let ticket = cam.ticket().with_token(token).expect("a short token");
    let viewing = step("bob opens the ticket", bob.node.subscribe_ticket(&ticket))
        .await
        .expect("the token admits bob");
    read_counter(&viewing.broadcast()).await;
    let offered = tokio::time::timeout(
        Duration::from_secs(2),
        alice.node.subscribe(screen.path(), Reach::Direct(bob.id())),
    )
    .await;
    assert!(
        !matches!(offered, Ok(Ok(_))),
        "the ticket's session offered alice bob's screen"
    );
    shut_down(&alice, &bob).await;
}

/// Two tickets with other tokens for one publisher each read over a session of their own.
#[tokio::test]
#[traced_test]
async fn two_tickets_with_other_tokens_for_one_publisher_both_read() {
    let (alice, bob) = pair(closed_config(), false).await;
    let cam = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let mic = publish(&alice.node, alice.path("mic"), Audience::Granted).expect("publish");

    let first = cam
        .ticket()
        .with_token(viewer_token(&bob, &alice))
        .expect("a short token");
    let subscription = step("bob subscribes", bob.node.subscribe_ticket(&first))
        .await
        .expect("the token admits bob");
    read_counter(&subscription.broadcast()).await;

    // Another chain for the same viewer, so another token.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let second = mic
        .ticket()
        .with_token(viewer_token(&bob, &alice))
        .expect("a short token");
    assert_ne!(first.token(), second.token());
    let other = step("bob subscribes again", bob.node.subscribe_ticket(&second))
        .await
        .expect("the second token admits bob");
    read_counter(&other.broadcast()).await;
    read_counter(&subscription.broadcast()).await;
    let first_session = subscription.session().expect("a direct session");
    assert_ne!(
        Some(first_session.clone()),
        other.session(),
        "the tickets share a session"
    );

    drop(other);
    read_counter(&subscription.broadcast()).await;
    drop(subscription);
    step(
        "the ticket's session closes with its subscription",
        first_session.closed(),
    )
    .await;

    shut_down(&alice, &bob).await;
}

/// A token the publisher refuses leaves the session it would have replaced, and what reads over it.
#[tokio::test]
#[traced_test]
async fn a_refused_token_leaves_the_session_it_would_replace() {
    let (alice, bob) = pair(alice_config(), false).await;
    let cam = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let plain = step(
        "bob subscribes without a token",
        bob.node.subscribe_ticket(&cam.ticket()),
    )
    .await
    .expect("the fallback admits bob");
    read_counter(&plain.broadcast()).await;
    let session = plain.session().expect("a direct session");

    // A path the table does not route yet, so the ticket dials.
    let mic = moq_net::Path::new(&alice.path("mic")).expect("a path");
    let forged = iroh_live_node::BroadcastTicket::at(alice.id(), mic)
        .with_token("not.a.chain".parse().expect("a token"))
        .expect("a short token");
    let err = step("bob subscribes with the forged token", async {
        bob.node.subscribe_ticket(&forged).await
    })
    .await
    .expect_err("admitted with a forged token");
    assert!(matches!(err, Error::Refused { .. }), "{err:#}");
    stays_pending(
        "the refused token closed the session",
        Duration::from_secs(1),
        session.closed(),
    )
    .await;
    read_counter(&plain.broadcast()).await;

    shut_down(&alice, &bob).await;
}

/// A policy that admits every session this node dials with nothing, and verifies the ones it accepts.
#[derive(Debug)]
struct DialsNothing(Verify<RcanVerifier, Closed>);

impl Policy<EndpointId> for DialsNothing {
    async fn decide(&self, request: &PeerRequest) -> Decision {
        match request.direction() {
            Direction::Dialed => Ok(Grant::nothing().into()),
            Direction::Accepted => self.0.decide(request).await,
        }
    }
}

/// A ticket's token does not close the session the publisher opened, and its own session serves the ticket.
#[tokio::test]
#[traced_test]
async fn a_tickets_token_leaves_the_session_the_publisher_opened() {
    let verifier = RcanVerifier::new(alice_account().verifying_key());
    let alice = Peer::bare(
        NodeConfig::default()
            .with_policy(DialsNothing(Verify::new(verifier).with_fallback(Closed))),
    )
    .await;
    let bob = Peer::bare(NodeConfig::default()).await;
    let cam = publish(&alice.node, alice.path("cam"), Audience::Granted).expect("publish");
    let opened = step("alice dials bob", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("bob admits alice");

    let ticket = cam
        .ticket()
        .with_token(viewer_token(&bob, &alice))
        .expect("a short token");
    let subscription = step("bob subscribes", bob.node.subscribe_ticket(&ticket))
        .await
        .expect("the token admits bob");
    read_counter(&subscription.broadcast()).await;
    assert_eq!(
        subscription.session().map(|session| session.direction()),
        Some(Direction::Dialed),
        "the ticket is not read over the session the token opened"
    );
    stays_pending(
        "the token closed the session alice opened",
        Duration::from_secs(1),
        opened.closed(),
    )
    .await;

    shut_down(&alice, &bob).await;
}

/// A policy that admits every session, and decides each dial slowly.
///
/// It notifies `dialing` when it starts deciding a dial.
#[derive(Debug, Clone, Default)]
struct SlowDials {
    dialing: Arc<tokio::sync::Notify>,
}

impl Policy<EndpointId> for SlowDials {
    async fn decide(&self, request: &PeerRequest) -> Decision {
        if request.direction() == Direction::Dialed {
            self.dialing.notify_one();
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Ok(Grant::everything().into())
    }
}

/// A session the peer opens while a connect presenting a token dials does not answer that connect.
#[tokio::test]
#[traced_test]
async fn an_inbound_session_does_not_answer_a_connect_with_a_token() {
    let alice = Peer::bare(NodeConfig::default().with_policy(GoodToken)).await;
    let policy = SlowDials::default();
    let bob = Peer::bare(NodeConfig::default().with_policy(policy.clone())).await;
    let options = ConnectOptions::default().with_token("good".parse().expect("a token"));
    let dial = {
        let (node, addr) = (bob.node.clone(), alice.endpoint.addr());
        AbortOnDropHandle::new(tokio::spawn(async move {
            node.connect_with(addr, options).await
        }))
    };

    // Alice's session with bob opens while bob's dial waits on his policy.
    step("bob decides his dial", policy.dialing.notified()).await;
    step("alice dials bob", alice.node.connect(bob.endpoint.addr()))
        .await
        .expect("bob admits alice");
    let session = step("bob's dial", dial)
        .await
        .expect("the dial task")
        .expect("the good token admits bob");
    assert_eq!(
        session.direction(),
        Direction::Dialed,
        "the connect got the session alice opened, which presented no token"
    );

    shut_down(&alice, &bob).await;
}
