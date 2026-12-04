//! The library's error type.

use std::{path::PathBuf, sync::Arc, time::Duration};

use iroh::EndpointId;
use moq_net::Path;
use n0_error::{AnyError, stack_error};

/// An error from running the media relay, pulling a broadcast, or loading a key.
///
/// It is cheap to clone, so every session that waits on one pull gets the
/// same failure. The node's errors sit in a [`Box`], since they are large.
#[stack_error(derive, add_meta)]
#[derive(Clone)]
#[non_exhaustive]
pub enum Error {
    /// The ticket's peer may not publish the ticket's path.
    ///
    /// The peer does not own the path, already holds too many claims, or the
    /// media relay's node has shut down.
    #[error("cannot claim {path} for its publisher")]
    Claim {
        path: Path,
        #[error(source, std_err)]
        source: Box<iroh_live_node::Error>,
    },
    /// The media relay could not reach the ticket's publisher.
    #[error("failed to reach the publisher {}", peer.fmt_short())]
    Connect {
        peer: EndpointId,
        #[error(source, std_err)]
        source: Box<iroh_live_node::Error>,
    },
    /// The publisher's session did not resolve the ticket's path.
    #[error("failed to subscribe to {path}")]
    Subscribe {
        path: Path,
        #[error(source, std_err)]
        source: Box<iroh_live_node::Error>,
    },
    /// The publisher did not announce the path in time.
    #[error("the publisher did not announce {path} within {timeout:?}")]
    Timeout { path: Path, timeout: Duration },
    /// The session may not pull: its token grants no pull of the ticket's path, or it may not read the path.
    ///
    /// See [`Config::open_pulls`](crate::Config::open_pulls).
    #[error("this session may not have the relay pull {path}")]
    PullDenied { path: Path },
    /// A session asked for a ticket whose peer does not own the ticket's path.
    ///
    /// The relay serves only a ticket whose path is its peer's own, such as
    /// `live/<peer>/<name>` or `rooms/<peer>/<topic>/<name>`.
    #[error("{} does not own {path}", peer.fmt_short())]
    NotOwner { path: Path, peer: EndpointId },
    /// A session asked for a ticket that holds a token.
    ///
    /// A path shows up in logs, so a token belongs in the session's
    /// credentials. Ask for the ticket without its token.
    #[error("the requested ticket holds a token; present the token as a credential instead")]
    TokenInPath,
    /// The media relay already holds as many pulls as its limits allow.
    #[error("the relay already holds its limit of {limit} pulls")]
    PullLimit { limit: usize },
    /// The client already holds as many pulls as its limits allow.
    #[error("this client already holds its limit of {limit} pulls")]
    ClientPullLimit { limit: usize },
    /// The client started too many new pulls too recently.
    #[error("this client started too many pulls recently, try again later")]
    DialRateLimit,
    /// The pull ended before its dial reported an outcome.
    #[error("the pull was dropped before it connected")]
    Dropped,
    /// The platform has no data directory to keep the media relay's identity or ACME cache in.
    #[error("no platform data directory, set IROH_LIVE_RELAY_DATA")]
    NoDataDir,
    /// The media relay's identity could not be loaded or stored.
    #[error(
        "cannot load the relay's identity. Deleting {} starts over, with a new \
         endpoint id that invalidates every ticket naming the old one",
        path.display()
    )]
    Identity {
        path: PathBuf,
        #[error(source, std_err)]
        source: Arc<std::io::Error>,
    },
    /// The media relay's iroh endpoint could not bind.
    #[error("the relay's iroh endpoint")]
    Bind {
        #[error(source, std_err)]
        source: Arc<iroh_live_node::EndpointError>,
    },
    /// The JWT keys could not be read.
    #[error("cannot read the JWT keys from {}", path.display())]
    Keys {
        path: PathBuf,
        #[error(source, std_err)]
        source: Arc<moq_auth::Error>,
    },
    /// The access configuration contradicts itself, or would admit nobody.
    #[error("{message}")]
    AccessConfig { message: String },
    /// The listener settings contradict each other.
    #[error("{message}")]
    ListenConfig { message: String },
    /// The `--config` file could not be read, or holds an unknown key or an invalid value.
    #[error("config file {}: {message}", path.display())]
    ConfigFile { path: PathBuf, message: String },
    /// The moq relay failed to start or stopped with an error.
    #[error("the moq relay failed")]
    Relay {
        #[error(source, std_err)]
        source: Arc<AnyError>,
    },
}
