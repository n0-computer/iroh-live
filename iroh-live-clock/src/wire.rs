//! The datagrams of a round trip: a request with the follower's send time, and the reply.

use bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::{
    estimate::Sample,
    time::{LocalTime, SharedTime},
};

/// The ALPN of the clock protocol.
pub const ALPN: &[u8] = b"/iroh-live/clock/1";

/// The size of an encoded [`Request`].
const REQUEST_LEN: usize = 16;

/// The size of an encoded [`Reply`].
const REPLY_LEN: usize = 32;

/// A follower's request: its sequence number and its send time, echoed in the reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Request {
    pub(crate) seq: u64,
    pub(crate) sent: LocalTime,
}

impl Request {
    pub(crate) fn encode(&self) -> Bytes {
        let mut encoded = BytesMut::with_capacity(REQUEST_LEN);
        encoded.put_u64_le(self.seq);
        encoded.put_u64_le(self.sent.as_micros());
        encoded.freeze()
    }

    pub(crate) fn decode(mut datagram: &[u8]) -> Option<Self> {
        (datagram.len() == REQUEST_LEN).then(|| Self {
            seq: datagram.get_u64_le(),
            sent: LocalTime::from_micros(datagram.get_u64_le()),
        })
    }
}

/// The reference's reply: the request, and when it was received and answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reply {
    pub(crate) request: Request,
    pub(crate) received: SharedTime,
    pub(crate) replied: SharedTime,
}

impl Reply {
    pub(crate) fn encode(&self) -> Bytes {
        let mut encoded = BytesMut::with_capacity(REPLY_LEN);
        encoded.put_u64_le(self.request.seq);
        encoded.put_u64_le(self.request.sent.as_micros());
        encoded.put_u64_le(self.received.as_micros());
        encoded.put_u64_le(self.replied.as_micros());
        encoded.freeze()
    }

    pub(crate) fn decode(mut datagram: &[u8]) -> Option<Self> {
        (datagram.len() == REPLY_LEN).then(|| Self {
            request: Request {
                seq: datagram.get_u64_le(),
                sent: LocalTime::from_micros(datagram.get_u64_le()),
            },
            received: SharedTime::from_micros(datagram.get_u64_le()),
            replied: SharedTime::from_micros(datagram.get_u64_le()),
        })
    }

    /// Returns the round trip of this reply, which arrived at `returned`.
    pub(crate) fn sample(&self, returned: LocalTime) -> Sample {
        Sample {
            sent: self.request.sent,
            received: self.received,
            replied: self.replied,
            returned,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_round_trips() {
        let reply = Reply {
            request: Request {
                seq: 7,
                sent: LocalTime::from_micros(11),
            },
            received: SharedTime::from_micros(13),
            replied: SharedTime::from_micros(17),
        };
        assert_eq!(Reply::decode(&reply.encode()), Some(reply));
        assert_eq!(
            Request::decode(&reply.request.encode()),
            Some(reply.request)
        );
    }

    #[test]
    fn a_datagram_of_another_size_is_refused() {
        assert_eq!(Request::decode(&[0; REQUEST_LEN + 1]), None);
        assert_eq!(Reply::decode(&[0; REQUEST_LEN]), None);
    }
}
