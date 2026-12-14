//! The MoQ ALPNs a transport dials and accepts with.

/// The newest MoQ version a dial offers: moq-lite-06.
///
/// A server accepts every ALPN in [`alpns`], moq-lite-07 included. On
/// moq-lite-07 the dialing side closes its own session when its origin
/// announces a broadcast outside the peer's publish grant, so a client that
/// publishes more than its token covers would end the session.
pub const ALPN: &[u8] = b"moq-lite-06";

/// Returns every ALPN a server accepts, newest MoQ version first.
///
/// TLS picks the first of the server's ALPNs that the client offers, so a
/// server lists them in this order.
#[must_use]
pub fn alpns() -> Vec<&'static [u8]> {
    moq_net::ALPNS.iter().map(|alpn| alpn.as_bytes()).collect()
}

/// Returns the ALPNs a dial offers: [`ALPN`] and every older one, newest first.
#[must_use]
pub fn dial_alpns() -> Vec<&'static [u8]> {
    alpns()
        .into_iter()
        .skip_while(|alpn| *alpn != ALPN)
        .collect()
}

/// Returns the MoQ versions of [`dial_alpns`], for a client that dials another way.
#[must_use]
pub fn dial_versions() -> Vec<moq_net::Version> {
    let alpns = dial_alpns();
    moq_net::Versions::default()
        .iter()
        .filter(|version| alpns.contains(&version.alpn().as_bytes()))
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dial_offers_moq_lite_06_and_older() {
        let dial = dial_alpns();
        assert_eq!(dial.first(), Some(&ALPN));
        assert!(!dial.contains(&b"moq-lite-07".as_slice()));
        assert!(alpns().contains(&b"moq-lite-07".as_slice()));
        let versions = dial_versions();
        assert!(
            versions
                .iter()
                .any(|version| version.alpn() == "moq-lite-06")
        );
        assert!(
            versions
                .iter()
                .all(|version| version.alpn() != "moq-lite-07")
        );
    }
}
