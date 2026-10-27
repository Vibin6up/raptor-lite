//! GhostRider throughput benchmark (P0-02 — feeds ADR-0002's PoW policy
//! constants). Hashes a realistic, rotating header for ~`SECS` seconds per
//! thread and reports hashes/s.
//!
//! Usage: `cargo run -p rl-ghostrider --example gr_bench [threads]`
//! (default: 1 thread). Each thread uses a distinct nonce so no two threads
//! compute identical work.

use std::thread;
use std::time::{Duration, Instant};

use rl_ghostrider::pow_hash;

const SECS: u64 = 10;

fn synthetic_header(tag: u8) -> [u8; 80] {
    let mut h = [0u8; 80];
    h[0..4].copy_from_slice(&0x2000_0000u32.to_le_bytes()); // Dash-fork-era version
    for (i, b) in h[4..36].iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(7).wrapping_add(tag);
    }
    h[36..68].copy_from_slice(&[0x42u8; 32]); // merkle root filler
    h[68..72].copy_from_slice(&1_700_000_000u32.to_le_bytes());
    h[72..76].copy_from_slice(&0x2000_1fff_u32.to_le_bytes());
    h[76..80].copy_from_slice(&(tag as u32).to_le_bytes());
    h
}

fn main() {
    let threads: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let threads = threads.clamp(1, 16);

    // Warm-up (single thread) so page faults / caches don't skew the run.
    let mut base = synthetic_header(0xff);
    for _ in 0..256 {
        base[76] ^= 1;
        pow_hash(&base);
    }

    let started = Instant::now();
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            thread::spawn(move || {
                let mut h = synthetic_header(t as u8);
                let mut n = 0u64;
                let deadline = started + Duration::from_secs(SECS);
                loop {
                    h[76] = h[76].wrapping_add(1);
                    pow_hash(&h);
                    n += 1;
                    if Instant::now() >= deadline {
                        return n;
                    }
                }
            })
        })
        .collect();
    let mut total = 0u64;
    for h in handles {
        match h.join() {
            Ok(n) => total += n,
            Err(_) => panic!("bench thread panicked"),
        }
    }
    let dt = started.elapsed();
    let per_thread = total as f64 / threads as f64;
    println!(
        "bench: {total} headers in {:.2}s over {threads} thread(s) => {:.1} hashes/s total, {:.2} hashes/s per thread",
        dt.as_secs_f64(),
        total as f64 / dt.as_secs_f64(),
        per_thread / dt.as_secs_f64()
    );
}
