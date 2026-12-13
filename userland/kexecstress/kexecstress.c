/* kexecstress: after a kexec, no stale DMA from the previous kernel may land in user pages
 * (design orch/designs/elfbss.md R3). Static musl, run once after every kexec.
 *
 *  1. mmap MiB MiB of anonymous memory: every page must be zero, then is filled with a pattern
 *     derived from (page index, run seed); a second pass re-verifies after the churn below and a
 *     last one after a wait (a device writing late shows up as a changed page).
 *  2. calloc/free churn: random sizes 1 B..256 KiB; calloc must return zeros, each block is
 *     filled with a verifiable pattern and checked before free (mallocng metadata corruption would
 *     abort here).
 * Exit 0 = clean, 1 = corruption (first offences printed).
 * Usage: kexecstress [MiB=512] [churn=300000] [wait_s=3]
 */
#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#define PG 4096UL
static uint64_t rng = 0x9E3779B97F4A7C15ULL;
static uint64_t next(void) { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; return rng; }
static int bad;

static void note(const char *what, size_t at, uint64_t got, uint64_t want)
{
    if (bad++ < 12) printf("kexecstress: BAD %s at %zu: got %016llx want %016llx\n", what, at,
                           (unsigned long long)got, (unsigned long long)want);
}

static uint64_t pat(size_t page, size_t w, uint64_t seed) { return (page * 0x100000001B3ULL) ^ (w * 0x9E3779B1ULL) ^ seed; }

static void verify(const uint64_t *m, size_t pages, uint64_t seed, const char *tag)
{
    for (size_t p = 0; p < pages; p++)
        for (size_t w = 0; w < PG / 8; w++) {
            uint64_t want = pat(p, w, seed);
            if (m[p * (PG / 8) + w] != want) { note(tag, p * PG + w * 8, m[p * (PG / 8) + w], want); break; }
        }
}

int main(int argc, char **argv)
{
    size_t mib = argc > 1 ? strtoul(argv[1], 0, 0) : 512;
    long churn = argc > 2 ? strtol(argv[2], 0, 0) : 300000;
    int wait_s = argc > 3 ? atoi(argv[3]) : 3;
    struct timespec ts; clock_gettime(CLOCK_MONOTONIC, &ts);
    uint64_t seed = (uint64_t)ts.tv_nsec * 2654435761u ^ (uint64_t)getpid();
    rng ^= seed;
    size_t pages = mib * 1024 * 1024 / PG;
    uint64_t *m = mmap(0, pages * PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    if (m == MAP_FAILED) { printf("kexecstress: mmap %zu MiB failed\n", mib); return 1; }
    for (size_t p = 0; p < pages; p++)
        for (size_t w = 0; w < PG / 8; w++)
            if (m[p * (PG / 8) + w]) { note("fresh-anon-nonzero", p * PG + w * 8, m[p * (PG / 8) + w], 0); break; }
    for (size_t p = 0; p < pages; p++)
        for (size_t w = 0; w < PG / 8; w++) m[p * (PG / 8) + w] = pat(p, w, seed);
    verify(m, pages, seed, "pass1");

    enum { SLOTS = 512 };
    static unsigned char *blk[SLOTS]; static size_t len[SLOTS]; static uint8_t tag[SLOTS];
    for (long i = 0; i < churn; i++) {
        int s = next() % SLOTS;
        if (blk[s]) {
            for (size_t k = 0; k < len[s]; k += 61)
                if (blk[s][k] != (uint8_t)(tag[s] + k)) { note("heap-block", k, blk[s][k], (uint8_t)(tag[s] + k)); break; }
            free(blk[s]); blk[s] = 0;
        }
        size_t sz = 1 + (next() % ((next() & 15) ? 2048 : 262144));
        unsigned char *b = calloc(1, sz);
        if (!b) continue;
        for (size_t k = 0; k < sz; k += 97) if (b[k]) { note("calloc-nonzero", k, b[k], 0); break; }
        tag[s] = (uint8_t)next(); len[s] = sz; blk[s] = b;
        for (size_t k = 0; k < sz; k += 61) b[k] = (uint8_t)(tag[s] + k);
    }
    for (int s = 0; s < SLOTS; s++) if (blk[s]) free(blk[s]);
    verify(m, pages, seed, "pass2");
    sleep(wait_s);
    verify(m, pages, seed, "pass3-late");
    if (bad) { printf("kexecstress: FAIL (%d offences)\n", bad); return 1; }
    printf("kexecstress: PASS %zu MiB, %ld churn ops\n", mib, churn);
    return 0;
}
