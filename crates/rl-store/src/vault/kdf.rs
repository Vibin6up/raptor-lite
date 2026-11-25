//! Argon2id KDF for the vault key (PLAN §6.2; final values in ADR-0005).
//!
//! Parameters: **m = 64 MiB, t = 3, p = 1**, Argon2id version 0x13, 32-byte
//! output — exactly the values PLAN §6.2 proposed. P2-B1 briefly lowered
//! these to 32 MiB / t = 1 on an unoptimized (debug-profile) ~3.5 s
//! measurement; P2-B1-F2 restored the PLAN's values because the < 1 s
//! unlock budget applies to the shipped release build, and the root
//! `Cargo.toml` now overrides `opt-level = 3` for `argon2`/`blake2` so the
//! gate's dev-profile number stays representative (the rest of the
//! workspace remains a debug build). Memory cost dominates offline attack
//! cost for Argon2id, and 64 MiB stays above the OWASP minimum memory cost
//! for password hashing. See ADR-0005 for the measured numbers. The derived
//! key is `Zeroizing` — wiped on drop. A 16-byte random salt is generated
//! per store operation and stored in the blob envelope (never reused).
//!
//! Every envelope records the parameters that encrypted it (the v2 header,
//! see [`super::blob`]), and the decode path derives with the recorded
//! parameters ([`derive_key_with`]). Blob-supplied parameters are validated
//! ([`KdfParams::validate`]) before any KDF run, so hostile values fail
//! with typed [`crate::error::VaultError::KdfParams`] instead of panicking
//! or allocating a huge memory pool (AGENTS rule 5).

use zeroize::Zeroizing;

use crate::error::VaultError;

/// Memory cost in KiB (64 MiB — PLAN §6.2, final value, ADR-0005).
pub const ARGON2_MEMORY_KIB: u32 = 65_536;
/// Number of iterations (PLAN §6.2, final value, ADR-0005).
pub const ARGON2_TIME: u32 = 3;
/// Degree of parallelism.
pub const ARGON2_PARALLELISM: u32 = 1;
/// KDF output length in bytes (XChaCha20-Poly1305 key size).
pub const KEY_LEN: usize = 32;
/// KDF salt length in bytes.
pub const SALT_LEN: usize = 16;

/// Memory-cost ceiling for blob-recorded parameters (256 MiB in KiB): a
/// hostile blob must never be able to trigger a large allocation before the
/// tag check (Fable: tightened from 1 GiB — the defaults stay at 64 MiB).
const MAX_MEMORY_KIB: u32 = 262_144;
/// Iteration ceiling for blob-recorded parameters.
const MAX_TIME: u32 = 8;
/// Parallelism ceiling for blob-recorded parameters.
const MAX_PARALLELISM: u32 = 4;

/// The KDF parameters that produced a given key. The v2 blob envelope
/// records these in its header so the wallet always decrypts with the
/// exact cost the store used — and so the parameters can evolve across
/// versions without breaking older vaults.
#[derive(Debug, Clone, Copy)]
pub struct KdfParams {
    /// Memory cost in KiB.
    pub m_kib: u32,
    /// Number of iterations.
    pub t: u32,
    /// Degree of parallelism.
    pub p: u32,
}

impl KdfParams {
    /// The current build-time constants (PLAN §6.2 / ADR-0005).
    pub const fn current() -> Self {
        Self {
            m_kib: ARGON2_MEMORY_KIB,
            t: ARGON2_TIME,
            p: ARGON2_PARALLELISM,
        }
    }

    /// Reject parameters that would over-allocate or that the `argon2`
    /// crate refuses to build. Call before any KDF run on untrusted
    /// (blob-supplied) input: on success the parameters are safe to hand
    /// to `derive_key_with`.
    pub fn validate(&self) -> Result<(), VaultError> {
        if self.m_kib > MAX_MEMORY_KIB || self.t > MAX_TIME || self.p > MAX_PARALLELISM {
            return Err(VaultError::KdfParams);
        }
        self.argon2_params().map(|_| ())
    }

    /// Build the `argon2` crate's parameters for this cost profile. The
    /// crate rejects values below its own floors (memory, iterations,
    /// parallelism); any rejection maps to [`VaultError::KdfParams`].
    fn argon2_params(&self) -> Result<argon2::Params, VaultError> {
        argon2::ParamsBuilder::new()
            .m_cost(self.m_kib)
            .t_cost(self.t)
            .p_cost(self.p)
            .output_len(KEY_LEN)
            .build()
            .map_err(|_| VaultError::KdfParams)
    }
}

/// Derive the 32-byte vault key from `password` and `salt` with the
/// current constants (PLAN §6.2 / ADR-0005).
pub fn derive_key(password: &[u8], salt: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>, VaultError> {
    derive_key_with(&KdfParams::current(), password, salt)
}

/// Derive the 32-byte vault key with explicit parameters — the decode
/// path uses the parameters recorded in the blob header. Blob-supplied
/// parameters are validated first: hostile values fail with
/// [`VaultError::KdfParams`] before any KDF run — no panic, no large
/// allocation (AGENTS rule 5).
pub fn derive_key_with(
    params: &KdfParams,
    password: &[u8],
    salt: &[u8],
) -> Result<Zeroizing<[u8; KEY_LEN]>, VaultError> {
    params.validate()?;
    #[cfg(feature = "test-support")]
    count_kdf_run(params);
    let argon2 = argon2::Argon2::new(
        argon2::Algorithm::Argon2id,
        argon2::Version::V0x13,
        params.argon2_params()?,
    );
    let mut key = Zeroizing::new([0_u8; KEY_LEN]);
    argon2.hash_password_into(password, salt, &mut *key)?;
    Ok(key)
}

/// Test-support seam (P6-W34; feature `test-support`, which release builds
/// never compile in): the KDF runs [`derive_key_with`] started, per cost
/// profile `(m_kib, t, p)`. Keyed by profile so a test that stores its
/// vault under a profile of its own counts only its own runs, even while
/// other tests in the same binary derive keys in parallel.
#[cfg(feature = "test-support")]
static KDF_RUNS: std::sync::Mutex<Vec<(ProfileKey, u64)>> = std::sync::Mutex::new(Vec::new());

/// A cost profile as the run counter keys it: `(m_kib, t, p)`.
#[cfg(feature = "test-support")]
type ProfileKey = (u32, u32, u32);

#[cfg(feature = "test-support")]
fn count_kdf_run(params: &KdfParams) {
    let key = (params.m_kib, params.t, params.p);
    let mut runs = KDF_RUNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match runs.iter_mut().find(|(k, _)| *k == key) {
        Some((_, n)) => *n += 1,
        None => runs.push((key, 1)),
    }
}

/// How many KDF runs [`derive_key_with`] has started with exactly these
/// parameters in this process (test support, P6-W34; feature
/// `test-support` only).
#[cfg(feature = "test-support")]
pub fn kdf_runs_with(params: &KdfParams) -> u64 {
    let key = (params.m_kib, params.t, params.p);
    KDF_RUNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(k, _)| *k == key)
        .map_or(0, |(_, n)| *n)
}

/// Measure a full KDF run (current constants, `runs` times) and return
/// (median, max) in milliseconds. Uses a fixed dummy input — measurement
/// only, no secrets. Feeds the unlock-time number recorded in ADR-0005
/// (PLAN §6.2 budget: target < 1 s on this machine; the budget is for the
/// shipped release build).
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Fable: a tampered backup header must not force a large allocation
    /// before the tag check. 512 MiB exceeds the 256 MiB ceiling and is
    /// refused by `validate` — the same gate `derive_key_with` runs first —
    /// so no key derivation ever starts for it.
    #[test]
    fn m_512_mib_is_refused_before_any_key_derivation() {
        let hostile = KdfParams {
            m_kib: 524_288, // 512 MiB
            t: 3,
            p: 1,
        };
        let err = hostile.validate().unwrap_err();
        assert!(matches!(err, VaultError::KdfParams));
        // The public derive path applies the same gate before any KDF run.
        let salt = [7_u8; SALT_LEN];
        let err = derive_key_with(&hostile, b"password", &salt).unwrap_err();
        assert!(matches!(err, VaultError::KdfParams));
    }

    /// The tightened ceilings: 256 MiB / t = 8 / p = 4 are accepted, one
    /// step past each is refused, and the defaults (64 MiB / 3 / 1) — what
    /// existing vaults recorded — stay valid. `validate` only builds the
    /// crate params (no KDF run), so boundary checks stay cheap.
    #[test]
    fn ceilings_are_256_mib_t8_p4_and_defaults_stay_valid() {
        assert!(within_ceiling(KdfParams {
            m_kib: MAX_MEMORY_KIB,
            t: MAX_TIME,
            p: MAX_PARALLELISM,
        }));
        assert!(!within_ceiling(KdfParams {
            m_kib: MAX_MEMORY_KIB + 1,
            t: 1,
            p: 1,
        }));
        assert!(!within_ceiling(KdfParams {
            m_kib: ARGON2_MEMORY_KIB,
            t: MAX_TIME + 1,
            p: 1,
        }));
        assert!(!within_ceiling(KdfParams {
            m_kib: ARGON2_MEMORY_KIB,
            t: 1,
            p: MAX_PARALLELISM + 1,
        }));
        assert!(within_ceiling(KdfParams::current()));
    }

    /// `validate` accepts `p` exactly at the ceiling (the argon2 crate
    /// accepts up to u32::MAX, so this pins OUR ceiling, not the crate's).
    #[test]
    fn p_at_ceiling_accepted() {
        assert!(within_ceiling(KdfParams {
            m_kib: ARGON2_MEMORY_KIB,
            t: 1,
            p: MAX_PARALLELISM,
        }));
    }

    fn within_ceiling(params: KdfParams) -> bool {
        params.validate().is_ok()
    }
}
