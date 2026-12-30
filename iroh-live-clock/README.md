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

## Play at a shared time

A publisher stamps each frame with its capture time on the shared clock, on a
track with a microsecond timescale. A subscriber pushes each frame it reads
into a `Playout`, which releases it at its capture time plus a fixed delay on
its own shared clock. Every subscriber with the same delay then plays a frame
at the same moment, within the error of their clocks, whatever their path.
A frame that arrives after its time, past a tolerance of 20 ms, is dropped.

`PlayoutMode::LowestLatency` releases each frame as soon as it arrives and
keeps at most one waiting: a newer frame replaces one not yet taken.
`set_mode` switches between the two while frames flow.

```rust,no_run
use std::time::Duration;

use iroh_live_clock::{Playout, PlayoutMode, SharedClock, SharedTime};
use moq_net::{Timescale, frame::Frame, track};

# fn run(clock: SharedClock, broadcast: moq_net::broadcast::Producer) -> Result<(), Box<dyn std::error::Error>> {
// The publisher.
let mut audio = broadcast
    .create_track("audio", track::Info::default().with_timescale(Timescale::MICRO))
    .ok_or("the track exists")?;
audio.write_frame(Frame::new(clock.now_shared().to_timestamp()?, vec![0u8; 960]))?;

// A subscriber, for each frame it reads.
let mut playout = Playout::new(clock, PlayoutMode::Shared { delay: Duration::from_millis(400) });
# let frame = Frame::new(moq_net::Timestamp::ZERO, Vec::new());
if let Some(captured) = SharedTime::from_timestamp(frame.timestamp) {
    playout.push(captured, frame.payload);
}
// Sleep for `playout.until_due()`, then play what is due.
while let Some(due) = playout.pop_due() {
    let _sound = due.frame;
}
# Ok(())
# }
```

The capture time travels in the frame's timestamp, so the subscriber must
read over a connection that keeps frame timestamps (see "Send data without
media" in the book for when a copy loses them).
