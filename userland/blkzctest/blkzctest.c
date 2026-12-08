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
