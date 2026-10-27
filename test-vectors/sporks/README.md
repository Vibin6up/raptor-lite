# sporks/

Live mainnet spork messages captured via the `getsporks` request (src/spork.h,
src/net_processing.cpp) followed by broadcast collection on the same
persistent connection.

- `live_sporks.json` — one canonical entry per (spork_id, value): i32 id,
  i64 value, i64 time_signed, and the full varint-prefixed signature bytes.

Each file carries `source`, `captured_at`, and the peer used.
