/* blkzctest: fork() racing an in-flight zero-copy raw-disk read must not take the
 * pinned frames away from the parent (lane blkzc).
 *
 * Usage: blkzctest /dev/nvmeXnY   (scratch disk; first 8 MiB are overwritten)
 * One thread preads 8 MiB into a page-aligned buffer (zero-copy, 512 KiB commands) while
 * another forks and, with the child still alive, does a value-preserving compare-exchange to
 * every page of the buffer: a CoW fault on a page the DMA is about to fill. If that fault
 * copies the pinned frame away from the parent the data lands in a frame the parent no
 * longer maps and the buffer misses it. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#define LEN (8u << 20)
#define PASSES 40

static unsigned char *buf;
static volatile int reading;
static long forks;
static int notouch, nofork;

/* Other modes (argv[2]):
 *   exit  start a zero-copy read into an eager (ELF .bss) buffer and exit_group while it is in flight
 *   chk   (run right after) grab and fill lots of memory with 0x77, wait for the read to finish and
 *         check no disk data landed in it (the frames must not be reused before the unpin), and
 *         that PinnedPages is back to its baseline
 *   err   zero-copy reads that fail with an error completion: pins and free memory must return
 *         to their baseline (the pages were leaked pinned before) */
static unsigned char bssbuf[LEN] __attribute__((aligned(4096)));

static long meminfo(const char *key)
{
    FILE *f = fopen("/proc/meminfo", "r");
    char line[128];
    long v = -1;
    size_t n = strlen(key);
    while (f && fgets(line, sizeof line, f))
        if (!strncmp(line, key, n)) { v = atol(line + n); break; }
    if (f) fclose(f);
    return v;
}

static void *bss_reader(void *a)
{
    (void)a;
    ssize_t r = pread(*(int *)a, bssbuf, LEN, 0);
    (void)r;
    return NULL;
}

static int mode_exit(int fd)
{
    memset(bssbuf, 0xee, 4096);
    static int sfd; sfd = fd;
    pthread_t t;
    pthread_create(&t, NULL, bss_reader, &sfd);
    usleep(30000);
    printf("exiting with a read in flight, PinnedPages=%ld\n", meminfo("PinnedPages:"));
    fflush(stdout);
    _exit(0);
}

static int mode_chk(int fd)
{
    (void)fd;
    size_t sz = (size_t)LEN * 4;
    unsigned char *m = mmap(NULL, sz, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED) { perror("mmap"); return 2; }
    memset(m, 0x77, sz);
    long t0 = 0;
    while (meminfo("PinnedPages:") != 0 && t0++ < 600) usleep(100000);
    long pins = meminfo("PinnedPages:");
    size_t bad = 0;
    for (size_t i = 0; i < sz; i++) if (m[i] != 0x77) bad++;
    printf("PinnedPages=%ld overwritten_bytes=%zu\n", pins, bad);
    int fail = pins != 0 || bad != 0;
    puts(fail ? "FAIL blkzctest chk" : "PASS blkzctest chk");
    return fail;
}

static int mode_err(int fd)
{
    unsigned char *b = mmap(NULL, 512 * 1024, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memset(b, 0x11, 512 * 1024);
    /* The first write moves blkdebug to the state in which every read fails with EIO. */
    if (pwrite(fd, b, 4096, 0) != 4096) { perror("pwrite"); return 2; }
    fsync(fd);
    long pins0 = meminfo("PinnedPages:"), free0 = meminfo("MemFree:");
    int fails = 0;
    for (int i = 0; i < 100; i++) if (pread(fd, b, 512 * 1024, 0) < 0) fails++;
    long pins1 = meminfo("PinnedPages:"), free1 = meminfo("MemFree:");
    printf("failed reads=%d PinnedPages %ld -> %ld MemFree %ld -> %ld kB\n", fails, pins0, pins1, free0, free1);
    int fail = fails == 0 || pins1 != pins0 || free0 - free1 > 4096;
    puts(fail ? "FAIL blkzctest err" : "PASS blkzctest err");
    return fail;
}

static unsigned char pat(size_t i) { return (unsigned char)((i * 2654435761u >> 13) ^ (i >> 9) ^ 0x5a); }

static void *forker(void *a)
{
    (void)a;
    while (reading && !nofork) {
        pid_t p = fork();
        if (p == 0) { usleep(300); _exit(0); }
        if (p < 0) { usleep(1000); continue; }
        forks++;
        for (size_t off = 0; !notouch && off < LEN; off += 4096) {
            /* compare-exchange of the value just read: a write access (CoW fault) that never
             * changes the byte (clang folds fetch_or(0) into a plain load, so no RMW op here) */
            volatile unsigned char *q = buf + off + 4095;
            unsigned char e = *q;
            __atomic_compare_exchange_n((unsigned char *)q, &e, e, 0, __ATOMIC_RELAXED, __ATOMIC_RELAXED);
        }
        waitpid(p, NULL, 0);
    }
    return NULL;
}

int main(int argc, char **argv)
{
    if (argc < 2) { fprintf(stderr, "usage: blkzctest dev\n"); return 2; }
    notouch = argc > 2 && strchr(argv[2], 't');
    nofork = argc > 2 && strchr(argv[2], 'f');
    int fd = open(argv[1], O_RDWR);
    if (fd < 0) { perror("open"); return 2; }
    buf = mmap(NULL, LEN, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (buf == MAP_FAILED) { perror("mmap"); return 2; }
    if (argc > 2 && !strcmp(argv[2], "exit")) {
        for (size_t i = 0; i < LEN; i++) buf[i] = 0xaa;
        for (size_t off = 0; off < LEN; off += 512 * 1024) if (pwrite(fd, buf + off, 512 * 1024, off) != 512 * 1024) { perror("pwrite"); return 2; }
        fsync(fd);
        return mode_exit(fd);
    }
    if (argc > 2 && !strcmp(argv[2], "chk")) return mode_chk(fd);
    if (argc > 2 && !strcmp(argv[2], "err")) return mode_err(fd);
    for (size_t i = 0; i < LEN; i++) buf[i] = pat(i);
    for (size_t off = 0; off < LEN; off += 512 * 1024)
        if (pwrite(fd, buf + off, 512 * 1024, off) != 512 * 1024) { perror("pwrite"); return 2; }
    fsync(fd);
    int bad = 0;
    reading = 1;
    pthread_t t;
    pthread_create(&t, NULL, forker, NULL);
    for (int pass = 0; pass < PASSES; pass++) {
        memset(buf, 0xee, LEN);
        ssize_t r = pread(fd, buf, LEN, 0);
        if (r != (ssize_t)LEN) { printf("FAIL pass %d: pread returned %zd\n", pass, r); return 1; }
        size_t miss = 0, first = (size_t)-1;
        for (size_t i = 0; i < LEN; i++)
            if (buf[i] != pat(i)) { miss++; if (first == (size_t)-1) first = i; }
        if (miss) {
            size_t pg = 0, n = 0;
            while (pg < LEN / 4096 && n < 6) {
                while (pg < LEN / 4096 && buf[pg * 4096] == pat(pg * 4096) && buf[pg * 4096 + 4095] == pat(pg * 4096 + 4095)) pg++;
                if (pg >= LEN / 4096) break;
                size_t e = pg;
                while (e < LEN / 4096 && (buf[e * 4096] != pat(e * 4096) || buf[e * 4096 + 4095] != pat(e * 4096 + 4095))) e++;
                printf("  bad pages %zu..%zu\n", pg, e - 1); pg = e; n++;
            }
        }
        if (miss) { printf("pass %d: forks=%ld missing_bytes=%zu first bad offset %zu FAIL\n", pass, forks, miss, first); bad++; }
        if (bad >= 3) break;
    }
    reading = 0;
    pthread_join(t, NULL);
    printf("forks=%ld bad_passes=%d\n", forks, bad);
    puts(bad ? "FAIL blkzctest" : "PASS blkzctest");
    return bad;
}
