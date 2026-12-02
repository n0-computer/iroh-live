# Quickstart: live video in two minutes

> [!NOTE]
> iroh-live is pre-release, and these docs track its `main` branch. The `irl`
> downloads below are built from `main`.

This page streams a camera from one machine to another with `irl`, the
iroh-live command line tool. It needs no code, no account and no server.

> [!TIP]
> **You need** two machines with internet access, or two terminals on one
> machine. A camera is optional: `irl` can send a test pattern instead.
> On Linux x86-64 or aarch64, or macOS on Apple silicon, the steps take about
> two minutes.

## Get `irl`

Download the build for your platform and put it on your `PATH`:

```sh
# Linux x86-64. For a Raspberry Pi or other aarch64 Linux, use irl-linux-aarch64.
curl -Lo irl https://github.com/n0-computer/iroh-live/releases/download/rolling-release/irl-linux-x86_64 && chmod +x irl && sudo mv irl /usr/local/bin/

# macOS on Apple silicon
curl -Lo irl https://github.com/n0-computer/iroh-live/releases/download/rolling-release/irl-macos-aarch64 && chmod +x irl && sudo mv irl /usr/local/bin/
```

On macOS, the system may block the binary the first time it runs. Allow it
under **System Settings → Privacy & Security**. On Linux, the binary needs
the runtime libraries that [Install](install.md#build-irl-from-source)
lists. Windows, Android and building from source are also on that page.

## Publish

On the first machine, publish the camera and microphone:

```sh
irl publish
```

Without a camera, publish a test pattern and a beeping tone instead:

```sh
irl publish --test-source
```

`irl` prints a *ticket*, as text and as a QR code. The ticket is a string
that tells a viewer where to find the stream. Keep the command running.

<!-- TODO(screenshot): docs/images/irl-publish.png, a terminal after `irl publish`, with the ticket line and the QR code. -->

## Watch

On the second machine, or in a second terminal, pass the ticket to
`irl watch`:

```sh
irl watch <TICKET>
```

**It works when a window opens and shows the picture.** With
`--test-source`, the picture is a sweeping bar with a frame counter and a
clock, and a marker flashes with each beep. A line of statistics runs along
the bottom edge of the window, and the terminal prints
`playing, press Ctrl+C to stop`.

<!-- TODO(screenshot): docs/images/irl-watch.png, the `irl watch` window with the test pattern and the stats overlay. -->

The two machines find each other through iroh. On one network they connect
directly, and mDNS finds them without internet access. Across networks, iroh
punches through NAT where it can and forwards through an iroh relay where it
cannot. If nothing plays, see [Troubleshooting](../troubleshooting.md).

Each run of `irl publish` prints a new ticket, because `irl` makes a new key
on every start. [`IROH_SECRET`](../reference/environment.md#iroh_secret)
keeps the key, and so the ticket.

## Share with a phone or a camera

`irl watch --scan` opens the camera and reads the ticket from a QR code held
up to it. The [Android demo](../guides/android.md) scans the code that
`irl publish` prints.

## Open it in a browser

A browser cannot dial an iroh endpoint, so it goes through the iroh-live
relay. Run the relay from a checkout and keep `irl publish` running.
`--open-pulls` lets the relay fetch any ticket, which is fine on your own
machine:

```sh
cargo run -p iroh-live-relay -- --open-pulls
```

Open `http://localhost:4443/?name=<TICKET>` in Chromium, or in Firefox 153 or
newer. The relay reads the broadcast from the publisher over iroh and serves
it to the page. Use `http`, not `https`. [Serve browsers](../guides/browsers.md)
says why, and how to reach viewers on other machines.

<!-- TODO(screenshot): docs/images/browser-player.png, the relay's web player showing the same broadcast. -->

## Call and room

Two machines can call each other:

```sh
irl call            # prints this side's ticket and waits
irl call <TICKET>   # on the other machine
```

A room holds several members:

```sh
irl room --display-name alice
irl room --display-name bob <TICKET>
```

## Where to go next

- To write your own program, continue with
  [your first program](library-quickstart.md).
- [What you can build](../use-cases.md) routes you to the guide for your use
  case.
- Every command and flag is in the [CLI reference](../reference/cli.md).
