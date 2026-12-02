# Summary

# Get started

- [Introduction](introduction.md)
- [Quickstart](getting-started/cli-quickstart.md)
- [Rust quickstart](getting-started/library-quickstart.md)
- [Install](getting-started/install.md)

# Guides

- [Publish a camera, screen or file](guides/publish.md)
- [Watch a broadcast and render it](guides/watch.md)
- [Stream audio](guides/audio.md)
- [Calls and rooms](guides/calls-and-rooms.md)
  - [Make a one-to-one call](guides/call.md)
  - [Run a room](guides/rooms.md)
- [Watch in a browser](guides/browsers.md)
- [Publish through a relay](guides/publish-through-relay.md)

# Concepts

- [How it works](concepts/how-it-works.md)
- [Relays](concepts/relays.md)
- [Access control](concepts/access.md)

# Hosted preview

- [Hosted relays](hosted/relays.md)

# Reference

- [`irl` CLI reference](reference/cli.md)
- [Relay flags and endpoints](reference/relay.md)
- [Cargo features](reference/features.md)
- [Environment variables and files](reference/environment.md)
- [Access defaults and policy API](reference/access.md)
- [Ticket formats](reference/tickets.md)
- [Player settings](reference/player.md)
- [Platform support](reference/platforms.md)
- [Crates and API docs](reference/crates.md)
- [Glossary](reference/glossary.md)
- [Troubleshooting and FAQ](reference/troubleshooting.md)
- [Migrating from the previous release](reference/migration.md)

# Advanced

- [What you can build](advanced/use-cases.md)
- [Sample apps](advanced/samples.md)
- [Tutorial: a video call app](advanced/call-app.md)
- [Run the iroh-live relay](advanced/run-relay.md)
- [Media]()
  - [Record a broadcast](advanced/record.md)
  - [Tune quality and latency](advanced/tune.md)
  - [Send data without media](advanced/data.md)
  - [Publish at your own path](advanced/custom-paths.md)
- [Access]()
  - [Use tokens](advanced/tokens.md)
  - [Control access](advanced/control-access.md)
- [Platforms]()
  - [Use iroh-live on Android](advanced/android.md)
  - [Publish from a Raspberry Pi](advanced/raspberry-pi.md)
- [Deeper concepts]()
  - [Broadcasts, tracks and renditions](advanced/broadcasts.md)
  - [Nodes, sessions and routes](advanced/nodes.md)
  - [Paths, layouts and tickets](advanced/paths.md)

# Internals

- [Internals overview](internals/index.md)
  - [The node and its transport](internals/transport.md)
  - [Authorization and audiences, explained](internals/auth-explained.md)
  - [Peer-to-peer and the relay](internals/p2p-relay.md)
  - [Publishing](internals/publish.md)
  - [Subscribing](internals/subscribe.md)
  - [Adaptive rendition switching](internals/adaptive.md)
  - [Playout and A/V sync](internals/playout.md)
  - [Instrumentation and tests](internals/devtools.md)
- [Contributing](internals/contributing.md)
