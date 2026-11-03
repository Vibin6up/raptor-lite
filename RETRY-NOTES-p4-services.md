# RETRY NOTES — P4-B4-2 (p4-services)

Branch: swarm/p4-services on top of P4-B4-1 (ea16388b), base 91219d4e (= origin/main, merged no-op 11-03).

## Design decisions (made 11-03)
- rl-services: fix GITHUB_RELEASES_LATEST const → api.github.com/repos/inodezRW/raptor-lite/releases/latest.
- ServiceClient gains `endpoints` field (Endpoints{coingecko_simple_price, github_releases_latest}, Default = consts)
  + `ServiceClient::with_endpoints(socks5, settings, endpoints)` test seam + Arc-shared caches
  (price: Instant+f64, 5 min; update: today-key + Option<UpdateInfo>, daily incl. recorded failures).
- New: `price() -> Option<FiatPrice>` (ids=raptoreum&vs_currencies=<settings currency>, serde_json parse, fail→None),
  `update_info(build_version) -> Option<UpdateInfo{tag,url,newer}>`, `fetch_preview(cid) -> Result<PreviewImage{format,width,height,bytes},ServiceError>`.
- Preview validation: Content-Length early refuse (>2 MiB) + chunked read cap + magic bytes (PNG/JPEG/WebP/GIF only; SVG/HTML refused)
  + header dims ≤2048 px (PNG IHDR, JPEG SOFn scan, GIF 6..10 LE, WebP VP8/VP8L/VP8X).
- Cid::parse: CIDv0 (Qm base58, 34 bytes 0x12 0x20 || digest) + CIDv1 (multibase b/B base32, varint codec, MHT 0x12 len 0x20).
  Own base58/base32/varint impls (no new deps).
- release_is_newer(tag, build): strip leading v, dot u64 compare, pad zeros.
- B4-1 raw methods (fiat_price/update_check/ipfs_preview → raw body/bytes) stay untouched (their tests pin them).
- Core (api.rs only, my owns): static Mutex<Option<(ServiceClient, ServicesSettings, Option<String>)>> rebuilt when
  socks5/settings change; reads 5 settings/services/* keys from rt.db (defaults when no wallet; corrupt → CoreError::Other fail-closed,
  like send.rs fee-rate). NEW: CoreError::Service(String) variant; Core::fiat_price() -> Option<FiatPrice>; Core::update_info() -> Option<UpdateInfo>
  (env!("CARGO_PKG_VERSION")); Core::asset_preview(id) -> Result<AssetPreviewOutcome{Preview|NeedsConsent|Disabled}, CoreError>;
  Core::settings() -> Result<Settings, CoreError> (read side for CLI services set — additive, named in commit).
- asset_reference_hash (api.rs): display-hex → Hash256::from_display_hex → SELECT raw FROM transactions WHERE txid=?;
  decode RawTx; tx_type must be 8; AssetMeta::decode consumes head, then dec.var_bytes() = referenceHash (Core providertx.h:252 CNewAssetTx
  wire order verified: nVersion,name,updatable,isUnique,maxMintCount,decimalPoint,referenceHash,...).
- CLI (cli.rs): Cmd::Price, Cmd::UpdateCheck, Cmd::Services (subcommand `set <name> <value>`, name price|update|previews, value on|off|ask;
  ask only valid for previews). price None → "—"; update Some(newer) → "update available: tag\nurl" else "up to date (tag)".
  services set: read-modify-write via core.settings()/set_settings.
- Tests: rl-services tests/previews.rs (new multi-route mock: binary bodies, CL lies); rl-core api.rs mod tests (policy gates
  Off→Disabled / Ask→NeedsConsent / On→fetch; non-CID; unknown asset; settings roundtrip) — mock TCP server in-test;
  B4-1 tests/services.rs stays green untouched.

## Core references found
- Core CNewAssetTx: src/evo/providertx.h:252 (SERIALIZE_METHODS lines 283-298) — referenceHash is std::string after decimalPoint.
- assets.h:50 comment: "IPFS hash can be used here".
- Ledger stores raw tx bytes (transactions.raw); queries.rs decode_raw pattern.
- send.rs settings_fee (line ~264): corrupt setting → fail closed pattern; FEE_RATE_KEY / PARANOID_KEY pub(crate) consts in queries.rs/send.rs.

## Status
- [ ] rl-services lib.rs rewrite (endpoints, caches, price/update_info/fetch_preview, Cid, formats, newer_than)
- [ ] tests/previews.rs
- [ ] api.rs (ServiceError variant, static, 4 methods, asset_reference_hash, tests)
- [ ] cli.rs commands
- [ ] clippy + gates (rl-services, rl-core, rl-cli)
- [ ] live check: https://ipfs.io/QmWkhq4xH9FTbsHep79f61AVhJE6SNgQ2ovrhxCNxzq5BP (Michael's RAPTOR_LITE JPEG; "not yet available" if 404)
- [ ] squash → one commit [P4-B4-2] ... Card: P4-B4-2 → push local origin
