//! Peer subsystem (PLAN §5.3): transport, handshake, and peer management.
//!
//! P2-A1-1 landed the wire-facing half, both generic over `tokio::io`
//! streams so production uses [`transport::Transport`] and tests use an
//! in-memory pipe:
//!
//! * [`transport`] — the byte channel: tokio TCP connect, direct or through
//!   a SOCKS5 proxy (`tokio-socks`; DNS resolves proxy-side, no local DNS
//!   leak). Frames are just byte runs moved through this layer — validation
//!   stays in [`crate::framing`].
//! * [`handshake`] — the `version`/`verack` exchange plus ping/pong
//!   liveness (spec 10 §3.10): wrong magic, old protocol versions, and
//!   truncated payloads are rejected before the connection is usable.
//!
//! P2-A1-2 landed the management half (PLAN §5.3, §3.14):
//!
//! * [`manager`] — `PeerManager`: 8 outbound slots, /16 diversity
//!   (enforced), scoring, 24-hour bad-data bans with recorded reasons, and
//!   10-second stall detection on requested ranges.
//! * [`address`] — the `AddressStore` trait (load/save known peers with
//!   score and ban state) plus the in-memory implementation; the sqlite
//!   implementation is P2-A5-1 (it owns the restart-persistence test).
//! * [`seeds`] — the committed curated seed list, embedded via
//!   `include_str!`, and the spec-01 DNS seeds.
//!
//! P6-V40c (finding 043b):
//!
//! * [`rate`] — the unsolicited-traffic rule of a long-lived session: N
//!   frames / M bytes per second of commands the wallet did not ask for.

pub mod address;
pub mod handshake;
pub mod manager;
pub mod rate;
pub mod seeds;
pub mod transport;
