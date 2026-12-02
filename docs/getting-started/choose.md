# Do I need a relay?

Usually not. Two devices that run iroh-live connect to each other directly,
and you run no server. Two different servers are called a relay, and only
one of them is ever yours to run:

| Your setup | What you need | Who runs it |
|---|---|---|
| Native apps or `irl` on both sides, a few viewers | Nothing. The publisher serves each viewer directly | Nobody |
| Peers behind strict NATs or firewalls | An *iroh relay*, which iroh uses on its own when no direct path exists. It forwards encrypted packets and cannot read the media | n0 runs public ones, and iroh uses them by default |
| Viewers in browsers | The *iroh-live relay*. A browser cannot dial an iroh endpoint, so it connects to the relay over WebTransport | You |
| More viewers than the publisher's uplink can serve | The *iroh-live relay*. The publisher sends each broadcast to it once, and the relay serves every viewer | You |

A node serves each of its viewers itself, so its uplink sets the limit: the
uplink divided by the bitrate of the rendition that the viewers pick.
Calls and rooms never go through an iroh-live relay: each member sends to
the others directly.

## When iroh-live fits

iroh-live fits when devices should talk to each other without a server that
you run. Examples are a camera that a phone watches, a call between two apps,
a small room, or a fleet of Raspberry Pis. iroh finds a direct path through
most NATs, and falls back to an iroh relay where it cannot.

The iroh-live relay reads the media it forwards. Send a broadcast to one only
if you trust whoever runs it. [Relays](../concepts/relays.md) explains what
each kind of relay can see.

## Where to go next

- [Run the iroh-live relay](../guides/run-relay.md) sets up the relay.
- [Serve browsers](../guides/browsers.md) shows a broadcast in a browser.
- [Publish through a relay](../guides/publish-through-relay.md) pushes
  broadcasts to a relay from a node.
