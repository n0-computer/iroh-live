# Introduction

> [!CAUTION]
> iroh-live is a preview for development and testing, and it is not ready for
> production. Its API, its commands and its network protocol may change before
> the first release.

iroh-live sends live video and audio between devices, directly, with no
server that you have to run. It is an open source Rust library, and `irl` is
its command line tool.

![A publisher sends a stream directly over iroh to native viewers, and through
an iroh-live relay to browsers and large audiences.](images/stream-paths.svg)

A *publisher* is a device that sends a camera, a screen, a microphone or a
file. A *viewer* is a device that plays it. The two connect over
[iroh](https://iroh.computer), which finds a direct path through most
networks, so the video never passes through a server. A *relay* is optional:
it takes the stream once and serves it to browsers and to more viewers than
the publisher's own uplink can carry.

## Three ways in

- **Try it with no code.** Stream a camera from one machine to another with
  `irl` in the [two-minute quickstart](getting-started/cli-quickstart.md).
  You need no account and no server.
- **Build it into a Rust app.** Write [your first program](getting-started/library-quickstart.md),
  then follow the [video call tutorial](getting-started/call-app.md).
  [What you can build](use-cases.md) routes you to the guide for your use
  case, and [Sample apps](samples.md) lists the programs you can run.
- **Run a relay.** [Do I need a relay?](getting-started/choose.md) answers
  that in one table. [Run the iroh-live relay](guides/run-relay.md) serves
  browsers and large audiences.

## How it works

Every video rendition and every audio track travels on its own QUIC streams,
so a lost video packet never delays audio. The wire protocol is
[Media over QUIC](https://moq.dev/) (MoQ).

A publisher encodes one source into several renditions of different sizes, a
*ladder*. Each viewer's player picks the rendition that its link can carry,
and switches without a blank frame when the link changes. A playout clock
keeps audio and video in step. Capture, codecs and GPU rendering come from
moq's [moq-video and moq-audio](https://doc.moq.dev/lib/rs/).
[How it fits together](concepts/overview.md) explains the model, and
[Crates and API docs](reference/crates.md) shows how the crates stack.

## Compared with WebRTC platforms

Hosted WebRTC platforms such as [Daily](https://www.daily.co) route every
stream through their media servers. iroh-live differs in three ways:

- **Peers connect directly where they can.** Media between two devices does
  not pass through a server, so no server on the path adds delay or cost.
  Relays are for browsers and large audiences.
- **The SDK is open source and works without n0.** You can build and ship on
  iroh-live alone, and [run the relay yourself](guides/run-relay.md). The
  n0.computer team also plans hosted relays, which are in private preview.
- **The transport is QUIC, not WebRTC.** Tracks do not block each other, and
  the same iroh connection can carry your application's own data.

iroh-live is much younger than those platforms, and the next section lists
what it does not have.

## Status

iroh-live is an early preview, and its API changes often.

- It depends on the unreleased `main` branch of moq, pinned by git rev, so it
  is not on crates.io. [Install](getting-started/install.md#use-the-library)
  has the dependency line.
- Linux is the main target. macOS and Android are tested lightly, and Windows
  has never been run. See [Platform support](reference/platforms.md).
- The iroh-live relay lets anyone read every broadcast on it by default. See
  [Run the iroh-live relay](guides/run-relay.md).
- There is no recording service, no telephony, and no prebuilt call
  interface. [Record a broadcast](guides/record.md) writes files in your own
  program, and the [call tutorial](getting-started/call-app.md) builds a call
  window.
- Browsers need WebTransport. Chromium works, Firefox works from version 153,
  and Safari does not.

## Where to go next

- [Contributing](contributing.md) points at the build and test instructions,
  and the [internals overview](architecture/index.md) maps each crate to the
  page that explains it.
- If something does not work, see [Troubleshooting](troubleshooting.md).
