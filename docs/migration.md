# Migrating from the previous release

This version replaces the code on `main` that came before the port to moq's
`main` branch. Every library crate changes its public API, and nothing stays
compatible on the wire. This page lists what to change, from crate names to
behavior.

## Compatibility

- **No wire compatibility.** A node of this version cannot talk to a node of
  the previous one. Upgrade every node, the relay, and the Android app
  together.
- **Paths.** Broadcasts move from bare names, such as `hello`, to
  `live/<endpoint id>/<name>`. Rooms publish at
  `rooms/<endpoint id>/<topic>/<name>`.
- **Tickets.** `LiveTicket` (`iroh-live:...`) becomes `BroadcastTicket`
  (`ilv1:...`), which holds a full path. Room tickets have the new kind
  `room2`. Old tickets do not parse.
- **Crypto backend.** iroh and moq share one rustls provider, picked by
  `crypto-aws-lc-rs` (the default), `crypto-ring` or `crypto-rind`, and
  installed as the process default by `iroh_live::crypto_provider`. The
  workspace no longer turns on iroh's `tls-aws-lc-rs` directly, so iroh's
  `presets::N0` and `presets::Minimal` are gone unless `crypto-ring` or
  `crypto-aws-lc-rs` is on. Bind with `MoqPreset` or `MinimalPreset`. The
  default moves to `crypto-rind` once rind releases per-path QUIC keys
  (kixel-ai/rind#1278); until then an app needs default features off to run
  on `crypto-rind`. The relay no longer installs aws-lc-rs itself. An app
  that installs its own provider must do so before it binds the first
  endpoint or starts the relay, since a later `install_default().expect(..)`
  now panics.
- **The moq dependency.** The workspace builds against moq's unreleased `main`
  branch, pinned by git rev, instead of a patched fork of the crates.io
  releases. iroh-live is a git dependency, see
  [Install](getting-started/install.md#use-the-library).
- **Features.** `iroh-live`'s only default feature is `crypto-aws-lc-rs`,
  the crypto backend. Ask for `full`, or pick from the
  [features reference](reference/features.md). `media` is now
  `player` and `publisher` together, and each device feature turns on only
  its own side:

  | Before | Now |
  |---|---|
  | `media` | `media`, or `player` / `publisher` for one side |
  | `capture`, `file`, `rpicam` | send side only; add `player` to also play |
  | `playback`, `render`, `record` | receive side only; add `publisher` to also publish |
  | `vaapi`, `nvidia`, `v4l2` | no side of their own; add `player` or `publisher` |
  | `pipewire` | no side of its own; routes audio through PipeWire, and with `publisher` also builds device capture |
  | `sound-server` | `pipewire` and `pulseaudio` |
  | `full` | `full`, now with `pipewire` and `pulseaudio` |

  `moq-ext-publisher` and `moq-ext-sources` drop `sound-server` the same
  way, for `pipewire` and `pulseaudio`. Their `pipewire` now routes audio
  through PipeWire as well, so a build that had `pipewire` without
  `sound-server` changes audio backend. `irl` drops `sound-server` too:
  install with `--features pipewire,pulseaudio` instead.

## Crates

| Before | Now |
|---|---|
| `iroh-moq` | `iroh-live-node` (the node) and `moq-transport-iroh` (MoQ sessions over iroh) |
| `iroh-rooms` | `iroh-live-rooms` |
| `moq-media` | `moq-ext-sources`, `moq-ext-publisher`, `moq-ext-player` and `moq-ext-adaptive` |
| `moq-media-egui` | `moq-ext-egui` |
| `moq-media-android` | The Android demo crate, `demos/android/rust` |
| (new) | `moq-ext-access`: grants, policies, token verifiers, layouts |

`iroh_live::media` still gathers the media crates, and `iroh_live::node` is
`iroh-live-node`. The thin wrappers over moq-audio, moq-video and hang are
gone, and the crates use the upstream types directly.

## Publish and subscribe

Before, `Live` bound the endpoint, owned the router, and published by name:

```rust,ignore
let live = Live::from_env().await?.with_router().spawn();
let broadcast = live.publish("hello")?;
broadcast.video().set(video::capture::Config::default())?;
println!("{}", LiveTicket::new(live.endpoint().id(), "hello"));

let sub = live.subscribe(ticket.endpoint, &ticket.broadcast_name).await?;
let tracks = sub.media().await;
```

Now the application binds the endpoint, creates a `Node`, mounts it on a
router it owns, and publishes through a layout:

```rust,ignore
let endpoint = EndpointConfig::from_env()?.bind().await?;
let layout = LiveLayout::default();
let node = Node::new(endpoint.clone(), layout.config());
let router = node.mount(Router::builder(endpoint)).spawn();
let broadcast: LocalBroadcast = layout.publish_media(&node, "hello")?;
broadcast.set_video(camera, VideoEncoding::single(VideoRendition::new("video")))?;
println!("{}", layout.ticket(node.id(), "hello")?);

let subscription = node.subscribe_ticket(&ticket).await?;
let player = subscription.remote_broadcast().play(PlayerConfig::default())?;
let mut frames = player.video_frames();
```

The [library quickstart](getting-started/library-quickstart.md) has both
sides as complete programs. A `Player` now owns decoding, rendition switches,
adaptation, A/V sync and stats, where the old code handed out one track per
medium.

## Renamed

| Before | Now |
|---|---|
| `Moq` | `Node` |
| `MoqSession` | `Session` |
| `Moq::protocol_handler` | `Node::mount(router_builder)` |
| `Moq::incoming_sessions`, `Incoming` | `Node::accepted()` |
| `MoqSession::dialed()` | `Session::direction()`, a `Direction` |
| `MoqSession::conn()` | `Session::connection()` |
| `LiveTicket` | `BroadcastTicket` |
| `LanPresence` | `EndpointConfig::mdns`, an `Mdns` |
| `VideoTrack`, `AudioTrack`, `MediaTracks` | `Player`, with `video_frames()` and `audio_frames()` |
| `RoomEvent`, `RoomEvents` | `Room::state()`, a watched `RoomState` |
| `LinkSample` | `NetworkSample` |
| `create_egui_wgpu_config` | `egui_wgpu_config` |

Names from development versions between the two releases:

| Before | Now |
|---|---|
| `EndpointOptions` | `EndpointConfig` |
| `media::remote_broadcast(&subscription)` | `subscription.remote_broadcast()`, from `media::SubscriptionExt` |
| `layout.publish(&node, name)` and `room.publish(name)` for a `LocalBroadcast`, with a manual `set_bandwidth` | `layout.publish_media(&node, name)` and `room.publish_media(name)`, from `media::LiveLayoutExt` and `media::RoomExt` |
| `iroh_live::Error::SecretKey`, `iroh_live::Error::Bind` | `EndpointError::SecretKey`, `EndpointError::Bind`, inside `iroh_live::Error::Endpoint` |
| `iroh_live::layout::LiveLayout` and the `layout` module | `iroh_live_node::layout`, still re-exported as `iroh_live::layout` |
| `iroh_live::{EndpointConfig, Mdns, load_or_create_secret_key}` | The same names in `iroh_live_node`, still re-exported from `iroh_live` |
| `iroh_live_node::Layout` | `iroh_live_node::layout::Layout` |
| `media::*` from every media crate | `media` lists its re-exports. Reach the rest through `moq_ext_player`, `moq_ext_publisher` and `moq_ext_sources` |
| `Audience::Everyone` | `Audience::Granted` |
| `RoomPeer` | `RoomMember` |
| `Player::video` | `Player::video_frames` |
| `Node::grant_for` | `Node::authorization_for` |
| `HungUp` | `HangUpReason` |
| `secret_key_file` | `load_or_create_secret_key` |
| `pull::PullState` | `pull::Pulls` |
| `dialed()` on a request | `direction()`, a `Direction` |
| `PlayerConfig { audio: bool, speaker }` | `PlayerConfig::audio`, an `AudioMode`, set with `with_audio` |
| `AudioSource::file(path, bool)` | `AudioSource::file(path, FileEnd)` |
| `RelayConfig::token`, `TokenFn`, `TokenSource` | `RelayConfig::tokens`, `RelayConfig::with_token`, and `RelayLink::tokens().set(..)` on a live link |
| `Player::video_timing(Duration)` | `Player::video_timing(Timestamp)`, with the frame's `timestamp` as it is |
| `Subscription::value_track` returning a `json::snapshot::Consumer` | A `ValueReader` with the same `latest()` and `next()`, which follows a restarted publisher |
| `moq_video::decode::Kind` in `PlayerConfig::decoder`, `with_decoder`, `Player::set_decoder` and `VideoFileConfig::decoder` | `moq_video::decode::Backend`, with the same variants |
| `moq_video::encode::Kind` and `VideoRendition::config.kind` | `moq_video::encode::Backend` and `config.backend` |

## Removed

| Removed | Use instead |
|---|---|
| `Live`, `LiveBuilder`, `BoundNode` | `EndpointConfig`, `Node`, and your own `Router` |
| `Calls::events` | `Calls::ringing()` |
| Room chat in the rooms crate | A broadcast with a JSON track, as `irl room` does |
| `GrantFn`, `Admission`, `Session::set_grant` | A `Policy`, see [Control access](how-to/control-access.md) |
| `Node::accept` | `Node::accepted()` |
| `RelayOffer`, `Transit` | Nothing. A node serves only its own publications |
| `RemoteBroadcast::record` | `RemoteBroadcast::mux_source` with a moq-mux export, see [Record](how-to/record.md) |
| `moq_transport_iroh::{MoqPreset, Congestion}` | `iroh_live_node::{MoqPreset, Congestion}`, also in `iroh_live` |
| `PlayerConfig::record_arrivals`, `with_recorded_arrivals` | Nothing. The decoder reports each picture's arrival, so `FrameTiming::arrived` is always filled |

## Changed behavior

- **Errors.** `EndpointConfig::from_env` and `bind` return an
  `EndpointError`, which converts into `iroh_live::Error::Endpoint`. The
  facade's error carries its metadata in every variant, so a match names it:

  ```rust,ignore
  match err {
      iroh_live::Error::Endpoint(EndpointError::Bind { .. }, _) => { /* port in use */ }
      other => return Err(other),
  }
  ```

  The relay no longer depends on `iroh-live`, only on `iroh-live-node` and
  `iroh-live-rooms`.

- **Access.** `NodeConfig::default()` lets every peer read and publish nothing.
  `LiveLayout::config()` lets each peer publish under its own id. A policy
  also decides the peers this node dials, so a policy that rejects a peer
  stops this node from dialing it. See [Access control](concepts/access.md).
- **Routes.** One route table takes every direct session and relay link. A
  subscription moves between a direct route and a relay route without ending.
- **Latency.** `PlayerConfig::latency` takes moq-mux's media `Delay`,
  re-exported as `iroh_live::media::Delay`, and its `min` is now a floor.
  The playout delay follows the catalog's `delay` and the measured audio
  jitter above it.
- **Upstream types.** A `VideoRendition` holds moq-video's
  `encode::Config`. `set_audio` takes an `AudioEncoding`, which holds
  moq-audio's `encode::Config` in `config` and converts from one, so a bare
  config still works. The `audio_encoding` presets return an
  `AudioEncoding`: set a preset's bitrate through `config.bitrate`.
- **Audio groups.** Each audio group now carries 100 ms of audio, up from
  20 ms, following moq-audio's new default. Shorter groups lose less audio
  on a loss and join a little closer to live, and longer ones mean fewer
  streams at a relay. To keep 20 ms, call
  `with_group_span(Duration::from_millis(20))` on the encoding.
- **The relay.** It pulls tickets only for sessions whose token allows it, or
  with `--open-pulls`. Under `--auth-key`, browsers are decided by moq-auth's
  reference policy. See the [relay reference](reference/relay.md).
- **Value tracks.** `Node::publish_value` and `LocalBroadcast::value_track`
  return a `ValueWriter<T>`. `update(&value)` stamps the value with the time
  it is made and keeps the stamps increasing, so remove any
  `Timed::new(..., Timestamp::from(Instant::now()))` wrapper and any stamp
  counter of your own. Use `update_at(&value, at)` to choose the time
  yourself. The writer finishes the track when its last clone drops, so a
  drop guard that calls `finish` is no longer needed. `producer()` returns
  the moq-json producer for anything else. The writer and `ValueReader`
  return `ValueError`, which `?` converts in a function that returns an
  `n0_error::Result`; `json()` returns the moq-json error behind it for a
  match.
- **moq-net frames.** Every frame moq-net writes now carries a time.
  `write_frame` and `append_group` take a `moq_net::frame::Frame`, built with
  `Frame::new(timestamp, payload)`, and `Timestamp::now()` is gone.
- **Config structs.** `EndpointConfig`, `NodeConfig`, `ConnectOptions`,
  `RelayConfig`, `PlayerConfig`, `VideoEncoding`, `VideoRendition` and
  `Adaptation` are `#[non_exhaustive]`. Build them from `Default` or a
  constructor, then use the `with_*` builders or set fields.

## Prefix grants

A later moq update turned grants from path patterns into path prefixes. A
prefix covers its path and every path beneath it. Nodes on either side of
this change do not interoperate in rooms, and some tokens change meaning:

- **Room paths.** A room broadcast moves from `rooms/<topic>/<member>/<name>`
  to `rooms/<member>/<topic>/<name>`, so each member publishes under one
  prefix. A room with members on both sides still lists them, but no
  broadcast can be subscribed in either direction, and a relay of either
  side refuses the other side's room publications. `live/<id>/...` paths do
  not change.
- **Room tickets on a relay.** A `BroadcastTicket` for an old room path fails
  the relay's ownership check with `NotOwner`. Share a new ticket.
- **Browsers without a token.** On the iroh-live relay they publish only under
  `anon/`, at any depth. A one-segment name such as `?name=hello` is refused;
  use `?name=anon/hello`.
- **Relay flags.** `--auth-public`, `--auth-public-publish` and
  `--auth-public-subscribe` take prefixes, and refuse a wildcard at startup.
  Write `anon/**` as `anon`, and `**` as `""`.
- **JWTs.** A claim that names a bare path, such as `bob/cam`, now covers
  everything beneath it too. A claim with another wildcard, such as `*/cam`,
  is refused. Tokens that moq-auth writes keep the `foo/**` spelling, so
  older relays read them the same.
- **rcan chains.** New chains spell their prefixes `foo/**` and `**`, which
  older verifiers read the same. An older chain whose members are literal
  paths no longer verifies. Issue such chains again.
- **Nested audiences.** A publication beneath another with a narrower
  audience hides the upper one from every link outside its own audience.
  Publish a private broadcast beside a public one, not beneath it.
