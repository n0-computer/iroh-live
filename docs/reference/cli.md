# `irl` reference

The `irl` binary is in the `iroh-live-cli` crate. It has nine commands:
`devices`, `publish`, `key`, `rcan`, `watch`, `call`, `room`, `record`, and
`run`.

Every feature but `qlog` is on by default, and the Linux-only ones compile to
nothing on macOS and Windows. The [features reference](features.md#iroh-live-cli) lists
them. `record` and `run` never open a window.

Every command that binds an endpoint reads its key from `IROH_SECRET` when
it is set, unless `--key` names a stored key, so its tickets survive a
restart. Every command reads its log filter from `RUST_LOG`. Logs go to
stderr. Without `RUST_LOG`, `irl` logs its own warnings and every error, and
`irl devices` logs nothing. See [Environment variables](#environment-variables).

Every command stops on Ctrl+C, also with its window hidden. The first Ctrl+C
leaves rooms, closes the broadcasts and then the endpoint, so peers learn at
once that the node is gone. A second Ctrl+C exits at once, and the process
exits anyway if the shutdown takes longer than five seconds.

## `irl devices`

Lists the cameras, screens, and audio devices of this machine, grouped by
kind. Each heading names the flag that takes the identifiers below it,
`--video`, `--audio`, or `--audio-output`, and each line starts with an
identifier, followed by the device's name. An identifier too long for the
column has the name on the line below it. Under each camera, its sizes and
frame rates follow.

Windows and applications are listed on macOS only. On Linux the desktop
portal's picker comes first in the screens and windows sections, as
`screen:portal` and `window:portal`. The X11 displays follow it, or a note
when they cannot be listed. The audio outputs section needs the `playback`
feature. A build with the `rpicam` feature adds a Raspberry Pi camera section,
from `rpicam-vid --list-cameras`.

## `irl publish`

Publishes a capture device or a media file, and prints a ticket and its QR code
for `irl watch`.

### Sources

A source specifier names a kind of source and, optionally, a device of that
kind. The platform picks the capture backend. `iroh_live::media::spec` parses
and opens the same specifiers in a program.

| `--video` | Meaning |
|---|---|
| `cam` | The default camera. This is the default |
| `cam:<id>` | A camera, by the id `irl devices` prints |
| `screen`, `screen:<id>` | A whole display |
| `window:<id>` | One window (macOS) |
| `app:<id>` | Every window of one application (macOS) |
| `rpicam` | The Raspberry Pi camera through `rpicam-vid`, encoded by the Pi's hardware. Needs the `rpicam` feature |
| `rpicam:raw` | The Raspberry Pi camera's raw pictures, encoded here. Needs the `rpicam` feature |
| `file:<path>[:loop]` | An MP4 file, plain or fragmented, published as it is, or decoded and encoded with `--reencode`. Its audio comes along unless `--audio` is given, and a file without video publishes its audio alone |
| `test`, `test:timing` | The timing pattern: a sweeping bar, stripes, a frame counter, a clock, and a marker that flashes with the test tone's beep |
| `test:gradient` | A moving gradient |
| `test:bounce` | A white square bouncing left and right on a background that drifts through the hues |
| `none` | No video |

| `--audio` | Meaning |
|---|---|
| `mic`, `mic:<id>` | A microphone. `mic` is the default |
| `system` | Everything the machine plays (macOS) |
| `file:<path>[:loop]` | A WAV, MP3 or MP4 file, decoded and encoded |
| `test`, `test:beeps` | A beep every second, in step with the timing pattern's marker |
| `test:tone` | A continuous sine tone |
| `none` | No audio |

Any other `--audio` value is taken as a device name, so an ALSA name such as
`hw:0,1` works as written.

On Linux with the `pipewire` feature, `cam` opens PipeWire's default camera,
which other applications can share. `screen` opens the desktop portal's
picker, the only screen capture that works on Wayland. The CLI stores the
portal's grant in `iroh-live/portal/` under `$XDG_CONFIG_HOME`, or
`~/.config` without it, so on a compositor that keeps grants the next run
shares the same screen without asking. Stopping the share from the desktop
deletes the grant. When PipeWire's camera does not open, `cam` falls
back to `/dev/video0`. On X11, `screen` falls back to the X11 display unless
the user declined the picker.

### Flags

Capture and encoding:

| Flag | Description |
|---|---|
| `--video <SPEC>` | Video source (default: `cam`) |
| `--audio <SPEC>` | Audio source (default: `mic`, or the audio of a `file:` video, which in `irl call` replaces the microphone) |
| `--reencode` | Decode a `file:` video and encode it like a camera. Without it the file's H.264 and AAC go out as they are, see [Publish a file](../guides/publish.md#publish-a-file). Every encoding flag below turns it on, as does `--preview`. For the file's own audio, so do `--audio-codec` and `--audio-bitrate` |
| `--no-reencode` | Publish a `file:` video as it is, and fail if an encoding flag or `--preview` is given or the file is not H.264 or AAC |
| `--test-source` | Publish `--video test --audio test`, overriding both flags |
| `--codec <CODEC>` | `h264` (default) or `h265`. H.265 needs a hardware encoder |
| `--encoder <KIND>` | `auto` (default), `hardware` (`hw`), `software` (`sw`), or one backend: `videotoolbox`, `mediafoundation`, `mediacodec`, `nvenc`, `vaapi`, `v4l2`, `openh264` |
| `--renditions <LIST>` | The ladder, comma-separated. A rendition is `<height>p`, `<width>x<height>`, or `<name>:<width>x<height>`, with an optional `@<fps>`. A bare name encodes at the source's size. Default: one rendition named `video` at the source's size |
| `--keyframe-interval <SECONDS>` | Seconds between keyframes (default: 2). A viewer waits up to this long for a first picture, and a rendition switch waits as long. Use 1 for a call or a demo |
| `--bitrate <BITS_PER_SECOND>` | Target video bitrate of the largest rendition. Smaller renditions get a share by pixel count. Omit to derive one from the resolution |
| `--width`, `--height` | Requested capture size. The device picks its nearest mode. A `file:` video keeps its size, and the two size its one rendition |
| `--fps` | Requested capture frame rate, see below |
| `--no-cursor` | Hide the pointer in screen, window, and application capture |
| `--audio-codec <CODEC>` | `opus` (default) or `pcm` |
| `--audio-bitrate <BITS_PER_SECOND>` | Target audio bitrate. Opus only |

Transport:

| Flag | Description |
|---|---|
| `--name <NAME>` | Broadcast name, as the ticket carries it (default: `hello`) |
| `--path <PATH>` | Publish at this path instead of at `live/<endpoint id>/<name>`, such as a path several publishers share on a media relay. Prints the `irl watch --path` command for viewers instead of a ticket, since a viewer refuses a ticket whose publisher does not own its path. Conflicts with `--name` |
| `--relay <ENDPOINT_ID>` | Also push the broadcast to this media relay |
| `--relay-token-file <PATH>` | Present the token in this file to `--relay`: a JWT or an rcan chain |
| `--relay-token <TOKEN>` | Present this token to `--relay`. Prefer the file or the `IRL_RELAY_TOKEN` variable, since other users can read a command line. The variable counts only with `--relay` and without either flag, and only for `irl publish` |
| `--key <NAME>` | Bind with the stored key of this name, which `irl key <NAME>` creates. A node that presents an rcan chain binds with the key the chain names |
| `--no-serve` | Accept no incoming sessions and print no ticket. Only useful with `--relay` |
| `--no-qr` | Do not print the QR code |

Window:

| Flag | Description |
|---|---|
| `--preview` | Open a window that shows what is published. A `file:` video is decoded for it, as under `--reencode`, so `--no-reencode` refuses it |
| `--fullscreen` | Start the preview window in fullscreen |

A backend name is the only backend tried: if it is missing, the command fails
and does not fall back to software. Some backends need a feature: `vaapi`,
`nvidia` (for `nvenc`), and `v4l2`. A backend this build lacks fails when the
encoder opens. [Platform support](platforms.md) says which platform has which.

`--relay` attaches the node to the media relay and redials it when the session
drops. Every broadcast of the node with the `Granted` audience goes to the
media relay. The link only publishes: it does not add the media relay's routes to this
node's route table. The command prints the path at which viewers find the
broadcast on the media relay. Use a media relay that keeps each publisher to
its own paths, as [`iroh-live-relay`](relay.md) does: of the paths that name
a publisher, an iroh client publishes only at its
[own paths](relay.md#access), whatever its token grants, and a browser at
none. On a media relay where anyone may publish anywhere, a viewer can be
served a forgery. When a private media relay refuses the token, or the lack of one, the
command prints why and exits with status 1.

`--preview` draws the frames that go to the encoders, so it decodes nothing.
`--video rpicam` cannot be previewed, because its frames arrive encoded. A
`file:` video is decoded and encoded under `--preview`, as under
`--reencode`.

`--video rpicam` publishes the H.264 that the Pi's hardware encoder produced.
It refuses `--codec h265`, any `--encoder` other than `auto`, and more than one
rung in `--renditions`. `--width`, `--height`, `--fps`, and `--bitrate` become
`rpicam-vid` arguments. Use `--video rpicam:raw` to encode the pictures here.

### Frame rate

`--fps` sets the capture rate for the whole ladder. An `@<fps>` suffix on a
rung, as in `--renditions 720p@60`, also sets the capture rate. A ladder is
captured once and every rung gets the same frames, so the highest `@<fps>`
wins. With `--renditions high:1280x720@60,low:640x360@30`, both rungs encode at
60, and the log warns about `low`. Where `--fps` and a rung disagree, `--fps`
wins.

With neither, the capture asks for 30. A device that cannot reach the requested
rate uses its nearest rate. On macOS a camera ignores the requested rate, so
nothing is requested there by default.

The log names the rate and where it came from:

```text
INFO capture frame rate requested. The device runs at the nearest rate it supports fps=60 origin="--renditions"
```

`origin` is `--fps`, `--renditions`, `--fps, capping the ladder`, `default`, or
`device`. Each rung logs the rate the device delivers on its
`publishing video rendition` line.

## `irl key`

```text
irl key <NAME>
```

Prints the public key of the stored key `NAME`, which is also the endpoint id
of a node bound with it. The key lives in
`<config dir>/iroh-live/secret_keys/<NAME>.key`, readable by this user only,
and `irl key` creates it on first use. It is the only command that creates
a key, so a mistyped name elsewhere fails instead of making a new key. `irl
run` takes the same names in `secret_key_name`, and `irl publish --key`
and `irl watch --key` bind with one.

## `irl rcan`

`irl rcan` mints and delegates the rcan capability chains
that a media relay's `--rcan-principal` accepts. See
[Use tokens](../advanced/tokens.md#on-the-media-relay).

```text
irl rcan mint --key <NAME> --to <KEY> [--subscribe <PREFIX>]... [--subscribe-all] \
  [--publish <PREFIX>]... [--all] [--pull] [--ttl <DURATION>] [--out <PATH>]
irl rcan delegate <PATH> --key <NAME> --to <KEY> [--subscribe <PREFIX>]... [--subscribe-all] \
  [--publish <PREFIX>]... [--pull] [--ttl <DURATION>] [--out <PATH>]
```

`mint` issues a new chain, signed with the principal's stored key
`--key`, to the key `--to`. It needs `--subscribe`, `--subscribe-all`,
`--publish` or `--all`, which grants both everywhere. `iroh-live-relay` keeps
any chain's publishing to the holder's [own paths](relay.md#access) where
paths name their owner. A prefix set cannot leave those roots out of every
path, so there an `--all` chain publishes at the holder's own paths only; for
more, pass `--subscribe-all` and a `--publish` for each prefix. Prefixes are absolute
paths. An empty prefix is refused, since it would cover every path: say
`--subscribe-all` for that. `--pull` lets the holder have a media relay pull
tickets under its `--subscribe` prefixes, and is refused without them. In the chain,
each prefix `P` is the resource `moq/P/`, with `read` for subscribing,
`write` for publishing and `use` for pulling.

`delegate` adds a link to the chain in `<PATH>`, a file or `-` for standard
input, signed with the stored key its last link names. Without `--subscribe`
or `--publish` the new link passes on the chain's whole grant, and `--pull`
alone is refused. With them it grants exactly what they name, and the command
refuses a grant wider than the chain's.

Both print the chain as an `rcan2:` token, or write its binary form to
`--out`, a new file readable by this user only, which they never overwrite.
`--ttl` is how long the new link is valid (default: `1h`), such as `15m`,
`8h` or `7d`. A media
relay refuses a chain valid for longer than its `--max-token-lifetime`, 30
days by default. Every command that reads a chain, `irl publish
--relay-token-file` too, takes either form.

## `irl watch`

Subscribes to a broadcast and plays it. `irl play` is an alias.

| Flag | Description |
|---|---|
| `<TICKET>` | The ticket `irl publish` printed |
| `--endpoint-id <ID>` | The publisher's endpoint id, instead of a ticket. Needs `--name` |
| `--name <NAME>` | The broadcast name, with `--endpoint-id` |
| `--relay <ENDPOINT_ID>` | The media relay that serves `--path`. Needs `--path` |
| `--path <PATH>` | Watch whatever `--relay` serves at this path, instead of one publisher's broadcast. Keeps watching when the publisher stops, and plays the next one to publish there |
| `--relay-token-file <PATH>` | Present the token in this file to `--relay`: a JWT or an rcan chain |
| `--relay-token <TOKEN>` | Present this token to `--relay`, as `irl publish` does. Prefer the file, since other users can read a command line. `irl watch` does not read `IRL_RELAY_TOKEN`, which would go to any relay a viewer is pointed at |
| `--key <NAME>` | Bind with the stored key of this name, which `irl key <NAME>` creates. A viewer that presents an rcan chain binds with the key the chain names |
| `--no-video` | Play audio only. No window opens |
| `--rendition <NAME>` | Play this rendition only, instead of adapting to the link |
| `--fullscreen` | Start in fullscreen |
| `--debug` | Show the stats overlay: link, decoding, audio and frame timing figures |
| `--scan` | Read the ticket from a QR code held up to the camera |
| `--scan-camera <SPEC>` | The camera `--scan` reads: `cam`, `cam:<id>`, or `rpicam` |
| `--decoder <KIND>` | `auto` (default), `hardware` (`hw`), `software` (`sw`), or one backend: `videotoolbox`, `mediafoundation`, `mediacodec`, `nvdec`, `vaapi`, `v4l2`, `openh264` |
| `--latency <MODE>` | `realtime`, `balanced` (default), or `smooth` |
| `--audio-output <ID>` | Play through this device, by the id `irl devices` prints. Needs `playback` |

With `--scan`, the window opens on the camera picture and connects as soon as
it reads a ticket. The window always has a Scan button, so a player started
with a ticket can switch to another. Without `--scan-camera`, the scanner uses
the Raspberry Pi camera if the build has `rpicam` and `rpicam-vid` is
installed, and the default camera otherwise. On a Pi, `/dev/video0` is the
raw sensor and never delivers a picture, which is why the default camera is
not the first choice there. Pass
`--scan-camera cam` on a Pi with a USB webcam. If a camera opens and sends
nothing for five seconds, the window says so.

With `--relay` and `--path`, the player attaches to the media relay and reads
the path whoever publishes there, as [Run a studio](../guides/studio.md)
shows. When one publisher stops, it waits for the next, however long that
takes. A refused token ends the command, as for
`irl publish`.

Without `--rendition`, the player picks renditions from the link that serves
the broadcast, a direct session or a media relay. A switch opens the new decoder next
to the current one, so the picture does not go blank. The window has a combo box
to switch between adaptive and fixed renditions.

A backend passed to `--decoder` is the only one tried. The window's decoder
combo box changes the decoder during playback, in the same way as a rendition
switch. On a Raspberry Pi 4, `auto` picks the V4L2 hardware decoder, which adds
latency. See [Publish from a Raspberry Pi](../advanced/raspberry-pi.md#watching-on-a-pi-4-name-the-decoder).

`--latency` sets how long the player holds each frame before it shows it, and
how far behind it may fall before it skips ahead:

| `--latency` | Holds each frame at least | Skips ahead at | For |
|---|---|---|---|
| `realtime` | 60 ms | 100 ms | Conversations |
| `balanced` | 100 ms | 150 ms | The default |
| `smooth` | 400 ms | 600 ms | Watching over Wi-Fi or a mobile link |

The player holds a frame longer when the catalog or the measured audio
jitter asks for more. [Tune quality and latency](../advanced/tune.md) shows
the same settings from Rust.

## `irl call`

Opens a one-to-one video call. Both sides publish their camera and microphone
as the broadcast `call` and subscribe to the other's.

| Flag | Description |
|---|---|
| `<TICKET>` | The peer's call ticket. Omit to wait for a call |
| `--decoder <KIND>` | As for `irl watch` |
| `--latency <MODE>` | As for `irl watch` |
| `--debug` | Show the stats overlay over the peer, as for `irl watch` |
| `--scan-camera <SPEC>` | The camera the scan screen reads, as for `irl watch` |
| `--no-qr` | Do not print the QR code |
| `--fullscreen` | Start in fullscreen |

Every capture and encoding flag of `irl publish` applies too, and describes
what this node sends. `--decoder`, `--latency` and `--debug` describe how the
peer's side plays.

The window starts on a waiting screen. It shows this node's ticket, a box to
paste the peer's ticket into, and the local camera. Scanning the other side's
QR code also places the call. Once connected, the peer fills the window and
the local camera moves to a corner. Hanging up on either side returns both
windows to the waiting screen.

`irl watch` can play one side of a call, since it is an ordinary broadcast
named `call`.

## `irl room`

Joins a room with several members. It publishes this node's camera and
microphone into the room, shows the others in a grid, and has a chat panel.

| Flag | Description |
|---|---|
| `<TICKET>` | The room ticket. Omit to open a new room |
| `--display-name <NAME>` | The name the others see (default: this node's short endpoint id) |
| `--decoder <KIND>` | As for `irl watch` |
| `--latency <MODE>` | As for `irl watch` |
| `--debug` | Show the stats overlay over each member's tile, as for `irl watch` |
| `--no-qr` | Do not print the QR code |
| `--fullscreen` | Start in fullscreen |

Every capture and encoding flag of `irl publish` applies too.

Every member subscribes to every other, so rooms suit small groups. The
ticket a window prints lists this node as the bootstrap member, so pass that one
on to the next member.

Chat is one more broadcast in the room, named `chat`. Its `chat` track is a
JSON window in the format `@moq/room` reads. The window holds the last ten
seconds of messages, so a member who joins sees what was said in that
time.

A tile disappears when its broadcast closes or its session drops. It comes
back if the member still lists the broadcast. A member who publishes
nothing gets no tile. See [Rooms](../guides/rooms.md).

## `irl record`

Subscribes to a broadcast and writes it to a file. It does not decode: the
encoded frames go straight into the container.

| Flag | Description |
|---|---|
| `<TICKET>` | The ticket `irl publish` printed |
| `--endpoint-id <ID>` | The publisher's endpoint id, instead of a ticket. Needs `--name` |
| `--name <NAME>` | The broadcast name, with `--endpoint-id` |
| `-o`, `--output <PATH>` | The file to write (default: `recording.mp4`) |
| `--format <FMT>` | `fmp4` or `mkv`, overriding the extension of `--output` |
| `--rendition <NAME>` | Record this video rendition only |
| `--duration <SECONDS>` | Stop after this long. Omit to record until Ctrl+C |
| `--max-age <MILLISECONDS>` | How long to wait for a stalled group before skipping it (default: 2000) |

The extension picks the container: `.mp4`, `.m4v`, and `.m4s` are fragmented
MP4, and `.mkv` and `.webm` are Matroska. Other extensions need `--format`.
Both containers are fragmented, so a recording that was interrupted or killed
plays up to the last fragment written.

Without `--rendition`, the file has one video track per rendition.

## `irl run`

Runs a session from a TOML file: one endpoint that publishes several
broadcasts, subscribes to others, and records any of them. Use it when
several broadcasts must share one endpoint id. Separate `irl publish` and
`irl watch` processes would each bind their own endpoint, and so print
tickets with different endpoint ids.

```sh
irl run session.toml
```

The session opens no window. A `[[recv]]` block plays audio and can record.

```toml
# Optional. Keeps the endpoint id, and so the tickets, across runs. The key is
# stored at <config dir>/iroh-live/secret_keys/<name>.key; create it with
# `irl key studio`.
secret_key_name = "studio"

[[send]]
name = "camera"              # broadcast name
video = "cam"                # the other keys are the capture and encoding
audio = "mic"                # flags of `irl publish`, with the same defaults
codec = "h264"
encoder = "auto"
renditions = ["low:320x180", "720p"]
bitrate = 3_000_000
width = 1280
height = 720
fps = 30
no_cursor = false
audio_codec = "opus"
audio_bitrate = 96_000

[[send]]
name = "screen"
video = "screen"
audio = "none"

[[recv]]
name = "friend"
ticket = "ilv1:..."         # as `irl publish` printed it
audio_output = "default"     # or "none"
record = "friend.mp4"        # optional, the extension picks the container
rendition = "low"            # optional, the rendition to record
```

A `[[send]]` block needs only `name`, and a `[[recv]]` block needs `name` and
`ticket`. A `[[send]]` block with a `file:` video decodes it under
`reencode = true`, or an encoding key such as `renditions`. An unknown key is
an error.

A block that fails to start is reported, and the rest of the session runs.
Ctrl+C ends the session and finishes every recording before the endpoint
closes.

Without `secret_key_name`, the session reads its key from `IROH_SECRET`, as
the other commands do. Besides `name`, the keys of a `[[send]]` block are the
capture and encoding [flags of `irl publish`](#flags), with `_` for `-`.
The transport and window flags have no key.

## Examples

Publish the default camera and microphone:

```sh
irl publish
```

Publish the timing pattern and the beeps, without any devices:

```sh
irl publish --test-source
```

Photograph the publisher's screen and the player together, and the difference
between the two clocks is the latency. The marker is lit while each beep
sounds, so A/V sync is visible too.

Publish a camera as a ladder of two renditions, captured at 60 frames per second:

```sh
irl publish --video cam:/dev/video0 --renditions low:320x180,720p@60
```

Publish an MP4 file as it is, looping, or re-encoded into a ladder:

```sh
irl publish --video file:recording.mp4:loop
irl publish --video file:recording.mp4 --reencode --renditions 720p,360p
```

Watch a broadcast:

```sh
irl watch <TICKET>
```

Wait for a call on one machine, and call it from another:

```sh
irl call
irl call <TICKET>
```

Open a room, and join it from two more machines:

```sh
irl room --display-name alice
irl room --display-name bob <TICKET>
irl room --display-name carol <TICKET>
```

Record ten seconds of a broadcast:

```sh
irl record <TICKET> -o clip.mp4 --duration 10
```

## Environment variables

`irl` and the library read these variables. [Files](#files) lists the files
that `irl` writes. The media relay's variables are in the
[`iroh-live-relay` reference](relay.md#environment-variables).

| Variable | Read by | Effect |
|---|---|---|
| `IROH_SECRET` | `irl`, `EndpointConfig::from_env()`, the examples and demos | The endpoint's secret key. Keeps the endpoint id, and so the tickets, across restarts |
| `IRL_RELAY_TOKEN` | `irl publish --relay` | The token to present to the media relay, unless `--relay-token` or `--relay-token-file` gives one. `irl watch` ignores it |
| `RUST_LOG` | `irl`, `iroh-live-relay`, the examples | The log filter, see below |

### `IROH_SECRET`

The value is a secret key as 64 hex characters. Make one with:

```sh
export IROH_SECRET=$(openssl rand -hex 32)
```

Without it, every start makes a new key and so a new endpoint id. A value that
is not a key fails with `EndpointError::SecretKey`. The key is a secret: whoever has it
can act as this endpoint, and receive what peers send to it.

`irl run` takes `secret_key_name` in its session file instead, see
[`irl run`](#irl-run). An application can also keep its
key in a file with `iroh_live::load_or_create_secret_key(path)`.

### `RUST_LOG`

`RUST_LOG` takes a
[tracing filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html):
a default level, and levels per crate or module, separated by commas. Without
it, `irl` logs its own warnings and every error, as `error,irl=warn` does,
`irl devices` logs nothing, the examples log only errors, and the media relay
logs at `info`.

```sh
RUST_LOG=info irl publish
RUST_LOG=warn,iroh_live=debug irl watch <TICKET>
```

Useful filters:

| To see | Filter |
|---|---|
| What `irl` does: capture rates, encoders, renditions, connections | `info` |
| Sessions, admission and policy decisions | `iroh_live_node=debug` |
| Each link sample: round trip, loss, whether the path goes through an iroh relay | `iroh_live_node::link=trace` |
| Why the player switched renditions, and playout delay changes | `moq_ext_player=trace,moq_ext_adaptive=debug` |
| Encoder start and failure | `moq_ext_publisher=debug` |
| Room membership | `iroh_live_rooms=debug` |
| iroh's connectivity: hole punching, iroh relays | `iroh=debug` |
| MoQ sessions and subscriptions | `moq_net=debug` |

`trace` is verbose. Prefer it for one module, not as the default level.

## Files

`<config dir>` is the platform's config directory, such as `~/.config` on
Linux.

| File | Written by | Holds |
|---|---|---|
| `<config dir>/iroh-live/secret_keys/<name>.key` | `irl key`, which `irl publish --key`, `irl watch --key`, `irl rcan` and `irl run` with `secret_key_name` read | A stored secret key, readable by this user only |
| `<config dir>/iroh-live/portal/screen.token`, `window.token` | `irl publish --video screen` or `window` on Linux | The desktop portal's restore token, so a later run can skip the picker |

On Unix, each file is readable by its user only.

On Android, the demo sends the same logs to logcat, see
[Use iroh-live on Android](../advanced/android.md#debugging).
