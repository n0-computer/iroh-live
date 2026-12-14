# Publish a camera, screen or file

Publish your camera, screen or a video file, and share the ticket so that
others can watch.

## In short

```sh
irl publish
```

```rust,no_run
use iroh_live::{
    Publication,
    media::{LocalBroadcast, MediaSpec},
};
# async fn run(node: &iroh_live::Node) -> Result<(), Box<dyn std::error::Error>> {
// Published while `publication` lives.
let publication: Publication<LocalBroadcast> = node.publish("hello").build()?;
let broadcast = publication.broadcast();
broadcast.set_media(MediaSpec::camera()).await?;
println!("{}", publication.ticket());
# Ok(())
# }
```

The [Rust quickstart](../getting-started/library-quickstart.md) has the
complete program.

## Publish the camera

`irl publish` publishes the default camera and microphone, and prints a
ticket. Without a camera, publish a test pattern instead:

```sh
irl publish --test-source
```

In Rust, `MediaSpec::camera()` names the camera and the microphone, and
`MediaSpec::test()` the test pattern and its beeps. Without an encoding,
the video goes out in one rendition at the source's size.

`irl` and the library differ in one way. Without `--audio`, `irl` adds an
audio source: the file's own audio for a `file:` video, and the microphone
for anything else. A `MediaSpec` changes only what it names, so a spec of
a video alone keeps the audio the broadcast has, or none on a new one. A
later `set_media` with another camera switches the video and keeps the
microphone and the renditions.

## Publish the screen

```sh
irl publish --video screen
```

```rust,no_run
# use iroh_live::media::{LocalBroadcast, MediaSpec};
# async fn run(broadcast: &LocalBroadcast) -> Result<(), Box<dyn std::error::Error>> {
broadcast.set_media(MediaSpec::screen()).await?;
# Ok(())
# }
```

On Wayland, the desktop portal asks which screen to share, and a Rust
program needs the `pipewire` feature for it. `irl` adds the microphone, and
`MediaSpec::screen()` names no audio, as above. `broadcast.clear_audio()`
shares the screen without sound.

## Publish a file

`file:` plays an MP4 file in real time, with its audio, and `:loop` repeats
it.

```sh
irl publish --video file:talk.mp4:loop
```

```rust,no_run
# use iroh_live::media::{FileEnd, LocalBroadcast, MediaSpec};
# async fn run(broadcast: &LocalBroadcast) -> Result<(), Box<dyn std::error::Error>> {
broadcast.set_media(MediaSpec::file("talk.mp4", FileEnd::Restart)).await?;
# Ok(())
# }
```

The file's H.264 and AAC go out as they are, in one rendition and at no CPU
cost. `--reencode` decodes the file and encodes it like a camera instead. In
Rust, any encoding in the spec does that for both tracks, such as
`.with_video_encoding(VideoEncoding::default())`. The audio then encodes
with the kept audio encoding, or `AudioEncoding::music()`. A track that
cannot go out is left out, and `status()` says why. Convert other codecs first, for example with
`ffmpeg -i in.mp4 -c:v libx264 -c:a aac out.mp4`. In Rust, files need the
`file` feature.

## Turn the audio on or off

`--audio` picks the sound, and `none` turns it off. For audio alone, see
[Stream audio](audio.md).

```sh
irl publish --audio none
irl publish --video screen --audio file:music.mp3:loop
```

In Rust, `with_audio` sets the audio, a spec of the audio alone keeps the
video, and `clear_audio` turns the audio off:

```rust,no_run
# use iroh_live::media::{AudioSourceSpec, LocalBroadcast};
# async fn run(broadcast: &LocalBroadcast) -> Result<(), Box<dyn std::error::Error>> {
// Music in place of the current audio, with the video as it is.
broadcast.set_media("file:music.mp3:loop".parse::<AudioSourceSpec>()?).await?;
// Later: no audio at all.
broadcast.clear_audio();
# Ok(())
# }
```

`set_audio_muted(true)` mutes the audio instead, and keeps its track and its
device: the track declares the end of the audio and sends nothing, players
fill the pause without subscribing again, and `set_audio_muted(false)` brings
the sound back at once. The mute holds when
the audio source changes, and `status()` reports it.

## Choose a device

`irl devices` lists the devices and their ids:

```sh
irl devices
irl publish --video cam:<id> --audio mic:<id>
```

Rust programs parse the same specifiers:

```rust,no_run
# use iroh_live::media::{LocalBroadcast, MediaSpec, VideoSourceSpec};
# async fn run(broadcast: &LocalBroadcast) -> Result<(), Box<dyn std::error::Error>> {
let spec = MediaSpec::from("cam:1".parse::<VideoSourceSpec>()?).with_audio("mic".parse()?);
broadcast.set_media(spec).await?;
# Ok(())
# }
```

The [`irl` reference](../reference/cli.md#sources) lists them all.

## Where to go next

- [Tune quality and latency](../advanced/tune.md): renditions, bitrate and
  keyframes.
- [Open and switch sources](../advanced/sources.md): device configs,
  switching while live, your own frames, file passthrough.
- [Publish through a media relay](publish-through-relay.md), for browsers
  and large audiences.
- [Publish from a Raspberry Pi](../advanced/raspberry-pi.md).
- [Publishing internals](../internals/publish.md).
