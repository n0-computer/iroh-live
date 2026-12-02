# Watch a broadcast and render it

This page plays a broadcast with sound and draws its frames. The
[Rust quickstart](../getting-started/library-quickstart.md) has the
complete viewer program that this page builds on.

## In short

```sh
irl watch <TICKET>
```

```rust,no_run
# use iroh_live::{BroadcastTicket, Node, media::{AudioMode, PlayerConfig, SubscriptionExt, audio::playback::Engine}};
# async fn run(node: &Node, ticket: &BroadcastTicket) -> Result<(), Box<dyn std::error::Error>> {
let subscription = node.subscribe_ticket(ticket).await?;
let speaker = Engine::open(Default::default()).await?;
let config = PlayerConfig::default().with_audio(AudioMode::Play(speaker));
let player = subscription.remote_broadcast().play(config)?;
let mut frames = player.video_frames();
while let Some(frame) = frames.next().await {
    println!("frame {}", frame.size());
}
# Ok(())
# }
```

## With `irl`

```sh
irl watch <TICKET>
irl watch --scan                      # read the ticket from a QR code
irl watch <TICKET> --latency smooth   # more buffer for Wi-Fi or mobile links
```

The window shows the stats overlay along its bottom edge, and has controls to
pin a rendition or change the decoder. The [CLI reference](../reference/cli.md#irl-watch)
lists every flag.

## Play the audio

A player subscribes to audio only when `PlayerConfig::audio` asks for it.
`AudioMode::Play` mixes it into a `playback::Engine`, which needs the
`playback` feature, part of `full`:

```rust,no_run
use iroh_live::{
    Subscription,
    media::{AudioMode, Player, PlayerConfig, SubscriptionExt, audio::playback::Engine},
};

async fn play(subscription: &Subscription) -> Result<Player, Box<dyn std::error::Error>> {
    // One engine per output device. Every player that uses it is mixed.
    let engine = Engine::open(Default::default()).await?;
    let config = PlayerConfig::default().with_audio(AudioMode::Play(engine));
    let player = subscription.remote_broadcast().play(config)?;
    Ok(player)
}
```

`AudioMode::Decode` decodes the audio without a speaker, for a headless
consumer. `AudioMode::Off`, the default, does not subscribe to audio at all.
An application whose speaker may fail to open holds an `Option<Engine>`, and
`with_audio(AudioMode::play_or_decode(speaker))` plays on the engine when
there is one and decodes the audio when there is not.

## Draw the frames

`Player::video_frames()` returns a `VideoFrames` stream of decoded
`moq_video::Frame` values. It holds only the newest frame, so a renderer that
falls behind skips to the newest picture.

On the desktop, frames are drawn through wgpu, which needs the `render`
feature. `moq_video::render::Renderer::new(device, queue, config)` binds a
renderer to a wgpu device and queue, and `render(&frame)` returns a
`wgpu::Texture` to present, hand to a UI toolkit, or copy back.
[moq-video](https://doc.moq.dev/lib/rs/crate/moq-video) documents backend
selection, color handling and zero-copy import.

- The renderer fixes the wgpu version. `iroh_live::media::wgpu` re-exports
  the wgpu it links, so name wgpu types through it instead of depending on
  wgpu yourself. A texture from another wgpu major version is a different
  type.
- On Linux, request `wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF` when you
  create the device. Without it, frames that arrive as DMA-BUFs, such as
  hardware-decoded video and PipeWire screen capture, are copied through the
  CPU.

### egui

The `moq-ext-egui` crate draws frames in egui. `VideoView` draws a
`VideoFrames` stream:

```rust,ignore
use moq_ext_egui::VideoView;

let mut view = VideoView::new(ctx, "video", player.video_frames(), render_state);
// In the update loop:
ui.add(view.render());
```

`render_state` is an `Option<&egui_wgpu::RenderState>`, and without one the
view shows a black placeholder. The view wakes the window when a frame
arrives. `set_frames` switches to another stream and keeps the last picture
until the new stream delivers one. `VideoView::new` must run inside a Tokio
runtime.

Pass `moq_ext_egui::egui_wgpu_config()` to eframe as its `wgpu_options`:

```rust,ignore
let options = eframe::NativeOptions {
    wgpu_options: moq_ext_egui::egui_wgpu_config(),
    ..Default::default()
};
```

On Linux it selects Vulkan and enables `VULKAN_EXTERNAL_MEMORY_DMA_BUF` when
the adapter supports it, which eframe does not do on its own. On every
platform it requests the adapter's own limits, so the window also opens on a
GPU with limits below wgpu's defaults. A view logs once at INFO when its
device leaves out a DMA-BUF import the adapter offers.

`FrameView` draws frames that you hand it with `render_frame`, and
`overlay::DebugOverlay` draws the stats bar that `irl watch` shows. An egui
update cannot await, so `Pending::spawn` runs a future such as a dial on the
runtime, and the window asks `poll()` on each frame until the result is
there. The [call tutorial](../advanced/call-app.md) puts these
together.

### Other toolkits

A toolkit that shares a wgpu device can draw the renderer's texture directly.
Otherwise, `moq_video::Surface::to_rgba` converts a frame to RGBA8 pixels on
the CPU. No library crate has a GLES renderer. The Pi demo has one in
`demos/pi-zero/src/gles.rs`, see [Publish from a Raspberry Pi](../advanced/raspberry-pi.md).

## Follow the player

- `Player::status()` returns a watcher of the rendition on screen, the
  decoder, and the reason the last switch failed.
- `Player::stats()` returns frame rate, decode time, latency and the link's
  round trip and loss, cheap enough for every redraw. Its `audio.rms` is the
  level of the last 100 ms of audio, also in `AudioMode::Decode`, for a level
  meter or a speaking indicator.
- `Player::video_timing(frame.timestamp)` returns a picture's `FrameTiming`:
  when its data arrived, when it left the decoder and when it was presented.
  `decode_time()` and `queued()` are the spans between them.
- `RemoteBroadcast::closed()` resolves when the broadcast ends.

## Where to go next

- [Tune quality and latency](../advanced/tune.md) pins a rendition and sets the latency.
- [Subscribing](../internals/subscribe.md) explains decoding and
  rendition switches.
