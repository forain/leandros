// ec2bench: one static, dependency-free benchmark binary that runs unchanged on
// Amazon Linux 2023 and on LeandrOS (musl, Linux ABI), so the comparison is of
// the OS and not of the libc or the tool. Output: one JSON object per line.
//   forkx <secs> [dyn-helper] [big-helper]: pinned/dynamic/big-image fork+exec rows (minflt_per_op); bignop
//   syscall | ctxsw | futex | fork | exec | mmap | fault | clock | sleepjitter
//   memcpy | stream [threads] | thread <secs> | spawnk <secs> [n=1000]
//   udprr-server P | udprr H P size secs | tcprr-server P | tcprr H P size secs
//   tcpsrv P | tcp H P secs threads S|R
//   udpsink P secs | udpblast H P size secs
//   blk PATH randread|randwrite|seqread|seqwrite BS THREADS SECS [direct=1] [size_mib]
//   fsmkdata DIR | fs CASE DIR [secs]   (file-system rows, lane fsperf; see perfab-guest.sh group fs)
//     case untar_tar: EC2BENCH_BUSYBOX (static busybox) extracts EC2BENCH_TAR (a real archive), then rm -r
//   speed DIR [case...]   (`BENCH <fs>_<case>_ns=<n>` rows for `fleet perf`; `speed --help` says how to compare versions)
//   the servers listen on every interface, or on EC2BENCH_BIND only
//   (write modes need EC2BENCH_ALLOW_WRITE=1: they destroy the target's contents)
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <ftw.h>
#include <linux/futex.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static char *self;

static uint64_t now_ns(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000000000ull + (uint64_t)t.tv_nsec;
}
static void emit(const char *bench, const char *fmt, ...) {
    va_list ap;
    printf("{\"bench\":\"%s\",", bench);
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
    printf("}\n");
    fflush(stdout);
}
static int cmp64(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return x < y ? -1 : x > y;
}
static double pct(uint64_t *v, size_t n, double p) {  // v sorted
    if (!n) return 0;
    size_t i = (size_t)(p * (double)(n - 1) + 0.5);
    return (double)v[i];
}
static double dur_arg(const char *s) { return s ? atof(s) : 1.0; }

// Run body until `dur` seconds elapsed; per_ns = ns per iteration.
#define LOOP(dur, per_ns, body)                                        \
    do {                                                               \
        uint64_t _t0 = now_ns(), _n = 0, _e;                           \
        do {                                                           \
            for (int _i = 0; _i < 256; _i++) { body; }                 \
            _n += 256;                                                 \
            _e = now_ns() - _t0;                                       \
        } while (_e < (uint64_t)((dur) * 1e9));                        \
        per_ns = (double)_e / (double)_n;                              \
    } while (0)

// busy/total jiffies of the aggregate cpu line; -1 when /proc/stat is absent.
static int cpu_snap(double *busy, double *total) {
    FILE *f = fopen("/proc/stat", "r");
    if (!f) return -1;
    unsigned long long v[10] = {0};
    int n = fscanf(f, "cpu %llu %llu %llu %llu %llu %llu %llu %llu %llu %llu", &v[0], &v[1], &v[2],
                   &v[3], &v[4], &v[5], &v[6], &v[7], &v[8], &v[9]);
    fclose(f);
    if (n < 4) return -1;
    double t = 0;
    for (int i = 0; i < 8 && i < n; i++) t += (double)v[i];
    *total = t;
    *busy = t - (double)v[3] - (n > 4 ? (double)v[4] : 0);
    return 0;
}
static double cpu_pct(double b0, double t0, double b1, double t1) {
    return t1 > t0 ? 100.0 * (b1 - b0) / (t1 - t0) : -1;
}

static void pin(int cpu) {
    cpu_set_t s;
    CPU_ZERO(&s);
    CPU_SET(cpu, &s);
    sched_setaffinity(0, sizeof s, &s);
}

// ---- CPU / syscall microbenchmarks ----------------------------------------
static void b_syscall(double d) {
    double ns;
    LOOP(d, ns, syscall(SYS_getppid));
    emit("syscall_getppid", "\"ns_per_op\":%.1f", ns);
}

struct pp { int rd, wr, cpu; volatile int stop; };
static void *pp_thread(void *a) {
    struct pp *p = a;
    if (p->cpu >= 0) pin(p->cpu);
    char c;
    while (read(p->rd, &c, 1) == 1) {
        if (write(p->wr, &c, 1) != 1) break;
    }
    return 0;
}
static void ctxsw(double d, int pinned) {
    int a[2], b[2];
    if (pipe(a) || pipe(b)) return;
    struct pp p = {a[0], b[1], pinned ? 0 : -1, 0};
    pthread_t t;
    if (pinned) pin(0);
    pthread_create(&t, 0, pp_thread, &p);
    char c = 'x';
    uint64_t t0 = now_ns(), n = 0;
    while (now_ns() - t0 < (uint64_t)(d * 1e9)) {
        for (int i = 0; i < 64; i++) {
            if (write(a[1], &c, 1) != 1 || read(b[0], &c, 1) != 1) return;
        }
        n += 64;
    }
    uint64_t e = now_ns() - t0;
    close(a[1]);  // thread sees EOF and exits
    pthread_join(t, 0);
    emit(pinned ? "ctxsw_pipe_pinned" : "ctxsw_pipe_unpinned", "\"ns_per_switch\":%.1f,\"ns_per_roundtrip\":%.1f",
         (double)e / (double)(2 * n), (double)e / (double)n);
}

static volatile int fx_turn;  // 0: main's turn, 1: helper's turn
static volatile int fx_stop;
static void fx_wait(volatile int *w, int val) {  // sleep while *w == val
    while (*w == val) syscall(SYS_futex, w, FUTEX_WAIT, val, 0, 0, 0);
}
static void fx_wake(volatile int *w) { syscall(SYS_futex, w, FUTEX_WAKE, 1, 0, 0, 0); }
static void *fx_thread(void *a) {
    (void)a;
    for (;;) {
        fx_wait(&fx_turn, 0);
        if (fx_stop) return 0;
        fx_turn = 0;
        fx_wake(&fx_turn);
    }
}
static void b_futex(double d) {
    pthread_t t;
    fx_turn = 0; fx_stop = 0;
    pthread_create(&t, 0, fx_thread, 0);
    uint64_t t0 = now_ns(), n = 0;
    while (now_ns() - t0 < (uint64_t)(d * 1e9)) {
        for (int i = 0; i < 64; i++) {
            fx_turn = 1;
            fx_wake(&fx_turn);
            fx_wait(&fx_turn, 1);
        }
        n += 64;
    }
    uint64_t e = now_ns() - t0;
    fx_stop = 1; fx_turn = 1;
    fx_wake(&fx_turn);
    pthread_join(t, 0);
    emit("futex_pingpong", "\"ns_per_roundtrip\":%.1f", (double)e / (double)n);
}

// fork[+exec]+wait loop. mode: 0 fork+_exit, 1 fork+exec of self "nop". With target != NULL the child execs that
// path with argv {target, arg}. pin >= 0 pins the parent (and so the children) to that CPU first.
// Besides us_per_op it reports minor faults per op (getrusage(RUSAGE_CHILDREN) delta; includes the exec'd image).
static void b_fork_x(const char *name, double d, int doexec, const char *target, const char *arg, int pin) {
    cpu_set_t old, one;
    int pinned = 0;
    if (pin >= 0) {
        sched_getaffinity(0, sizeof old, &old);
        CPU_ZERO(&one); CPU_SET(pin, &one);
        pinned = sched_setaffinity(0, sizeof one, &one) == 0;
        if (!pinned) { emit(name, "\"error\":\"pin failed\""); return; }
    }
    struct rusage r0, r1;
    getrusage(RUSAGE_CHILDREN, &r0);
    uint64_t t0 = now_ns(), n = 0;
    int bad = 0;
    while (now_ns() - t0 < (uint64_t)(d * 1e9)) {
        pid_t p = fork();
        if (p == 0) {
            if (doexec) {
                char *av[] = {(char *)(target ? target : self), (char *)(arg ? arg : "nop"), 0};
                execv(target ? target : self, av);
                _exit(127);
            }
            _exit(0);
        }
        if (p < 0) { emit(name, "\"error\":\"fork failed\""); goto out; }
        int st;
        waitpid(p, &st, 0);
        if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { bad = 1; break; }
        n++;
    }
    {
        uint64_t e = now_ns() - t0;
        getrusage(RUSAGE_CHILDREN, &r1);
        if (bad || n == 0) emit(name, "\"error\":\"child failed\"");
        else emit(name, "\"us_per_op\":%.1f,\"minflt_per_op\":%.1f,\"majflt_per_op\":%.2f", (double)e / (double)n / 1000.0,
                  (double)(r1.ru_minflt - r0.ru_minflt) / (double)n, (double)(r1.ru_majflt - r0.ru_majflt) / (double)n);
    }
out:
    if (pinned) sched_setaffinity(0, sizeof old, &old);
}
static void b_fork(double d, int doexec) {
    b_fork_x(doexec ? "fork_exec_wait" : "fork_exit_wait", d, doexec, 0, 0, -1);
}
// forkx: the L1 fxmeasure rows. argv: forkx <secs> <dynamic-helper path or -> <big-helper path or ->
//  fork_*_pin: parent pinned to CPU 0 (cross-vCPU wake cost = unpinned minus pinned); fork_exec_dyn: exec of a dynamically
//  linked copy of this binary; fork_exec_big: exec of the -DBIGIMG build "bignop" (2 MiB initialised .data, every page touched).
static void b_forkx(double d, const char *dyn, const char *big) {
    b_fork_x("fork_exit_wait_pin", d, 0, 0, 0, 0);
    b_fork_x("fork_exec_wait_pin", d, 1, 0, 0, 0);
    b_fork_x("fork_exec_wait_static", d, 1, 0, 0, -1);
    if (big && big[0] && strcmp(big, "-") != 0 && access(big, X_OK) == 0) {
        b_fork_x("fork_exec_big_wait", d, 1, big, "bignop", -1);
        b_fork_x("fork_exec_big_wait_pin", d, 1, big, "bignop", 0);
    }
    if (dyn && dyn[0] && strcmp(dyn, "-") != 0 && access(dyn, X_OK) == 0) {
        b_fork_x("fork_exec_dyn_wait", d, 1, dyn, "nop", -1);
        b_fork_x("fork_exec_dyn_wait_pin", d, 1, dyn, "nop", 0);
    }
}
// bignop: 2 MiB of non-zero initialised .data (it is in the file image); touch one byte per page
// only in the -DBIGIMG build (ec2bench-big), so the normal binary keeps its size
#ifdef BIGIMG
static volatile char bigdata[2u << 20] = {1};
static void bignop(void) {
    for (size_t o = 0; o < sizeof bigdata; o += 4096) bigdata[o] = (char)(bigdata[o] + 1);
}
#else
static void bignop(void) {}
#endif

// fork + exit + wait with a parent holding a 32 MiB read-only private file mapping, every page resident
// (fork must not copy clean file pages one by one).
static void b_forkmap(double d) {
    const size_t len = 32u << 20;
    char path[64]; snprintf(path, sizeof path, "/tmp/ec2bench-forkmap.%d", (int)getpid());
    // f2fs /root on LeandrOS: a demand-paged page-cache mapping (a small tmpfs private map is an eager copy).
    snprintf(path, sizeof path, "/root/ec2bench-forkmap.%d", (int)getpid());
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) { snprintf(path, sizeof path, "/tmp/ec2bench-forkmap.%d", (int)getpid()); fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600); }
    if (fd < 0 || ftruncate(fd, (off_t)len) != 0) { emit("fork_filemap_wait", "\"error\":\"file setup failed\""); return; }
    static char buf[1 << 16]; memset(buf, 0x5a, sizeof buf);
    for (size_t o = 0; o < len; o += sizeof buf) if (pwrite(fd, buf, sizeof buf, (off_t)o) < 0) break;
    unlink(path);
    volatile char *m = mmap(0, len, PROT_READ, MAP_PRIVATE, fd, 0);
    if (m == MAP_FAILED) { emit("fork_filemap_wait", "\"error\":\"mmap failed\""); close(fd); return; }
    unsigned sum = 0;
    for (size_t o = 0; o < len; o += 4096) sum += m[o];
    uint64_t t0 = now_ns(), n = 0;
    while (now_ns() - t0 < (uint64_t)(d * 1e9)) {
        pid_t p = fork();
        if (p == 0) _exit(0);
        if (p < 0) { emit("fork_filemap_wait", "\"error\":\"fork failed\""); break; }
        int st;
        waitpid(p, &st, 0);
        n++;
    }
    if (n) emit("fork_filemap_wait", "\"us_per_op\":%.1f,\"sum\":%u", (double)(now_ns() - t0) / (double)n / 1000.0, sum);
    munmap((void *)m, len); close(fd);
}

static void *thr_nop(void *a) { return a; }
static void b_thread(double d) {
    uint64_t t0 = now_ns(), n = 0;
    while (now_ns() - t0 < (uint64_t)(d * 1e9)) {
        pthread_t t;
        if (pthread_create(&t, 0, thr_nop, 0)) { emit("pthread_create_join", "\"error\":\"create failed\""); return; }
        pthread_join(t, 0);
        n++;
    }
    emit("pthread_create_join", "\"us_per_op\":%.1f", (double)(now_ns() - t0) / (double)n / 1000.0);
}

// spawnk: N processes alive at once (each parked in read()), then all released and reaped. Fixed N, so two kernels do the
// same work; repeated for at least `d` seconds (one round minimum).
static void b_spawnk(double d, int n) {
    if (n <= 0) n = 1000;
    pid_t *p = calloc((size_t)n, sizeof *p);
    uint64_t tf = 0, tr = 0, rounds = 0, t0 = now_ns();
    int fd[2], bad = !p;
    while (!bad && (rounds == 0 || now_ns() - t0 < (uint64_t)(d * 1e9))) {
        if (pipe(fd)) { bad = 1; break; }
        uint64_t a = now_ns();
        int k = 0;
        for (; k < n; k++) {
            if ((p[k] = fork()) == 0) { char c; close(fd[1]); while (read(fd[0], &c, 1) > 0) {} _exit(0); }
            if (p[k] < 0) { bad = 1; break; }
        }
        uint64_t b = now_ns();
        close(fd[1]); close(fd[0]);
        for (int i = 0; i < k; i++) { int st; if (waitpid(p[i], &st, 0) != p[i] || st) bad = 1; }
        tf += b - a; tr += now_ns() - b; rounds++;
    }
    free(p);
    if (bad) { emit("spawnk", "\"error\":\"fork or wait failed\""); return; }
    double ops = (double)rounds * n * 1000.0;
    emit("spawnk", "\"n\":%d,\"us_per_op\":%.2f,\"fork_us_per_op\":%.2f,\"reap_us_per_op\":%.2f", n, (double)(tf + tr) / ops, (double)tf / ops, (double)tr / ops);
}

static void b_mmap(double d) {
    double ns;
    LOOP(d, ns, { void *p = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0); munmap(p, 4096); });
    emit("mmap_munmap_4k", "\"ns_per_op\":%.1f", ns);
}
// mmapmt: N threads (default = online CPUs) share one mm; each loops mmap 64 KiB anon -> touch every page -> munmap.
// Reports the mean ns of the munmap call alone and the total mmap+touch+munmap cycles per second.
struct mmj { double secs; uint64_t ops, munmap_ns; };
static void *mmapmt_thread(void *a) {
    struct mmj *j = a;
    const size_t len = 64 * 1024;
    uint64_t t0 = now_ns(), end = t0 + (uint64_t)(j->secs * 1e9), n = 0, mu = 0;
    while (now_ns() < end) {
        char *p = mmap(0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) break;
        for (size_t o = 0; o < len; o += 4096) p[o] = 1;
        uint64_t a0 = now_ns();
        munmap(p, len);
        mu += now_ns() - a0;
        n++;
    }
    j->ops = n; j->munmap_ns = mu;
    return 0;
}
static void b_mmapmt(double d, int nt) {
    if (nt <= 0) nt = (int)sysconf(_SC_NPROCESSORS_ONLN);
    if (nt > 64) nt = 64;
    pthread_t t[64]; struct mmj j[64];
    uint64_t t0 = now_ns();
    for (int i = 0; i < nt; i++) { j[i] = (struct mmj){d, 0, 0}; pthread_create(&t[i], 0, mmapmt_thread, &j[i]); }
    for (int i = 0; i < nt; i++) pthread_join(t[i], 0);
    double el = (double)(now_ns() - t0) / 1e9;
    uint64_t ops = 0, mu = 0;
    for (int i = 0; i < nt; i++) { ops += j[i].ops; mu += j[i].munmap_ns; }
    if (!ops) { emit("mmapmt_64k", "\"error\":\"mmap\""); return; }
    emit("mmapmt_64k", "\"threads\":%d,\"ns_per_munmap\":%.1f,\"rate_per_s\":%.0f", nt, (double)mu / (double)ops, (double)ops / el);
}
static void b_fault(void) {
    size_t len = 256ul << 20, pg = 4096;
    char *p = mmap(0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) { emit("page_fault", "\"error\":\"mmap\""); return; }
    uint64_t t0 = now_ns();
    for (size_t o = 0; o < len; o += pg) p[o] = 1;
    uint64_t e = now_ns() - t0;
    munmap(p, len);
    emit("page_fault", "\"ns_per_page\":%.1f", (double)e / (double)(len / pg));
}

static void b_clock(double d) {
    struct timespec ts;
    double ns;
    LOOP(d, ns, clock_gettime(CLOCK_MONOTONIC, &ts));
    emit("clock_gettime_monotonic", "\"ns_per_call\":%.1f", ns);
    LOOP(d, ns, clock_gettime(CLOCK_REALTIME, &ts));
    emit("clock_gettime_realtime", "\"ns_per_call\":%.1f", ns);
    LOOP(d, ns, syscall(SYS_clock_gettime, CLOCK_MONOTONIC, &ts));
    emit("clock_gettime_syscall", "\"ns_per_call\":%.1f", ns);
}
static void b_sleepjitter(void) {
    static const long us[] = {50, 1000, 10000};
    for (int k = 0; k < 3; k++) {
        int n = us[k] <= 50 ? 1000 : us[k] <= 1000 ? 1000 : 200;
        uint64_t *v = malloc(sizeof(uint64_t) * n);
        struct timespec req = {0, us[k] * 1000};
        for (int i = 0; i < n; i++) {
            uint64_t t0 = now_ns();
            nanosleep(&req, 0);
            uint64_t e = now_ns() - t0;
            v[i] = e > (uint64_t)us[k] * 1000 ? e - (uint64_t)us[k] * 1000 : 0;
        }
        qsort(v, n, sizeof *v, cmp64);
        char nm[48];
        snprintf(nm, sizeof nm, "sleep_overshoot_%ldus", us[k]);
        emit(nm, "\"p50_us\":%.1f,\"p99_us\":%.1f", pct(v, n, .5) / 1e3, pct(v, n, .99) / 1e3);
        free(v);
    }
}

// ---- memory ----------------------------------------------------------------
static void b_memcpy(void) {
    static const size_t sz[] = {4096, 65536, 1 << 20, 16 << 20, 64 << 20};
    for (int k = 0; k < 5; k++) {
        char *a = malloc(sz[k]), *b = malloc(sz[k]);
        memset(a, 1, sz[k]); memset(b, 2, sz[k]);
        uint64_t t0 = now_ns(), bytes = 0;
        while (now_ns() - t0 < 300000000ull) {
            for (int i = 0; i < 8; i++) { a[i] = (char)(bytes >> 12); memcpy(b, a, sz[k]); __asm__ volatile("" :: "r"(a), "r"(b) : "memory"); }
            bytes += 8 * sz[k];
        }
        double s = (double)(now_ns() - t0) / 1e9;
        char nm[32];
        snprintf(nm, sizeof nm, "memcpy_%zuk", sz[k] >> 10);
        emit(nm, "\"gb_per_s\":%.2f", (double)bytes / s / 1e9);
        free(a); free(b);
    }
}
#define STN (8u << 20)  // doubles per array: 64 MiB each (fits 1 GiB instances, > LLC share)
static double *sa, *sb, *sc;
struct stj { int id, nt, op; };
static void *st_thread(void *x) {
    struct stj *j = x;
    size_t lo = (size_t)STN / j->nt * j->id, hi = (size_t)STN / j->nt * (j->id + 1);
    double q = 3.0;
    switch (j->op) {
    case 0: for (size_t i = lo; i < hi; i++) sc[i] = sa[i]; break;
    case 1: for (size_t i = lo; i < hi; i++) sb[i] = q * sc[i]; break;
    case 2: for (size_t i = lo; i < hi; i++) sc[i] = sa[i] + sb[i]; break;
    default: for (size_t i = lo; i < hi; i++) sa[i] = sb[i] + q * sc[i]; break;
    }
    return 0;
}
static void b_stream(int nt) {
    static const char *nm[] = {"copy", "scale", "add", "triad"};
    static const int arrays[] = {2, 2, 3, 3};
    sa = malloc(STN * 8ul); sb = malloc(STN * 8ul); sc = malloc(STN * 8ul);
    if (!sa || !sb || !sc) { emit("stream", "\"error\":\"alloc\""); return; }
    for (size_t i = 0; i < STN; i++) { sa[i] = 1; sb[i] = 2; sc[i] = 0; }
    for (int op = 0; op < 4; op++) {
        double best = 0;
        for (int rep = 0; rep < 5; rep++) {
            pthread_t t[16]; struct stj j[16];
            uint64_t t0 = now_ns();
            for (int i = 0; i < nt; i++) { j[i] = (struct stj){i, nt, op}; pthread_create(&t[i], 0, st_thread, &j[i]); }
            for (int i = 0; i < nt; i++) pthread_join(t[i], 0);
            double s = (double)(now_ns() - t0) / 1e9;
            double gb = (double)arrays[op] * STN * 8 / s / 1e9;
            if (gb > best) best = gb;
        }
        char b[40];
        snprintf(b, sizeof b, "stream_%s_%dt", nm[op], nt);
        emit(b, "\"gb_per_s\":%.2f", best);
    }
    free(sa); free(sb); free(sc);
}

// ---- network ---------------------------------------------------------------
static int mk_addr(struct sockaddr_in *a, const char *host, int port) {
    memset(a, 0, sizeof *a);
    a->sin_family = AF_INET;
    a->sin_port = htons((uint16_t)port);
    return inet_pton(AF_INET, host, &a->sin_addr) == 1 ? 0 : -1;
}
static int listen_sock(int type, int port) {
    int s = socket(AF_INET, type, 0), one = 1;
    setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in a;
    const char *on = getenv("EC2BENCH_BIND");   // default: every interface
    if (mk_addr(&a, on && *on ? on : "0.0.0.0", port)) { fprintf(stderr, "EC2BENCH_BIND: bad address\n"); exit(1); }
    if (bind(s, (void *)&a, sizeof a) || (type == SOCK_STREAM && listen(s, 64))) { perror("bind"); exit(1); }
    return s;
}
/* idle N PORT: hold N bound, idle UDP sockets (PORT..PORT+N-1) for the stack-scan cost of a busy host. */
static void idle_socks(int n, int port) {
    for (int i = 0; i < n; i++) {
        int s = socket(AF_INET, SOCK_DGRAM, 0);
        struct sockaddr_in a;
        mk_addr(&a, "127.0.0.1", port + i);
        if (s < 0 || bind(s, (void *)&a, sizeof a)) { perror("idle"); exit(1); }
    }
    for (;;) pause();
}
static int wait_in(int fd, int ms) {
    struct pollfd p = {fd, POLLIN, 0};
    return poll(&p, 1, ms) > 0;
}
static void report_rr(const char *name, uint64_t *v, size_t n, size_t lost, double secs, int size) {
    qsort(v, n, sizeof *v, cmp64);
    emit(name, "\"size\":%d,\"n\":%zu,\"lost\":%zu,\"p50_us\":%.1f,\"p99_us\":%.1f,\"p999_us\":%.1f,\"rate_per_s\":%.0f",
         size, n, lost, pct(v, n, .5) / 1e3, pct(v, n, .99) / 1e3, pct(v, n, .999) / 1e3, (double)n / secs);
}
static void udprr_server(int port) {
    int s = listen_sock(SOCK_DGRAM, port);
    static char buf[65536];
    for (;;) {
        struct sockaddr_in from; socklen_t fl = sizeof from;
        ssize_t n = recvfrom(s, buf, sizeof buf, 0, (void *)&from, &fl);
        if (n > 0) sendto(s, buf, (size_t)n, 0, (void *)&from, fl);
    }
}
static void udprr(const char *host, int port, int size, double secs) {
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a;
    if (mk_addr(&a, host, port) || connect(s, (void *)&a, sizeof a)) { emit("udprr", "\"error\":\"connect\""); return; }
    char *buf = calloc(1, (size_t)size);
    size_t cap = 4u << 20, n = 0, lost = 0;
    uint64_t *v = malloc(cap * sizeof *v);
    uint64_t t0 = now_ns();
    while (now_ns() - t0 < (uint64_t)(secs * 1e9) && n < cap) {
        uint64_t a0 = now_ns();
        send(s, buf, (size_t)size, 0);
        if (!wait_in(s, 1000)) { lost++; continue; }
        if (recv(s, buf, (size_t)size, 0) <= 0) { lost++; continue; }
        v[n++] = now_ns() - a0;
    }
    char nm[40];
    snprintf(nm, sizeof nm, "udprr_%d", size);
    report_rr(nm, v, n, lost, (double)(now_ns() - t0) / 1e9, size);
}
static void tcprr_server(int port) {
    int ls = listen_sock(SOCK_STREAM, port);
    static char buf[65536];
    for (;;) {
        int c = accept(ls, 0, 0), one = 1;
        if (c < 0) continue;
        setsockopt(c, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
        ssize_t n;
        while ((n = recv(c, buf, sizeof buf, 0)) > 0) {
            ssize_t o = 0;
            while (o < n) { ssize_t w = send(c, buf + o, (size_t)(n - o), 0); if (w <= 0) break; o += w; }
        }
        close(c);
    }
}
static int full_recv(int s, char *b, int n) {
    int o = 0;
    while (o < n) { ssize_t r = recv(s, b + o, (size_t)(n - o), 0); if (r <= 0) return -1; o += (int)r; }
    return 0;
}
static void tcprr(const char *host, int port, int size, double secs) {
    int s = socket(AF_INET, SOCK_STREAM, 0), one = 1;
    struct sockaddr_in a;
    if (mk_addr(&a, host, port) || connect(s, (void *)&a, sizeof a)) { emit("tcprr", "\"error\":\"connect\""); return; }
    setsockopt(s, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
    char *buf = calloc(1, (size_t)size);
    size_t cap = 4u << 20, n = 0;
    uint64_t *v = malloc(cap * sizeof *v);
    uint64_t t0 = now_ns();
    while (now_ns() - t0 < (uint64_t)(secs * 1e9) && n < cap) {
        uint64_t a0 = now_ns();
        if (send(s, buf, (size_t)size, 0) != size || full_recv(s, buf, size)) break;
        v[n++] = now_ns() - a0;
    }
    char nm[40];
    snprintf(nm, sizeof nm, "tcprr_%d", size);
    report_rr(nm, v, n, 0, (double)(now_ns() - t0) / 1e9, size);
}

static void *tcp_conn(void *x) {
    int c = (int)(intptr_t)x;
    static const int sz = 128 * 1024;
    char *buf = malloc(sz);
    char hdr[8];
    if (full_recv(c, hdr, 8) == 0) {
        if (hdr[0] == 'S') {  // client sends: sink until EOF
            while (recv(c, buf, sz, 0) > 0) {}
        } else {  // 'R': client receives: send for N seconds
            double secs = atof(hdr + 1);
            uint64_t t0 = now_ns();
            memset(buf, 7, sz);
            while (now_ns() - t0 < (uint64_t)(secs * 1e9)) if (send(c, buf, sz, MSG_NOSIGNAL) <= 0) break;
        }
    }
    close(c);
    free(buf);
    return 0;
}
static void tcpsrv(int port) {
    int ls = listen_sock(SOCK_STREAM, port);
    for (;;) {
        int c = accept(ls, 0, 0);
        if (c < 0) continue;
        pthread_t t;
        pthread_create(&t, 0, tcp_conn, (void *)(intptr_t)c);
        pthread_detach(t);
    }
}
struct tcj { const char *host; int port; double secs; char mode; uint64_t bytes; int err; };
static void *tcp_client(void *x) {
    struct tcj *j = x;
    int s = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a;
    if (mk_addr(&a, j->host, j->port) || connect(s, (void *)&a, sizeof a)) { j->err = 1; return 0; }
    char hdr[8] = {0};
    snprintf(hdr, sizeof hdr, "%c%.1f", j->mode, j->secs);
    send(s, hdr, 8, 0);
    static const int sz = 128 * 1024;
    char *buf = calloc(1, sz);
    uint64_t t0 = now_ns();
    if (j->mode == 'S') {
        while (now_ns() - t0 < (uint64_t)(j->secs * 1e9)) {
            ssize_t w = send(s, buf, sz, MSG_NOSIGNAL);
            if (w <= 0) break;
            j->bytes += (uint64_t)w;
        }
        shutdown(s, SHUT_WR);
        while (recv(s, buf, sz, 0) > 0) {}
    } else {
        ssize_t r;
        while ((r = recv(s, buf, sz, 0)) > 0) j->bytes += (uint64_t)r;
    }
    close(s);
    free(buf);
    return 0;
}
static void tcp_bench(const char *host, int port, double secs, int nt, char mode) {
    pthread_t t[64]; struct tcj j[64];
    if (nt > 64) nt = 64;
    double b0 = 0, t0c = 0, b1 = 0, t1c = 0;
    int have = cpu_snap(&b0, &t0c) == 0;
    uint64_t t0 = now_ns();
    for (int i = 0; i < nt; i++) { j[i] = (struct tcj){host, port, secs, mode, 0, 0}; pthread_create(&t[i], 0, tcp_client, &j[i]); }
    uint64_t total = 0;
    int err = 0;
    for (int i = 0; i < nt; i++) { pthread_join(t[i], 0); total += j[i].bytes; err |= j[i].err; }
    double e = (double)(now_ns() - t0) / 1e9;
    double cpu = have && cpu_snap(&b1, &t1c) == 0 ? cpu_pct(b0, t0c, b1, t1c) : -1;
    char nm[40];
    snprintf(nm, sizeof nm, "tcp_%s_P%d", mode == 'S' ? "tx" : "rx", nt);
    emit(nm, "\"gbit_per_s\":%.3f,\"cpu_pct\":%.1f,\"errors\":%d", (double)total * 8 / e / 1e9, cpu, err);
}

static void udpsink(int port, double maxsecs) {
    int s = listen_sock(SOCK_DGRAM, port);
    static char buf[65536];
    uint64_t n = 0, t0 = 0, tl = 0;
    double b0 = 0, c0 = 0, b1, c1;
    int have = 0;
    for (;;) {
        if (!wait_in(s, n ? 1500 : (int)(maxsecs * 1000) + 10000)) break;
        if (recv(s, buf, sizeof buf, 0) <= 0) continue;
        if (!n) { t0 = now_ns(); have = cpu_snap(&b0, &c0) == 0; }
        n++;
        tl = now_ns();
    }
    double e = n ? (double)(tl - t0) / 1e9 : 1;
    double cpu = have && cpu_snap(&b1, &c1) == 0 ? cpu_pct(b0, c0, b1, c1) : -1;
    emit("udp_rx", "\"packets\":%llu,\"mpps\":%.4f,\"cpu_pct\":%.1f", (unsigned long long)n, (double)n / e / 1e6, cpu);
}
static void udpblast(const char *host, int port, int size, double secs) {
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a;
    if (mk_addr(&a, host, port) || connect(s, (void *)&a, sizeof a)) { emit("udp_tx", "\"error\":\"connect\""); return; }
    char *buf = calloc(1, (size_t)size);
    uint64_t n = 0, err = 0, t0 = now_ns();
    double b0 = 0, c0 = 0, b1, c1;
    int have = cpu_snap(&b0, &c0) == 0;
    while (now_ns() - t0 < (uint64_t)(secs * 1e9)) {
        for (int i = 0; i < 64; i++) { if (send(s, buf, (size_t)size, 0) < 0) err++; else n++; }
    }
    double e = (double)(now_ns() - t0) / 1e9;
    double cpu = have && cpu_snap(&b1, &c1) == 0 ? cpu_pct(b0, c0, b1, c1) : -1;
    emit("udp_tx", "\"size\":%d,\"sent\":%llu,\"send_errors\":%llu,\"mpps\":%.4f,\"cpu_pct\":%.1f", size,
         (unsigned long long)n, (unsigned long long)err, (double)n / e / 1e6, cpu);
}

// ---- block device / file I/O (fio-like, psync engine) -----------------------
struct bj { int fd; int rnd, wr; size_t bs; uint64_t lo, span; double secs; uint64_t seed; uint64_t ops, bytes; uint64_t *lat; size_t nlat, cap; int err; };
static void *blk_thread(void *x) {
    struct bj *j = x;
    void *buf;
    if (posix_memalign(&buf, 4096, j->bs)) { j->err = 1; return 0; }
    memset(buf, 0x5a, j->bs);
    uint64_t nblk = j->span / j->bs, pos = 0, s = j->seed | 1;
    uint64_t t0 = now_ns();
    while (now_ns() - t0 < (uint64_t)(j->secs * 1e9)) {
        uint64_t blk;
        if (j->rnd) { s ^= s << 13; s ^= s >> 7; s ^= s << 17; blk = s % nblk; }
        else { blk = pos++ % nblk; }
        off_t off = (off_t)(j->lo + blk * j->bs);
        uint64_t a0 = now_ns();
        ssize_t r = j->wr ? pwrite(j->fd, buf, j->bs, off) : pread(j->fd, buf, j->bs, off);
        uint64_t l = now_ns() - a0;
        if (r != (ssize_t)j->bs) { j->err = errno ? errno : 5; break; }
        j->ops++; j->bytes += j->bs;
        if (j->nlat < j->cap) j->lat[j->nlat++] = l;
    }
    free(buf);
    return 0;
}
static void blk_bench(int argc, char **argv) {
    if (argc < 7) { fprintf(stderr, "blk PATH MODE BS THREADS SECS [direct] [size_mib]\n"); exit(2); }
    const char *path = argv[2], *mode = argv[3];
    size_t bs = (size_t)atol(argv[4]);
    int nt = atoi(argv[5]);
    double secs = atof(argv[6]);
    int direct = argc > 7 ? atoi(argv[7]) : 1;
    int wr = strstr(mode, "write") != 0, rnd = strncmp(mode, "rand", 4) == 0;
    if (wr && (!getenv("EC2BENCH_ALLOW_WRITE") || strcmp(getenv("EC2BENCH_ALLOW_WRITE"), "1"))) {
        fprintf(stderr, "refusing a write test without EC2BENCH_ALLOW_WRITE=1\n");
        exit(2);
    }
    int fl = wr ? O_RDWR : O_RDONLY, used_direct = direct;
    int fd = direct ? open(path, fl | O_DIRECT) : -1;
    if (fd < 0) { used_direct = 0; fd = open(path, fl); }
    if (fd < 0) { emit("blk", "\"error\":\"open %s\"", strerror(errno)); return; }
    uint64_t size = argc > 8 ? (uint64_t)atol(argv[8]) << 20 : (uint64_t)lseek(fd, 0, SEEK_END);
    uint64_t real_mib = size >> 20;
    if (size > (4ull << 30)) size = 4ull << 30;
    if (size < bs * 16) { emit("blk", "\"error\":\"size unknown or too small (%llu)\"", (unsigned long long)size); return; }
    if (nt > 64) nt = 64;
    pthread_t t[64]; struct bj j[64];
    uint64_t slice = rnd ? size : size / (uint64_t)nt / bs * bs;
    for (int i = 0; i < nt; i++) {
        j[i] = (struct bj){fd, rnd, wr, bs, rnd ? 0 : slice * (uint64_t)i, slice, secs, 0x9e3779b97f4a7c15ull * (uint64_t)(i + 1), 0, 0, 0, 0, 0, 0};
        j[i].cap = 1u << 20;
        j[i].lat = malloc(j[i].cap * sizeof(uint64_t));
    }
    double b0 = 0, c0 = 0, b1, c1;
    int have = cpu_snap(&b0, &c0) == 0;
    uint64_t t0 = now_ns();
    for (int i = 0; i < nt; i++) pthread_create(&t[i], 0, blk_thread, &j[i]);
    for (int i = 0; i < nt; i++) pthread_join(t[i], 0);
    double e = (double)(now_ns() - t0) / 1e9;
    double cpu = have && cpu_snap(&b1, &c1) == 0 ? cpu_pct(b0, c0, b1, c1) : -1;
    uint64_t ops = 0, bytes = 0, tot = 0;
    int err = 0;
    for (int i = 0; i < nt; i++) { ops += j[i].ops; bytes += j[i].bytes; tot += j[i].nlat; if (j[i].err) err = j[i].err; }
    uint64_t *all = malloc((tot + 1) * sizeof *all);
    size_t k = 0;
    for (int i = 0; i < nt; i++) { memcpy(all + k, j[i].lat, j[i].nlat * sizeof *all); k += j[i].nlat; }
    qsort(all, k, sizeof *all, cmp64);
    char nm[64];
    snprintf(nm, sizeof nm, "blk_%s_%zuk_j%d", mode, bs >> 10, nt);
    emit(nm, "\"size_mib\":%llu,\"iops\":%.0f,\"mb_per_s\":%.1f,\"clat_p50_us\":%.1f,\"clat_p99_us\":%.1f,\"direct\":%d,\"cpu_pct\":%.1f,\"errno\":%d",
         (unsigned long long)real_mib, (double)ops / e, (double)bytes / e / 1e6, pct(all, k, .5) / 1e3, pct(all, k, .99) / 1e3, used_direct, cpu, err);
}

// sockcost: ns per call of the socket syscalls the UDP sink/blast loops use (lane tcpperf).
static void sockcost(void) {
    int s = listen_sock(SOCK_DGRAM, 5299), c = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a; mk_addr(&a, "127.0.0.1", 5299);
    char buf[64] = {0};
    struct pollfd p = {s, POLLIN, 0};
    const int N = 100000;
    uint64_t t0 = now_ns();
    for (int i = 0; i < N; i++) poll(&p, 1, 0);
    uint64_t t1 = now_ns();
    for (int i = 0; i < N; i++) recv(s, buf, sizeof buf, MSG_DONTWAIT);
    uint64_t t2 = now_ns();
    for (int i = 0; i < 400; i++) sendto(c, buf, 64, 0, (void *)&a, sizeof a);
    uint64_t t3 = now_ns();
    usleep(20000);
    uint64_t t4 = now_ns();
    int got = 0;
    for (int i = 0; i < 400; i++) if (recv(s, buf, sizeof buf, MSG_DONTWAIT) > 0) got++;
    uint64_t t5 = now_ns();
    emit("sockcost", "\"poll0_ns\":%.0f,\"recv_eagain_ns\":%.0f,\"sendto_ns\":%.0f,\"recv_hit_ns\":%.0f,\"got\":%d",
         (double)(t1 - t0) / N, (double)(t2 - t1) / N, (double)(t3 - t2) / 400, got ? (double)(t5 - t4) / got : 0.0, got);
}

// ---- filesystem rows (lane fsperf): `fsmkdata DIR` builds DIR/pfb, `fs CASE DIR SECS` times one row ----
#include <dirent.h>
#include <sys/stat.h>
#define FS_BIG (256u << 20)
#define FS_MID (64u << 20)
static char fs_root[400];
static void fs_path(char *o, size_t n, const char *rel) { snprintf(o, n, "%s/%s", fs_root, rel); }
static unsigned long long fs_nvme_sectors(void) {
    FILE *f = fopen("/proc/diskstats", "r");
    char l[512]; unsigned long long tot = 0;
    while (f && fgets(l, sizeof l, f)) {
        unsigned ma, mi; char nm[64]; unsigned long long a, b, c;
        if (sscanf(l, "%u %u %63s %llu %llu %llu", &ma, &mi, nm, &a, &b, &c) == 6 && strncmp(nm, "nvme", 4) == 0 && strchr(nm + 4, 'p') == 0) tot += c;
    }
    if (f) fclose(f);
    return tot;
}
static int fs_drop(void) {
    sync();
    int fd = open("/proc/sys/vm/drop_caches", O_WRONLY);
    if (fd < 0) return errno;
    int r = write(fd, "3\n", 2) == 2 ? 0 : errno;
    close(fd);
    return r;
}
static void fs_mkfile(const char *p, uint64_t size, uint64_t seed) {
    int fd = open(p, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (fd < 0) { fprintf(stderr, "fsmkdata: %s: %s\n", p, strerror(errno)); exit(1); }
    static char buf[1 << 20];
    uint64_t s = seed | 1;
    for (uint64_t off = 0; off < size;) {
        size_t n = size - off < sizeof buf ? (size_t)(size - off) : sizeof buf;
        for (size_t i = 0; i < n; i += 8) { s ^= s << 13; s ^= s >> 7; s ^= s << 17; memcpy(buf + i, &s, n - i < 8 ? n - i : 8); }
        if (write(fd, buf, n) != (ssize_t)n) { fprintf(stderr, "fsmkdata: write %s: %s\n", p, strerror(errno)); exit(1); }
        off += n;
    }
    fsync(fd);
    close(fd);
}
static void fs_mkdata(const char *dir) {
    char p[512], q[512];
    snprintf(fs_root, sizeof fs_root, "%s/pfb", dir);
    mkdir(fs_root, 0755);
    const char *ds[] = {"s", "s/a", "s/a/b", "s/a/b/c", "cold", "d10k", "bin", "work"};
    for (unsigned i = 0; i < sizeof ds / sizeof *ds; i++) { fs_path(p, sizeof p, ds[i]); mkdir(p, 0755); }
    fs_path(p, sizeof p, "s/a/b/c/f"); fs_mkfile(p, 100, 1);
    for (int i = 0; i < 2000; i++) { snprintf(q, sizeof q, "%s/cold/f%04d", fs_root, i); fs_mkfile(q, 100, (uint64_t)i + 7); }
    for (int i = 0; i < 10000; i++) {
        snprintf(q, sizeof q, "%s/d10k/entry_%05d", fs_root, i);
        int fd = open(q, O_CREAT | O_WRONLY, 0644);
        if (fd < 0) { fprintf(stderr, "fsmkdata: %s\n", strerror(errno)); exit(1); }
        close(fd);
    }
    fs_path(p, sizeof p, "big"); fs_mkfile(p, FS_BIG, 0x1234);
    fs_path(p, sizeof p, "mid"); fs_mkfile(p, FS_MID, 0x5678);
    // the exec target: a copy of this static binary
    int in = open("/proc/self/exe", O_RDONLY);
    fs_path(p, sizeof p, "bin/nop");
    int out = open(p, O_CREAT | O_WRONLY | O_TRUNC, 0755);
    char b[65536]; ssize_t r;
    while (in >= 0 && out >= 0 && (r = read(in, b, sizeof b)) > 0) if (write(out, b, (size_t)r) != r) break;
    if (in >= 0) close(in);
    if (out >= 0) { fsync(out); close(out); }
    sync();
    printf("fsmkdata ok %s\n", fs_root);
}

struct fw { int kind, tid; double secs; char p[480]; uint64_t ops; int err; };
static void *fs_worker(void *x) {
    struct fw *w = x;
    struct stat st;
    char f[600];
    uint64_t t0 = now_ns(), lim = (uint64_t)(w->secs * 1e9);
    unsigned n = 0;
    do {
        for (int i = 0; i < 16; i++, n++) {
            if (w->kind == 0) { if (stat(w->p, &st)) w->err = errno; }
            else if (w->kind == 1) { int fd = open(w->p, O_RDONLY); if (fd < 0) w->err = errno; else close(fd); }
            else if (w->kind == 2) { if (stat(w->p, &st) == 0) w->err = EEXIST; }
            else if (w->kind == 4) { int fd = open(w->p, O_RDONLY); if (fd >= 0) { close(fd); w->err = EEXIST; } else if (errno != ENOENT) w->err = errno; }
            else if (w->kind == 5) { if (access(w->p, F_OK) == 0) w->err = EEXIST; }
            else if (w->kind == 6) {   // one rename, there on even calls and back on odd ones
                char g[600]; snprintf(f, sizeof f, "%s/r0", w->p); snprintf(g, sizeof g, "%s/r1", w->p);
                if (rename(n & 1 ? g : f, n & 1 ? f : g)) w->err = errno;
            }
            else {
                snprintf(f, sizeof f, "%s/c%u", w->p, n & 63);
                int fd = open(f, O_CREAT | O_WRONLY | O_TRUNC, 0644);
                if (fd < 0) w->err = errno + 1000; else close(fd);
                if (unlink(f)) w->err = errno + 2000;
            }
            w->ops++;
        }
    } while (now_ns() - t0 < lim && !w->err);
    return 0;
}
// kind 0 stat hot, 1 open+close, 2 stat missing, 3 create+unlink, 4 open missing, 5 access missing, 6 rename
static void fs_threads(const char *name, int kind, int nt, double secs) {
    pthread_t t[16]; struct fw w[16];
    char dir[512];
    if (nt > 16) nt = 16;
    for (int i = 0; i < nt; i++) {
        memset(&w[i], 0, sizeof w[i]);
        w[i].kind = kind; w[i].tid = i; w[i].secs = secs;
        if (kind == 3 || kind == 6) { snprintf(dir, sizeof dir, "work/t%d", i); fs_path(w[i].p, sizeof w[i].p, dir); mkdir(w[i].p, 0755); }
        else fs_path(w[i].p, sizeof w[i].p, (kind == 2 || kind == 4 || kind == 5) ? "s/a/b/c/nope" : "s/a/b/c/f");
    }
    for (int i = 0; i < nt && kind == 6; i++) {
        snprintf(dir, sizeof dir, "%s/r0", w[i].p);
        int fd = open(dir, O_CREAT | O_WRONLY, 0644); if (fd >= 0) close(fd);
    }
    uint64_t t0 = now_ns();
    for (int i = 0; i < nt; i++) pthread_create(&t[i], 0, fs_worker, &w[i]);
    for (int i = 0; i < nt; i++) pthread_join(t[i], 0);
    double e = (double)(now_ns() - t0) / 1e9;
    uint64_t ops = 0; int err = 0;
    for (int i = 0; i < nt; i++) { ops += w[i].ops; if (w[i].err) err = w[i].err; }
    char nm[64]; snprintf(nm, sizeof nm, "%s_t%d", name, nt);
    emit(nm, "\"iops\":%.0f,\"ns_per_op\":%.0f,\"errno\":%d", (double)ops / e, e * 1e9 * nt / (double)(ops ? ops : 1), err);
}
static void fs_getdents(void) {
    char p[512]; fs_path(p, sizeof p, "d10k");
    int dr = fs_drop(), cnt = 0;
    unsigned long long sc0 = fs_nvme_sectors();
    uint64_t t0 = now_ns();
    DIR *d = opendir(p); struct dirent *e;
    while (d && (e = readdir(d))) cnt++;
    if (d) closedir(d);
    double cold = (double)(now_ns() - t0);
    unsigned long long sc = fs_nvme_sectors() - sc0;
    uint64_t t1 = now_ns(); int tot = 0;
    for (int r = 0; r < 10; r++) { d = opendir(p); while (d && (e = readdir(d))) tot++; if (d) closedir(d); }
    double hot = (double)(now_ns() - t1);
    emit("getdents_10k", "\"entries\":%d,\"cold_ns_per_entry\":%.0f,\"ns_per_op\":%.0f,\"sectors\":%llu,\"drop_err\":%d,\"errno\":%d", cnt, cnt ? cold / cnt : 0.0, tot ? hot / tot : 0.0, sc, dr, d || cnt ? 0 : errno);
}
static void fs_stat_cold(void) {
    char q[600]; struct stat st; int err = 0;
    int dr = fs_drop();
    unsigned long long sc0 = fs_nvme_sectors();
    uint64_t t0 = now_ns();
    for (int i = 0; i < 2000; i++) { snprintf(q, sizeof q, "%s/cold/f%04d", fs_root, i); if (stat(q, &st)) err = errno; }
    double e = (double)(now_ns() - t0) / 2000;
    emit("stat_cold", "\"ns_per_op\":%.0f,\"sectors\":%llu,\"drop_err\":%d,\"errno\":%d", e, fs_nvme_sectors() - sc0, dr, err);
}
static void fs_lockstat(const char *tag);
static void fs_seq(const char *name, int cold) {
    static char buf[131072];
    char p[512]; fs_path(p, sizeof p, "big");
    int dr = 0, err = 0;
    int fd = open(p, O_RDONLY);
    if (fd < 0) { emit(name, "\"errno\":%d", errno); return; }
    if (!cold) { while (read(fd, buf, sizeof buf) > 0) { } lseek(fd, 0, SEEK_SET); } else { dr = fs_drop(); }
    unsigned long long sc0 = fs_nvme_sectors();
    fs_lockstat("SA");
    uint64_t t0 = now_ns(), tot = 0; ssize_t r;
    while ((r = read(fd, buf, sizeof buf)) > 0) tot += (uint64_t)r;
    if (r < 0) err = errno;
    double e = (double)(now_ns() - t0) / 1e9;
    fs_lockstat("SB");
    close(fd);
    emit(name, "\"mb_per_s\":%.1f,\"gb_per_s\":%.3f,\"bytes\":%llu,\"sectors\":%llu,\"drop_err\":%d,\"errno\":%d", (double)tot / e / 1e6, (double)tot / e / 1e9, (unsigned long long)tot, fs_nvme_sectors() - sc0, dr, err);
}
static void fs_rand(const char *name, int cold, double secs) {
    static char buf[4096];
    char p[512]; fs_path(p, sizeof p, "big");
    int fd = open(p, O_RDONLY), dr = 0, err = 0;
    if (fd < 0) { emit(name, "\"errno\":%d", errno); return; }
    if (!cold) { static char b2[131072]; while (read(fd, b2, sizeof b2) > 0) ; } else dr = fs_drop();
    unsigned long long sc0 = fs_nvme_sectors();
    uint64_t s = 0x9e3779b97f4a7c15ull, ops = 0, t0 = now_ns(), lim = (uint64_t)(secs * 1e9);
    do {
        for (int i = 0; i < 16; i++) {
            s ^= s << 13; s ^= s >> 7; s ^= s << 17;
            if (pread(fd, buf, sizeof buf, (off_t)((s % (FS_BIG / 4096)) * 4096)) != (ssize_t)sizeof buf) err = errno ? errno : 5;
            ops++;
        }
    } while (now_ns() - t0 < lim && !err);
    double e = (double)(now_ns() - t0) / 1e9;
    close(fd);
    emit(name, "\"iops\":%.0f,\"ns_per_op\":%.0f,\"sectors\":%llu,\"drop_err\":%d,\"errno\":%d", (double)ops / e, e * 1e9 / (double)ops, fs_nvme_sectors() - sc0, dr, err);
}
static void fs_write_fsync(double secs) {
    static char buf[4096];
    char p[512]; fs_path(p, sizeof p, "work/wf");
    memset(buf, 0x77, sizeof buf);
    int fd = open(p, O_CREAT | O_WRONLY | O_TRUNC, 0644), err = 0;
    if (fd < 0) { emit("write_fsync_4k", "\"errno\":%d", errno); return; }
    uint64_t ops = 0, t0 = now_ns(), lim = (uint64_t)(secs * 1e9);
    do {
        if (pwrite(fd, buf, sizeof buf, (off_t)((ops % 256) * 4096)) != (ssize_t)sizeof buf || fsync(fd)) err = errno ? errno : 5;
        ops++;
    } while (now_ns() - t0 < lim && !err);
    double e = (double)(now_ns() - t0) / 1e9;
    close(fd); unlink(p);
    emit("write_fsync_4k", "\"iops\":%.0f,\"us_per_op\":%.1f,\"errno\":%d", (double)ops / e, e * 1e6 / (double)ops, err);
}
// Lane servefastw: 4 KiB pwrite over a 1 MiB window (no fsync) and fstat of an open descriptor, the two calls a Serve mount's
// FastFs answers without a message round trip when `serve.fastw` is on.
static void fs_pwrite4k(double secs) {
    static char buf[4096];
    char p[512]; fs_path(p, sizeof p, "work/pw");
    memset(buf, 0x5a, sizeof buf);
    int fd = open(p, O_CREAT | O_WRONLY | O_TRUNC, 0644), err = 0;
    if (fd < 0) { emit("pwrite_4k", "\"errno\":%d", errno); return; }
    uint64_t ops = 0, t0 = now_ns(), lim = (uint64_t)(secs * 1e9);
    do {
        for (int i = 0; i < 64; i++, ops++)
            if (pwrite(fd, buf, sizeof buf, (off_t)((ops % 256) * 4096)) != (ssize_t)sizeof buf) err = errno ? errno : 5;
    } while (now_ns() - t0 < lim && !err);
    double e = (double)(now_ns() - t0) / 1e9;
    close(fd); unlink(p);
    emit("pwrite_4k", "\"iops\":%.0f,\"ns_per_op\":%.0f,\"errno\":%d", (double)ops / e, e * 1e9 / (double)ops, err);
}
// Overwrites of a cached 1 MiB file, `len` bytes a call, by `nt` threads with a file each (kernel knob `fscore.onecopy=`).
struct ow { char p[480]; size_t len; double secs; uint64_t ops, ns; int err; };
static void *ow_worker(void *x) {
    struct ow *w = x;
    const size_t size = 1u << 20;
    char *buf = malloc(size);
    int fd = open(w->p, O_CREAT | O_RDWR | O_TRUNC, 0644);
    if (!buf || fd < 0) { w->err = errno ? errno : ENOMEM; if (fd >= 0) close(fd); free(buf); return 0; }
    memset(buf, 0x3c, size);
    if (pwrite(fd, buf, size, 0) != (ssize_t)size) w->err = errno ? errno : EIO;
    uint64_t t0 = now_ns(), lim = (uint64_t)(w->secs * 1e9);
    while (!w->err && now_ns() - t0 < lim)
        for (int i = 0; i < 16; i++, w->ops++) {
            size_t at = (size_t)(w->ops % (size / w->len)) * w->len;
            if (pwrite(fd, buf + at, w->len, (off_t)at) != (ssize_t)w->len) w->err = errno ? errno : EIO;
        }
    w->ns = now_ns() - t0;
    close(fd); unlink(w->p); free(buf);
    return 0;
}
// Runs the `nt` (up to 4) writers for `secs`. Returns an errno; *ops = what they did together, *ns = what one operation of one took.
static int ow_run(size_t len, int nt, double secs, uint64_t *ops, double *ns) {
    pthread_t t[4]; struct ow w[4];
    uint64_t took = 0; int err = 0, up = 0;
    memset(w, 0, sizeof w);
    for (int i = 0; i < nt; i++) {
        char rel[32]; snprintf(rel, sizeof rel, "work/ow%d", i); fs_path(w[i].p, sizeof w[i].p, rel);
        w[i].len = len; w[i].secs = secs;
    }
    *ops = 0;
    while (up < nt && !(err = pthread_create(&t[up], 0, ow_worker, &w[up]))) up++;
    for (int i = 0; i < up; i++) { pthread_join(t[i], 0); *ops += w[i].ops; took += w[i].ns; if (w[i].err) err = w[i].err; }
    *ns = (double)took / (double)(*ops ? *ops : 1);
    return err;
}
static void fs_overwrite(const char *name, size_t len, int nt, double secs) {
    uint64_t t0 = now_ns(), ops; double ns;
    int err = ow_run(len, nt, secs, &ops, &ns);
    double e = (double)(now_ns() - t0) / 1e9;
    emit(name, "\"iops\":%.0f,\"ns_per_op\":%.0f,\"errno\":%d", (double)ops / e, e * 1e9 * nt / (double)(ops ? ops : 1), err);
}
// O_DIRECT overwrites of blocks that are on the disk already, `len` bytes a call one after the other, by `nt` threads with a 16 MiB
// file each. The files are written, synced and part of a checkpoint before the clock starts, so a call is only the transfer and what
// the file system does around it. `len` 0: 4 KiB pwrite + fsync instead, over a 1 MiB window of each file, through the page cache.
#define DW_SIZE ((size_t)16 << 20)
struct dw { char p[480]; size_t len; double secs; uint64_t ops; int err, fd; char *buf; };
static void dw_setup(struct dw *w) {
    w->fd = -1;
    if (posix_memalign((void **)&w->buf, 4096, 1u << 20)) { w->buf = 0; w->err = ENOMEM; return; }
    memset(w->buf, 0x3d, 1u << 20);
    int fd = open(w->p, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (fd < 0) { w->err = errno; return; }
    for (size_t o = 0; o < DW_SIZE && !w->err; o += 1u << 20) if (pwrite(fd, w->buf, 1u << 20, (off_t)o) != 1 << 20) w->err = errno ? errno : EIO;
    if (!w->err && fsync(fd)) w->err = errno;
    close(fd);
    if (!w->err && (w->fd = open(w->p, O_WRONLY | (w->len ? O_DIRECT : 0))) < 0) w->err = errno;
}
static void *dw_worker(void *x) {
    struct dw *w = x;
    size_t len = w->len ? w->len : 4096, span = w->len ? DW_SIZE : 1u << 20;
    uint64_t t0 = now_ns(), lim = (uint64_t)(w->secs * 1e9);
    for (; !w->err && now_ns() - t0 < lim; w->ops++) {
        errno = 0;
        if (pwrite(w->fd, w->buf, len, (off_t)(w->ops % (span / len) * len)) != (ssize_t)len || (!w->len && fsync(w->fd))) { w->err = errno ? errno : EIO; break; }
    }
    return 0;
}
static void fs_dwrite(const char *name, size_t len, int nt, double secs) {
    pthread_t t[4]; struct dw w[4];
    memset(w, 0, sizeof w);
    uint64_t ops = 0; int err = 0;
    for (int i = 0; i < nt; i++) {
        char rel[32]; snprintf(rel, sizeof rel, "work/dw%d", i); fs_path(w[i].p, sizeof w[i].p, rel);
        w[i].len = len; w[i].secs = secs; dw_setup(&w[i]);
        if (w[i].err) err = w[i].err;
    }
    sync();
    uint64_t t0 = now_ns();
    if (!err) {
        for (int i = 0; i < nt; i++) pthread_create(&t[i], 0, dw_worker, &w[i]);
        for (int i = 0; i < nt; i++) { pthread_join(t[i], 0); ops += w[i].ops; if (w[i].err) err = w[i].err; }
    }
    double e = (double)(now_ns() - t0) / 1e9;
    for (int i = 0; i < nt; i++) { if (w[i].fd >= 0) close(w[i].fd); unlink(w[i].p); free(w[i].buf); }
    if (!ops) { emit(name, "\"errno\":%d", err ? err : EIO); return; }
    if (len) emit(name, "\"mb_per_s\":%.1f,\"us_per_op\":%.1f,\"errno\":%d", (double)ops * (double)len / e / 1e6, e * 1e6 * nt / (double)ops, err);
    else emit(name, "\"iops\":%.0f,\"us_per_op\":%.1f,\"errno\":%d", (double)ops / e, e * 1e6 * nt / (double)ops, err);
}
static void fs_fstat_hot(double secs) {
    char p[512]; fs_path(p, sizeof p, "mid");
    int fd = open(p, O_RDONLY), err = 0;
    if (fd < 0) { emit("fstat_hot", "\"errno\":%d", errno); return; }
    struct stat st;
    uint64_t ops = 0, t0 = now_ns(), lim = (uint64_t)(secs * 1e9);
    do {
        for (int i = 0; i < 64; i++, ops++) if (fstat(fd, &st)) err = errno ? errno : 5;
    } while (now_ns() - t0 < lim && !err);
    double e = (double)(now_ns() - t0) / 1e9;
    close(fd);
    emit("fstat_hot", "\"iops\":%.0f,\"ns_per_op\":%.0f,\"errno\":%d", (double)ops / e, e * 1e9 / (double)ops, err);
}
// Big-then-append (lane f2fs1fl): 3 MiB written and fsynced once, then 100-byte appends each followed by
// fsync. After the first record the appends must stay on the 1-flush roll-forward path.
static void fs_bigappend_fsync(double secs) {
    static char big[1 << 20], rec[100];
    char p[512]; fs_path(p, sizeof p, "work/ba");
    memset(big, 0x55, sizeof big); memset(rec, 0x66, sizeof rec);
    int fd = open(p, O_CREAT | O_WRONLY | O_TRUNC, 0644), err = 0;
    if (fd < 0) { emit("bigappend_fsync", "\"errno\":%d", errno); return; }
    for (int i = 0; i < 3 && !err; i++) if (write(fd, big, sizeof big) != (ssize_t)sizeof big) err = errno ? errno : 5;
    if (!err && fsync(fd)) err = errno ? errno : 5;
    uint64_t ops = 0, t0 = now_ns(), lim = (uint64_t)(secs * 1e9);
    while (!err && now_ns() - t0 < lim) {
        if (write(fd, rec, sizeof rec) != (ssize_t)sizeof rec || fsync(fd)) err = errno ? errno : 5;
        ops++;
    }
    double e = (double)(now_ns() - t0) / 1e9;
    close(fd); unlink(p);
    emit("bigappend_fsync", "\"iops\":%.0f,\"us_per_op\":%.1f,\"errno\":%d", (double)ops / e, e * 1e6 / (double)(ops ? ops : 1), err);
}
// EC2BENCH_LOCKSTAT=1: dump the prof_stage/prof_fault/prof_mmlock lines of /proc/lockstat (LeandrOS
// with sched.prof=1) as JSON lines, so a before/after pair brackets just the timed loop (lane mmapprof).
static void fs_lockstat(const char *tag) {
    if (!getenv("EC2BENCH_LOCKSTAT")) return;
    FILE *f = fopen("/proc/lockstat", "r"); char l[512]; if (!f) return;
    printf("{\"ls\":\"%s\",\"v\":\"", tag);
    while (fgets(l, sizeof l, f)) if (!strncmp(l, "prof_stage", 10) || !strncmp(l, "prof_fault", 10) || !strncmp(l, "prof_mmlock", 11)) { l[strcspn(l, "\n")] = 0; printf("%s;", l); }
    printf("\"}\n"); fflush(stdout); fclose(f);
}
static void fs_mmap(const char *name, int cold) {
    char p[512]; fs_path(p, sizeof p, "mid");
    int fd = open(p, O_RDONLY), dr = 0;
    if (fd < 0) { emit(name, "\"errno\":%d", errno); return; }
    if (!cold) { static char b[131072]; while (read(fd, b, sizeof b) > 0) ; } else dr = fs_drop();
    volatile char sink = 0;
    int passes = cold ? 1 : 2;   // cached: 2 x 16384 pages per run (>= 20k)
    unsigned long long sc0 = fs_nvme_sectors();
    double e = 0;
    for (int ps = 0; ps < passes; ps++) {
        char *m = mmap(0, FS_MID, PROT_READ, MAP_PRIVATE, fd, 0);
        if (m == MAP_FAILED) { emit(name, "\"drop_err\":%d,\"errno\":%d", dr, errno); close(fd); return; }
        if (ps == 0) fs_lockstat("A");
        uint64_t t0 = now_ns();
        for (size_t o = 0; o < FS_MID; o += 4096) sink += m[o];
        e += (double)(now_ns() - t0);
        if (ps == passes - 1) fs_lockstat("B");
        munmap(m, FS_MID);
    }
    unsigned long long sc = fs_nvme_sectors() - sc0;
    (void)sink; fs_lockstat("C"); close(fd);
    emit(name, "\"ns_per_op\":%.0f,\"sectors\":%llu,\"drop_err\":%d,\"errno\":0", e / ((FS_MID / 4096) * passes), sc, dr);
}
// sparse random-ish touch: 1 page every 64 KiB over the cached file; reports RSS growth (fault-around cost)
static long fs_rss_pages(void) {
    long a = 0, r = 0; FILE *f = fopen("/proc/self/statm", "r");
    if (f) { if (fscanf(f, "%ld %ld", &a, &r) != 2) r = 0; fclose(f); }
    return r;
}
static void fs_mmap_sparse(const char *name, size_t stride) {
    char p[512]; fs_path(p, sizeof p, "mid");
    int fd = open(p, O_RDONLY);
    if (fd < 0) { emit(name, "\"errno\":%d", errno); return; }
    static char b[131072]; while (read(fd, b, sizeof b) > 0) ;
    char *m = mmap(0, FS_MID, PROT_READ, MAP_PRIVATE, fd, 0);
    if (m == MAP_FAILED) { emit(name, "\"errno\":%d", errno); close(fd); return; }
    volatile char sink = 0; long r0 = fs_rss_pages(); size_t n = 0;
    uint64_t t0 = now_ns();
    for (size_t o = 0; o < FS_MID; o += stride, n++) sink += m[o];
    double e = (double)(now_ns() - t0);
    long r1 = fs_rss_pages();
    (void)sink; munmap(m, FS_MID); close(fd);
    emit(name, "\"ns_per_op\":%.0f,\"touches\":%zu,\"rss_pages_per_touch\":%.1f,\"errno\":0", e / (double)n, n, (double)(r1 - r0) / (double)n);
}
static void fs_exec(double secs) {
    char p[512]; fs_path(p, sizeof p, "bin/nop");
    uint64_t ops = 0, bad = 0, t0 = now_ns(), lim = (uint64_t)(secs * 1e9);
    do {
        pid_t c = fork();
        if (c == 0) { execl(p, p, "nop", (char *)0); _exit(127); }
        int st = 0; waitpid(c, &st, 0);
        if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) bad++;
        ops++;
    } while (now_ns() - t0 < lim && bad == 0);
    double e = (double)(now_ns() - t0) / 1e9;
    emit("exec_small", "\"iops\":%.0f,\"us_per_op\":%.0f,\"errno\":%d", (double)ops / e, e * 1e6 / (double)ops, bad ? ENOEXEC : 0);
}
// a source-tree-like extraction (dirs + small files, create/write/close/utimensat), then rm -rf of it
static int fs_nfiles;
static void fs_tree(const char *root, int mk) {
    char d[600], f[700]; uint64_t s = 99; static char buf[16384];
    memset(buf, 0x61, sizeof buf);
    if (mk) mkdir(root, 0755);
    for (int i = 0; i < 100; i++) {
        snprintf(d, sizeof d, "%s/dir%03d", root, i);
        if (mk) mkdir(d, 0755);
        for (int j = 0; j < 20; j++) {
            snprintf(f, sizeof f, "%s/src_%02d.c", d, j);
            if (mk) {
                s ^= s << 13; s ^= s >> 7; s ^= s << 17;
                int fd = open(f, O_CREAT | O_WRONLY | O_TRUNC, 0644);
                if (fd >= 0) { if (write(fd, buf, 200 + s % 14000) < 0) fs_nfiles--; struct timespec ts[2] = {{1700000000, 0}, {1700000000, 0}}; futimens(fd, ts); close(fd); fs_nfiles++; }
            } else if (unlink(f) == 0) fs_nfiles++;
        }
        if (!mk) rmdir(d);
    }
    if (!mk) rmdir(root);
}
static void fs_untar(void) {
    char r[600]; fs_path(r, sizeof r, "work/untar");
    fs_nfiles = 0; uint64_t t0 = now_ns(); fs_tree(r, 1); double e1 = (double)(now_ns() - t0);
    int n = fs_nfiles; fs_nfiles = 0; t0 = now_ns(); fs_tree(r, 0); double e2 = (double)(now_ns() - t0);
    emit("untar_sim", "\"files\":%d,\"us_per_file\":%.0f,\"us_per_file_rm\":%.0f,\"errno\":%d", n, n ? e1 / 1e3 / n : 0.0, fs_nfiles ? e2 / 1e3 / fs_nfiles : 0.0, n == 2000 ? 0 : EIO);
}
// The real thing beside untar_sim: the same static busybox extracts the same archive on both systems, then removes the tree.
static int fs_count1(const char *p, const struct stat *st, int t, struct FTW *w) { (void)p; (void)st; (void)w; fs_nfiles += t == FTW_F || t == FTW_SL; return 0; }
static int fs_run(const char *bb, const char *a1, const char *a2, const char *a3, const char *a4, const char *a5) {
    int st = 0; pid_t c = fork();
    if (c < 0) return errno;
    if (c == 0) { execl(bb, "busybox", a1, a2, a3, a4, a5, (char *)0); _exit(127); }
    if (waitpid(c, &st, 0) != c) return errno;
    return WIFEXITED(st) && WEXITSTATUS(st) == 0 ? 0 : WIFEXITED(st) && WEXITSTATUS(st) == 127 ? ENOEXEC : EIO;
}
static void fs_untar_tar(void) {
    static char buf[131072];
    const char *bb = getenv("EC2BENCH_BUSYBOX"), *tar = getenv("EC2BENCH_TAR");
    if (!bb || !tar) { fprintf(stderr, "untar_tar: set EC2BENCH_BUSYBOX and EC2BENCH_TAR\n"); return; }
    int fd = open(tar, O_RDONLY);
    if (fd < 0) { emit("untar_tar", "\"errno\":%d", errno); return; }
    while (read(fd, buf, sizeof buf) > 0) { }   // the archive itself comes from the page cache
    close(fd);
    char r[600]; fs_path(r, sizeof r, "work/untar_tar");
    if (mkdir(r, 0755)) { emit("untar_tar", "\"errno\":%d", errno); return; }
    uint64_t t0 = now_ns(); int err = fs_run(bb, "tar", "xf", tar, "-C", r); double e1 = (double)(now_ns() - t0);
    fs_nfiles = 0; nftw(r, fs_count1, 16, FTW_PHYS); int n = fs_nfiles;
    t0 = now_ns(); int err2 = fs_run(bb, "rm", "-r", r, 0, 0); double e2 = (double)(now_ns() - t0);
    emit("untar_tar", "\"files\":%d,\"us_per_file\":%.0f,\"us_per_file_rm\":%.0f,\"errno\":%d", n, n ? e1 / 1e3 / n : 0.0, n ? e2 / 1e3 / n : 0.0, err ? err : err2);
}
static void fs_copy(const char *name, int cfr) {
    static char buf[131072];
    char sp[512], dp[512]; fs_path(sp, sizeof sp, "mid"); fs_path(dp, sizeof dp, "work/copy");
    int in = open(sp, O_RDONLY), err = 0;
    if (in >= 0) { while (read(in, buf, sizeof buf) > 0) { } lseek(in, 0, SEEK_SET); }   // warm source
    int out = open(dp, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (in < 0 || out < 0) { emit(name, "\"errno\":%d", errno); return; }
    uint64_t t0 = now_ns(), tot = 0; ssize_t r;
    if (cfr) { while ((r = copy_file_range(in, 0, out, 0, 1 << 20, 0)) > 0) tot += (uint64_t)r; if (r < 0) err = errno; }
    else { while ((r = read(in, buf, sizeof buf)) > 0) { if (write(out, buf, (size_t)r) != r) { err = errno; break; } tot += (uint64_t)r; } }
    uint64_t t1 = now_ns();
    if (!err && fsync(out)) err = errno;
    double e = (double)(now_ns() - t0) / 1e9;
    double wr_ms = (double)(t1 - t0) / 1e6, fs_ms = (double)(now_ns() - t1) / 1e6;
    close(in); close(out); unlink(dp);
    emit(name, "\"mb_per_s\":%.1f,\"bytes\":%llu,\"write_ms\":%.1f,\"fsync_ms\":%.1f,\"errno\":%d", (double)tot / e / 1e6, (unsigned long long)tot, wr_ms, fs_ms, err);
}
// FICLONE of the 64 MiB file: ns per clone, each one with fsync. Where a file system has no shared blocks the row is its errno.
static void fs_clone(double secs) {
    char sp[512], dp[512]; fs_path(sp, sizeof sp, "mid"); fs_path(dp, sizeof dp, "work/clone");
    int in = open(sp, O_RDONLY), err = in < 0 ? errno : 0;
    uint64_t t0 = now_ns(), lim = (uint64_t)(secs * 1e9), n = 0;
    while (!err && now_ns() - t0 < lim) {
        int out = open(dp, O_CREAT | O_WRONLY | O_TRUNC, 0644);
        if (out < 0 || ioctl(out, _IOW(0x94, 9, int), in) || fsync(out)) err = errno; else n++;
        if (out >= 0) close(out);
        unlink(dp);
    }
    double e = (double)(now_ns() - t0);
    if (in >= 0) close(in);
    if (n) emit("reflink_64m", "\"ns_per_op\":%.0f,\"errno\":%d", e / (double)n, err);
    else emit("reflink_64m", "\"errno\":%d", err);
}
// drop_caches proof: a re-read of `mid` after the drop must read it from the device again.
static unsigned long fs_cached_kb(void) {
    FILE *f = fopen("/proc/meminfo", "r");
    char l[256]; unsigned long v = 0;
    while (f && fgets(l, sizeof l, f)) if (sscanf(l, "Cached: %lu kB", &v) == 1) break;
    if (f) fclose(f);
    return v;
}
static void fs_readall(const char *p) {
    static char b[131072];
    int fd = open(p, O_RDONLY);
    if (fd >= 0) { while (read(fd, b, sizeof b) > 0) { } close(fd); }
}
static void fs_dropcheck(void) {
    char p[512]; fs_path(p, sizeof p, "mid");
    fs_readall(p);
    unsigned long c0 = fs_cached_kb(); unsigned long long s0 = fs_nvme_sectors();
    uint64_t t0 = now_ns(); fs_readall(p); double hot = (double)(now_ns() - t0);
    unsigned long long s1 = fs_nvme_sectors();
    int dr = fs_drop();
    unsigned long c1 = fs_cached_kb();
    t0 = now_ns(); fs_readall(p); double cold = (double)(now_ns() - t0);
    unsigned long long s2 = fs_nvme_sectors(); unsigned long c2 = fs_cached_kb();
    // sectors only (blkdev accounts every read path since lane colddrop): the cold pass reads >= 90% of the file again
    int dev_read = s2 - s1 >= (FS_MID / 512) * 9 / 10;
    (void)c2;
    int ok = dr == 0 && s1 - s0 < 2048 && dev_read && c0 > c1;
    emit("dropcheck", "\"pass\":%d,\"cached_kb_before\":%lu,\"cached_kb_after\":%lu,\"sectors_hot\":%llu,\"sectors_cold\":%llu,\"hot_ms\":%.1f,\"cold_ms\":%.1f,\"drop_err\":%d,\"errno\":0",
         ok, c0, c1, s1 - s0, s2 - s1, hot / 1e6, cold / 1e6, dr);
}
static void fs_bench(int argc, char **argv) {
    const char *c = argv[2];
    snprintf(fs_root, sizeof fs_root, "%s/pfb", argv[3]);
    double secs = argc > 4 ? atof(argv[4]) : 2.0;
#define FC(x) (strcmp(c, x) == 0)
    if (FC("stat_hot1")) fs_threads("stat_hot", 0, 1, secs);
    else if (FC("stat_hot4")) fs_threads("stat_hot", 0, 4, secs);
    else if (FC("stat_missing")) fs_threads("stat_missing", 2, 1, secs);
    else if (FC("open_enoent1")) fs_threads("open_enoent", 4, 1, secs);
    else if (FC("access_missing")) fs_threads("access_missing", 5, 1, secs);
    else if (FC("open_close1")) fs_threads("open_close", 1, 1, secs);
    else if (FC("open_close4")) fs_threads("open_close", 1, 4, secs);
    else if (FC("create_unlink1")) fs_threads("create_unlink", 3, 1, secs);
    else if (FC("create_unlink4")) fs_threads("create_unlink", 3, 4, secs);
    else if (FC("rename1")) fs_threads("rename", 6, 1, secs);
    else if (FC("stat_cold")) fs_stat_cold();
    else if (FC("dropcheck")) fs_dropcheck();
    else if (FC("getdents")) fs_getdents();
    else if (FC("seqread_cached")) fs_seq("seqread_cached", 0);
    else if (FC("seqread_cold")) fs_seq("seqread_cold", 1);
    else if (FC("randread_cached")) fs_rand("randread_4k_cached", 0, secs);
    else if (FC("randread_cold")) fs_rand("randread_4k_cold", 1, secs);
    else if (FC("write_fsync")) fs_write_fsync(secs);
    else if (FC("write_fsync4")) fs_dwrite("write_fsync_4k_t4", 0, 4, secs);
    else if (FC("dwrite128k")) fs_dwrite("dwrite_128k_t1", 128u << 10, 1, secs);
    else if (FC("dwrite128k4")) fs_dwrite("dwrite_128k_t4", 128u << 10, 4, secs);
    else if (FC("dwrite1m")) fs_dwrite("dwrite_1m_t1", 1u << 20, 1, secs);
    else if (FC("bigappend")) fs_bigappend_fsync(secs);
    else if (FC("pwrite4k")) fs_pwrite4k(secs);
    else if (FC("overwrite256")) fs_overwrite("overwrite_256_t1", 256, 1, secs);
    else if (FC("overwrite4k")) fs_overwrite("overwrite_4k_t1", 4096, 1, secs);
    else if (FC("overwrite4k4")) fs_overwrite("overwrite_4k_t4", 4096, 4, secs);
    else if (FC("overwrite64k")) fs_overwrite("overwrite_64k_t1", 65536, 1, secs);
    else if (FC("fstat_hot")) fs_fstat_hot(secs);
    else if (FC("mmap_cached")) fs_mmap("mmap_fault_cached", 0);
    else if (FC("mmap_cold")) fs_mmap("mmap_fault_cold", 1);
    else if (FC("mmap_sparse")) fs_mmap_sparse("mmap_sparse", 65536);
    else if (FC("mmap_sparse1m")) fs_mmap_sparse("mmap_sparse1m", 1u << 20);
    else if (FC("exec")) fs_exec(secs);
    else if (FC("untar")) fs_untar();
    else if (FC("untar_tar")) fs_untar_tar();
    else if (FC("copy")) fs_copy("copy_rw", 0);
    else if (FC("copy_cfr")) fs_copy("copy_file_range", 1);
    else if (FC("reflink")) fs_clone(secs);
    else fprintf(stderr, "fs: unknown case %s\n", c);
}

// ---- `speed DIR [case...]`: the file-system rows of a `fleet perf` speed test ----
// Prints `BENCH <fs>_<case>_ns=<n>` (lower is better), the median of several repetitions. It works in a directory of its own below
// DIR and removes it. One repetition of a timed loop lasts SP_SLICE; a case stops repeating after SP_CASE_NS once it has SP_MIN.
#include <signal.h>
#define SP_SIZE (64u << 20)   // the file of the read and copy cases
#define SP_REPS 7
#define SP_MIN 3
#define SP_SLICE 300000000ull
#define SP_CASE_NS 4000000000ull
#define SP_COLD_FILES 1000
static volatile sig_atomic_t sp_stop;
static void sp_signal(int s) { sp_stop = s; }
static const char *const sp_cases[] = {"seqread_cached", "seqread_cold", "randread_cached", "stat_hot", "stat_cold",
                                       "stat_missing", "create_unlink", "write_fsync", "copy",
                                       "overwrite256", "overwrite4k", "overwrite64k", "overwrite4k4"};
#define SP_NCASES (sizeof sp_cases / sizeof *sp_cases)
#define SP_NDEFAULT 9         // the cases that run when none is named; the others only when asked for
static const char sp_help[] =
    "usage: ec2bench speed DIR [case...]     (cases may also be comma separated; default: those of the first line)\n"
    "  cases: seqread_cached seqread_cold randread_cached stat_hot stat_cold stat_missing create_unlink write_fsync copy\n"
    "         overwrite256 overwrite4k overwrite64k overwrite4k4\n"
    "  Prints `BENCH <fs>_<case>_ns=<n>`, lower is better, median of up to 7 repetitions. The operation is: 4 KiB read\n"
    "  (seqread_*, randread_cached) or copied and synced (copy), one stat (stat_*), one create plus unlink, one 4 KiB pwrite plus\n"
    "  fsync, one pwrite of that size over cached data (overwrite*; overwrite4k4: 4 threads, each its own file). Needs about\n"
    "  140 MiB free in DIR; works in DIR/pfspeed.<pid> and removes it. The cold cases drop all caches and need root; on a file system\n"
    "  in memory (tmpfs) they read the same as the cached ones.\n"
    "  Speed test: fleet perf --arch <arch> <base sha> <head sha> -- /bin/ec2bench speed /tmp\n"
    "  Both sides must have this command. To compare an older version, commit this file on top of it and take that commit as\n"
    "  the base: git checkout <newer> -- scripts/ec2bench/ec2bench.c\n";

// The type of the file system that holds `dir`: the mount with the longest matching mount point (the last one of equals).
static void sp_fstype(const char *dir, char *out, size_t n) {
    char real[4096], line[4096], mnt[1024], type[64];
    size_t best = 0;
    snprintf(out, n, "fs");
    if (!realpath(dir, real)) return;
    FILE *f = fopen("/proc/mounts", "r");
    while (f && fgets(line, sizeof line, f)) {
        if (sscanf(line, "%*s %1023s %63s", mnt, type) != 2) continue;
        size_t l = strcmp(mnt, "/") ? strlen(mnt) : 0;
        if (l >= best && strncmp(real, mnt, l) == 0 && (real[l] == '/' || real[l] == 0)) { best = l; snprintf(out, n, "%s", type); }
    }
    if (f) fclose(f);
    for (char *p = out; *p; p++) if (!((*p >= 'a' && *p <= 'z') || (*p >= '0' && *p <= '9'))) *p = '_';
}
static int sp_file(const char *rel, size_t size) {
    static char buf[1 << 20];
    char p[512]; fs_path(p, sizeof p, rel);
    for (size_t i = 0; i < sizeof buf; i++) buf[i] = (char)(i * 131 + (i >> 12));
    int fd = open(p, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (fd < 0) return errno;
    int err = 0;
    for (size_t off = 0; off < size && !err && !sp_stop;) {
        size_t k = size - off < sizeof buf ? size - off : sizeof buf;
        ssize_t w = write(fd, buf, k);
        if (w <= 0) err = w < 0 ? errno : ENOSPC; else off += (size_t)w;
    }
    close(fd);
    return err;
}
static int sp_mkdata(int cases) {
    char p[512]; int err = 0;
    const char *ds[] = {"s", "s/a", "s/a/b", "s/a/b/c", "cold", "work"};
    for (unsigned i = 0; i < sizeof ds / sizeof *ds; i++) { fs_path(p, sizeof p, ds[i]); if (mkdir(p, 0755)) return errno; }
    if ((err = sp_file("s/a/b/c/f", 100))) return err;
    if (cases & (1 << 4)) for (int i = 0; i < SP_COLD_FILES && !err; i++) { snprintf(p, sizeof p, "cold/f%04d", i); err = sp_file(p, 100); }
    if (!err && (cases & (1 | 2 | 4 | 256))) err = sp_file("big", SP_SIZE);
    sync();
    return err;
}
static int sp_readall(int fd) {
    static char buf[131072]; ssize_t r; size_t tot = 0;
    if (lseek(fd, 0, SEEK_SET)) return errno;
    while ((r = read(fd, buf, sizeof buf)) > 0) tot += (size_t)r;
    return r < 0 ? errno : tot == SP_SIZE ? 0 : EIO;
}
// One repetition of case `c`: *ns = the time of one operation. Returns an errno.
static int sp_rep(int c, double *ns) {
    static char buf[131072];
    char p[512], q[512]; struct stat st; int err = 0, fd = -1;
    uint64_t t0, ops = 0;
    if (c == 0 || c == 1 || c == 2) {
        fs_path(p, sizeof p, "big");
        if ((fd = open(p, O_RDONLY)) < 0) return errno;
        if (c == 1) err = fs_drop(); else err = sp_readall(fd);
        if (!err && c == 2) {
            uint64_t s = 0x9e3779b97f4a7c15ull;
            t0 = now_ns();
            do {
                for (int i = 0; i < 64 && !err; i++, ops++) {
                    s ^= s << 13; s ^= s >> 7; s ^= s << 17;
                    if (pread(fd, buf, 4096, (off_t)((s % (SP_SIZE / 4096)) * 4096)) != 4096) err = errno ? errno : EIO;
                }
            } while (!err && !sp_stop && now_ns() - t0 < SP_SLICE);
            *ns = (double)(now_ns() - t0) / (double)ops;
        } else if (!err) {   // a cached read of the file is short: several of them make one repetition
            t0 = now_ns();
            do { err = sp_readall(fd); ops += SP_SIZE / 4096; } while (c == 0 && !err && !sp_stop && now_ns() - t0 < SP_SLICE);
            *ns = (double)(now_ns() - t0) / (double)ops;
        }
        close(fd);
    } else if (c == 3 || c == 5) {
        fs_path(p, sizeof p, c == 3 ? "s/a/b/c/f" : "s/a/b/c/nope");
        t0 = now_ns();
        do {
            for (int i = 0; i < 64 && !err; i++, ops++) {
                if (stat(p, &st) == 0) err = c == 5 ? EEXIST : 0; else if (c != 5 || errno != ENOENT) err = errno;
            }
        } while (!err && !sp_stop && now_ns() - t0 < SP_SLICE);
        *ns = (double)(now_ns() - t0) / (double)ops;
    } else if (c == 4) {
        if ((err = fs_drop())) return err;
        t0 = now_ns();
        for (int i = 0; i < SP_COLD_FILES && !err; i++) { snprintf(q, sizeof q, "%s/cold/f%04d", fs_root, i); if (stat(q, &st)) err = errno; }
        *ns = (double)(now_ns() - t0) / SP_COLD_FILES;
    } else if (c == 6) {
        t0 = now_ns();
        do {
            for (int i = 0; i < 16 && !err; i++, ops++) {
                snprintf(q, sizeof q, "%s/work/c%u", fs_root, (unsigned)(ops & 63));
                if ((fd = open(q, O_CREAT | O_EXCL | O_WRONLY, 0644)) < 0) err = errno; else { close(fd); if (unlink(q)) err = errno; }
            }
        } while (!err && !sp_stop && now_ns() - t0 < SP_SLICE);
        *ns = (double)(now_ns() - t0) / (double)ops;
    } else if (c == 7) {
        fs_path(p, sizeof p, "work/wf");
        if ((fd = open(p, O_CREAT | O_WRONLY, 0644)) < 0) return errno;
        t0 = now_ns();
        do {
            if (pwrite(fd, buf, 4096, (off_t)((ops % 256) * 4096)) != 4096 || fsync(fd)) err = errno ? errno : EIO;
            ops++;
        } while (!err && !sp_stop && now_ns() - t0 < SP_SLICE);
        *ns = (double)(now_ns() - t0) / (double)ops;
        close(fd); unlink(p);
    } else if (c >= SP_NDEFAULT) {
        static const size_t len[] = {256, 4096, 65536, 4096};
        err = ow_run(len[c - SP_NDEFAULT], c == SP_NDEFAULT + 3 ? 4 : 1, (double)SP_SLICE / 1e9, &ops, ns);
    } else {
        fs_path(p, sizeof p, "big"); fs_path(q, sizeof q, "work/copy");
        int in = open(p, O_RDONLY);
        if (in < 0) return errno;
        if (!(err = sp_readall(in)) && lseek(in, 0, SEEK_SET)) err = errno;   // the source comes from the cache
        int out = err ? -1 : open(q, O_CREAT | O_WRONLY | O_TRUNC, 0644);
        if (!err && out < 0) err = errno;
        ssize_t r = 0;
        t0 = now_ns();
        while (!err && (r = read(in, buf, sizeof buf)) > 0) if (write(out, buf, (size_t)r) != r) err = errno ? errno : ENOSPC;
        if (!err && (r < 0 || fsync(out))) err = errno;
        *ns = (double)(now_ns() - t0) / (SP_SIZE / 4096);
        close(in);
        if (out >= 0) close(out);
        unlink(q);
    }
    return err;
}
static int sp_rm(const char *p, const struct stat *st, int t, struct FTW *w) { (void)st; (void)t; (void)w; return remove(p); }
static int cmpd(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return x < y ? -1 : x > y; }
static int speed(int argc, char **argv) {
    if (argc < 3 || argv[2][0] == '-') { fputs(sp_help, argc < 3 ? stderr : stdout); return argc < 3 ? 2 : 0; }
    int cases = 0;
    for (int i = 3; i < argc; i++)
        for (char *s = strtok(argv[i], ", "); s; s = strtok(0, ", ")) {
            unsigned c = 0;
            while (c < SP_NCASES && strcmp(s, sp_cases[c])) c++;
            if (c == SP_NCASES) { fprintf(stderr, "speed: unknown case %s\n%s", s, sp_help); return 2; }
            cases |= 1 << c;
        }
    if (!cases) cases = (1 << SP_NDEFAULT) - 1;
    char type[64];
    sp_fstype(argv[2], type, sizeof type);
    if (snprintf(fs_root, sizeof fs_root, "%s/pfspeed.%d", argv[2], (int)getpid()) >= (int)sizeof fs_root - 32) { fprintf(stderr, "speed: DIR is too long\n"); return 2; }
    signal(SIGINT, sp_signal); signal(SIGTERM, sp_signal); signal(SIGHUP, sp_signal);
    if (mkdir(fs_root, 0755)) { fprintf(stderr, "speed: %s: %s\n", fs_root, strerror(errno)); return 1; }
    int rc = 0, err = sp_mkdata(cases);
    if (err) { fprintf(stderr, "speed: setup in %s: %s\n", fs_root, strerror(err)); rc = 1; }
    for (unsigned c = 0; c < SP_NCASES && !err && !sp_stop; c++) {
        if (!(cases & (1 << c))) continue;
        double v[SP_REPS]; int n = 0, e = 0;
        uint64_t t0 = now_ns();
        while (n < SP_REPS && !sp_stop && (n < SP_MIN || now_ns() - t0 < SP_CASE_NS)) {
            if ((e = sp_rep((int)c, &v[n]))) break;
            n++;
        }
        if (e) { fprintf(stderr, "speed: %s_%s: %s\n", type, sp_cases[c], strerror(e)); rc = 1; continue; }
        if (sp_stop) break;
        qsort(v, (size_t)n, sizeof *v, cmpd);
        printf("BENCH %s_%s_ns=%.0f\n", type, sp_cases[c], (v[(n - 1) / 2] + v[n / 2]) / 2);
        fflush(stdout);
    }
    if (nftw(fs_root, sp_rm, 16, FTW_DEPTH | FTW_PHYS)) { fprintf(stderr, "speed: could not remove %s\n", fs_root); rc = 1; }
    return sp_stop ? 128 + sp_stop : rc;
}

int main(int argc, char **argv) {
    self = argv[0];
    setvbuf(stdout, 0, _IOLBF, 0);
    if (argc < 2) { fprintf(stderr, "usage: see the header of ec2bench.c\n"); return 2; }
    const char *c = argv[1];
#define IS(x) (strcmp(c, x) == 0)
#define A(i) (argc > (i) ? argv[i] : "")
    if (IS("nop")) return 0;
    else if (IS("bignop")) { bignop(); return 0; }
    else if (IS("forkx")) b_forkx(dur_arg(argc > 2 ? argv[2] : 0), argc > 3 ? argv[3] : 0, argc > 4 ? argv[4] : 0);
    else if (IS("syscall")) b_syscall(dur_arg(argc > 2 ? argv[2] : 0));
    else if (IS("ctxsw")) { double d = dur_arg(argc > 2 ? argv[2] : 0); ctxsw(d, 0); ctxsw(d, 1); }
    else if (IS("ctxsw_unpinned")) ctxsw(dur_arg(argc > 2 ? argv[2] : 0), 0);
    else if (IS("ctxsw_pinned")) ctxsw(dur_arg(argc > 2 ? argv[2] : 0), 1);
    else if (IS("futex")) b_futex(dur_arg(argc > 2 ? argv[2] : 0));
    else if (IS("fork")) { b_fork(dur_arg(argc > 2 ? argv[2] : 0), 0); b_fork(dur_arg(argc > 2 ? argv[2] : 0), 1); b_forkmap(dur_arg(argc > 2 ? argv[2] : 0)); }
    else if (IS("thread")) b_thread(dur_arg(argc > 2 ? argv[2] : 0));
    else if (IS("spawnk")) b_spawnk(dur_arg(argc > 2 ? argv[2] : 0), argc > 3 ? atoi(argv[3]) : 0);
    else if (IS("mmap")) b_mmap(dur_arg(argc > 2 ? argv[2] : 0));
    else if (IS("mmapmt")) b_mmapmt(dur_arg(argc > 2 ? argv[2] : 0), argc > 3 ? atoi(argv[3]) : 0);
    else if (IS("fault")) b_fault();
    else if (IS("clock")) b_clock(dur_arg(argc > 2 ? argv[2] : 0));
    else if (IS("sleepjitter")) b_sleepjitter();
    else if (IS("memcpy")) b_memcpy();
    else if (IS("stream")) b_stream(argc > 2 ? atoi(argv[2]) : 1);
    else if (IS("udprr-server")) udprr_server(atoi(A(2)));
    else if (IS("udprr")) udprr(A(2), atoi(A(3)), atoi(A(4)), atof(A(5)));
    else if (IS("tcprr-server")) tcprr_server(atoi(A(2)));
    else if (IS("tcprr")) tcprr(A(2), atoi(A(3)), atoi(A(4)), atof(A(5)));
    else if (IS("tcpsrv")) tcpsrv(atoi(A(2)));
    else if (IS("tcp")) tcp_bench(A(2), atoi(A(3)), atof(A(4)), atoi(A(5)), A(6)[0] == 'R' ? 'R' : 'S');
    else if (IS("udpsink")) udpsink(atoi(A(2)), atof(A(3)));
    else if (IS("udpblast")) udpblast(A(2), atoi(A(3)), atoi(A(4)), atof(A(5)));
    else if (IS("idle")) idle_socks(atoi(A(2)), atoi(A(3)));
    else if (IS("sockcost")) sockcost();
    else if (IS("blk")) blk_bench(argc, argv);
    else if (IS("fsmkdata")) fs_mkdata(A(2));
    else if (IS("fs") && argc > 3) fs_bench(argc, argv);
    else if (IS("speed")) return speed(argc, argv);
    else { fprintf(stderr, "unknown command %s\n", c); return 2; }
    return 0;
}
