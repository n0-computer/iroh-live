# moq-ext-publisher

A broadcast that encodes sources into renditions, on top of
[moq-video](https://doc.moq.dev/lib/rs/crate/moq-video) and
[moq-audio](https://doc.moq.dev/lib/rs/crate/moq-audio). It does not depend on
iroh or on a player. A transport publishes it by handing it the broadcast to
fill (`LocalBroadcast::try_from(producer)`), so its readers get the media
without a copy. `consume()` reads a broadcast of its own in-process.

`LocalBroadcast` has one video slot and one audio slot. You open a source
(from `moq-ext-sources`) and hand it to the broadcast with an encoding:

```rust,no_run
use moq_ext_publisher::{AudioEncoding, LocalBroadcast, VideoEncoding, VideoRendition};
use moq_ext_sources::{AudioSource, VideoSource};

# async fn run() -> Result<(), Box<dyn std::error::Error>> {
let broadcast = LocalBroadcast::new();
let camera = VideoSource::capture(moq_video::capture::Config::default()).await?;
broadcast.set_video(
    camera,
    VideoEncoding::ladder([VideoRendition::p360(), VideoRendition::p720()]),
)?;
broadcast.set_audio(
    AudioSource::tone(440.0, moq_audio::Layout::Mono)?,
    AudioEncoding::voice(),
)?;
# Ok(())
# }
```

`set_media` opens the sources a `MediaSpec` names and publishes them in one
call, such as `MediaSpec::camera()` in one rendition at the camera's size,
and leaves what the spec does not name as the broadcast has it.

The source is opened once, every rendition gets its own encoder, and a
rendition encodes only while someone watches it. `status()` says which
renditions are encoding and with which backend, and `stats()` reports each
encoder. A hardware encoder that fails falls back to software once. A
microphone that fails is not opened again, and the audio slot stays failed
until the next `set_audio`. `set_audio_muted(true)` ends the audio in the
same track and sends nothing until the unmute.

`close()` lets each encoder finish its track before the broadcast ends.
Dropping the last clone ends the broadcast at once, without that wait.

## Feature flags

Only `openh264` is on by default, so the crate encodes H.264 in software
where no hardware encoder opens, but cannot open a device.
[Cargo features](../docs/reference/features.md) lists the others.
