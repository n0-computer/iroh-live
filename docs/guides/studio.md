# Run a studio

A small studio has several sources, such as cameras on different machines,
that take turns at one path on a media relay, `channel/main` here. Each
source holds an rcan chain that lets it publish under `channel/`, and anyone
may watch the channel without a token. Viewers keep watching the path while
the sources change.

## In short

```sh
iroh-live-relay --rcan-principal <STUDIO_KEY> --auth-public-subscribe channel
irl publish --key cam-a --relay <RELAY_ENDPOINT_ID> --relay-token-file cam-a.chain --path channel/main
irl watch --relay <RELAY_ENDPOINT_ID> --path channel/main
```

## Issue the sources' rights

The operator keeps a principal key, and each source has its own key. `irl
key` prints a stored key's public key and creates the key on first use. No
other command creates a key, so create each one before you use it:

```sh
# On the operator's machine.
irl key studio

# On each source.
irl key cam-a
irl key cam-b
```

The operator then issues each source a chain that lets it publish under
`channel/`, and copies the file to that source:

```sh
irl rcan mint --key studio --to <CAM_A_KEY> --publish channel --ttl 8h --out cam-a.chain
irl rcan mint --key studio --to <CAM_B_KEY> --publish channel --ttl 8h --out cam-b.chain
```

A chain names the key it was issued to, so a stolen file is of no use
without that key. Issue chains for the length of a production, and mint new
ones for the next. [Use tokens](../advanced/tokens.md#on-the-media-relay)
covers chains and their delegation.

## Start the media relay

```sh
iroh-live-relay --rcan-principal <STUDIO_KEY> --auth-public-subscribe channel
```

The media relay admits chains from the studio key, and lets anyone read
under `channel/`, browsers included. It prints its endpoint id, which
sources and viewers pass as `--relay`. [Run a media relay](run-relay.md)
covers the rest of the setup, such as ports and the secret key.

To keep the channel private, leave out `--auth-public-subscribe`. Then
issue each `irl` viewer a chain that reads under `channel/`, for the key
that `irl key viewer` prints on the viewer's machine:

```sh
iroh-live-relay --rcan-principal <STUDIO_KEY>
irl rcan mint --key studio --to <VIEWER_KEY> --subscribe channel --ttl 8h --out viewer.chain
```

The viewer then watches with that key and chain, as
[Watch the channel](#watch-the-channel) shows. Browsers cannot hold a chain,
so on a private channel they need JWTs from a key that the relay reads with
`--auth-key`. [Run a media relay](run-relay.md) covers JWTs too.

## Go on air

Each source publishes at the channel's path with its key and its chain:

```sh
irl publish --key cam-a --relay <RELAY_ENDPOINT_ID> --relay-token-file cam-a.chain --path channel/main
irl publish --key cam-b --relay <RELAY_ENDPOINT_ID> --relay-token-file cam-b.chain --path channel/main --test-source
```

`--path` replaces the default path, `live/<endpoint id>/<name>`, which only
its own publisher may use. A ticket names one publisher, and a viewer
refuses a ticket for a path that its publisher does not own. So with
`--path`, `irl publish` prints no ticket. It prints the `irl watch` command
for the channel instead.

The sources decide among themselves, out of band, who goes on air. The
media relay applies one rule: the source that went live last is on air. A
source that goes live takes the path over within a fraction of a second,
even while another one is live, and viewers move to it. When it stops, the
path goes back to a source that is still live, if there is one. So to hand
over, start the next source, and once it is on air, stop the one before it.
A source left running comes back on air when the next one stops, and a
source started by mistake takes the channel over.

Viewers cannot tell the sources apart: the media relay serves one broadcast
at the path, whoever publishes it. A source that needs to be named, such as
a caption, has to show it in the picture.

## Watch the channel

With `irl`:

```sh
irl watch --relay <RELAY_ENDPOINT_ID> --path channel/main
```

On a private channel, add the viewer's key and chain:

```sh
irl watch --key viewer --relay <RELAY_ENDPOINT_ID> --relay-token-file viewer.chain --path channel/main
```

In a browser on the media relay's machine, the media relay's viewer takes
the path as the name:

```text
http://localhost:4443/?name=channel/main
```

Browsers on other machines cannot watch it this way yet. The viewer needs
WebTransport, which a browser allows only in a secure context: a page on
`https://`, or on `localhost`. A plain `http://<relay host>:4443` page from
another machine is neither, and the media relay can neither serve the page
over `https://` with a certificate of your own nor offer a WebSocket
fallback to a page without WebTransport. Watch from other machines with
`irl watch`, or open the browser on the media relay's machine.
[Watch in a browser](browsers.md) explains the address and its certificate.

## Between turns

When no source is on air, the path is empty. `irl watch --path` keeps
waiting, however long the gap, and plays the next source that goes live.
The browser viewer reloads the broadcast when it ends, and does the same. A viewer that
watches one source, by its ticket or with `--endpoint-id`, stops when that
source stops.

From Rust, `Subscription::keep_open` asks for the same behaviour. A remote
broadcast made from the subscription afterwards waits through the gaps too:

```rust,no_run
use iroh::EndpointId;
use iroh_live::{
    Node, Reach, RelayConfig,
    media::{PlayerConfig, SubscriptionExt},
};

async fn watch_channel(node: &Node, relay: EndpointId) -> Result<(), Box<dyn std::error::Error>> {
    let _link = node.attach_relay(RelayConfig::iroh(relay))?;
    let subscription = node
        .subscribe("channel/main", Reach::Relays)
        .await?
        .keep_open();
    let player = subscription
        .remote_broadcast()
        .play(PlayerConfig::default())?;
    // Plays each source in turn, until the node shuts down.
    subscription.closed().await;
    drop(player);
    Ok(())
}
```

## Where to go next

- [Publish through a media relay](publish-through-relay.md)
- [Access control](../concepts/access.md)
- [`iroh-live-relay` reference](../reference/relay.md)
