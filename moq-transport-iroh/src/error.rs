//! The crate's error type.

use std::sync::Arc;

use n0_error::{AnyError, stack_error};

/// An error from dialing or accepting a MoQ connection.
#[stack_error(derive, add_meta)]
#[derive(Clone)]
pub enum Error {
    /// The peer could not be dialed, or the handshake failed.
    ///
    /// The source sits in an [`Arc`] so that the callers waiting on one dial
    /// can share the failure.
    #[error("failed to connect to the peer")]
    Connect {
        #[error(source, std_err)]
        source: Arc<AnyError>,
    },
    /// The peer negotiated an ALPN this build does not speak.
    #[error("the peer negotiated an ALPN this build does not speak: {alpn}")]
    UnsupportedAlpn { alpn: String },
}

impl Error {
    /// Returns a [`Connect`](Self::Connect) error for a dial that failed with `source`.
    ///
    /// For a caller that dials with its own options, such as iroh's
    /// `connect_with_opts`, before it hands the connection to
    /// [`Transport::new`](crate::Transport::new).
    pub fn connect(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        n0_error::e!(Self::Connect {
            source: Arc::new(AnyError::from_std(source))
        })
    }
}
