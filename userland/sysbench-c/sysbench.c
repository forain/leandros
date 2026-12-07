// sysbench: null-syscall cost. Median of 5 runs of N getppid() calls, ns/call.
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>

static long long now_ns(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000000000LL + t.tv_nsec;
}

static int cmp(const void *a, const void *b) {
    double x = *(const double *)a, y = *(const double *)b;
    return (x > y) - (x < y);
}

int main(int argc, char **argv) {
    long n = argc > 1 ? atol(argv[1]) : 200000;
    double r[5];
    for (int i = 0; i < 5; i++) {
        long long t0 = now_ns();
        for (long k = 0; k < n; k++) getppid();
        r[i] = (double)(now_ns() - t0) / (double)n;
    }
    for (int i = 0; i < 5; i++) printf("sysbench: run %d getppid %.0f ns\n", i, r[i]);
    qsort(r, 5, sizeof r[0], cmp);
    printf("sysbench: median getppid %.0f ns n=%ld\n", r[2], n);
    return 0;
}
