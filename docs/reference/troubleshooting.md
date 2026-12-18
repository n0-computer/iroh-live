# Troubleshooting and FAQ

Each entry starts from what you see. For more detail, run the command again
with `RUST_LOG=info`, or with a filter from
[`RUST_LOG`](cli.md#rust_log).

## Connecting

### `irl watch` waits and never connects

- **The publisher is not running, or has a new key.** A ticket names the
  publisher's endpoint id, and without `IROH_SECRET` every run of
  `irl publish` makes a new one. Use the ticket from the current run, or set
  `IROH_SECRET` on the publisher.
- **The machines cannot find each other.** Without internet access, peers on
  one network find each other through mDNS, which some networks and
  container setups block. With internet access, iroh looks the endpoint id up
  through DNS and pkarr.
- **A firewall blocks UDP.** iroh needs outgoing UDP. When a direct path
  fails, it forwards through an iroh relay, which needs outgoing HTTPS.

### The ticket changes on every run

Set [`IROH_SECRET`](cli.md#iroh_secret) to a fixed key.
In Rust, bind with `EndpointConfig::from_env()`, not
`EndpointConfig::default()`.

### A Rust publisher logs that no peer can connect

The node is neither mounted on a router nor attached to a media relay, so nobody can
dial it. Mount it with `node.mount(Router::builder(endpoint)).spawn()`, and
keep the router alive. See [Nodes, sessions and routes](../advanced/nodes.md#mounting-the-node).

### A peer is rejected, or a dial fails with `Rejected`

The policy of this node or the other one refused the peer. A filter, such as
a contact list, covers both directions, so it also stops this node from
dialing a stranger. See [Control access](../advanced/control-access.md).

### A subscribe fails with `NotGranted`, or a call with `calls::Error::NotGranted`

A read [claims](../concepts/access.md#what-goes-into-nodeconfig) its path
for the publisher only in the publisher's own spot or outside the node's
peer areas. A path in another peer's spot, in a reserved prefix, or in a
peer group the publisher is not a member of is refused, and so is a read
once the peer holds 64 claimed paths. Grant the path in the policy, or move
it out of the peer areas. Two peers with different home areas also miss
each other, since each looks for the other's broadcasts in its own.

### A session is refused with "the grant publishes under ..., above ..."

This is `Error::GrantAbovePeerArea`. The node's policy, or a media relay's
token, grants publishing at a prefix above a peer area, such as the empty
prefix of `Grant::everything()` above `live`, or `rooms` above every room.
Grant the area's root, such as `live`, which keeps each peer to its spot
there, and prefixes beside the areas for anything else. See
[Paths and tickets](../concepts/paths.md#peer-areas-and-spots).

### A broadcast is unpublished as soon as it is published

The last handle of the `Publication` dropped. `let _ =
node.publish("cam").build::<B>()?` drops it at once, and so does a handle
that a helper function returns to nobody. Bind the handle to a name and keep
it for as long as the broadcast should stay published. The node logs at debug
level when a publication ends right after it started.

## Picture and sound

### The window stays black for a moment

A viewer needs a keyframe before it can show a picture, and the publisher
sends one every two seconds by default. Lower `--keyframe-interval` on the
publisher to shorten the wait. The encoder keeps to its target bitrate, so
more keyframes cost picture quality, not bandwidth. A rendition switch
waits for a keyframe as well.

### There is no sound in my program

`PlayerConfig::default()` does not subscribe to audio. Use
`PlayerConfig::default().with_audio(AudioMode::Play(engine))`, which needs the `playback` feature. See
[Watch a broadcast](../guides/watch.md#play-the-audio).

### The camera is busy, or opens and delivers nothing

- On Linux without PipeWire, a camera opens through V4L2, which holds it
  exclusively. Close the other application, or use a build with the
  `pipewire` feature, where several applications share PipeWire's camera.
- On a Raspberry Pi, `/dev/video0` is the raw sensor and never delivers a
  picture. Use `--video rpicam`, see [Raspberry Pi](../advanced/raspberry-pi.md).
- `irl devices` lists what this machine can open.

### Screen capture shows a dialog every time, or fails on Wayland

On Wayland, screen capture goes through the desktop portal's picker, which
needs the `pipewire` feature. `irl` keeps the portal's grant, so on a desktop
that keeps grants, the next run shares the same screen without asking.

### H.265 or AV1 fails to encode or decode

There is no software decoder for H.265 or AV1, and no software encoder for
H.265. They need a hardware backend, such as VA-API, NVIDIA or VideoToolbox.
Use H.264, the default, where no hardware backend exists. See
[Video codecs](codecs.md).

### A named encoder or decoder fails instead of falling back

A backend passed by name, such as `--decoder vaapi`, is the only one tried.
Use `auto` to fall back to software.

## Latency

### The picture lags

- Check the `Net` section of the stats overlay, which `irl watch --debug`
  shows. A long round trip or loss points at the link, and the player then
  holds more and steps down the ladder.
- `--latency realtime` holds less than the default. `--latency smooth` holds
  more, which helps on Wi-Fi.
- On a Raspberry Pi 4, the hardware decoder adds about 700 ms. Use
  `--decoder openh264`.
- Through an iroh relay, every packet takes an extra round trip. `RUST_LOG`
  with `iroh_live_node::link=trace` shows whether the path goes through an iroh relay.

[Tune quality and latency](../advanced/tune.md) covers the settings.

## Browsers

### The page does not load, or reports an SSL error

Open the media relay over `http://`, not `https://`. The page pins the media relay's
self-signed certificate, which only works from an `http:` page. See
[Watch in a browser](../guides/browsers.md).

### The browser connects, then fails with a 404 on `ws://`

The browser has no usable WebTransport and fell back to WebSocket, which the
media relay does not serve. Use Chromium, or Firefox 153 or newer. Safari does not
work.

### The media relay exits with "no access setting"

The media relay needs to know who may read from it. Pass `--auth-key` or
`--rcan-principal` for token holders, `--auth-public-subscribe` for a public
area, or `--auth-open` for local use, which lets anyone who reaches the media
relay read every broadcast. `--auth-open-pulls` alone is not enough, since
it grants no reading. See [Access](relay.md#access).

### The media relay refuses a ticket

The media relay pulls a ticket only for a session whose token lets it pull
the ticket's path: a chain with `read` and `use` on it, from `irl rcan mint
--pull`, or with `--auth-open-pulls` for any session it admits to read the
path. It also pulls only a ticket in its publisher's spot, such as
`live/<peer>/<name>`. See [Pulls](relay.md#pulls).

### `irl publish` says the media relay refused this node

The media relay is private, and does not accept the token, or there is none.
Pass a token with `--relay-token-file`: a JWT signed with the media relay's
key, or an rcan chain from one of its principals. A chain also needs `--key`
with the key its last link names. An expired token needs a fresh one. The
[access reference](relay.md#access) lists what the media relay accepts.

### `irl watch` cannot play a broadcast that is on the media relay

`irl watch` takes a ticket, which names a publisher, not a media relay. A broadcast
that only exists on the media relay, such as one a browser published, needs a node
that attaches to the media relay and subscribes with `Via::Relays`. See
[Publish through a media relay](../guides/publish-through-relay.md#reading-from-a-media-relay).

## Building

### The build fails on Linux with a missing library

Install the system libraries in [Install](../getting-started/install.md#build-irl-from-source).
A library build without `capture`, `pipewire` and `render` needs none of them.

### Types from moq do not match

Your crate builds a moq crate from another git rev or version than iroh-live
does. Use the same rev, see [Install](../getting-started/install.md#use-the-library).

### Why is iroh-live not on crates.io?

It depends on `rcan` and the moq crates from git, and a crate with git
dependencies cannot be published. See
[Install](../getting-started/install.md#use-the-library).

## Known gaps

- Adaptation compares the link's estimate against each rung's advertised
  bitrate, which is the encoder's ceiling, not what it sends.
  `Adaptation::fit_ratio` covers the gap, and it was measured on few
  encoders and networks.
- A subscriber measures loss over its own packets, which are mostly
  acknowledgements, so its loss figure is rough.
- Not every feature has been tried on every platform. See
  [Platform support](platforms.md).
- No node forwards another node's broadcasts. Only a media relay does.
- A media relay cannot revoke a JWT before it expires, except by removing its
  key, nor an rcan chain, except by removing its principal and restarting.
