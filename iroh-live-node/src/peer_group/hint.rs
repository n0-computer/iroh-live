//! Hints: what a member tells the others about its site.
//!
//! A hint is a version byte followed by its fields. Later versions only
//! append fields, so an older node skips what it does not know. It also
//! ignores flags it does not know, so a new flag must be one whose absence
//! is the safe reading, as with [`FORWARDED`]; any other change needs a new
//! version, which an older node refuses and so reads the member directly.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::site::SiteId;

/// The hint format this node writes.
const VERSION: u8 = 1;

/// Set in the flags when the member may be its site's ingress.
const WILLING: u8 = 0b01;

/// Set in the flags when a site id follows the sequence number.
const HAS_SITE: u8 = 0b10;

/// Set in the flags when the members at other sites may read the member through their ingress.
const FORWARDED: u8 = 0b100;

/// The bytes of a hint without a site: version, flags and sequence number.
const MIN_LEN: usize = 2 + 8;

/// What one member says about its site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Hint {
    /// The member's site, or `None` when it plans alone.
    pub(crate) site: Option<SiteId>,
    /// Whether the member may pull remote broadcasts for its site.
    pub(crate) willing: bool,
    /// Whether the members at other sites may read the member through their ingress.
    pub(crate) forwarded: bool,
    /// Orders a member's hints: the highest wins.
    pub(crate) seq: u64,
}

/// Why a hint was refused, in [`Error::InvalidHint`](crate::Error::InvalidHint).
#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display)]
#[non_exhaustive]
pub enum HintError {
    /// The hint has a format version this node does not read.
    #[display("unknown hint version {_0}")]
    Version(u8),
    /// The hint is too short, or its fields do not parse.
    #[display("malformed hint")]
    Malformed,
    /// The hint names a peer that is not a member of the peer group.
    #[display("the hint's sender is not a member")]
    NotMember,
    /// The member sent a newer hint already.
    #[display("the hint is older than one applied already")]
    Stale,
    /// The hint's sequence number runs too far ahead of this node's clock.
    #[display("the hint is dated too far ahead")]
    Ahead,
}

impl std::error::Error for HintError {}

impl Hint {
    /// Returns this node's hint for `site`, ordered after `previous`.
    ///
    /// The sequence number starts from the wall clock, so a member that
    /// restarts still writes hints newer than its last ones.
    pub(crate) fn next(
        site: Option<SiteId>,
        willing: bool,
        forwarded: bool,
        previous: Option<&Self>,
    ) -> Self {
        let now = now_ms();
        let seq = previous.map_or(now, |previous| now.max(previous.seq.saturating_add(1)));
        Self {
            site,
            willing,
            forwarded,
            seq,
        }
    }

    /// Reports whether the hint is dated more than `slack` after this node's clock.
    pub(crate) fn is_ahead(&self, slack: Duration) -> bool {
        let slack = u64::try_from(slack.as_millis()).unwrap_or(u64::MAX);
        self.seq > now_ms().saturating_add(slack)
    }

    /// Returns the hint's wire form.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut flags = 0;
        if self.willing {
            flags |= WILLING;
        }
        if self.site.is_some() {
            flags |= HAS_SITE;
        }
        if self.forwarded {
            flags |= FORWARDED;
        }
        let mut bytes = Vec::with_capacity(MIN_LEN + 8);
        bytes.extend([VERSION, flags]);
        bytes.extend(self.seq.to_le_bytes());
        if let Some(site) = self.site {
            bytes.extend(site.as_bytes());
        }
        bytes
    }

    /// Reads a hint from its wire form, skipping fields a newer version appended.
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, HintError> {
        let (&version, rest) = bytes.split_first().ok_or(HintError::Malformed)?;
        if version != VERSION {
            return Err(HintError::Version(version));
        }
        if bytes.len() < MIN_LEN {
            return Err(HintError::Malformed);
        }
        let flags = rest[0];
        let seq = u64::from_le_bytes(rest[1..9].try_into().expect("eight bytes"));
        let site = match flags & HAS_SITE {
            0 => None,
            _ => {
                let site = rest.get(9..17).ok_or(HintError::Malformed)?;
                Some(SiteId::from_bytes(site.try_into().expect("eight bytes")))
            }
        };
        Ok(Self {
            site,
            willing: flags & WILLING != 0,
            forwarded: flags & FORWARDED != 0,
            seq,
        })
    }
}

/// Returns the wall clock in milliseconds since the Unix epoch.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site() -> SiteId {
        SiteId::from_bytes([7; 8])
    }

    #[test]
    fn a_hint_reads_back_as_written() {
        for hint in [
            Hint {
                site: Some(site()),
                willing: true,
                forwarded: false,
                seq: 42,
            },
            Hint {
                site: None,
                willing: false,
                forwarded: true,
                seq: u64::MAX,
            },
        ] {
            assert_eq!(Hint::decode(&hint.encode()), Ok(hint));
        }
    }

    #[test]
    fn fields_a_newer_version_appends_are_skipped() {
        let hint = Hint {
            site: Some(site()),
            willing: true,
            forwarded: true,
            seq: 3,
        };
        let mut bytes = hint.encode();
        bytes.extend([0xaa; 5]);
        assert_eq!(Hint::decode(&bytes), Ok(hint));
    }

    #[test]
    fn a_broken_hint_is_refused() {
        assert_eq!(Hint::decode(&[]), Err(HintError::Malformed));
        assert_eq!(Hint::decode(&[2, 0]), Err(HintError::Version(2)));
        assert_eq!(Hint::decode(&[VERSION, 0, 1]), Err(HintError::Malformed));
        let mut bytes = Hint {
            site: Some(site()),
            willing: true,
            forwarded: true,
            seq: 1,
        }
        .encode();
        bytes.truncate(bytes.len() - 1);
        assert_eq!(Hint::decode(&bytes), Err(HintError::Malformed));
    }

    #[test]
    fn a_later_hint_is_newer_than_the_last() {
        let first = Hint::next(None, true, true, None);
        let far_ahead = Hint {
            seq: u64::MAX - 1,
            ..first
        };
        assert!(Hint::next(None, true, true, Some(&first)).seq > first.seq);
        assert_eq!(Hint::next(None, true, true, Some(&far_ahead)).seq, u64::MAX);
    }

    #[test]
    fn a_hint_dated_far_ahead_is_ahead() {
        let now = Hint::next(None, true, true, None);
        let slack = Duration::from_secs(60);
        assert!(!now.is_ahead(slack));
        let ahead = Hint {
            seq: now.seq + 2 * 60_000,
            ..now
        };
        assert!(ahead.is_ahead(slack));
        assert!(
            Hint {
                seq: u64::MAX,
                ..now
            }
            .is_ahead(slack)
        );
    }
}
