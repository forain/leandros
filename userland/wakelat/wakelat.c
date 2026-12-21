// wakelat: wakeup latency of every blocking path. A blocked task must run as soon as
// its event happens, not at the next 100 Hz timer tick (10 ms). Each case measures a
// round trip between two tasks; the median is checked against a tick-quantisation
// guard everywhere, and against the strict limits (fork+wait < 0.5 ms; pipe RTT and
// pipe context switch < 60/80 us, regression guards ~2x the measured 25-30/35-45 us;
// the lane target is pipe RTT < 20 us, still open, see the project board) when the machine is
// fast (KVM/HW: a null syscall under 1.5 us).
// Output: "wakelat: <name>: PASS|FAIL median=<us> p90=<us>"; exit 0 iff all pass.
#define _GNU_SOURCE
#include <errno.h>
#include <linux/futex.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static uint64_t now_ns(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000000000ull + (uint64_t)t.tv_nsec;
}
static int cmp64(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return x < y ? -1 : x > y;
}

static int fast;           // null syscall < 1.5 us: enforce the strict targets
static int failures;
// Tick guard: a wake that waits for the 10 ms tick shows as >= ~5 ms medians.
#define GUARD_NS 4000000ull

static void report(const char *name, uint64_t *v, int n, uint64_t strict_ns) {
    qsort(v, (size_t)n, sizeof *v, cmp64);
    uint64_t med = v[n / 2], p90 = v[(n * 9) / 10];
    uint64_t lim = (fast && strict_ns) ? strict_ns : GUARD_NS;
    int ok = med < lim;
    if (!ok) failures++;
    printf("wakelat: %s: %s median=%.1fus p90=%.1fus limit=%.0fus\n", name, ok ? "PASS" : "FAIL",
           (double)med / 1e3, (double)p90 / 1e3, (double)lim / 1e3);
    fflush(stdout);
}

static int ncpu = 1;
static void unpin(void) {
    cpu_set_t all;
    CPU_ZERO(&all);
    for (int c = 0; c < ncpu && c < CPU_SETSIZE; c++) CPU_SET(c, &all);
    sched_setaffinity(0, sizeof all, &all);
}
static void pin(int cpu) {
    cpu_set_t s;
    CPU_ZERO(&s);
    CPU_SET(cpu, &s);
    sched_setaffinity(0, sizeof s, &s);
}

// fork + child exit + waitpid, per iteration.
static void t_forkwait(const char *name, int n, int pinned) {
    uint64_t *v = malloc(sizeof *v * (size_t)n);
    if (pinned) pin(0);
    for (int i = 0; i < n; i++) {
        uint64_t t0 = now_ns();
        pid_t p = fork();
        if (p == 0) _exit(0);
        int st;
        waitpid(p, &st, 0);
        v[i] = now_ns() - t0;
    }
    if (pinned) unpin();
    report(name, v, n, 500000);
    free(v);
}

// waitid(P_PID) instead of waitpid.
static void t_waitid(int n) {
    uint64_t *v = malloc(sizeof *v * (size_t)n);
    for (int i = 0; i < n; i++) {
        uint64_t t0 = now_ns();
        pid_t p = fork();
        if (p == 0) _exit(0);
        siginfo_t si;
        waitid(P_PID, (id_t)p, &si, WEXITED);
        v[i] = now_ns() - t0;
    }
    report("waitid", v, n, 500000);
    free(v);
}

// Round trip of one byte between parent and a forked child.
enum { M_PIPE, M_SOCK, M_POLL, M_EPOLL, M_SIG };
static const char *mname[] = {"pipe_rtt_proc", "socketpair_rtt", "poll_pipe_rtt", "epoll_pipe_rtt", "signal_rtt"};

static volatile sig_atomic_t got_sig;
static void on_usr1(int s) { (void)s; got_sig = 1; }

static void t_rtt(int mode, int n, int pinned) {
    int a[2], b[2];
    if (mode == M_SOCK) {
        if (socketpair(AF_UNIX, SOCK_STREAM, 0, a) || socketpair(AF_UNIX, SOCK_STREAM, 0, b)) return;
    } else if (pipe(a) || pipe(b)) return;
    sigset_t blk, old;
    sigemptyset(&blk);
    sigaddset(&blk, SIGUSR1);
    if (mode == M_SIG) {
        signal(SIGUSR1, on_usr1);
        sigprocmask(SIG_BLOCK, &blk, &old);
    }
    pid_t parent = getpid();
    pid_t p = fork();
    if (p == 0) {
        if (pinned) pin(0);
        char c;
        if (mode == M_SIG) {
            sigset_t none;
            sigemptyset(&none);
            for (;;) {
                struct timespec ts = {5, 0};
                siginfo_t si;
                if (sigtimedwait(&blk, &si, &ts) < 0) _exit(1);
                kill(parent, SIGUSR1);
            }
        }
        struct pollfd pf = {a[0], POLLIN, 0};
        int ep = -1;
        if (mode == M_EPOLL) {
            ep = epoll_create1(0);
            struct epoll_event e = {.events = EPOLLIN, .data.fd = a[0]};
            epoll_ctl(ep, EPOLL_CTL_ADD, a[0], &e);
        }
        for (;;) {
            if (mode == M_POLL) poll(&pf, 1, 5000);
            if (mode == M_EPOLL) { struct epoll_event e; epoll_wait(ep, &e, 1, 5000); }
            if (read(a[0], &c, 1) != 1) _exit(0);
            if (write(b[1], &c, 1) != 1) _exit(0);
        }
    }
    if (pinned) pin(0);
    uint64_t *v = malloc(sizeof *v * (size_t)n);
    char c = 'x';
    for (int i = -20; i < n; i++) {
        uint64_t t0 = now_ns();
        if (mode == M_SIG) {
            got_sig = 0;
            kill(p, SIGUSR1);
            sigset_t none;
            sigemptyset(&none);
            struct timespec ts = {5, 0};
            siginfo_t si;
            sigtimedwait(&blk, &si, &ts);
        } else {
            if (write(a[1], &c, 1) != 1 || read(b[0], &c, 1) != 1) break;
        }
        if (i >= 0) v[i] = now_ns() - t0;
    }
    kill(p, SIGKILL);
    waitpid(p, 0, 0);
    char nm[64];
    snprintf(nm, sizeof nm, "%s%s", mname[mode], pinned ? "_pinned" : "");
    report(nm, v, n, mode == M_PIPE ? 60000 : 0);
    free(v);
    if (pinned) unpin();
    if (mode == M_SIG) sigprocmask(SIG_SETMASK, &old, 0);
}

// futex ping-pong between two threads.
static volatile int fx_turn, fx_stop;
static void fx_wait(volatile int *w, int val) {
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
static void t_futex(int n, int pinned) {
    pthread_t t;
    fx_turn = 0; fx_stop = 0;
    if (pinned) pin(0);
    pthread_create(&t, 0, fx_thread, 0);
    uint64_t *v = malloc(sizeof *v * (size_t)n);
    for (int i = -20; i < n; i++) {
        uint64_t t0 = now_ns();
        fx_turn = 1;
        fx_wake(&fx_turn);
        fx_wait(&fx_turn, 1);
        if (i >= 0) v[i] = now_ns() - t0;
    }
    fx_stop = 1; fx_turn = 1;
    fx_wake(&fx_turn);
    pthread_join(t, 0);
    if (pinned) unpin();
    report(pinned ? "futex_rtt_pinned" : "futex_rtt", v, n, 0);
    free(v);
}

// Pipe ping-pong between two threads (ec2bench "ctxsw"): one switch = half a round trip.
struct pp { int rd, wr, cpu; };
static void *pp_thread(void *a) {
    struct pp *p = a;
    if (p->cpu >= 0) pin(p->cpu);
    char c;
    while (read(p->rd, &c, 1) == 1)
        if (write(p->wr, &c, 1) != 1) break;
    return 0;
}
static void t_ctxsw(int n, int pinned) {
    int a[2], b[2];
    if (pipe(a) || pipe(b)) return;
    struct pp p = {a[0], b[1], pinned ? 0 : -1};
    pthread_t t;
    if (pinned) pin(0);
    pthread_create(&t, 0, pp_thread, &p);
    uint64_t *v = malloc(sizeof *v * (size_t)n);
    char c = 'x';
    for (int i = -20; i < n; i++) {
        uint64_t t0 = now_ns();
        if (write(a[1], &c, 1) != 1 || read(b[0], &c, 1) != 1) break;
        if (i >= 0) v[i] = now_ns() - t0;
    }
    close(a[1]);
    pthread_join(t, 0);
    if (pinned) unpin();
    report(pinned ? "ctxsw_pipe_threads_pinned" : "ctxsw_pipe_threads", v, n, 80000);
    free(v);
}

// nanosleep(200 us) overshoot: a timed sleep must not round up to a tick.
static void t_nanosleep(int n) {
    uint64_t *v = malloc(sizeof *v * (size_t)n);
    for (int i = 0; i < n; i++) {
        struct timespec ts = {0, 200000};
        uint64_t t0 = now_ns();
        nanosleep(&ts, 0);
        v[i] = now_ns() - t0;
    }
    report("nanosleep_200us", v, n, 0);
    free(v);
}

// sched_setaffinity is honoured: the task runs where it was pinned.
static void t_affinity(void) {
    int bad = 0, tried = 0;
    for (int c = 0; c < ncpu && c < 8; c++) {
        pin(c);
        for (int k = 0; k < 50; k++) {
            usleep(100);
            tried++;
            if (sched_getcpu() != c) bad++;
        }
    }
    int ok = bad == 0;
    if (!ok) failures++;
    printf("wakelat: affinity: %s mismatches=%d/%d cpus=%d\n", ok ? "PASS" : "FAIL", bad, tried, ncpu);
    unpin();
}

int main(int argc, char **argv) {
    ncpu = (int)sysconf(_SC_NPROCESSORS_ONLN);
    if (ncpu < 1) ncpu = 1;
    int quick = argc > 1 && !strcmp(argv[1], "quick");
    {
        uint64_t t0 = now_ns();
        for (int i = 0; i < 20000; i++) syscall(SYS_getppid);
        fast = (now_ns() - t0) / 20000 < 1500;
    }
    // `wakelat only <id> [n]`: one case, for profiling (e.g. KVM exit counts); no final verdict line.
    const char *only = argc > 2 && !strcmp(argv[1], "only") ? argv[2] : 0;
    int n = only && argc > 3 ? atoi(argv[3]) : quick ? 100 : 300;
    printf("wakelat: start fast=%d cpus=%d\n", fast, ncpu);
#define RUN(id, stmt) if (!only || !strcmp(only, id)) { stmt; }
    RUN("forkwait", t_forkwait("fork_wait", n / 3 ? n / 3 : 1, 0));
    RUN("forkwait_pinned", t_forkwait("fork_wait_pinned", n / 3 ? n / 3 : 1, 1));
    RUN("waitid", t_waitid(n / 3 ? n / 3 : 1));
    RUN("pipe", t_rtt(M_PIPE, n, 0));
    RUN("sock", t_rtt(M_SOCK, n, 0));
    RUN("poll", t_rtt(M_POLL, n, 0));
    RUN("epoll", t_rtt(M_EPOLL, n, 0));
    RUN("sig", t_rtt(M_SIG, n, 0));
    RUN("pipe_pinned", t_rtt(M_PIPE, n, 1));
    RUN("futex", t_futex(n, 0));
    RUN("futex_pinned", t_futex(n, 1));
    RUN("ctxsw", t_ctxsw(n, 0));
    RUN("ctxsw_pinned", t_ctxsw(n, 1));
    RUN("nanosleep", t_nanosleep(n / 3 ? n / 3 : 1));
    RUN("affinity", t_affinity());
    if (only) return failures != 0;
    printf("wakelat: %s\n", failures ? "FAIL" : "PASS");
    return failures != 0;
}
