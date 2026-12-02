# Publish a camera, screen or file

This page publishes a capture device or a file, first with `irl`, then from
Rust. The [Rust quickstart](../getting-started/library-quickstart.md)
covers the generated test sources.

## In short

```sh
irl publish                   # the default camera and microphone
irl publish --video screen
```

```rust,no_run
# use iroh_live::{Node, layout::LiveLayout, media::{LocalBroadcast, MediaEncoding, spec::MediaSpec}};
# async fn run(node: &Node, layout: &LiveLayout) -> Result<(), Box<dyn std::error::Error>> {
// Published while `broadcast` lives.
let broadcast: LocalBroadcast = layout.publish(node, "hello")?;
broadcast.set_spec(&MediaSpec::camera(), MediaEncoding::default()).await?;
println!("{}", layout.ticket(node.id(), "hello")?);
# Ok(())
# }
```

## With `irl`

`irl devices` lists the cameras, displays and audio devices, each with the id
that `--video` and `--audio` take.

```sh
irl publish                                   # default camera and microphone
irl publish --video cam:/dev/video2 --audio none
irl publish --video screen --audio system     # system audio is macOS only
irl publish --video file:talk.mp4:loop        # the file as it is, with its audio
irl publish --video file:talk.mp4 --reencode --renditions 720p,360p
irl publish --video none --audio file:music.mp3:loop
```

The [`irl` reference](../reference/cli.md#sources) lists every source, and
[Publish from a Raspberry Pi](../advanced/raspberry-pi.md) covers the Pi camera. The next
section explains the two ways to publish a file.

## Publish a file

`file:` takes an MP4 file, plain or fragmented, and plays it in real time,
from the start again with `:loop`. Its audio comes along unless `--audio`
names another source. By default the file's H.264 and AAC are published as
they are. `--reencode` decodes them and encodes them like a camera, which
`irl call` and `irl room` accept as well.

Passthrough costs no CPU and keeps the file's quality, but it publishes one
rendition at the file's size and bitrate. Keyframes come only where the file
has them, so a new viewer waits up to one GOP for a picture, and a viewer's
request for a keyframe goes unanswered. Nothing adapts the bitrate to the
path, and there are no pictures for a preview. `--reencode` lifts all of
that, at the cost of a decode and an encode. Every flag that only an encoder
acts on turns it on, such as `--renditions`, `--codec` or `--bitrate`, and so
does `--preview`. `--no-reencode` insists on passthrough and fails on such a
flag instead.

Both ways take H.264 video and AAC audio only. Convert a file in another
codec first, for example with
`ffmpeg -i in.mp4 -c:v libx264 -c:a aac out.mp4`. Passed through, a file
publishes whichever of its tracks is H.264 or AAC and leaves the other out
with a warning. A file without video publishes its audio alone.

From Rust, `LocalBroadcast::set_spec` makes the same choice in one call:
it takes a `MediaSpec` of a `file:` video, passes the file's H.264 and AAC
through, or decodes and encodes them with `with_reencode(true)`. The
`publish-file` example does that. For finer control, `MediaFile::open`
reads the file's index, and `info()` reports its codecs, size, rate and
GOP. `LocalBroadcast::set_encoded_file` publishes the file's H.264 and AAC
as they are, and the file's `video` and `audio` decode it into sources for
`set_video` and `set_audio`. Every stream of one file plays against one
clock, so audio and video stay in sync and loop together.

## From Rust

This program takes the same source specifiers as `irl publish --video` and
`--audio`, and publishes the camera and the microphone without arguments.
`screen file:music.mp3:loop` publishes the screen with the audio of a WAV, MP3
or MP4 file. It needs the `capture` and `file` features, and `file` is not
part of `full`: `features = ["full", "file"]`.

```rust,no_run
use iroh::protocol::Router;
use iroh_live::{
    EndpointConfig, Node,
    layout::LiveLayout,
    media::{
        LocalBroadcast, MediaEncoding,
        spec::{AudioSourceSpec, MediaSpec, VideoSourceSpec},
    },
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let video: VideoSourceSpec = args.next().as_deref().unwrap_or("cam").parse()?;
    let audio: AudioSourceSpec = args.next().as_deref().unwrap_or("mic").parse()?;

    let endpoint = EndpointConfig::from_env()?.bind().await?;
    let layout = LiveLayout::default();
    let node = Node::new(endpoint.clone(), layout.config());
    let router = node.mount(Router::builder(endpoint)).spawn();
    let broadcast: LocalBroadcast = layout.publish(&node, "hello")?;

    // Fails if a device cannot be opened. On Wayland the screen needs the
    // `pipewire` feature, and the user picks it in the desktop portal.
    let spec = MediaSpec::new(video).with_audio(audio);
    broadcast.set_spec(&spec, MediaEncoding::default()).await?;
    println!("{}", layout.ticket(node.id(), "hello")?);

    tokio::signal::ctrl_c().await?;
    router.shutdown().await?;
    Ok(())
}
```

`MediaEncoding::default()` encodes one rendition at the source's size, with
the voice preset for a microphone and the music preset for other audio. For a
ladder, a bitrate or a keyframe interval, see
[Tune quality and latency](../advanced/tune.md). `MediaSpec::test()`,
`MediaSpec::camera()` and `MediaSpec::screen()` name the common sources
without a specifier.

### Opening a device

`set_spec` covers the common sources. To open one yourself, for a device
config of your own, pass the source to `set_video` or `set_audio` with its
encoding:

```rust,no_run
# use iroh_live::media::{AudioSource, LocalBroadcast, VideoEncoding, VideoSource, audio, audio_encoding};
# async fn run(broadcast: &LocalBroadcast) -> Result<(), Box<dyn std::error::Error>> {
broadcast.set_video(VideoSource::screen().await?, VideoEncoding::default())?;
let microphone = AudioSource::microphone(audio::capture::Config::default()).await?;
broadcast.set_audio(microphone, audio_encoding::voice())?;
# Ok(())
# }
```

`VideoSource::camera` and `VideoSource::screen` open a camera or the main
screen at its default mode. `VideoSource::capture` takes a full
`capture::Config` instead, and `screen_source()` returns the capture source
`screen` opens, for a config of your own. Each opens the device and fails if
it cannot. On Linux with the `pipewire` feature, the default camera is
PipeWire's, which other applications can share, and the default display is
the screen the user picks in the desktop portal. `capture.width`, `capture.height` and
`capture.framerate` are hints, and the device picks its nearest mode.

`AudioSource::microphone` only checks that the device exists. The microphone
opens once `set_audio` runs, and a failure then shows in
`LocalBroadcast::status()` as a failed audio slot.

Each audio group carries 100 ms by default. Shorter groups lose less audio
when a packet is lost and let a viewer join a little closer to live, and
longer ones mean fewer streams at a media relay. For one Opus frame per group:

```rust,ignore
broadcast.set_audio(
    microphone,
    audio_encoding::voice().with_group_span(Duration::from_millis(20)),
)?;
```

### Changing the source

`set_video` and `set_audio` replace the current source of a running
broadcast, and viewers keep their subscription. The broadcast keeps the
sources it encodes: `video_source()` and `audio_source()` hand them back, for
example to draw a preview from `video_source()`'s frames, so the application
does not have to track them itself. To switch cameras behind one
source, `VideoSource::switchable` returns a `VideoSwitch` that swaps what
feeds it.

### Sources by name

`media::spec` parses the specifiers in the program above, such as `cam:2`,
`screen` or `test:gradient`, so a flag or a config file of your own names
sources the same way as `irl`. The
[`irl` reference](../reference/cli.md#sources) lists them.
`VideoOpenOptions` sets the size and frame rate to ask for, and
`LocalBroadcast::set_spec_with` takes them. `VideoSourceSpec::open` opens one
source, and `VideoSwitch::open_spec` opens one behind a switch, for a source
picker:

```rust,no_run
use iroh_live::media::{
    VideoSwitch,
    spec::{VideoOpenOptions, VideoSourceSpec},
    video,
};

fn pick(switch: &VideoSwitch, choice: &str) -> Result<(), Box<dyn std::error::Error>> {
    let spec: VideoSourceSpec = choice.parse()?;
    let options = VideoOpenOptions::default()
        .with_size(video::Size::new(1280, 720))
        .with_framerate(video::FrameRate::new(30, 1).expect("a valid rate"));
    // Opens in the background; `switch.status()` reports how it went.
    switch.open_spec(spec, options);
    Ok(())
}
```

### Other sources

- `VideoSource::push(format)` and `AudioSource::push(format)` take frames
  that the application makes. A video producer can call
  `FrameSender::request_keyframe()` before a push to make that frame a
  keyframe on every rendition.
- `MediaFile` publishes an MP4 file as it is or decodes it, see
  [Publish a file](#publish-a-file).
- `rpicam_h264` publishes the Raspberry Pi camera's own H.264, see
  [Publish from a Raspberry Pi](../advanced/raspberry-pi.md).

## Where to go next

- [Watch a broadcast and render it](watch.md)
- [Record a broadcast](../advanced/record.md)
- [Publishing](../internals/publish.md) explains the encoder side.
