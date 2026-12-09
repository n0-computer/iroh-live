//! Datagrams the application reads beside the MoQ session.

use std::{
    collections::VecDeque,
    fmt,
    future::poll_fn,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker, ready},
};

use bytes::Bytes;
use noq::{Connection, ConnectionError};
use tracing::trace;

use crate::transport::OpFuture;

/// How many datagrams wait for a reader that is not reading, per reader.
///
/// One second of 5 ms audio chunks with room to spare. Past it the oldest is
/// dropped, as noq drops from its own receive buffer.
const QUEUE_CAPACITY: usize = 256;

/// Decides which datagrams the application reads instead of moq-net.
type Filter = Box<dyn Fn(&[u8]) -> bool + Send + Sync>;

/// A pending read of a connection's next datagram.
type Read = Option<OpFuture<Result<Bytes, ConnectionError>>>;

/// The two readers of a connection's datagrams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reader {
    /// moq-net, through [`poll_recv_datagram`](moq_net::transport::poll::Session::poll_recv_datagram).
    Moq,
    /// The application, through [`AppDatagrams`].
    App,
}

/// Splits one connection's datagrams between moq-net and the application.
///
/// Either reader reads from the connection while it is polled and queues what
/// belongs to the other, so neither waits for the other to be polled.
pub(crate) struct Router {
    connection: Connection,
    is_app: Filter,
    queues: Mutex<[Queue; 2]>,
    /// Each reader's pending read of the connection.
    reads: [Mutex<Read>; 2],
}

/// The datagrams read for one reader, and the waker of its pending poll.
#[derive(Default)]
struct Queue {
    datagrams: VecDeque<Bytes>,
    waker: Option<Waker>,
}

impl Router {
    /// Returns a router that hands `connection`'s datagrams for which `is_app`
    /// holds to the application and all others to moq-net.
    pub(crate) fn new(connection: Connection, is_app: Filter) -> Self {
        Self {
            connection,
            is_app,
            queues: Mutex::default(),
            reads: Default::default(),
        }
    }

    /// Polls for the next datagram of `reader`.
    pub(crate) fn poll_recv(
        &self,
        reader: Reader,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Bytes, ConnectionError>> {
        loop {
            {
                let mut queues = self.queues.lock().expect("poisoned");
                let queue = &mut queues[reader as usize];
                if let Some(datagram) = queue.datagrams.pop_front() {
                    return Poll::Ready(Ok(datagram));
                }
                // Stored under the lock the other reader queues under, so a
                // datagram it queues from now on wakes this poll.
                queue.waker = Some(cx.waker().clone());
            }
            let datagram = match self.poll_read(reader, cx) {
                Poll::Ready(Ok(datagram)) => datagram,
                other => return other,
            };
            let owner = if (self.is_app)(&datagram) {
                Reader::App
            } else {
                Reader::Moq
            };
            if owner == reader {
                return Poll::Ready(Ok(datagram));
            }
            self.queue(owner, datagram);
        }
    }

    /// Polls `reader`'s read of the connection's next datagram.
    ///
    /// The read is kept across polls: noq wakes a pending read through a
    /// notification that dropping the read unregisters.
    fn poll_read(
        &self,
        reader: Reader,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Bytes, ConnectionError>> {
        let mut read = self.reads[reader as usize].lock().expect("poisoned");
        let pending = read.get_or_insert_with(|| {
            let connection = self.connection.clone();
            Box::pin(async move { connection.read_datagram().await })
        });
        let datagram = ready!(pending.as_mut().poll(cx));
        *read = None;
        Poll::Ready(datagram)
    }

    /// Queues `datagram` for `owner` and wakes its pending poll.
    fn queue(&self, owner: Reader, datagram: Bytes) {
        let waker = {
            let mut queues = self.queues.lock().expect("poisoned");
            let queue = &mut queues[owner as usize];
            if queue.datagrams.len() == QUEUE_CAPACITY {
                queue.datagrams.pop_front();
                trace!(?owner, "datagram queue full, dropped the oldest");
            }
            queue.datagrams.push_back(datagram);
            queue.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl fmt::Debug for Router {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Router").finish_non_exhaustive()
    }
}

/// The datagrams a [`Transport`](crate::Transport) keeps from moq-net, from
/// [`Transport::with_app_datagrams`](crate::Transport::with_app_datagrams).
///
/// Reading here does not depend on moq-net's session being polled: a datagram
/// arrives as soon as noq has it, whether this reader or moq-net reads it off
/// the connection. Send datagrams of your own with
/// [`Connection::send_datagram`] on the transport's
/// [`connection`](crate::Transport::connection).
///
/// Up to 256 datagrams wait while it is not read, then the oldest is dropped.
/// It holds the connection open as long as it lives.
#[derive(Debug)]
pub struct AppDatagrams {
    router: Arc<Router>,
}

impl AppDatagrams {
    /// Returns the application's reader of `router`.
    pub(crate) fn new(router: Arc<Router>) -> Self {
        Self { router }
    }

    /// Polls for the next datagram of the application.
    ///
    /// Only the waker of the latest poll is woken for a datagram moq-net
    /// queued, so poll from one task.
    ///
    /// # Errors
    ///
    /// Fails with the connection's error once it closed and every datagram it
    /// received was read.
    pub fn poll_recv(&self, cx: &mut Context<'_>) -> Poll<Result<Bytes, ConnectionError>> {
        self.router.poll_recv(Reader::App, cx)
    }

    /// Returns the next datagram of the application.
    ///
    /// Cancel safe: a dropped call loses no datagram.
    ///
    /// # Errors
    ///
    /// Fails as [`poll_recv`](Self::poll_recv) does.
    pub async fn recv(&self) -> Result<Bytes, ConnectionError> {
        poll_fn(|cx| self.poll_recv(cx)).await
    }
}
