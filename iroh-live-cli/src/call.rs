//! `irl call`: a 1:1 video call.
//!
//! Each side offers its broadcast as `call` to the other peer only, and
//! subscribes to the other's, which `iroh_live::calls` does. A node is called
//! when a peer's `call` path appears in its route table, and a hang-up
//! withdraws the offer. The Android demo does the same, so the two can call
//! each other.
//!
//! Each window shows its own ticket as a QR code and can scan the peer's off
//! the camera. Whoever scans places the call, so no keyboard is needed.

use iroh_live::{calls::CallService, media::LocalBroadcast};
use n0_error::Result;
use tracing::info;

use crate::{
    args::CallArgs,
    playback::Speaker,
    source,
    transport::{self, Inbound, SharedNode},
};

/// Runs the `call` command.
pub(crate) fn run(args: CallArgs, rt: &tokio::runtime::Runtime) -> Result {
    let local = rt.block_on(setup(&args))?;

    // eframe takes over the main thread. The guard lets code on it spawn onto
    // the runtime.
    let _guard = rt.enter();
    window::run(local, args)
}

/// This node's side of the call, and the speaker the peer's side plays on.
struct Local {
    node: SharedNode,
    broadcast: LocalBroadcast,
    /// The call service, which rings peers and keeps the side published.
    calls: CallService<LocalBroadcast>,
    speaker: Option<Speaker>,
    ticket: String,
}

/// Binds the endpoint, opens this node's side, and prints the ticket.
async fn setup(args: &CallArgs) -> Result<Local> {
    // Opened first so the microphone can cancel its echo.
    let speaker = crate::playback::open_speaker(None).await?;
    let node = transport::bind_node(Inbound::Accept).await?;
    let (node, (broadcast, calls, ticket)) = transport::with_node(node, async |node| {
        // Published once, to nobody: each call offers it to its peer.
        let calls: CallService<LocalBroadcast> = CallService::new(node)?;
        let broadcast = calls.side().clone();
        source::configure(&broadcast, &args.capture, speaker.as_ref()).await?;
        let ticket = calls.ticket().to_string();
        println!("your call ticket: {ticket}");
        transport::print_qr(&ticket, args.no_qr);
        info!(ticket, "waiting for a call");
        Ok((broadcast, calls, ticket))
    })
    .await?;
    Ok(Local {
        node,
        broadcast,
        calls,
        speaker,
        ticket,
    })
}

mod camera;
mod screens;
mod window;
