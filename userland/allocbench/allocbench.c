// allocbench: what MADV_FREE and MADV_DONTNEED cost a program that gets its memory from jemalloc (docs/kernel/memory.md, MADV_FREE).
// It starts itself once for each setting, with libjemalloc preloaded, and prints ns for each block and the peak memory in KiB:
//   keep      jemalloc never gives a page back: what the program costs without any advice
//   free      free pages go back after about a millisecond with MADV_FREE
//   dontneed  the same with MADV_DONTNEED
//   default   jemalloc as it comes: free pages go back after ten seconds, with MADV_DONTNEED
//   libc      the allocator of the C library, for comparison
// (With dirty_decay_ms:0 jemalloc takes MADV_DONTNEED for large blocks whatever muzzy_decay_ms says, so that compares nothing.)
// Linked against the shared C library (scripts/build-userland.sh): a static program cannot take another malloc.
// `allocbench work <name>` is one such run, with whatever allocator and settings the environment gives.
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define SLOTS 256
#define OPS 20000
#define ROUNDS 5

static long long now_ns(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000000000LL + t.tv_nsec; }

// A server with many live buffers: one of them, picked at random, is freed and another of 16 to 256 KiB is made and written.
// The sequence is the same in every run.
static int work(const char *name) {
    static unsigned char *slot[SLOTS];
    double best = 1e18;
    for (int r = 0; r < ROUNDS; r++) {
        unsigned x = 12345;
        long long t0 = now_ns();
        for (int i = 0; i < OPS; i++) {
            x = x * 1103515245u + 12345u;
            unsigned s = (x >> 16) % SLOTS;
            size_t len = (size_t)(1 + (x >> 24) % 16) << 14;
            free(slot[s]);
            slot[s] = malloc(len);
            if (!slot[s]) { printf("allocbench: no memory\n"); return 1; }
            for (size_t o = 0; o < len; o += 4096) ((volatile unsigned char *)slot[s])[o] = 1;
        }
        double ns = (double)(now_ns() - t0) / OPS;
        if (ns < best) best = ns;
    }
    struct rusage u;
    getrusage(RUSAGE_SELF, &u);
    printf("BENCH alloc_%s=%.0f\n", name, best);
    printf("allocbench %s: peak %ld KiB, %ld faults\n", name, u.ru_maxrss, u.ru_minflt);
    return 0;
}

int main(int argc, char **argv) {
    if (argc > 2 && !strcmp(argv[1], "work")) return work(argv[2]);
    static const struct { const char *name, *conf; } A[] = {
        { "libc", 0 },
        { "default", "" },
        { "keep", "dirty_decay_ms:-1" },
        { "free", "dirty_decay_ms:1,muzzy_decay_ms:-1" },
        { "dontneed", "dirty_decay_ms:1,muzzy_decay_ms:0" },
    };
    const char *lib = argc > 1 ? argv[1] : "/usr/lib/libjemalloc.so.2";
    if (access(lib, R_OK) != 0) { printf("allocbench: SKIP, no %s\n", lib); return 77; }
    int bad = 0;
    for (unsigned a = 0; a < sizeof A / sizeof A[0]; a++) {
        fflush(NULL);
        pid_t p = fork();
        if (p < 0) { perror("allocbench: fork"); return 1; }
        if (p == 0) {
            if (A[a].conf) { setenv("LD_PRELOAD", lib, 1); setenv("MALLOC_CONF", A[a].conf, 1); }
            execl("/proc/self/exe", "allocbench", "work", A[a].name, (char *)0);
            perror("allocbench: exec");
            _exit(127);
        }
        int st;
        if (waitpid(p, &st, 0) != p || st != 0) { printf("allocbench: %s failed\n", A[a].name); bad = 1; }
    }
    return bad;
}
