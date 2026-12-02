# Summary

[Introduction](introduction.md)
[What you can build](use-cases.md)

# Start here

- [Quickstart: live video in two minutes](getting-started/cli-quickstart.md)
- [Your first program](getting-started/library-quickstart.md)
- [Tutorial: a video call app](getting-started/call-app.md)
- [Do I need a relay?](getting-started/choose.md)
- [Install and build](getting-started/install.md)

# Guides

- [Media]()
  - [Publish a camera, screen or file](guides/publish.md)
  - [Stream audio without video](guides/audio.md)
  - [Watch a broadcast and render it](guides/watch.md)
  - [Record a broadcast](guides/record.md)
  - [Tune quality and latency](guides/tune.md)
- [Calls and rooms]()
  - [Make a one-to-one call](guides/call.md)
  - [Run a room](guides/rooms.md)
  - [Send data without media](guides/data.md)
- [Relays and browsers]()
  - [Run the iroh-live relay](guides/run-relay.md)
  - [Serve browsers](guides/browsers.md)
  - [Publish through a relay](guides/publish-through-relay.md)
- [Access and identity]()
  - [Control access](guides/control-access.md)
  - [Use tokens](guides/tokens.md)
  - [Publish at your own path](guides/custom-paths.md)
- [Platforms]()
  - [Use iroh-live on Android](guides/android.md)
  - [Publish from a Raspberry Pi](guides/raspberry-pi.md)
- [Sample apps](samples.md)

# Concepts

- [How it fits together](concepts/overview.md)
- [Broadcasts, tracks and renditions](concepts/broadcasts.md)
- [Nodes, sessions and routes](concepts/nodes.md)
- [Paths, layouts and tickets](concepts/paths.md)
- [Relays](concepts/relays.md)
- [Access control](concepts/access.md)
- [Calls and rooms](concepts/calls-and-rooms.md)

# Reference

- [Crates and API docs](reference/crates.md)
- [`irl` CLI reference](reference/cli.md)
- [Relay flags and endpoints](reference/relay.md)
- [Cargo features](reference/features.md)
- [Environment variables and files](reference/environment.md)
- [Access defaults and policy API](reference/access.md)
- [Ticket formats](reference/tickets.md)
- [Player settings](reference/player.md)
- [Platform support](reference/platforms.md)
- [Glossary](glossary.md)

# Internals

- [Internals overview](architecture/index.md)
  - [The node and its transport](architecture/transport.md)
  - [Authorization and audiences, explained](architecture/auth-explained.md)
  - [Peer-to-peer and the relay](architecture/p2p-relay.md)
  - [Publishing](architecture/publish.md)
  - [Subscribing](architecture/subscribe.md)
  - [Adaptive rendition switching](architecture/adaptive.md)
  - [Playout and A/V sync](architecture/playout.md)
  - [Instrumentation and tests](architecture/devtools.md)

# Help

- [Troubleshooting and FAQ](troubleshooting.md)
- [Migrating from the previous release](migration.md)
- [Contributing](contributing.md)
