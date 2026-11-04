# RETRY NOTES — P4-B4-2 (p4-services worktree, branch swarm/p4-services)

State at checkpoint (103/128 iterations): **rl-services DONE + committed** (WIP `587b05a6`);
rl-core/api.rs + rl-cli/cli.rs NOT STARTED.

## Verified working
- `cargo test -p rl-services`: **18/18 green** (5 B4-1 + 13 new). Clippy `-D warnings` clean, fmt applied.
- rl-services/src/lib.rs: `Endpoints` (+`ServiceClient::with_endpoints` test seam), `Caches` (Arc-shared:
  price 5-min `PRICE_CACHE_TTL`, update 24-h `UPDATE_CACHE_TTL` — Instant-based, NO local date key:
  `std::time::LocalTz` is unstable on rustc 1.95), `FiatPrice`, `UpdateInfo`, `PreviewImage`,
  `ImageFormat`, `Cid`/`CidError`, `release_is_newer`, `detect_format`, `image_dimensions`
  (PNG IHDR / JPEG SOFn scan / GIF LE / WebP VP8+VP8L+VP8X), `MAX_PREVIEW_BYTES` (2 MiB),
  `MAX_PREVIEW_DIMENSION` (2048), hand-rolled base58/base32/varint (no new dep; serde_json added —
  allowlisted workspace dep). New ServiceError variants: `NotARasterImage`, `ImageTooLarge`,
  `ImageTooBig{width,height}`, `BadJson`. GITHUB_RELEASES_LATEST const fixed to
  `api.github.com/repos/inodezRW/raptor-lite/releases/latest` (card decision 2).
  Methods: `price()`, `update_info(build)`, `fetch_preview(cid)` (early Content-Length refuse →
  capped read → magic bytes → header dims).
- tests/services.rs: added per-path `Router` mock (binary bodies, `Cl::Actual/Omit/Declared(n)`,
  per-route flaky counts). NOTE: client retries 500 once, so "always-fail" routes need
  flaky=usize::MAX (check = 2 hits) and "fail-then-succeed" price needs flaky=2.
- **CIDv0 parse gotcha (cost a run):** base58-decode the WHOLE "Qm…" string — "Qm" is part of the
  base58 encoding, not a strip-off prefix. Decode → must be 34 bytes 0x12 0x20 + digest.
  Card vector `QmWkhq4xH9FTbsHep79f61AVhJE6SNgQ2ovrhxCNxzq5BP` verified valid (python roundtrip).
  CIDv1 vectors (base32 sha2-256 multihash): `baejcal3y67gxk77okkf2vbjpdidebua7jxrf4duth2phdsbuybl5cbyu`
  / upper `BAEJCAL3Y67GXK77OKKF2VBJPDIDEBUA7JXRF4DUTH2PHDSBUYBL5CBYU`.

## Remaining steps (numbered, smallest first)
1. **api.rs contract change**: `Core` gains private fields `socks5: Option<String>` (captured in
   `Core::start` before `crate::core::start(cfg)` consumes it) +
   `services: std::sync::Mutex<Option<rl_services::ServiceClient>>`. Re-export
   `rl_services::{FiatPrice, UpdateInfo, PreviewImage}` (+`IpfsPreviews, ServicesSettings` already
   re-exported line ~24). New `CoreError` variants: `NotACid(String)`, `Service(String)` (+Display arms).
   New methods: `pub async fn fiat_price(&self) -> Option<FiatPrice>`;
   `pub async fn update_info(&self) -> Option<UpdateInfo>` (build version = `env!("CARGO_PKG_VERSION")`);
   `pub async fn asset_preview(&self, asset_id: &str) -> Result<PreviewResult, CoreError>` with
   `pub enum PreviewResult { Disabled, NeedsConsent, Image(PreviewImage) }`.
   Settings read per call from `rt.db` via the 5 keys in queries.rs (`SERVICE_*_KEY`, pub(crate)) —
   pattern: `db.settings_get(key)` → `crate::core::map_store`; absent→defaults (price on/usd/update on/
   Ask/https://ipfs.io; `IpfsPreviews::parse` invalid→Ask). Client rebuilt only when loaded settings
   differ from the stored client's (compare `client_settings()` — may need a small getter; if none,
   just rebuild when db absent↔present or always build fresh per call IS NOT OK: cache must survive
   calls → store in the Mutex field).
   asset_preview flow: load settings → Off ⇒ Disabled; look up asset's referenceHash (SEE NEXT ITEM —
   how queries.rs builds AssetMeta: read `crates/rl-core/src/queries.rs` assets() +
   `crates/rl-primitives/src/tx.rs` AssetMeta first) → `Cid::parse` fail ⇒ `Err(NotACid(..))` →
   `Ask` ⇒ NeedsConsent (before network) → `On` ⇒ client.fetch_preview(cid) (map ServiceError→
   CoreError::Service).
   api.rs tests (mod tests exists at line ~717; tokio::test infra there): use `ServiceClient::
   with_endpoints` is NOT reachable through Core (Core builds its own client with default endpoints
   → no mock seam!). SOLUTION: Core must be buildable with test endpoints — give Core a private field
   `endpoints: std::sync::Mutex<Option<rl_services::Endpoints>>` (or a `#[cfg(test)]` constructor /
   `pub(crate) fn with_test_endpoints`) so api.rs tests can point CoinGecko/GitHub at the local mock;
   IPFS gateway is already a settings value (mock = ipfs_gateway setting). Pick the cleanest, keep
   production path default endpoints.
2. **cli.rs**: subcommands `price`, `update-check`, `services set <name> on|off|ask` (names:
   fiat-price / update-check / ipfs-previews; parse via IpfsPreviews::parse for previews, bools for
   the others; read-modify-write `Settings` through the existing settings pattern in cli.rs —
   check how existing CLI commands reach `Core::set_settings`).
3. G0: `cargo xtask gate card --crate rl-services --card P4-B4-2`, `--crate rl-core`, `--crate rl-cli`.
   (owned-files gate diffs merge-base(main,HEAD)..HEAD — .cards/P4-B4-2.owns must list EVERY changed
   file incl. Cargo.lock/Cargo.toml if serde_json touched the lock.)
4. `.cards/P4-B4-2.owns`: verify it lists all changed files.
5. Live check (NOT a test): RAPTOR_LITE CIDv0 via default gateway `https://ipfs.io` — if 404/missing
   report "not yet available", not failure (Michael 11-02: upload waiting on a gateway).
6. Finish: squash WIPs to one commit `[P4-B4-2] rl-services: price, update check, IPFS previews
   (ask/on/off)` + trailer `Card: P4-B4-2`; `git fetch origin && git merge --no-edit origin/main`;
   re-run G0 for the three crates; push branch to local origin; delete RETRY-NOTES + RETRY-NOTES
   from .owns; kanban_complete with 3-line summary + last 20 gate lines.

## Key locations
- queries.rs service keys: lines 40-49; `set_settings` ~645.
- `crate::core::with_runtime(|rt: &mut CoreRuntime| ...)` (core.rs:29); `map_store` in core.rs.
- send.rs:255-290 `settings_fee` = the read-settings pattern.
- api.rs: Core struct line ~501, impl 506+, `mod tests` ~717; re-export line ~24.
- AssetMeta: crates/rl-primitives/src/tx.rs (referenceHash doc at line ~557); Core's asset tx decode:
  queries.rs assets() (P4-B2-1 work). referenceHash = varstring after decimalPoint in CNewAssetTx
  (Core src/evo/providertx.h) — already decoded if AssetMeta carries it.

## Processes
None running (no regtest harness; unit/mock tests only). Nothing to kill.
