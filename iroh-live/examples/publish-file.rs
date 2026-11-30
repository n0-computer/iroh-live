//! Publishes an MP4 file in real time, as it is or re-encoded, and prints a ticket.
//!
//! `cargo run -p iroh-live --features file --example publish-file -- clip.mp4`
//! publishes the file's H.264 and AAC as they are. With `--reencode` it
//! decodes the file and encodes a 720p and a 360p rendition, like a camera.
//! docs/how-to/publish.md compares the two. `--loop` starts the file over at
//! its end. Watch with `irl watch TICKET`.

use std::path::PathBuf;

use clap::Parser;
use iroh::protocol::Router;
use iroh_live::{
    EndpointConfig, Node,
    layout::LiveLayout,
    media::{
        LocalBroadcast, VideoEncoding, VideoRendition,
        spec::{MediaSpec, VideoOpenOptions, VideoSourceSpec},
    },
};
use n0_error::StdResultExt;

/// Command-line arguments of the example.
#[derive(Parser)]
#[command(about = "Publishes an MP4 file over iroh-live")]
struct Args {
    /// The MP4 file, plain or fragmented.
    path: PathBuf,

    /// Decode the file and encode it into two renditions.
    #[arg(long)]
    reencode: bool,

    /// Start the file over at its end.
    #[arg(long = "loop")]
    looping: bool,
}

#[tokio::main]
async fn main() -> n0_error::Result {
    tracing_subscriber::fmt::init();
    let args = Args::parse();

    let endpoint = EndpointConfig::from_env()?.bind().await?;
    let layout = LiveLayout::default();
    let node = Node::new(endpoint.clone(), layout.config());
    let router = node.mount(Router::builder(endpoint)).spawn();
    let broadcast: LocalBroadcast = layout.publish(&node, "file")?;

    // The file's video and its own audio share one clock and loop together.
    let video = VideoSourceSpec::File {
        path: args.path,
        looping: args.looping,
    };
    let spec = MediaSpec::new(video).with_reencode(args.reencode);
    // Passed through, the file's H.264 is the one rendition and the ladder goes unused.
    let ladder = VideoEncoding::ladder([VideoRendition::p720(), VideoRendition::p360()]);
    broadcast
        .set_spec(&spec, &VideoOpenOptions::default(), ladder)
        .await?;

    println!("{}", layout.ticket(node.id(), "file")?);
    tokio::signal::ctrl_c().await?;
    router
        .shutdown()
        .await
        .std_context("the router failed to shut down")?;
    Ok(())
}
