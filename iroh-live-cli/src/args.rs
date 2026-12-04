//! Command-line arguments.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use iroh::EndpointId;
use iroh_live::{BroadcastTicket, Token, layout::LiveLayout, rooms::RoomTicket};
use n0_error::{Result, anyerr};
use serde::Deserialize;

use crate::{
    backend::Backend,
    record::RecordFormat,
    source_spec::{AudioSourceSpec, SourceArg, TestPattern, TestTone, VideoSourceSpec},
    transport::Inbound,
};

/// Where a broadcast is served and how its address is shared.
#[derive(Args, Debug)]
pub(crate) struct TransportArgs {
    /// Broadcast name, as it appears in the ticket.
    #[arg(long, default_value = "hello")]
    pub(crate) name: String,

    /// Publishes at this path instead of at `live/<endpoint id>/<name>`.
    ///
    /// For a path that several publishers share on a media relay, such as
    /// `channel/main`, which the relay must let this node publish at.
    /// Prints no ticket, since a ticket's viewer refuses a path its
    /// publisher does not own: viewers watch the path with `irl watch
    /// --relay <RELAY> --path <PATH>`.
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with_all = ["name", "viewer_token", "viewer_token_file"],
        value_parser = parse_path
    )]
    pub(crate) path: Option<moq_net::Path>,

    /// Also push the broadcast to this media relay endpoint, and name it in the ticket.
    ///
    /// Viewers of the ticket then watch through the media relay. Use one
    /// that keeps each publisher to its own paths, as iroh-live-relay does.
    /// Elsewhere a viewer can be served a forgery.
    #[arg(long)]
    pub(crate) relay: Option<EndpointId>,

    /// Do not accept incoming subscriber connections.
    #[arg(long)]
    pub(crate) no_serve: bool,

    /// Suppress the terminal QR code.
    #[arg(long)]
    pub(crate) no_qr: bool,

    #[command(flatten)]
    pub(crate) relay_token: RelayTokenArgs,

    /// Puts this token in the printed ticket, for viewers to present to --relay.
    ///
    /// It is the viewers' token, not this node's: a JWT, or an rcan chain
    /// for one viewer's key. Anyone who has the ticket can use it, so give
    /// it a short lifetime and only the right to read this broadcast.
    #[arg(
        long,
        value_name = "TOKEN",
        requires = "relay",
        conflicts_with = "viewer_token_file"
    )]
    pub(crate) viewer_token: Option<Token>,

    /// Puts the token in this file in the printed ticket, for viewers to present to --relay.
    ///
    /// As --viewer-token. A chain may be in its token or its binary form.
    #[arg(long, value_name = "PATH", requires = "relay")]
    pub(crate) viewer_token_file: Option<PathBuf>,

    /// Binds with the stored key of this name, in `<config dir>/iroh-live/secret_keys`.
    ///
    /// Create it first with `irl key <NAME>`. A node that presents an rcan
    /// chain binds with the key the chain names.
    #[arg(long, value_name = "NAME")]
    pub(crate) key: Option<String>,
}

/// The token a node presents to the media relay of a command's `--relay`.
///
/// Flattened into a command that has a `--relay` flag.
#[derive(Args, Debug)]
pub(crate) struct RelayTokenArgs {
    /// Presents this token to --relay: a JWT, or an rcan capability chain.
    ///
    /// Other users of this machine can read a command line, so prefer
    /// --relay-token-file. irl publish also reads the IRL_RELAY_TOKEN
    /// environment variable, only with --relay and without either flag.
    /// irl watch never reads it, so it goes to no relay a viewer is
    /// pointed at.
    #[arg(
        long,
        value_name = "TOKEN",
        requires = "relay",
        conflicts_with = "relay_token_file"
    )]
    pub(crate) relay_token: Option<Token>,

    /// Presents the token in this file to --relay: a JWT, or an rcan capability chain.
    ///
    /// A chain may be in its token form or its binary form, as `irl rcan
    /// mint --out` writes it.
    #[arg(long, value_name = "PATH", requires = "relay")]
    pub(crate) relay_token_file: Option<PathBuf>,
}

impl RelayTokenArgs {
    /// Returns the token, from --relay-token, its file, or `var`, the variable's value if read.
    ///
    /// The flags win over the variable, which counts only with a `relay`.
    pub(crate) fn token(
        &self,
        relay: Option<EndpointId>,
        var: Option<String>,
    ) -> Result<Option<Token>> {
        let var = var.filter(|_| relay.is_some());
        read_token(
            self.relay_token.as_ref(),
            self.relay_token_file.as_deref(),
            var,
            "relay",
        )
    }
}

/// The environment variable `irl publish` reads a relay token from.
///
/// `irl watch` does not, since its `--relay` may be any media relay a
/// viewer was told to watch, which must not get the publisher's token.
pub(crate) const RELAY_TOKEN_VAR: &str = "IRL_RELAY_TOKEN";

/// Parses a broadcast path, such as `channel/main`.
fn parse_path(path: &str) -> std::result::Result<moq_net::Path, moq_net::path::Error> {
    moq_net::Path::new(path)
}

impl TransportArgs {
    /// Returns the token to present to the relay, from --relay-token, its file, or its variable.
    ///
    /// The flags win over the variable, which counts only with --relay.
    pub(crate) fn relay_token(&self) -> Result<Option<Token>> {
        self.relay_token_from(std::env::var(RELAY_TOKEN_VAR).ok())
    }

    /// Returns the token to present to the relay, with `var` as the variable's value.
    pub(crate) fn relay_token_from(&self, var: Option<String>) -> Result<Option<Token>> {
        self.relay_token.token(self.relay, var)
    }

    /// Returns the path to publish at: `--path`, or `live/<id>/<name>` for the node `id`.
    pub(crate) fn path(&self, id: EndpointId) -> Result<moq_net::Path> {
        match &self.path {
            Some(path) => Ok(path.clone()),
            None => Ok(LiveLayout::default().path(id, &self.name)?),
        }
    }

    /// Returns the token for viewers to present to the relay, from --viewer-token or its file.
    ///
    /// Refuses the token this node presents to the relay, which the ticket
    /// would hand to every viewer.
    pub(crate) fn viewer_token(&self) -> Result<Option<Token>> {
        let viewer = read_token(
            self.viewer_token.as_ref(),
            self.viewer_token_file.as_deref(),
            None,
            "viewer",
        )?;
        if viewer.is_some() && viewer == self.relay_token()? {
            return Err(anyerr!(
                "the viewer token is this node's own relay token, which the ticket would \
                 hand to every viewer; give viewers a token of their own"
            ));
        }
        Ok(viewer)
    }

    /// Returns whether the node accepts subscribers, which `--no-serve` turns off.
    pub(crate) fn inbound(&self) -> Inbound {
        if self.no_serve {
            Inbound::Refuse
        } else {
            Inbound::Accept
        }
    }
}

/// Returns the `which` token of a flag, of its file, or of an environment variable, in that order.
fn read_token(
    flag: Option<&Token>,
    file: Option<&std::path::Path>,
    var: Option<String>,
    which: &str,
) -> Result<Option<Token>> {
    let text = match (flag, file, var) {
        (Some(token), _, _) => return Ok(Some(token.clone())),
        (None, Some(path), _) => crate::rcan::read_token_file(path)?,
        (None, None, Some(var)) => var,
        (None, None, None) => return Ok(None),
    };
    text.trim()
        .parse()
        .map(Some)
        .map_err(|err| anyerr!("invalid {which} token: {err}"))
}

/// The default keyframe interval, in seconds.
///
/// Two seconds is upstream's default. The encoder keeps to its target
/// bitrate, so a shorter interval costs picture quality, not bytes.
pub(crate) const DEFAULT_KEYFRAME_SECONDS: f64 = 2.0;

/// The `--video` specifier when none is given.
pub(crate) const DEFAULT_VIDEO: &str = "cam";

/// The `--audio` specifier when none is given.
pub(crate) const DEFAULT_AUDIO: &str = "mic";

/// What to capture and how to encode it.
///
/// A `[[send]]` block of `irl run` takes the same keys.
#[derive(Args, Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CaptureArgs {
    /// Video source.
    ///
    /// `cam`, `cam:<id>`, `screen`, `screen:<id>`, `window:<id>`, `app:<id>`,
    /// `rpicam[:raw]`, `file:<path>[:loop]`, `test[:timing|:gradient|:bounce]`, or
    /// `none`. Run `irl devices` to list the ids. On Linux, `screen` and
    /// `screen:portal` (or `window:portal`) open the desktop portal's picker.
    #[arg(long, default_value = DEFAULT_VIDEO, verbatim_doc_comment)]
    pub(crate) video: SourceArg<VideoSourceSpec>,

    /// Audio source. Default: `mic`, or the audio of a `file:` video.
    ///
    /// `mic`, `mic:<id>`, `system`, `file:<path>[:loop]`, `test[:beeps|:tone]`,
    /// or `none`. Anything else is a device name, such as `hw:0,1`.
    /// A `file:` video brings its own audio, which in `irl call` replaces the
    /// microphone. Give `--audio mic` to keep it.
    #[arg(long, verbatim_doc_comment)]
    pub(crate) audio: Option<SourceArg<AudioSourceSpec>>,

    /// Decode a `file:` video and encode it like a camera.
    ///
    /// Without it, the file's H.264 and AAC are published as they are.
    /// Every flag that only an encoder acts on turns it on, and so does
    /// `--preview`. docs/guides/publish.md compares the two.
    #[arg(long)]
    pub(crate) reencode: bool,

    /// Publish a `file:` video as it is, and refuse the encoding flags.
    #[arg(long, conflicts_with = "reencode")]
    pub(crate) no_reencode: bool,

    /// Publish the test pattern and tone, as `--video test --audio test`.
    #[arg(long)]
    pub(crate) test_source: bool,

    /// Video codec. H.265 needs a hardware encoder.
    #[arg(long, value_enum, default_value_t = VideoCodecArg::H264)]
    pub(crate) codec: VideoCodecArg,

    /// Encoder backend. A named backend has no fallback.
    #[arg(long, value_parser = crate::backend::encoder_parser(), default_value = "auto")]
    #[serde(deserialize_with = "crate::backend::deserialize_encoder")]
    pub(crate) encoder: Backend,

    /// Simulcast ladder, comma-separated. Default: one unscaled rendition.
    ///
    /// A rung is `<height>p`, `<width>x<height>`, `<name>:<width>x<height>`,
    /// or a bare name for the source resolution. An `@<fps>` suffix requests
    /// a capture rate: `720p@60`, `high:1280x720@60,low:640x360@30`.
    /// All rungs share one capture at the highest rate any rung asks for.
    /// `--fps` overrides the suffixes.
    #[arg(long, value_delimiter = ',', verbatim_doc_comment)]
    pub(crate) renditions: Vec<String>,

    /// Seconds between keyframes.
    ///
    /// A viewer waits up to this long to join or to switch rendition. One
    /// second suits a call.
    #[arg(long, default_value_t = DEFAULT_KEYFRAME_SECONDS, value_name = "SECONDS")]
    pub(crate) keyframe_interval: f64,

    /// Target video bitrate of the largest rung, in bits per second.
    ///
    /// Smaller rungs get a share by pixel count. Default: derived from the
    /// resolution.
    #[arg(long, value_name = "BITS_PER_SECOND")]
    pub(crate) bitrate: Option<u64>,

    /// Requested capture width. The device picks its nearest mode.
    ///
    /// A `file:` video keeps its size, and `--width` with `--height` sizes
    /// its one rendition.
    #[arg(long)]
    pub(crate) width: Option<u32>,

    /// Requested capture height.
    #[arg(long)]
    pub(crate) height: Option<u32>,

    /// Requested capture frame rate. Overrides the ladder's `@<fps>`.
    ///
    /// Default: 30, or the highest rate a rung asks for. The device picks its
    /// nearest supported rate.
    #[arg(long, verbatim_doc_comment)]
    pub(crate) fps: Option<u32>,

    /// Hide the mouse cursor. Screen, window, and application capture only.
    #[arg(long)]
    pub(crate) no_cursor: bool,

    /// Audio codec. PCM is uncompressed: lower latency, much higher bitrate.
    #[arg(long, value_enum, default_value_t = AudioCodecArg::Opus)]
    pub(crate) audio_codec: AudioCodecArg,

    /// Target audio bitrate in bits per second. Opus only.
    #[arg(long, value_name = "BITS_PER_SECOND")]
    pub(crate) audio_bitrate: Option<u32>,
}

impl Default for CaptureArgs {
    /// Returns the defaults clap applies.
    fn default() -> Self {
        Self {
            video: DEFAULT_VIDEO
                .parse()
                .expect("the default video source parses"),
            audio: None,
            reencode: false,
            no_reencode: false,
            test_source: false,
            codec: VideoCodecArg::default(),
            encoder: Backend::default(),
            renditions: Vec::new(),
            keyframe_interval: DEFAULT_KEYFRAME_SECONDS,
            bitrate: None,
            width: None,
            height: None,
            fps: None,
            no_cursor: false,
            audio_codec: AudioCodecArg::default(),
            audio_bitrate: None,
        }
    }
}

impl CaptureArgs {
    /// Returns `--video`, or the test pattern under `--test-source`.
    pub(crate) fn video_arg(&self) -> SourceArg<VideoSourceSpec> {
        if self.test_source {
            return VideoSourceSpec::Test(TestPattern::default()).into();
        }
        self.video.clone()
    }

    /// Returns the video source [`video_arg`](Self::video_arg) names, or `None` for `none`.
    pub(crate) fn video_source(&self) -> Option<VideoSourceSpec> {
        self.video_arg().spec().cloned()
    }

    /// Returns the flags given that only an encoder acts on.
    ///
    /// The audio flags count only for the audio of a `file:` video, since
    /// they apply to any other audio source.
    pub(crate) fn encoding_flags(&self) -> Vec<&'static str> {
        let own_audio = self.audio.is_none();
        [
            (self.codec != VideoCodecArg::H264, "--codec"),
            (self.encoder != Backend::Auto, "--encoder"),
            (!self.renditions.is_empty(), "--renditions"),
            (
                self.keyframe_interval != DEFAULT_KEYFRAME_SECONDS,
                "--keyframe-interval",
            ),
            (self.bitrate.is_some(), "--bitrate"),
            (self.width.is_some(), "--width"),
            (self.height.is_some(), "--height"),
            (self.fps.is_some(), "--fps"),
            (
                own_audio && self.audio_codec != AudioCodecArg::Opus,
                "--audio-codec",
            ),
            (own_audio && self.audio_bitrate.is_some(), "--audio-bitrate"),
        ]
        .into_iter()
        .filter_map(|(given, flag)| given.then_some(flag))
        .collect()
    }

    /// Returns whether a `file:` video is decoded and encoded.
    ///
    /// `--reencode` asks for it, and so does any of the
    /// [`encoding_flags`](Self::encoding_flags).
    ///
    /// # Errors
    ///
    /// Fails for `--no-reencode` with `--reencode` or an encoding flag.
    pub(crate) fn reencodes(&self) -> Result<bool> {
        let flags = self.encoding_flags();
        match (self.reencode, self.no_reencode) {
            (true, true) => Err(anyerr!(
                "--reencode and --no-reencode contradict each other"
            )),
            (false, true) if !flags.is_empty() => Err(anyerr!(
                "--no-reencode publishes the file as it is, so no encoder here acts on {}",
                flags.join(", ")
            )),
            (reencode, no_reencode) => Ok(reencode || (!no_reencode && !flags.is_empty())),
        }
    }

    /// Returns `--audio`, or the test tone under `--test-source`.
    ///
    /// Without `--audio`, a `file:` video brings its own audio and anything
    /// else the microphone.
    pub(crate) fn audio_arg(&self) -> SourceArg<AudioSourceSpec> {
        if self.test_source {
            return AudioSourceSpec::Test(TestTone::default()).into();
        }
        match (&self.audio, self.video.spec()) {
            (Some(audio), _) => audio.clone(),
            (None, Some(VideoSourceSpec::File { path, looping })) => AudioSourceSpec::File {
                path: path.clone(),
                looping: *looping,
            }
            .into(),
            (None, _) => DEFAULT_AUDIO
                .parse()
                .expect("the default audio source parses"),
        }
    }

    /// Returns the audio source [`audio_arg`](Self::audio_arg) names, or `None` for `none`.
    pub(crate) fn audio_source(&self) -> Option<AudioSourceSpec> {
        self.audio_arg().spec().cloned()
    }
}

/// The video codec `--codec` selects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum VideoCodecArg {
    /// H.264 (AVC). Widest support.
    #[default]
    H264,
    /// H.265 (HEVC). Hardware encoders only.
    H265,
}

impl From<VideoCodecArg> for iroh_live::media::video::encode::Codec {
    fn from(codec: VideoCodecArg) -> Self {
        match codec {
            VideoCodecArg::H264 => Self::H264,
            VideoCodecArg::H265 => Self::H265,
        }
    }
}

/// The audio codec `--audio-codec` selects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum AudioCodecArg {
    /// Opus.
    #[default]
    Opus,
    /// Uncompressed 32-bit float PCM.
    Pcm,
}

impl From<AudioCodecArg> for iroh_live::media::audio::encode::Codec {
    fn from(codec: AudioCodecArg) -> Self {
        match codec {
            AudioCodecArg::Opus => Self::Opus,
            AudioCodecArg::Pcm => Self::Pcm,
        }
    }
}

/// Arguments for `irl publish`.
#[derive(Args, Debug)]
pub(crate) struct PublishArgs {
    #[command(flatten)]
    pub(crate) capture: CaptureArgs,

    #[command(flatten)]
    pub(crate) transport: TransportArgs,

    /// Open a preview window of the published video.
    ///
    /// Not for `rpicam`, which arrives already encoded. A `file:` video is
    /// decoded for it, as under `--reencode`, so not with `--no-reencode`.
    #[arg(long)]
    pub(crate) preview: bool,

    /// Start the preview window in fullscreen.
    #[arg(long)]
    pub(crate) fullscreen: bool,
}

/// How a subscriber decodes and plays the video in a window.
#[derive(Args, Debug, Clone, Copy, Default)]
pub(crate) struct PlaybackArgs {
    /// Decoder backend. A named backend has no fallback.
    #[arg(long, value_parser = crate::backend::decoder_parser(), default_value = "auto")]
    pub(crate) decoder: Backend,

    /// Trade between delay and smooth playback.
    #[arg(long, value_enum, default_value_t = LatencyArg::default())]
    pub(crate) latency: LatencyArg,
}

/// How long the player holds frames back to absorb late arrivals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum LatencyArg {
    /// Least delay. For conversations.
    Realtime,
    /// Enough slack for an ordinary network.
    #[default]
    Balanced,
    /// Rides out a stuttering link, with more delay.
    Smooth,
}

impl LatencyArg {
    /// Returns the player latency for this mode.
    ///
    /// `min` is the playout hold: two frames at 30 fps for Realtime, a Wi-Fi
    /// retransmission burst for Smooth. `max` is where the player skips ahead.
    /// It must stay above `min`, or the skip drops the frames the hold waits for.
    pub(crate) fn latency(self) -> iroh_live::media::Delay {
        let latency = |min, max| iroh_live::media::Delay {
            min: Some(std::time::Duration::from_millis(min)),
            max: Some(std::time::Duration::from_millis(max)),
        };
        match self {
            Self::Realtime => latency(60, 100),
            Self::Balanced => iroh_live::media::DEFAULT_LATENCY,
            Self::Smooth => latency(400, 600),
        }
    }
}

/// Arguments for `irl call`.
#[derive(Args, Debug)]
pub(crate) struct CallArgs {
    /// Ticket the peer's `irl call` printed. Omit to wait for a call.
    pub(crate) ticket: Option<BroadcastTicket>,

    #[command(flatten)]
    pub(crate) capture: CaptureArgs,

    #[command(flatten)]
    pub(crate) playback: PlaybackArgs,

    /// Camera for the QR scanner, as in `irl watch --scan-camera`.
    #[arg(long, value_name = "SPEC", value_parser = crate::scan::camera_spec)]
    pub(crate) scan_camera: Option<VideoSourceSpec>,

    /// Suppress the terminal QR code.
    #[arg(long)]
    pub(crate) no_qr: bool,

    /// Start in fullscreen.
    #[arg(long)]
    pub(crate) fullscreen: bool,
}

/// Arguments for `irl room`.
#[derive(Args, Debug)]
pub(crate) struct RoomArgs {
    /// Ticket another participant's `irl room` printed. Omit to open a new room.
    pub(crate) ticket: Option<RoomTicket>,

    #[command(flatten)]
    pub(crate) capture: CaptureArgs,

    #[command(flatten)]
    pub(crate) playback: PlaybackArgs,

    /// Name shown to other participants. Default: the short endpoint id.
    #[arg(long)]
    pub(crate) display_name: Option<String>,

    /// Suppress the terminal QR code.
    #[arg(long)]
    pub(crate) no_qr: bool,

    /// Start in fullscreen.
    #[arg(long)]
    pub(crate) fullscreen: bool,
}

/// The remote broadcast, as a ticket or as endpoint id plus broadcast path.
#[derive(Args, Debug)]
pub(crate) struct RemoteArgs {
    /// Ticket that `irl publish` printed.
    ///
    /// A ticket that names a media relay is read through that relay, which
    /// decides what is shown, so open such a ticket only from someone you
    /// trust.
    #[arg(conflicts_with_all = ["endpoint_id", "broadcast_name"])]
    pub(crate) ticket: Option<BroadcastTicket>,

    /// Remote endpoint id. Needs `--name`.
    #[arg(long, conflicts_with = "ticket", requires = "broadcast_name")]
    pub(crate) endpoint_id: Option<EndpointId>,

    /// Broadcast name. Needs `--endpoint-id`.
    #[arg(
        long = "name",
        value_name = "NAME",
        conflicts_with = "ticket",
        requires = "endpoint_id"
    )]
    pub(crate) broadcast_name: Option<String>,
}

impl RemoteArgs {
    /// Returns the ticket from either form, or fails if neither was given.
    pub(crate) fn ticket(&self) -> Result<BroadcastTicket> {
        match (&self.ticket, self.endpoint_id, &self.broadcast_name) {
            (Some(ticket), None, None) => Ok(ticket.clone()),
            (None, Some(id), Some(name)) => Ok(LiveLayout::default().ticket(id, name)?),
            _ => Err(anyerr!(
                "provide either <TICKET> or --endpoint-id and --name"
            )),
        }
    }
}

/// Arguments for `irl watch`.
#[derive(Args, Debug)]
pub(crate) struct WatchArgs {
    #[command(flatten)]
    pub(crate) remote: RemoteArgs,

    /// Watches the broadcast at this path on --relay, whoever publishes it.
    ///
    /// Keeps watching when the publisher stops, and plays whoever publishes
    /// at the path next, such as sources that take turns at `channel/main`.
    #[arg(
        long,
        value_name = "PATH",
        requires = "relay",
        conflicts_with_all = ["ticket", "endpoint_id", "scan"],
        value_parser = parse_path
    )]
    pub(crate) path: Option<moq_net::Path>,

    /// The media relay that serves --path.
    #[arg(long, requires = "path")]
    pub(crate) relay: Option<EndpointId>,

    #[command(flatten)]
    pub(crate) relay_token: RelayTokenArgs,

    /// Binds with the stored key of this name, in `<config dir>/iroh-live/secret_keys`.
    ///
    /// Create it first with `irl key <NAME>`. A viewer that presents an rcan
    /// chain binds with the key the chain names.
    #[arg(long, value_name = "NAME")]
    pub(crate) key: Option<String>,

    /// Video decoding. Unused under `--no-video`.
    #[command(flatten)]
    pub(crate) playback: PlaybackArgs,

    /// Play audio only. No window opens.
    #[arg(long)]
    pub(crate) no_video: bool,

    /// Read the ticket from a QR code held up to the camera.
    ///
    /// The window shows the camera and connects once a ticket decodes. With
    /// a ticket given, it plays that one and the scanner is one button away.
    #[arg(long, conflicts_with = "no_video")]
    pub(crate) scan: bool,

    /// Camera for the QR scanner: `cam`, `cam:<id>`, or `rpicam`.
    ///
    /// Default: the Raspberry Pi camera where available, else the default
    /// camera. On a Pi with a USB webcam, pass `cam`.
    #[arg(long, value_name = "SPEC", value_parser = crate::scan::camera_spec)]
    pub(crate) scan_camera: Option<VideoSourceSpec>,

    /// Pin a rendition by name instead of adapting to the downlink.
    #[arg(long)]
    pub(crate) rendition: Option<String>,

    /// Start in fullscreen.
    #[arg(long)]
    pub(crate) fullscreen: bool,

    /// Audio output device, by the id `irl devices` lists.
    ///
    /// For example `alsa:default`. Default: the system default output.
    #[arg(long, value_name = "ID")]
    pub(crate) audio_output: Option<String>,
}

/// Arguments for `irl key`.
#[derive(Args, Debug)]
pub(crate) struct KeyArgs {
    /// Name of the stored key, in `<config dir>/iroh-live/secret_keys`.
    pub(crate) name: String,
}

/// The `irl rcan` subcommands.
#[derive(Subcommand, Debug)]
pub(crate) enum RcanCommand {
    /// Issue a new capability chain with a principal's key.
    Mint(RcanMintArgs),
    /// Delegate a capability chain you hold to another key, the same or narrower.
    Delegate(RcanDelegateArgs),
}

/// What a new link grants, as `irl rcan mint` and `irl rcan delegate` take it.
#[derive(Args, Debug, Clone)]
pub(crate) struct RcanGrantArgs {
    /// A path prefix the holder may subscribe under. Repeatable.
    ///
    /// In the chain it is the resource `moq/<prefix>/` with the `read` verb.
    /// An empty prefix is refused, since it covers every path: use
    /// --subscribe-all for that.
    #[arg(long, value_name = "PREFIX", value_parser = prefix_arg)]
    pub(crate) subscribe: Vec<moq_net::Prefix>,

    /// Lets the holder subscribe under every path.
    #[arg(long, conflicts_with = "subscribe")]
    pub(crate) subscribe_all: bool,

    /// A path prefix the holder may publish under. Repeatable.
    ///
    /// In the chain it is the resource `moq/<prefix>/` with the `write` verb.
    /// An empty prefix is refused, since it covers every path.
    #[arg(long, value_name = "PREFIX", value_parser = prefix_arg)]
    pub(crate) publish: Vec<moq_net::Prefix>,

    /// Lets the holder have a relay pull tickets under its --subscribe prefixes.
    ///
    /// In the chain it is the `use` verb next to `read` on the same resources.
    /// It needs --subscribe or --subscribe-all.
    #[arg(long)]
    pub(crate) pull: bool,

    /// How long the new link is valid, such as 15m, 8h or 7d.
    ///
    /// `M` is refused, since it reads as months. A relay refuses a chain
    /// valid for longer than its --max-token-lifetime, 30 days by default.
    #[arg(long, value_name = "DURATION", default_value = "1h", value_parser = ttl_arg)]
    pub(crate) ttl: std::time::Duration,

    /// Writes the chain to this file in its binary form, instead of printing its token.
    #[arg(long, value_name = "PATH")]
    pub(crate) out: Option<PathBuf>,
}

/// Parses a non-empty path prefix, for `--subscribe` and `--publish`.
///
/// The empty prefix covers every path, and an empty shell variable spells
/// it by accident.
fn prefix_arg(text: &str) -> std::result::Result<moq_net::Prefix, String> {
    if text.trim().is_empty() {
        return Err("an empty prefix covers every path; name a prefix, or use \
                    --subscribe-all or --all"
            .to_owned());
    }
    text.parse().map_err(|err| format!("{err}"))
}

/// Parses a duration for `--ttl`, refusing the unit `M`.
///
/// humantime reads `M` as months and `m` as minutes, and `15M` meant as
/// minutes would make a link valid for over a year.
fn ttl_arg(text: &str) -> std::result::Result<std::time::Duration, String> {
    let months = text
        .split(|c: char| c.is_ascii_digit() || c.is_whitespace())
        .any(|unit| unit == "M");
    if months {
        return Err(
            "`M` reads as months; write `m` for minutes, `d` for days or `months` in full"
                .to_owned(),
        );
    }
    humantime::parse_duration(text).map_err(|err| err.to_string())
}

/// Arguments for `irl rcan mint`.
#[derive(Args, Debug)]
pub(crate) struct RcanMintArgs {
    /// Name of the stored principal key that signs.
    ///
    /// Keep principal keys on the operator's machine, and do not publish
    /// with them.
    #[arg(long, value_name = "NAME")]
    pub(crate) key: String,

    /// The public key or endpoint id the chain names, which holds it.
    #[arg(long, value_name = "KEY")]
    pub(crate) to: iroh::PublicKey,

    /// Grants subscribing and publishing under every path.
    #[arg(long, conflicts_with_all = ["subscribe", "subscribe_all", "publish"])]
    pub(crate) all: bool,

    #[command(flatten)]
    pub(crate) grant: RcanGrantArgs,
}

/// Arguments for `irl rcan delegate`.
#[derive(Args, Debug)]
pub(crate) struct RcanDelegateArgs {
    /// The chain to delegate: a token or binary chain file, or `-` for standard input.
    pub(crate) chain: PathBuf,

    /// Name of the stored key that signs: the one the chain's last link names.
    #[arg(long, value_name = "NAME")]
    pub(crate) key: String,

    /// The public key or endpoint id the new link names, which holds the chain next.
    #[arg(long, value_name = "KEY")]
    pub(crate) to: iroh::PublicKey,

    /// Narrows the new link to the --subscribe, --publish and --pull it names.
    ///
    /// Without --subscribe, --subscribe-all and --publish the new link
    /// passes on the chain's whole grant. With them, a grant wider than the
    /// chain's is refused.
    #[command(flatten)]
    pub(crate) grant: RcanGrantArgs,
}

/// Arguments for `irl run`.
#[derive(Args, Debug)]
pub(crate) struct RunArgs {
    /// TOML session file.
    pub(crate) config: PathBuf,
}

/// Arguments for `irl record`.
#[derive(Args, Debug)]
pub(crate) struct RecordArgs {
    #[command(flatten)]
    pub(crate) remote: RemoteArgs,

    /// Output file.
    ///
    /// Its extension picks the container unless `--format` is set.
    #[arg(short, long, default_value = "recording.mp4")]
    pub(crate) output: PathBuf,

    /// Container format, overriding the `--output` extension.
    #[arg(long, value_enum)]
    pub(crate) format: Option<RecordFormat>,

    /// Record only this video rendition. Default: all of them.
    #[arg(long)]
    pub(crate) rendition: Option<String>,

    /// Stop after this long. Omit to record until interrupted.
    #[arg(long, value_name = "SECONDS")]
    pub(crate) duration: Option<u64>,

    /// How long to wait for a stalled group before skipping it.
    #[arg(long, value_name = "MILLISECONDS", default_value_t = 2_000)]
    pub(crate) max_age: u64,
}

#[cfg(test)]
mod tests {
    use clap::ValueEnum as _;

    use super::LatencyArg;

    /// Each mode skips past more than it holds, and the modes grow in delay.
    #[test]
    fn the_latency_modes_are_ordered_and_consistent() {
        let modes = LatencyArg::value_variants();
        for mode in modes {
            let latency = mode.latency();
            assert!(latency.max > latency.min, "{mode:?}: {latency:?}");
        }
        for pair in modes.windows(2) {
            let (less, more) = (pair[0].latency(), pair[1].latency());
            assert!(less.min < more.min && less.max < more.max, "{pair:?}");
        }
    }
}
