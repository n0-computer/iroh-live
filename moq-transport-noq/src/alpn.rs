//! The MoQ version a transport dials and accepts.

/// The ALPN of moq-lite-07, the only MoQ version a transport speaks.
pub const ALPN: &[u8] = b"moq-lite-07";

/// Returns the MoQ version [`ALPN`] names, for a client that dials another way.
#[must_use]
pub fn versions() -> moq_net::Versions {
    let versions: Vec<moq_net::Version> = moq_net::Version::ALL
        .iter()
        .filter(|version| version.alpn().as_bytes() == ALPN)
        .copied()
        .collect();
    versions.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_name_moq_lite_07_alone() {
        let versions: Vec<_> = versions().iter().map(|version| version.alpn()).collect();
        assert_eq!(versions, ["moq-lite-07"]);
    }
}
