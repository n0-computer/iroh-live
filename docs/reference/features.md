# Crates and features

Most applications depend on `iroh-live` alone. It re-exports the node as
`iroh_live::node`, the media crates as `iroh_live::media`, moq-net as
`iroh_live::moq_net`, the value-track writer as `iroh_live::ValueWriter`, and
the rooms crate as `iroh_live::rooms` behind the `rooms` feature.

```text
  irl (CLI)          your application           iroh-live-relay
       \                    |                    /      (browsers)
        +------------ iroh-live (facade) -------+
           |                |                  |
    media: moq-ext-*    iroh-live-node     iroh-live-rooms
    (publisher, player,  (routes, access,   (gossip rooms)
     sources, adaptive)   relay links)
           |                |
    moq-video, moq-audio  moq-transport-iroh -- iroh
```

| Crate | What it is | Depends on iroh |
|---|---|---|
| [`iroh-live`](../../iroh-live) | The facade: `Calls`, `SubscriptionExt`, `RoomExt`, `RoomsNode`, and the re-exports of the crates below | yes |
| [`iroh-live-node`](../../iroh-live-node) | The node: route table, publications and audiences, sessions, relay links, policies, link statistics, `BroadcastTicket`, `LiveLayout`, `EndpointConfig`, `MoqPreset` | yes |
| [`moq-transport-iroh`](../../moq-transport-iroh) | MoQ sessions over iroh connections: dial, accept, ALPN negotiation | yes |
| [`moq-transport-noq`](../../moq-transport-noq) | MoQ sessions over plain noq connections: dial by socket address, accept, TLS configs that offer the MoQ ALPNs. Nothing in the workspace uses it yet | no |
| [`iroh-live-rooms`](../../iroh-live-rooms) | Rooms: gossip membership and members-only broadcasts. No media | yes |
| [`moq-ext-access`](../../moq-ext-access) | Grants, policies, token verifiers, the `Layout` trait and audiences | no |
| [`moq-ext-publisher`](../../moq-ext-publisher) | `LocalBroadcast`: encodes sources into a ladder of renditions | no |
| [`moq-ext-player`](../../moq-ext-player) | `RemoteBroadcast` and `Player`: rendition choice, A/V sync, recording input | no |
| [`moq-ext-adaptive`](../../moq-ext-adaptive) | Rendition choice and decoder handover as pure state machines | no |
| [`moq-ext-json`](../../moq-ext-json) | `ValueWriter`: a latest-value JSON track writer that stamps each update | no |
| [`moq-ext-sources`](../../moq-ext-sources) | Video and audio sources: test pattern, files, capture, push senders | no |
| [`moq-ext-egui`](../../moq-ext-egui) | egui video views and the debug overlay | no |
| [`moq-ext-bevy`](../../moq-ext-bevy) | Bevy video textures, in a workspace of its own | no |
| [`iroh-live-cli`](../../iroh-live-cli) | The `irl` binary | yes |
| [`iroh-live-relay`](../../iroh-live-relay) | The media relay server | yes |

The `moq-ext-*` crates have no iroh dependency, so each could move into moq
upstream.

Capture, codecs and rendering come from moq's
[moq-video and moq-audio](https://doc.moq.dev/lib/rs/), which
`iroh_live::media::video` and `iroh_live::media::audio` re-export.

## API docs

The crates are not on crates.io yet, so docs.rs has no pages for them. The
documentation site hosts the [API docs](https://iroh.live/api/), built from `main` with every
feature on. Start at [`iroh_live`](https://iroh.live/api/iroh_live/). To build them from a
checkout:

```sh
cargo doc --workspace --all-features --no-deps --open
```

The crate-level docs of `iroh-live` list which futures are cancellation safe
and what dropping each one leaves behind.

## Cargo features

This section is the single list of the workspace's Cargo features. Most
applications depend on `iroh-live` and pick features there. It passes each one
through to the crates below it. The crates without a table here have no
features.

### iroh-live

`crypto-aws-lc-rs`, `rcan`, `mdns`, `portmapper` and `openh264` are on by
default. `player` is the receive side, `publisher` the send side. A device
feature turns on its side; a backend or codec feature turns on no side and
applies to whichever side is on.

| Feature | Enables | Implies | Platform |
|---|---|---|---|
| `crypto-rind` | rind, pure Rust, as the crypto backend. Needs default features off | | all |
| `crypto-ring` | ring as the crypto backend, for iroh's `tls-ring` | | all |
| `crypto-aws-lc-rs` | aws-lc-rs as the crypto backend, for iroh's `tls-aws-lc-rs`. The default | | all |
| `full` | The usual app set | `media`, `capture`, `playback`, `render`, `record`, `pipewire`, `pulseaudio` | all |
| `media` | Both sides of `iroh_live::media` | `player`, `publisher` | all |
| `player` | Receive: `RemoteBroadcast`, `Player`, the decoders, `media::SubscriptionExt`, and `media::RoomExt` with `rooms` | | all |
| `publisher` | Send: `LocalBroadcast`, the encoders, the sources, the test pattern | | all |
| `capture` | Camera, screen and microphone | `publisher` | all |
| `file` | `MediaFile` for MP4, `AudioSource::file` for WAV, MP3 and MP4 | `publisher` | all |
| `rpicam` | The Raspberry Pi camera through `rpicam-vid` | `publisher` | Linux |
| `playback` | Speaker output, `AudioMode::Play` | `player` | all |
| `render` | GPU rendering through wgpu, re-exported as `media::wgpu` | `player` | all |
| `record` | `RemoteBroadcast::mux_source`, for moq-mux exports | `player` | all |
| `aec` | Echo cancellation for the microphone | `capture`, `playback` | all |
| `pipewire` | PipeWire audio devices. With `publisher` it also builds device capture, as `capture` does, with PipeWire's camera and the portal's screen picker through `PortalGrant`. Links `libpipewire-0.3` | no side; device capture with `publisher` | Linux |
| `pulseaudio` | PulseAudio audio devices | no side | Linux |
| `vaapi` | VA-API decode with `player`, encode with `publisher`, Intel and AMD | no side | Linux |
| `nvidia` | NVDEC with `player`, NVENC with `publisher` | no side | Linux |
| `v4l2` | The V4L2 memory-to-memory H.264 codec of ARM SoCs, such as a Pi 4 | no side | Linux |
| `openh264` | OpenH264, the software H.264 codec that automatic selection falls back to: decode with `player`, encode with `publisher`. On by default. Without it, a host without a hardware H.264 codec can neither play nor publish H.264. Compiles OpenH264's C++ and assembly sources | no side | all |
| `rooms` | `iroh_live::rooms`, the `iroh-live-rooms` crate, and `RoomsNode` | | all |
| `jwt` | `policy::JwtVerifier`, which verifies moq-relay's JWTs with moq-auth, and so compiles rind in | | all |
| `rcan` | `policy::RcanVerifier` and `policy::Chain`, which verify and build rcan capability chains. On by default | | all |
| `qlog` | A qlog trace of every QUIC connection, written into the directory `QLOGDIR` names. Without `QLOGDIR`, nothing is written | | all |
| `mdns` | `Mdns` and `EndpointConfig::with_mdns`: peers on one network find each other through mDNS, without internet access. On by default. Without it, an endpoint id resolves only through pkarr and DNS | | all |
| `portmapper` | iroh asks the local router for a port mapping over UPnP, PCP and NAT-PMP. On by default. Without it, connections rely on hole punching and iroh relays | | all |

Without `player` or `publisher`, `iroh-live` is the node, tickets, layouts
and calls, with no codec dependency. A `player`-only build has no
`moq-ext-publisher`; with `openh264` it still builds OpenH264's encoder,
since moq-video vendors OpenH264 as one library.

`player` decodes without a speaker; `playback` adds the speaker.

### Crypto backend

The `crypto-*` features pick one rustls `CryptoProvider` for iroh's QUIC and
TLS, its iroh relay and DNS clients, and moq's QUIC, WebTransport and media
relay listeners. `iroh_live::crypto_provider` installs it as rustls's process
default on first use, before an endpoint or a moq config is built, and every
endpoint `MoqPreset`, `MinimalPreset` and `EndpointConfig` build runs on that
same provider. A provider the process installed before is kept and used
instead, and a warning names it if it is not the selected backend. Two such
installs can come without the application asking: moq's own transports, as in
a media relay built on moq-relay, install rind when they run first, and
rustls installs ring on the first `ClientConfig::builder()` when it has only
its `ring` feature on, as through reqwest's `rustls-tls`.

iroh seals its QUIC tokens with the first TLS 1.3 suite of the provider,
under a 32-byte key. rind lists AES-128-GCM first on CPUs with AES
instructions, so the rind that `crypto_provider` installs lists AES-256-GCM
first. If the provider installed before lists a suite with a shorter key
first, iroh gets a copy with AES-256-GCM moved to the front, and moq keeps
the process default.

Features are additive, so a build can end up with more than one. aws-lc-rs
wins over ring, as in iroh, and both win over rind. aws-lc-rs and ring offer
the post-quantum X25519MLKEM768 key exchange first. Since `crypto-aws-lc-rs`
is on by default, an app that asks for `crypto-ring` or `crypto-rind` still
runs on aws-lc-rs unless it also sets `default-features = false`:

```toml
iroh-live = { git = "https://github.com/n0-computer/iroh-live", default-features = false, features = ["crypto-ring", "rcan", "mdns", "portmapper", "openh264", "full"] }
```

`default-features = false` also turns `rcan`, `mdns`, `portmapper` and
`openh264` off, so list them again, as above, if the app verifies or builds
rcan chains, finds peers on the local network, wants port mappings or
encodes and decodes H.264 where the host has no hardware codec.

A build with none of the `crypto-*` features compiles no backend. It runs on
the provider the application installs as rustls's process default before it
binds an endpoint, such as one of its own. Without one, `crypto_provider`
returns `None`, the presets set no provider, and binding the endpoint fails
with iroh's `BindError::InvalidCryptoProvider`. Whether a bind works then
depends on whether something installed a process default first, so an app
that turns on no `crypto-*` feature installs its provider before it binds an
endpoint.

Any crate in the graph that depends on iroh-live, iroh-live-node or
iroh-live-relay with default features turns aws-lc-rs back on, so a library
should depend on them with `default-features = false` and leave the backend
to the app. The workspace's own dependencies do so, and each binary in the
workspace names its backend: `irl` uses aws-lc-rs, the Raspberry Pi and
Android demos use ring. Each binary names `mdns`, `portmapper` and
`openh264` as well, which a library leaves to the app in the same way.

rind is compiled in only where something asks for it: `crypto-rind`, the
`jwt` feature, whose verifier runs on moq-auth and moq-auth on rind, and
iroh-live-relay, which embeds moq-relay. Without them an app's graph holds
neither rind nor moq's own QUIC stack. JWTs are for bearer tokens, the ones
browsers and other clients without an iroh key present; between iroh nodes
rcan chains do that job without rind. `crypto-rind` builds neither ring nor
aws-lc-rs, and needs no C toolchain for TLS. `crypto-ring` and
`crypto-aws-lc-rs` need a C compiler, for ring and for aws-lc-sys.
aws-lc-sys needs CMake only for FIPS, no-asm, sanitizer or bindgen builds.

iroh's `presets::N0` and `presets::Minimal` exist only with one of iroh's
`tls-*` features, so a `crypto-rind` build does not have them. Use
`MoqPreset` and `MinimalPreset` instead.

The audio server behind `pipewire` and `pulseaudio` is checked at runtime,
so a build with either still runs on a system without that server, and
`full` can carry both.

A Linux-only feature compiles to nothing on other platforms. macOS and
Windows get their capture and codec frameworks without a feature. Android's
MediaCodec needs moq-video's `mediacodec` feature, see
[Use iroh-live on Android](../advanced/android.md).

H.265 and AV1 have no software decoder, and H.265 has no software encoder;
without `openh264`, H.264 has neither. They need a hardware backend, such as
`vaapi` or `nvidia` on Linux or VideoToolbox on macOS. See [Video
codecs](codecs.md).

### iroh-live-cli

`irl` always has `capture`, `file`, `playback`, `render`, `rooms`,
`record` and `openh264`. Every other feature but `qlog` is on by default, so
`cargo install --path iroh-live-cli` builds every backend the platform can
reach.

| Feature | Default | Effect |
|---|---|---|
| `aec` | yes | Echo cancellation for `irl call` and `irl room` |
| `pipewire` | yes | PipeWire audio devices, PipeWire's camera as `cam`, and the portal's picker as `screen`, `screen:portal` and `window:portal` (Linux) |
| `pulseaudio` | yes | PulseAudio audio devices (Linux) |
| `rpicam` | yes | `--video rpicam` (Linux) |
| `vaapi`, `nvidia` | yes | Hardware encode and decode (Linux) |
| `v4l2` | yes | `--encoder v4l2` and the matching decoder (Linux) |
| `qlog` | no | A qlog trace of every connection into `QLOGDIR` |

On Linux, the default build needs `libpipewire` and `libclang`, see
[Install](../getting-started/install.md#build-irl-from-source).

### The lower crates

Applications that skip the facade pick the same features on the crates that
define them:

| Crate | Features | Default |
|---|---|---|
| `moq-ext-publisher` | `capture`, `pulseaudio`, `aec`, `pipewire`, `file`, `rpicam`, `vaapi`, `nvidia`, `v4l2`, `openh264` | `openh264` |
| `moq-ext-player` | `playback`, `render`, `record`, `aec`, `pipewire`, `pulseaudio`, `vaapi`, `nvidia`, `v4l2`, `openh264`, `test-util` | `openh264` |
| `moq-ext-sources` | `pattern`, `file`, `capture`, `pulseaudio`, `aec`, `pipewire`, `rpicam`, `serde` | `pattern` |
| `moq-ext-access` | `jwt`, `rcan` | none |
| `moq-ext-bevy` | `player` | `player` |
| `iroh-live-node` | `crypto-rind`, `crypto-ring`, `crypto-aws-lc-rs`; `jwt` and `rcan`, forwarded to `moq-ext-access`; `mdns`; `portmapper` and `qlog`, forwarded to `iroh`; `test-util` | `crypto-aws-lc-rs`, `rcan`, `mdns`, `portmapper` |
| `moq-transport-noq` | `crypto-rind`, `crypto-ring`, `crypto-aws-lc-rs`, with the precedence of `iroh-live-node`; `platform-verifier`; `runtime-tokio`, forwarded to `noq` | `crypto-aws-lc-rs` |
| `iroh-live-rooms` | `test-util` | none |
| `iroh-live-relay` | `crypto-rind`, `crypto-ring`, `crypto-aws-lc-rs`, `qlog`, `test-util` | `crypto-aws-lc-rs` |

`moq-ext-access` keeps `rcan` off by default, since it does not assume a
transport whose peers hold ed25519 keys. `iroh-live-relay` always builds the
JWT and rcan verifiers. On `moq-ext-player`, `aec` is an alias of `playback`,
which brings moq-audio's echo canceller; it is kept so that `aec` names the
echo canceller on every crate that has one and `iroh-live`'s `aec` forwards
to each.

`moq-ext-publisher` and `moq-ext-player` encode and decode H.264 with their
default features, in software where no hardware codec opens. Without `openh264`
they need a hardware backend for it. They cannot open a device or draw until
`capture`, `playback` or `render` is on. `moq-ext-sources` decodes MP4 files
with whichever backends the build has, so its `file` feature does not turn
OpenH264 on by itself. The `test-util` features hold test helpers and are not a
public API.

### qlog

With `qlog` on, every endpoint bound with `MoqPreset` or `EndpointConfig`, or
given `Congestion::transport_config`, writes one qlog file per QUIC connection
into the directory the `QLOGDIR` environment variable names. The variable is
read, and the directory created, when the transport config is built: as
`EndpointConfig::bind` binds, or as `MoqPreset` is applied to a builder.
Without `QLOGDIR` nothing is written, and setting it later has no effect on an
endpoint already built.
`iroh-live`, `irl` (`iroh-live-cli`) and `iroh-live-relay` forward the
feature. The media relay traces its iroh connections, but not the browsers'.

Each file is named `iroh-live-<unix ms>-<connection id>-<client|server>.qlog`.
The connection id is the client's first destination id, so the client and
server files of one connection share it, and you can pair the two ends. Tools
such as [qvis](https://qvis.quictools.info/) show the packets, losses,
congestion window and RTT, and so where a stalled connection stops sending.

```sh
cargo install --path iroh-live-cli --features qlog
QLOGDIR=./qlog irl publish
```

Disk use has no limit. The trace logs every packet each side sends and
receives, so a file is about as large as the data of its connection, and
nothing rotates, caps or deletes the files. A publisher that sends 3 Mbit/s
writes about 1.3 GB per hour for each subscriber. Set `QLOGDIR` only while
you diagnose, and do not leave it set on a long-running node.

Two more things to know before you turn it on:

- `QLOGDIR` is a shared name. quiche, ngtcp2 and curl read it too, so a
  `QLOGDIR` set for one of them in a shell profile or service unit also
  starts the traces here.
- The traces hold the peers' IP addresses. Check that before you attach one
  to a public issue.
