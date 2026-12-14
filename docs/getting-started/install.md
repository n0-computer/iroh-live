# Install and build

> [!NOTE]
> iroh-live is pre-release, and these docs track its `main` branch. The `irl`
> downloads are built from `main`, and the library is a git dependency on it:
> `iroh-live = { git = "https://github.com/n0-computer/iroh-live", features = ["full"] }`.

The `irl` command line tool is the quickest way to try iroh-live.

## Download `irl`

Every push to `main` builds `irl` and attaches it to the
[`rolling-release`](https://github.com/n0-computer/iroh-live/releases/tag/rolling-release)
release on GitHub:

| Asset | Platform |
|---|---|
| `irl-linux-x86_64` | Linux x86-64, glibc 2.39 or newer (Ubuntu 24.04) |
| `irl-linux-aarch64` | Linux aarch64, glibc 2.36 or newer (Raspberry Pi OS Bookworm) |
| `irl-macos-aarch64` | macOS 14 or newer on Apple silicon |
| `irl-windows-x86_64.exe` | Windows 10 or newer, x86-64 |
| `iroh-live-demo-arm64-v8a.apk` | The Android demo app |

`SHA256SUMS` lists the checksums. The tag moves with every push, so the
assets are development builds. On Linux, make the binary executable with
`chmod +x` and install the runtime libraries of the next section, without the
`-dev` suffix where your distribution splits them. On macOS, the system may
block a downloaded binary the first time it runs. Allow it under
**System Settings → Privacy & Security**.

## Build `irl` from source

Building needs a stable Rust toolchain and some system libraries for device
access and graphics. The codecs need none.

```sh
# Debian and Ubuntu
sudo apt install libasound2-dev libpipewire-0.3-dev libclang-dev \
                 libegl-dev libgbm-dev libdrm-dev libfontconfig-dev libva-dev nasm

# Arch
sudo pacman -S alsa-lib pipewire clang mesa fontconfig libva nasm
```

macOS needs `libtool` and `automake` from Homebrew.

Then install from a checkout:

```sh
git clone https://github.com/n0-computer/iroh-live
cd iroh-live
cargo install --locked --path iroh-live-cli
```

`irl` turns on every feature but `qlog` by default. The Linux-only ones
compile to nothing on macOS and Windows. To cross-compile for a Raspberry Pi, see
[Publish from a Raspberry Pi](../advanced/raspberry-pi.md#cross-compiling).

## Build the media relay

The media relay has no prebuilt binary. Its build script bundles the web viewer it
serves to browsers, so building it also needs [Node.js](https://nodejs.org/)
and `npm` on `PATH`. The first build runs `npm ci` in
`iroh-live-relay/web`, which downloads the viewer's locked dependencies.

```sh
cargo install --locked --path iroh-live-relay
```

A workspace build, such as `cargo build --workspace`, builds the media relay too and
needs `npm` as well. [Run a media relay](../guides/run-relay.md)
continues from here.

## Use the library

iroh-live depends on the [moq-dev/moq](https://github.com/moq-dev/moq)
crates from git, at a rev of moq's main branch. The iroh-live crates
themselves are not on crates.io yet, since `rcan` and moq are still git
dependencies. Depend on them through git:

```toml
[dependencies]
iroh-live = { git = "https://github.com/n0-computer/iroh-live", features = ["full"] }
```

A crate of yours that also uses a moq crate directly, such as `moq-mux`, must
take it from the same git rev, or Cargo builds two copies whose types do not
match:

```toml
moq-mux = { git = "https://github.com/moq-dev/moq", rev = "88326a033d" }
```

`full` turns on the media stack with device capture, speaker playback, GPU
rendering, recording, PipeWire and PulseAudio. It does not include media
files: add `file` when you need it. `media` is `player` and `publisher`
together, and an app that only subscribes and decodes takes `player` alone.
Without any of them, the crate is the node, tickets and layouts, which is
what a media relay needs. The [features reference](../reference/features.md)
lists every feature of every crate.

`iroh-live`'s default features are `crypto-aws-lc-rs`, the crypto backend,
`rcan`, `mdns`, `portmapper` and `openh264`, the software H.264 codec.
`crypto-ring` picks ring instead.
`crypto-rind` picks rind, which is pure Rust, and needs
`default-features = false`, see the
[features reference](../reference/features.md#crypto-backend).

The same system libraries as for `irl` are needed for `capture`, `pipewire`
and `render`. A build without those features needs none of them.

## Where to go next

- [Quickstart](cli-quickstart.md)
- [Rust quickstart](library-quickstart.md)
