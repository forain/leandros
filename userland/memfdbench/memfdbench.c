// memfdbench: memfd create+ftruncate+mmap+fault of 1 MiB, and a wl_shm-like pattern (create, ftruncate,
// mmap shared, write, second mapping reads). Prints microseconds per iteration; best of 5 rounds.
// `memfdbench free`: what giving freed memory back costs an allocator (docs/kernel/memory.md, MADV_FREE).
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/mman.h>
#include <sys/syscall.h>

#define SZ (1u << 20)
#define N 300

static long long now_ns(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000000000LL + t.tv_nsec; }
static int mk(void) { return syscall(SYS_memfd_create, "bench", 3); }

static int fault_iter(void) {
    int fd = mk();
    if (fd < 0 || ftruncate(fd, SZ) != 0) return -1;
    volatile unsigned char *p = mmap(0, SZ, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (p == MAP_FAILED) return -1;
    for (unsigned o = 0; o < SZ; o += 4096) p[o] = 1;
    munmap((void *)p, SZ); close(fd);
    return 0;
}
static int shm_iter(void) {
    int fd = mk();
    if (fd < 0 || ftruncate(fd, SZ) != 0) return -1;
    unsigned char *w = mmap(0, SZ, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (w == MAP_FAILED) return -1;
    memset(w, 0x5a, SZ);
    volatile unsigned char *r = mmap(0, SZ, PROT_READ, MAP_SHARED, fd, 0);
    if (r == MAP_FAILED) return -1;
    for (unsigned o = 0; o < SZ; o += 4096) if (r[o] != 0x5a) return -2;
    munmap(w, SZ); munmap((void *)r, SZ); close(fd);
    return 0;
}
static int create_iter(void) {
    int fd = mk();
    if (fd < 0 || ftruncate(fd, SZ) != 0) return -1;
    close(fd);
    return 0;
}
static int map_iter(void) {
    int fd = mk();
    if (fd < 0 || ftruncate(fd, SZ) != 0) return -1;
    void *p = mmap(0, SZ, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (p == MAP_FAILED) return -1;
    munmap(p, SZ); close(fd);
    return 0;
}
static int rfault_iter(void) {
    int fd = mk();
    if (fd < 0 || ftruncate(fd, SZ) != 0) return -1;
    volatile unsigned char *p = mmap(0, SZ, PROT_READ, MAP_SHARED, fd, 0);
    if (p == MAP_FAILED) return -1;
    unsigned char s = 0;
    for (unsigned o = 0; o < SZ; o += 4096) s += p[o];
    munmap((void *)p, SZ); close(fd);
    return s == 0 ? 0 : -3;
}
static double bench(int (*f)(void)) {
    double best = 1e18;
    for (int r = 0; r < 5; r++) {
        long long t0 = now_ns();
        for (int i = 0; i < N; i++) { int e = f(); if (e) { printf("memfdbench: iteration failed (%d)\n", e); exit(1); } }
        double us = (now_ns() - t0) / 1000.0 / N;
        if (us < best) best = us;
    }
    return best;
}
// An allocator that keeps its address space: write an extent, give it back with `advice` (0: keep the pages), write it again.
// 64 KiB is a small jemalloc extent, 4 MiB a chunk of the Go heap.
static unsigned char *ext;
static size_t ext_len;
static int ext_advice;
static int free_iter(void) {
    if (ext_advice && madvise(ext, ext_len, ext_advice) != 0) return -1;
    for (size_t o = 0; o < ext_len; o += 4096) ((volatile unsigned char *)ext)[o] = 1;
    return 0;
}
static int free_main(void) {
    static const struct { const char *name; size_t len; } S[] = { { "64k", 64u << 10 }, { "4m", 4u << 20 } };
    static const struct { const char *name; int advice; } A[] = { { "keep", 0 }, { "free", 8 }, { "dontneed", 4 } };
    printf("BENCH");
    for (unsigned s = 0; s < 2; s++) for (unsigned a = 0; a < 3; a++) {
        ext_len = S[s].len; ext_advice = A[a].advice;
        ext = mmap(0, ext_len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (ext == MAP_FAILED) { printf("\nmemfdbench: no memory\n"); return 1; }
        memset(ext, 1, ext_len);
        printf(" reuse_%s_%s=%.0f", S[s].name, A[a].name, bench(free_iter) * 1000);
        munmap(ext, ext_len);
    }
    printf("\n");
    return 0;
}
int main(int argc, char **argv) {
    if (argc > 1 && !strcmp(argv[1], "free")) return free_main();
    double c = bench(create_iter), m = bench(map_iter), r = bench(rfault_iter), f = bench(fault_iter), w = bench(shm_iter);
    printf("memfdbench create+ftruncate+close:                  %.1f us/iter\n", c);
    printf("memfdbench +mmap+munmap (no touch):                 %.1f us/iter\n", m);
    printf("memfdbench +read-fault 256 pages:                   %.1f us/iter\n", r);
    printf("memfdbench create+ftruncate+mmap+fault 1MiB: %.1f us/iter\n", f);
    printf("memfdbench wl_shm pattern 1MiB:               %.1f us/iter\n", w);
    // The same in ns, for `fleet perf`.
    printf("BENCH memfd_create=%.0f memfd_map=%.0f memfd_rfault=%.0f memfd_fault=%.0f memfd_shm=%.0f\n", c * 1000, m * 1000, r * 1000, f * 1000, w * 1000);
    return 0;
}
