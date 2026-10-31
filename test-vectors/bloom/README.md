# bloom/

BIP37 bloom filter vectors transcribed verbatim from Raptoreum Core
develop@458a069 (see each file's `provenance` block for file:line).

- `murmurhash3_vectors.json` — the MurmurHash3 x86_32 table from
  `src/test/hash_tests.cpp`, `BOOST_AUTO_TEST_CASE(murmurhash3)` (case line 16,
  T() rows lines 29–44): 14 expected 32-bit outputs over seeds/data, including
  seed `0xFBA4C795` — the magic constant of `CBloomFilter::Hash()`
  (`src/bloom.cpp`).
- `bloom_vectors.json` — the three filter-construction tests from
  `src/test/bloom_tests.cpp`: `bloom_create_insert_serialize` (line 27),
  `bloom_create_insert_serialize_with_tweak` (line 58),
  `bloom_create_insert_key` (line 86). Each test records the constructor
  parameters (`nElements, nFPRate, nTweak, nFlags`) plus the ordered
  insert/contains/clear/serialize steps, and the byte-exact `CBloomFilter`
  serialization (var_bytes vData | nHashFuncs u32 LE | nTweak u32 LE |
  nFlags u8 — 13 bytes for these vectors). `bloom_create_insert_key` stores
  the WIF secret; the consuming test re-derives the compressed pubkey and its
  Hash160 exactly as Core's `DecodeSecret`/`GetPubKey`/`GetID` do.

Consumed by `crates/rl-spv/tests/bloom_vectors.rs` (P3-A4-1). Every vector is
asserted byte-exact: filter bytes, `nHashFuncs`, MurmurHash3 outputs.
