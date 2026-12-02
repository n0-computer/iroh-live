# iroh-live

Real-time audio and video over [iroh](https://github.com/n0-computer/iroh),
written in Rust. Peers connect directly, with no media server in the middle.
The wire protocol is [Media over QUIC](https://moq.dev/): every video
rendition and every audio track travels on its own QUIC streams, so a lost
video packet never delays audio. Each viewer's player picks the rendition its
link can carry, and keeps audio and video in step.

> **Early tech preview.** Expect frequent API changes.
> iroh-live currently depends on moq's unreleased `main` branch by git rev, so
> it is not yet on crates.io.

## Quick start

Download `irl` from the
[rolling release](https://github.com/n0-computer/iroh-live/releases/tag/rolling-release),
or build it:

```sh
cargo install --locked --path iroh-live-cli

# Publish the camera and microphone. Prints a ticket and a QR code.
irl publish

# On another machine
irl watch <TICKET>
```

Without a camera, `irl publish --test-source` publishes a test pattern and a
beeping tone. To open the stream in a browser, run the media relay and
open `http://localhost:4443/?name=<TICKET>`, as
[Watch in a browser](docs/guides/browsers.md) shows.

## Using iroh-live in Rust

```toml
[dependencies]
iroh-live = { git = "https://github.com/n0-computer/iroh-live", features = ["full"] }
```

The [Rust quickstart](docs/getting-started/library-quickstart.md) has a
complete publisher and viewer.

## Documentation

The [docs in `docs/`](docs/introduction.md) start from what you want to do:

- **Build an app:** the [Quickstart](docs/getting-started/cli-quickstart.md)
  and the [Rust quickstart](docs/getting-started/library-quickstart.md), then
  the guides, starting at [Publish a camera, screen or file](docs/guides/publish.md).
  [What you can build](docs/introduction.md#what-can-i-use-it-for) lists recipes.
- **Run a media relay:** [Run a media relay](docs/guides/run-relay.md) and
  the [media relay flags](docs/reference/cli.md#the-media-relay-iroh-live-relay).
- **Work on iroh-live:** [Contributing](docs/internals/contributing.md) and the
  [internals overview](docs/internals/contributing.md#where-each-crate-is-explained).

The [API docs](docs/reference/features.md#api-docs) cover each crate's types.

## Crates

[`iroh-live`](iroh-live) is the library most applications need.
[`iroh-live-cli`](iroh-live-cli) is the `irl` tool, and
[`iroh-live-relay`](iroh-live-relay) the media relay for browsers. The
[crates reference](docs/reference/features.md) lists the rest.

## Demos

- [`demos/android`](demos/android): an Android app that watches, publishes and
  calls, with hardware H.264 and zero-copy rendering.
- [`demos/pi-zero`](demos/pi-zero): a Raspberry Pi camera publisher with an
  e-paper QR display and a GLES2 viewer.

## Contributing

[DEVELOPMENT.md](DEVELOPMENT.md) covers the build, the tests and the
conventions, and [Contributing](docs/internals/contributing.md) the docs. Issues go in
the [tracker](https://github.com/n0-computer/iroh-live/issues).

## License

Copyright 2025 N0, INC.

This project is licensed under either of

 * Apache License, Version 2.0, ([LICENSE-APACHE](LICENSE-APACHE) or
   http://www.apache.org/licenses/LICENSE-2.0)
 * MIT license ([LICENSE-MIT](LICENSE-MIT) or
   http://opensource.org/licenses/MIT)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this project by you, as defined in the Apache-2.0 license,
shall be dual licensed as above, without any additional terms or conditions.
