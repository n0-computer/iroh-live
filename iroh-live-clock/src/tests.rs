use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use iroh::{
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler, Router},
};
use iroh_live_node::test_util::endpoint;

use crate::{
    ALPN, ClockFollower, ClockServer, FollowerConfig, LocalClock, LocalTime, SharedClock,
    SystemClock,
    wire::{Reply, Request},
};

const FAST: Duration = Duration::from_millis(50);
const SETTLE: Duration = Duration::from_secs(2);

#[derive(Debug)]
struct SkewedClock {
    inner: SystemClock,
    start: LocalTime,
    skew_us: i64,
    drift_ppm: i64,
}

impl SkewedClock {
    fn new(skew_us: i64, drift_ppm: i64) -> Self {
        let inner = SystemClock::new();
        Self {
            start: inner.now(),
            inner,
            skew_us,
            drift_ppm,
        }
    }
}

impl LocalClock for SkewedClock {
    fn now(&self) -> LocalTime {
        let now = self.inner.now();
        let elapsed = i64::try_from(now.saturating_since(self.start).as_micros()).unwrap();
        let shift = self.skew_us + elapsed * self.drift_ppm / 1_000_000;
        LocalTime::from_micros(now.as_micros().saturating_add_signed(shift))
    }
}

#[derive(Debug, Clone)]
struct JitteryServer {
    clock: SharedClock,
    seed: std::sync::Arc<AtomicU64>,
}

impl JitteryServer {
    fn jitter(&self) -> Duration {
        let next = self
            .seed
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(7_919)
            % 40;
        Duration::from_millis(next)
    }
}

impl ProtocolHandler for JitteryServer {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        while let Ok(datagram) = connection.read_datagram().await {
            let received = self.clock.now_shared();
            let Some(request) = Request::decode(&datagram) else {
                continue;
            };
            let reply = Reply {
                request,
                received,
                replied: self.clock.now_shared(),
            };
            let connection = connection.clone();
            let jitter = self.jitter();
            tokio::spawn(async move {
                tokio::time::sleep(jitter).await;
                connection.send_datagram(reply.encode()).ok();
            });
        }
        Ok(())
    }
}

fn error_of(follower: &SharedClock, reference: &SharedClock) -> Duration {
    let follower = follower.now_shared();
    let reference = reference.now_shared();
    follower
        .saturating_since(reference)
        .max(reference.saturating_since(follower))
}

#[tokio::test]
async fn a_skewed_drifting_follower_converges() {
    let reference = endpoint().await;
    let clock = SharedClock::reference();
    let router = ClockServer::new(clock.clone())
        .mount(Router::builder(reference.clone()))
        .spawn();

    let config = FollowerConfig::default()
        .with_interval(FAST)
        .with_local_clock(SkewedClock::new(-3_000_000, 100));
    let follower = ClockFollower::connect(endpoint().await, reference.addr(), config)
        .await
        .expect("the reference answers");
    tokio::time::sleep(SETTLE).await;

    let error = error_of(follower.clock(), &clock);
    let bound = follower.clock().error_bound().expect("samples");
    assert!(error < Duration::from_millis(5), "error {error:?}");
    assert!(
        error <= bound + Duration::from_millis(1),
        "error {error:?} above {bound:?}"
    );
    assert!((follower.clock().offset().as_micros() - 3_000_000).abs() < 5_000);
    assert!(follower.clock().rtt().is_some());
    router.shutdown().await.expect("shuts down");
}

#[tokio::test]
async fn a_jittery_link_stays_within_the_bound() {
    let reference = endpoint().await;
    let clock = SharedClock::reference();
    let server = JitteryServer {
        clock: clock.clone(),
        seed: Default::default(),
    };
    let router = Router::builder(reference.clone())
        .accept(ALPN, server)
        .spawn();

    let config = FollowerConfig::default()
        .with_interval(FAST)
        .with_local_clock(SkewedClock::new(1_500_000, -100));
    let follower = ClockFollower::connect(endpoint().await, reference.addr(), config)
        .await
        .expect("the reference answers");
    for _ in 0..10 {
        tokio::time::sleep(FAST * 4).await;
        let error = error_of(follower.clock(), &clock);
        let bound = follower.clock().error_bound().expect("samples");
        assert!(
            error <= bound + Duration::from_millis(1),
            "error {error:?} above {bound:?}"
        );
        assert!(error < Duration::from_millis(20), "error {error:?}");
    }
    router.shutdown().await.expect("shuts down");
}

#[tokio::test]
async fn a_reference_that_never_answers_fails_the_connect() {
    #[derive(Debug, Clone)]
    struct Silent;
    impl ProtocolHandler for Silent {
        async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
            connection.closed().await;
            Ok(())
        }
    }
    let reference = endpoint().await;
    let router = Router::builder(reference.clone())
        .accept(ALPN, Silent)
        .spawn();
    let result = ClockFollower::connect(
        endpoint().await,
        reference.addr(),
        FollowerConfig::default(),
    )
    .await;
    assert!(
        matches!(result, Err(crate::ClockError::NoAnswer { .. })),
        "{result:?}"
    );
    router.shutdown().await.expect("shuts down");
}
