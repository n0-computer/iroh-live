//! moq-net's poll transport over a noq connection.

use std::{
    fmt,
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Poll, ready},
    time::Duration,
};

use bytes::Bytes;
use kio::{Bridge, Waiter};
use moq_net::transport::{
    Address, Wire,
    poll::{self, BiStreams, SendOptions},
};
use n0_error::e;
use noq::{
    ClientConfig, Connection, ConnectionError, ConnectionStats, Endpoint, PathId, PathStats,
    crypto::rustls::HandshakeData,
};
use tracing::{debug, warn};

use crate::{
    AppDatagrams, Error, RecvStream, SendGroup, SendStream, TransportError,
    datagram::{Reader, Router},
};

/// How long a connection may take to open its MoQ session, dialed or accepted.
///
/// Without a bound, a peer that never sends its setup holds a task for as long
/// as the connection lives.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The halves of a bidirectional stream as noq hands them out.
type NoqBi = (noq::SendStream, noq::RecvStream);

/// moq-net's poll transport over one noq connection.
///
/// [`send_group`](poll::Session::send_group) returns a [`SendGroup`], which
/// packs moq-net's priorities into noq's stream urgency. The metrics are those
/// of the connection's first path. noq reports no time spent waiting on
/// congestion or flow control, so those [`wire`](poll::Session::wire)
/// counters stay zero, and [`probe`](poll::Session::probe) and
/// [`receive_window`](poll::Session::receive_window) are `None`.
pub struct Transport {
    connection: Connection,
    /// The negotiated ALPN, one of [`moq_net::ALPNS`].
    alpn: String,
    // noq's futures for these operations borrow the connection, so each slot
    // holds one built on a clone and shared by every task polling it.
    accept_uni: OpSlot<Result<noq::RecvStream, ConnectionError>>,
    accept_bi: OpSlot<Result<NoqBi, ConnectionError>>,
    open_uni: OpSlot<Result<noq::SendStream, ConnectionError>>,
    open_bi: OpSlot<Result<NoqBi, ConnectionError>>,
    recv_datagram: OpSlot<Result<Bytes, ConnectionError>>,
    /// Splits datagrams with the application, once
    /// [`with_app_datagrams`](Self::with_app_datagrams) is called.
    router: Option<Arc<Router>>,
    closed: OpSlot<ConnectionError>,
    wire: Wire,
}

impl Transport {
    /// Wraps an incoming or outgoing `connection` that negotiated a MoQ ALPN.
    ///
    /// The connection runs on noq's rustls crypto, as the configs of
    /// [`client_config`](crate::client_config) do.
    ///
    /// ```no_run
    /// # async fn run(endpoint: noq::Endpoint) -> Result<(), Box<dyn std::error::Error>> {
    /// use moq_transport_noq::Transport;
    ///
    /// while let Some(incoming) = endpoint.accept().await {
    ///     let transport = Transport::new(incoming.await?)?;
    ///     let request = moq_net::Server::new()
    ///         .handshake(moq_net::clock::Instant::now(), transport)
    ///         .await?;
    ///     # drop(request);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::UnsupportedAlpn`] if the connection negotiated none
    /// of [`alpns`](crate::alpns).
    pub fn new(connection: Connection) -> Result<Self, Error> {
        let alpn = negotiated_alpn(&connection);
        let peer = peer(&connection);
        if !moq_net::ALPNS.contains(&alpn.as_str()) {
            warn!(%alpn, ?peer, "unsupported ALPN");
            return Err(e!(Error::UnsupportedAlpn { alpn }));
        }
        debug!(%alpn, ?peer, side = ?connection.side(), "MoQ transport opened");
        Ok(Self {
            connection,
            alpn,
            accept_uni: OpSlot::default(),
            accept_bi: OpSlot::default(),
            open_uni: OpSlot::default(),
            open_bi: OpSlot::default(),
            recv_datagram: OpSlot::default(),
            router: None,
            closed: OpSlot::default(),
            wire: Wire::new(),
        })
    }

    /// Dials `addr` with the endpoint's default client config.
    ///
    /// noq offers the ALPNs of the client config, so set one from
    /// [`client_config`](crate::client_config) first. `server_name` is the name
    /// the server's certificate must carry. Dropping the future abandons the
    /// dial.
    ///
    /// ```no_run
    /// # async fn run(roots: noq::rustls::RootCertStore, addr: std::net::SocketAddr) -> Result<(), Box<dyn std::error::Error>> {
    /// use moq_transport_noq::Transport;
    ///
    /// let endpoint = noq::Endpoint::client("[::]:0".parse()?)?;
    /// endpoint.set_default_client_config(moq_transport_noq::client_config(roots)?);
    /// let transport = Transport::connect(&endpoint, addr, "relay.example.com").await?;
    /// let (session, driver) = moq_net::Client::new()
    ///     .connect(moq_net::clock::Instant::now(), transport)
    ///     .await?;
    /// # drop((session, driver));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Connect`] if the dial fails, or with
    /// [`Error::UnsupportedAlpn`] if the peer negotiates no MoQ ALPN.
    pub async fn connect(
        endpoint: &Endpoint,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<Self, Error> {
        let connecting = endpoint
            .connect(addr, server_name)
            .map_err(Error::connect)?;
        Self::new(connecting.await.map_err(Error::connect)?)
    }

    /// Dials `addr` with the client `config` instead of the endpoint's default.
    ///
    /// # Errors
    ///
    /// Fails as [`connect`](Self::connect) does.
    pub async fn connect_with(
        endpoint: &Endpoint,
        config: ClientConfig,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<Self, Error> {
        let connecting = endpoint
            .connect_with(config, addr, server_name)
            .map_err(Error::connect)?;
        Self::new(connecting.await.map_err(Error::connect)?)
    }

    /// Returns the noq connection the transport runs over.
    ///
    /// Clone it to keep the connection past the hand-over to moq-net.
    #[must_use]
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Keeps the datagrams `is_app` picks from moq-net and returns their reader.
    ///
    /// moq-net drops the datagrams it cannot parse, so an application that
    /// sends its own on the connection reads them here. Call it once, since the
    /// readers of two calls would take each other's datagrams.
    ///
    /// ```no_run
    /// # fn run(transport: moq_transport_noq::Transport) {
    /// // moq-lite's datagrams start with type 0, so a first byte of 0x21 is free.
    /// let (transport, results) =
    ///     transport.with_app_datagrams(|datagram| datagram.first() == Some(&0x21));
    /// # drop((transport, results));
    /// # }
    /// ```
    #[must_use]
    pub fn with_app_datagrams(
        mut self,
        is_app: impl Fn(&[u8]) -> bool + Send + Sync + 'static,
    ) -> (Self, AppDatagrams) {
        let router = Arc::new(Router::new(self.connection.clone(), Box::new(is_app)));
        self.router = Some(router.clone());
        (self, AppDatagrams::new(router))
    }

    /// Starts an operation on a clone of the connection.
    fn start<T, F>(&self, op: fn(Connection) -> F) -> impl FnOnce() -> OpFuture<T> + '_
    where
        F: Future<Output = T> + Send + 'static,
    {
        move || Box::pin(op(self.connection.clone()))
    }
}

impl fmt::Debug for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transport")
            .field("peer", &peer(&self.connection))
            .field("alpn", &self.alpn)
            .finish_non_exhaustive()
    }
}

impl poll::Session for Transport {
    type SendStream = SendStream;
    type RecvStream = poll::Buffered<RecvStream>;
    type Error = TransportError;

    fn poll_accept_uni(&self, waiter: &Waiter) -> Poll<Result<Self::RecvStream, TransportError>> {
        let start = self.start(|conn| async move { conn.accept_uni().await });
        poll_op(&self.accept_uni, waiter, start)
            .map_ok(RecvStream::buffered)
            .map_err(Into::into)
    }

    fn poll_accept_bi(&self, waiter: &Waiter) -> Poll<Result<BiStreams<Self>, TransportError>> {
        let start = self.start(|conn| async move { conn.accept_bi().await });
        poll_op(&self.accept_bi, waiter, start)
            .map_ok(|(send, recv)| {
                (
                    SendStream::new(send, SendOptions::default()),
                    RecvStream::buffered(recv),
                )
            })
            .map_err(Into::into)
    }

    fn poll_open_uni(
        &self,
        waiter: &Waiter,
        options: SendOptions<'_, SendGroup>,
    ) -> Poll<Result<SendStream, TransportError>> {
        let start = self.start(|conn| async move { conn.open_uni().await });
        poll_op(&self.open_uni, waiter, start)
            .map_ok(|send| SendStream::new(send, options))
            .map_err(Into::into)
    }

    fn poll_open_bi(
        &self,
        waiter: &Waiter,
        options: SendOptions<'_, SendGroup>,
    ) -> Poll<Result<BiStreams<Self>, TransportError>> {
        let start = self.start(|conn| async move { conn.open_bi().await });
        poll_op(&self.open_bi, waiter, start)
            .map_ok(|(send, recv)| (SendStream::new(send, options), RecvStream::buffered(recv)))
            .map_err(Into::into)
    }

    fn send_group(&self, priority: i64) -> Option<SendGroup> {
        Some(SendGroup::new(priority))
    }

    /// Sends `payload`, ignoring `options`: noq queues datagrams apart from
    /// streams and cannot rank one against the other.
    fn send_datagram(
        &self,
        payload: Bytes,
        _options: SendOptions<'_, SendGroup>,
    ) -> Result<(), TransportError> {
        self.connection.send_datagram(payload).map_err(Into::into)
    }

    fn poll_recv_datagram(&self, waiter: &Waiter) -> Poll<Result<Bytes, TransportError>> {
        if let Some(router) = &self.router {
            return router
                .poll_recv(Reader::Moq, &mut waiter.context())
                .map_err(Into::into);
        }
        let start = self.start(|conn| async move { conn.read_datagram().await });
        poll_op(&self.recv_datagram, waiter, start).map_err(Into::into)
    }

    fn max_datagram_size(&self) -> usize {
        self.connection.max_datagram_size().unwrap_or(0)
    }

    fn protocol(&self) -> Option<&str> {
        Some(&self.alpn)
    }

    fn address(&self) -> Address {
        Address::Setup
    }

    /// Closes the connection, unless it is closed already.
    ///
    /// A close replaces how a closed connection ended, the peer's code and
    /// reason included, for every other holder of the connection.
    fn close(&self, code: u32, reason: &str) {
        if self.connection.close_reason().is_some() {
            return;
        }
        debug!(
            peer = ?peer(&self.connection),
            code,
            reason,
            "closing the connection"
        );
        self.connection.close(code.into(), reason.as_bytes());
    }

    fn poll_closed(&self, waiter: &Waiter) -> Poll<TransportError> {
        let start = self.start(|conn| async move { conn.closed().await });
        poll_op(&self.closed, waiter, start).map(Into::into)
    }

    fn metrics(&self) -> impl moq_net::transport::Metrics {
        let stats = self.connection.stats();
        // moq-net reads the wire right after the metrics.
        self.wire.set_sent_bytes(stats.udp_tx.bytes);
        self.wire.set_received_bytes(stats.udp_rx.bytes);
        self.wire.set_lost_bytes(stats.lost_bytes);
        let path = self.connection.path_stats(PathId::ZERO);
        Metrics { stats, path }
    }

    fn wire(&self) -> Option<Wire> {
        Some(self.wire.clone())
    }
}

/// Returns the ALPN `connection` negotiated, empty if it negotiated none.
fn negotiated_alpn(connection: &Connection) -> String {
    connection
        .handshake_data()
        .and_then(|data| data.downcast::<HandshakeData>().ok())
        .and_then(|data| data.protocol)
        .map(|alpn| String::from_utf8_lossy(&alpn).into_owned())
        .unwrap_or_default()
}

/// Returns the peer's address on `connection`'s first path, for logs.
fn peer(connection: &Connection) -> Option<SocketAddr> {
    connection.path(PathId::ZERO)?.remote_address().ok()
}

/// A connection's statistics and one path's, as moq-net reads them.
#[derive(Debug, Clone)]
pub struct Metrics {
    stats: ConnectionStats,
    path: Option<PathStats>,
}

impl Metrics {
    /// Returns the metrics of a connection's `stats` and its `path`'s.
    #[must_use]
    pub fn new(stats: ConnectionStats, path: Option<PathStats>) -> Self {
        Self { stats, path }
    }
}

impl moq_net::transport::Metrics for Metrics {
    fn bytes_lost(&self) -> Option<u64> {
        Some(self.stats.lost_bytes)
    }

    fn packets_sent(&self) -> Option<u64> {
        Some(self.stats.udp_tx.datagrams)
    }

    fn packets_received(&self) -> Option<u64> {
        Some(self.stats.udp_rx.datagrams)
    }

    fn packets_lost(&self) -> Option<u64> {
        Some(self.stats.lost_packets)
    }

    fn rtt(&self) -> Option<Duration> {
        self.path.map(|path| path.rtt)
    }

    /// Returns the congestion window over the round trip of the path.
    fn estimated_send_rate(&self) -> Option<moq_net::bandwidth::Rate> {
        let path = self.path?;
        let rtt = path.rtt.as_secs_f64();
        (path.cwnd > 0 && rtt > 0.0)
            .then(|| moq_net::bandwidth::Rate::from_bps((path.cwnd as f64 * 8.0 / rtt) as u64))
    }
}

/// A stored operation future.
pub(crate) type OpFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// An operation in flight, shared by every task polling it, or `None` when idle.
pub(crate) type OpSlot<T> = Bridge<Option<OpFuture<T>>>;

/// Polls the operation in `slot`, starting it if the slot is idle.
///
/// The poll that sees the operation resolve takes its output and clears the
/// slot, so a stream it yields is never lost.
pub(crate) fn poll_op<T>(
    slot: &OpSlot<T>,
    waiter: &Waiter,
    start: impl FnOnce() -> OpFuture<T>,
) -> Poll<T> {
    slot.poll(waiter, |slot, cx| {
        let op = slot.get_or_insert_with(start);
        let output = ready!(op.as_mut().poll(cx));
        *slot = None;
        Poll::Ready(output)
    })
}

// The tests serve with `server_config`, which needs ring or aws-lc-rs.
#[cfg(all(test, any(feature = "crypto-ring", feature = "crypto-aws-lc-rs")))]
pub(crate) mod tests {
    use std::{
        net::{Ipv4Addr, SocketAddr},
        sync::Arc,
    };

    use moq_net::{
        origin,
        transport::{
            CloseKind, Error as _,
            poll::{RecvStream as _, SendStream as _, Session as _},
        },
    };
    use noq::{TransportConfig, rustls::RootCertStore};

    use super::*;
    use crate::{ALPN, config};

    pub(crate) const TIMEOUT: Duration = Duration::from_secs(10);

    /// The name the server's certificate carries and the client dials.
    const SERVER_NAME: &str = "localhost";

    /// A loopback address with a port the OS picks.
    const LOOPBACK: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

    /// Returns a server endpoint that accepts `alpns` with a fresh self-signed
    /// certificate, and a client config that trusts it and offers `client_alpns`.
    fn configs(
        client_alpns: &[&[u8]],
        server_alpns: &[&[u8]],
        transport: Option<&Arc<TransportConfig>>,
    ) -> (noq::ClientConfig, noq::ServerConfig) {
        let certified =
            rcgen::generate_simple_self_signed([SERVER_NAME.to_owned()]).expect("a certificate");
        let cert = certified.cert.der().clone();
        let key =
            rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
        let mut roots = RootCertStore::empty();
        roots.add(cert.clone()).expect("a root");
        let mut client = config::client_config_with_alpns(Arc::new(roots), client_alpns)
            .expect("a client config");
        let mut server = config::server_config_with_alpns(vec![cert], key.into(), server_alpns)
            .expect("a server config");
        if let Some(transport) = transport {
            client.transport_config(transport.clone());
            server.transport_config(transport.clone());
        }
        (client, server)
    }

    /// Returns a client endpoint and a server endpoint on loopback.
    fn endpoints(server: noq::ServerConfig) -> [Endpoint; 2] {
        let client = Endpoint::client(LOOPBACK).expect("bind client");
        let server = Endpoint::server(server, LOOPBACK).expect("bind server");
        [client, server]
    }

    /// Returns the address `endpoint` listens on.
    fn addr(endpoint: &Endpoint) -> SocketAddr {
        endpoint.local_addr().expect("bound")
    }

    /// Returns a dialed and an accepted transport, and the endpoints that drive them.
    ///
    /// The client offers `client_alpns` and the server speaks only
    /// `server_alpns`. With `transport` both ends use that QUIC transport config.
    async fn pair_with(
        client_alpns: &[&[u8]],
        server_alpns: &[&[u8]],
        transport: Option<TransportConfig>,
    ) -> (Transport, Transport, [Endpoint; 2]) {
        let transport = transport.map(Arc::new);
        let (client_config, server_config) =
            configs(client_alpns, server_alpns, transport.as_ref());
        let [client, server] = endpoints(server_config);
        client.set_default_client_config(client_config);
        let incoming = async {
            let connection = server
                .accept()
                .await
                .expect("an incoming connection")
                .await
                .expect("handshake");
            Transport::new(connection).expect("a MoQ ALPN")
        };
        let outgoing = Transport::connect(&client, addr(&server), SERVER_NAME);
        let (dialed, accepted) =
            tokio::time::timeout(TIMEOUT, async { tokio::join!(outgoing, incoming) })
                .await
                .expect("connect in time");
        (dialed.expect("dial"), accepted, [client, server])
    }

    /// Returns a dialed and an accepted transport, the client offering
    /// [`dial_alpns`](crate::dial_alpns) and the server every MoQ ALPN.
    pub(crate) async fn pair() -> (Transport, Transport, [Endpoint; 2]) {
        pair_with(&crate::dial_alpns(), &crate::alpns(), None).await
    }

    /// Returns a pair like [`pair`] whose endpoints use `transport`.
    pub(crate) async fn pair_with_config(
        transport: TransportConfig,
    ) -> (Transport, Transport, [Endpoint; 2]) {
        pair_with(&crate::dial_alpns(), &crate::alpns(), Some(transport)).await
    }

    /// Runs `fut` to completion, failing the test after [`TIMEOUT`].
    async fn timely<F: Future>(what: &str, fut: F) -> F::Output {
        tokio::time::timeout(TIMEOUT, fut)
            .await
            .unwrap_or_else(|_| panic!("{what} timed out"))
    }

    /// Reads `recv` to its end.
    async fn read_to_end(recv: &mut poll::Buffered<RecvStream>) -> Result<Vec<u8>, TransportError> {
        let mut bytes = Vec::new();
        while let Some(chunk) = recv.read_chunk(usize::MAX).await? {
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    /// Opens a unidirectional stream and sends `payload` on it, so the peer can accept it.
    async fn open_with(transport: &Transport, payload: &'static [u8]) -> SendStream {
        let mut send = transport
            .open_uni(SendOptions::default())
            .await
            .expect("open uni");
        send.write_chunk(Bytes::from_static(payload))
            .await
            .expect("write");
        send
    }

    #[tokio::test]
    async fn a_server_accepts_moq_lite_07() {
        let newest = moq_net::ALPNS[0].as_bytes();
        let (client, server, _endpoints) = pair_with(&[newest], &crate::alpns(), None).await;
        assert_eq!(client.protocol(), Some(moq_net::ALPNS[0]));
        assert_eq!(server.protocol(), client.protocol());
    }

    #[tokio::test]
    async fn dial_negotiates_the_dial_alpn() {
        let (client, server, _endpoints) = pair().await;
        assert_eq!(client.protocol(), std::str::from_utf8(ALPN).ok());
        assert_eq!(server.protocol(), client.protocol());
        assert_eq!(client.address(), Address::Setup);
    }

    #[tokio::test]
    async fn dial_reaches_a_peer_on_an_older_alpn() {
        let previous = b"moq-lite-05".as_slice();
        assert!(crate::dial_alpns().contains(&previous));
        let (client, server, _endpoints) = pair_with(&crate::dial_alpns(), &[previous], None).await;
        assert_eq!(client.protocol(), Some("moq-lite-05"));
        assert_eq!(server.protocol(), client.protocol());
    }

    #[tokio::test]
    async fn transports_refuse_a_foreign_alpn() {
        let other = b"other".as_slice();
        let (client_config, server_config) = configs(&[other], &[other], None);
        let [client, server] = endpoints(server_config);
        let incoming = async {
            server
                .accept()
                .await
                .expect("incoming")
                .await
                .expect("handshake")
        };
        let (dialed, accepted) = timely("connect", async {
            tokio::join!(
                Transport::connect_with(&client, client_config, addr(&server), SERVER_NAME),
                incoming
            )
        })
        .await;
        assert!(matches!(
            dialed,
            Err(Error::UnsupportedAlpn { alpn, .. }) if alpn == "other"
        ));
        assert!(matches!(
            Transport::new(accepted),
            Err(Error::UnsupportedAlpn { alpn, .. }) if alpn == "other"
        ));
    }

    #[tokio::test]
    async fn a_dial_to_a_server_without_moq_fails() {
        let (client_config, server_config) = configs(&crate::dial_alpns(), &[b"other"], None);
        let [client, server] = endpoints(server_config);
        let incoming = async { server.accept().await.expect("incoming").await };
        let (dialed, accepted) = timely("connect", async {
            tokio::join!(
                Transport::connect_with(&client, client_config, addr(&server), SERVER_NAME),
                incoming
            )
        })
        .await;
        assert!(matches!(dialed, Err(Error::Connect { .. })), "{dialed:?}");
        assert!(accepted.is_err(), "the server refuses the handshake");
    }

    #[tokio::test]
    async fn uni_stream_carries_bytes_and_fin() {
        let (client, server, _endpoints) = pair().await;
        let mut send = open_with(&client, b"hello ").await;
        send.write_chunk(Bytes::from_static(b"world"))
            .await
            .expect("write");
        send.finish().expect("finish");
        let mut recv = timely("accept", server.accept_uni()).await.expect("accept");
        let bytes = timely("read", read_to_end(&mut recv)).await.expect("read");
        assert_eq!(bytes, b"hello world");
        timely("acknowledgement", send.closed())
            .await
            .expect("acknowledged");
    }

    #[tokio::test]
    async fn bi_stream_carries_both_directions() {
        let (client, server, _endpoints) = pair().await;
        let (mut send, mut recv) = client
            .open_bi(SendOptions::default())
            .await
            .expect("open bi");
        send.write_chunk(Bytes::from_static(b"ping"))
            .await
            .expect("write");
        send.finish().expect("finish");
        let (mut reply, mut request) = timely("accept", server.accept_bi()).await.expect("accept");
        assert_eq!(
            timely("read", read_to_end(&mut request))
                .await
                .expect("read"),
            b"ping"
        );
        reply
            .write_chunk(Bytes::from_static(b"pong"))
            .await
            .expect("write");
        reply.finish().expect("finish");
        assert_eq!(
            timely("read", read_to_end(&mut recv)).await.expect("read"),
            b"pong"
        );
    }

    #[tokio::test]
    async fn open_bi_waits_for_credit_and_opens() {
        let (client, _server, _endpoints) = pair().await;
        let opened = kio::wait(|waiter| client.poll_open_bi(waiter, SendOptions::default()));
        timely("open", opened).await.expect("open");
    }

    #[tokio::test]
    async fn a_datagram_arrives() {
        let (client, server, _endpoints) = pair().await;
        assert!(client.max_datagram_size() > 0);
        client
            .send_datagram(Bytes::from_static(b"tick"), SendOptions::default())
            .expect("send");
        let datagram = timely("datagram", server.recv_datagram())
            .await
            .expect("receive");
        assert_eq!(datagram, Bytes::from_static(b"tick"));
    }

    /// Returns a transport pair whose server keeps datagrams starting with
    /// `0x21` from moq-net, and the reader of those.
    async fn pair_with_app_datagrams() -> (Transport, Transport, AppDatagrams, [Endpoint; 2]) {
        let (client, server, endpoints) = pair().await;
        let (server, app) = server.with_app_datagrams(|datagram| datagram.first() == Some(&0x21));
        (client, server, app, endpoints)
    }

    /// Sends each of `payloads` as a datagram from `transport`.
    fn send_datagrams(transport: &Transport, payloads: &[&'static [u8]]) {
        for payload in payloads {
            transport
                .send_datagram(Bytes::from_static(payload), SendOptions::default())
                .expect("send");
        }
    }

    #[tokio::test]
    async fn app_datagrams_skip_moq_net() {
        let (client, server, app, _endpoints) = pair_with_app_datagrams().await;
        send_datagrams(&client, &[b"\x00moq", b"\x21app"]);
        let datagram = timely("app datagram", app.recv()).await.expect("receive");
        assert_eq!(datagram, Bytes::from_static(b"\x21app"));
        let datagram = timely("moq datagram", server.recv_datagram())
            .await
            .expect("receive");
        assert_eq!(datagram, Bytes::from_static(b"\x00moq"));
    }

    #[tokio::test]
    async fn moq_net_skips_app_datagrams() {
        let (client, server, app, _endpoints) = pair_with_app_datagrams().await;
        send_datagrams(&client, &[b"\x21app", b"\x00moq"]);
        let datagram = timely("moq datagram", server.recv_datagram())
            .await
            .expect("receive");
        assert_eq!(datagram, Bytes::from_static(b"\x00moq"));
        let datagram = timely("app datagram", app.recv()).await.expect("receive");
        assert_eq!(datagram, Bytes::from_static(b"\x21app"));
    }

    #[tokio::test]
    async fn a_queued_app_datagram_wakes_the_app() {
        let (client, server, app, _endpoints) = pair_with_app_datagrams().await;
        let app_read = tokio::spawn(async move { app.recv().await });
        tokio::task::yield_now().await;
        send_datagrams(&client, &[b"\x21app", b"\x00moq"]);
        let datagram = timely("moq datagram", server.recv_datagram())
            .await
            .expect("receive");
        assert_eq!(datagram, Bytes::from_static(b"\x00moq"));
        let datagram = timely("app datagram", app_read)
            .await
            .expect("join")
            .expect("receive");
        assert_eq!(datagram, Bytes::from_static(b"\x21app"));
    }

    #[tokio::test]
    async fn a_close_code_reaches_the_peer() {
        let (client, server, _endpoints) = pair().await;
        client.close(42, "bye");
        let remote = timely("remote close", server.closed()).await;
        assert_eq!(remote.session_error(), Some((42, "bye".to_owned())));
        let local = timely("local close", client.closed()).await;
        assert_eq!(local.close_kind(), CloseKind::Closed);
        assert_eq!(local.session_error(), None);
    }

    #[tokio::test]
    async fn a_close_after_the_peers_keeps_the_peers_reason() {
        let (client, server, _endpoints) = pair().await;
        client.close(42, "bye");
        timely("remote close", server.closed()).await;
        server.close(7, "late");
        let reason = server.connection().close_reason();
        assert!(
            matches!(&reason, Some(noq::ConnectionError::ApplicationClosed(close)) if close.reason == "bye"),
            "{reason:?}"
        );
    }

    #[tokio::test]
    async fn a_stop_code_reaches_the_writer() {
        let (client, server, _endpoints) = pair().await;
        let send = open_with(&client, b"unwanted").await;
        let mut recv = timely("accept", server.accept_uni()).await.expect("accept");
        recv.stop(7);
        let err = timely("stop", send.closed()).await.expect_err("stopped");
        assert_eq!(err.stream_error(), Some(7));
    }

    #[tokio::test]
    async fn a_reset_code_reaches_the_reader() {
        let (client, server, _endpoints) = pair().await;
        let mut send = open_with(&client, b"partial").await;
        let mut recv = timely("accept", server.accept_uni()).await.expect("accept");
        send.reset(9);
        let err = timely("read", read_to_end(&mut recv))
            .await
            .expect_err("reset");
        assert_eq!(err.stream_error(), Some(9));
    }

    #[tokio::test]
    async fn dropping_an_unfinished_stream_resets_it() {
        let (client, server, _endpoints) = pair().await;
        let send = open_with(&client, b"cut off").await;
        let mut recv = timely("accept", server.accept_uni()).await.expect("accept");
        drop(send);
        let err = timely("read", read_to_end(&mut recv))
            .await
            .expect_err("reset");
        assert_eq!(err.stream_error(), Some(0));
    }

    #[tokio::test]
    async fn metrics_fill_the_wire_counters() {
        let (client, server, _endpoints) = pair().await;
        let mut send = open_with(&client, &[7; 4096]).await;
        send.finish().expect("finish");
        let mut recv = timely("accept", server.accept_uni()).await.expect("accept");
        timely("read", read_to_end(&mut recv)).await.expect("read");
        let metrics = client.metrics();
        let wire = client.wire().expect("a wire");
        assert!(wire.sent_bytes() >= 4096, "{}", wire.sent_bytes());
        assert!(wire.received_bytes() > 0);
        assert!(moq_net::transport::Metrics::packets_sent(&metrics).is_some_and(|sent| sent > 0));
        assert!(moq_net::transport::Metrics::rtt(&metrics).is_some());
        assert!(client.probe().is_none());
        assert!(client.receive_window().is_none());
    }

    /// Completes a MoQ handshake: the client over `client`, the server over `server`.
    ///
    /// Returns the client's session and the handshake the server saw before
    /// admitting the session.
    async fn handshake(
        client: Transport,
        server: Transport,
        client_builder: moq_net::Client,
        server_builder: moq_net::Server,
    ) -> (moq_net::Session, moq_net::server::Handshake) {
        let now = moq_net::clock::Instant::now();
        // The client's driver writes the SETUP the server waits for, so it runs
        // alongside the accept.
        let connect = async {
            let (session, driver) = client_builder.connect(now, client).await.expect("connect");
            tokio::spawn(moq_net::clock::run(driver));
            session
        };
        let accept = async {
            server_builder
                .handshake(now, server)
                .await
                .expect("accept request")
        };
        timely("handshake", async { tokio::join!(connect, accept) }).await
    }

    /// Admits the session behind `request` and runs its driver.
    async fn admit(request: moq_net::server::Handshake) -> moq_net::Session {
        let (session, driver) = timely("admit", request.ok()).await.expect("admit");
        tokio::spawn(moq_net::clock::run(driver));
        session
    }

    #[tokio::test]
    async fn the_setup_carries_the_request_path() {
        let (client, server, _endpoints) = pair().await;
        let url = url::Url::parse("moqt://noq/room?jwt=abc").expect("url");
        let (_session, request) = handshake(
            client,
            server,
            moq_net::Client::new().with_url(url),
            moq_net::Server::new(),
        )
        .await;
        assert_eq!(request.path(), "/room?jwt=abc");
        let _session = admit(request).await;
    }

    /// The side that accepted the connection runs the MoQ client.
    #[tokio::test]
    async fn the_handshake_runs_either_way() {
        let (dialed, accepted, _endpoints) = pair().await;
        let (_session, request) = handshake(
            accepted,
            dialed,
            moq_net::Client::new(),
            moq_net::Server::new(),
        )
        .await;
        let _session = admit(request).await;
    }

    #[tokio::test]
    async fn the_setup_carries_the_token() {
        let (client, server, _endpoints) = pair_with(&[b"moqt-22"], &[b"moqt-22"], None).await;
        assert_eq!(client.protocol(), Some("moqt-22"));
        let token = moq_net::setup::Token {
            kind: moq_net::setup::Token::OUT_OF_BAND,
            value: b"letmein".to_vec(),
        };
        let builder = moq_net::Client::new().with_token(token.clone());
        let (_session, request) = handshake(client, server, builder, moq_net::Server::new()).await;
        assert_eq!(request.token(), Some(&token));
    }

    /// Returns an origin and runs its driver until the test ends.
    fn spawn_origin() -> origin::Producer {
        let (origin, driver) = origin::Producer::new(origin::Config::default());
        tokio::spawn(moq_net::clock::run(driver));
        origin
    }

    #[tokio::test]
    async fn a_published_frame_reaches_the_subscriber() {
        let (client, server, _endpoints) = pair().await;
        let publish = spawn_origin();
        let route = publish
            .route("bcast", origin::RouteOptions::default())
            .expect("a route");
        let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
        let track = route
            .broadcast()
            .create_track("data", info)
            .expect("a track");
        let group = track
            .append_group(moq_net::frame::Frame::new(
                moq_net::Timestamp::ZERO,
                b"over noq".as_slice(),
            ))
            .expect("a group");
        group.finish().expect("finish");

        let subscribe = spawn_origin();
        let (_client_session, request) = handshake(
            client,
            server,
            moq_net::Client::new().with_publisher(publish.consume()),
            moq_net::Server::new().with_subscriber(subscribe.clone()),
        )
        .await;
        let _server_session = admit(request).await;

        let consumer = subscribe.consume();
        let broadcast = timely("announce", async {
            consumer
                .follow("bcast", None)
                .expect("a valid path")
                .available()
                .await
                .expect("available")
                .expect("a broadcast")
        })
        .await;
        let mut subscriber = timely(
            "subscribe",
            broadcast.track("data").expect("a track").subscribe(None),
        )
        .await
        .expect("subscribe");
        let mut group = timely("group", subscriber.recv_group())
            .await
            .expect("group")
            .expect("an open track");
        let frame = timely("frame", group.read_frame())
            .await
            .expect("frame")
            .expect("an open group");
        assert_eq!(frame.payload, Bytes::from_static(b"over noq"));
    }
}
