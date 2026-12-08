// ec2bench: one static, dependency-free benchmark binary that runs unchanged on
// Amazon Linux 2023 and on LeandrOS (musl, Linux ABI), so the comparison is of
// the OS and not of the libc or the tool. Output: one JSON object per line.
//   syscall | ctxsw | futex | fork | exec | mmap | fault | clock | sleepjitter
//   memcpy | stream [threads]
//   udprr-server P | udprr H P size secs | tcprr-server P | tcprr H P size secs
//   tcpsrv P | tcp H P secs threads S|R
//   udpsink P secs | udpblast H P size secs
//   blk PATH randread|randwrite|seqread|seqwrite BS THREADS SECS [direct=1] [size_mib]
//   (write modes need EC2BENCH_ALLOW_WRITE=1: they destroy the target's contents)
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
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
#include <sys/mman.h>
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

static void b_fork(double d, int doexec) {
    uint64_t t0 = now_ns(), n = 0;
    while (now_ns() - t0 < (uint64_t)(d * 1e9)) {
        pid_t p = fork();
        if (p == 0) {
            if (doexec) {
                char *av[] = {self, "nop", 0};
                execv(self, av);
            }
            _exit(0);
        }
        if (p < 0) { emit(doexec ? "fork_exec" : "fork_exit", "\"error\":\"fork failed\""); return; }
        int st;
        waitpid(p, &st, 0);
        n++;
    }
    emit(doexec ? "fork_exec_wait" : "fork_exit_wait", "\"us_per_op\":%.1f", (double)(now_ns() - t0) / (double)n / 1000.0);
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
    mk_addr(&a, "0.0.0.0", port);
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

int main(int argc, char **argv) {
    self = argv[0];
    setvbuf(stdout, 0, _IOLBF, 0);
    if (argc < 2) { fprintf(stderr, "usage: see the header of ec2bench.c\n"); return 2; }
    const char *c = argv[1];
#define IS(x) (strcmp(c, x) == 0)
#define A(i) (argc > (i) ? argv[i] : "")
    if (IS("nop")) return 0;
    else if (IS("syscall")) b_syscall(dur_arg(argc > 2 ? argv[2] : 0));
    else if (IS("ctxsw")) { double d = dur_arg(argc > 2 ? argv[2] : 0); ctxsw(d, 0); ctxsw(d, 1); }
    else if (IS("ctxsw_unpinned")) ctxsw(dur_arg(argc > 2 ? argv[2] : 0), 0);
    else if (IS("ctxsw_pinned")) ctxsw(dur_arg(argc > 2 ? argv[2] : 0), 1);
    else if (IS("futex")) b_futex(dur_arg(argc > 2 ? argv[2] : 0));
    else if (IS("fork")) { b_fork(dur_arg(argc > 2 ? argv[2] : 0), 0); b_fork(dur_arg(argc > 2 ? argv[2] : 0), 1); }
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
    else { fprintf(stderr, "unknown command %s\n", c); return 2; }
    return 0;
}
