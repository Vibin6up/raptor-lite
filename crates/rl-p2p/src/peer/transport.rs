//! Live wire for the P1-A3 codecs (PLAN §5.3): tokio TCP connect, direct or
//! via a SOCKS5 proxy (`tokio-socks` 0.5.3).
//!
//! * Direct: `TcpStream::connect` to `host:port` (tokio's resolver does the
//!   DNS lookup).
//! * SOCKS5: `Socks5Stream::connect` with the **hostname** handed to the
//!   proxy. Non-IP hosts arrive as domain targets (ATYP 3) so DNS is
//!   resolved on the proxy side — no local DNS leak (PLAN §5.3 "DNS is
//!   resolved through the proxy"); IP literals go as numeric targets
//!   (ATYP 1/4), where there is nothing to resolve at all.
//!
//! Frames flow through the existing framing codec unchanged:
//! [`Transport::read_frame`] assembles exactly one complete
//! `magic | command | length | checksum | payload` byte run that
//! [`crate::framing::Frame::decode`] then validates (magic, length bound,
//! checksum), and [`Transport::write_frame`] writes a serialized
//! [`crate::framing::Frame`]. No frame logic is duplicated here.

use std::net::{SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::str::FromStr;
use std::task::{Context, Poll};
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_socks::tcp::Socks5Stream;

use crate::framing::{Frame, MAX_PAYLOAD};

/// Errors from connecting to a peer or moving frames over the wire.
#[derive(Debug, Error)]
pub enum TransportError {
    /// A socket-level failure (connect refused, timeout, EOF, …).
    #[error("I/O error: {0}")]
    Io(#[source] std::io::Error),
    /// The proxy rejected the connection or the SOCKS5 exchange failed.
    #[error("SOCKS5 proxy error: {0}")]
    Socks(#[source] tokio_socks::Error),
    /// A frame declared a payload larger than the protocol maximum.
    #[error("frame payload of {len} byte(s) exceeds the {max}-byte protocol maximum")]
    PayloadTooLarge {
        /// Declared payload length.
        len: u32,
        /// Protocol maximum (`MAX_PROTOCOL_MESSAGE`, 4 MiB).
        max: u32,
    },
    /// A frame header carried another network's magic (finding 043):
    /// the stream is not ours or is out of step, so the session ends.
    #[error("frame magic {got:02x?} is not this network's")]
    BadMagic {
        /// The four magic bytes the frame carried.
        got: [u8; 4],
    },
}

/// A target host to connect to.
///
/// Kept as a string so the SOCKS5 path can hand the hostname to the proxy
/// for resolution instead of resolving it locally.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// Hostname or IP literal.
    pub host: String,
    /// TCP port.
    pub port: u16,
}

impl Endpoint {
    /// Parse `host:port`. The port is required here; seed files may omit it
    /// (the caller applies the network's default port).
    pub fn parse(input: &str) -> Result<Self, std::io::Error> {
        let (host, port) = input.rsplit_once(':').ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("endpoint `{input}` is not host:port"),
            )
        })?;
        let port = port.parse::<u16>().map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("port in `{input}`: {e}"),
            )
        })?;
        if host.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("endpoint `{input}` has an empty host"),
            ));
        }
        Ok(Self {
            host: host.to_string(),
            port,
        })
    }

    /// Build from a host (or IP literal) and an explicit port.
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
        }
    }

    /// The peer's numeric address when `host` is an IP literal; `None` for
    /// domain names (resolving locally would leak DNS through the client
    /// instead of the proxy).
    pub fn ip(&self) -> Option<std::net::IpAddr> {
        std::net::IpAddr::from_str(&self.host).ok()
    }
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

/// How to reach the target.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Proxy {
    /// Connect straight to the target.
    #[default]
    None,
    /// Route through a SOCKS5 proxy at this address; DNS resolves on the
    /// proxy side.
    Socks5(SocketAddr),
}

impl Proxy {
    /// Parse a `host:port` SOCKS5 proxy address.
    pub fn socks5_from_str(input: &str) -> Result<Self, TransportError> {
        let addr = SocketAddr::from_str(input)
            .or_else(|_| {
                let mut it = input.to_socket_addrs().map_err(|e| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("SOCKS5 proxy `{input}`: {e}"),
                    )
                })?;
                it.next().ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("SOCKS5 proxy `{input}` does not resolve"),
                    )
                })
            })
            .map_err(TransportError::Io)?;
        Ok(Self::Socks5(addr))
    }
}

/// A connected peer endpoint: raw TCP, or TCP tunneled through a SOCKS5
/// proxy.
///
/// Both variants speak the same byte stream, so frame I/O is a single code
/// path regardless of routing.
pub enum Transport {
    /// Direct TCP connection.
    Direct(TcpStream),
    /// TCP tunneled through a SOCKS5 proxy (the inner stream is the socket
    /// to the proxy; the tunnel is established at connect time).
    Socks5(Socks5Stream<TcpStream>),
}

/// P6-X102: how long a direct connect to an IP address may take. A peer that
/// is there answers within one round trip; 4 s leaves room for two lost SYNs
/// (retransmits at 1 s and 3 s). A dead one used to hold a dial round for the
/// caller's whole budget (10 s), several times per sync.
const DIRECT_CONNECT_MAX: Duration = Duration::from_secs(4);

/// The budget of a direct connect to `host`: at most [`DIRECT_CONNECT_MAX`]
/// for an IP address. A host name keeps `timeout`, which covers its DNS lookup.
fn direct_budget(host: &str, timeout: Duration) -> Duration {
    if host.parse::<std::net::IpAddr>().is_ok() {
        timeout.min(DIRECT_CONNECT_MAX)
    } else {
        timeout
    }
}

/// P6-X149: every frame leaves at once (`TCP_NODELAY`, as Core sets it,
/// netbase.cpp:916-920). Without it a small frame waits in the kernel until the
/// one before it is acknowledged, and is lost when the connection is closed in
/// that moment (a send that ends on the listener's echo). A system that
/// refuses the option costs only that.
fn send_at_once(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
}

/// Connect to `ep`, optionally via `proxy`, within `timeout` (a direct connect
/// to an IP address: at most 4 s).
///
/// This is the only function in the module that performs a connection;
/// everything else operates on an already-established [`Transport`].
pub async fn connect(
    ep: &Endpoint,
    proxy: Proxy,
    timeout: Duration,
) -> Result<Transport, TransportError> {
    match proxy {
        Proxy::None => {
            let timeout = direct_budget(&ep.host, timeout);
            let stream =
                tokio::time::timeout(timeout, TcpStream::connect((ep.host.as_str(), ep.port)))
                    .await
                    .map_err(|_| {
                        std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out")
                    })
                    .map_err(TransportError::Io)?
                    .map_err(TransportError::Io)?;
            send_at_once(&stream);
            Ok(Transport::Direct(stream))
        }
        Proxy::Socks5(addr) => {
            // Hand the hostname to the proxy as a domain target (ATYP 3) so
            // DNS never touches the local resolver.
            let future = Socks5Stream::connect(addr, (ep.host.as_str(), ep.port));
            let stream = match tokio::time::timeout(timeout, future).await {
                Ok(result) => result.map_err(TransportError::Socks)?,
                Err(_elapsed) => {
                    return Err(TransportError::Socks(
                        std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "SOCKS5 connect timed out",
                        )
                        .into(),
                    ));
                }
            };
            send_at_once(&stream);
            Ok(Transport::Socks5(stream))
        }
    }
}

/// Read exactly one complete frame's bytes from any async reader.
///
/// Reads the 24-byte header, enforces the protocol payload bound, then the
/// declared payload. The returned buffer holds exactly one frame — the shape
/// [`Frame::decode`] expects (checksum/magic validation happen there, not
/// here). Exported so tests can drive in-memory peers.
pub async fn read_frame_from<R: AsyncReadExt + Unpin>(
    reader: &mut R,
) -> Result<Vec<u8>, TransportError> {
    let mut header = [0u8; crate::framing::HEADER_SIZE];
    reader
        .read_exact(&mut header)
        .await
        .map_err(TransportError::Io)?;
    // magic[0..4] | command[4..16] | length[16..20 LE] | checksum[20..24]
    let len = u32::from_le_bytes([header[16], header[17], header[18], header[19]]);
    if len > MAX_PAYLOAD {
        return Err(TransportError::PayloadTooLarge {
            len,
            max: MAX_PAYLOAD,
        });
    }
    let mut frame = vec![0u8; crate::framing::HEADER_SIZE + len as usize];
    frame[..crate::framing::HEADER_SIZE].copy_from_slice(&header);
    reader
        .read_exact(&mut frame[crate::framing::HEADER_SIZE..])
        .await
        .map_err(TransportError::Io)?;
    Ok(frame)
}

/// Take one complete frame's bytes out of `buf` — or report that more
/// bytes are needed, or reject a declared payload above the protocol
/// maximum.
///
/// The buffer keeps any trailing partial frame for the next call, so a
/// caller pairs this with a cancel-safe read: tokio documents `read_buf`
/// into a caller-owned buffer as cancel-safe (bytes already read stay in
/// the buffer when the read is cancelled). Feed every read into the same
/// buffer and pull frames out between reads, and a frame split across a
/// cancelled read is reassembled — the pairing a `tokio::select!` worker
/// needs, where [`read_frame_from`] (two `read_exact` calls) loses a
/// half-read frame to a losing race. [`Transport::read_frame`] stays the
/// sequential single-frame path.
pub fn take_frame(buf: &mut Vec<u8>) -> Result<Option<Vec<u8>>, TransportError> {
    if buf.len() < crate::framing::HEADER_SIZE {
        return Ok(None); // header not complete yet
    }
    // magic[0..4] | command[4..16] | length[16..20 LE] | checksum[20..24]
    let len = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
    if len > MAX_PAYLOAD {
        return Err(TransportError::PayloadTooLarge {
            len,
            max: MAX_PAYLOAD,
        });
    }
    let total = crate::framing::HEADER_SIZE + len as usize;
    if buf.len() < total {
        return Ok(None); // payload not complete yet
    }
    Ok(Some(buf.drain(..total).collect()))
}

/// Spare room [`FrameReader::read_target`] guarantees before each read.
const READ_SPARE: usize = 64 * 1024;
/// Consumed bytes at the front that force a compaction on the next read.
const COMPACT_AT: usize = 64 * 1024;
/// A buffer whose capacity grew past this (a frame over 1 MiB went
/// through it) is shrunk back to [`READ_SPARE`] once it is empty.
const LARGE_FRAME: usize = 1024 * 1024;

/// The cancel-safe read buffer of a long-lived peer session (finding 043).
///
/// The same contract as the free [`take_frame`] — feed every read into
/// [`FrameReader::read_target`], pull frames out between reads — but frames
/// leave through a cursor instead of `drain(..total)`, so a burst of tiny
/// frames behind a large one costs one copy per frame, not one move of the
/// whole remaining buffer each. The buffer compacts only when it is mostly
/// consumed (or the consumed front passes 64 KiB) and shrinks back after a
/// large frame. Every frame header must carry this network's magic.
#[derive(Debug)]
pub struct FrameReader {
    buf: Vec<u8>,
    start: usize,
    magic: [u8; 4],
    /// Bytes moved by removing the consumed front (every such move goes
    /// through [`FrameReader::shift_front`]): the deterministic work count
    /// behind the linear-time test (P6-G18-R, no wall-clock assert).
    moved: u64,
}

impl FrameReader {
    /// An empty reader for frames carrying `magic`.
    pub fn new(magic: [u8; 4]) -> Self {
        Self {
            buf: Vec::with_capacity(READ_SPARE),
            start: 0,
            magic,
            moved: 0,
        }
    }

    /// Remove the first `n` bytes, counting the bytes that shift down.
    /// Every removal from the front must go through here, so
    /// [`FrameReader::bytes_moved`] sees a per-frame `drain` regression.
    fn shift_front(&mut self, n: usize) {
        self.moved += (self.buf.len() - n) as u64;
        self.buf.drain(..n);
    }

    /// Total bytes moved by front compaction so far (linear-time tests:
    /// amortized O(stream length), never O(frames x buffer)).
    pub fn bytes_moved(&self) -> u64 {
        self.moved
    }

    /// The buffer to read into next (`read_buf(reader.read_target())`).
    ///
    /// Compacts the consumed front first when it is at least half the
    /// buffer or at least 64 KiB (the caller drains every complete frame
    /// before reading, so at most one partial frame moves), shrinks the
    /// buffer back after a large frame once it is empty, and guarantees
    /// spare capacity for the rest of the frame in progress (at least
    /// 64 KiB): a full `Vec` would make `read_buf` report 0 bytes on a
    /// live peer (a false EOF).
    pub fn read_target(&mut self) -> &mut Vec<u8> {
        if self.start > 0 && (self.start >= self.buf.len() / 2 || self.start >= COMPACT_AT) {
            self.shift_front(self.start);
            self.start = 0;
        }
        if self.buf.is_empty() && self.buf.capacity() > LARGE_FRAME {
            self.buf.shrink_to(READ_SPARE);
        }
        // Room for the rest of the frame in progress (one allocation for a
        // large frame instead of doubling past it), never less than
        // READ_SPARE.
        let pending = &self.buf[self.start..];
        let mut want = READ_SPARE;
        if pending.len() >= crate::framing::HEADER_SIZE {
            let len = u32::from_le_bytes([pending[16], pending[17], pending[18], pending[19]]);
            if len <= MAX_PAYLOAD {
                let total = crate::framing::HEADER_SIZE + len as usize;
                want = want.max(total.saturating_sub(pending.len()));
            }
        }
        if self.buf.capacity() - self.buf.len() < want {
            self.buf.reserve_exact(want);
        }
        &mut self.buf
    }

    /// Bytes buffered but not yet taken as a frame (a partial frame).
    pub fn pending(&self) -> usize {
        self.buf.len() - self.start
    }

    /// The buffer's current capacity in bytes (memory-bound tests).
    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    /// Take the next complete frame's bytes, report that more bytes are
    /// needed, or reject a frame with another network's magic
    /// ([`TransportError::BadMagic`]) or a declared payload above the
    /// protocol maximum ([`TransportError::PayloadTooLarge`]).
    pub fn take_frame(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        let avail = &self.buf[self.start..];
        if avail.len() >= 4 && avail[..4] != self.magic {
            return Err(TransportError::BadMagic {
                got: [avail[0], avail[1], avail[2], avail[3]],
            });
        }
        if avail.len() < crate::framing::HEADER_SIZE {
            return Ok(None); // header not complete yet
        }
        // magic[0..4] | command[4..16] | length[16..20 LE] | checksum[20..24]
        let len = u32::from_le_bytes([avail[16], avail[17], avail[18], avail[19]]);
        if len > MAX_PAYLOAD {
            return Err(TransportError::PayloadTooLarge {
                len,
                max: MAX_PAYLOAD,
            });
        }
        let total = crate::framing::HEADER_SIZE + len as usize;
        if avail.len() < total {
            return Ok(None); // payload not complete yet
        }
        let frame = avail[..total].to_vec();
        self.start += total;
        if self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
        Ok(Some(frame))
    }
}

impl Transport {
    /// Read exactly one complete frame from the peer.
    pub async fn read_frame(&mut self) -> Result<Vec<u8>, TransportError> {
        match self {
            Transport::Direct(s) => read_frame_from(s).await,
            Transport::Socks5(s) => read_frame_from(s).await,
        }
    }

    /// Write a serialized frame (header + payload) to the peer.
    pub async fn write_frame(&mut self, frame: &Frame) -> Result<(), TransportError> {
        let bytes = frame.encode();
        match self {
            Transport::Direct(s) => s.write_all(&bytes).await.map_err(TransportError::Io),
            Transport::Socks5(s) => s.write_all(&bytes).await.map_err(TransportError::Io),
        }
    }

    /// The local side of the socket, when known (direct TCP). Behind a
    /// SOCKS5 proxy the kernel-local address is the proxy socket, not the
    /// peer's address, so this returns `None` there (no misleading data).
    pub fn local_endpoint(&self) -> Option<SocketAddr> {
        match self {
            Transport::Direct(s) => s.local_addr().ok(),
            Transport::Socks5(_) => None,
        }
    }

    /// The connected peer's address, when meaningful: for a direct
    /// connection this is the peer itself; behind a proxy it is the proxy
    /// socket, which is not the peer — so `None` there.
    pub fn peer_endpoint(&self) -> Option<SocketAddr> {
        match self {
            Transport::Direct(s) => s.peer_addr().ok(),
            Transport::Socks5(_) => None,
        }
    }
}

/// Delegate tokio's I/O traits to the inner stream so
/// [`crate::peer::handshake::Handshake`] (generic over `AsyncRead + AsyncWrite`)
/// can drive either transport without duplicating framing.
impl AsyncRead for Transport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        match this {
            Transport::Direct(s) => Pin::new(s).poll_read(cx, buf),
            Transport::Socks5(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Transport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        match this {
            Transport::Direct(s) => Pin::new(s).poll_write(cx, buf),
            Transport::Socks5(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        match this {
            Transport::Direct(s) => Pin::new(s).poll_flush(cx),
            Transport::Socks5(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        match this {
            Transport::Direct(s) => Pin::new(s).poll_shutdown(cx),
            Transport::Socks5(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::{Command, names};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    const TEST_MAGIC: [u8; 4] = [0x70, 0x8d, 0x8e, 0x8f];

    /// P6-X102: an IP address (v4 or v6) is capped, a shorter budget stands,
    /// and a host name keeps the caller's budget for its DNS lookup.
    #[test]
    fn a_direct_connect_to_an_ip_address_is_capped() {
        let ten = Duration::from_secs(10);
        for (host, budget, want) in [
            ("203.0.113.7", ten, DIRECT_CONNECT_MAX),
            ("2001:db8::7", ten, DIRECT_CONNECT_MAX),
            (
                "203.0.113.7",
                Duration::from_secs(1),
                Duration::from_secs(1),
            ),
            ("seed.example.org", ten, ten),
        ] {
            assert_eq!(direct_budget(host, budget), want, "{host}");
        }
    }

    /// P6-X149: whether the kernel sends each frame of `t` at once.
    fn no_delay(t: &Transport) -> bool {
        match t {
            Transport::Direct(s) => s.nodelay(),
            Transport::Socks5(s) => s.nodelay(),
        }
        .expect("nodelay")
    }

    /// One-shot SOCKS5 proxy that *then plays the target host* on the same
    /// socket (RFC 1928, no-auth method — the `tokio-socks` 0.5.3 no-auth
    /// path). Returns the raw CONNECT request it saw plus the bytes the
    /// client wrote back once the tunnel was open.
    async fn run_socks5_mock(
        stream: TcpStream,
        reply_bytes: Vec<u8>,
        expect_client_bytes: usize,
    ) -> (Vec<u8>, Vec<u8>) {
        let mut stream = stream;
        // Greeting: 05 01 00 (one method offered: no-auth).
        let mut greeting = [0u8; 3];
        stream
            .read_exact(&mut greeting)
            .await
            .expect("greeting read");
        assert_eq!(greeting, [5, 1, 0]);
        stream.write_all(&[5, 0]).await.expect("greeting reply");
        // CONNECT request: 05 01 00 ATYP …
        let mut head = [0u8; 4];
        stream.read_exact(&mut head).await.expect("connect head");
        assert_eq!(&head[..3], &[5, 1, 0], "malformed connect request");
        let mut addr_bytes: Vec<u8> = Vec::new();
        match head[3] {
            1 => {
                let mut ip = [0u8; 4]; // IPv4
                stream.read_exact(&mut ip).await.expect("ipv4 addr");
                addr_bytes.extend_from_slice(&ip);
            }
            4 => {
                let mut ip = [0u8; 16]; // IPv6
                stream.read_exact(&mut ip).await.expect("ipv6 addr");
                addr_bytes.extend_from_slice(&ip);
            }
            3 => {
                // Domain target (ATYP 3): 1 length byte + name. This is
                // what proves DNS goes to the proxy, not the client.
                let mut len = [0u8; 1];
                stream.read_exact(&mut len).await.expect("domain len");
                let mut name = vec![0u8; len[0] as usize];
                stream.read_exact(&mut name).await.expect("domain name");
                addr_bytes.extend_from_slice(&len);
                addr_bytes.extend_from_slice(&name);
            }
            other => panic!("unexpected ATYP {other}"),
        }
        let mut port = [0u8; 2];
        stream.read_exact(&mut port).await.expect("target port");
        let connect_request = [&head[..], &addr_bytes[..], &port[..]].concat();
        // Success reply; bound address 0.0.0.0:0.
        stream
            .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
            .await
            .expect("connect reply");
        // From here the socket *is* the target host.
        stream.write_all(&reply_bytes).await.expect("target reply");
        let mut client_bytes = vec![0u8; expect_client_bytes];
        stream
            .read_exact(&mut client_bytes)
            .await
            .expect("client frame");
        (connect_request, client_bytes)
    }

    /// SOCKS5 flow against a localhost mock (no real proxy): the no-auth
    /// exchange succeeds, the target arrives in the form the host demands,
    /// and frames flow through the tunnel byte-identically.
    ///
    /// `tokio-socks` sends IP-literal hosts as numeric targets (ATYP 1/4)
    /// and everything else as a DOMAIN target (ATYP 3) — the proxy resolves
    /// it, so DNS never leaks locally in either case.
    async fn run_socks5_flow(host: &str, expect_domain: bool) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let proxy_addr = listener.local_addr().expect("local addr");

        // The frame the mock "target" sends back once the tunnel is open.
        let reply_frame = Frame::new(
            TEST_MAGIC,
            Command::new(names::PONG).expect("pong cmd"),
            b"nonce".to_vec(),
        )
        .expect("reply frame");

        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let out = run_socks5_mock(stream, reply_frame.encode(), 32).await;
            tx.send(out).expect("report mock result");
        });

        let ep = Endpoint::new(host, proxy_addr.port());
        let written = tokio::time::timeout(Duration::from_secs(10), async {
            let mut t = connect(&ep, Proxy::Socks5(proxy_addr), Duration::from_secs(5))
                .await
                .expect("connect via socks5");
            assert!(no_delay(&t), "P6-X149: the socket to the proxy");
            let bytes = t.read_frame().await.expect("read frame via proxy");
            let f = Frame::decode(&bytes).expect("decode frame from mock target");
            assert_eq!(f.command.as_str(), names::PONG);
            assert_eq!(f.payload, b"nonce");
            // Write a ping frame back through the tunnel.
            let out = Frame::new(
                TEST_MAGIC,
                Command::new(names::PING).expect("ping cmd"),
                vec![9u8; 8],
            )
            .expect("ping frame");
            t.write_frame(&out).await.expect("write frame via proxy");
            out.encode()
        })
        .await
        .expect("socks5 mock exchange timed out");

        let (connect_request, client_bytes) = rx.await.expect("mock reported");
        assert_eq!(connect_request[0..3], [5, 1, 0]);

        if expect_domain {
            // DOMAIN target (ATYP 3) carrying the hostname verbatim: the
            // proxy — not this process — resolves it.
            assert_eq!(connect_request[3], 3, "expected a domain (ATYP 3) target");
            let len = connect_request[4] as usize;
            assert_eq!(&connect_request[5..5 + len], host.as_bytes());
            let port = u16::from_be_bytes([connect_request[5 + len], connect_request[6 + len]]);
            assert_eq!(port, proxy_addr.port());
        } else {
            // Numeric IPv4 target (ATYP 1): nothing left to resolve.
            assert_eq!(connect_request[3], 1, "expected an IPv4 (ATYP 1) target");
            assert_eq!(&connect_request[4..8], &[127, 0, 0, 1]);
            assert_eq!(
                u16::from_be_bytes([connect_request[8], connect_request[9]]),
                proxy_addr.port()
            );
        }

        // And the frame the "peer" saw is byte-identical to our encoding.
        assert_eq!(client_bytes, written);
    }

    #[tokio::test]
    async fn socks5_connect_ip_literal_target() {
        run_socks5_flow("127.0.0.1", false).await;
    }

    #[tokio::test]
    async fn socks5_connect_domain_target() {
        // A real hostname (the mock ignores it after the CONNECT reply, so
        // no network lookup happens anywhere).
        run_socks5_flow("node.raptoreum.com", true).await;
    }

    /// Direct TCP (no proxy): frame round-trip over a loopback listener.
    #[tokio::test]
    async fn direct_tcp_frame_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");

        let reply = Frame::new(
            TEST_MAGIC,
            Command::new(names::PONG).expect("pong cmd"),
            b"alive".to_vec(),
        )
        .expect("reply frame");
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.expect("accept");
            s.write_all(&reply.encode()).await.expect("reply write");
            let mut buf = vec![0u8; 24 + 8];
            let got = s.read_exact(&mut buf).await.map(|_| buf);
            tx.send(got).expect("report client bytes");
        });

        let ep = Endpoint::new("127.0.0.1", addr.port());
        let written = tokio::time::timeout(Duration::from_secs(10), async {
            let mut t = connect(&ep, Proxy::None, Duration::from_secs(5))
                .await
                .expect("direct connect");
            assert!(no_delay(&t), "P6-X149: the socket to the peer");
            assert_eq!(t.peer_endpoint(), Some(addr));
            let bytes = t.read_frame().await.expect("read frame");
            let f = Frame::decode(&bytes).expect("decode");
            assert_eq!(f.command.as_str(), names::PONG);
            let out = Frame::new(
                TEST_MAGIC,
                Command::new(names::PING).expect("ping cmd"),
                vec![7u8; 8],
            )
            .expect("ping frame");
            t.write_frame(&out).await.expect("write frame");
            out.encode()
        })
        .await
        .expect("direct roundtrip timed out");

        let got = rx.await.expect("mock reported").expect("client bytes read");
        assert_eq!(got, written);
    }

    /// `Endpoint::parse` rejects malformed input without panicking.
    #[test]
    fn endpoint_parse_rejects_malformed_input() {
        assert!(Endpoint::parse("no-port").is_err());
        assert!(Endpoint::parse(":10226").is_err());
        assert!(Endpoint::parse("host:notaport").is_err());
        assert!(Endpoint::parse("host:99999999").is_err());
        let ep = Endpoint::parse("127.0.0.1:19899").expect("valid endpoint");
        assert_eq!(ep.host, "127.0.0.1");
        assert_eq!(ep.port, 19899);
        assert_eq!(ep.to_string(), "127.0.0.1:19899");
    }
}
