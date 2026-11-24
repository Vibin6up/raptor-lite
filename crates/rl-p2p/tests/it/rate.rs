//! P6-V40c (finding 043b): the unsolicited-traffic rule, driven by scripted
//! frame sequences on a manual clock (deterministic: no wall-clock reads).
//!
//! - a peer over N frames or M bytes per second is dropped, one just under
//!   it is kept, window after window;
//! - an honest 2,000-header burst during sync (after our `getheaders`) is
//!   never counted, and neither are replies to our own `getdata`, `ping`
//!   and `mempool`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use rl_p2p::peer::rate::{
    Clock, MAX_INV_ENTRIES, ManualClock, RateLimit, UNSOLICITED_BYTES_PER_SEC,
    UNSOLICITED_FRAMES_PER_SEC, UnsolicitedGuard,
};

const HEADER: usize = 24;

/// A compact-size count prefix.
fn compact(n: usize) -> Vec<u8> {
    match n {
        0..=0xfc => vec![n as u8],
        0xfd..=0xffff => {
            let mut v = vec![0xfd];
            v.extend_from_slice(&(n as u16).to_le_bytes());
            v
        }
        _ => {
            let mut v = vec![0xfe];
            v.extend_from_slice(&(n as u32).to_le_bytes());
            v
        }
    }
}

/// A `getdata` / `inv` payload: `n` entries of `inv_type`.
fn inv_payload(inv_type: u32, n: usize) -> Vec<u8> {
    let mut p = compact(n);
    for _ in 0..n {
        p.extend_from_slice(&inv_type.to_le_bytes());
        p.extend_from_slice(&[0u8; 32]);
    }
    p
}

/// A full `headers` page: 2,000 headers (80 bytes + a zero tx count each).
fn headers_page() -> Vec<u8> {
    let mut p = compact(2_000);
    p.resize(p.len() + 2_000 * 81, 0);
    p
}

fn guard(clock: &Arc<ManualClock>) -> UnsolicitedGuard {
    UnsolicitedGuard::new(RateLimit::DEFAULT, Clock::Manual(Arc::clone(clock)))
}

/// N frames a second is kept for several windows; N + 1 inside one window
/// is dropped on the (N + 1)th frame.
#[test]
fn frames_over_the_rate_drop_just_under_is_kept() {
    let clock = ManualClock::new();
    let mut g = guard(&clock);
    let n = UNSOLICITED_FRAMES_PER_SEC;
    for window in 0..3 {
        for i in 0..n {
            assert!(
                g.on_received("junk", &[], HEADER).is_ok(),
                "frame {i} of window {window} is within N = {n}"
            );
        }
        clock.advance(Duration::from_secs(1));
    }

    let clock = ManualClock::new();
    let mut g = guard(&clock);
    for i in 0..n {
        assert!(g.on_received("junk", &[], HEADER).is_ok(), "frame {i}");
    }
    let err = g
        .on_received("junk", &[], HEADER)
        .expect_err("frame N + 1 inside one second is over the rate");
    assert_eq!(err.frames, n + 1);
    assert!(
        err.to_string()
            .contains("unsolicited traffic over the rate")
    );
}

/// M bytes a second is kept for several windows; one byte more is dropped.
#[test]
fn bytes_over_the_rate_drop_just_under_is_kept() {
    let m = usize::try_from(UNSOLICITED_BYTES_PER_SEC).expect("M fits usize");
    let clock = ManualClock::new();
    let mut g = guard(&clock);
    for _ in 0..3 {
        assert!(g.on_received("addr", &[], m / 2).is_ok());
        assert!(
            g.on_received("addr", &[], m - m / 2).is_ok(),
            "exactly M is kept"
        );
        clock.advance(Duration::from_secs(1));
    }
    assert!(g.on_received("addr", &[], m).is_ok());
    let err = g
        .on_received("addr", &[], 1)
        .expect_err("M + 1 bytes inside one second is over the rate");
    assert_eq!(err.bytes, UNSOLICITED_BYTES_PER_SEC + 1);
}

/// A sync's header burst — page after full page, far over M inside one
/// second — is never counted once the session asked with `getheaders`;
/// the same pages unasked are counted (and dropped).
#[test]
fn honest_header_burst_during_sync_is_not_counted() {
    let page = headers_page();
    let wire = HEADER + page.len();
    let clock = ManualClock::new();
    let mut g = guard(&clock);
    for i in 0..50 {
        // A sync session asks for each page.
        g.on_sent("getheaders", &[]);
        assert!(
            g.on_received("headers", &page, wire).is_ok(),
            "page {i} answers our getheaders"
        );
    }

    let clock = ManualClock::new();
    let mut g = guard(&clock);
    let dropped = (0..50).any(|_| g.on_received("headers", &page, wire).is_err());
    assert!(dropped, "unasked header pages are unsolicited traffic");
}

/// Replies to our own requests are never counted: the merkleblocks, txs and
/// tx locks of a filtered-block `getdata` (Core pushes each matched tx's
/// `islock` after the txs), the `notfound`s, one `pong` per `ping`,
/// and Core's `mempool` reply pages (full pages, closed by a short page).
#[test]
fn replies_to_our_own_requests_are_not_counted() {
    // Unasked, a tx counts (no getdata sent yet).
    let mut probe = guard(&ManualClock::new());
    for _ in 0..UNSOLICITED_FRAMES_PER_SEC {
        assert!(probe.on_received("tx", &[], HEADER + 60).is_ok());
    }
    assert!(probe.on_received("tx", &[], HEADER + 60).is_err());

    // getdata for 500 filtered blocks: 500 merkleblocks + 2,000 txs +
    // 2,000 islocks + 500 notfounds inside one second, all uncounted.
    let mut g = guard(&ManualClock::new());
    g.on_sent("getdata", &inv_payload(3, 500));
    for _ in 0..500 {
        assert!(g.on_received("merkleblock", &[], HEADER + 200).is_ok());
        for _ in 0..4 {
            assert!(g.on_received("tx", &[], HEADER + 60).is_ok());
        }
        for _ in 0..4 {
            assert!(g.on_received("islock", &[], HEADER + 220).is_ok());
        }
        assert!(g.on_received("notfound", &[], HEADER + 37).is_ok());
    }
    // A lock was not asked for: an `islock` still counts.
    let mut lockless = guard(&ManualClock::new());
    lockless.on_sent("getdata", &inv_payload(1, 1));
    for _ in 0..UNSOLICITED_FRAMES_PER_SEC {
        assert!(lockless.on_received("islock", &[], HEADER + 200).is_ok());
    }
    assert!(lockless.on_received("islock", &[], HEADER + 200).is_err());

    // Each ping admits one pong; further pongs count.
    let mut pg = guard(&ManualClock::new());
    for _ in 0..3 {
        pg.on_sent("ping", &[0u8; 8]);
    }
    for _ in 0..3 {
        assert!(pg.on_received("pong", &[0u8; 8], HEADER + 8).is_ok());
    }
    for _ in 0..UNSOLICITED_FRAMES_PER_SEC {
        assert!(pg.on_received("pong", &[0u8; 8], HEADER + 8).is_ok());
    }
    assert!(
        pg.on_received("pong", &[0u8; 8], HEADER + 8).is_err(),
        "unasked pongs count"
    );

    // mempool: three full 50,000-entry pages (1.8 MB each, over M) then a
    // short page are the reply; the next inv is an announcement and counts.
    let full = inv_payload(1, usize::try_from(MAX_INV_ENTRIES).expect("fits"));
    let short = inv_payload(1, 10);
    let mut mp = guard(&ManualClock::new());
    mp.on_sent("mempool", &[]);
    for _ in 0..3 {
        assert!(mp.on_received("inv", &full, HEADER + full.len()).is_ok());
    }
    assert!(mp.on_received("inv", &short, HEADER + short.len()).is_ok());
    assert!(
        mp.on_received("inv", &full, HEADER + full.len()).is_err(),
        "after the short page an inv page is unsolicited (and 1.8 MB > M)"
    );
}
