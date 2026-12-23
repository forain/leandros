/*
 * tlbreuse -- adversarial use-after-unmap test for deferred TLB shootdown.
 *
 * Process P1 (6 threads) keeps touching a 64 KiB region while another thread
 * unmaps it and the same VA (and its frames) is reused by T1 or T5. Process P2
 * (a forked child) fills fresh 1 MiB mappings with markers that encode their own
 * VA and checks them after a short spin: a stale write from P1 through a not yet
 * flushed translation would corrupt a frame P2 now owns (I1).
 *
 *  T1  loop: munmap(q); q = mmap(64K); write gen to every page; publish (q,g)
 *  T5  spins mmap(b, 64K, MAP_FIXED_NOREPLACE) while T1 unmaps b (window)
 *  T2,T3 readers: every page of the published region must be 0 or >= g
 *  T4  kernel uaccess on the region (pipe write, /dev/zero read) + busy loops
 *  T6  blind stores into the spare slot of every page (writer side of I1)
 *
 * Modes come from /proc/cmdline: mm.pendcheck=2 / =4 are negative controls and
 * the run must FAIL (exit 0 only when the bug was detected); with no such knob it
 * is a plain pass/fail test. Usage: tlbreuse [seconds]
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif

#define REG   (64 * 1024)
#define PGS   (REG / 4096)
#define BIG   (1ULL << 40)
#define MASK  ((1ULL << 36) - 1)

static _Atomic uint64_t pub;       /* 0 = nothing mapped; set just before an unmap */
static _Atomic uintptr_t lastbase;
static void unpub(uint64_t v) { uint64_t e = v; atomic_compare_exchange_strong(&pub, &e, 0); }
static _Atomic uint64_t pubdummy;       /* (q >> 12) | g << 36 */
static _Atomic uint64_t gen = 1;
static _Atomic int stop, fail_rd, fail_p2, fail_misc;
static _Atomic uint64_t it1, reuse1, steals, rd_ok, rd_fault, w_ok, w_fault, u_ok;

static __thread sigjmp_buf *volatile armed;
static char failmsg[256];

static void segv(int s, siginfo_t *si, void *u)
{
    (void)s; (void)u;
    if (armed) siglongjmp(*armed, 1);
    char m[96];
    int n = snprintf(m, sizeof m, "tlbreuse: unexpected SIGSEGV addr=%p\n", si->si_addr);
    write(2, m, n);
    _exit(3);
}

static uint64_t nowns(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000000000ULL + t.tv_nsec;
}

static void note(const char *what, uint64_t a, uint64_t b)
{
    if (!failmsg[0])
        snprintf(failmsg, sizeof failmsg, "%s va/val=%#llx %#llx", what,
                 (unsigned long long)a, (unsigned long long)b);
}

static inline uintptr_t pbase(uint64_t v) { return (uintptr_t)((v & MASK) << 12); }
static inline uint64_t pgen(uint64_t v)   { return v >> 36; }
static inline uint64_t mkpub(uintptr_t q, uint64_t g) { return (q >> 12) | (g << 36); }

static void spin(int n) { for (volatile int i = 0; i < n; i++) ; }

static void fill(uintptr_t q, uint64_t g)
{
    for (int i = 0; i < PGS; i++) ((volatile uint64_t *)(q + i * 4096))[0] = g;
}

static void *t1(void *a)
{
    (void)a;
    char *q = mmap(0, REG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    while (!atomic_load(&stop)) {
        uint64_t g = atomic_fetch_add(&gen, 1);
        fill((uintptr_t)q, g);
        uint64_t pv = mkpub((uintptr_t)q, g);
        atomic_store(&lastbase, (uintptr_t)q);
        atomic_store_explicit(&pub, pv, memory_order_release);
        spin(3000);
        unpub(pv);
        munmap(q, REG);
        char *n = mmap(0, REG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (n == MAP_FAILED) { atomic_store(&fail_misc, 1); note("T1 mmap failed", errno, 0); break; }
        if (n == q) atomic_fetch_add(&reuse1, 1);
        q = n;
        atomic_fetch_add(&it1, 1);
    }
    return 0;
}

static void *t5(void *a)
{
    (void)a;
    while (!atomic_load(&stop)) {
        uint64_t i = atomic_load(&it1);
        if ((i & 3) != 1) { spin(50); continue; }
        uintptr_t b = atomic_load(&lastbase);
        if (!b) continue;
        while (!atomic_load(&stop) && atomic_load(&it1) == i) {
            void *r = mmap((void *)b, REG, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
            if (r == MAP_FAILED) continue;
            if ((uintptr_t)r != b) { munmap(r, REG); continue; }
            uint64_t g = atomic_fetch_add(&gen, 1);
            fill(b, g);
            uint64_t pv = mkpub(b, g);
            atomic_store_explicit(&pub, pv, memory_order_release);
            atomic_fetch_add(&steals, 1);
            spin(3000);
            unpub(pv);
            munmap((void *)b, REG);
            break;
        }
    }
    return 0;
}

static void *reader(void *a)
{
    (void)a;
    sigjmp_buf jb;
    while (!atomic_load(&stop)) {
        uint64_t v = atomic_load_explicit(&pub, memory_order_acquire);
        uintptr_t q = pbase(v);
        uint64_t g = pgen(v);
        if (!q) continue;
        if (sigsetjmp(jb, 1) == 0) {
            armed = &jb;
            for (int i = 0; i < PGS; i++) {
                uint64_t x = ((volatile uint64_t *)(q + i * 4096))[0];
                if (x != 0 && (x < g || x >= BIG)) {
                    note("stale read", q + i * 4096, x);
                    atomic_store(&fail_rd, 1);
                    break;
                }
            }
            armed = 0;
            atomic_fetch_add(&rd_ok, 1);
        } else {
            armed = 0;
            atomic_fetch_add(&rd_fault, 1);
        }
    }
    return 0;
}

static void *t4(void *a)
{
    (void)a;
    sigjmp_buf jb;
    int p[2], zf = open("/dev/zero", 0);
    char *scratch = malloc(32768);
    if (pipe2(p, O_NONBLOCK) < 0 || zf < 0 || !scratch) { atomic_store(&fail_misc, 1); return 0; }
    while (!atomic_load(&stop)) {
        uintptr_t q = pbase(atomic_load_explicit(&pub, memory_order_acquire));
        if (!q) continue;
        if (sigsetjmp(jb, 1) == 0) {
            armed = &jb;
            (void)!write(p[1], (void *)q, 32768);   /* uaccess read of the region */
            armed = 0;
            while (read(p[0], scratch, 32768) > 0) ;
        } else armed = 0;
        (void)!read(zf, (void *)q + 32768, 4096);     /* uaccess write of the region */
        atomic_fetch_add(&u_ok, 1);
        spin(200);
    }
    return 0;
}

static void *t6(void *a)
{
    (void)a;
    sigjmp_buf jb;
    while (!atomic_load(&stop)) {
        uint64_t v = atomic_load_explicit(&pub, memory_order_acquire);
        uintptr_t q = pbase(v);
        if (!q) continue;
        if (sigsetjmp(jb, 1) == 0) {
            armed = &jb;
            for (int i = 0; i < PGS; i++)
                ((volatile uint64_t *)(q + i * 4096))[1] = pgen(v) | (1ULL << 39);
            armed = 0;
            atomic_fetch_add(&w_ok, 1);
        } else {
            armed = 0;
            atomic_fetch_add(&w_fault, 1);
        }
    }
    return 0;
}

/* P2: marker-filled fresh mappings; a stale P1 write shows up as a mismatch. */
#define P2LEN (1024 * 1024)
static inline uint64_t marker(uintptr_t a) { return (a * 0x9E3779B97F4A7C15ULL) | (1ULL << 63); }

static int p2_main(uint64_t deadline, int negstop)
{
    uint64_t rounds = 0;
    while (nowns() < deadline) {
        uint64_t *m = mmap(0, P2LEN, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (m == MAP_FAILED) { usleep(1000); continue; }
        size_t n = P2LEN / 8;
        for (size_t i = 0; i < n; i++) m[i] = marker((uintptr_t)&m[i]);
        spin(2000);
        for (size_t i = 0; i < n; i++) {
            if (m[i] != marker((uintptr_t)&m[i])) {
                printf("tlbreuse: P2 corrupted frame at %p got %#llx\n", (void *)&m[i],
                       (unsigned long long)m[i]);
                return 1;
            }
        }
        munmap(m, P2LEN);
        rounds++;
    }
    (void)negstop;
    printf("tlbreuse: P2 rounds=%llu\n", (unsigned long long)rounds);
    return 0;
}

/* Free memory plus the file cache: a frame that got lost is in neither, one that another process's file I/O moved from
 * free to cached is no leak. */
static long memfree_kb(void)
{
    FILE *f = fopen("/proc/meminfo", "r");
    char l[128];
    long mfree = -1, sum = 0, v;
    while (f && fgets(l, sizeof l, f)) {
        if (sscanf(l, "MemFree: %ld kB", &v) == 1) mfree = v;
        else if (sscanf(l, "Buffers: %ld kB", &v) == 1 || sscanf(l, "Cached: %ld kB", &v) == 1) sum += v;
    }
    if (f) fclose(f);
    return mfree < 0 ? -1 : mfree + sum;
}

/* Did the threads reach what this test is about? On a loaded host T5 may not get the CPU in the few microseconds between
 * T1's munmap and mmap for a long time. */
static int covered(void)
{
    uint64_t it = atomic_load(&it1);
    return it >= 20 && atomic_load(&reuse1) * 2 >= it && atomic_load(&steals) != 0;
}

static int cmdline_pendcheck(void)
{
    char b[4096] = {0};
    FILE *f = fopen("/proc/cmdline", "r");
    if (!f) return 0;
    (void)!fread(b, 1, sizeof b - 1, f);
    fclose(f);
    char *p = strstr(b, "mm.pendcheck=");
    return p ? atoi(p + 13) : 0;
}

int main(int argc, char **argv)
{
    int secs = argc > 1 ? atoi(argv[1]) : 15;
    int pc = cmdline_pendcheck();
    int neg = pc == 2 || pc == 4;
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = segv;
    sa.sa_flags = SA_SIGINFO | SA_NODEFER;
    sigaction(SIGSEGV, &sa, 0);
    sigaction(SIGBUS, &sa, 0);

    long mf0 = memfree_kb();
    uint64_t deadline = nowns() + (uint64_t)secs * 1000000000ULL;
    pid_t child = fork();
    if (child < 0) { puts("tlbreuse: FAIL (fork)"); return 1; }
    if (child == 0) _exit(p2_main(deadline, neg));

    pthread_t th[6];
    void *(*fn[6])(void *) = { t1, t5, reader, reader, t4, t6 };
    for (int i = 0; i < 6; i++)
        if (pthread_create(&th[i], 0, fn[i], 0)) { puts("tlbreuse: FAIL (pthread_create)"); return 1; }

    int p2st = -1;
    /* Longer, up to four times, while the interesting case has not happened yet. */
    uint64_t last = deadline + (uint64_t)secs * 3000000000ULL;
    while (nowns() < deadline || (!neg && !covered() && nowns() < last)) {
        usleep(50000);
        if (atomic_load(&fail_rd) || atomic_load(&fail_misc)) break;
        if (p2st < 0) {
            int st;
            if (waitpid(child, &st, WNOHANG) == child) p2st = WIFEXITED(st) ? WEXITSTATUS(st) : 99;
            if (p2st > 0) break;
        }
    }
    atomic_store(&stop, 1);
    for (int i = 0; i < 6; i++) pthread_join(th[i], 0);
    if (p2st < 0) {
        int st;
        if (neg && atomic_load(&fail_rd)) kill(child, SIGKILL);
        waitpid(child, &st, 0);
        p2st = WIFEXITED(st) ? WEXITSTATUS(st) : 99;
    }
    if (p2st) atomic_store(&fail_p2, 1);

    uint64_t it = atomic_load(&it1), ru = atomic_load(&reuse1);
    printf("tlbreuse: pendcheck=%d iters=%llu reuse=%llu steals=%llu rd=%llu/%llu wr=%llu/%llu uacc=%llu\n",
           pc, (unsigned long long)it, (unsigned long long)ru, (unsigned long long)atomic_load(&steals),
           (unsigned long long)atomic_load(&rd_ok), (unsigned long long)atomic_load(&rd_fault),
           (unsigned long long)atomic_load(&w_ok), (unsigned long long)atomic_load(&w_fault),
           (unsigned long long)atomic_load(&u_ok));
    if (failmsg[0]) printf("tlbreuse: %s\n", failmsg);

    int bad = atomic_load(&fail_rd) || atomic_load(&fail_p2) || atomic_load(&fail_misc);
    if (neg) {
        if (bad) { puts("tlbreuse: NEGCTL detected (expected)"); puts("tlbreuse: PASS"); return 0; }
        puts("tlbreuse: FAIL (negative control not detected: test is blind)");
        return 1;
    }
    if (bad) { puts("tlbreuse: FAIL (stale translation used)"); return 1; }
    if (it < 20 || ru * 2 < it * 1) {
        printf("tlbreuse: NOREUSE (reuse %llu of %llu)\n", (unsigned long long)ru, (unsigned long long)it);
        puts("tlbreuse: FAIL (not exercising reuse)");
        return 1;
    }
    if (atomic_load(&steals) == 0) { puts("tlbreuse: FAIL (T5 never won the window)"); return 1; }
    /* A leak stays; what other processes hold for a moment, and frames whose freeing is deferred, come back. */
    long mf1 = memfree_kb();
    for (int i = 0; i < 100 && mf0 > 0 && mf1 > 0 && mf0 - mf1 > 2048; i++) { usleep(100000); mf1 = memfree_kb(); }
    if (mf0 > 0 && mf1 > 0 && mf0 - mf1 > 2048) {
        printf("tlbreuse: FAIL (MemFree + cache %ld -> %ld kB)\n", mf0, mf1);
        return 1;
    }
    puts("tlbreuse: PASS");
    return 0;
}
