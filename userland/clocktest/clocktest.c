/* clocktest: the clock ids of clock_gettime, clock_getres, clock_settime and timer_create: CPU time of other threads and
 * processes (pthread_getcpuclockid, clock_getcpuclockid), CLOCK_TAI, ids that name no clock. Passes on Linux without
 * root. */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef SIGEV_THREAD_ID
#define SIGEV_THREAD_ID 4
#endif

#define CHECK(c) do { if (!(c)) { printf("  FAIL line %d: %s (errno %d)\n", __LINE__, #c, errno); fflush(stdout); return 1; } } while (0)

/* what the libc makes of a pid: user+system (0), user (1) or run time (2); 4 = of one thread */
#define ID(pid, kind) ((clockid_t)(~(unsigned)(pid) << 3 | (kind)))

/* ns, or -errno */
static long long rd(clockid_t id)
{
    struct timespec t;
    if (syscall(SYS_clock_gettime, id, &t) != 0) return -errno;
    return t.tv_sec * 1000000000LL + t.tv_nsec;
}
static long long res(clockid_t id)
{
    struct timespec t;
    if (syscall(SYS_clock_getres, id, &t) != 0) return -errno;
    return t.tv_sec * 1000000000LL + t.tv_nsec;
}
static int create(clockid_t id, int sig, int *t)
{
    struct sigevent ev;
    memset(&ev, 0, sizeof ev);
    ev.sigev_notify = sig ? SIGEV_SIGNAL : SIGEV_NONE;
    ev.sigev_signo = sig;
    return syscall(SYS_timer_create, id, &ev, t) != 0 ? -errno : 0;
}
static int arm(int t, long long ns, long long every)
{
    struct itimerspec s = { { every / 1000000000, every % 1000000000 }, { ns / 1000000000, ns % 1000000000 } };
    return syscall(SYS_timer_settime, t, 0, &s, NULL) != 0 ? -errno : 0;
}
static int del(int t) { return syscall(SYS_timer_delete, t) != 0 ? -errno : 0; }

static volatile unsigned long sink;
/* use `ms` of this thread's CPU time */
static void burn(int ms)
{
    long long e = rd(CLOCK_THREAD_CPUTIME_ID) + ms * 1000000LL;
    while (rd(CLOCK_THREAD_CPUTIME_ID) < e) for (int i = 0; i < 20000; i++) sink = sink + i;
}

/* every id: is it a clock, does getres agree, may it be set */
static int t_ids(void)
{
    for (int id = 0; id <= 11; id++) {
        if (id == 10) continue;
        CHECK(rd(id) >= 0);
        CHECK(res(id) > 0 && res(id) <= 10000000);
        CHECK(syscall(SYS_clock_getres, id, NULL) == 0);
    }
    static const clockid_t none[] = { 10, 12, 15, -1 };
    struct timespec ts = { 5, 0 };
    for (unsigned i = 0; i < sizeof none / sizeof *none; i++) {
        CHECK(rd(none[i]) == -EINVAL && res(none[i]) == -EINVAL);
        CHECK(syscall(SYS_clock_getres, none[i], NULL) == -1 && errno == EINVAL);
        CHECK(syscall(SYS_clock_settime, none[i], &ts) == -1 && errno == EINVAL);
    }
    CHECK(syscall(SYS_clock_settime, CLOCK_TAI, &ts) == -1 && errno == EINVAL);
    CHECK(syscall(SYS_clock_settime, CLOCK_MONOTONIC, &ts) == -1 && errno == EINVAL);
    CHECK(syscall(SYS_clock_settime, ID(getpid(), 2), &ts) == -1 && errno == EPERM);
    return 0;
}

/* CLOCK_TAI is CLOCK_REALTIME plus whole seconds (0 until somebody sets the offset) */
static int t_tai(void)
{
    long long a = rd(CLOCK_REALTIME), t = rd(CLOCK_TAI), b = rd(CLOCK_REALTIME);
    long long off = (t - a + 500000000) / 1000000000;
    CHECK(off >= 0 && off < 100);
    CHECK(t - off * 1000000000 >= a && t - off * 1000000000 <= b);
    int tm;
    CHECK(create(CLOCK_TAI, 0, &tm) == 0 && del(tm) == 0);
    return 0;
}

static struct { pthread_t t; pid_t tid; int go[2], done[2]; } th;
static void *worker(void *a)
{
    char c;
    (void)a;
    __atomic_store_n(&th.tid, (pid_t)syscall(SYS_gettid), __ATOMIC_SEQ_CST);
    while (read(th.go[0], &c, 1) == 1) {
        if (c == 'q') break;
        burn(60);
        (void)!write(th.done[1], &c, 1);
    }
    return NULL;
}
static int worker_start(void)
{
    th.tid = 0;
    if (pipe(th.go) || pipe(th.done) || pthread_create(&th.t, NULL, worker, NULL)) return -1;
    while (!__atomic_load_n(&th.tid, __ATOMIC_SEQ_CST)) usleep(1000);
    return 0;
}
static int worker_run(void) { char c; return write(th.go[1], "b", 1) == 1 && read(th.done[0], &c, 1) == 1; }
static void worker_end(void)
{
    (void)!write(th.go[1], "q", 1);
    pthread_join(th.t, NULL);
    for (int i = 0; i < 2; i++) { close(th.go[i]); close(th.done[i]); }
}

/* the CPU time of another thread, and nothing but it */
static int t_thread(void)
{
    clockid_t id, me;
    CHECK(worker_start() == 0);
    CHECK(pthread_getcpuclockid(th.t, &id) == 0 && id == ID(th.tid, 6));
    long long t0 = rd(id), p0 = rd(CLOCK_PROCESS_CPUTIME_ID);
    CHECK(t0 >= 0 && worker_run());
    long long t1 = rd(id);
    CHECK(t1 - t0 >= 55000000 && t1 - t0 < 400000000);
    CHECK(rd(CLOCK_PROCESS_CPUTIME_ID) - p0 >= 45000000);
    burn(60);
    usleep(20000);
    CHECK(rd(id) - t1 < 20000000);              /* it sleeps, whatever we do */
    long long u = rd(ID(th.tid, 5));
    CHECK(u >= 0 && u <= rd(id) + 20000000);
    /* the own thread by name and by "0" */
    CHECK(pthread_getcpuclockid(pthread_self(), &me) == 0);
    long long a = rd(CLOCK_THREAD_CPUTIME_ID), b = rd(me), c = rd(ID(0, 6)), d = rd(CLOCK_THREAD_CPUTIME_ID);
    CHECK(a <= b && b <= c && c <= d);
    /* a thread is not a process */
    CHECK(rd(ID(th.tid, 2)) == -EINVAL && res(ID(th.tid, 2)) == -EINVAL);
    worker_end();
    for (int i = 0; i < 200 && rd(id) != -EINVAL; i++) usleep(5000);
    CHECK(rd(id) == -EINVAL && res(id) == -EINVAL);
    return 0;
}

/* a child that computes for `ms` of CPU time, then waits to be killed */
static pid_t burner(int ms, int *ready)
{
    int p[2];
    if (pipe(p) != 0) return -1;
    pid_t c = fork();
    if (c == 0) {
        burn(ms);
        (void)!write(p[1], "x", 1);
        for (;;) pause();
    }
    close(p[1]);
    *ready = p[0];
    return c;
}

/* the CPU time of another process: readable for every process, a zombie included, until it is waited for */
static int t_process(void)
{
    clockid_t id;
    char c;
    int fd, st;
    CHECK(clock_getcpuclockid(0, &id) == 0 && rd(id) > 0);
    CHECK(clock_getcpuclockid(getpid(), &id) == 0 && id == ID(getpid(), 2) && rd(id) > 0);
    CHECK(clock_getcpuclockid(1, &id) == 0 && rd(id) >= 0);     /* not ours */
    CHECK(rd(ID(1, 6)) == -EINVAL);                             /* but its threads are its own business */
    CHECK(clock_getcpuclockid(0x3ffffe, &id) == ESRCH);
    pid_t p = burner(80, &fd);
    CHECK(p > 0 && clock_getcpuclockid(p, &id) == 0 && read(fd, &c, 1) == 1);
    usleep(20000);
    long long t = rd(id);
    CHECK(t >= 70000000 && t < 1000000000);
    CHECK(rd(ID(p, 0)) >= 60000000 && rd(ID(p, 1)) >= 0 && rd(ID(p, 1)) <= rd(ID(p, 0)));
    CHECK(rd(ID(p, 6)) == -EINVAL);
    usleep(50000);
    CHECK(rd(id) - t < 20000000);
    kill(p, SIGKILL);
    siginfo_t si;
    CHECK(waitid(P_PID, p, &si, WEXITED | WNOWAIT) == 0);
    CHECK(rd(id) >= t && res(id) > 0);
    CHECK(waitpid(p, &st, 0) == p);
    CHECK(rd(id) == -EINVAL && res(id) == -EINVAL);
    CHECK(clock_getcpuclockid(p, &id) == ESRCH);
    close(fd);
    return 0;
}

/* a signal within `ms`? */
static int sig_within(int sig, int ms)
{
    sigset_t s;
    struct timespec t = { ms / 1000, ms % 1000 * 1000000L };
    sigemptyset(&s);
    sigaddset(&s, sig);
    return sigtimedwait(&s, NULL, &t) == sig;
}

/* timers on the CPU time of another thread and of another process */
static int t_timers(void)
{
    sigset_t s;
    int t, fd;
    char c;
    sigemptyset(&s);
    sigaddset(&s, SIGUSR1);
    CHECK(sigprocmask(SIG_BLOCK, &s, NULL) == 0);
    CHECK(create(ID(0x3ffffe, 2), SIGUSR1, &t) == -EINVAL && create(ID(1, 6), SIGUSR1, &t) == -EINVAL);
    CHECK(create(-1, SIGUSR1, &t) == -EINVAL && create(ID(getpid(), 3), SIGUSR1, &t) == -EOPNOTSUPP);
    /* a thread: 30 ms of its time, none of ours */
    CHECK(worker_start() == 0);
    CHECK(create(ID(th.tid, 6), SIGUSR1, &t) == 0 && arm(t, 30000000, 0) == 0);
    burn(60);
    CHECK(!sig_within(SIGUSR1, 50));
    CHECK(worker_run() && sig_within(SIGUSR1, 1000));
    CHECK(!sig_within(SIGUSR1, 50) && del(t) == 0);
    /* its end is the end of the timer */
    CHECK(create(ID(th.tid, 6), SIGUSR1, &t) == 0 && arm(t, 1000000000, 0) == 0);
    pid_t tid = th.tid;
    worker_end();
    for (int i = 0; i < 200 && rd(ID(tid, 6)) != -EINVAL; i++) usleep(5000);
    CHECK(arm(t, 30000000, 0) == -ESRCH && del(t) == 0);
    /* a process that runs while we sleep */
    int go[2];
    CHECK(pipe(go) == 0);
    pid_t p = fork();
    if (p == 0) {
        close(go[1]);
        (void)!read(go[0], &c, 1);
        burn(300);
        for (;;) pause();
    }
    close(go[0]);
    CHECK(create(ID(p, 2), SIGUSR1, &t) == 0 && arm(t, 50000000, 50000000) == 0);
    CHECK(!sig_within(SIGUSR1, 100));
    CHECK(write(go[1], "x", 1) == 1);
    CHECK(sig_within(SIGUSR1, 5000) && rd(ID(p, 2)) >= 45000000);
    CHECK(sig_within(SIGUSR1, 5000) && rd(ID(p, 2)) >= 95000000);
    CHECK(del(t) == 0);
    close(go[1]);
    /* one that ends first: no signal, and the timer still can be deleted */
    CHECK(create(ID(p, 2), SIGUSR1, &t) == 0 && arm(t, 100000000000LL, 0) == 0);
    kill(p, SIGKILL);
    CHECK(waitpid(p, NULL, 0) == p);
    while (sig_within(SIGUSR1, 20)) { }
    CHECK(arm(t, 1000000, 0) == -ESRCH && del(t) == 0 && del(t) == -EINVAL);
    /* one that has ended already but was not waited for: Linux still arms a timer on it, LeandrOS says ESRCH; both do
     * once it is gone */
    siginfo_t si;
    p = fork();
    if (p == 0) _exit(0);
    CHECK(waitid(P_PID, p, &si, WEXITED | WNOWAIT) == 0);
    CHECK(create(ID(p, 2), SIGUSR1, &t) == 0);
    int r = arm(t, 1, 0);
    CHECK(r == 0 || r == -ESRCH);
    CHECK(waitpid(p, NULL, 0) == p);
    CHECK(arm(t, 1, 0) == -ESRCH && !sig_within(SIGUSR1, 50) && del(t) == 0);
    /* and an owner that ends first */
    p = burner(1, &fd);
    CHECK(p > 0 && read(fd, &c, 1) == 1);
    pid_t q = fork();
    if (q == 0) _exit(create(ID(p, 2), SIGUSR1, &t) == 0 && arm(t, 1000000, 1000000) == 0 ? 0 : 1);
    int st;
    CHECK(waitpid(q, &st, 0) == q && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    kill(p, SIGKILL);
    CHECK(waitpid(p, NULL, 0) == p);
    close(fd);
    return 0;
}

/* the time the process is running at this moment counts in its clock, as in the thread's: alone in its process, a thread
 * never has more of it than the process */
static int t_running(void)
{
    pid_t p = fork();
    CHECK(p >= 0);
    if (p == 0) {
        long long last = 0;
        for (int i = 0; i < 40; i++) {
            burn(1);
            long long t = rd(CLOCK_THREAD_CPUTIME_ID), a = rd(CLOCK_PROCESS_CPUTIME_ID), b = rd(ID(getpid(), 2));
            if (t < 0 || a < t || b < a || a < last) _exit(1);
            last = b;
        }
        _exit(0);
    }
    int st;
    CHECK(waitpid(p, &st, 0) == p);
    CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0);
    return 0;
}

static void *stretches(void *a)
{
    (void)a;
    for (int i = 0; i < 3; i++) { burn(3); usleep(100); }
    return NULL;
}

/* threads of a process run, sleep and end while another process reads its clock: it never goes back, and between two
 * readings it gains no more than its three threads can have used. A reading may lack what ran since the one before it. */
static int t_switching(void)
{
    pid_t p = fork();
    CHECK(p >= 0);
    if (p == 0) {
        for (;;) {
            pthread_t t[2];
            for (int i = 0; i < 2; i++) if (pthread_create(&t[i], NULL, stretches, NULL)) _exit(1);
            for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
        }
    }
    long long start = rd(CLOCK_MONOTONIC), w2 = start, w1 = start, last = rd(ID(p, 2)), back = 0, jump = 0;
    long long first = last;
    while (w1 - start < 2000000000LL) {
        long long before = rd(CLOCK_MONOTONIC), c = rd(ID(p, 2)), after = rd(CLOCK_MONOTONIC);
        if (c < last && last - c > back) back = last - c;
        if (c - last > 3 * (after - w2) + 1000000 && c - last > jump) jump = c - last;
        last = c;
        w2 = w1;
        w1 = before;
    }
    int st;
    pid_t ended = waitpid(p, &st, WNOHANG);
    kill(p, SIGKILL);
    if (ended == 0) waitpid(p, NULL, 0);
    if (back || jump) printf("  back %lld ns, too far on %lld ns\n", back, jump);
    CHECK(ended == 0 && first >= 0 && last > first && !back && !jump);
    return 0;
}

/* more processes with an armed CPU timer than any fixed table: each still gets its signal, and nobody else's */
static int t_many(void)
{
    enum { N = 100 };
    pid_t p[N];
    int go[2], bad = 0;
    char c;
    CHECK(pipe(go) == 0);
    for (int i = 0; i < N; i++) {
        p[i] = fork();
        CHECK(p[i] >= 0);
        if (p[i] == 0) {
            int t, u;
            sigset_t s;
            sigemptyset(&s);
            sigaddset(&s, SIGUSR1);
            sigprocmask(SIG_BLOCK, &s, NULL);
            close(go[1]);
            /* one that comes due and one that stays armed to the end */
            if (create(CLOCK_PROCESS_CPUTIME_ID, SIGUSR1, &t) || arm(t, 5000000, 0)) _exit(1);
            if (create(ID(getppid(), 2), 0, &u) || arm(u, 1000000000000LL, 0)) _exit(2);
            (void)!read(go[0], &c, 1);          /* until all are armed */
            if (sig_within(SIGUSR1, 1)) {
                /* Nothing was burnt yet, but this much CPU time may have been used all the same: forks, timers and
                 * the wake-up of 100 processes take long on a slow or loaded machine, and the clock counts what the
                 * process ran. The timer fired early only if the clock, read after the signal (so no lower than at the
                 * expiry), is still short of the 5 ms. Status 3: the clock; the rest is the machine's speed. */
                long long c = rd(CLOCK_PROCESS_CPUTIME_ID);
                if (c < 5000000) { printf("  early: clock %lld ns at the signal\n", c); _exit(3); }
                _exit(0);
            }
            burn(15);
            _exit(sig_within(SIGUSR1, 5000) ? 0 : 4);
        }
    }
    close(go[0]);
    close(go[1]);
    for (int i = 0; i < N; i++) {
        int st;
        CHECK(waitpid(p[i], &st, 0) == p[i]);
        if (!WIFEXITED(st) || WEXITSTATUS(st)) { printf("  process %d: status %x\n", i, st); bad = 1; }
    }
    return bad;
}

int main(int argc, char **argv)
{
    static const struct { const char *n; int (*f)(void); } c[] = {
        { "ids", t_ids }, { "tai", t_tai }, { "thread", t_thread }, { "process", t_process }, { "timers", t_timers }, { "running", t_running }, { "switching", t_switching }, { "many", t_many },
    };
    int bad = 0, n = 0;
    setvbuf(stdout, NULL, _IOLBF, 0);
    for (unsigned i = 0; i < sizeof c / sizeof *c; i++) {
        if (argc > 1 && strcmp(argv[1], c[i].n)) continue;
        int r = c[i].f();
        printf("clocktest %s: %s\n", c[i].n, r ? "FAIL" : "PASS");
        bad += r != 0;
        n++;
    }
    printf("clocktest: %d passed, %d failed\n", n - bad, bad);
    return bad != 0 || n == 0;
}
