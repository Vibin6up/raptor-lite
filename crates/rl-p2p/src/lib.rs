//! # rl-p2p — P2P wire message codecs
//!
//! Message framing (`magic | command[12] | length | checksum | payload`,
//! spec 10-p2p-messages §3.10) plus payload codecs for every message
//! raptor-lite speaks: session (`version`/`verack`/`ping`/`pong`/`addr`/
//! `getaddr`/`reject`), block/tx propagation (`inv`/`getdata`/`notfound`/
//! `getblocks`/`getheaders`/`headers`/`sendheaders`/`mempool`/`tx`/
//! `merkleblock`/BIP37 filters), and Raptoreum extensions
//! (`getmnlistd`/`mnlistdiff` spec 08, `getsporks`/`spork` spec 07,
//! `clsig` spec 09, `islock`/`isdlock`).
//!
//! **Lossless pass-through.** Any command not implemented here decodes to
//! [`payload::Payload::Unknown`] with the raw payload preserved, so
//! `decode(raw) → encode() == raw` holds byte-identically ("politely
//! ignore", spec 10 §3.10). No error is raised for unknown commands.
//!
//! [`peer`] carries the live wire: P2-A1-1 landed tokio TCP / SOCKS5
//! transport plus the `version`/`verack` handshake and ping/pong liveness,
//! generic over streams so it runs on a socket or an in-memory test pipe;
//! P2-A1-2 landed peer management — `PeerManager` (8 outbound slots, /16
//! diversity, scoring, 24-hour bans, 10-second stall detection), the
//! `AddressStore` trait with an in-memory impl, and the embedded curated
//! seed list (`cargo xtask gen-seeds` regenerates it).

#![forbid(unsafe_code)]

pub mod cmd;
pub mod cs;
pub mod discovery;
pub mod finality;
pub mod framing;
pub mod mn;
pub mod payload;
pub mod peer;
pub mod pmt;
pub mod session;
pub mod spork;

pub use cmd::{Command, names};
pub use discovery::{
    FilterAdd, FilterClear, FilterLoad, GetBlocks, GetHeaders, Inv, InvType, MerkleBlock,
};
pub use finality::{Clsig, IsLock, IsLockPayload, IsdLock};
pub use framing::{
    CHECKSUM_SIZE, COMMAND_SIZE, Frame, FrameError, HEADER_SIZE, MAGIC_SIZE, MAX_PAYLOAD,
};
pub use mn::{
    CbTx, DynamicBitset, FinalCommitment, GetMnListD, MnListDiff, QuorumRef, QuorumUpdateVote,
    QuorumUpdateVoteVec, SmlEntry,
};
pub use payload::Payload;
pub use pmt::PartialMerkleTree;
pub use session::{Address, CService, Reject, Version};
pub use spork::{GetSporks, Spork};
