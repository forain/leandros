// memfdbench: memfd create+ftruncate+mmap+fault of 1 MiB, and a wl_shm-like pattern (create, ftruncate,
// mmap shared, write, second mapping reads). Prints microseconds per iteration; best of 5 rounds.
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
int main(void) {
    printf("memfdbench create+ftruncate+close:                  %.1f us/iter\n", bench(create_iter));
    printf("memfdbench +mmap+munmap (no touch):                 %.1f us/iter\n", bench(map_iter));
    printf("memfdbench +read-fault 256 pages:                   %.1f us/iter\n", bench(rfault_iter));
    printf("memfdbench create+ftruncate+mmap+fault 1MiB: %.1f us/iter\n", bench(fault_iter));
    printf("memfdbench wl_shm pattern 1MiB:               %.1f us/iter\n", bench(shm_iter));
    return 0;
}
