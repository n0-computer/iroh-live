# Development guide

[README.md](README.md) has the quick start. The pages in
[docs/](docs/SUMMARY.md) have the guides, the reference and the internals,
and the crate docs describe the main types.

Codecs, capture, decoding, and the wgpu renderer live upstream in `moq-video`
and `moq-audio`. See [Upstream media](#upstream-media).

## Build and test

```sh
cargo build --workspace                 # default features
cargo build --workspace --all-features  # everything
```

The [cargo-make](https://crates.io/crates/cargo-make) tasks in
[Makefile.toml](Makefile.toml) match CI:

| Task | What it runs |
|---|---|
| `cargo make check-all` | `cargo check` with all features, no default features, default features, the media relay and the facade without media, then `cargo clippy -D warnings` with the first three, then `format-check` |
| `cargo make check` | Only the five `cargo check` runs |
| `cargo make clippy` | Only the three clippy runs |
| `cargo make format` | `cargo fmt` with the import grouping the project uses |
| `cargo make test` | `cargo nextest run --workspace` |
| `cargo make test-patchbay` | The patchbay network simulation tests in `iroh-live`, ignored ones included. Linux only |
| `cargo make test-e2e` | The Playwright browser suite in `tests/e2e-browser`, after building the media relay, the CLI, and the `subscribe_test` example |
| `cargo make test-full` | `check-all`, `test`, and `test-e2e` |

Run `cargo make check-all` before you commit code. The `--no-default-features`
run is where feature-gated mistakes show up. The browser suite needs
`npm ci` and `npx playwright install chromium` in `tests/e2e-browser` once.

For docs, run `cargo test --doc -p iroh-live-doc-tests`, which compiles
every Rust block in `docs/` and the crate READMEs, and
`cargo run -p iroh-live-site -- check`, which checks the links and the
hand-written reference. `cargo make site` builds the
documentation site with the API docs, see
[site/README.md](site/README.md). See
[docs/internals/contributing.md](docs/internals/contributing.md) for the docs rules.

A test that has to see a rendition switch within its timeout shortens the
timers in `PlayerConfig::adaptation`, as the patchbay suite does.

`iroh-live-node` and `moq-ext-player` have a `test-util` feature with the
helpers their dependents' tests share: in-process endpoints that find each
other, `step` and `eventually` waits, and the source-switch helpers. Each
crate's tests turn it on through a dev-dependency on the crate itself. It is
hidden from the docs and is not a public API.

Some examples need a feature: `cargo run -p iroh-live-node --features rcan
--example delegated_publisher` runs the rcan example, and `cargo make
check-all` builds every example with all features.

Cross-compiling for aarch64 is `cargo make cross-sysroot-aarch64` once, then
`cargo make cross-build-aarch64 -- <cargo args>`. See
[cross/README.md](cross/README.md).

## Working against a local moq checkout

The workspace builds the moq crates from the revision of moq's `main` branch
pinned in the root `Cargo.toml`. To try a local checkout, add a `[patch]` block
for the moq repository that points at `../moq/rs/<crate>`. Do not commit it.

To bump the pin, change the rev of every moq crate in the root `Cargo.toml` at
once, and update the rev and date in
[docs/getting-started/install.md](docs/getting-started/install.md#use-the-library).

## Commits

Use conventional prefixes: `feat:`, `fix:`, `test:`, `refactor:`, `perf:`,
`ci:`, `docs:`, `chore:`. The message says why first, then what changed. Keep
each commit small, and leave the workspace compiling after every one. New
behaviour needs a test.

## Threading

Codecs run on their own threads inside `moq_video::encode::Sink` and
`moq_video::decode::Sink`. Every source runs on a named thread of its own,
since some platform capture objects are not `Send`. A capture device gets a
thread with a current-thread runtime (`local_task`), and `VideoSource::spawn`
gives application code the same. Only frames cross threads: video through a
latest-wins slot, PCM through a bounded fan-out.

`moq_video::decode::Consumer::read` is not cancel safe. Never poll it from a
`select!` arm. Each video decoder has a task that reads it in a plain loop and
forwards over a bounded channel. See
[docs/internals/subscribe.md](docs/internals/subscribe.md).

Networking, adaptation, and rooms run as tokio tasks. Audio output is a cpal
callback on a real-time thread that `moq_audio::playback::Engine` owns.

## Conventions

Methods take `&self`. Public types use interior mutability, so they can be
shared across tasks and threads without wrappers.

Cleanup is drop-based. Dropping the last clone of a `LocalBroadcast` ends its
publish tasks, and `close()` ends them for every clone with a clean finish.
Dropping a `Player` stops its selector, its video supervisor and its audio
task, and the supervisor's reader tasks drop their decoders with them.
`CancellationToken` coordinates a broadcast-wide shutdown, and
`AbortOnDropHandle` ties a task's life to a handle.

Continuous state is watched: a watcher always has a current value and can be
awaited for changes. The media crate's catalog, `PublishStatus` and
`PlayerStatus` are tokio `watch` receivers. The transport's watchers, such as
the open sessions, are `n0_watcher` watchers, as in iroh. Statistics are
snapshots read on demand.

Channels are bounded. Frames between the decoder and the renderer go through
`VideoFrames`, a single-slot latest-wins stream with a cursor per handle. A
renderer that falls behind skips to the newest picture.

For code and prose:

- `tracing` with structured fields. Use `throttled-tracing` for anything that
  logs per frame.
- Doc comments follow RFC 1574: third-person sentences that start with a verb,
  no headings in item docs besides `# Errors`, `# Panics`, `# Examples` and
  `# Safety`, and types linked as ``[`Type`]``.
- Prose uses full sentences, no em dashes, no semicolons, and no emoji.

## Upstream media

Capture, encoding, decoding and GPU rendering come from `moq-video` and
`moq-audio`, upstream in the [moq](https://github.com/moq-dev/moq)
repository. This repository has no codec, capture backend or renderer of its
own. The upstream documentation covers them:

- [moq-video](https://doc.moq.dev/lib/rs/crate/moq-video): capture, encode,
  decode and render, the backend selection order, and the device enumerators.
- [moq-audio](https://doc.moq.dev/lib/rs/crate/moq-audio): microphone
  capture, encode and decode, the playback engine, and echo cancellation.
- [hang](https://doc.moq.dev/lib/rs/crate/hang) and
  [moq-mux](https://doc.moq.dev/lib/rs/crate/moq-mux): the catalog and the
  container formats.

`iroh_live::media` re-exports them as `iroh_live::media::video` and
`iroh_live::media::audio`. A crate that uses these paths gets the exact build
that `moq_video::render` links. This matters most for wgpu.
`moq_video::render` returns a `wgpu::Texture` from its own wgpu build, and a
texture from another wgpu major version is a different type.
[Platform support](docs/reference/platforms.md#codec-backends) describes how a
codec backend is picked.

## Known gaps

Adaptation compares the delivery estimate against each rung's advertised
bitrate, which is a ceiling for the encoder rather than what it sends.
`Adaptation::fit_ratio` (1.25) covers that gap. It was measured with openh264,
VA-API, and one patchbay lab only. Loss on a subscriber is measured over its
own packets, which are mostly acknowledgements. See
[docs/internals/adaptive.md](docs/internals/adaptive.md).
