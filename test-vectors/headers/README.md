# headers/

Mainnet block headers captured live over P2P (tools/vectors/mainnet_vectors.py @0819321ab4874642a0e61ab60039cc69d39cee41; wire format Raptoreum Core develop@458a069; P2P port 10226).

- `genesis_2100.json` — heights 0..2100 (2101 headers) from the genesis anchor.
- `checkpoint_%07d.json` — window ±1050 around each of the five Core checkpoints
  (docs/spec/15-checkpoints.md): 5145, 35000, 61900, 394273, 1352257.
- `recent_window.json` — superset fetch (grid anchor -> captured tip, extra 60
  header prefix so every DGW window in the recent set is derivable).
- `recent_2100.json` — exactly the most recent 2100 headers (slice of the above).

Each file carries `source` (tool + commit), `captured_at`, and the peer used.
Heights are labelled client-side: `anchor_height + offset`; `hash` is the
double-SHA256 of the 80-byte header in Core display (reversed) order.
