# Open and switch sources

`LocalBroadcast::set_media` opens the common sources by name, as
[Publish a camera, screen or file](../guides/publish.md) shows. This page
covers the cases it leaves out: a device config of your own, a source that
changes while the broadcast runs, frames that your application makes, and a
file published without a decoder.

## Open a device yourself

Pass a source to `set_video` or `set_audio` together with its encoding:

```rust,no_run
# use iroh_live::media::{AudioEncoding, AudioSource, LocalBroadcast, VideoEncoding, VideoSource, audio};
# async fn run(broadcast: &LocalBroadcast) -> Result<(), Box<dyn std::error::Error>> {
broadcast.set_video(VideoSource::screen().await?, VideoEncoding::default())?;
let microphone = AudioSource::microphone(audio::capture::Config::default()).await?;
broadcast.set_audio(microphone, AudioEncoding::voice())?;
# Ok(())
# }
```

`VideoSource::camera` opens a camera at its default mode, and
`VideoSource::screen` the main screen at its own size. Each opens the device
and fails if it cannot. `VideoSource::capture` takes a full
`capture::Config` instead, whose size and frame rate are hints that the
device meets with its nearest mode, and `screen_source()` returns the capture
source that `screen` opens. On Linux with the `pipewire` feature, the default
camera is PipeWire's, which other applications can share, and on Wayland the
screen is the one the user picks in the desktop portal.

`AudioSource::microphone` only checks that the device exists. The microphone
opens once `set_audio` runs, and a failure then shows in
`LocalBroadcast::status()` as a failed audio slot.

## Ask for a size and a frame rate

A `MediaSpec` carries an `OpenOpts` with the size and frame rate to ask
the device for:

```rust,no_run
# use iroh_live::media::{LocalBroadcast, MediaSpec, OpenOpts, video};
# async fn run(broadcast: &LocalBroadcast) -> Result<(), Box<dyn std::error::Error>> {
let options = OpenOpts::default()
    .with_size(video::Size::new(1280, 720))
    .with_framerate(video::FrameRate::new(30, 1).expect("a valid rate"));
broadcast
    .set_media(MediaSpec::camera().with_options(options))
    .await?;
# Ok(())
# }
```

With the `aec` feature, `OpenOpts::with_echo_cancellation(Some(&speaker))`
also cancels the speaker's echo in the microphone, as the
[call tutorial](../guides/call-app.md) does. The broadcast keeps the last
options a spec gave for later specs without options, and new options replace
the kept ones as a whole.

## Change the source while live

`set_media`, `set_video` and `set_audio` replace the current source of a
running broadcast, and viewers keep their subscription. A spec that names the
video alone keeps the audio, and the broadcast keeps the last encoding of
each medium, so a camera switch keeps a custom ladder:

```rust,no_run
# use iroh_live::media::{LocalBroadcast, VideoSourceSpec};
# async fn run(broadcast: &LocalBroadcast) -> Result<(), Box<dyn std::error::Error>> {
broadcast.set_media("cam:2".parse::<VideoSourceSpec>()?).await?;
# Ok(())
# }
```

When two calls overlap, the last call wins, whichever opens its device
first. `video_source()` and `audio_source()` return the sources the broadcast
encodes, for example to draw a preview from the video frames.

`VideoSourceSpec::open` opens one source by its specifier without a
broadcast, and `moq_ext_sources::VideoSwitch` swaps the input of one
fixed-format source, for code that keeps a source outside a broadcast.

## Push your own frames

`VideoSource::push(format)` and `AudioSource::push(format)` take frames that
the application makes. A video producer can call
`FrameSender::request_keyframe()` before a push to make that frame a
keyframe on every rendition.

An application with its own audio device, such as a game engine, pushes
from the device's callback through `AudioSource::ring(format)`. The
`AudioRing` it returns takes interleaved `f32` samples and never allocates,
locks or blocks. A packet that does not fit is refused whole. Downstream it
shows as a gap in the timestamps, as does a pause in the pushed timestamps:

```rust
# use iroh_live::media::{AudioFormat, AudioSource, PushError, audio};
# fn example() -> Result<(), iroh_live::media::Error> {
let format = AudioFormat {
    sample_rate: 48_000,
    layout: audio::Layout::Stereo,
};
let (mut ring, source) = AudioSource::ring(format)?;
// On the audio callback: `samples` is interleaved, stamped with when its
// first sample was made, on a timeline that only moves forward.
let samples = [0.0f32; 2 * 480];
let at = moq_net::Timestamp::from_micros(0).expect("in range");
match ring.push(&samples, at) {
    Ok(()) | Err(PushError::Full) => {}
    Err(PushError::Closed) => { /* the source is gone, stop pushing */ }
}
# drop(source);
# Ok(())
# }
```

A video source keeps only the newest frame, so a render loop can push at its
own rate without building a queue. A reader on a schedule of its own, such as
a sender with fixed slots, calls `VideoFrames::newest_at(at)`, which waits
until `at` and returns the newest frame with the instant it entered the
source.

## Publish a file without a decoder

By default, a `file:` source publishes the file's H.264 and AAC as they are
stored. This passthrough costs no CPU and keeps the file's quality, with
these limits:

- It publishes one rendition at the file's size and bitrate, and nothing
  adapts the bitrate to the path.
- Keyframes come only where the file has them, so a new viewer waits up to
  one GOP for a picture, and a viewer's request for a keyframe goes
  unanswered.
- There are no decoded pictures for a preview.

`--reencode`, and in Rust any encoding in the spec, remove these limits at
the cost of a decode and an encode. In `irl`, every flag that only an encoder
acts on turns it on, such as `--renditions`, `--codec` or `--bitrate`, and so
does `--preview`. `--no-reencode` insists on passthrough and fails on such a
flag.

Both ways take H.264 video and AAC audio only. A file publishes whichever of
its tracks is H.264 or AAC and leaves the other out, with the reason in its
slot of `status()`, so a file without video publishes its audio alone.

For finer control, `MediaFile::open` reads the file's sample index, and
`info()` reports its codecs, size, rate and GOP. `MediaFile::encoded_video` and
`MediaFile::encoded_audio` read the file's H.264 and AAC as they are, for
`set_encoded_video` and `set_encoded_audio`, and `MediaFile::video` and
`MediaFile::audio` decode it into sources for `set_video` and `set_audio`.
Every stream of one file plays against one clock, so audio and video stay in
sync and loop together. The `publish-file` example in `iroh-live/examples`
shows both ways.

## Other sources

`rpicam_h264` publishes the Raspberry Pi camera's own H.264, as
[Publish from a Raspberry Pi](raspberry-pi.md) describes.

## Where to go next

- [Tune quality and latency](tune.md) sets the renditions and their encoding.
- [Publishing](../internals/publish.md) explains the encoder side.
