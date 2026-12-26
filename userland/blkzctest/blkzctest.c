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

/* Other mode (argv[2]): `err` = zero-copy reads that fail with an error completion: PinnedPages and
 * free memory must return to their baseline (the pages were leaked pinned before). */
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

static int mode_err(int fd)
{
    unsigned char *b = mmap(NULL, 512 * 1024, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memset(b, 0x11, 512 * 1024);
    /* The first write moves blkdebug to the state in which every read fails with EIO. */
    if (pwrite(fd, b, 4096, 0) != 4096) { perror("pwrite"); return 2; }
    fsync(fd);
    long pins0 = meminfo("PinnedPages:"), free0 = meminfo("MemFree:");
    /* MemFree is the whole machine's: a service that starts meanwhile takes some of it, once. Reads that lose their
     * pages lose them in every round (99 reads are 50 MiB), so one round without a loss is enough. The pins count in each. */
    int fail = 1;
    for (int round = 0; round < 5 && fail == 1; round++) {
        int fails = 0;
        for (int i = 0; i < 100; i++) if (pread(fd, b, 512 * 1024, 0) < 0) fails++;
        long pins1 = meminfo("PinnedPages:"), free1 = meminfo("MemFree:");
        printf("failed reads=%d PinnedPages %ld -> %ld MemFree %ld -> %ld kB\n", fails, pins0, pins1, free0, free1);
        if (fails == 0 || pins1 != pins0) fail = 2;
        else if (free0 - free1 <= 4096) fail = 0;
        free0 = free1;
    }
    puts(fail ? "FAIL blkzctest err" : "PASS blkzctest err");
    return fail;
}

/* Mode `xit`: a process calls exit_group while a sibling thread is blocked in a zero-copy
 * (or, with nvme.zc=0, bounce) read of a throttled disk. Each round runs in a child; the
 * parent checks it was reaped and the machine keeps working (the kernel used to spin forever
 * in nvme_irq -> KWaitQueue::wake_all after the stack of the dying waiter was freed). */
static int xit_fd;
static volatile int xit_go;
static void *xit_reader(void *a)
{
    (void)a;
    unsigned char *b = mmap(NULL, 16u << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memset(b, 1, 16u << 20);
    xit_go = 1;
    pread(xit_fd, b, 16u << 20, 0);
    return NULL;
}
/* Take every free frame (the freed kernel stack of the dead waiter included) and fill it with
 * a poison pattern, repeatedly, for `ms` milliseconds: the pending command completes meanwhile. */
static void xit_churn(int ms)
{
    long free_kb = meminfo("MemFree:");
    size_t len = (size_t)(free_kb / 2) * 1024;
    if (len > (256u << 20)) len = 256u << 20;
    for (int i = 0; i < 8; i++) {
        unsigned char *p = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) break;
        memset(p, 0xa5, len);
        munmap(p, len);
        pid_t c = fork();
        if (c == 0) _exit(0);
        if (c > 0) waitpid(c, NULL, 0);
        usleep(ms * 1000 / 8);
    }
}
static int mode_xit(int fd)
{
    xit_fd = fd;
    int bad = 0;
    for (int round = 0; round < 12; round++) {
        pid_t p = fork();
        if (p == 0) {
            pthread_t t;
            xit_go = 0;
            pthread_create(&t, NULL, xit_reader, NULL);
            while (!xit_go) usleep(1000);
            usleep(15000 + (round % 4) * 25000);
            _exit(0);
        }
        int st = 0;
        if (waitpid(p, &st, 0) != p) bad++;
        xit_churn(150);
    }
    /* The disk still works after the killed reads. */
    unsigned char *b = mmap(NULL, 1 << 20, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (pread(fd, b, 1 << 20, 0) != 1 << 20) bad++;
    puts(bad ? "FAIL blkzctest xit" : "PASS blkzctest xit");
    return bad;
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
    if (argc > 2 && !strcmp(argv[2], "err")) return mode_err(fd);
    if (argc > 2 && !strcmp(argv[2], "xit")) return mode_xit(fd);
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
