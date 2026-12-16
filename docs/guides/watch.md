# Watch a broadcast and render it

Play a broadcast from its ticket in a window, a browser or your own
program.

## In short

```sh
irl watch <TICKET>
```

```rust,no_run
use iroh_live::media::{PlayerConfig, SubscriptionExt};
# use iroh_live::{BroadcastTicket, Node};
# async fn run(node: &Node, ticket: &BroadcastTicket) -> Result<(), Box<dyn std::error::Error>> {

let subscription = node.subscribe_ticket(ticket).await?;
let player = subscription.remote_broadcast().play(PlayerConfig::default())?;
let mut frames = player.video_frames();
while let Some(frame) = frames.next().await {
    println!("frame {}", frame.size());
}
# Ok(())
# }
```

The [Rust quickstart](../getting-started/library-quickstart.md) has the
complete program.

## Watch from a ticket

`irl watch` takes the ticket the publisher prints, and `--scan` reads it
from a QR code:

```sh
irl watch <TICKET>
irl watch --scan
```

In Rust, a ticket parses into a `BroadcastTicket`, and
`Node::subscribe_ticket` connects to the publisher.

## Watch in a window

`irl watch` opens a window that plays the broadcast, `--fullscreen` fills
the screen, and `--debug` adds a stats overlay. In Rust,
`Player::video_frames()` returns the decoded frames, and
[Draw video frames](../advanced/render.md) draws them with wgpu or egui.

## Watch in a browser

A browser watches through a media relay. To try it locally, run one and
open `http://localhost:4443/?name=<TICKET>`:

```sh
cargo run -p iroh-live-relay -- --auth-open --auth-open-pulls --bind 127.0.0.1:4443
```

[Watch in a browser](browsers.md) covers a media relay that others can
reach.

## Play the audio

`irl watch` plays the audio. `--no-video` plays only the audio, and
`--audio-output` picks the speaker:

```sh
irl watch --no-video <TICKET>
```

A Rust player plays audio only when its config asks for it:

```rust,no_run
# use iroh_live::{Subscription, media::{AudioMode, Player, PlayerConfig, SubscriptionExt, audio::playback::Engine}};
# async fn run(subscription: &Subscription) -> Result<Player, Box<dyn std::error::Error>> {
// One engine per speaker mixes every player on it.
let speaker = Engine::open(Default::default()).await?;
let config = PlayerConfig::default().with_audio(AudioMode::Play(speaker));
let player = subscription.remote_broadcast().play(config)?;
# Ok(player)
# }
```

`AudioMode::Decode` decodes without a speaker, and
`AudioMode::play_or_decode` falls back to it when no speaker opened.

## Choose the latency

The player holds each frame briefly to absorb jitter. `--latency realtime`
suits calls, `balanced` is the default, and `smooth` suits Wi-Fi or mobile
links.

```sh
irl watch <TICKET> --latency smooth
```

In Rust, `PlayerConfig::with_latency` sets it, as
[Tune quality and latency](../advanced/tune.md#on-the-player) shows.

## Where to go next

- [Draw video frames](../advanced/render.md) with wgpu or egui.
- [Tune quality and latency](../advanced/tune.md): pin a rendition, pick the
  decoder, read the stats.
- [Record a broadcast](../advanced/record.md).
- [Tutorial: a video call app](call-app.md).
- [Subscribing internals](../internals/subscribe.md).
