//! The crate's error type.

use n0_error::stack_error;

/// An error from following a time reference.
#[stack_error(derive, add_meta)]
#[non_exhaustive]
pub enum ClockError {
    /// The time reference could not be dialed.
    #[error("failed to connect to the time reference")]
    Connect {
        #[error(source, std_err)]
        source: iroh::endpoint::ConnectError,
    },
    /// The connection to the time reference carries no datagrams.
    #[error("the connection to the time reference carries no datagrams")]
    NoDatagrams {},
    /// The time reference answered no request in time.
    #[error("the time reference did not answer")]
    NoAnswer {},
}
