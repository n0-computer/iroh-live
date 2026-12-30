# iroh-live-clock

A session-level time reference that every peer of a session reads the same.

One peer is the time reference and mounts a `ClockServer`. Every other peer
runs a `ClockFollower`, which asks the reference for its time four times a
second over QUIC datagrams. Each round trip gives the four timestamps of NTP
(RFC 5905): request sent, received, answered, answer received. From them the
follower computes the offset `((t2 - t1) + (t3 - t4)) / 2` and the delay
`(t4 - t1) - (t3 - t2)`.

The follower keeps the last eight samples and takes the offset of the one
with the lowest delay, since queueing only ever adds delay. A first or a large
correction (above 50 ms) steps the clock. A smaller one slews it at 5 ms per
second, so shared time does not jump. A change of the connection's selected
path starts the filter over, and the clock keeps its offset meanwhile.

The error is at most half the best delay plus the correction still to slew
and an allowance for drift. In practice it is the asymmetry of the path: about
a millisecond on a wired LAN and tens of milliseconds over the internet.

```rust,no_run
use iroh::{Endpoint, protocol::Router};
use iroh_live_clock::{ClockFollower, ClockServer, FollowerConfig, SharedClock};

# async fn run(reference: Endpoint, follower: Endpoint) -> Result<(), Box<dyn std::error::Error>> {
let server = ClockServer::new(SharedClock::reference());
let router = server.mount(Router::builder(reference.clone())).spawn();

let follower = ClockFollower::connect(follower, reference.addr(), FollowerConfig::default()).await?;
let clock = follower.clock();
println!(
    "shared time {:?}, offset {}, rtt {:?}, error at most {:?}",
    clock.now_shared(),
    clock.offset(),
    clock.rtt(),
    clock.error_bound(),
);
# router.shutdown().await?;
# Ok(())
# }
```

The server answers any peer that connects on its ALPN. Mount it only on an
endpoint whose connections the application already admits.
