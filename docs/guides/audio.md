# Stream audio

A broadcast does not need video. Audio alone suits a voice channel, an
intercom, a radio stream, or a microphone on a device without a camera. With
no video to encode, it costs little bandwidth and CPU. The audio is Opus
unless you ask for PCM.

## In short

```sh
irl publish --video none
irl watch --no-video <TICKET>
```

```rust,no_run
# use iroh_live::{Node, Publication, media::{AudioEncoding, AudioSource, LocalBroadcast, audio}};
# async fn run(node: &Node) -> Result<(), Box<dyn std::error::Error>> {
// No `set_video` call, so the broadcast carries audio alone.
let publication: Publication<LocalBroadcast> = node.publish("voice").build()?;
let broadcast = publication.broadcast();
let microphone = AudioSource::microphone(audio::capture::Config::default()).await?;
broadcast.set_audio(microphone, AudioEncoding::voice())?;
# Ok(())
# }
```

## With `irl`

Publish the default microphone with no video:

```sh
irl publish --video none
```

The command prints a ticket. To pick another microphone, list the devices and
pass an id. Without a microphone, publish a test tone:

```sh
irl devices
irl publish --video none --audio mic:<id>
irl publish --video none --audio test
```

On another machine, play the ticket through the default speaker:

```sh
irl watch --no-video <TICKET>
```

`--no-video` opens no window, so this also works on a machine without a
display, such as a Raspberry Pi with a speaker. `--audio-output <id>` picks
another output device.

An audio file can take the place of the microphone. `:loop` starts it again
when it ends:

```sh
irl publish --video none --audio file:music.mp3:loop
```

`irl` reads WAV, MP3 and MP4 files. On macOS, `--audio system` publishes
everything the machine plays. The [`irl` reference](../reference/cli.md#sources)
lists every audio source.

## Publish from Rust

A broadcast that never gets a video source carries audio alone. This program
publishes the default microphone as `voice` and prints the ticket. With a
file path as its argument, it publishes that file instead. The programs on
this page start from the [Rust quickstart](../getting-started/library-quickstart.md),
but `AudioSource::file` needs the `file` feature, which `full` leaves out:
`features = ["full", "file"]`.

```rust,no_run
use iroh::protocol::Router;
use iroh_live::{
    EndpointConfig, Node, NodeConfig, Publication,
    media::{AudioSource, FileEnd, LocalBroadcast, AudioEncoding, audio},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = EndpointConfig::from_env()?.bind().await?;
    let node = Node::new(endpoint.clone(), NodeConfig::default());
    let router = node.mount(Router::builder(endpoint)).spawn();

    // No `set_video` call, so the broadcast carries audio alone.
    let publication: Publication<LocalBroadcast> = node.publish("voice").build()?;
    let broadcast = publication.broadcast();
    match std::env::args().nth(1) {
        Some(path) => {
            let file = AudioSource::file(path, FileEnd::Restart).await?;
            broadcast.set_audio(file, AudioEncoding::music())?;
        }
        None => {
            let microphone = AudioSource::microphone(audio::capture::Config::default()).await?;
            broadcast.set_audio(microphone, AudioEncoding::voice())?;
        }
    }
    println!("{}", publication.ticket());

    tokio::signal::ctrl_c().await?;
    router.shutdown().await?;
    Ok(())
}
```

`AudioEncoding::voice()` suits speech, and `AudioEncoding::music()` suits
music. On macOS, the system asks for permission to use the microphone the
first time the program runs.

## Listen from Rust

A player subscribes to audio only when its configuration asks for it. This
program plays the ticket through the default speaker until you press Ctrl+C:

```rust,no_run
use iroh_live::{
    BroadcastTicket, EndpointConfig, Node, NodeConfig,
    media::{AudioMode, PlayerConfig, SubscriptionExt, audio::playback::Engine},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ticket: BroadcastTicket = std::env::args()
        .nth(1)
        .ok_or("usage: listen <ticket>")?
        .parse()?;
    let endpoint = EndpointConfig::from_env()?.bind().await?;
    let node = Node::new(endpoint.clone(), NodeConfig::default());

    let subscription = node.subscribe_ticket(&ticket).await?;
    // Opens the default speaker. Every player on one engine is mixed.
    let engine = Engine::open(Default::default()).await?;
    let config = PlayerConfig::default().with_audio(AudioMode::Play(engine));
    // Plays while `_player` lives.
    let _player = subscription.remote_broadcast().play(config)?;

    tokio::signal::ctrl_c().await?;
    node.shutdown().await;
    endpoint.close().await;
    Ok(())
}
```

One `Engine` mixes every player that uses it, so a program that listens to
several broadcasts opens the speaker once. A program without a speaker that
only shows the audio level uses `AudioMode::Decode` and reads the level from
`Player::stats()`.

## Many listeners and browsers

A publisher serves each direct listener itself. For a large audience, or for
listeners in browsers, [publish through a media relay](publish-through-relay.md).
The steps are the same as for video.

## Where to go next

- [Publish a camera, screen or file](publish.md) combines audio with video.
- [Open and switch sources](../advanced/sources.md) covers a microphone that
  fails to open, switching sources while live, and pushing your own samples.
- [Make a one-to-one call](call.md) and [Run a room](rooms.md) send audio in
  both directions.
