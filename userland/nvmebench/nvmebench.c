/*
 * nvmebench -- fio-like IOPS bench for a block device (lane nvmeq).
 *
 *   nvmebench DEV [-t THREADS] [-s SECONDS] [-b BYTES] [-m read|write|mixed]
 *                 [-r RANGE_MIB] [-v] [-f]
 *
 * THREADS workers pread()/pwrite() BYTES at random aligned offsets inside the
 * first RANGE_MIB of DEV for SECONDS (default 1 thread, 3 s, 4096 B, read,
 * 256 MiB) and the total is reported as IOPS. Every worker opens its own fd, so
 * one thread is one request in flight when the device serialises, and THREADS
 * when it queues.
 *
 *   -v  verify: before the timed run each worker owns a 64 KiB stripe, writes a
 *       per-block tag, reads it back (random order) and fails on any mismatch;
 *       also reads the stripes of the other workers (they are all written by now
 *       after a barrier) to catch crossed completions. Exit status = failures.
 *   -f  after the timed run issue fsync() (a Flush) and report it.
 *
 * Output (one line): nvmebench: dev=DEV threads=N bs=B mode=M secs=S ops=O iops=I
 * Builds on a host Linux too (needs a device you may clobber for -v / -m write).
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define MAXT 64
#define STRIPE_BLKS 16

static const char *dev;
static int nthr = 1, secs = 3, verify, doflush;
static size_t bs = 4096;
static uint64_t range_blks;
static int mode_w, mode_mix;
static volatile int stop;
static volatile int bad;
static pthread_barrier_t bar;
static uint64_t ops[MAXT];

static uint64_t now_ns(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000000000ull + t.tv_nsec;
}

static uint64_t rnd(uint64_t *s)
{
    *s ^= *s << 13; *s ^= *s >> 7; *s ^= *s << 17;
    return *s;
}

static void fill(uint8_t *b, size_t n, uint64_t tag)
{
    for (size_t i = 0; i + 8 <= n; i += 8) memcpy(b + i, &tag, 8);
}

static int check(const uint8_t *b, size_t n, uint64_t tag)
{
    uint64_t t;
    for (size_t i = 0; i + 8 <= n; i += 8) {
        memcpy(&t, b + i, 8);
        if (t != tag) return 0;
    }
    return 1;
}

static uint64_t tag_of(int thr, int blk) { return 0x7a6700000000ull | ((uint64_t)thr << 16) | (uint64_t)blk; }

static void *worker(void *arg)
{
    long id = (long)arg;
    int fd = open(dev, mode_w || mode_mix || verify ? O_RDWR : O_RDONLY);
    uint8_t *buf = NULL;
    uint64_t seed = 0x9e3779b97f4a7c15ull ^ (uint64_t)(id + 1) * 0x2545f4914f6cdd1dull;
    if (fd < 0 || posix_memalign((void **)&buf, 4096, 1 << 20)) { perror("open"); bad++; pthread_barrier_wait(&bar); pthread_barrier_wait(&bar); return NULL; }
    if (verify) {
        /* Phase 1: write the own stripe (the stripes sit past the random range). */
        uint64_t base = (range_blks + (uint64_t)id * STRIPE_BLKS) * 4096;
        for (int i = 0; i < STRIPE_BLKS; i++) {
            fill(buf, 4096, tag_of(id, i));
            if (pwrite(fd, buf, 4096, base + (uint64_t)i * 4096) != 4096) { fprintf(stderr, "verify: pwrite: %s\n", strerror(errno)); bad++; }
        }
        pthread_barrier_wait(&bar);
        /* Phase 2: read every worker's stripe in random order. */
        for (int n = 0; n < 4 * STRIPE_BLKS * nthr; n++) {
            int t = (int)(rnd(&seed) % nthr), i = (int)(rnd(&seed) % STRIPE_BLKS);
            uint64_t off = (range_blks + (uint64_t)t * STRIPE_BLKS + i) * 4096;
            if (pread(fd, buf, 4096, off) != 4096 || !check(buf, 4096, tag_of(t, i))) { fprintf(stderr, "verify: stripe %d block %d mismatch\n", t, i); bad++; }
        }
        /* Phase 3: a multi-command transfer (1 MiB = 16 commands) must come back whole. */
        for (size_t k = 0; k < (1 << 20) / 4096; k++) fill(buf + k * 4096, 4096, tag_of(id, 1000 + (int)k));
        uint64_t big = (range_blks + (uint64_t)nthr * STRIPE_BLKS + (uint64_t)id * 256) * 4096;
        if (pwrite(fd, buf, 1 << 20, big) != (1 << 20)) { fprintf(stderr, "verify: big pwrite: %s\n", strerror(errno)); bad++; }
        memset(buf, 0, 1 << 20);
        if (pread(fd, buf, 1 << 20, big) != (1 << 20)) { fprintf(stderr, "verify: big pread: %s\n", strerror(errno)); bad++; }
        for (size_t k = 0; k < (1 << 20) / 4096; k++)
            if (!check(buf + k * 4096, 4096, tag_of(id, 1000 + (int)k))) { fprintf(stderr, "verify: big block %zu mismatch\n", k); bad++; break; }
        pthread_barrier_wait(&bar);
        close(fd);
        free(buf);
        return NULL;
    }
    fill(buf, bs, 0x5555aaaa5555aaaaull);
    pthread_barrier_wait(&bar);
    uint64_t n = 0, nb = range_blks * 4096 / bs;
    while (!stop) {
        uint64_t off = (rnd(&seed) % nb) * bs;
        int w = mode_mix ? (rnd(&seed) & 1) : mode_w;
        ssize_t r = w ? pwrite(fd, buf, bs, off) : pread(fd, buf, bs, off);
        if (r != (ssize_t)bs) { fprintf(stderr, "io: %s at %llu\n", strerror(errno), (unsigned long long)off); bad++; break; }
        n++;
    }
    ops[id] = n;
    pthread_barrier_wait(&bar);
    close(fd);
    free(buf);
    return NULL;
}

int main(int argc, char **argv)
{
    const char *mode = "read";
    uint64_t range_mib = 256;
    if (argc < 2) { fprintf(stderr, "usage: nvmebench DEV [-t N] [-s SECS] [-b BYTES] [-m read|write|mixed] [-r MIB] [-v] [-f]\n"); return 2; }
    dev = argv[1];
    for (int i = 2; i < argc; i++) {
        if (!strcmp(argv[i], "-t") && i + 1 < argc) nthr = atoi(argv[++i]);
        else if (!strcmp(argv[i], "-s") && i + 1 < argc) secs = atoi(argv[++i]);
        else if (!strcmp(argv[i], "-b") && i + 1 < argc) bs = (size_t)atol(argv[++i]);
        else if (!strcmp(argv[i], "-m") && i + 1 < argc) mode = argv[++i];
        else if (!strcmp(argv[i], "-r") && i + 1 < argc) range_mib = (uint64_t)atol(argv[++i]);
        else if (!strcmp(argv[i], "-v")) verify = 1;
        else if (!strcmp(argv[i], "-f")) doflush = 1;
        else { fprintf(stderr, "bad argument %s\n", argv[i]); return 2; }
    }
    if (nthr < 1 || nthr > MAXT || bs < 512 || bs > (1 << 20) || bs % 512) { fprintf(stderr, "bad threads/bs\n"); return 2; }
    mode_w = !strcmp(mode, "write");
    mode_mix = !strcmp(mode, "mixed");
    range_blks = range_mib * 256;
    pthread_t th[MAXT];
    pthread_barrier_init(&bar, NULL, nthr + 1);
    for (long i = 0; i < nthr; i++) pthread_create(&th[i], NULL, worker, (void *)i);
    if (verify) {
        pthread_barrier_wait(&bar);
        pthread_barrier_wait(&bar);
        for (int i = 0; i < nthr; i++) pthread_join(th[i], NULL);
        printf("nvmebench: verify dev=%s threads=%d %s\n", dev, nthr, bad ? "FAIL" : "ok");
        return bad ? 1 : 0;
    }
    pthread_barrier_wait(&bar);
    uint64_t t0 = now_ns();
    while (now_ns() - t0 < (uint64_t)secs * 1000000000ull) { struct timespec ts = { 0, 20000000 }; nanosleep(&ts, NULL); }
    stop = 1;
    pthread_barrier_wait(&bar);
    uint64_t el = now_ns() - t0, tot = 0;
    for (int i = 0; i < nthr; i++) { pthread_join(th[i], NULL); tot += ops[i]; }
    printf("nvmebench: dev=%s threads=%d bs=%zu mode=%s secs=%.2f ops=%llu iops=%.0f\n", dev, nthr, bs, mode,
           el / 1e9, (unsigned long long)tot, tot * 1e9 / el);
    if (doflush) {
        uint64_t f0 = now_ns();
        int fd = open(dev, O_RDWR);
        int r = fd < 0 ? -1 : fsync(fd);
        printf("nvmebench: fsync %s in %llu us\n", r == 0 ? "ok" : "FAILED", (unsigned long long)((now_ns() - f0) / 1000));
        if (r) bad++;
    }
    return bad ? 1 : 0;
}
