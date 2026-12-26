/*
 * seccomptest — seccomp(2) / prctl(PR_*_SECCOMP) behaviour, with the results
 * Linux gives. Builds for the host (cc) and LeandrOS (scripts/toolchain/<arch>-linux-musl-cc -static).
 *
 * Group S1 (historic; the kernel now installs filters, see the S3 cases below):
 *   get_seccomp_disabled   PR_GET_SECCOMP == 0
 *   set_seccomp_einval     PR_SET_SECCOMP(SECCOMP_MODE_FILTER, prog) == EINVAL
 *   seccomp_set_filter     seccomp(SET_MODE_FILTER, 0, prog) == EINVAL
 *   seccomp_bad_op         seccomp(unknown op) == EINVAL
 *
 * Groups A-L (install, actions, SIGSYS, TSYNC, /proc) are added by the hook lane.
 * Output: "<name>: PASS|FAIL ...|SKIP ..." per case and a summary line.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <sched.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#include <unistd.h>
#include <pthread.h>
#include <signal.h>
#include <string.h>
#include <fcntl.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/resource.h>
#include <poll.h>
#include <time.h>
#include <ucontext.h>

#ifndef SYS_seccomp
# if defined(__aarch64__)
#  define SYS_seccomp 277
# else
#  define SYS_seccomp 317
# endif
#endif
#ifndef PR_GET_SECCOMP
# define PR_GET_SECCOMP 21
# define PR_SET_SECCOMP 22
#endif
#define SECCOMP_MODE_FILTER 2
#define SECCOMP_SET_MODE_FILTER 1

struct sf { uint16_t code; uint8_t jt, jf; uint32_t k; };
struct sfprog { uint16_t len; struct sf *filter; };

#define SECCOMP_SET_MODE_STRICT 0
#ifndef EOPNOTSUPP
# define EOPNOTSUPP 95
#endif
#define SECCOMP_GET_ACTION_AVAIL 2
#define RET_ALLOW 0x7fff0000u
#define RET_KILL_PROCESS 0x80000000u
#define RET_KILL_THREAD 0u
#define RET_ERRNO(e) (0x00050000u | (e))
#define RET_TRAP(d) (0x00030000u | (d))
#define RET_TRACE 0x7ff00000u
#define RET_LOG 0x7ffc0000u
#define LD_NR   { 0x20, 0, 0, 0 }
#define JEQ(k)  { 0x15, 0, 1, (k) }  /* if nr==k fall to next insn, else skip it */
#define RET(v)  { 0x06, 0, 0, (v) }

static int npass, nfail, nskip;
static void pass(const char *n) { printf("%s: PASS\n", n); npass++; fflush(stdout); }
static void fail(const char *n, const char *fmt, ...) __attribute__((format(printf, 2, 3)));
static void fail(const char *n, const char *fmt, ...) {
    va_list ap;
    printf("%s: FAIL ", n);
    va_start(ap, fmt); vprintf(fmt, ap); va_end(ap);
    printf("\n"); nfail++; fflush(stdout);
}
static void expect_errno(const char *n, long r, int want) {
    if (r == -1 && errno == want) pass(n);
    else fail(n, "ret %ld errno %d, want -1/%d", r, errno, want);
}

static struct sf allow_all[1] = { RET(RET_ALLOW) };
static struct sfprog prog = { 1, allow_all };

/* Install "nr == SYS_getppid -> act, else ALLOW". */
static long install_getppid(unsigned act, unsigned long flags) {
    struct sf f[4] = { LD_NR, JEQ(SYS_getppid), RET(act), RET(RET_ALLOW) };
    struct sfprog p = { 4, f };
    return syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, flags, &p);
}
typedef int (*childfn)(void);
/* Run fn in a forked child; return its wait status. */
static int run(childfn fn) {
    int st = 0;
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) _exit(fn());
    if (p < 0 || waitpid(p, &st, 0) != p) return -1;
    return st;
}
static void exit0(const char *n, childfn fn) {
    int st = run(fn);
    if (WIFEXITED(st) && WEXITSTATUS(st) == 0) pass(n);
    else fail(n, "status 0x%x (exit %d)", st, WIFEXITED(st) ? WEXITSTATUS(st) : -1);
}
static void killed(const char *n, childfn fn, int sig) {
    int st = run(fn);
    if (WIFSIGNALED(st) && WTERMSIG(st) == sig) pass(n);
    else fail(n, "status 0x%x, want signal %d", st, sig);
}
static int nnp(void) { return prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0); }
/* Not LeandrOS: some numbers and one check are this kernel's own. */
static int on_linux(void) { struct utsname u; return uname(&u) == 0 && strcmp(u.sysname, "Linux") == 0; }
#define PPID_IS(e) (syscall(SYS_getppid) == -1 && errno == (e))

static int c_errno(void) {
    nnp();
    if (install_getppid(RET_ERRNO(EPERM), 0) != 0) return 1;
    if (!PPID_IS(EPERM)) return 2;
    if (syscall(SYS_getpid) <= 0) return 3;           /* others still run */
    return prctl(PR_GET_SECCOMP, 0, 0, 0, 0) == 2 ? 0 : 4;
}
static int c_errno_cap(void) {
    nnp();
    if (install_getppid(RET_ERRNO(0xffff), 0) != 0) return 1;
    return PPID_IS(4095) ? 0 : 2;
}
static int c_errno_zero(void) {
    nnp();
    if (install_getppid(RET_ERRNO(0), 0) != 0) return 1;
    return syscall(SYS_getppid) == 0 ? 0 : 2;
}
static int c_kill_thread(void) { nnp(); install_getppid(RET_KILL_THREAD, 0); syscall(SYS_getppid); return 0; }
static int c_kill_process(void) { nnp(); install_getppid(RET_KILL_PROCESS, 0); syscall(SYS_getppid); return 0; }
static int c_log(void) {
    nnp();
    if (install_getppid(RET_LOG, 2 /*FILTER_FLAG_LOG*/) != 0) return 1;
    return syscall(SYS_getppid) > 0 ? 0 : 2;
}
static int c_trace(void) { nnp(); install_getppid(RET_TRACE, 0); return PPID_IS(ENOSYS) ? 0 : 1; }
static int c_stack_errno_then_allow(void) {
    nnp();
    if (install_getppid(RET_ERRNO(EPERM), 0) != 0) return 1;
    if (syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog) != 0) return 2;
    return PPID_IS(EPERM) ? 0 : 3;                    /* older ERRNO still wins */
}
static int c_stack_errno_then_kill(void) {
    nnp();
    install_getppid(RET_ERRNO(EPERM), 0);
    install_getppid(RET_KILL_PROCESS, 0);
    syscall(SYS_getppid);                              /* KILL beats ERRNO */
    return 0;
}
static int c_inherit_fork(void) {
    nnp();
    if (install_getppid(RET_ERRNO(EACCES), 0) != 0) return 1;
    pid_t p = fork();
    if (p == 0) _exit(PPID_IS(EACCES) ? 0 : 1);
    int st = 0;
    if (waitpid(p, &st, 0) != p) return 2;
    return (WIFEXITED(st) && WEXITSTATUS(st) == 0) ? 0 : 3;
}
static char *self;
static int c_exec(void) {
    nnp();
    if (install_getppid(RET_ERRNO(EACCES), 0) != 0) return 1;
    execl(self, self, "exec-child", (char *)0);
    return 2;
}
static void *exec_thread(void *a) {
    (void)a;
    nnp();
    if (install_getppid(RET_ERRNO(EACCES), 0) != 0) _exit(1);
    execl(self, self, "exec-child", (char *)0);
    _exit(2);
    return 0;
}
static int c_exec_from_thread(void) {
    pthread_t t;
    if (pthread_create(&t, 0, exec_thread, 0) != 0) return 1;
    pthread_join(t, 0);                                /* exec replaces the process */
    return 3;
}
static int c_nnp_eacces(void) {
    if (setgid(1000) != 0 || setuid(1000) != 0) return 77;   /* cannot drop root */
    errno = 0;
    if (syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog) != -1 || errno != EACCES) return 1;
    errno = 0;
    if (prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog, 0, 0) != -1 || errno != EACCES) return 2;
    nnp();
    return syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog) == 0 ? 0 : 3;
}
static int c_verifier(void) {
    nnp();
    struct sf bad[1] = { { 0xffff, 0, 0, 0 } };
    struct sfprog pb = { 1, bad };
    errno = 0;
    if (syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &pb) != -1 || errno != EINVAL) return 1;
    struct sf noret[1] = { LD_NR };
    struct sfprog pn = { 1, noret };
    errno = 0;
    if (syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &pn) != -1 || errno != EINVAL) return 2;
    struct sfprog pz = { 0, allow_all };
    errno = 0;
    if (syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &pz) != -1 || errno != EINVAL) return 3;
    struct sfprog pf = { 1, (struct sf *)8 };
    errno = 0;
    if (syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &pf) != -1 || errno != EFAULT) return 4;
    errno = 0;
    if (syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 1 << 30 /*unknown flag*/, &prog) != -1 || errno != EINVAL) return 5;
    return prctl(PR_GET_SECCOMP, 0, 0, 0, 0) == 0 ? 0 : 7;   /* nothing got installed */
}
static int c_strict_ok(void) {
    if (prctl(PR_SET_SECCOMP, 1, 0, 0, 0) != 0) return 1;
    if (write(1, "", 0) != 0) return 2;
    syscall(SYS_exit, 0);
    return 3;
}
static int c_strict_exit_group(void) {
    if (syscall(SYS_seccomp, SECCOMP_SET_MODE_STRICT, 0, 0) != 0) return 1;
    syscall(SYS_exit_group, 0);   /* not in the list of strict mode */
    return 0;
}
static int c_strict_kill(void) {
    if (syscall(SYS_seccomp, SECCOMP_SET_MODE_STRICT, 0, 0) != 0) return 1;
    syscall(SYS_getppid);
    return 0;
}
static int c_action_avail(void) {
    unsigned a = RET_KILL_PROCESS;
    if (syscall(SYS_seccomp, SECCOMP_GET_ACTION_AVAIL, 0, &a) != 0) return 1;
    a = 0x12340000u;
    errno = 0;
    return (syscall(SYS_seccomp, SECCOMP_GET_ACTION_AVAIL, 0, &a) == -1 && errno == EOPNOTSUPP) ? 0 : 2;
}


/* ---- group F/G/H: SECCOMP_RET_TRAP and KILL_THREAD (lane sectrap) ---- */
#if defined(__aarch64__)
# define AUDIT_ARCH_NATIVE 0xc00000b7u
# define UC_SYSNR(uc)  ((long)(uc)->uc_mcontext.regs[8])
# define UC_PC(uc)     ((unsigned long)(uc)->uc_mcontext.pc)
# define UC_RET(uc)    ((uc)->uc_mcontext.regs[0])
#else
# define AUDIT_ARCH_NATIVE 0xc000003eu
# define UC_SYSNR(uc)  ((long)(uc)->uc_mcontext.gregs[REG_RAX])
# define UC_PC(uc)     ((unsigned long)(uc)->uc_mcontext.gregs[REG_RIP])
# define UC_RET(uc)    ((uc)->uc_mcontext.gregs[REG_RAX])
#endif
#define TRAP_DATA 0x77
static volatile int trap_ok, trap_hits;
static volatile int trap_bad_field;
static void sigsys_handler(int sig, siginfo_t *si, void *vuc) {
    ucontext_t *uc = vuc;
    int bad = 0;
    /* chromium Trap::SigSysAction sanity checks */
    if (sig != SIGSYS || si->si_signo != SIGSYS) bad |= 1;
    if (si->si_code != 1) bad |= 2;                       /* SYS_SECCOMP */
    if (si->si_syscall != SYS_getpid) bad |= 4;
    if (si->si_arch != AUDIT_ARCH_NATIVE) bad |= 8;
    if (si->si_errno != TRAP_DATA) bad |= 16;
    if ((unsigned long)si->si_call_addr == 0) bad |= 32;
    if ((unsigned long)si->si_call_addr != UC_PC(uc)) bad |= 64;
    if (UC_SYSNR(uc) != SYS_getpid) bad |= 128;           /* x86 rax / a64 x8 == nr */
    trap_bad_field = bad;
    trap_ok = (bad == 0);
    trap_hits++;
    UC_RET(uc) = 4242;
}
static void set_sigsys_handler(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = sigsys_handler;
    sa.sa_flags = SA_SIGINFO | SA_NODEFER;
    sigaction(SIGSYS, &sa, 0);
}
static long install_nr(long nr, unsigned act) {
    struct sf f[4] = { LD_NR, JEQ(nr), RET(act), RET(RET_ALLOW) };
    struct sfprog p = { 4, f };
    return syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &p);
}
static int c_trap(void) {
    set_sigsys_handler(); nnp();
    if (install_nr(SYS_getpid, RET_TRAP(TRAP_DATA)) != 0) return 90;
    long r = syscall(SYS_getpid);
    if (trap_bad_field) return 100 + (trap_bad_field & 0xff) / 2 + 1;
    if (!trap_ok || trap_hits != 1) return 91;
    return r == 4242 ? 0 : 92;
}
static int c_trap_renter(void) { /* NODEFER: a second trap works after the first returned */
    set_sigsys_handler(); nnp();
    if (install_nr(SYS_getpid, RET_TRAP(TRAP_DATA)) != 0) return 90;
    long a = syscall(SYS_getpid), b = syscall(SYS_getpid);
    return (a == 4242 && b == 4242 && trap_hits == 2) ? 0 : 91;
}
static int c_trap_blocked(void) {
    set_sigsys_handler(); nnp();
    sigset_t m; sigemptyset(&m); sigaddset(&m, SIGSYS);
    sigprocmask(SIG_BLOCK, &m, 0);
    install_nr(SYS_getpid, RET_TRAP(TRAP_DATA));
    syscall(SYS_getpid);
    return 0;
}
static int c_trap_default(void) {
    signal(SIGSYS, SIG_DFL); nnp();
    install_nr(SYS_getpid, RET_TRAP(TRAP_DATA));
    syscall(SYS_getpid);
    return 0;
}
static int c_trap_ignored(void) {
    signal(SIGSYS, SIG_IGN); nnp();
    install_nr(SYS_getpid, RET_TRAP(TRAP_DATA));
    syscall(SYS_getpid);
    return 0;
}
static volatile int after_kill, kt_tid;
static void *kt_thread(void *a) {
    (void)a;
    kt_tid = syscall(SYS_gettid);
    syscall(SYS_getppid);
    after_kill = 1;
    return 0;
}
static int c_kill_thread_mt(void) {
    pthread_t t;
    nnp();
    install_getppid(RET_KILL_THREAD, 0);
    if (pthread_create(&t, 0, kt_thread, 0)) return 90;
    /* musl's join waits for a self-set detach_state a killed thread never writes
     * (same on Linux), so poll for the tid disappearing instead. */
    int gone = 0;
    for (int i = 0; i < 200 && !gone; i++) {
        usleep(10000);
        if (kt_tid && syscall(SYS_tgkill, getpid(), kt_tid, 0) == -1 && errno == ESRCH) gone = 1;
    }
    if (!gone) return 93;
    if (after_kill) return 91;
    usleep(20000);                 /* the process must still be alive and working */
    return getpid() > 0 ? 0 : 92;
}


/* ---- Group I: SECCOMP_FILTER_FLAG_TSYNC ---- */
#define F_TSYNC 1UL
#define F_TSYNC_ESRCH 16UL
static volatile int g_go, g_ready, g_spin_saw, g_blk_saw, g_done, g_tid, g_nnp;
static void futex_wait(volatile int *a, int v) { syscall(SYS_futex, a, 0 /*WAIT*/, v, 0, 0, 0); }
static void futex_wake(volatile int *a) { syscall(SYS_futex, a, 1 /*WAKE*/, 1 << 20, 0, 0, 0); }
static void wait_for(volatile int *a, int v) { while (*a < v) sched_yield(); }

static void *t_spin(void *a) {
    (void)a; g_ready++;
    for (long i = 0; i < 50000000 && !g_spin_saw; i++)
        if (PPID_IS(EPERM)) g_spin_saw = 1;
    return 0;
}
static void *t_block(void *a) {
    (void)a; g_ready++;
    while (!g_go) futex_wait(&g_go, 0);       /* blocked in a syscall across the install */
    if (PPID_IS(EPERM)) g_blk_saw = 1;
    return 0;
}
static int c_tsync_threads(void) {
    pthread_t a, b;
    nnp();
    pthread_create(&a, 0, t_spin, 0); pthread_create(&b, 0, t_block, 0);
    wait_for(&g_ready, 2);
    usleep(50000);
    if (install_getppid(RET_ERRNO(EPERM), F_TSYNC) != 0) return 1;
    g_go = 1; futex_wake(&g_go);
    pthread_join(a, 0); pthread_join(b, 0);
    if (!g_spin_saw) return 2;
    if (!g_blk_saw) return 3;
    return 0;
}
static void *t_diverge(void *a) {
    (void)a; nnp();
    if (syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &prog) != 0) { g_tid = -1; return 0; }
    g_tid = syscall(SYS_gettid); g_ready++;
    while (!g_done) sched_yield();
    return 0;
}
static int diverge(unsigned long extra, int want_esrch) {
    pthread_t t;
    nnp();
    pthread_create(&t, 0, t_diverge, 0);
    wait_for(&g_ready, 1);
    errno = 0;
    long r = install_getppid(RET_ERRNO(EPERM), F_TSYNC | extra);
    int rc = 0;
    if (want_esrch) { if (!(r == -1 && errno == ESRCH)) rc = 1; }
    else if (r != g_tid || r <= 0) rc = 2;
    if (PPID_IS(EPERM)) rc = 3;       /* a failed TSYNC must not install anywhere */
    g_done = 1; pthread_join(t, 0);
    return rc;
}
static int c_tsync_diverge(void) { return diverge(0, 0); }
static int c_tsync_esrch(void) { return diverge(F_TSYNC_ESRCH, 1); }
static void *t_nnp(void *a) {
    (void)a; g_ready++;
    while (!g_done) sched_yield();
    g_nnp = prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0);
    return 0;
}
static int c_tsync_nnp(void) {
    pthread_t t;
    pthread_create(&t, 0, t_nnp, 0);
    wait_for(&g_ready, 1);
    nnp();
    if (syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, F_TSYNC, &prog) != 0) return 1;
    g_done = 1; pthread_join(t, 0);
    return g_nnp == 1 ? 0 : 2;
}
static int c_esrch_alone(void) {
    nnp();
    errno = 0;
    long r = syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, F_TSYNC_ESRCH, &prog);
    /* Linux takes the flag without TSYNC and gives it no meaning. */
    return r != 0;
}


/* Value of "<key>:\t<n>" in /proc/self/status (or /proc/self/task/<tid>/status), -1 if absent. */
static long pstat_in(const char *path, const char *key) {
    char b[4096]; int fd = open(path, O_RDONLY); if (fd < 0) return -2;
    ssize_t n = read(fd, b, sizeof b - 1); close(fd); if (n <= 0) return -3;
    b[n] = 0;
    size_t kl = strlen(key);
    for (char *l = b; l && *l; l = strchr(l, '\n') ? strchr(l, '\n') + 1 : 0)
        if (!strncmp(l, key, kl) && l[kl] == ':') return strtol(l + kl + 1, 0, 10);
    return -1;
}
static long pstat(const char *key) { return pstat_in("/proc/self/status", key); }
static int c_proc_status(void) {
    char tp[64]; snprintf(tp, sizeof tp, "/proc/self/task/%ld/status", (long)syscall(SYS_gettid));
    if (pstat("Seccomp") != 0 || pstat("Seccomp_filters") != 0 || pstat("NoNewPrivs") != 0) return 1;
    nnp();
    if (pstat("NoNewPrivs") != 1) return 2;
    if (install_getppid(RET_ALLOW, 0) != 0) return 3;
    if (pstat("Seccomp") != 2 || pstat("Seccomp_filters") != 1) return 4;
    if (install_getppid(RET_ALLOW, 0) != 0) return 5;
    if (pstat("Seccomp_filters") != 2) return 6;
    if (pstat_in(tp, "Seccomp") != 2 || pstat_in(tp, "Seccomp_filters") != 2) return 7;
    return 0;
}
/* Strict mode allows only read/write/exit, and /proc content is generated at
 * open(), so a strict child blocks in read() on a pipe while the parent reads
 * the child's /proc/<pid>/status. */
static int c_proc_strict(void) {
    int up[2], dn[2];
    if (pipe(up) || pipe(dn)) return 1;
    pid_t c = fork();
    if (c == 0) {
        char x;
        if (syscall(SYS_seccomp, SECCOMP_SET_MODE_STRICT, 0, 0) != 0) _exit(2);
        /* Not _exit(): that is exit_group(), for which Linux kills. */
        if (write(up[1], "r", 1) != 1) syscall(SYS_exit, 3);
        if (read(dn[0], &x, 1) != 1) syscall(SYS_exit, 4);
        syscall(SYS_exit, 0);
    }
    if (c < 0) return 5;
    char x, p[64]; int ok = 0, st = 0;
    if (read(up[0], &x, 1) == 1) {
        snprintf(p, sizeof p, "/proc/%d/status", (int)c);
        ok = pstat_in(p, "Seccomp") == 1 && pstat_in(p, "Seccomp_filters") == 0;
    }
    if (write(dn[1], "g", 1) != 1) return 6;
    if (waitpid(c, &st, 0) != c || !WIFEXITED(st) || WEXITSTATUS(st) != 0) return 7;
    return ok ? 0 : 8;
}

/* ── max-length (4096 insns) filter: correctness + the timer stays live ── */
#define BIG_INSNS 4096
#define BIG_THREADS 4
#define BIG_ITERS 400
static volatile int big_bad, big_done;
static pid_t big_pid;
static void *big_worker(void *a) {
    (void)a;
    for (int i = 0; i < BIG_ITERS; i++)
        if (syscall(SYS_getpid) != big_pid) big_bad++;
    __sync_fetch_and_add(&big_done, 1);
    return 0;
}
static long ms_now(void) {
    struct timespec ts; clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000L + ts.tv_nsec / 1000000L;
}
static int c_big_filter(void) {
    static struct sf f[BIG_INSNS];
    f[0] = (struct sf){ 0x20, 0, 0, 0 };                         /* LD nr */
    for (int i = 1; i < BIG_INSNS - 1; i++) f[i] = (struct sf){ 0x04, 0, 0, 1 }; /* A += 1 */
    f[BIG_INSNS - 1] = (struct sf){ 0x06, 0, 0, RET_ALLOW };
    struct sfprog p = { BIG_INSNS, f };
    big_pid = getpid();
    nnp();
    if (syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, &p) != 0) return 1;
    pthread_t t[BIG_THREADS];
    for (int i = 0; i < BIG_THREADS; i++) if (pthread_create(&t[i], 0, big_worker, 0)) return 2;
    /* Meanwhile, TSYNC a second filter over the running threads (the old
     * head must stay alive while they walk it) and watch scheduling latency. */
    long last = ms_now(), maxgap = 0;
    int synced = 0;
    while (big_done < BIG_THREADS) {
        usleep(1000);
        long n = ms_now();
        if (n - last > maxgap) maxgap = n - last;
        last = n;
        if (!synced) {
            synced = 1;
            if (syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 1 /*TSYNC*/, &prog) != 0) return 3;
        }
    }
    printf("big_filter: max sleep-loop gap %ld ms\n", maxgap);
    if (big_bad) return 4;
    /* Deterministic probe: the kernel counts IRQ windows opened inside filter
     * evaluation (one per 256 insns + one per filter). A 4096-insn filter run
     * is only tens of microseconds, so latency cannot show a regression; the
     * counter does (the pre-secirq code opened none inside a filter). Linux has no such counter. */
    if (!on_linux()) {
        long w0 = pstat("Seccomp_irq_windows");
        for (int i = 0; i < 100; i++) syscall(SYS_getpid);
        long dw = pstat("Seccomp_irq_windows") - w0;
        printf("big_filter: irq windows over 100 getpid: %ld\n", dw);
        if (w0 < 0 || dw < 100 * (BIG_INSNS / 256 - 1)) return 7;
    }
    if (syscall(SYS_getpid) != big_pid) return 5;
    return maxgap > 1000 ? 6 : 0;
}
/* The longest filter chain: 32768 instructions, each filter counts 4 more. Linux counts the instructions of its translation
 * (5 for this filter), so its chain is shorter. A child shares it and ends first. */
static int c_full_chain(void) {
    int n = 0, st = -1;
    nnp();
    while (n < 7000 && prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog, 0, 0) == 0) n++;
    if (errno != ENOMEM || (on_linux() ? n < 1000 || n > 32768 / 5 : n != 32768 / 5)) return 1;
    pid_t p = fork();
    if (p == 0) _exit(0);
    if (p < 0 || waitpid(p, &st, 0) != p || st != 0) return 2;
    return 0;
}

/* ── user notification: a listener answers the calls of another process ── */
#define NEW_LISTENER 8ul
#define KILLABLE_RECV 32ul
#define RET_NOTIFY 0x7fc00000u
struct notif { uint64_t id; uint32_t pid, flags; int32_t nr; uint32_t arch; uint64_t ip, args[6]; };
struct notif_resp { uint64_t id; int64_t val; int32_t error; uint32_t flags; };
struct notif_addfd { uint64_t id; uint32_t flags, srcfd, newfd, newfd_flags; };
#define N_RECV  _IOWR('!', 0, struct notif)
#define N_SEND  _IOWR('!', 1, struct notif_resp)
#define N_VALID _IOW('!', 2, uint64_t)
#define N_ADDFD _IOW('!', 3, struct notif_addfd)

static int chan[2];
static int send_fd(int s, int fd) {
    char b = 'x', c[CMSG_SPACE(sizeof(int))] = { 0 };
    struct iovec io = { &b, 1 };
    struct msghdr m = { .msg_iov = &io, .msg_iovlen = 1, .msg_control = c, .msg_controllen = sizeof c };
    struct cmsghdr *h = CMSG_FIRSTHDR(&m);
    h->cmsg_level = SOL_SOCKET; h->cmsg_type = SCM_RIGHTS; h->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(h), &fd, sizeof fd);
    return sendmsg(s, &m, 0) == 1 ? 0 : -1;
}
static int recv_fd(int s) {
    char b, c[CMSG_SPACE(sizeof(int))];
    struct iovec io = { &b, 1 };
    struct msghdr m = { .msg_iov = &io, .msg_iovlen = 1, .msg_control = c, .msg_controllen = sizeof c };
    int fd = -1;
    if (recvmsg(s, &m, 0) != 1) return -1;
    struct cmsghdr *h = CMSG_FIRSTHDR(&m);
    if (h && h->cmsg_type == SCM_RIGHTS) memcpy(&fd, CMSG_DATA(h), sizeof fd);
    return fd;
}
/* A child with a listener on getppid() runs fn; its pid, and the listener in *l. */
static pid_t supervised(int (*fn)(void), unsigned long flags, int *l) {
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, chan) != 0) return -1;
    pid_t p = fork();
    if (p == 0) {
        nnp();
        int fd = install_getppid(RET_NOTIFY, NEW_LISTENER | flags);
        if (fd < 0 || send_fd(chan[1], fd) != 0) _exit(99);
        close(fd);
        close(chan[0]);
        _exit(fn());
    }
    close(chan[1]);
    *l = p > 0 ? recv_fd(chan[0]) : -1;
    return p;
}
static int exit_of(pid_t p) {
    int st = -1;
    if (waitpid(p, &st, 0) != p) return -1;
    return WIFEXITED(st) ? WEXITSTATUS(st) : 256 + WTERMSIG(st);
}
static int n_get(int l, struct notif *n) { memset(n, 0, sizeof *n); return ioctl(l, N_RECV, n); }
static int n_answer(int l, uint64_t id, int64_t val, int err, unsigned flags) {
    struct notif_resp r = { id, val, err, flags };
    return ioctl(l, N_SEND, &r);
}

static int t_value(void) { return syscall(SYS_getppid, 11, 22, 33) == 0x123456789 ? 0 : 1; }
static int c_notify_value(void) {
    int l; struct notif n;
    pid_t p = supervised(t_value, 0, &l);
    if (l < 0) return 1;
    struct pollfd pf = { l, POLLIN | POLLOUT, 0 };
    if (poll(&pf, 1, 10000) != 1 || pf.revents != POLLIN) return 2;
    if (n_get(l, &n) != 0) return 3;
    if (n.pid != (uint32_t)p || n.nr != SYS_getppid || n.arch != AUDIT_ARCH_NATIVE || n.flags) return 4;
    if (n.args[0] != 11 || n.args[1] != 22 || n.args[2] != 33) return 5;
    if (poll(&pf, 1, 0) != 1 || pf.revents != POLLOUT) return 6;
    if (ioctl(l, N_VALID, &n.id) != 0) return 7;
    if (n_answer(l, n.id, 0x123456789, 0, 0) != 0) return 8;
    if (exit_of(p) != 0) return 9;
    if (ioctl(l, N_VALID, &n.id) != -1 || errno != ENOENT) return 10;
    /* Nobody has the filter any more. */
    if (poll(&pf, 1, 10000) != 1 || !(pf.revents & POLLHUP)) return 11;
    return n_get(l, &n) == -1 && errno == ENOENT ? 0 : 12;
}
static int t_eperm(void) { return PPID_IS(EPERM) ? 0 : 1; }
static int c_notify_error(void) {
    int l; struct notif n;
    pid_t p = supervised(t_eperm, 0, &l);
    if (l < 0 || n_get(l, &n) != 0) return 1;
    if (n_answer(l, n.id, 0, -EPERM, 0) != 0) return 2;
    return exit_of(p) == 0 ? 0 : 3;
}
static pid_t super_pid;
static int t_continue(void) { return syscall(SYS_getppid) == super_pid ? 0 : 1; }
static int c_notify_continue(void) {
    int l; struct notif n;
    super_pid = getpid();
    pid_t p = supervised(t_continue, 0, &l);
    if (l < 0 || n_get(l, &n) != 0) return 1;
    if (n_answer(l, n.id, 1, 0, 1) != -1 || errno != EINVAL) return 2;
    if (n_answer(l, n.id, 0, 0, 2) != -1 || errno != EINVAL) return 3;
    if (n_answer(l, n.id + 1, 0, 0, 1) != -1 || errno != ENOENT) return 4;
    if (n_answer(l, n.id, 0, 0, 1) != 0) return 5;
    return exit_of(p) == 0 ? 0 : 6;
}
static int c_notify_arguments(void) {
    int l; struct notif n;
    uint16_t sizes[3] = { 0 };
    if (syscall(SYS_seccomp, 3, 0, sizes) != 0 || sizes[0] < sizeof n || sizes[1] < 24 || sizes[2] < 64) return 1;
    unsigned a = RET_NOTIFY;
    if (syscall(SYS_seccomp, SECCOMP_GET_ACTION_AVAIL, 0, &a) != 0) return 2;
    nnp();
    if (install_getppid(RET_ALLOW, KILLABLE_RECV) != -1 || errno != EINVAL) return 3;
    if (install_getppid(RET_ALLOW, NEW_LISTENER | 1 /*TSYNC*/) != -1 || errno != EINVAL) return 4;
    l = install_getppid(RET_NOTIFY, NEW_LISTENER);
    if (l < 0) return 5;
    if (!(fcntl(l, F_GETFD) & FD_CLOEXEC)) return 6;
    int next = dup(l);
    close(next);
    if (install_getppid(RET_NOTIFY, NEW_LISTENER) != -1 || errno != EBUSY) return 7;
    memset(&n, 0, sizeof n); n.pid = 1;
    if (ioctl(l, N_RECV, &n) != -1 || errno != EINVAL) return 8;
    if (ioctl(l, _IO('!', 77), 0) != -1 || errno != EINVAL) return 9;
    /* The failed install left no descriptor behind, and the last close ends the waiting. */
    if (dup(l) != next) return 10;
    close(next); close(l);
    return PPID_IS(ENOSYS) ? 0 : 11;
}
static int t_enosys(void) { return PPID_IS(ENOSYS) && PPID_IS(ENOSYS) ? 0 : 1; }
static int c_notify_closed(void) {
    int l; struct notif n;
    pid_t p = supervised(t_enosys, 0, &l);
    if (l < 0 || n_get(l, &n) != 0) return 1;
    close(l);
    return exit_of(p) == 0 ? 0 : 2;
}
static int c_notify_target_killed(void) {
    int l; struct notif n;
    pid_t p = supervised(t_value, KILLABLE_RECV, &l);
    if (l < 0 || n_get(l, &n) != 0) return 1;
    kill(p, SIGKILL);
    if (exit_of(p) != 256 + SIGKILL) return 2;
    if (ioctl(l, N_VALID, &n.id) != -1 || errno != ENOENT) return 3;
    return n_answer(l, n.id, 1, 0, 0) == -1 && errno == ENOENT ? 0 : 4;
}
static volatile int usr1;
static void on_usr1(int s) { (void)s; usr1++; }
static void catch_usr1(int flags) {
    struct sigaction sa; memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_usr1; sa.sa_flags = flags;
    sigaction(SIGUSR1, &sa, 0);
}
static int t_eintr(void) { return PPID_IS(EINTR) && usr1 == 1 ? 0 : 1; }
static int t_restart(void) { return syscall(SYS_getppid) == 77 && usr1 == 1 ? 0 : 1; }
static int c_notify_signal(void) {
    int l; struct notif n;
    struct pollfd pf;
    /* No SA_RESTART: EINTR, and the call is gone. */
    catch_usr1(0);
    pid_t p = supervised(t_eintr, 0, &l);
    if (l < 0 || n_get(l, &n) != 0) return 1;
    kill(p, SIGUSR1);
    if (exit_of(p) != 0) return 2;
    if (n_answer(l, n.id, 77, 0, 0) != -1 || errno != ENOENT) return 3;
    close(l);
    /* SA_RESTART: the call comes again, as another one. */
    catch_usr1(SA_RESTART);
    p = supervised(t_restart, 0, &l);
    if (l < 0 || n_get(l, &n) != 0) return 4;
    uint64_t first = n.id;
    kill(p, SIGUSR1);
    if (n_get(l, &n) != 0 || n.id == first) return 5;
    if (n_answer(l, n.id, 77, 0, 0) != 0 || exit_of(p) != 0) return 6;
    close(l);
    /* Killable once received: the handler waits for the answer. */
    catch_usr1(0);
    p = supervised(t_restart, KILLABLE_RECV, &l);
    if (l < 0 || n_get(l, &n) != 0) return 7;
    kill(p, SIGUSR1);
    pf = (struct pollfd){ l, POLLIN, 0 };
    if (poll(&pf, 1, 200) != 0) return 8;
    if (ioctl(l, N_VALID, &n.id) != 0) return 9;
    if (n_answer(l, n.id, 77, 0, 0) != 0 || exit_of(p) != 0) return 10;
    return 0;
}
static int t_addfd(void) {
    int fd = syscall(SYS_getppid);
    if (fd < 0 || !(fcntl(fd, F_GETFD) & FD_CLOEXEC)) return 1;
    if (write(fd, "a", 1) != 1) return 2;
    if (syscall(SYS_getppid) != 5) return 3;
    if (fcntl(50, F_GETFD) != 0 || write(50, "b", 1) != 1) return 4;
    return 0;
}
static int c_notify_addfd(void) {
    int l, pi[2]; struct notif n; char b[2];
    pid_t p = supervised(t_addfd, 0, &l);
    if (l < 0 || pipe(pi) != 0) return 1;
    if (n_get(l, &n) != 0) return 2;
    struct notif_addfd a = { n.id, 0, pi[1], 9, 0 };
    if (ioctl(l, N_ADDFD, &a) != -1 || errno != EINVAL) return 3;      /* a number without SETFD */
    a = (struct notif_addfd){ n.id, 0, 9999, 0, 0 };
    if (ioctl(l, N_ADDFD, &a) != -1 || errno != EBADF) return 4;
    a = (struct notif_addfd){ n.id + 1, 0, pi[1], 0, 0 };
    if (ioctl(l, N_ADDFD, &a) != -1 || errno != ENOENT) return 5;
    a = (struct notif_addfd){ n.id, 2 /*SEND*/, pi[1], 0, O_CLOEXEC };
    if (ioctl(l, N_ADDFD, &a) < 0) return 6;
    if (n_get(l, &n) != 0) return 7;
    a = (struct notif_addfd){ n.id, 1 /*SETFD*/, pi[1], 50, 0 };
    if (ioctl(l, N_ADDFD, &a) != 50) return 8;
    if (n_answer(l, n.id, 5, 0, 0) != 0 || exit_of(p) != 0) return 9;
    close(pi[1]);
    /* Both arrive, then the end: no reference is left over. */
    if (read(pi[0], b, 1) != 1 || read(pi[0], b + 1, 1) != 1 || b[0] != 'a' || b[1] != 'b') return 10;
    return read(pi[0], b, 1) == 0 ? 0 : 11;
}
/* The target's table is full and it has a POSIX lock on the very file that comes in for one of its numbers: neither matters. */
static char lock_name[] = "/tmp/seccomptest.XXXXXX";
static int t_addfd_full(void) {
    struct flock lk = { .l_type = F_WRLCK, .l_whence = SEEK_SET };
    struct rlimit rl = { 51, 51 };
    int fd = open(lock_name, O_RDWR), any = dup(chan[1]), more;
    if (fd < 0 || fcntl(fd, F_SETLK, &lk) != 0 || setrlimit(RLIMIT_NOFILE, &rl) != 0) return 1;
    while ((more = dup(any)) >= 0) {}
    if (errno != EMFILE) return 2;
    if (syscall(SYS_getppid) != 50) return 3;
    if (write(50, "x", 1) != 1) return 4;
    return syscall(SYS_getppid) == 5 ? 0 : 5;
}
static int c_notify_addfd_locks(void) {
    int l; struct notif n;
    int f = mkstemp(lock_name);
    if (f < 0) return 1;
    pid_t p = supervised(t_addfd_full, 0, &l);
    if (l < 0 || n_get(l, &n) != 0) return 2;
    struct notif_addfd a = { n.id, 3 /*SETFD | SEND*/, f, 50, 0 };
    int r = ioctl(l, N_ADDFD, &a);
    if (r != 50 || n_get(l, &n) != 0) { unlink(lock_name); return 3; }
    struct flock lk = { .l_type = F_WRLCK, .l_whence = SEEK_SET };
    r = fcntl(f, F_GETLK, &lk);
    unlink(lock_name);
    if (r != 0 || lk.l_type != F_WRLCK || lk.l_pid != p) return 4;
    if (n_answer(l, n.id, 5, 0, 0) != 0) return 5;
    return exit_of(p) == 0 ? 0 : 6;
}

int main(int argc, char **argv) {
    self = argv[0];
    if (argc > 1 && !strcmp(argv[1], "exec-child"))
        return PPID_IS(EACCES) ? 0 : 1;
    long r = prctl(PR_GET_SECCOMP, 0, 0, 0, 0);
    if (r == 0) pass("get_seccomp_disabled"); else fail("get_seccomp_disabled", "ret %ld errno %d", r, errno);
    errno = 0;
    expect_errno("seccomp_bad_op", syscall(SYS_seccomp, 0xdead, 0, 0), EINVAL);

    exit0("errno", c_errno);
    exit0("errno_capped_4095", c_errno_cap);
    exit0("errno_zero_returns_zero", c_errno_zero);
    killed("kill_thread_sigsys", c_kill_thread, SIGSYS);
    killed("kill_process_sigsys", c_kill_process, SIGSYS);
    exit0("log_allows", c_log);
    exit0("trace_without_tracer_enosys", c_trace);
    exit0("stack_errno_then_allow", c_stack_errno_then_allow);
    killed("stack_kill_beats_errno", c_stack_errno_then_kill, SIGSYS);
    exit0("inherit_fork", c_inherit_fork);
    exit0("inherit_execve", c_exec);
    exit0("inherit_exec_from_nonmain_thread", c_exec_from_thread);
    {
        int st = run(c_nnp_eacces);
        if (WIFEXITED(st) && WEXITSTATUS(st) == 77) { printf("no_new_privs_eacces: SKIP (cannot drop root)\n"); nskip++; }
        else if (WIFEXITED(st) && WEXITSTATUS(st) == 0) pass("no_new_privs_eacces");
        else fail("no_new_privs_eacces", "status 0x%x", st);
    }
    exit0("verifier_rejects", c_verifier);
    exit0("strict_allows_rw_exit", c_strict_ok);
    killed("strict_kills_other_syscall", c_strict_kill, SIGKILL);
    killed("strict_kills_exit_group", c_strict_exit_group, SIGKILL);
    exit0("action_avail", c_action_avail);
    exit0("trap_sigsys_siginfo_and_emulation", c_trap);
    exit0("trap_nodefer_repeat", c_trap_renter);
    killed("trap_blocked_sigsys_fatal", c_trap_blocked, SIGSYS);
    killed("trap_sig_dfl_fatal", c_trap_default, SIGSYS);
    killed("trap_sig_ign_fatal", c_trap_ignored, SIGSYS);
    exit0("kill_thread_only_that_thread", c_kill_thread_mt);

    exit0("tsync_reaches_running_and_blocked_threads", c_tsync_threads);
    exit0("tsync_divergent_thread_returns_tid", c_tsync_diverge);
    exit0("tsync_esrch_variant", c_tsync_esrch);
    exit0("tsync_propagates_no_new_privs", c_tsync_nnp);
    exit0("tsync_esrch_without_tsync", c_esrch_alone);
    exit0("max_len_filter_threads_tsync", c_big_filter);
    exit0("full_chain", c_full_chain);
    exit0("proc_status_seccomp", c_proc_status);
    exit0("proc_status_strict", c_proc_strict);

    exit0("notify_value_and_hangup", c_notify_value);
    exit0("notify_error", c_notify_error);
    exit0("notify_continue", c_notify_continue);
    exit0("notify_arguments", c_notify_arguments);
    exit0("notify_listener_closed", c_notify_closed);
    exit0("notify_target_killed", c_notify_target_killed);
    exit0("notify_signals", c_notify_signal);
    exit0("notify_addfd", c_notify_addfd);
    exit0("notify_addfd_keeps_locks", c_notify_addfd_locks);

    printf("seccomptest: %d passed, %d failed, %d skipped\n", npass, nfail, nskip);
    return nfail;
}
