<!-- 3.10 — verbatim from docs/PLAN.md §3.10 (P0-01 bootstrap split). -->
<!-- When this spec and Raptoreum Core (develop@458a069) disagree, Core wins; -->
<!-- record differences in docs/spec/ERRATA.md. -->

### 3.10 P2P messages Raptor Lite uses

Framing: `magic[4] | command[12, NUL-padded] | length u32 | checksum = SHA256d(payload)[0..4] | payload`.

| Purpose | Messages |
|---|---|
| Session | `version` (send protocol 70220, services 0, `relay = false` until filter loaded), `verack`, `ping`/`pong`, `addr`, `getaddr`, `reject` |
| Headers | `getheaders` (≤ 2000 per reply), `headers`, `sendheaders` |
| Discovery | `filterload`, `filteradd`, `filterclear`, `getdata(MSG_FILTERED_BLOCK=3)`, `merkleblock`, `tx`, `inv`, `notfound`, `mempool` |
| Smartnodes/quorums | `getmnlistd`, `mnlistdiff` |
| Finality | `clsig` (inv type 29), `isdlock` (31), legacy `islock` (30, decode only) |
| Sporks | `getsporks`, `spork` (inv type 6) |
| Ignore politely | `sendcmpct`, `senddsq`, `ssc`, governance, CoinJoin, `qsendrecsigs`, DKG messages |
