# Calls and rooms

A call connects two devices in both directions, and a room connects several.
Both run directly between the devices, with no server in the middle. They are
conventions over broadcasts, and neither adds a new kind of connection.

## In short

```sh
irl call                             # prints this side's ticket and waits
irl call <TICKET>                    # on the other machine
irl room --display-name alice        # opens a room and prints its ticket
irl room --display-name bob <TICKET> # joins it
```

[Make a one-to-one call](call.md) and [Run a room](rooms.md) have the Rust
programs. The rest of this page explains how both work.

## Calls

In a one-to-one call, each side publishes one broadcast at
`live/<endpoint id>/call`, hidden from every peer at first, and subscribes to
the other's. *Ringing* a peer shows this side to it and sets the peer's ring
in the side's `rings/<peer id>` track, which that peer reads over its session
with the caller. No listing names the track, but every peer shown the side can
ask for it by the id of a peer it knows, and can tell when the caller rang
that peer. The track holds only its newest value, a random number while it
rings and `null` otherwise, but each value carries the time it was written.
So the reader learns when the caller last rang, answered or gave up on that
peer, sees each later ring as it happens, and may learn when the earlier ones
started and ended. The track goes once that peer has no call and no session
with the caller. The peer answers by ringing back and
subscribing to the caller's side, and hanging up hides the side again, which
ends the peer's read.

`iroh_live::calls::CallService` implements this, and the [call guide](call.md)
shows the setup. Its `ticket()` names this side for a peer to call, and
`next_ring()` waits for a peer that rings. `irl call` and the
[Android demo](../advanced/android.md) use the same convention, so they can
call each other. A policy that admits only contacts also keeps strangers from
ringing.

## Rooms

A room is an [iroh-gossip](https://github.com/n0-computer/iroh-gossip) topic,
where the members announce themselves and the names of the broadcasts they
publish into the room. Each room runs on a
[peer group](../concepts/peer-groups.md) at `rooms/<room id>`. A member
publishes at `rooms/<room id>/<endpoint id>/<name>`, to an audience of the
current members, and subscribes to the members it wants to show.

- A *room ticket* holds the room's secret and some bootstrap members. The
  gossip topic and the public room id derive from the secret. Anyone who has
  the ticket can join and read the room, so it is a secret.
- A member that leaves, or whose lease runs out, drops out and loses access
  to the others' room broadcasts at once. A member that vanishes stays
  listed until its lease runs out, two to two and a half minutes after its
  last renewal, and turns `Disconnected` sooner when its last direct session
  with this node closes (see [Membership](rooms.md#membership)).
- No server mixes the media. Without a media relay that the members attach
  as trusted, each member sends its media to every member that shows it, so
  such rooms suit small groups.

Rooms live in the `iroh-live-rooms` crate, behind the `rooms` feature of
`iroh-live`, and know nothing about media.

## Where to go next

- [Make a one-to-one call](call.md)
- [Run a room](rooms.md)
