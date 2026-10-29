//! Argon2id KDF for the vault key (PLAN §6.2; final values in ADR-0005).
//!
//! Parameters: **m = 32 MiB, t = 1, p = 1**, Argon2id version 0x13, 32-byte
//! output. PLAN §6.2 proposed m = 64 MiB / t = 3 as the starting point and
//! set a < 1 s unlock budget on this machine; the measured unlock for the
//! proposed parameters was ~3.5 s (debug profile), so the final values were
//! lowered to m = 32 MiB / t = 1 (~0.6 s measured). Memory cost dominates
//! offline attack cost for Argon2id, and 32 MiB stays above the OWASP
//! minimum memory cost for password hashing. See ADR-0005 for the measured
//! numbers and the trade-off. The derived key is `Zeroizing` — wiped on
//! drop. A 16-byte random salt is generated per store operation and stored
//! in the blob envelope (never reused).

use zeroize::Zeroizing;

use crate::error::VaultError;

/// Memory cost in KiB (32 MiB — final value, ADR-0005).
pub const ARGON2_MEMORY_KIB: u32 = 32_768;
/// Number of iterations (final value, ADR-0005).
pub const ARGON2_TIME: u32 = 1;
/// Degree of parallelism.
pub const ARGON2_PARALLELISM: u32 = 1;
/// KDF output length in bytes (XChaCha20-Poly1305 key size).
pub const KEY_LEN: usize = 32;
/// KDF salt length in bytes.
pub const SALT_LEN: usize = 16;

fn params() -> Result<argon2::Params, VaultError> {
    argon2::ParamsBuilder::new()
        .m_cost(ARGON2_MEMORY_KIB)
        .t_cost(ARGON2_TIME)
        .p_cost(ARGON2_PARALLELISM)
        .output_len(KEY_LEN)
        .build()
        .map_err(|_| VaultError::KdfParams)
}

/// Derive the 32-byte vault key from `password` and `salt`.
pub fn derive_key(password: &[u8], salt: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>, VaultError> {
    let argon2 = argon2::Argon2::new(
        argon2::Algorithm::Argon2id,
        argon2::Version::V0x13,
        params()?,
    );
    let mut key = Zeroizing::new([0_u8; KEY_LEN]);
    argon2.hash_password_into(password, salt, &mut *key)?;
    Ok(key)
}

/// Measure a full KDF run (`runs` times) and return (median, max) in
/// milliseconds. Uses a fixed dummy input — measurement only, no secrets.
/// Feeds the unlock-time number recorded in ADR-0005 (PLAN §6.2 budget:
/// target < 1 s on this machine; final parameters chosen to hold it).
pub fn measure_unlock(runs: usize) -> (f64, f64) {
    let salt = [7_u8; SALT_LEN];
    let mut samples: Vec<f64> = Vec::with_capacity(runs);
    for _ in 0..runs {
        let start = std::time::Instant::now();
        let _key = derive_key(b"timing-probe-password", &salt);
        samples.push(start.elapsed().as_secs_f64() * 1_000.0);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = samples[samples.len() / 2];
    let max = samples[samples.len() - 1];
    (median, max)
}
