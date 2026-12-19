# moq-ext-sources

Media sources for [moq-video](https://doc.moq.dev/lib/rs/crate/moq-video) and
[moq-audio](https://doc.moq.dev/lib/rs/crate/moq-audio) that upstream moq
lacks. A source is an opened device, file or generator that produces raw
frames on a thread of its own, for a publisher to encode. No iroh or transport
dependency.

Use it to feed [`moq-ext-publisher`](../moq-ext-publisher), or any encoder you
run yourself. A `VideoSource` feeds several encoders at once and offers a
latest-wins preview. An `AudioSource` fans PCM out to every broadcast that
reads it.

```rust
use moq_ext_sources::{AudioSource, VideoSource};

# fn run(size: moq_video::Size, rate: moq_video::FrameRate, layout: moq_audio::Layout) -> Result<(), Box<dyn std::error::Error>> {
// `size` and `rate` are moq-video's `Size` and `FrameRate`, `layout` is
// moq-audio's `Layout`.
let video = VideoSource::test_pattern(size, rate)?;
let audio = AudioSource::test_pattern(layout)?;
# Ok(())
# }
```

Beyond devices and test patterns, the crate offers these sources and helpers,
and its docs list every constructor:

- `VideoSource::push` and `AudioSource::push` take frames the application
  makes. `AudioSource::ring` returns an `AudioRing` whose `push` takes PCM
  from an audio device's real-time callback, and never allocates, locks or
  blocks.
- `VideoSource::switchable` returns a `VideoSwitch` and the source it feeds.
  The switch swaps or opens what feeds the source while a broadcast encodes
  it.
- `VideoSource::scaled` returns a source of another's frames scaled to a
  fixed size as CPU I420, not for publishing.
- `AudioSource::file(path, FileEnd)` plays a WAV, MP3 or MP4 file, and stops
  or restarts at its end.
- `MediaFile` reads an MP4 file and hands out its H.264 and AAC as they are,
  for `LocalBroadcast::set_encoded_video` and `set_encoded_audio`, or decoded
  into a `VideoSource` and an `AudioSource`.
- `rpicam_h264` returns the Annex-B H.264 that `rpicam-vid` encoded, for
  `set_encoded_video`.

`VideoSource::capture` waits up to three seconds for a camera dropped before
it to release the device, so a switch back to the same camera does not fail
as busy. With the `pipewire` feature on Linux, the default camera is
PipeWire's, which other applications can share, with V4L2 as the fallback.
The default display is the screen the user picks in the desktop portal's
dialog, with the main X11 display as the fallback on an X11 session only. A
microphone opens when a broadcast starts to publish it, and is not opened
again if it fails.

The `spec` module parses text specifiers such as `cam:2`, `screen:portal`,
`test:gradient` or `file:song.mp3:loop`, the grammar `irl` takes for
`--video` and `--audio`, and opens the source a specifier names:

```rust,no_run
use moq_ext_sources::spec::{OpenOpts, VideoSourceSpec};

# async fn run() -> Result<(), Box<dyn std::error::Error>> {
let spec: VideoSourceSpec = "cam".parse()?;
let source = spec.open(&OpenOpts::default()).await?;
# Ok(())
# }
```

moq-ext-publisher's `MediaSpec` pairs a video specifier with an audio
specifier, and `LocalBroadcast::set_media` opens and publishes both in a
single call.

With the `serde` feature, the specifiers read from and write to a config file
as the same strings.

Errors are `moq_ext_sources::Error`, the type the player and the publisher
return too.

## Features

Only `pattern` is on by default. [Cargo features](../docs/reference/features.md)
lists the others.
