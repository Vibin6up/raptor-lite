/*
 * Raptor Lite — AES-NI implementations of the two AES helpers the vendored
 * CryptoNight code uses (P7-S2).
 *
 * LOCAL FILE: this file is Raptor Lite's own code (MIT, same license as the
 * rest of the vendored tree). Nothing is copied from any miner. It is listed
 * in vendor/HASHMANIFEST.sha256 like every other vendored file.
 *
 * What this is for
 * ----------------
 * aesb.c implements `aesb_single_round` / `aesb_pseudo_round` in software:
 * four 32-bit T-table lookups per AES round (SubBytes+ShiftRows+MixColumns,
 * fused into the tables) plus the AddRoundKey XOR. The table round and the
 * hardware instruction are the same transformation, so on a CPU with the
 * AES instructions (every x86-64 CPU since about 2011) the same result is
 * produced with `_mm_aesenc_si128`:
 *
 *   aesb_single_round(in, out, k)   ==  AESENC(in, k[0..16])
 *   aesb_pseudo_round(in, out, k)   ==  10 x AESENC with k[r*16 .. r*16+16]
 *
 * No byte swapping: both versions read the same 16 memory bytes as the AES
 * state (column-major, first bytes = first column) under unaligned
 * load/store, and write them back in the same layout.
 *
 * `aesni_pseudo_round8` is the batched form: eight consecutive 16-byte
 * blocks (one 128-byte scratchpad row, INIT_SIZE_BYTE) go through the same
 * ten round keys side by side, eight independent AES chains in flight.
 * The scratchpad fill and end loops apply exactly one pseudo-round per
 * block per row, so a whole row is one call; a CPU retires one to two AES
 * rounds per cycle on independent chains, versus one round in four
 * block-after-block.
 *
 * Detection and the test-only switch
 * ----------------------------------
 * `gr_aes_hw_available()` detects AES once at first use
 * (`__builtin_cpu_supports("aes")`, cached in one atomic; no locale, no
 * environment variable) and `slow-hash.c` picks between this file and the
 * software version from it. `gr_aes_set_test_mode()` / `gr_aes_hw_active()`
 * exist for the vector tests only (forcing both implementations over the
 * same vectors); production code never sets the mode.
 *
 * Build
 * -----
 * The functions carry `target("aes,sse2")` (GCC/Clang/MinGW); the crate
 * compiles everything else without `-march`/`-maes`, so a CPU without AES
 * never executes these instructions — it runs the untouched aesb.c code
 * path. ARM's own AES instructions (VAESE/VAESM) add the key first, so the
 * step order differs; that is not built or shipped here and is out of scope
 * for this card.
 */

#include <stdint.h>
#include <stdatomic.h>

#if (defined(__x86_64__) || defined(_M_X64) || defined(__i386__) || defined(_M_IX86)) && \
    (defined(__GNUC__) || defined(__clang__))
#define GR_HAVE_AESNI 1
#include <immintrin.h>
#else
#define GR_HAVE_AESNI 0
#endif

#define GR_AES_AUTO 0
#define GR_AES_HW   1
#define GR_AES_SW   2

#if GR_HAVE_AESNI
#define GR_AESNI_TARGET "aes,sse2"

__attribute__((target(GR_AESNI_TARGET)))
int aesni_single_round(const uint8_t *in, uint8_t *out, const uint8_t *expandedKey)
{
    __m128i s = _mm_loadu_si128((const __m128i *)in);
    s = _mm_aesenc_si128(s, _mm_loadu_si128((const __m128i *)expandedKey));
    _mm_storeu_si128((__m128i *)out, s);
    return 1;
}

__attribute__((target(GR_AESNI_TARGET)))
int aesni_pseudo_round(const uint8_t *in, uint8_t *out, const uint8_t *expandedKey)
{
    __m128i s = _mm_loadu_si128((const __m128i *)in);
    int r;
    for (r = 0; r < 10; r++) {
        s = _mm_aesenc_si128(s,
                             _mm_loadu_si128((const __m128i *)(expandedKey + (size_t)r * 16)));
    }
    _mm_storeu_si128((__m128i *)out, s);
    return 1;
}

/* Eight consecutive 16-byte blocks (128 bytes) through the same ten round
 * keys, all eight chains in flight at once. `in` and `out` may be the same
 * pointer (in-place). The round keys stay in one cache line, so the per-round
 * key load is an L1 hit; eight states plus one key fit comfortably in
 * registers, so nothing spills. */
__attribute__((target(GR_AESNI_TARGET)))
void aesni_pseudo_round8(const uint8_t *in, uint8_t *out, const uint8_t *expandedKey)
{
    __m128i b0 = _mm_loadu_si128((const __m128i *)(in + 0 * 16));
    __m128i b1 = _mm_loadu_si128((const __m128i *)(in + 1 * 16));
    __m128i b2 = _mm_loadu_si128((const __m128i *)(in + 2 * 16));
    __m128i b3 = _mm_loadu_si128((const __m128i *)(in + 3 * 16));
    __m128i b4 = _mm_loadu_si128((const __m128i *)(in + 4 * 16));
    __m128i b5 = _mm_loadu_si128((const __m128i *)(in + 5 * 16));
    __m128i b6 = _mm_loadu_si128((const __m128i *)(in + 6 * 16));
    __m128i b7 = _mm_loadu_si128((const __m128i *)(in + 7 * 16));
    int r;

    for (r = 0; r < 10; r++) {
        __m128i k = _mm_loadu_si128((const __m128i *)(expandedKey + (size_t)r * 16));
        b0 = _mm_aesenc_si128(b0, k);
        b1 = _mm_aesenc_si128(b1, k);
        b2 = _mm_aesenc_si128(b2, k);
        b3 = _mm_aesenc_si128(b3, k);
        b4 = _mm_aesenc_si128(b4, k);
        b5 = _mm_aesenc_si128(b5, k);
        b6 = _mm_aesenc_si128(b6, k);
        b7 = _mm_aesenc_si128(b7, k);
    }

    _mm_storeu_si128((__m128i *)(out + 0 * 16), b0);
    _mm_storeu_si128((__m128i *)(out + 1 * 16), b1);
    _mm_storeu_si128((__m128i *)(out + 2 * 16), b2);
    _mm_storeu_si128((__m128i *)(out + 3 * 16), b3);
    _mm_storeu_si128((__m128i *)(out + 4 * 16), b4);
    _mm_storeu_si128((__m128i *)(out + 5 * 16), b5);
    _mm_storeu_si128((__m128i *)(out + 6 * 16), b6);
    _mm_storeu_si128((__m128i *)(out + 7 * 16), b7);
}

static int gr_detect_aes(void) {
    return __builtin_cpu_supports("aes") ? 1 : 0;
}
#endif /* GR_HAVE_AESNI */

/* One detection at first use; the result lives in a single atomic so every
 * thread (and the concurrent-tests guarantee) reads the same value. */
static _Atomic int gr_aes_hw_cache = -1;
#if defined(__GNUC__) || defined(__clang__)
static __thread int gr_aes_test_mode = GR_AES_AUTO;
#else
static int gr_aes_test_mode = GR_AES_AUTO;
#endif

int gr_aes_hw_available(void)
{
    int v = atomic_load_explicit(&gr_aes_hw_cache, memory_order_acquire);
    if (v < 0) {
#if GR_HAVE_AESNI
        v = gr_detect_aes();
#else
        v = 0;
#endif
        int expected = -1;
        if (!atomic_compare_exchange_strong_explicit(
                &gr_aes_hw_cache, &expected, v,
                memory_order_release, memory_order_acquire)) {
            v = atomic_load_explicit(&gr_aes_hw_cache, memory_order_acquire);
        }
    }
    return v;
}

/* Test-only: 0 = auto (default, production), 1 = force the hardware
 * version, 2 = force the software version, for the calling thread only
 * (tests run side by side). A forced hardware mode still
 * falls back to software on a CPU without AES (there is nothing to run).
 * Production code never calls this; the vector tests use it to prove both
 * implementations agree. */
void gr_aes_set_test_mode(int mode)
{
    if (mode != GR_AES_HW && mode != GR_AES_SW) {
        mode = GR_AES_AUTO;
    }
    gr_aes_test_mode = mode;
}

int gr_aes_get_test_mode(void)
{
    return gr_aes_test_mode;
}

/* 1 if a hash call right now would take the hardware path (forced HW on a
 * CPU with AES, or auto + detection says the CPU has AES), 0 otherwise. A
 * forced hardware request degrades to the detection result on a CPU/target
 * without AES: there is no hardware copy to run, so the call takes the
 * software path (this is what keeps a forced mode SIGILL-free). */
int gr_aes_hw_active(void)
{
    int m = gr_aes_get_test_mode();
    if (m == GR_AES_SW) {
        return 0;
    }
    if (m == GR_AES_HW) {
        return gr_aes_hw_available();
    }
    return gr_aes_hw_available();
}
