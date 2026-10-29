//! Live P2P wire for the P1-A3 codecs (P2-A1-1, PLAN §5.3).
//!
//! Two layers, both generic over `tokio::io` streams so production uses
//! [`transport::Transport`] and tests use an in-memory pipe:
//!
//! * [`transport`] — the byte channel: tokio TCP connect, direct or through
//!   a SOCKS5 proxy (`tokio-socks`; DNS resolves proxy-side, no local DNS
//!   leak). Frames are just byte runs moved through this layer — validation
//!   stays in [`crate::framing`].
//! * [`handshake`] — the `version`/`verack` exchange plus ping/pong
//!   liveness (spec 10 §3.10): wrong magic, old protocol versions, and
//!   truncated payloads are rejected before the connection is usable.

pub mod handshake;
pub mod transport;
