use std::time::SystemTime;

use moq_net::Prefix;

use super::*;

/// How long a test waits for a future before it fails.
const WAIT: Duration = Duration::from_secs(60);

/// Runs `future` to its end on a runtime with paused time.
///
/// Panics if it still waits after [`WAIT`]. The paused clock jumps there as
/// soon as nothing else can happen, so a future that never ends fails at once.
fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("a runtime")
        .block_on(within(future))
}

/// Awaits `future`, and panics if it still waits after [`WAIT`].
async fn within<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(WAIT, future)
        .await
        .expect("the future ends in time")
}

/// The peer id of these tests.
type Peer = String;

/// Returns a connect request of `peer` for the root, with no token.
fn request(peer: &str) -> PeerRequest<Peer> {
    PeerRequest::new(peer.to_owned(), SessionRequest::default(), Event::Connect)
}

/// Returns a grant that lets a peer publish at and under `prefix`.
fn under(prefix: &str) -> Grant {
    let prefix: Prefix = prefix.parse().expect("a prefix");
    Grant::publish_under(prefix)
}

/// Runs `policy` on `request` to its decision.
fn decide(policy: &impl Policy<Peer>, request: &PeerRequest<Peer>) -> Decision {
    block_on(policy.decide(request))
}

#[test]
fn a_request_reads_through_to_the_session_request() {
    let session = SessionRequest::new("/studio?jwt=abc&x=1");
    let request = PeerRequest::new("bob".to_owned(), session, Event::Reauthorize)
        .with_direction(Direction::Dialed);
    assert_eq!(request.peer(), "bob");
    assert_eq!(request.direction(), Direction::Dialed);
    assert_eq!(request.event(), Event::Reauthorize);
    assert_eq!(request.path(), "studio");
    assert_eq!(request.query("x"), Some("1"));
    assert_eq!(request.token(), Some("abc"));
}

#[test]
fn open_admits_with_its_grant() {
    let decision = decide(&Open(under("a")), &request("bob"));
    assert_eq!(decision.expect("admitted"), under("a"));
}

#[test]
fn closed_rejects_as_unauthorized() {
    let rejection = decide(&Closed, &request("bob")).expect_err("rejected");
    assert_eq!(rejection.code(), &SessionError::Unauthorized, "{rejection}");
}

#[test]
fn a_rejection_carries_its_code_and_reason() {
    let rejection = Rejection::new("banned").with_code(SessionError::App(7));
    assert_eq!(rejection.code(), &SessionError::App(7));
    assert_eq!(rejection.reason(), "banned");
    assert!(rejection.to_string().contains("banned"), "{rejection}");
}

#[test]
fn from_fn_sees_the_request() {
    let policy = from_fn(|request: &PeerRequest<Peer>| {
        if request.peer() == "bob" && request.token() == Some("t") {
            Ok(Grant::everything())
        } else {
            Err(Rejection::new("who are you"))
        }
    });
    let with_token = PeerRequest::new(
        "bob".to_owned(),
        SessionRequest::new("/?jwt=t"),
        Event::Connect,
    );
    assert!(decide(&policy, &with_token).is_ok());
    assert!(decide(&policy, &request("bob")).is_err());
}

#[test]
fn a_filter_rejects_what_its_predicate_refuses() {
    let policy = Open(Grant::everything()).filter(|request| request.peer() != "mallory");
    assert!(decide(&policy, &request("bob")).is_ok());
    let rejection = decide(&policy, &request("mallory")).expect_err("filtered");
    assert_eq!(rejection.reason(), "filtered");
    assert_eq!(rejection.code(), &SessionError::Unauthorized);
}

#[test]
fn an_erased_policy_forwards_decide() {
    let erased: Arc<dyn DynPolicy<Peer>> = Arc::new(Open(under("a")));
    let decision = decide(&erased, &request("bob"));
    assert_eq!(decision.expect("admitted"), under("a"));
    let closed: Arc<dyn DynPolicy<Peer>> = Arc::new(Closed);
    assert!(decide(&closed, &request("bob")).is_err());
}

#[test]
fn the_default_grant_allows_nothing() {
    assert_eq!(Grant::default(), Grant::nothing());
    let grant = Grant::default();
    assert!(!grant.allows_subscribe("a"));
    assert_eq!(grant.expires, None);
}

/// Decides `request` with `queue` while `answer` handles the queued request.
fn decide_queued(
    queue: &Queue<Peer>,
    request: &PeerRequest<Peer>,
    answer: impl FnOnce(Pending<Peer>),
) -> Decision {
    let answering = async {
        let pending = queue.next().await.expect("a queued request");
        answer(pending);
    };
    block_on(future::zip(Policy::decide(queue, request), answering)).0
}

#[test]
fn a_queue_admits_what_the_application_admits() {
    let queue = Queue::new(4);
    let decision = decide_queued(&queue, &request("bob"), |pending| {
        assert_eq!(pending.request().peer(), "bob");
        pending.admit(under("bob"));
    });
    assert_eq!(decision.expect("admitted"), under("bob"));
}

#[test]
fn a_queue_rejects_what_the_application_rejects() {
    let queue = Queue::new(4);
    let decision = decide_queued(&queue, &request("bob"), |pending| {
        pending.reject(Rejection::new("no").with_code(SessionError::App(7)));
    });
    let rejection = decision.expect_err("rejected");
    assert_eq!(rejection.reason(), "no");
    assert_eq!(rejection.code(), &SessionError::App(7));
}

#[test]
fn a_dropped_pending_rejects() {
    let queue = Queue::new(4);
    let decision = decide_queued(&queue, &request("bob"), drop);
    assert_eq!(decision.expect_err("rejected").reason(), "not answered");
}

#[test]
fn a_queue_skips_a_request_nobody_waits_for() {
    let queue = Queue::new(4);
    let bob = request("bob");
    let mut waiting = Box::pin(Policy::decide(&queue, &bob));
    assert!(block_on(future::poll_once(&mut waiting)).is_none());
    // The session gave up on its decision, as when its connection closes.
    drop(waiting);
    let decision = decide_queued(&queue, &request("carol"), |pending| {
        assert_eq!(pending.request().peer(), "carol");
        pending.admit(under("carol"));
    });
    assert_eq!(decision.expect("admitted"), under("carol"));
}

#[test]
fn a_full_queue_rejects_at_once() {
    let queue = Queue::new(1);
    // The first request waits in the queue, unanswered.
    let bob = request("bob");
    let mut waiting = Box::pin(Policy::decide(&queue, &bob));
    assert!(block_on(future::poll_once(&mut waiting)).is_none());
    let rejection = decide(&queue, &request("carol")).expect_err("rejected");
    assert_eq!(rejection.code(), &SessionError::TooManyRequests);
    // The first one is still answered.
    block_on(queue.next())
        .expect("bob's request")
        .admit(Grant::everything());
    assert!(block_on(waiting).is_ok());
}

#[test]
fn a_closed_queue_rejects_and_ends() {
    let queue = Queue::<Peer>::new(4);
    queue.close();
    let rejection = decide(&queue, &request("bob")).expect_err("rejected");
    assert_eq!(rejection.code(), &SessionError::Unauthorized);
    assert!(block_on(queue.next()).is_none());
}

#[test]
fn a_queue_asks_the_application_to_reauthorize() {
    let queue = Queue::new(4);
    let reauthorize = PeerRequest::new(
        "bob".to_owned(),
        SessionRequest::default(),
        Event::Reauthorize,
    );
    let decision = decide_queued(&queue, &reauthorize, |pending| {
        assert_eq!(pending.request().event(), Event::Reauthorize);
        pending.admit(Grant::subscribe_only());
    });
    assert_eq!(decision.expect("admitted"), Grant::subscribe_only());
}

/// A verifier that admits the token `good` under the peer's name, and rejects any other.
#[derive(Debug)]
struct Stub;

impl TokenVerifier<Peer> for Stub {
    fn verify(&self, token: &str, request: &PeerRequest<Peer>) -> Decision {
        match token {
            "good" => Ok(under(request.peer())),
            _ => Err(Rejection::new("bad token").with_code(SessionError::App(3))),
        }
    }
}

/// Returns a connect request of `peer` for `target`, such as `/?jwt=good`.
fn request_for(peer: &str, target: &str) -> PeerRequest<Peer> {
    PeerRequest::new(peer.to_owned(), SessionRequest::new(target), Event::Connect)
}

#[test]
fn a_good_token_admits_with_its_grant() {
    let policy = Verify::new(Stub);
    let decision = decide(&policy, &request_for("bob", "/?jwt=good"));
    assert_eq!(decision.expect("admitted"), under("bob"));
}

#[test]
fn a_bad_token_never_falls_through() {
    let policy = Verify::new(Stub).with_fallback(Open(Grant::everything()));
    let rejection = decide(&policy, &request_for("bob", "/?jwt=forged")).expect_err("rejected");
    assert_eq!(rejection.reason(), "bad token");
    assert_eq!(rejection.code(), &SessionError::App(3));
}

/// An unusable SETUP token is refused, and never taken for no token at all.
#[test]
fn an_unusable_credential_never_falls_through() {
    let policy = Verify::new(Stub).with_fallback(Open(Grant::everything()));
    let other = moq_net::setup::Token::OUT_OF_BAND + 1;
    for event in [Event::Connect, Event::Reauthorize] {
        let session = SessionRequest::from_setup("/?jwt=good", Some((other, b"good")));
        let request = PeerRequest::new("bob".to_owned(), session, event);
        let rejection = decide(&policy, &request).expect_err("an unusable credential");
        assert!(rejection.reason().contains("unsupported"), "{rejection}");
    }
    let anonymous = PeerRequest::new(
        "bob".to_owned(),
        SessionRequest::from_setup("/", None),
        Event::Connect,
    );
    assert_eq!(
        decide(&policy, &anonymous).expect("anonymous"),
        Grant::everything()
    );
}

#[test]
fn no_token_asks_the_fallback() {
    let policy = Verify::new(Stub).with_fallback(Open(Grant::subscribe_only()));
    let decision = decide(&policy, &request_for("bob", "/"));
    assert_eq!(decision.expect("admitted"), Grant::subscribe_only());
}

#[test]
fn the_default_fallback_requires_a_token() {
    let policy = Verify::new(Stub);
    let rejection = decide(&policy, &request_for("bob", "/")).expect_err("rejected");
    assert_eq!(rejection.code(), &SessionError::Unauthorized);
}

#[test]
fn a_token_query_is_read_too() {
    assert_eq!(SessionRequest::new("/a?token=t1").token(), Some("t1"));
    // Two different query tokens are none, and a token set later wins.
    assert_eq!(SessionRequest::new("/a?token=t1&jwt=j1").token(), None);
    assert_eq!(
        SessionRequest::new("/a?token=t1&jwt=t1").token(),
        Some("t1")
    );
    assert_eq!(
        SessionRequest::new("/a?token=t1").with_token("s1").token(),
        Some("s1")
    );
    let policy = Verify::new(Stub);
    assert!(decide(&policy, &request_for("bob", "/?token=good")).is_ok());
}

/// A verifier that rejects every token as expired.
#[derive(Debug)]
struct Lapsed;

impl TokenVerifier<Peer> for Lapsed {
    fn verify(&self, _token: &str, _request: &PeerRequest<Peer>) -> Decision {
        Err(Rejection::new("expired").with_code(SessionError::Expired))
    }
}

#[test]
fn an_expired_token_falls_through_only_when_deciding_again() {
    let policy = Verify::new(Lapsed).with_fallback(Open(Grant::subscribe_only()));
    let session = SessionRequest::new("/?jwt=old");
    let connect = PeerRequest::new("bob".to_owned(), session.clone(), Event::Connect);
    let rejection = decide(&policy, &connect).expect_err("a new session is rejected");
    assert_eq!(rejection.code(), &SessionError::Expired);
    let again = PeerRequest::new("bob".to_owned(), session, Event::Reauthorize);
    assert_eq!(
        decide(&policy, &again).expect("narrowed"),
        Grant::subscribe_only()
    );
    // Under the default fallback, the session closes.
    decide(&Verify::new(Lapsed), &again).expect_err("closed");
    // A token rejected for another reason never falls through.
    let forged = PeerRequest::new(
        "bob".to_owned(),
        SessionRequest::new("/?jwt=forged"),
        Event::Reauthorize,
    );
    let policy = Verify::new(Stub).with_fallback(Open(Grant::everything()));
    decide(&policy, &forged).expect_err("rejected");
}

#[test]
fn debug_output_never_shows_a_token() {
    let session = SessionRequest::new("/space?jwt=secret-query&mode=x").with_token("secret-setup");
    let request = PeerRequest::new("bob".to_owned(), session.clone(), Event::Connect);
    let queue = Queue::new(1);
    let mut deciding = std::pin::pin!(Policy::decide(&queue, &request));
    assert!(
        block_on(future::poll_once(&mut deciding)).is_none(),
        "the request waits"
    );
    let pending = block_on(queue.next()).expect("a queued request");
    for printed in [
        format!("{session:?}"),
        format!("{request:?}"),
        format!("{pending:?}"),
        format!("{:?}", SessionRequest::new("/a?jwt=secret")),
    ] {
        assert!(!printed.contains("secret"), "{printed}");
    }
    assert!(
        format!("{session:?}").contains("mode"),
        "query keys are shown"
    );
}

/// A policy that never decides.
#[derive(Debug)]
struct Never;

impl Policy<Peer> for Never {
    async fn decide(&self, _request: &PeerRequest<Peer>) -> Decision {
        future::pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn decide_within_passes_an_admission_through() {
    let admitted = within(decide_within(
        &Open(under("a")),
        &request("bob"),
        Duration::from_secs(5),
    ))
    .await
    .expect("admitted");
    assert_eq!(admitted, under("a"));
}

#[tokio::test(start_paused = true)]
async fn decide_within_rejects_a_policy_that_takes_too_long() {
    let rejection = within(decide_within(
        &Never,
        &request("bob"),
        Duration::from_secs(5),
    ))
    .await
    .expect_err("timed out");
    assert_eq!(rejection.code(), &SessionError::Timeout, "{rejection}");
}

#[tokio::test(start_paused = true)]
async fn decide_within_keeps_the_policys_own_rejection() {
    let policy = from_fn(|_: &PeerRequest<Peer>| {
        Err(Rejection::new("banned").with_code(SessionError::App(9)))
    });
    let rejection = within(decide_within(
        &policy,
        &request("bob"),
        Duration::from_secs(5),
    ))
    .await
    .expect_err("rejected");
    assert_eq!(rejection.reason(), "banned");
    assert_eq!(rejection.code(), &SessionError::App(9));
}

#[test]
fn a_queue_frees_its_slot_once_the_application_takes_a_request() {
    let queue = Queue::new(1);
    let bob = request("bob");
    let mut waiting = Box::pin(Policy::decide(&queue, &bob));
    assert!(block_on(future::poll_once(&mut waiting)).is_none());
    let pending = block_on(queue.next()).expect("bob's request");
    // The request left the queue, so another fits while bob's is answered.
    let decision = decide_queued(&queue, &request("carol"), |pending| {
        pending.admit(under("carol"));
    });
    assert_eq!(decision.expect("admitted"), under("carol"));
    pending.admit(under("bob"));
    assert_eq!(block_on(waiting).expect("admitted"), under("bob"));
}

#[test]
fn closing_a_queue_still_hands_out_the_waiting_requests() {
    let queue = Queue::new(4);
    let bob = request("bob");
    let mut waiting = Box::pin(Policy::decide(&queue, &bob));
    assert!(block_on(future::poll_once(&mut waiting)).is_none());
    queue.close();
    block_on(queue.next())
        .expect("bob's request outlives the close")
        .admit(Grant::subscribe_only());
    assert!(block_on(waiting).is_ok());
    assert!(block_on(queue.next()).is_none());
}

#[test]
fn an_answer_after_the_decision_was_dropped_is_ignored() {
    let queue = Queue::new(4);
    let bob = request("bob");
    let mut waiting = Box::pin(Policy::decide(&queue, &bob));
    assert!(block_on(future::poll_once(&mut waiting)).is_none());
    let pending = block_on(queue.next()).expect("bob's request");
    // The node gave up while the application answered, as on its decide timeout.
    drop(waiting);
    // Nobody waits for the answer any more, which is no error.
    pending.admit(Grant::everything());
}

#[test]
fn a_fallback_rejection_keeps_its_code() {
    let fallback = from_fn(|_: &PeerRequest<Peer>| {
        Err(Rejection::new("strangers").with_code(SessionError::App(4)))
    });
    let policy = Verify::new(Stub).with_fallback(fallback);
    let rejection = decide(&policy, &request_for("bob", "/")).expect_err("rejected");
    assert_eq!(rejection.reason(), "strangers");
    assert_eq!(rejection.code(), &SessionError::App(4));
}

#[test]
fn a_good_token_keeps_its_expiry() {
    #[derive(Debug)]
    struct Expiring(SystemTime);

    impl TokenVerifier<Peer> for Expiring {
        fn verify(&self, _token: &str, _request: &PeerRequest<Peer>) -> Decision {
            Ok(Grant {
                expires: Some(self.0),
                ..Grant::everything()
            })
        }
    }

    let expires = SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_000);
    let policy = Verify::new(Expiring(expires)).with_fallback(Open(Grant::subscribe_only()));
    let decided = decide(&policy, &request_for("bob", "/?jwt=any")).expect("admitted");
    assert_eq!(decided, Grant::everything().with_expires(expires));
}
