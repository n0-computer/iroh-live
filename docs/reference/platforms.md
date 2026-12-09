# Platform support

H.264 encodes and decodes everywhere, through the openh264 software codec that
moq-video builds with the `openh264` feature, which is on by default. The rest
of this page is about hardware paths and about what we have run.

The backends themselves are documented upstream:
[moq-video](https://doc.moq.dev/lib/rs/crate/moq-video) covers capture,
encode, decode, render, and zero-copy, and
[moq-audio](https://doc.moq.dev/lib/rs/crate/moq-audio) covers audio devices.

We run iroh-live on Linux, macOS, Windows and Android. Not every feature has
been tried on every platform, so a specific capture device, codec backend or
renderer path may still have gaps there. Please report them in the
[issue tracker](https://github.com/n0-computer/iroh-live/issues).

| Platform | State |
|---|---|
| Linux | Main development target |
| Linux, NVIDIA | NVENC and NVDEC behind the `nvidia` feature. Not tested |
| macOS | Tested |
| Windows | Tested |
| Android | Tested, see [Use iroh-live on Android](../advanced/android.md) |
| Raspberry Pi | Tested on a Pi Zero 2 W and a Pi 4 |
| iOS | Upstream has AVFoundation and VideoToolbox. Never built here |

CI checks and tests Linux and macOS, lints the CLI on Windows, and lints the
Android demo's JNI crate for arm64 with cargo-ndk.
The release workflow builds `irl` for Linux x86-64 and aarch64, macOS
aarch64, and Windows x86-64, plus an arm64 Android APK, see
[Install](../getting-started/install.md#download-irl). `irl` turns every
feature but `qlog` on by default. The Linux-only ones (`nvidia`, `vaapi`,
`v4l2`, `rpicam`, `pipewire`, `pulseaudio`) compile to nothing on other
platforms, see
[Crates and features](features.md).

## Browsers

Browsers watch and publish through a [media relay](../concepts/relays.md),
and need WebTransport. [Watch in a browser](../guides/browsers.md) sets one up.

| Browser | State |
|---|---|
| Chromium (Chrome, Edge, and others) | Works |
| Firefox | Works from version 153 |
| Safari | Does not work |

There are no bindings for languages other than Rust. The media relay's web viewer
uses the [`@moq/watch`](https://moq.dev) web component.

## Linux

Cameras open through PipeWire when it lists one, so several applications can
share a webcam, and through V4L2 otherwise, which holds the device
exclusively. Screen and window capture go through xdg-desktop-portal's
picker. Both need the `pipewire` feature, which links `libpipewire-0.3`.

The `vaapi` feature adds VA-API H.264 and H.265 encode and decode for Intel
and AMD. Upstream has run both codecs on Intel Meteor Lake and Arrow Lake
and on an AMD Radeon RX 9070. The decoder hands
its pictures to the renderer as DMA-BUFs, so decoded video stays on the GPU up
to the screen. `irl watch`, `irl call`, and `irl room` all draw it that way.
PipeWire screen capture frames are imported the same way when the wgpu device
has `wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF`.

The `v4l2` feature adds the memory-to-memory H.264 codecs that ARM SoCs expose
as device nodes. On a desktop it is of no use.

Rendering is wgpu on Vulkan.

## macOS

Cameras are captured through AVFoundation. Displays, windows, and applications
are captured through ScreenCaptureKit, which is why `irl devices` lists windows
and applications only here. System audio capture works too. VideoToolbox
encodes and decodes, and the renderer imports decoded pictures through
`CVMetalTextureCache`, so they stay on the GPU.

## Android

MediaCodec encode and decode are in moq-video. The app pushes CameraX frames
through `VideoSource::push`, and
the demo crate's `renderer` module draws decoded `AHardwareBuffer` frames as
an EGL external texture without a copy. See [Use iroh-live on Android](../advanced/android.md).

## Raspberry Pi

`irl publish --video rpicam` runs `rpicam-vid`, which drives the camera ISP and
the Pi's hardware H.264 encoder. It needs the `rpicam` feature and `rpicam-vid`
on `PATH`. `--video rpicam:raw` reads raw pictures from `rpicam-vid` instead,
for an encoder that iroh-live runs, such as `--encoder v4l2`.

The `v4l2` feature adds the VideoCore memory-to-memory encoder and decoder.
Both run on a Pi 4. When probing picks the wrong device node, the `v4l2`
field of moq-video's encoder and decoder configs names one explicitly.

The Pi Zero has no Vulkan, so the Pi demo draws with its own GLES2 renderer.
See [Publish from a Raspberry Pi](../advanced/raspberry-pi.md).

## Codec backends

moq-video picks the codec backend: platform hardware first, then openh264 as
the software fallback when the build has the `openh264` feature.
`moq_video::encode::Backend` and `moq_video::decode::Backend` let a caller ask
for `Auto`, `Hardware`, `Software` or one backend by name, such as
`Named("vaapi")`. The CLI's `--encoder` and `--decoder` take `auto`, `hardware`
(`hw`), `software` (`sw`) or a name from moq-video's `encode::NAMES` and
`decode::NAMES`.

## Codecs without software fallback

There is no software decoder for H.265 or AV1, and no software encoder for
H.265. These codecs need a platform codec backend. Without one, opening the
encoder or decoder fails. [Video codecs](codecs.md) lists the backends per
platform.
