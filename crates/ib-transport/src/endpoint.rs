use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use ib_protocol::{PenBatch, decode, encode};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::pki_types::CertificateDer;

use crate::framing::Control;
use crate::stream::{RecvHalf, SendHalf};
use crate::tcp::{TcpAcceptor, TcpSession};
use crate::tls::{AnyClientCert, PinnedServer, provider};
use crate::{Fingerprint, Identity, TransportError};

/// ALPN protocol id; bumped with the protocol's major version.
pub const ALPN: &[u8] = b"inkbridge/0";

/// Ports tried when any port will do but the one the OS gave can't be
/// used.
const BIND_ATTEMPTS: usize = 8;

/// Binds a UDP socket. IPv6 sockets are made **dual-stack** explicitly:
/// Windows defaults to IPv6-only (unlike Linux), which would make a host
/// bound to `[::]` unreachable for IPv4 tablets and a client unable to reach
/// IPv4 hosts.
fn bind_udp(addr: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    #[cfg(target_vendor = "apple")]
    if addr.is_ipv6() && addr.ip().is_unspecified() {
        return bind_dual_stack(addr);
    }
    bind_udp_as_is(addr)
}

/// Binds a dual-stack socket on a port no IPv4 socket holds. Apple's
/// kernels don't check: a dual-stack socket bound to port 0 can get a port
/// an IPv4 socket holds, and one may bind a port held on `0.0.0.0`. IPv4
/// datagrams to that port then reach the IPv4 socket, never this one: a
/// host that IPv4 tablets can't reach, or a client that never hears the
/// host (its handshake times out). So the port is taken over IPv4 first,
/// where the kernel does check, and then bound dual-stack.
#[cfg(target_vendor = "apple")]
fn bind_dual_stack(addr: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    let mut taken = None;
    for _ in 0..BIND_ATTEMPTS {
        let ipv4 = SocketAddr::new(std::net::Ipv4Addr::UNSPECIFIED.into(), addr.port());
        // Held until the dual-stack bind is done: dropped earlier, another
        // IPv4 socket could get the port in between.
        let reserved = bind_udp_as_is(ipv4)?;
        let port = reserved.local_addr()?.port();
        let bound = bind_udp_as_is(SocketAddr::new(addr.ip(), port));
        drop(reserved);
        match bound {
            // Taken in between, over IPv6: try another.
            Err(e) if addr.port() == 0 && e.kind() == std::io::ErrorKind::AddrInUse => {
                taken = Some(e);
            }
            bound => return bound,
        }
    }
    Err(taken.unwrap_or_else(|| std::io::ErrorKind::AddrInUse.into()))
}

fn bind_udp_as_is(addr: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        socket.set_only_v6(false)?;
    }
    socket.bind(&addr.into())?;
    Ok(socket.into())
}

/// Binds UDP on `addr` and, with `bind_tcp`, TCP on the same port. A
/// port the OS chose (`addr` has port 0) whose TCP side is taken is given
/// up for another, so the fallback listens wherever QUIC does. Taken also
/// means reserved: Windows keeps ranges of TCP ports for Hyper-V and NAT,
/// free for UDP, and refuses them with "access denied". A port asked for
/// is kept: without TCP if TCP can't have it.
fn bind_both<T>(
    addr: SocketAddr,
    mut bind_tcp: impl FnMut(SocketAddr) -> Result<T, TransportError>,
) -> Result<(std::net::UdpSocket, Option<T>), TransportError> {
    // Held until the end, so the OS doesn't hand out a port given up again.
    let mut given_up = Vec::new();
    loop {
        let udp = bind_udp(addr)?;
        let port = udp.local_addr()?.port();
        match bind_tcp(SocketAddr::new(addr.ip(), port)) {
            Ok(tcp) => return Ok((udp, Some(tcp))),
            Err(TransportError::Io(e))
                if addr.port() == 0
                    && matches!(
                        e.kind(),
                        std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                    )
                    && given_up.len() + 1 < BIND_ATTEMPTS =>
            {
                tracing::debug!("TCP port {port} unavailable ({e}), trying another port");
                given_up.push(udp);
            }
            Err(e) => {
                tracing::warn!("TCP fallback unavailable on port {port}: {e}");
                return Ok((udp, None));
            }
        }
    }
}

/// Stream bytes that may be buffered or in flight, unacknowledged: about
/// 40 ms of video at the highest bitrate.
const SEND_WINDOW: u64 = 128 * 1024;

/// QUIC settings tuned for an interactive LAN/USB link.
fn transport_config() -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    // Detect a vanished tablet quickly so the pen gets released promptly.
    t.max_idle_timeout(Some(
        quinn::IdleTimeout::try_from(Duration::from_secs(5)).expect("valid timeout"),
    ));
    t.keep_alive_interval(Some(Duration::from_millis(1000)));
    // Don't let stream data pile up unsent when the link stalls: quinn's
    // default takes 10 MB (seconds of video) without the sender noticing.
    // With a small window the video writer blocks instead, and the pipeline
    // skips frames rather than delivering old ones late.
    t.send_window(SEND_WINDOW);
    // Small datagram buffers: stale pen samples are worse than lost ones.
    t.datagram_receive_buffer_size(Some(64 * 1024));
    t.datagram_send_buffer_size(64 * 1024);
    Arc::new(t)
}

fn tls_server_config(
    identity: &Identity,
    verifier: Arc<dyn rustls::server::danger::ClientCertVerifier>,
) -> Result<rustls::ServerConfig, TransportError> {
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(identity.cert_chain(), identity.private_key())?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    Ok(tls)
}

fn server_config(
    identity: &Identity,
    verifier: Arc<dyn rustls::server::danger::ClientCertVerifier>,
) -> Result<quinn::ServerConfig, TransportError> {
    let tls = tls_server_config(identity, verifier)?;
    let quic = QuicServerConfig::try_from(tls)
        .map_err(|e| TransportError::Tls(rustls::Error::General(e.to_string())))?;
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(quic));
    cfg.transport_config(transport_config());
    Ok(cfg)
}

fn tls_client_config(
    identity: &Identity,
    peers: Vec<Fingerprint>,
) -> Result<rustls::ClientConfig, TransportError> {
    tls_client_config_for(identity, peers, false)
}

fn tls_client_config_for(
    identity: &Identity,
    peers: Vec<Fingerprint>,
    any: bool,
) -> Result<rustls::ClientConfig, TransportError> {
    let p = provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(p.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedServer {
            expected: peers,
            any,
            provider: p,
        }))
        .with_client_auth_cert(identity.cert_chain(), identity.private_key())?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    Ok(tls)
}

fn client_config(
    identity: &Identity,
    peers: Vec<Fingerprint>,
) -> Result<quinn::ClientConfig, TransportError> {
    quic_client_config(tls_client_config(identity, peers)?)
}

fn quic_client_config(tls: rustls::ClientConfig) -> Result<quinn::ClientConfig, TransportError> {
    let quic = QuicClientConfig::try_from(tls)
        .map_err(|e| TransportError::Tls(rustls::Error::General(e.to_string())))?;
    let mut cfg = quinn::ClientConfig::new(Arc::new(quic));
    cfg.transport_config(transport_config());
    Ok(cfg)
}

/// Host side: listens for tablets, over QUIC and, on the same port number,
/// over TLS/TCP (the fallback).
#[derive(Debug)]
pub struct HostEndpoint {
    endpoint: quinn::Endpoint,
    tcp: Option<TcpAcceptor>,
    identity: Identity,
}

impl HostEndpoint {
    /// Binds QUIC on `addr`, and TCP on the same port if it is free (the
    /// host works without the fallback otherwise). On port 0, a port is
    /// found that is free for both.
    pub fn bind(identity: &Identity, addr: SocketAddr) -> Result<Self, TransportError> {
        let verifier = Arc::new(AnyClientCert {
            provider: provider(),
        });
        let cfg = server_config(identity, verifier.clone())?;
        let tls = Arc::new(tls_server_config(identity, verifier)?);
        let (udp, tcp) = bind_both(addr, |at| TcpAcceptor::bind(at, tls.clone()))?;
        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(cfg),
            udp,
            Arc::new(quinn::TokioRuntime),
        )?;
        Ok(Self {
            endpoint,
            tcp,
            identity: identity.clone(),
        })
    }

    /// The TCP fallback's address, if it is listening.
    pub fn tcp_addr(&self) -> Option<SocketAddr> {
        self.tcp.as_ref().map(TcpAcceptor::local_addr)
    }

    /// Why a TCP connection from `remote` failed its TLS handshake or
    /// preamble, if it did in the last half minute. Asked once: the answer
    /// is forgotten. For relays into the TCP listener (an iPad's USB
    /// cable), which see only that the connection closed.
    pub fn tcp_handshake_failure(&self, remote: SocketAddr) -> Option<crate::HandshakeFailure> {
        self.tcp.as_ref()?.handshake_failure(remote)
    }

    /// Dials a tablet that listens (USB: the tablet is our gateway, so we
    /// know its address; the network: an address the tablet reported or
    /// its tablet code, ADR-0017). Outgoing connections need no firewall
    /// rule. Only tablets whose fingerprint is in `paired` are accepted.
    pub async fn dial(
        &self,
        addr: SocketAddr,
        paired: Vec<Fingerprint>,
    ) -> Result<Connection, TransportError> {
        self.dial_with(addr, client_config(&self.identity, paired)?)
            .await
    }

    /// Dials a tablet that may not be paired yet: its certificate isn't
    /// checked against a list (its key is still proven). Only while pairing
    /// is open, for a tablet code: the session layer then admits the tablet
    /// by the pairing secret or as a paired tablet, as it admits a tablet
    /// that connects to it.
    pub async fn dial_unpaired(&self, addr: SocketAddr) -> Result<Connection, TransportError> {
        let tls = tls_client_config_for(&self.identity, Vec::new(), true)?;
        self.dial_with(addr, quic_client_config(tls)?).await
    }

    async fn dial_with(
        &self,
        addr: SocketAddr,
        cfg: quinn::ClientConfig,
    ) -> Result<Connection, TransportError> {
        let conn = self.endpoint.connect_with(cfg, addr, "inkbridge")?.await?;
        let peer = peer_fingerprint(&conn)?;
        Ok(Connection::quic(conn, peer))
    }

    pub fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.endpoint.local_addr()?)
    }

    /// Waits for the next tablet, over either transport. Returns `None`
    /// once the endpoint is closed.
    pub async fn accept(&self) -> Option<Result<Connection, TransportError>> {
        let tcp = async {
            match &self.tcp {
                Some(t) => t.accept().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            incoming = self.endpoint.accept() => {
                let incoming = incoming?;
                Some(
                    async move {
                        let conn = incoming.await?;
                        let peer = peer_fingerprint(&conn)?;
                        Ok(Connection::quic(conn, peer))
                    }
                    .await,
                )
            }
            Some((session, peer)) = tcp => Some(Ok(Connection {
                inner: Inner::Tcp(session),
                peer,
            })),
        }
    }

    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"host shutting down");
    }
}

/// How long QUIC may try alone before TCP is tried too. A LAN handshake
/// takes a few milliseconds; where UDP is blocked QUIC never answers.
const QUIC_HEAD_START: Duration = Duration::from_millis(500);

/// Client (tablet) side.
#[derive(Debug)]
pub struct ClientEndpoint {
    endpoint: quinn::Endpoint,
    identity: Identity,
}

impl ClientEndpoint {
    pub fn new(identity: Identity) -> Result<Self, TransportError> {
        let socket = bind_udp((std::net::Ipv6Addr::UNSPECIFIED, 0).into())
            .or_else(|_| bind_udp((std::net::Ipv4Addr::UNSPECIFIED, 0).into()))?;
        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            None,
            socket,
            Arc::new(quinn::TokioRuntime),
        )?;
        Ok(Self { endpoint, identity })
    }

    /// Connects to a host whose certificate must match `host_fp`.
    pub async fn connect(
        &self,
        addr: SocketAddr,
        host_fp: Fingerprint,
    ) -> Result<Connection, TransportError> {
        let cfg = client_config(&self.identity, vec![host_fp])?;
        // The server name is irrelevant (we pin by fingerprint) but must be valid.
        let conn = self.endpoint.connect_with(cfg, addr, "inkbridge")?.await?;
        Ok(Connection::quic(conn, host_fp))
    }

    /// Connects over TLS/TCP only: the fallback, and the only way over
    /// links that carry just TCP (`adb reverse` to `127.0.0.1`).
    pub async fn connect_tcp(
        &self,
        addr: SocketAddr,
        host_fp: Fingerprint,
    ) -> Result<Connection, TransportError> {
        let cfg = Arc::new(tls_client_config(&self.identity, vec![host_fp])?);
        let session = crate::tcp::connect(addr, cfg).await?;
        Ok(Connection {
            inner: Inner::Tcp(session),
            peer: host_fp,
        })
    }

    /// Connects over QUIC, or over TCP if QUIC hasn't succeeded within a
    /// head start (UDP blocked) or failed. The first to succeed is used.
    pub async fn connect_any(
        &self,
        addr: SocketAddr,
        host_fp: Fingerprint,
    ) -> Result<Connection, TransportError> {
        let quic = self.connect(addr, host_fp);
        let tcp = async {
            tokio::time::sleep(QUIC_HEAD_START).await;
            self.connect_tcp(addr, host_fp).await
        };
        tokio::pin!(quic, tcp);
        tokio::select! {
            r = &mut quic => match r {
                Ok(c) => Ok(c),
                // QUIC's error explains more (wrong host, refused) unless TCP works.
                Err(e) => tcp.await.map_err(|_| e),
            },
            r = &mut tcp => match r {
                Ok(c) => Ok(c),
                Err(_) => quic.await,
            },
        }
    }
}

/// Tablet side: waits for a computer to dial in, over the USB tethering
/// link (bound to that interface's address) or the network while the
/// tablet connects (ADR-0017). Accepts only the certificates of the
/// computers it listens for.
pub struct TabletListener {
    endpoint: quinn::Endpoint,
    hosts: Vec<Fingerprint>,
    /// The local addresses connections may arrive at, see [`Self::only_at`].
    local: Option<LocalFilter>,
}

type LocalFilter = Arc<dyn Fn(std::net::IpAddr) -> bool + Send + Sync>;

impl std::fmt::Debug for TabletListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TabletListener")
            .field("endpoint", &self.endpoint)
            .field("hosts", &self.hosts)
            .field("local", &self.local.is_some())
            .finish()
    }
}

/// Handshakes a tablet's listener runs at once: anyone on the network can
/// start one, and a stranger's must not hold up the computer's (ADR-0017).
const LISTENER_HANDSHAKES: usize = 4;

/// Connections a tablet's listener keeps waiting beyond those, and the
/// bytes it keeps for them: a flood costs it little.
const LISTENER_QUEUE: usize = 16;
const LISTENER_QUEUE_BYTES: u64 = 256 * 1024;

impl TabletListener {
    /// Listens on `addr` for any of the computers `hosts`.
    pub fn bind(
        identity: &Identity,
        addr: SocketAddr,
        hosts: impl IntoIterator<Item = Fingerprint>,
    ) -> Result<Self, TransportError> {
        let hosts: Vec<Fingerprint> = hosts.into_iter().collect();
        let verifier = Arc::new(crate::tls::PinnedClient {
            expected: hosts.clone(),
            provider: provider(),
        });
        let mut cfg = server_config(identity, verifier)?;
        cfg.max_incoming(LISTENER_QUEUE)
            .incoming_buffer_size(LISTENER_QUEUE_BYTES / 4)
            .incoming_buffer_size_total(LISTENER_QUEUE_BYTES);
        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(cfg),
            bind_udp(addr)?,
            Arc::new(quinn::TokioRuntime),
        )?;
        Ok(Self {
            endpoint,
            hosts,
            local: None,
        })
    }

    /// Takes connections only at the local addresses `local` accepts (the
    /// local network, for a listener bound to every interface). The check
    /// runs per connection, so it follows the tablet across networks.
    /// Where the OS doesn't tell the address a connection came to, it is
    /// taken.
    #[must_use]
    pub fn only_at(
        mut self,
        local: impl Fn(std::net::IpAddr) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.local = Some(Arc::new(local));
        self
    }

    pub fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.endpoint.local_addr()?)
    }

    /// Takes no more connections; those already in go on. For a listener
    /// anyone on the network can reach, once the computer is in.
    pub fn stop_accepting(&self) {
        self.endpoint.set_server_config(None);
    }

    /// Waits for a computer, its certificate checked; the connection's
    /// [`Connection::peer_fingerprint`] says which. Connections that fail
    /// their handshake (anyone else on the network) are skipped, and run
    /// side by side so none holds up the computer's. `None` once closed.
    pub async fn accept(&self) -> Option<Result<Connection, TransportError>> {
        let mut handshakes = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                incoming = self.endpoint.accept(), if handshakes.len() < LISTENER_HANDSHAKES => {
                    let incoming = incoming?;
                    let elsewhere = match (&self.local, incoming.local_ip()) {
                        (Some(ok), Some(ip)) => !ok(ip.to_canonical()),
                        _ => false,
                    };
                    if elsewhere {
                        incoming.ignore();
                        continue;
                    }
                    handshakes.spawn(async move { incoming.await });
                }
                Some(done) = handshakes.join_next() => match done {
                    Ok(Ok(conn)) => {
                        return Some(peer_fingerprint(&conn).map(|fp| Connection::quic(conn, fp)));
                    }
                    Ok(Err(e)) => tracing::debug!("a connection to the tablet failed: {e}"),
                    Err(e) => tracing::debug!("a handshake stopped: {e}"),
                },
            }
        }
    }
}

/// Tablet side, USB through `usbmuxd` (an iPad): the computer can only
/// open connections to the tablet there, so the tablet listens (on
/// loopback, where `usbmuxd` delivers them) and the session runs over TLS
/// over TCP with the usual roles. Accepts only the computers it listens
/// for.
#[derive(Debug)]
pub struct UsbmuxListener {
    listener: tokio::net::TcpListener,
    config: Arc<rustls::ClientConfig>,
}

impl UsbmuxListener {
    /// Listens on `addr` for any of the computers `hosts`; call from within
    /// a Tokio runtime.
    pub fn bind(
        identity: &Identity,
        addr: SocketAddr,
        hosts: impl IntoIterator<Item = Fingerprint>,
    ) -> Result<Self, TransportError> {
        let std = std::net::TcpListener::bind(addr)?;
        std.set_nonblocking(true)?;
        Ok(Self {
            listener: tokio::net::TcpListener::from_std(std)?,
            config: Arc::new(tls_client_config(identity, hosts.into_iter().collect())?),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.listener.local_addr()?)
    }

    /// Waits for a computer to open a session; the connection's
    /// [`Connection::peer_fingerprint`] says which.
    pub async fn accept(&self) -> Result<Connection, TransportError> {
        let (session, peer) =
            crate::tcp::accept_from_host(&self.listener, self.config.clone()).await?;
        Ok(Connection {
            inner: Inner::Tcp(session),
            peer,
        })
    }
}

/// What QUIC knows about the path to the peer. Counters are totals since
/// the connection started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkStats {
    pub sent_packets: u64,
    pub lost_packets: u64,
    /// Times the sender slowed down because it saw loss.
    pub congestion_events: u64,
    /// Bytes the sender may have in flight.
    pub window_bytes: u64,
    pub rtt: Duration,
}

/// An authenticated connection to a peer with a known fingerprint, over
/// QUIC or the TCP fallback.
#[derive(Debug, Clone)]
pub struct Connection {
    inner: Inner,
    peer: Fingerprint,
}

#[derive(Debug, Clone)]
enum Inner {
    Quic(quinn::Connection),
    Tcp(Arc<TcpSession>),
}

impl Connection {
    fn quic(conn: quinn::Connection, peer: Fingerprint) -> Self {
        Self {
            inner: Inner::Quic(conn),
            peer,
        }
    }

    pub fn peer_fingerprint(&self) -> Fingerprint {
        self.peer
    }

    pub fn remote_addr(&self) -> SocketAddr {
        match &self.inner {
            Inner::Quic(c) => c.remote_address(),
            Inner::Tcp(s) => s.remote,
        }
    }

    /// Whether this is the TCP fallback rather than QUIC.
    pub fn is_tcp(&self) -> bool {
        matches!(self.inner, Inner::Tcp(_))
    }

    /// Client: opens the control stream.
    pub async fn open_control(&self) -> Result<Control, TransportError> {
        match &self.inner {
            Inner::Quic(c) => {
                let (send, recv) = c.open_bi().await?;
                Ok(Control::new(SendHalf::Quic(send), RecvHalf::Quic(recv)))
            }
            Inner::Tcp(s) => s.control(),
        }
    }

    /// Host: accepts the control stream opened by the client.
    pub async fn accept_control(&self) -> Result<Control, TransportError> {
        match &self.inner {
            Inner::Quic(c) => {
                let (send, recv) = c.accept_bi().await?;
                Ok(Control::new(SendHalf::Quic(send), RecvHalf::Quic(recv)))
            }
            Inner::Tcp(s) => s.control(),
        }
    }

    /// Host: opens the video stream to the tablet.
    pub async fn open_video(&self) -> Result<crate::VideoSender, TransportError> {
        match &self.inner {
            Inner::Quic(c) => Ok(crate::VideoSender::new(SendHalf::Quic(c.open_uni().await?))),
            Inner::Tcp(s) => s.video_sender(),
        }
    }

    /// Tablet: accepts the host's video stream.
    pub async fn accept_video(&self) -> Result<crate::VideoReceiver, TransportError> {
        match &self.inner {
            Inner::Quic(c) => Ok(crate::VideoReceiver::new(RecvHalf::Quic(
                c.accept_uni().await?,
            ))),
            Inner::Tcp(s) => s.video_receiver(),
        }
    }

    pub fn pen(&self) -> PenChannel {
        PenChannel {
            inner: self.inner.clone(),
            undecodable: Arc::default(),
        }
    }

    /// Smoothed round-trip time estimate.
    pub fn rtt(&self) -> Duration {
        match &self.inner {
            Inner::Quic(c) => c.rtt(),
            Inner::Tcp(s) => s.rtt(),
        }
    }

    /// Counters of the network path, for diagnosing stalls. Over TCP only
    /// the round trip is known (the kernel keeps the rest).
    pub fn link_stats(&self) -> LinkStats {
        match &self.inner {
            Inner::Quic(c) => {
                let path = c.stats().path;
                LinkStats {
                    sent_packets: path.sent_packets,
                    lost_packets: path.lost_packets,
                    congestion_events: path.congestion_events,
                    window_bytes: path.cwnd,
                    rtt: path.rtt,
                }
            }
            Inner::Tcp(s) => LinkStats {
                sent_packets: 0,
                lost_packets: 0,
                congestion_events: 0,
                window_bytes: 0,
                rtt: s.rtt(),
            },
        }
    }

    pub fn close(&self, reason: &str) {
        match &self.inner {
            Inner::Quic(c) => c.close(0u32.into(), reason.as_bytes()),
            Inner::Tcp(s) => s.close(),
        }
    }

    /// Resolves when the connection ends, for any reason.
    pub async fn closed(&self) {
        match &self.inner {
            Inner::Quic(c) => {
                let _ = c.closed().await;
            }
            Inner::Tcp(s) => s.closed.wait().await,
        }
    }
}

/// Pen samples: unreliable QUIC datagrams, or the TCP session's pen
/// connection (where a stalled link drops new samples instead).
#[derive(Debug, Clone)]
pub struct PenChannel {
    inner: Inner,
    /// Datagrams skipped because they didn't decode.
    undecodable: Arc<AtomicU64>,
}

impl PenChannel {
    pub fn send(&self, batch: &PenBatch) -> Result<(), TransportError> {
        match &self.inner {
            Inner::Quic(c) => {
                c.send_datagram(Bytes::from(encode(batch)?))?;
                Ok(())
            }
            Inner::Tcp(s) => s.send_pen(batch),
        }
    }

    /// The next batch. A datagram that doesn't decode is skipped (each is
    /// on its own, so the next one is fine); only the connection's end is
    /// an error.
    pub async fn recv(&self) -> Result<PenBatch, TransportError> {
        match &self.inner {
            Inner::Quic(c) => loop {
                let datagram = c.read_datagram().await?;
                match decode(&datagram) {
                    Ok(batch) => return Ok(batch),
                    Err(e) => {
                        let skipped = self.undecodable.fetch_add(1, Ordering::Relaxed) + 1;
                        // 1st, 2nd, 4th, 8th, ...: a stream of them can't flood the log.
                        if skipped.is_power_of_two() {
                            tracing::debug!(skipped, "skipped an undecodable pen datagram: {e}");
                        }
                    }
                }
            },
            Inner::Tcp(s) => s.recv_pen().await,
        }
    }
}

fn peer_fingerprint(conn: &quinn::Connection) -> Result<Fingerprint, TransportError> {
    let identity = conn
        .peer_identity()
        .ok_or(TransportError::NoPeerCertificate)?;
    let certs = identity
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| TransportError::NoPeerCertificate)?;
    let leaf = certs.first().ok_or(TransportError::NoPeerCertificate)?;
    Ok(Fingerprint::of(leaf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ib_protocol::{ControlMessage, PenSample, PenState};

    /// Generous bound on each network wait in these tests: they fail
    /// instead of hanging, and a slow CI runner doesn't make them flaky.
    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    /// `fut`, or a panic that names the caller's line after [`TEST_TIMEOUT`].
    #[track_caller]
    fn within<F: Future>(fut: F) -> impl Future<Output = F::Output> {
        let at = std::panic::Location::caller();
        async move {
            tokio::time::timeout(TEST_TIMEOUT, fut)
                .await
                .unwrap_or_else(|_| panic!("timed out after {TEST_TIMEOUT:?} at {at}"))
        }
    }

    /// Anyone on the network can reach a tablet's listener (ADR-0017): a
    /// stranger's connection fails and is skipped, and doesn't hold up the
    /// computer's. Once the computer is in and the listener stops
    /// accepting, nobody else gets in.
    #[tokio::test]
    async fn a_strangers_connection_doesnt_end_the_tablets_wait() {
        let (tablet, computer, stranger) = (
            Identity::generate().unwrap(),
            Identity::generate().unwrap(),
            Identity::generate().unwrap(),
        );
        let listener = TabletListener::bind(
            &tablet,
            "127.0.0.1:0".parse().unwrap(),
            [computer.fingerprint()],
        )
        .unwrap();
        let at = listener.local_addr().unwrap();
        let accepting = listener.accept();
        tokio::pin!(accepting);
        let other = HostEndpoint::bind(&stranger, "127.0.0.1:0".parse().unwrap()).unwrap();
        // In TLS 1.3 the stranger's side may finish first; the tablet then
        // closes the connection.
        tokio::select! {
            r = other.dial(at, vec![tablet.fingerprint()]) => {
                if let Ok(conn) = r {
                    tokio::select! {
                        () = within(conn.closed()) => {}
                        _ = &mut accepting => panic!("the stranger got in"),
                    }
                }
            }
            _ = &mut accepting => panic!("the stranger got in"),
        }

        let host = HostEndpoint::bind(&computer, "127.0.0.1:0".parse().unwrap()).unwrap();
        let (dialled, accepted) = tokio::join!(
            within(host.dial(at, vec![tablet.fingerprint()])),
            within(&mut accepting)
        );
        let (_dialled, _accepted) = (dialled.unwrap(), accepted.unwrap().unwrap());
        listener.stop_accepting();

        let late = HostEndpoint::bind(&computer, "127.0.0.1:0".parse().unwrap()).unwrap();
        let again = tokio::time::timeout(
            Duration::from_secs(2),
            late.dial(at, vec![tablet.fingerprint()]),
        )
        .await;
        assert!(
            !matches!(again, Ok(Ok(_))),
            "the listener takes no more connections"
        );
    }

    /// A listener on every interface takes connections only at the
    /// addresses it is told are the local network.
    #[tokio::test]
    async fn a_listener_ignores_connections_at_other_addresses() {
        let (tablet, computer) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let listener = TabletListener::bind(
            &tablet,
            "127.0.0.1:0".parse().unwrap(),
            [computer.fingerprint()],
        )
        .unwrap()
        .only_at(|ip| !ip.is_loopback());
        let at = listener.local_addr().unwrap();
        let host = HostEndpoint::bind(&computer, "127.0.0.1:0".parse().unwrap()).unwrap();
        let ignored = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(host.dial(at, vec![tablet.fingerprint()]), listener.accept())
        })
        .await;
        assert!(ignored.is_err(), "taken at an address not on the list");
    }

    /// A tablet's USB listener frees its port once the listener and every
    /// handle of its connection are dropped: the next listener binds there.
    /// While a handle is held the port stays bound (quinn's connections
    /// share the socket), so the app must not keep an ended session alive
    /// (`ib-ffi`'s pad objects hold it weakly).
    #[tokio::test]
    async fn a_usb_listener_frees_its_port_with_its_last_connection() {
        let (tablet, computer) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let listener = TabletListener::bind(
            &tablet,
            "127.0.0.1:0".parse().unwrap(),
            [computer.fingerprint()],
        )
        .unwrap();
        let at = listener.local_addr().unwrap();
        let host = HostEndpoint::bind(&computer, "127.0.0.1:0".parse().unwrap()).unwrap();
        let (dialled, accepted) = tokio::join!(
            within(host.dial(at, vec![tablet.fingerprint()])),
            within(listener.accept())
        );
        let (_dialled, held) = (dialled.unwrap(), accepted.unwrap().unwrap());
        held.close("done");
        within(held.closed()).await;
        drop(listener);
        let while_held = TabletListener::bind(&tablet, at, [computer.fingerprint()]);
        assert!(while_held.is_err(), "a held connection keeps the socket");
        drop(held);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let again = loop {
            match TabletListener::bind(&tablet, at, [computer.fingerprint()]) {
                Ok(l) => break Ok(l),
                Err(e) if tokio::time::Instant::now() >= deadline => break Err(e),
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        };
        assert!(again.is_ok(), "the port stayed bound: {:?}", again.err());
    }

    /// On port 0, a port whose TCP side is taken is given up for another:
    /// the TCP fallback always listens beside QUIC.
    #[test]
    fn any_port_is_one_free_for_tcp_too() {
        let mut tried = Vec::new();
        let (udp, tcp) = bind_both("127.0.0.1:0".parse().unwrap(), |at| {
            tried.push(at.port());
            if tried.len() < 3 {
                Err(std::io::Error::from(std::io::ErrorKind::AddrInUse).into())
            } else {
                Ok(at)
            }
        })
        .unwrap();
        assert_eq!(tried.len(), 3);
        assert!(tried[0] != tried[1] && tried[1] != tried[2] && tried[0] != tried[2]);
        assert_eq!(tcp.unwrap().port(), udp.local_addr().unwrap().port());
        assert_eq!(tried[2], udp.local_addr().unwrap().port());
    }

    /// Windows refuses a TCP port in a reserved range (Hyper-V, NAT) with
    /// "access denied" while UDP has it: on port 0 another port is tried,
    /// as for one in use. Six TCP tests failed at once on a CI runner
    /// without this.
    #[test]
    fn a_reserved_tcp_port_is_given_up_too() {
        let mut tried = 0;
        let (udp, tcp) = bind_both("127.0.0.1:0".parse().unwrap(), |at| {
            tried += 1;
            if tried == 1 {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into())
            } else {
                Ok(at)
            }
        })
        .unwrap();
        assert_eq!(tried, 2);
        assert_eq!(tcp.unwrap().port(), udp.local_addr().unwrap().port());
    }

    /// A port asked for stays the host's port even when TCP can't have it,
    /// and a port 0 whose TCP side never comes free ends without TCP.
    #[test]
    fn a_port_asked_for_is_kept_without_tcp() {
        let taken = || -> Result<(), TransportError> {
            Err(std::io::Error::from(std::io::ErrorKind::AddrInUse).into())
        };
        let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let mut tries = 0;
        let (udp, tcp) = bind_both(SocketAddr::from(([127, 0, 0, 1], port)), |_| {
            tries += 1;
            taken()
        })
        .unwrap();
        assert_eq!(
            (udp.local_addr().unwrap().port(), tcp, tries),
            (port, None, 1)
        );

        let mut tries = 0;
        let (_, tcp) = bind_both("127.0.0.1:0".parse().unwrap(), |_| {
            tries += 1;
            taken()
        })
        .unwrap();
        assert_eq!((tcp, tries), (None, BIND_ATTEMPTS));
    }

    /// A dual-stack socket on any port never gets one an IPv4 socket
    /// holds: IPv4 datagrams to it would reach the other socket. (macOS
    /// handed out such ports to about one bind in eight with a few hundred
    /// IPv4 sockets open, and test clients timed out.)
    #[cfg(unix)]
    #[test]
    fn a_dual_stack_port_is_free_over_ipv4_too() {
        let held: Vec<_> = (0..200)
            .map(|_| std::net::UdpSocket::bind("127.0.0.1:0").unwrap())
            .collect();
        let held: std::collections::HashSet<u16> = held
            .iter()
            .map(|s| s.local_addr().unwrap().port())
            .collect();
        let shared = (0..2000)
            .filter(|_| {
                let socket = bind_udp("[::]:0".parse().unwrap()).unwrap();
                held.contains(&socket.local_addr().unwrap().port())
            })
            .count();
        assert_eq!(
            shared, 0,
            "dual-stack sockets on a port an IPv4 socket holds"
        );
    }

    /// A port that an IPv4 socket holds on all addresses is taken: the host
    /// picks another rather than listen where IPv4 tablets can't reach it.
    #[cfg(unix)]
    #[test]
    fn a_port_held_over_ipv4_is_taken() {
        let ipv4 = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let port = ipv4.local_addr().unwrap().port();
        let dual = bind_udp(SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port)));
        assert_eq!(
            dual.map(|_| ()).map_err(|e| e.kind()),
            Err(std::io::ErrorKind::AddrInUse)
        );
    }

    fn pair() -> (HostEndpoint, Identity, ClientEndpoint, Identity) {
        let host_id = Identity::generate().unwrap();
        let host = HostEndpoint::bind(&host_id, "127.0.0.1:0".parse().unwrap()).unwrap();
        let client_id = Identity::generate().unwrap();
        let client = ClientEndpoint::new(client_id.clone()).unwrap();
        (host, host_id, client, client_id)
    }

    #[tokio::test]
    async fn control_and_pen_round_trip_with_mutual_fingerprints() {
        let (host, host_id, client, client_id) = pair();
        let addr = host.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let conn = host.accept().await.unwrap().unwrap();
            assert_eq!(conn.peer_fingerprint(), client_id.fingerprint());
            let mut ctl = conn.accept_control().await.unwrap();
            let msg = ctl.recv().await.unwrap();
            ctl.send(&ControlMessage::Pong {
                t0_us: 1,
                t1_us: 2,
                t2_us: 3,
            })
            .await
            .unwrap();
            let batch = conn.pen().recv().await.unwrap();
            (msg, batch)
        });

        let conn = within(client.connect(addr, host_id.fingerprint()))
            .await
            .unwrap();
        let mut ctl = conn.open_control().await.unwrap();
        ctl.send(&ControlMessage::Ping { t0_us: 1 }).await.unwrap();
        assert_eq!(
            within(ctl.recv()).await.unwrap(),
            ControlMessage::Pong {
                t0_us: 1,
                t1_us: 2,
                t2_us: 3
            }
        );
        let batch = PenBatch {
            seq: 1,
            samples: vec![PenSample {
                x: 0.5,
                y: 0.25,
                pressure: 0.8,
                state: PenState::Contact,
                ..Default::default()
            }],
        };
        conn.pen().send(&batch).unwrap();

        let (msg, got) = within(server).await.unwrap();
        assert_eq!(msg, ControlMessage::Ping { t0_us: 1 });
        assert_eq!(got, batch);
    }

    /// One datagram that doesn't decode (a bug, or a newer app's format)
    /// must not end the pen for the session: it is skipped.
    #[tokio::test]
    async fn an_undecodable_pen_datagram_is_skipped() {
        let (host, host_id, client, _) = pair();
        let addr = host.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let conn = host.accept().await.unwrap().unwrap();
            let pen = conn.pen();
            let batch = pen.recv().await;
            (batch, pen.undecodable.load(Ordering::Relaxed), conn)
        });
        let conn = within(client.connect(addr, host_id.fingerprint()))
            .await
            .unwrap();
        let garbage = [0xff; 16];
        assert!(decode::<PenBatch>(&garbage).is_err());
        let Inner::Quic(quic) = &conn.inner else {
            unreachable!("connect is QUIC")
        };
        quic.send_datagram(Bytes::copy_from_slice(&garbage))
            .unwrap();
        conn.pen().send(&sample_batch()).unwrap();
        let (got, skipped, _host_conn) = within(server).await.unwrap();
        assert_eq!(got.unwrap(), sample_batch());
        // The garbage came first and was skipped, so the skip path ran.
        assert_eq!(skipped, 1);
    }

    /// Regression: Windows makes `[::]` sockets IPv6-only by default, which
    /// left IPv4 tablets unable to reach the host.
    #[tokio::test]
    async fn ipv4_client_reaches_dual_stack_host() {
        let host_id = Identity::generate().unwrap();
        let host = HostEndpoint::bind(&host_id, "[::]:0".parse().unwrap()).unwrap();
        let port = host.local_addr().unwrap().port();
        tokio::spawn(async move {
            let conn = host.accept().await.unwrap().unwrap();
            conn.closed().await;
        });
        let client = ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let conn = tokio::time::timeout(
            Duration::from_secs(5),
            client.connect(addr, host_id.fingerprint()),
        )
        .await
        .expect("IPv4 client must reach a host bound to [::]")
        .unwrap();
        conn.close("done");
    }

    /// USB: the host dials the tablet; roles inside the session are unchanged
    /// (the tablet opens the control stream).
    #[tokio::test]
    async fn host_dials_paired_tablet_over_usb() {
        let (host_id, tablet_id) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let listener = TabletListener::bind(
            &tablet_id,
            "127.0.0.1:0".parse().unwrap(),
            [host_id.fingerprint()],
        )
        .unwrap();
        let addr = listener.local_addr().unwrap();
        let tablet = tokio::spawn(async move {
            let conn = listener.accept().await.unwrap().unwrap();
            let mut ctl = conn.open_control().await.unwrap();
            ctl.send(&ControlMessage::Ping { t0_us: 7 }).await.unwrap();
            ctl.recv().await.unwrap()
        });
        let host = HostEndpoint::bind(&host_id, "127.0.0.1:0".parse().unwrap()).unwrap();
        let conn = within(host.dial(addr, vec![tablet_id.fingerprint()]))
            .await
            .unwrap();
        assert_eq!(conn.peer_fingerprint(), tablet_id.fingerprint());
        let mut ctl = within(conn.accept_control()).await.unwrap();
        assert_eq!(
            within(ctl.recv()).await.unwrap(),
            ControlMessage::Ping { t0_us: 7 }
        );
        ctl.send(&ControlMessage::Goodbye).await.unwrap();
        assert_eq!(within(tablet).await.unwrap(), ControlMessage::Goodbye);
    }

    #[tokio::test]
    async fn host_refuses_unpaired_tablet_and_tablet_refuses_other_host() {
        let (host_id, tablet_id) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        // Host doesn't know this tablet.
        let listener = TabletListener::bind(
            &tablet_id,
            "127.0.0.1:0".parse().unwrap(),
            [host_id.fingerprint()],
        )
        .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { while let Some(_c) = listener.accept().await {} });
        let host = HostEndpoint::bind(&host_id, "127.0.0.1:0".parse().unwrap()).unwrap();
        let err = within(host.dial(addr, vec![Fingerprint([1; 32])])).await;
        assert!(err.is_err(), "unpaired tablet must be refused");

        // Tablet is paired with a different computer. In TLS 1.3 the dialler
        // completes its side of the handshake before the listener has checked
        // the dialler's certificate, so `dial` may report success; what
        // matters is that the tablet rejects it and no session can run.
        let stranger = Identity::generate().unwrap();
        let listener = TabletListener::bind(
            &tablet_id,
            "127.0.0.1:0".parse().unwrap(),
            [stranger.fingerprint()],
        )
        .unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = tokio::spawn(async move { listener.accept().await.map(|r| r.is_ok()) });
        if let Ok(Ok(conn)) = tokio::time::timeout(
            Duration::from_secs(5),
            host.dial(addr, vec![tablet_id.fingerprint()]),
        )
        .await
        {
            let ctl = tokio::time::timeout(Duration::from_secs(5), conn.accept_control()).await;
            assert!(
                !matches!(ctl, Ok(Ok(_))),
                "no session may run with a rejected computer"
            );
        }
        // The tablet skips that connection and keeps waiting for its own
        // computer (ADR-0017: anyone on the network can try).
        let tablet_side = tokio::time::timeout(Duration::from_secs(2), accepted).await;
        assert!(
            tablet_side.is_err(),
            "tablet must not take a computer it isn't paired with: {tablet_side:?}"
        );
    }

    #[tokio::test]
    async fn wrong_pinned_fingerprint_is_refused() {
        let (host, _host_id, client, _) = pair();
        let addr = host.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = host.accept().await;
        });
        let err = within(client.connect(addr, Fingerprint([0; 32])))
            .await
            .unwrap_err();
        assert!(matches!(err, TransportError::Connection(_)), "{err:?}");
    }

    fn sample_batch() -> PenBatch {
        PenBatch {
            seq: 9,
            samples: vec![PenSample {
                x: 0.25,
                y: 0.75,
                pressure: 0.5,
                state: PenState::Contact,
                ..Default::default()
            }],
        }
    }

    #[tokio::test]
    async fn the_tcp_fallback_carries_control_pen_and_video() {
        let (host, host_id, client, client_id) = pair();
        let addr = host.tcp_addr().expect("TCP listening");
        let server = tokio::spawn(async move {
            let conn = host.accept().await.unwrap().unwrap();
            assert!(conn.is_tcp());
            assert_eq!(conn.peer_fingerprint(), client_id.fingerprint());
            let mut ctl = conn.accept_control().await.unwrap();
            assert_eq!(ctl.recv().await.unwrap(), ControlMessage::Ping { t0_us: 5 });
            let mut video = conn.open_video().await.unwrap();
            video
                .send(&ib_protocol::VideoChunk {
                    frame_no: 1,
                    kind: ib_protocol::FrameKind::Key,
                    width: 64,
                    height: 64,
                    capture_t_us: 2,
                    encode_done_t_us: 3,
                    payload: vec![7; 300_000],
                })
                .await
                .unwrap();
            let batch = conn.pen().recv().await.unwrap();
            ctl.send(&ControlMessage::Goodbye).await.unwrap();
            (batch, conn)
        });

        let conn = within(client.connect_tcp(addr, host_id.fingerprint()))
            .await
            .unwrap();
        let mut ctl = conn.open_control().await.unwrap();
        ctl.send(&ControlMessage::Ping { t0_us: 5 }).await.unwrap();
        let mut video = within(conn.accept_video()).await.unwrap();
        let chunk = within(video.recv()).await.unwrap();
        assert_eq!((chunk.frame_no, chunk.payload.len()), (1, 300_000));
        conn.pen().send(&sample_batch()).unwrap();
        assert_eq!(within(ctl.recv()).await.unwrap(), ControlMessage::Goodbye);
        let (batch, host_conn) = within(server).await.unwrap();
        assert_eq!(batch, sample_batch());

        // The pen connection's pings measure the round trip.
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert!(conn.rtt() > Duration::ZERO, "no round trip measured");

        // Closing one side ends the session on the other.
        conn.close("done");
        tokio::time::timeout(Duration::from_secs(3), host_conn.closed())
            .await
            .expect("the host notices the tablet left");
    }

    /// USB to an iPad: `usbmuxd` lets the computer open connections only
    /// to the tablet. A stand-in relays three host-dialled connections into
    /// the host's ordinary TCP listener; the session works as if the
    /// tablet had dialled.
    #[tokio::test]
    async fn a_session_the_host_dials_works_like_one_the_tablet_dials() {
        let (host, host_id, _client, client_id) = pair();
        let host_addr = host.tcp_addr().expect("TCP listening");
        let tablet = UsbmuxListener::bind(
            &client_id,
            "127.0.0.1:0".parse().unwrap(),
            [host_id.fingerprint()],
        )
        .unwrap();
        let tablet_addr = tablet.local_addr().unwrap();
        // What the host's usbmuxd dialler does: three connections to the
        // tablet, each relayed to the host's own listener.
        let relay = tokio::spawn(async move {
            for _ in 0..3 {
                let mut to_tablet = tokio::net::TcpStream::connect(tablet_addr).await.unwrap();
                let mut to_host = tokio::net::TcpStream::connect(host_addr).await.unwrap();
                tokio::spawn(async move {
                    let _ = tokio::io::copy_bidirectional(&mut to_tablet, &mut to_host).await;
                });
            }
        });
        let server = tokio::spawn(async move {
            let conn = host.accept().await.unwrap().unwrap();
            assert!(conn.is_tcp());
            assert_eq!(conn.peer_fingerprint(), client_id.fingerprint());
            let mut ctl = conn.accept_control().await.unwrap();
            assert_eq!(ctl.recv().await.unwrap(), ControlMessage::Ping { t0_us: 9 });
            let mut video = conn.open_video().await.unwrap();
            video
                .send(&ib_protocol::VideoChunk {
                    frame_no: 1,
                    kind: ib_protocol::FrameKind::Key,
                    width: 64,
                    height: 64,
                    capture_t_us: 2,
                    encode_done_t_us: 3,
                    payload: vec![7; 100_000],
                })
                .await
                .unwrap();
            let batch = conn.pen().recv().await.unwrap();
            (batch, conn)
        });
        let conn = within(tablet.accept()).await.unwrap();
        within(relay).await.unwrap();
        let mut ctl = conn.open_control().await.unwrap();
        ctl.send(&ControlMessage::Ping { t0_us: 9 }).await.unwrap();
        let mut video = within(conn.accept_video()).await.unwrap();
        let chunk = within(video.recv()).await.unwrap();
        assert_eq!(chunk.payload.len(), 100_000);
        conn.pen().send(&sample_batch()).unwrap();
        let (batch, _host_conn) = within(server).await.unwrap();
        assert_eq!(batch, sample_batch());
    }

    /// An iPad listening on the cable for any of its paired computers takes
    /// the one that dials, and its connection says which one it is.
    #[tokio::test]
    async fn a_tablet_listening_for_several_computers_takes_the_one_that_dials() {
        let (host, host_id, _client, client_id) = pair();
        let host_addr = host.tcp_addr().expect("TCP listening");
        let other = Identity::generate().unwrap();
        let tablet = UsbmuxListener::bind(
            &client_id,
            "127.0.0.1:0".parse().unwrap(),
            [other.fingerprint(), host_id.fingerprint()],
        )
        .unwrap();
        let tablet_addr = tablet.local_addr().unwrap();
        let relay = tokio::spawn(async move {
            for _ in 0..3 {
                let mut to_tablet = tokio::net::TcpStream::connect(tablet_addr).await.unwrap();
                let mut to_host = tokio::net::TcpStream::connect(host_addr).await.unwrap();
                tokio::spawn(async move {
                    let _ = tokio::io::copy_bidirectional(&mut to_tablet, &mut to_host).await;
                });
            }
        });
        let server = tokio::spawn(async move { host.accept().await.unwrap().unwrap() });
        let conn = within(tablet.accept()).await.unwrap();
        within(relay).await.unwrap();
        assert_eq!(conn.peer_fingerprint(), host_id.fingerprint());
        let _host_conn = within(server).await.unwrap();
    }

    /// An iPad on the cable that waits for another computer refuses this
    /// host's certificate. The relay only sees its connection close; the
    /// host remembers why, for the relay's address, and tells it once.
    #[tokio::test]
    async fn the_host_says_why_a_relayed_tablet_refused_it() {
        says_why_a_relayed_tablet_refused_it("127.0.0.1:0").await;
    }

    /// A host on `[::]` (macOS and Linux) sees the relay's IPv4 address
    /// mapped into IPv6; the relay asks with the address it knows.
    #[tokio::test]
    async fn the_host_says_why_on_a_dual_stack_listener_too() {
        says_why_a_relayed_tablet_refused_it("[::]:0").await;
    }

    async fn says_why_a_relayed_tablet_refused_it(bind: &str) {
        let client_id = Identity::generate().unwrap();
        let host =
            HostEndpoint::bind(&Identity::generate().unwrap(), bind.parse().unwrap()).unwrap();
        // Where the relays dial it (`ib_host::links::UsbmuxLink`).
        let host_addr = SocketAddr::from((
            [127, 0, 0, 1],
            host.tcp_addr().expect("TCP listening").port(),
        ));
        let other_computer = Identity::generate().unwrap();
        let tablet = UsbmuxListener::bind(
            &client_id,
            "127.0.0.1:0".parse().unwrap(),
            [other_computer.fingerprint()],
        )
        .unwrap();
        let tablet_addr = tablet.local_addr().unwrap();
        let refused = tokio::spawn(async move { tablet.accept().await.is_err() });
        let mut to_tablet = within(tokio::net::TcpStream::connect(tablet_addr))
            .await
            .unwrap();
        let mut to_host = within(tokio::net::TcpStream::connect(host_addr))
            .await
            .unwrap();
        let relay_addr = to_host.local_addr().unwrap();
        let _ = within(tokio::io::copy_bidirectional(&mut to_tablet, &mut to_host)).await;
        assert!(
            within(refused).await.unwrap(),
            "the tablet refuses this host"
        );
        // The host records the failure in the same poll in which the
        // connection closes (which ended the relay): on this single-threaded
        // test runtime it is there once the relay has ended.
        assert_eq!(
            host.tcp_handshake_failure(relay_addr),
            Some(crate::HandshakeFailure::CertificateRefused)
        );
        assert_eq!(host.tcp_handshake_failure(relay_addr), None, "told once");
    }

    /// An iPad that stops part-way through a session's connections (its
    /// app suspended or the attempt cancelled) leaves the host holding the
    /// ones that arrived. The host lets them go after the handshake time,
    /// so their relays end and the iPad can be dialled again, and says why.
    #[tokio::test]
    async fn the_host_lets_go_of_part_of_a_session() {
        let (host, host_id, _client, client_id) = pair();
        let host_addr = host.tcp_addr().expect("TCP listening");
        let tablet = UsbmuxListener::bind(
            &client_id,
            "127.0.0.1:0".parse().unwrap(),
            [host_id.fingerprint()],
        )
        .unwrap();
        let tablet_addr = tablet.local_addr().unwrap();
        let waiting = tokio::spawn(async move { tablet.accept().await.is_err() });
        // Only the control connection is relayed.
        let to_tablet = within(tokio::net::TcpStream::connect(tablet_addr))
            .await
            .unwrap();
        let to_host = within(tokio::net::TcpStream::connect(host_addr))
            .await
            .unwrap();
        let relay_addr = to_host.local_addr().unwrap();
        let (mut from_tablet, mut tablet_w) = to_tablet.into_split();
        let (mut from_host, mut host_w) = to_host.into_split();
        // The tablet's side stays open, as a suspended iPad's does.
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut from_tablet, &mut host_w).await;
            std::future::pending::<()>().await;
        });
        // Ends only when the host closes its side.
        within(tokio::io::copy(&mut from_host, &mut tablet_w))
            .await
            .unwrap();
        assert_eq!(
            host.tcp_handshake_failure(relay_addr),
            Some(crate::HandshakeFailure::Other(
                "the tablet opened only part of a session".into()
            ))
        );
        assert!(within(waiting).await.unwrap(), "the tablet gave up too");
    }

    /// Where UDP is blocked QUIC never answers: after its head start the
    /// client gets through over TCP.
    #[tokio::test]
    async fn connect_any_falls_back_to_tcp_when_udp_is_blocked() {
        let host_id = Identity::generate().unwrap();
        // A UDP socket that never answers, and the TCP fallback on its port.
        let black_hole = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = black_hole.local_addr().unwrap().port();
        let verifier = Arc::new(AnyClientCert {
            provider: provider(),
        });
        let host = HostEndpoint {
            endpoint: quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                Some(server_config(&host_id, verifier.clone()).unwrap()),
                bind_udp("127.0.0.1:0".parse().unwrap()).unwrap(),
                Arc::new(quinn::TokioRuntime),
            )
            .unwrap(),
            tcp: Some(
                TcpAcceptor::bind(
                    SocketAddr::from(([127, 0, 0, 1], port)),
                    Arc::new(tls_server_config(&host_id, verifier).unwrap()),
                )
                .unwrap(),
            ),
            identity: host_id.clone(),
        };
        tokio::spawn(async move {
            let conn = host.accept().await.unwrap().unwrap();
            let mut ctl = conn.accept_control().await.unwrap();
            let msg = ctl.recv().await.unwrap();
            ctl.send(&msg).await.unwrap();
            conn.closed().await;
        });
        let client = ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let started = std::time::Instant::now();
        let conn = tokio::time::timeout(
            Duration::from_secs(4),
            client.connect_any(addr, host_id.fingerprint()),
        )
        .await
        .expect("TCP must take over well before QUIC gives up")
        .unwrap();
        assert!(conn.is_tcp());
        assert!(started.elapsed() >= QUIC_HEAD_START);
        let mut ctl = conn.open_control().await.unwrap();
        ctl.send(&ControlMessage::Ping { t0_us: 3 }).await.unwrap();
        assert_eq!(
            within(ctl.recv()).await.unwrap(),
            ControlMessage::Ping { t0_us: 3 }
        );
        drop(black_hole);
    }

    #[tokio::test]
    async fn connect_any_prefers_quic() {
        let (host, host_id, client, _) = pair();
        let addr = host.local_addr().unwrap();
        tokio::spawn(async move {
            let conn = host.accept().await.unwrap().unwrap();
            conn.closed().await;
        });
        let conn = within(client.connect_any(addr, host_id.fingerprint()))
            .await
            .unwrap();
        assert!(!conn.is_tcp());
    }

    #[tokio::test]
    async fn the_tcp_fallback_refuses_the_wrong_host() {
        let (host, _host_id, client, _) = pair();
        let addr = host.tcp_addr().unwrap();
        tokio::spawn(async move {
            let _ = host.accept().await;
        });
        assert!(
            within(client.connect_tcp(addr, Fingerprint([0; 32])))
                .await
                .is_err()
        );
    }
}
