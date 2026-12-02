# What you can build

Each recipe below starts with one `irl` command that shows the idea working,
then points at the guides and samples that build it into an application.

## Watch a camera from a phone

A camera at home, in a workshop or on a robot publishes its stream, and a
phone anywhere watches it. Both sides connect directly, with no server.

```sh
irl publish --video cam
```

The [Android demo](../demos/android) scans the QR code that `irl publish`
prints. [Publish a camera, screen or file](guides/publish.md) opens the
camera in Rust, and [Use iroh-live on Android](guides/android.md) explains
the app. Set [`IROH_SECRET`](reference/environment.md#iroh_secret) so that
the ticket stays the same across restarts.

## A one-to-one call app

Two people call each other: each side publishes its camera and microphone,
and plays the other.

```sh
irl call
```

The [video call tutorial](getting-started/call-app.md) builds a desktop call
app with a window and echo cancellation. [Make a one-to-one call](guides/call.md)
covers ringing, answering and hanging up.

## A small room

A few members publish to each other over a gossip topic, with no server in
the middle. This suits a meeting of a few people or a set of cameras that all
see each other.

```sh
irl room --display-name alice
```

[Run a room](guides/rooms.md) has the program. Every member sends to every
other member, so a room stays small.

## A stream to many viewers and browsers

One publisher reaches a large audience, or viewers in browsers, through the
iroh-live relay. The publisher sends once, and the relay serves everyone.

```sh
irl publish --relay <RELAY_ENDPOINT_ID>
```

[Do I need a relay?](getting-started/choose.md) explains when you need one.
[Run the iroh-live relay](guides/run-relay.md), [Serve browsers](guides/browsers.md)
and [Publish through a relay](guides/publish-through-relay.md) set it up.

## A fleet of Raspberry Pis

Each Pi publishes its camera with the Pi's hardware encoder, and a control
room or a script watches them.

```sh
irl publish --video rpicam
```

[Publish from a Raspberry Pi](guides/raspberry-pi.md) covers the camera, the
hardware codecs and cross-compiling. The [Pi Zero demo](../demos/pi-zero)
shows the ticket on an e-paper display. [Control access](guides/control-access.md)
limits who may watch.

## Audio alone

A voice channel, an intercom or a radio stream needs no video, and runs on a
machine without a display.

```sh
irl publish --video none
```

[Stream audio without video](guides/audio.md) covers the CLI and Rust.

## Where to go next

- [Sample apps](samples.md) lists every program in the repository that you
  can run.
- [How it fits together](concepts/overview.md) explains the model behind the
  recipes.
