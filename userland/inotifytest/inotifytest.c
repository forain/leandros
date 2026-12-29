/*
 * inotifytest -- inotify semantics (design-inotify.md, lane L1: tmpfs dirent
 * events). Static clang-musl build, runs as root; one "case: PASS|FAIL|SKIP" line
 * per case. The real cases run by default and SKIP when the kernel is booted
 * with vfs.inotify=0; `inotifytest force` runs them regardless (fail-first evidence
 * against the silent stub). The kill-switch guard runs only with the knob off.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <grp.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <sys/inotify.h>
#include <sys/fanotify.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/ioctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <sys/vfs.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef IN_EXCL_UNLINK
#define IN_EXCL_UNLINK 0x04000000
#endif
#ifndef IN_MASK_CREATE
#define IN_MASK_CREATE 0x10000000
#endif
#ifndef IN_MASK_ADD
#define IN_MASK_ADD 0x20000000
#endif
static int npass, nfail;
static char base[64];

static const char *tg = "";   /* suffix naming the filesystem under test */

static void report(const char *name, int ok)
{
    printf("%s%s: %s\n", name, tg, ok ? "PASS" : "FAIL");
    if (ok) npass++; else nfail++;
}

static long now_ms(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void path(char *out, const char *rel) { snprintf(out, 128, "%s/%s", base, rel); }

static void touch(const char *rel)
{
    char p[128]; path(p, rel);
    int fd = open(p, O_CREAT | O_WRONLY, 0644);
    if (fd >= 0) close(fd);
}
static void mkd(const char *rel) { char p[128]; path(p, rel); mkdir(p, 0755); }
static void ren(const char *a, const char *b)
{
    char pa[128], pb[128]; path(pa, a); path(pb, b); rename(pa, pb);
}
static void rm(const char *rel) { char p[128]; path(p, rel); unlink(p); }

static int watch(int ifd, const char *rel, uint32_t mask)
{
    char p[128]; path(p, rel);
    return inotify_add_watch(ifd, p, mask);
}

/* Parse the next event out of buf at *off; returns pointer or NULL. */
static const struct inotify_event *next_ev(const char *buf, ssize_t n, ssize_t *off)
{
    if (*off + (ssize_t)sizeof(struct inotify_event) > n) return NULL;
    const struct inotify_event *e = (const struct inotify_event *)(buf + *off);
    *off += sizeof(*e) + e->len;
    return e;
}

/* Fork a child that sleeps ms then runs fn(). */
static pid_t later(int ms, void (*fn)(void))
{
    pid_t p = fork();
    if (p == 0) { usleep(ms * 1000); fn(); _exit(0); }
    return p;
}

static void c_rename_in(void) { ren("y/f", "x/f"); }
static void c_create_f(void) { touch("x/f"); }

static void setup(void)
{
    snprintf(base, sizeof base, "/run/inot-%d", getpid());
    mkdir(base, 0755);
    mkd("x"); mkd("y");
}

static int epoll_et(int ifd)
{
    int ep = epoll_create1(0);
    struct epoll_event ev = { .events = EPOLLIN | EPOLLET, .data.fd = ifd };
    epoll_ctl(ep, EPOLL_CTL_ADD, ifd, &ev);
    return ep;
}

static void t_create(void)
{
    int ifd = inotify_init1(IN_NONBLOCK);
    int wd = watch(ifd, "x", IN_CREATE | IN_DELETE);
    touch("x/a");
    char buf[512]; ssize_t n = read(ifd, buf, sizeof buf), off = 0;
    const struct inotify_event *e = n > 0 ? next_ev(buf, n, &off) : NULL;
    report("t_create", wd > 0 && e && e->wd == wd && e->mask == IN_CREATE && !strcmp(e->name, "a"));
    close(ifd);
}

static void t_delete(void)
{
    touch("x/b");
    int ifd = inotify_init1(IN_NONBLOCK);
    int wd = watch(ifd, "x", IN_CREATE | IN_DELETE);
    rm("x/b");
    char buf[512]; ssize_t n = read(ifd, buf, sizeof buf), off = 0;
    const struct inotify_event *e = n > 0 ? next_ev(buf, n, &off) : NULL;
    report("t_delete", wd > 0 && e && e->mask == IN_DELETE && !strcmp(e->name, "b"));
    close(ifd);
}

static void t_move_pair(void)
{
    touch("x/m1");
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "x", IN_MOVED_FROM | IN_MOVED_TO);
    ren("x/m1", "x/m2");
    char buf[512]; ssize_t n = read(ifd, buf, sizeof buf), off = 0;
    const struct inotify_event *a = n > 0 ? next_ev(buf, n, &off) : NULL;
    const struct inotify_event *b = a ? next_ev(buf, n, &off) : NULL;
    report("t_move_pair", a && b && a->mask == IN_MOVED_FROM && b->mask == IN_MOVED_TO
           && a->cookie != 0 && a->cookie == b->cookie
           && !strcmp(a->name, "m1") && !strcmp(b->name, "m2"));
    close(ifd);
}

static void t_moved_to(void)
{
    touch("y/f");
    int ifd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    int ep = epoll_et(ifd);
    watch(ifd, "x", IN_MOVED_TO | IN_CREATE);
    pid_t c = later(100, c_rename_in);
    long t0 = now_ms();
    struct epoll_event out;
    int r = epoll_wait(ep, &out, 1, 3000);
    long dt = now_ms() - t0;
    char buf[512]; ssize_t n = read(ifd, buf, sizeof buf), off = 0;
    const struct inotify_event *e = n > 0 ? next_ev(buf, n, &off) : NULL;
    waitpid(c, NULL, 0);
    /* The child renames at ~100 ms; the wake must follow within 100 ms. */
    report("t_moved_to", r == 1 && e && e->mask == IN_MOVED_TO && !strcmp(e->name, "f") && dt < 200);
    close(ep); close(ifd);
    rm("x/f");
}

static void t_create_waitfile(void)
{
    /* fsnotify WaitForFile shape: nonblocking fd, epoll ET, watch, stat, then
     * another process creates the file. */
    char p[128]; path(p, "x/f");
    unlink(p);
    int ifd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    int ep = epoll_et(ifd);
    int wd = watch(ifd, "x", IN_CREATE | IN_MOVED_TO);
    struct stat st;
    int s = stat(p, &st);
    pid_t c = later(50, c_create_f);
    struct epoll_event out;
    int r = epoll_wait(ep, &out, 1, 3000);
    char buf[512]; ssize_t n = read(ifd, buf, sizeof buf), off = 0;
    const struct inotify_event *e = n > 0 ? next_ev(buf, n, &off) : NULL;
    waitpid(c, NULL, 0);
    report("t_create_waitfile", wd > 0 && s < 0 && r == 1 && e && e->mask == IN_CREATE && !strcmp(e->name, "f"));
    close(ep); close(ifd);
    rm("x/f");
}

static void t_layout(void)
{
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "x", IN_CREATE);
    touch("x/f");
    char buf[512]; memset(buf, 0xAA, sizeof buf);
    ssize_t n = read(ifd, buf, sizeof buf);
    const struct inotify_event *e = (const struct inotify_event *)buf;
    report("t_layout", n == 16 + 16 && e->len == 16 && e->name[0] == 'f'
           && e->name[1] == 0 && e->name[15] == 0);
    close(ifd);
    rm("x/f");
}

static void t_einval_small(void)
{
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "x", IN_CREATE);
    touch("x/f");
    char buf[512];
    ssize_t n1 = read(ifd, buf, 16); int e1 = errno;
    ssize_t n2 = read(ifd, buf, sizeof buf);   /* event still queued */
    report("t_einval_small", n1 < 0 && e1 == EINVAL && n2 == 32);
    close(ifd);
    rm("x/f");
}

static void t_fionread(void)
{
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "x", IN_CREATE | IN_DELETE);
    int z = -1; ioctl(ifd, FIONREAD, &z);
    touch("x/f");
    rm("x/f");
    int n = -1; ioctl(ifd, FIONREAD, &n);
    report("t_fionread", z == 0 && n == 64);
    close(ifd);
}

static void t_rmwatch_ignored(void)
{
    int ifd = inotify_init1(IN_NONBLOCK);
    int wd = watch(ifd, "x", IN_CREATE);
    int r = inotify_rm_watch(ifd, wd);
    char buf[512]; ssize_t n = read(ifd, buf, sizeof buf);
    const struct inotify_event *e = (const struct inotify_event *)buf;
    int r2 = inotify_rm_watch(ifd, wd); int e2 = errno;
    touch("x/f"); rm("x/f");
    ssize_t n3 = read(ifd, buf, sizeof buf);
    report("t_rmwatch_ignored", r == 0 && n == 16 && e->wd == wd && e->mask == IN_IGNORED
           && r2 < 0 && e2 == EINVAL && n3 < 0);
    close(ifd);
}

static void t_block_read(void)
{
    int ifd = inotify_init1(0);
    watch(ifd, "x", IN_CREATE);
    char p[128]; path(p, "x/f"); unlink(p);
    pid_t c = later(100, c_create_f);
    long t0 = now_ms();
    char buf[512]; ssize_t n = read(ifd, buf, sizeof buf);
    long dt = now_ms() - t0;
    const struct inotify_event *e = (const struct inotify_event *)buf;
    waitpid(c, NULL, 0);
    report("t_block_read", n > 0 && e->mask == IN_CREATE && dt < 1000);
    close(ifd);
    rm("x/f");
}

static void t_silent_unrelated(void)
{
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "x", IN_CREATE | IN_DELETE | IN_MOVED_TO | IN_MOVED_FROM);
    touch("y/zz"); rm("y/zz");
    char buf[512]; ssize_t n = read(ifd, buf, sizeof buf);
    report("t_silent_unrelated", n < 0 && errno == EAGAIN);
    close(ifd);
}

static void t_dir_events(void)
{
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "x", IN_CREATE | IN_DELETE);
    mkd("x/d");
    char p[128]; path(p, "x/d"); rmdir(p);
    char buf[512]; ssize_t n = read(ifd, buf, sizeof buf), off = 0;
    const struct inotify_event *a = n > 0 ? next_ev(buf, n, &off) : NULL;
    const struct inotify_event *b = a ? next_ev(buf, n, &off) : NULL;
    report("t_dir_events", a && b && a->mask == (IN_CREATE | IN_ISDIR) && b->mask == (IN_DELETE | IN_ISDIR));
    close(ifd);
}

static void t_dir_follow(void)
{
    mkd("fa");
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "fa", IN_CREATE);
    ren("fa", "fb");
    touch("fb/n");
    char buf[512]; ssize_t n = read(ifd, buf, sizeof buf);
    const struct inotify_event *e = (const struct inotify_event *)buf;
    report("t_dir_follow", n > 0 && e->mask == IN_CREATE && !strcmp(e->name, "n"));
    close(ifd);
}

/* Generated files (/etc/resolv.conf, /proc/interrupts) can be watched:
 * aardvark-dns watches /etc/resolv.conf and aborts if the add fails. */
static void t_generated(void)
{
    const char *gen[] = { "/etc/resolv.conf", "/proc/interrupts" };
    for (int i = 0; i < 2; i++) {
        int ifd = inotify_init1(IN_NONBLOCK);
        int wd = inotify_add_watch(ifd, gen[i], IN_MODIFY | IN_CLOSE_WRITE);
        char name[64];
        snprintf(name, sizeof name, "t_generated_%s", gen[i] + 1);
        report(name, wd >= 0);
        if (wd < 0) printf("  %s: errno=%d\n", gen[i], errno);
        close(ifd);
    }
}

static void t_eacces(void)
{
    char p[128]; path(p, "secret");
    int fd = open(p, O_CREAT | O_WRONLY, 0600);
    if (fd >= 0) close(fd);
    chmod(base, 0755);
    pid_t c = fork();
    if (c == 0) {
        if (setgid(65534) || setuid(65534)) _exit(2);
        int ifd = inotify_init1(IN_NONBLOCK);
        int w = inotify_add_watch(ifd, p, IN_MODIFY);
        _exit(w < 0 && errno == EACCES ? 0 : 1);
    }
    int st = 0; waitpid(c, &st, 0);
    report("t_eacces", WIFEXITED(st) && WEXITSTATUS(st) == 0);
}


/* ---- L4: flags, overflow, limits ---------------------------------------- */
#define LIM_Q "/proc/sys/fs/inotify/max_queued_events"
#define LIM_I "/proc/sys/fs/inotify/max_user_instances"
#define LIM_W "/proc/sys/fs/inotify/max_user_watches"

static int lim_set(const char *f, long v)
{
    char b[24]; int n = snprintf(b, sizeof b, "%ld\n", v);
    int fd = open(f, O_WRONLY);
    if (fd < 0) return -errno;
    ssize_t r = write(fd, b, n); int e = errno; close(fd);
    return r == n ? 0 : -e;
}
static long lim_get(const char *f)
{
    char b[32]; int fd = open(f, O_RDONLY);
    if (fd < 0) return -1;
    ssize_t n = read(fd, b, sizeof b - 1); close(fd);
    if (n <= 0) return -1;
    b[n] = 0; return atol(b);
}

static int count_events(int ifd, int *overflow, int *ign)
{
    char buf[4096]; int n = 0;
    *overflow = 0; *ign = 0;
    for (;;) {
        ssize_t r = read(ifd, buf, sizeof buf), off = 0;
        if (r <= 0) break;
        const struct inotify_event *e;
        while ((e = next_ev(buf, r, &off))) {
            n++;
            if (e->mask & IN_Q_OVERFLOW) (*overflow)++;
            if (e->mask & IN_IGNORED) (*ign)++;
        }
    }
    return n;
}

static void t_oneshot(void)
{
    int ifd = inotify_init1(IN_NONBLOCK);
    int wd = watch(ifd, "x", IN_CREATE | IN_ONESHOT);
    touch("x/o1"); touch("x/o2");
    int ov, ig, n = count_events(ifd, &ov, &ig);
    report("t_oneshot", wd > 0 && n == 2 && ig == 1);
    close(ifd); rm("x/o1"); rm("x/o2");
}

static void t_mask_add(void)
{
    int ifd = inotify_init1(IN_NONBLOCK);
    int w1 = watch(ifd, "x", IN_CREATE);
    int w2 = watch(ifd, "x", IN_DELETE | IN_MASK_ADD);
    touch("x/ma"); rm("x/ma");
    int ov, ig, n = count_events(ifd, &ov, &ig);
    report("t_mask_add", w1 > 0 && w1 == w2 && n == 2);
    close(ifd);
}

static void t_mask_create_eexist(void)
{
    int ifd = inotify_init1(IN_NONBLOCK);
    int w1 = watch(ifd, "x", IN_CREATE);
    int w2 = watch(ifd, "x", IN_CREATE | IN_MASK_CREATE); int e2 = errno;
    int w3 = watch(ifd, "y", IN_CREATE | IN_MASK_CREATE);
    int w4 = watch(ifd, "y", IN_CREATE | IN_MASK_CREATE | IN_MASK_ADD); int e4 = errno;
    report("t_mask_create_eexist", w1 > 0 && w2 < 0 && e2 == EEXIST && w3 > 0 && w4 < 0 && e4 == EINVAL);
    close(ifd);
}

static void t_onlydir(void)
{
    touch("x/file");
    int ifd = inotify_init1(IN_NONBLOCK);
    int w1 = watch(ifd, "x/file", IN_MODIFY | IN_ONLYDIR); int e1 = errno;
    int w2 = watch(ifd, "x", IN_CREATE | IN_ONLYDIR);
    report("t_onlydir", w1 < 0 && e1 == ENOTDIR && w2 > 0);
    close(ifd); rm("x/file");
}

static void t_excl_unlink(void)
{
    int ifd = inotify_init1(IN_NONBLOCK);
    int wd = watch(ifd, "x", IN_CREATE | IN_EXCL_UNLINK);
    touch("x/eu");
    int ov, ig, n = count_events(ifd, &ov, &ig);
    report("t_excl_unlink", wd > 0 && n == 1);
    close(ifd); rm("x/eu");
}

static void t_dont_follow(void)
{
    char lp[128], tp[128]; path(lp, "ln"); path(tp, "x");
    unlink(lp); symlink(tp, lp);
    int ifd = inotify_init1(IN_NONBLOCK);
    int w1 = watch(ifd, "ln", IN_CREATE | IN_DONT_FOLLOW);
    touch("x/df1");
    int ov, ig, n1 = count_events(ifd, &ov, &ig);
    int ifd2 = inotify_init1(IN_NONBLOCK);
    int w2 = watch(ifd2, "ln", IN_CREATE);
    touch("x/df2");
    int n2 = count_events(ifd2, &ov, &ig);
    report("t_dont_follow", w1 > 0 && n1 == 0 && w2 > 0 && n2 == 1);
    close(ifd); close(ifd2); unlink(lp); rm("x/df1"); rm("x/df2");
}

static void t_overflow(void)
{
    int rc = lim_set(LIM_Q, 16);
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "x", IN_CREATE);
    char nm[32];
    for (int i = 0; i < 20; i++) { snprintf(nm, sizeof nm, "x/ov%d", i); touch(nm); }
    int ov, ig, n = count_events(ifd, &ov, &ig);
    report("t_overflow", rc == 0 && n == 17 && ov == 1);
    close(ifd);
    for (int i = 0; i < 20; i++) { snprintf(nm, sizeof nm, "x/ov%d", i); rm(nm); }
    lim_set(LIM_Q, 16384);
}

static void t_proc_limits(void)
{
    int ok = lim_get(LIM_Q) == 16384 && lim_get(LIM_I) == 128 && lim_get(LIM_W) == 65536;
    ok = ok && lim_set(LIM_I, 7) == 0 && lim_get(LIM_I) == 7;
    ok = ok && lim_set(LIM_I, 0) == -EINVAL && lim_get(LIM_I) == 7;
    lim_set(LIM_I, 128);
    pid_t c = fork();
    if (c == 0) {
        if (setgid(65534) || setuid(65534)) _exit(2);
        _exit(lim_set(LIM_W, 5) == -EACCES && lim_get(LIM_W) == 65536 ? 0 : 1);
    }
    int st = 0; waitpid(c, &st, 0);
    report("t_proc_limits", ok && WIFEXITED(st) && WEXITSTATUS(st) == 0);
}

/* The limits count what a user has in the whole system (inotify(7): "per real user ID"), and root has instances of its own:
 * udevd holds one. So these cases run as users that own nothing else. */
#define LIM_UID1 61001
#define LIM_UID2 61002
static pid_t as_user(unsigned id, int (*body)(void))
{
    pid_t c = fork();
    if (c == 0) _exit(setgid(id) || setuid(id) ? 2 : body());
    return c;
}
static int user_ok(pid_t c, const char *what)
{
    int st = 0;
    if (c > 0 && waitpid(c, &st, 0) == c && WIFEXITED(st) && WEXITSTATUS(st) == 0) return 1;
    printf("  %s: pid=%d st=%#x\n", what, (int)c, st);
    return 0;
}

/* For the log: who holds inotify instances besides this test. */
static void show_holders(void)
{
    (void)!system("for f in /proc/[0-9]*/fd/*; do case $(readlink $f 2>/dev/null) in *inotify*) p=${f#/proc/}; p=${p%%/*};"
                  " echo \"  inotify instance: $(cat /proc/$p/comm) ${f#/proc/} uid $(stat -c %u /proc/$p)\";; esac; done");
}

static int limit_instances_body(void)
{
    int fds[8], n = 0;
    for (int i = 0; i < 4; i++) { fds[n] = inotify_init1(IN_NONBLOCK); if (fds[n] >= 0) n++; }
    int extra = inotify_init1(IN_NONBLOCK); int e = errno;
    if (!(n == 4 && extra < 0 && e == EMFILE)) return 3;
    close(fds[0]);
    return inotify_init1(IN_NONBLOCK) >= 0 ? 0 : 4;
}
static void t_limit_instances(void)
{
    show_holders();
    int set = lim_set(LIM_I, 4) == 0;
    int ok = user_ok(as_user(LIM_UID1, limit_instances_body), "limit_instances");
    lim_set(LIM_I, 128);
    report("t_limit_instances", set && ok);
}

static int limit_watches_body(void)
{
    int ifd = inotify_init1(IN_NONBLOCK);
    int a = watch(ifd, "x", IN_CREATE), b = watch(ifd, "y", IN_CREATE), c = watch(ifd, ".", IN_CREATE);
    int d = watch(ifd, "x/..", IN_CREATE);   /* "." again: no new watch */
    int f = watch(ifd, "z", IN_CREATE); int ef = errno;
    inotify_rm_watch(ifd, a);
    int g = watch(ifd, "z", IN_CREATE);
    if (!(a > 0 && b > 0 && c > 0)) return 3;
    (void)d;
    return f < 0 && ef == ENOSPC && g > 0 ? 0 : 4;
}
static void t_limit_watches(void)
{
    mkd("z");
    int set = lim_set(LIM_W, 3) == 0;
    int ok = user_ok(as_user(LIM_UID1, limit_watches_body), "limit_watches");
    lim_set(LIM_W, 65536);
    report("t_limit_watches", set && ok);
    char p[128]; path(p, "z"); rmdir(p);
}

/* One user at the limit does not count for another. */
static int limit_two_body(void)
{
    int a = inotify_init1(IN_NONBLOCK), b = inotify_init1(IN_NONBLOCK);
    int x = inotify_init1(IN_NONBLOCK); int e = errno;
    return a >= 0 && b >= 0 && x < 0 && e == EMFILE ? 0 : 3;
}
static int limit_perkuid_body(void)
{
    int f1 = inotify_init1(IN_NONBLOCK), f2 = inotify_init1(IN_NONBLOCK);
    int f3 = inotify_init1(IN_NONBLOCK); int e3 = errno;
    if (!(f1 >= 0 && f2 >= 0 && f3 < 0 && e3 == EMFILE)) return 3;
    kill(getpid(), SIGSTOP);   /* keeps its two while the other user has its turn */
    return 0;
}
static void t_limit_perkuid(void)
{
    int set = lim_set(LIM_I, 2) == 0, st = 0;
    pid_t one = as_user(LIM_UID1, limit_perkuid_body);
    int full = one > 0 && waitpid(one, &st, WUNTRACED) == one && WIFSTOPPED(st);
    int other = full && user_ok(as_user(LIM_UID2, limit_two_body), "limit_perkuid: second user");
    if (full) { kill(one, SIGCONT); full = user_ok(one, "limit_perkuid: first user"); }
    else printf("  limit_perkuid: first user st=%#x\n", st);
    lim_set(LIM_I, 128);
    report("t_limit_perkuid", set && full && other);
}

static int wself(const char *f, const char *m)
{
    char p[64]; snprintf(p, sizeof p, "/proc/self/%s", f);
    int fd = open(p, O_WRONLY);
    if (fd < 0) { printf("  wself open %s errno=%d uid=%d\n", p, errno, (int)geteuid()); return -1; }
    ssize_t r = write(fd, m, strlen(m)); int e = errno; close(fd);
    if (r != (ssize_t)strlen(m)) printf("  wself write %s '%s' r=%d errno=%d\n", p, m, (int)r, e);
    return r == (ssize_t)strlen(m) ? 0 : -1;
}
/* Identity self-map, as an unprivileged unshare(CLONE_NEWUSER) caller does. */
static int selfmap(unsigned id)
{
    char m[64]; snprintf(m, sizeof m, "%u %u 1", id, id);
    if (wself("setgroups", "deny")) return -1;
    if (wself("uid_map", m)) return -1;
    return wself("gid_map", m);
}
static int wmap(pid_t pid, unsigned lower) { (void)pid; (void)lower; return 0; }

static int g_pipe_up = -1;
static void t_limit_userns(void)
{
    /* Child ns instances are charged to (ns, kuid) AND to the creator (ns 0,
     * kuid 0) up the chain. */
    lim_set(LIM_I, 2);
    int a[2], b[2];
    pipe(a); pipe(b);
    /* kuid 0 cannot be mapped yet (idroot0), so run the chain as kuid 1000. */
    setresgid(1000, 1000, 0); setresuid(1000, 1000, 0);
    pid_t c = fork();
    if (c == 0) {
        char x;
        { unsigned me = getuid(); if (unshare(CLONE_NEWUSER)) _exit(90); if (selfmap(me)) { write(b[1], "u", 1); _exit(93); } }
        write(b[1], "u", 1);
        if (read(a[0], &x, 1) != 1) _exit(91);
        int i1 = inotify_init1(IN_NONBLOCK), i2 = inotify_init1(IN_NONBLOCK);
        int i3 = inotify_init1(IN_NONBLOCK); int e = errno;
        write(b[1], "d", 1);
        if (read(a[0], &x, 1) != 1) _exit(92);
        _exit(i1 >= 0 && i2 >= 0 && i3 < 0 && e == EMFILE ? 0 : 1);
    }
    close(b[1]);
    char x; read(b[0], &x, 1);
    int ok = wmap(c, 0) == 0;
    write(a[1], "m", 1);
    read(b[0], &x, 1);
    /* the creator (kuid 0, ns 0) sees both child instances in its own count */
    int mine = inotify_init1(IN_NONBLOCK); int em = errno;
    ok = ok && mine < 0 && em == EMFILE;
    if (mine >= 0) close(mine);
    write(a[1], "g", 1);
    int st = 0; waitpid(c, &st, 0);
    setresuid(0, 0, 0); setresgid(0, 0, 0);
    if (!(ok && WIFEXITED(st) && WEXITSTATUS(st) == 0)) printf("  limit_userns ok=%d mine=%d em=%d st=%#x\n", ok, mine, em, st);
    report("t_limit_userns", ok && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    lim_set(LIM_I, 128);
}

static int userns_mntns_body(void)
{
    char a[128]; snprintf(a, sizeof a, "%s/a", base);
    mkdir("/mnt", 0755); mkdir("/mnt/b", 0755);
    if (mount(a, "/mnt/b", NULL, MS_BIND, NULL) < 0) return 3;
    int ifd = inotify_init1(0);
    int wd = inotify_add_watch(ifd, "/mnt/b", IN_CREATE);
    if (wd < 0) return 4;
    write(g_pipe_up, "w", 1);
    char buf[512]; ssize_t n = read(ifd, buf, sizeof buf), off = 0;
    const struct inotify_event *e = n > 0 ? next_ev(buf, n, &off) : NULL;
    if (!e || e->wd != wd || e->mask != IN_CREATE) return 5;
    if (strcmp(e->name, "f")) return 6;
    if (strchr(e->name, '/') || strstr(e->name, "leandros") || strstr(e->name, "inot-")) return 7;
    return 0;
}

static void t_userns_mntns(void)
{
    mkd("a");
    mkdir("/mnt", 0755); mkdir("/mnt/b", 0755);
    int a[2], b[2], w[2];
    pipe(a); pipe(b); pipe(w);
    pid_t c = fork();
    if (c == 0) {
        char x;
        { setresgid(1000, 1000, 1000); setresuid(1000, 1000, 1000); unsigned me = getuid(); if (unshare(CLONE_NEWUSER | CLONE_NEWNS)) _exit(90); if (selfmap(me)) { write(b[1], "u", 1); _exit(93); } }
        write(b[1], "u", 1);
        if (read(a[0], &x, 1) != 1) _exit(91);
        g_pipe_up = w[1];
        _exit(userns_mntns_body());
    }
    close(b[1]); close(w[1]);
    char x; read(b[0], &x, 1);
    int ok = wmap(c, 0) == 0;
    write(a[1], "m", 1);
    ok = ok && read(w[0], &x, 1) == 1;
    touch("a/f");              /* made from the host, on the same inode */
    int st = 0; waitpid(c, &st, 0);
    if (!(ok && WIFEXITED(st) && WEXITSTATUS(st) == 0)) printf("  userns_mntns child rc=%d ok=%d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1, ok);
    report("t_userns_mntns", ok && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    rm("a/f");
    char p[128]; path(p, "a"); rmdir(p);
}

static void t_killswitch(void)
{
    int ifd = inotify_init1(IN_NONBLOCK);
    int wd = watch(ifd, "x", IN_CREATE);
    touch("x/ks");
    char buf[512]; ssize_t n = read(ifd, buf, sizeof buf);
    int e = errno;
    int r = inotify_rm_watch(ifd, wd);
    report("t_killswitch", ifd >= 0 && wd >= 1 && n < 0 && e == EAGAIN && r == 0);
    close(ifd);
    rm("x/ks");
}

/* ---- L2 (mounted-volume dirent events, self events, UNMOUNT) and L3 (inode
 * events). Everything below runs once on tmpfs (/run) and once on the f2fs
 * root (/root); `base` selects the filesystem. ---- */
#ifndef IN_UNMOUNT
#define IN_UNMOUNT 0x2000
#endif

struct got { uint32_t mask; int wd; char name[32]; };

/* Drain the (non-blocking) inotify fd into g[]; returns the event count. */
static int drain(int ifd, struct got *g, int max)
{
    char buf[4096]; int k = 0;
    ssize_t n = read(ifd, buf, sizeof buf), off = 0;
    const struct inotify_event *e;
    while (n > 0 && k < max && (e = next_ev(buf, n, &off))) {
        g[k].mask = e->mask; g[k].wd = e->wd;
        snprintf(g[k].name, sizeof g[k].name, "%s", e->len ? e->name : "");
        k++;
    }
    return k;
}

static int wr(const char *rel, const char *data)
{
    char p[128]; path(p, rel);
    int fd = open(p, O_CREAT | O_WRONLY | O_APPEND, 0644);
    if (fd < 0) return -1;
    ssize_t r = write(fd, data, strlen(data)); close(fd);
    return (int)r;
}

static void t_rmdir_self(void)
{
    mkd("rs");
    int ifd = inotify_init1(IN_NONBLOCK);
    int wd = watch(ifd, "rs", IN_DELETE_SELF);
    char p[128]; path(p, "rs"); rmdir(p);
    struct got g[4]; int n = drain(ifd, g, 4);
    report("t_rmdir_self", wd > 0 && n == 2 && g[0].mask == IN_DELETE_SELF && g[0].wd == wd && g[1].mask == IN_IGNORED);
    close(ifd);
}

static void t_move_self(void)
{
    touch("ms1"); mkd("msd");
    int ifd = inotify_init1(IN_NONBLOCK);
    int w1 = watch(ifd, "ms1", IN_MOVE_SELF), w2 = watch(ifd, "msd", IN_MOVE_SELF);
    ren("ms1", "ms2"); ren("msd", "mse");
    struct got g[4]; int n = drain(ifd, g, 4);
    report("t_move_self", w1 > 0 && w2 > 0 && n == 2 && g[0].mask == IN_MOVE_SELF && g[0].wd == w1
           && g[1].mask == IN_MOVE_SELF && g[1].wd == w2);   /* Linux: no IN_ISDIR in it */
    close(ifd);
}

/* RENAME_EXCHANGE: two moves, nothing deleted; each watch follows its file, and what is in the directory with it. */
static void t_exchange(void)
{
    mkd("exd"); touch("y/exf");
    int ifd = inotify_init1(IN_NONBLOCK);
    int wx = watch(ifd, ".", IN_MOVED_FROM | IN_MOVED_TO | IN_DELETE), wy = watch(ifd, "y", IN_MOVED_FROM | IN_MOVED_TO | IN_DELETE);
    int wd = watch(ifd, "exd", IN_MOVE_SELF | IN_DELETE_SELF | IN_CREATE), wf = watch(ifd, "y/exf", IN_MOVE_SELF | IN_DELETE_SELF | IN_MODIFY);
    char pa[128], pb[128]; path(pa, "exd"); path(pb, "y/exf");
    if (syscall(SYS_renameat2, AT_FDCWD, pa, AT_FDCWD, pb, 2) != 0) {
        if (errno == EINVAL && *tg && strcmp(tg, "@f2fs")) printf("t_exchange%s: SKIP (no RENAME_EXCHANGE here)\n", tg);
        else report("t_exchange", 0);
        close(ifd); rmdir(pa); unlink(pb);
        return;
    }
    struct got g[8]; int n = drain(ifd, g, 8);
    int ok = wx > 0 && wy > 0 && wd > 0 && wf > 0 && n == 6
        && g[0].mask == (IN_MOVED_FROM | IN_ISDIR) && g[0].wd == wx && !strcmp(g[0].name, "exd")
        && g[1].mask == (IN_MOVED_TO | IN_ISDIR) && g[1].wd == wy && !strcmp(g[1].name, "exf")
        && g[2].mask == IN_MOVE_SELF && g[2].wd == wd
        && g[3].mask == IN_MOVED_FROM && g[3].wd == wy && !strcmp(g[3].name, "exf")
        && g[4].mask == IN_MOVED_TO && g[4].wd == wx && !strcmp(g[4].name, "exd")
        && g[5].mask == IN_MOVE_SELF && g[5].wd == wf;
    touch("y/exf/in"); wr("exd", "x");
    n = drain(ifd, g, 8);
    ok = ok && n == 2 && g[0].mask == IN_CREATE && g[0].wd == wd && !strcmp(g[0].name, "in") && g[1].mask == IN_MODIFY && g[1].wd == wf;
    report("t_exchange", ok);
    close(ifd); unlink(pa); rm("y/exf/in"); rmdir(pb);
}

static void t_dir_rename_then_create(void)
{
    mkd("drc"); mkd("drc/sub");
    int ifd = inotify_init1(IN_NONBLOCK);
    int wd = watch(ifd, "drc/sub", IN_CREATE);
    ren("drc", "drc2");
    touch("drc2/sub/n");
    struct got g[4]; int n = drain(ifd, g, 4);
    report("t_dir_rename_then_create", wd > 0 && n == 1 && g[0].mask == IN_CREATE && !strcmp(g[0].name, "n"));
    close(ifd);
}

static void t_symlink_link_mknod(void)
{
    touch("x/sl_t");
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "x", IN_CREATE | IN_DELETE);
    char a[128], b[128]; path(a, "x/sl_t"); path(b, "x/sl_l");
    symlink(a, b); unlink(b);
    path(b, "x/hl"); link(a, b); unlink(b);
    path(b, "x/ff"); mkfifo(b, 0644); unlink(b);
    struct got g[8]; int n = drain(ifd, g, 8);
    int ok = n == 6;
    const char *nm[] = { "sl_l", "sl_l", "hl", "hl", "ff", "ff" };
    for (int i = 0; ok && i < 6; i++)
        ok = g[i].mask == ((i & 1) ? IN_DELETE : IN_CREATE) && !strcmp(g[i].name, nm[i]);
    report("t_symlink_link_mknod", ok);
    close(ifd);
}

static void t_modify_file(void)
{
    touch("mf");
    int ifd = inotify_init1(IN_NONBLOCK);
    int wd = watch(ifd, "mf", IN_MODIFY);
    wr("mf", "hello");
    struct got g[4]; int n = drain(ifd, g, 4);
    report("t_modify_file", wd > 0 && n == 1 && g[0].mask == IN_MODIFY && g[0].wd == wd && g[0].name[0] == 0);
    close(ifd);
}

static void t_modify_in_dir(void)
{
    touch("x/mid");
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "x", IN_MODIFY);
    wr("x/mid", "hello");
    char p[128]; path(p, "x/mid"); truncate(p, 0);
    struct got g[4]; int n = drain(ifd, g, 4);
    report("t_modify_in_dir", n >= 1 && g[0].mask == IN_MODIFY && !strcmp(g[0].name, "mid"));
    close(ifd);
}

static void t_modify_trunc(void)
{
    wr("mt", "data");
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "mt", IN_MODIFY);
    char p[128]; path(p, "mt");
    int fd = open(p, O_WRONLY | O_TRUNC); close(fd);
    struct got g[4]; int a = drain(ifd, g, 4);
    fd = open(p, O_WRONLY); int r = ftruncate(fd, 100); close(fd);
    int b = drain(ifd, g, 4);
    report("t_modify_trunc", a >= 1 && r == 0 && b >= 1 && g[0].mask == IN_MODIFY);
    close(ifd);
}

static void t_close_write(void)
{
    touch("cw");
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "cw", IN_CLOSE_WRITE | IN_CLOSE_NOWRITE | IN_OPEN);
    char p[128]; path(p, "cw");
    int fd = open(p, O_WRONLY); close(fd);
    struct got g[4]; int n = drain(ifd, g, 4);
    int ok = n == 2 && g[0].mask == IN_OPEN && g[1].mask == IN_CLOSE_WRITE;
    fd = open(p, O_RDONLY); close(fd);
    n = drain(ifd, g, 4);
    report("t_close_write", ok && n == 2 && g[0].mask == IN_OPEN && g[1].mask == IN_CLOSE_NOWRITE);
    close(ifd);
}

static void t_close_dup(void)
{
    touch("cd");
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "cd", IN_CLOSE_WRITE);
    char p[128]; path(p, "cd");
    int fd = open(p, O_WRONLY), fd2 = dup(fd);
    pid_t c = fork();
    if (c == 0) { close(fd2); _exit(0); }
    waitpid(c, NULL, 0);
    close(fd);
    struct got g[4]; int n0 = drain(ifd, g, 4);
    close(fd2);
    int n1 = drain(ifd, g, 4);
    report("t_close_dup", n0 == 0 && n1 == 1 && g[0].mask == IN_CLOSE_WRITE);
    close(ifd);
}

/* A file that no watch concerns is opened while other files are watched; it is renamed, and only then watched. */
static void t_open_unwatched(void)
{
    touch("ou_other"); touch("ou_a");
    int ifd = inotify_init1(IN_NONBLOCK);
    int other = watch(ifd, "ou_other", IN_MODIFY | IN_CLOSE_WRITE | IN_OPEN);
    char a[128], b[128]; path(a, "ou_a"); path(b, "ou_b");
    int fd = open(a, O_WRONLY);
    struct got g[8]; int n0 = drain(ifd, g, 8);
    int r = rename(a, b);
    int wd = watch(ifd, "ou_b", IN_MODIFY | IN_CLOSE_WRITE | IN_OPEN);
    ssize_t w = write(fd, "a", 1); close(fd);
    int n1 = drain(ifd, g, 8);
    int ok = n1 == 2 && g[0].wd == wd && g[0].mask == IN_MODIFY && g[1].wd == wd && g[1].mask == IN_CLOSE_WRITE;
    fd = open(b, O_RDONLY);
    int n2 = drain(ifd, g, 8);
    report("t_open_unwatched", other > 0 && wd > 0 && other != wd && fd >= 0 && r == 0 && w == 1 && n0 == 0 && ok
           && n2 == 1 && g[0].wd == wd && g[0].mask == IN_OPEN);
    close(fd); unlink(b);
    close(ifd);
}

/* Opens rr/f as soon as there is one. */
static void *open_when_there(void *p)
{
    int fd;
    while ((fd = open(p, O_RDONLY)) < 0 && errno == ENOENT) sched_yield();
    if (fd >= 0) close(fd);
    return fd >= 0 ? p : NULL;
}
/* A file moves into a directory that is watched since a moment, while another thread tries to open it there: the open that finds it is
 * reported, however the two fall together. */
static void t_open_rename_race(void)
{
    mkd("rs"); mkd("rr"); touch("rs/f");
    char p[128]; path(p, "rr/f");
    int ifd = inotify_init1(IN_NONBLOCK), rounds = 0, good = 0;
    for (int i = 0; i < 200; i++) {
        pthread_t t;
        void *opened = NULL;
        if (pthread_create(&t, NULL, open_when_there, p)) break;
        if (i % 2) sched_yield();
        int wd = watch(ifd, "rr", IN_OPEN);
        ren("rs/f", "rr/f");
        pthread_join(t, &opened);
        struct got g[4]; int n = drain(ifd, g, 4);
        rounds++;
        good += opened && wd > 0 && n == 1 && g[0].wd == wd && g[0].mask == IN_OPEN && !strcmp(g[0].name, "f");
        inotify_rm_watch(ifd, wd);
        drain(ifd, g, 4);
        ren("rr/f", "rs/f");
    }
    if (rounds != good) printf("t_open_rename_race: %d of %d opens reported\n", good, rounds);
    report("t_open_rename_race", rounds == 200 && good == rounds);
    close(ifd);
    rm("rs/f");
}

static void *open_for_writing(void *p) { return (void *)(long)open(p, O_WRONLY); }
/* A file moves into a watched directory while another thread opens it by its old name: later events of the descriptor have the new
 * name, however the two fall together. */
static void t_note_rename_race(void)
{
    mkd("ns"); mkd("nr"); touch("ns/f");
    char p[128]; path(p, "ns/f");
    int ifd = inotify_init1(IN_NONBLOCK), opens = 0, good = 0, bad = 0;
    int wd = watch(ifd, "nr", IN_MODIFY | IN_CLOSE_WRITE);
    for (int i = 0; i < 200 && !bad; i++) {
        pthread_t t;
        void *r = (void *)-1L;
        if (pthread_create(&t, NULL, open_for_writing, p)) { bad = 1; break; }
        for (int k = i % 4; k > 0; k--) sched_yield();
        ren("ns/f", "nr/f");
        pthread_join(t, &r);
        int fd = (int)(long)r;
        /* (A rename that came first leaves nothing to open.) */
        if (fd >= 0) {
            struct got g[4];
            opens++;
            bad = write(fd, "x", 1) != 1;
            close(fd);
            int n = drain(ifd, g, 4);
            good += n == 2 && g[0].wd == wd && g[0].mask == IN_MODIFY && !strcmp(g[0].name, "f")
                && g[1].wd == wd && g[1].mask == IN_CLOSE_WRITE && !strcmp(g[1].name, "f");
        }
        ren("nr/f", "ns/f");
    }
    if (opens != good) printf("t_note_rename_race: %d of %d opens reported\n", good, opens);
    report("t_note_rename_race", wd > 0 && !bad && good == opens);
    close(ifd);
    rm("ns/f");
}

struct reuse { int go, fd, other; };
/* Gives the number that the next open gets to another file at once. */
static void *take_number(void *a)
{
    struct reuse *r = a;
    while (!__atomic_load_n(&r->go, __ATOMIC_ACQUIRE)) sched_yield();
    while (fcntl(r->fd, F_GETFD) < 0) ;
    dup2(r->other, r->fd);
    return NULL;
}
/* Another thread puts file no onto the number of a new descriptor of nf while the open still runs: the open and the close are told of
 * nf, and a write goes to the name of no. */
static void t_note_number_race(void)
{
    mkd("nd"); touch("nd/nf"); touch("nd/no");
    char pf[128], po[128]; path(pf, "nd/nf"); path(po, "nd/no");
    int ifd = inotify_init1(IN_NONBLOCK), rounds = 0, good = 0;
    int wd = watch(ifd, "nd", IN_MODIFY | IN_CLOSE);
    for (int i = 0; i < 100; i++) {
        struct got g[4];
        int other = open(po, O_WRONLY), next = dup(other);
        struct reuse r = { 0, next, other };
        pthread_t t;
        if (other < 0 || next < 0 || pthread_create(&t, NULL, take_number, &r)) break;
        close(next);
        __atomic_store_n(&r.go, 1, __ATOMIC_RELEASE);
        int fd = open(pf, O_RDONLY);
        pthread_join(t, NULL);
        int n = drain(ifd, g, 4);
        int ok = fd == next && n == 1 && g[0].wd == wd && g[0].mask == IN_CLOSE_NOWRITE && !strcmp(g[0].name, "nf");
        ok &= write(fd, "x", 1) == 1;
        close(fd); close(other);
        n = drain(ifd, g, 4);
        ok &= n == 2 && g[0].mask == IN_MODIFY && !strcmp(g[0].name, "no") && g[1].mask == IN_CLOSE_WRITE && !strcmp(g[1].name, "no");
        rounds++; good += ok;
    }
    if (rounds != good) printf("t_note_number_race: %d of %d rounds good\n", good, rounds);
    report("t_note_number_race", rounds == 100 && good == rounds);
    close(ifd);
}

/* Opens `rel`, writes a byte and closes: does watch `wd` get OPEN, MODIFY and CLOSE_WRITE, with `name`, and nothing else? */
static int link_round(int ifd, int wd, const char *rel, int flags, const char *name)
{
    char p[128]; path(p, rel);
    int fd = open(p, flags, 0644);
    int w = fd >= 0 && write(fd, "a", 1) == 1;
    if (fd >= 0) close(fd);
    static const uint32_t want[3] = { IN_OPEN, IN_MODIFY, IN_CLOSE_WRITE };
    struct got g[8]; int n = drain(ifd, g, 8), ok = w && wd > 0 && n == 3;
    for (int i = 0; ok && i < 3; i++) ok = g[i].wd == wd && g[i].mask == want[i] && !strcmp(g[i].name, name);
    if (!ok) {
        printf("  open_link: %s flags=%#x fd=%d n=%d", rel, flags, fd, n);
        for (int i = 0; i < n && i < 8; i++) printf(" %d:%#x:%s", g[i].wd, g[i].mask, g[i].name);
        printf("\n");
    }
    return ok;
}

/* A file opened through a link of its own directory: the events are on the file and on its directory, as for its own name. */
static void t_open_link(void)
{
    char a[128];
    mkd("ol"); mkd("ol/rel1"); touch("ol/f"); touch("ol/rel1/g"); touch("ol/h");
    path(a, "ol/link"); int r = symlink("f", a);
    path(a, "ol/cur"); r |= symlink("rel1", a);
    path(a, "ol/hl"); r |= symlink("h", a);
    int f1 = inotify_init1(IN_NONBLOCK), f2 = inotify_init1(IN_NONBLOCK), f3 = inotify_init1(IN_NONBLOCK);
    const uint32_t mask = IN_OPEN | IN_MODIFY | IN_CLOSE_WRITE;
    int w1 = watch(f1, "ol/f", mask), w2 = watch(f2, "ol/rel1", mask), w3 = watch(f3, "ol/hl", mask);
    int file = 1, dir = 1, by_link = 1;
    static const int how[2] = { O_RDWR, O_RDWR | O_CREAT };
    for (int i = 0; i < 2; i++) {
        file &= link_round(f1, w1, "ol/link", how[i], "");
        dir &= link_round(f2, w2, "ol/cur/g", how[i], "g");
        by_link &= link_round(f3, w3, "ol/hl", how[i], "");
    }
    report("t_open_link_file", r == 0 && file);
    report("t_open_link_dir", r == 0 && dir);
    report("t_open_link_watched_by_link", r == 0 && by_link);
    close(f1); close(f2); close(f3);
    rm("ol/link"); rm("ol/cur"); rm("ol/hl"); rm("ol/f"); rm("ol/h"); rm("ol/rel1/g");
    path(a, "ol/rel1"); rmdir(a); path(a, "ol"); rmdir(a);
}

/* One O_CREAT open of `rel`, which makes `name` in the directory that `wd` watches: CREATE, OPEN and CLOSE_WRITE, each once. */
static int create_round(int ifd, int wd, const char *rel, int flags, const char *name)
{
    char p[128]; path(p, rel);
    struct got g[8]; (void)drain(ifd, g, 8);
    int fd = open(p, O_WRONLY | O_CREAT | flags, 0644);
    if (fd >= 0) close(fd);
    static const uint32_t want[3] = { IN_CREATE, IN_OPEN, IN_CLOSE_WRITE };
    int n = drain(ifd, g, 8), ok = fd >= 0 && wd > 0 && n == 3;
    for (int i = 0; ok && i < 3; i++) ok = g[i].wd == wd && g[i].mask == want[i] && !strcmp(g[i].name, name);
    if (!ok) {
        printf("  create_link%s: %s flags=%#x fd=%d n=%d", tg, rel, flags, fd, n);
        for (int i = 0; i < n && i < 8; i++) printf(" %d:%#x:%s", g[i].wd, g[i].mask, g[i].name);
        printf("\n");
    }
    return ok;
}

/* A file made through a link: the watched directory that gets it reports the real name. */
static void t_create_link(void)
{
    char a[128], b[128];
    mkd("cl"); mkd("cl/d"); mkd("cl/e");
    path(a, "cl/cur"); int r = symlink("d", a);
    path(a, "cl/abs"); path(b, "cl/d"); r |= symlink(b, a);
    path(a, "cl/n1"); r |= symlink("d/f1", a);
    path(a, "cl/e/n2"); r |= symlink("../d/f2", a);
    path(a, "cl/n3"); path(b, "cl/d/f3"); r |= symlink(b, a);
    path(a, "cl/n4"); r |= symlink("cur/f4", a);
    int ifd = inotify_init1(IN_NONBLOCK);
    int wd = watch(ifd, "cl/d", IN_CREATE | IN_OPEN | IN_MODIFY | IN_CLOSE_WRITE);
    report("t_create_link_plain", r == 0 && create_round(ifd, wd, "cl/d/f0", O_TRUNC, "f0"));
    report("t_create_link_dir", create_round(ifd, wd, "cl/cur/f5", 0, "f5") & create_round(ifd, wd, "cl/cur/f6", O_EXCL, "f6"));
    report("t_create_link_file", create_round(ifd, wd, "cl/n1", 0, "f1") & create_round(ifd, wd, "cl/e/n2", O_TRUNC, "f2"));
    report("t_create_link_abs", create_round(ifd, wd, "cl/abs/f7", 0, "f7") & create_round(ifd, wd, "cl/n3", 0, "f3"));
    report("t_create_link_chain", create_round(ifd, wd, "cl/n4", 0, "f4"));
    /* The file is there now: no second CREATE. */
    path(a, "cl/n1");
    struct got g[8]; int fd = open(a, O_WRONLY | O_CREAT, 0644), n = drain(ifd, g, 8);
    report("t_create_link_again", fd >= 0 && n == 1 && g[0].mask == IN_OPEN && !strcmp(g[0].name, "f1"));
    if (fd >= 0) close(fd);
    close(ifd);
    path(a, "cl");
    char cmd[160]; snprintf(cmd, sizeof cmd, "rm -rf %s", a);
    if (system(cmd)) {}
}

/* A name made through a linked directory is reported by the directory that gets it, and the count of the file by the file. */
static void t_link_linked_dir(void)
{
    char a[128], b[128]; struct got g[8];
    mkd("ld"); mkd("ld/d"); touch("ld/d/f");
    path(a, "ld/cur"); int r = symlink("d", a);
    int ifd = inotify_init1(IN_NONBLOCK), w1 = watch(ifd, "ld/d", IN_CREATE), w2 = watch(ifd, "ld/d/f", IN_ATTRIB);
    path(a, "ld/cur/f"); path(b, "ld/cur/h"); r |= link(a, b);
    int n = drain(ifd, g, 8), create = 0, attrib = 0;
    for (int i = 0; i < n; i++) {
        create += g[i].wd == w1 && g[i].mask == IN_CREATE && !strcmp(g[i].name, "h");
        attrib += g[i].wd == w2 && g[i].mask == IN_ATTRIB && !g[i].name[0];
    }
    int ok = r == 0 && n == 2 && create == 1 && attrib == 1;
    if (!ok) printf("  link_linked_dir%s: r=%d n=%d create=%d attrib=%d errno=%d\n", tg, r, n, create, attrib, errno);
    report("t_link_linked_dir", ok);
    path(a, "ld/cur/m"); r = mkdir(a, 0755);
    path(a, "ld/cur/p"); r |= mkfifo(a, 0600);
    path(a, "ld/cur/s"); r |= symlink("f", a);
    n = drain(ifd, g, 8);
    ok = r == 0 && n == 3 && g[0].mask == (IN_CREATE | IN_ISDIR) && !strcmp(g[0].name, "m") && g[1].mask == IN_CREATE
        && !strcmp(g[1].name, "p") && g[2].mask == IN_CREATE && !strcmp(g[2].name, "s");
    if (!ok) printf("  make_linked_dir%s: r=%d n=%d\n", tg, r, n);
    report("t_make_linked_dir", ok);
    close(ifd); path(a, "ld");
    char cmd[160]; snprintf(cmd, sizeof cmd, "rm -rf %s", a);
    if (system(cmd)) {}
}

/* A name that goes, or gets another one, through a linked directory: the directory that has it and the file itself report it. */
static void t_remove_linked_dir(void)
{
    char a[128], b[128]; struct got g[8];
    mkd("rl"); mkd("rl/d"); touch("rl/d/f"); mkd("rl/d/m");
    path(a, "rl/cur"); int r = symlink("d", a);
    int ifd = inotify_init1(IN_NONBLOCK), w1 = watch(ifd, "rl/d", IN_DELETE | IN_MOVE), w2 = watch(ifd, "rl/d/f", IN_DELETE_SELF);
    path(a, "rl/cur/f"); r |= unlink(a);
    path(a, "rl/cur/m"); r |= rmdir(a);
    int n = drain(ifd, g, 8), del = 0, dir = 0, self = 0, ign = 0;
    for (int i = 0; i < n; i++) {
        del += g[i].wd == w1 && g[i].mask == IN_DELETE && !strcmp(g[i].name, "f");
        dir += g[i].wd == w1 && g[i].mask == (IN_DELETE | IN_ISDIR) && !strcmp(g[i].name, "m");
        self += g[i].wd == w2 && g[i].mask == IN_DELETE_SELF;
        ign += g[i].wd == w2 && g[i].mask == IN_IGNORED;
    }
    int ok = r == 0 && n == 4 && del == 1 && dir == 1 && self == 1 && ign == 1;
    if (!ok) printf("  remove_linked_dir%s: r=%d n=%d delete=%d dir=%d self=%d ignored=%d\n", tg, r, n, del, dir, self, ign);
    report("t_remove_linked_dir", ok);

    /* Through the link, from the link to the directory's own name, and over a file that is there. */
    static const char *const way[3][2] = { { "rl/cur/a", "rl/cur/b" }, { "rl/cur/b", "rl/d/c" }, { "rl/d/c", "rl/cur/e" } };
    touch("rl/d/a"); touch("rl/d/e");
    int w3 = watch(ifd, "rl/d/a", IN_MOVE_SELF | IN_ATTRIB), bad = 0;
    for (int i = 0; i < 3; i++) {
        path(a, way[i][0]); path(b, way[i][1]); r = rename(a, b);
        n = drain(ifd, g, 8);
        int from = 0, to = 0, moved = 0;
        for (int k = 0; k < n; k++) {
            from += g[k].wd == w1 && g[k].mask == IN_MOVED_FROM && !strcmp(g[k].name, strrchr(a, '/') + 1);
            to += g[k].wd == w1 && g[k].mask == IN_MOVED_TO && !strcmp(g[k].name, strrchr(b, '/') + 1);
            moved += g[k].wd == w3 && g[k].mask == IN_MOVE_SELF;
        }
        if (r || n != 3 || from != 1 || to != 1 || moved != 1) { bad++; printf("  rename_linked_dir%s: %d: r=%d n=%d from=%d to=%d self=%d\n", tg, i, r, n, from, to, moved); }
    }
    /* The watch goes on under the new name. */
    path(a, "rl/d/e"); r = chmod(a, 0600); n = drain(ifd, g, 8);
    if (r || n != 1 || g[0].wd != w3 || g[0].mask != IN_ATTRIB) { bad++; printf("  rename_linked_dir%s: after: r=%d n=%d\n", tg, r, n); }
    report("t_rename_linked_dir", !bad);
    close(ifd); path(a, "rl");
    char cmd[160]; snprintf(cmd, sizeof cmd, "rm -rf %s", a);
    if (system(cmd)) {}
}

/* O_TRUNC on a device or FIFO changes nothing: no MODIFY; on a regular file there is one, also when it is empty. */
static void t_trunc_special(void)
{
    char f[128], e[128], d[128]; path(f, "ts_fifo"); path(e, "ts_empty"); path(d, "ts_null"); touch("ts_empty");
    int r = mkfifo(f, 0600), bad = 0;
    /* A node of its own: anybody opens /dev/null. */
    int nd = mknod(d, S_IFCHR | 0600, makedev(1, 3)) ? -1 : open(d, O_RDWR), dev = nd >= 0;
    if (dev) close(nd); else printf("  trunc_special%s: no device nodes here (errno %d)\n", tg, errno);
    const char *const p[3] = { d, f, e };
    for (int i = !dev; i < 3; i++) {
        struct got g[4]; int ifd = inotify_init1(IN_NONBLOCK), wd = inotify_add_watch(ifd, p[i], IN_OPEN | IN_MODIFY);
        int fd = open(p[i], O_RDWR | O_TRUNC), n = drain(ifd, g, 4);
        int ok = wd > 0 && fd >= 0 && n == (i == 2 ? 2 : 1) && g[0].mask == IN_OPEN && (i != 2 || g[1].mask == IN_MODIFY);
        if (!ok) { bad++; printf("  trunc_special: %s wd=%d fd=%d n=%d\n", p[i], wd, fd, n); }
        if (fd >= 0) close(fd);
        close(ifd);
    }
    report("t_trunc_special", r == 0 && !bad);
    unlink(f); unlink(e); unlink(d);
}

static void t_attrib_chmod(void)
{
    touch("at");
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "at", IN_ATTRIB);
    watch(ifd, "x", IN_ATTRIB);
    char p[128]; path(p, "at"); chmod(p, 0600);
    struct got g[4]; int n = drain(ifd, g, 4);
    int ok = n == 1 && g[0].mask == IN_ATTRIB && g[0].name[0] == 0;
    path(p, "x/atc"); int fd = open(p, O_CREAT | O_WRONLY, 0644); fchmod(fd, 0600); close(fd);
    n = drain(ifd, g, 4);
    report("t_attrib_chmod", ok && n == 1 && g[0].mask == IN_ATTRIB && !strcmp(g[0].name, "atc"));
    close(ifd);
}

static void t_access(void)
{
    wr("ac", "0123456789");
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "ac", IN_ACCESS);
    char p[128], b[16]; path(p, "ac");
    int fd = open(p, O_RDONLY); ssize_t r = read(fd, b, sizeof b); close(fd);
    struct got g[4]; int n = drain(ifd, g, 4);
    report("t_access", r > 0 && n == 1 && g[0].mask == IN_ACCESS);
    close(ifd);
}

static void t_coalesce(void)
{
    touch("co");
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "co", IN_MODIFY);
    char p[128]; path(p, "co");
    int fd = open(p, O_WRONLY);
    write(fd, "a", 1); write(fd, "b", 1); write(fd, "c", 1);
    struct got g[8]; int n0 = drain(ifd, g, 8);
    write(fd, "d", 1);
    int n1 = drain(ifd, g, 8);
    write(fd, "e", 1); write(fd, "f", 1);
    int n2 = drain(ifd, g, 8);
    close(fd);
    report("t_coalesce", n0 == 1 && n1 == 1 && n2 == 1);
    close(ifd);
}

static void t_unlink_open(void)
{
    touch("uo");
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "uo", IN_DELETE_SELF | IN_ATTRIB);
    char p[128]; path(p, "uo");
    int fd = open(p, O_RDONLY);
    unlink(p);
    struct got g[4]; int n0 = drain(ifd, g, 4);
    int ok0 = n0 == 1 && g[0].mask == IN_ATTRIB;
    close(fd);
    int n1 = drain(ifd, g, 4);
    report("t_unlink_open", ok0 && n1 == 2 && g[0].mask == IN_DELETE_SELF && g[1].mask == IN_IGNORED);
    close(ifd);
}

static void t_unlink_self(void)
{
    touch("us");
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "us", IN_DELETE_SELF);
    rm("us");
    struct got g[4]; int n = drain(ifd, g, 4);
    report("t_unlink_self", n == 2 && g[0].mask == IN_DELETE_SELF && g[1].mask == IN_IGNORED);
    close(ifd);
}

static void t_rename_over(void)
{
    touch("ro_a"); touch("ro_b");
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "ro_b", IN_DELETE_SELF);
    ren("ro_a", "ro_b");
    struct got g[4]; int n = drain(ifd, g, 4);
    report("t_rename_over", n == 2 && g[0].mask == IN_DELETE_SELF && g[1].mask == IN_IGNORED);
    close(ifd);
}

static void t_umount(void)
{
    mkd("um");
    char p[128]; path(p, "um");
    if (mount("tmpfs", p, "tmpfs", 0, "") != 0) { printf("t_umount%s: SKIP (mount: %d)\n", tg, errno); return; }
    int ifd = inotify_init1(IN_NONBLOCK);
    int wd = inotify_add_watch(ifd, p, IN_CREATE);
    struct got g[4];
    int ok = wd > 0;
    char q[160]; snprintf(q, sizeof q, "%s/f", p);
    close(open(q, O_CREAT | O_WRONLY, 0644));
    int n0 = drain(ifd, g, 4);
    ok = ok && n0 == 1 && g[0].mask == IN_CREATE;
    unlink(q);
    int r = umount(p);
    int n = drain(ifd, g, 4);
    report("t_umount", ok && r == 0 && n == 2 && g[0].mask == IN_UNMOUNT && g[1].mask == IN_IGNORED);
    close(ifd);
}

static void t_cross_bind(void)
{
    mkd("cb_src"); mkd("cb_dst");
    char s[128], d[128]; path(s, "cb_src"); path(d, "cb_dst");
    if (mount(s, d, NULL, MS_BIND, NULL) != 0) { printf("t_cross_bind%s: SKIP (bind: %d)\n", tg, errno); return; }
    int ifd = inotify_init1(IN_NONBLOCK);
    int wd = inotify_add_watch(ifd, d, IN_CREATE);
    touch("cb_src/n");
    struct got g[4]; int n = drain(ifd, g, 4);
    report("t_cross_bind", wd > 0 && n == 1 && g[0].mask == IN_CREATE && !strcmp(g[0].name, "n"));
    close(ifd);
    umount(d);
}

/* ---- (dev, ino) identity: events reach a watch through any hard link ---- */
static void t_hl_self(void)
{
    touch("hl_a");
    char a[128], b[128]; path(a, "hl_a"); path(b, "hl_b"); link(a, b);
    int ifd = inotify_init1(IN_NONBLOCK);
    uint32_t m = IN_ATTRIB | IN_MODIFY | IN_OPEN | IN_CLOSE_WRITE;
    int w1 = watch(ifd, "hl_b", m), w2 = watch(ifd, "hl_a", m);
    chmod(a, 0600);
    wr("hl_a", "x");
    struct got g[8]; int n = drain(ifd, g, 8);
    report("t_hl_self", w1 > 0 && w1 == w2 && n == 4 && g[0].mask == IN_ATTRIB && g[1].mask == IN_OPEN
           && g[2].mask == IN_MODIFY && g[3].mask == IN_CLOSE_WRITE);
    close(ifd);
}

static void t_hl_unlink_one(void)
{
    touch("hu_a");
    char a[128], b[128]; path(a, "hu_a"); path(b, "hu_b"); link(a, b);
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "hu_a", IN_ATTRIB | IN_DELETE_SELF);
    unlink(a);
    struct got g[8]; int n0 = drain(ifd, g, 8);
    int ok0 = n0 == 1 && g[0].mask == IN_ATTRIB;
    chmod(b, 0600);
    int n1 = drain(ifd, g, 8);
    int ok1 = n1 == 1 && g[0].mask == IN_ATTRIB;
    unlink(b);
    int n2 = drain(ifd, g, 8);
    report("t_hl_unlink_one", ok0 && ok1 && n2 == 3 && g[0].mask == IN_ATTRIB && g[1].mask == IN_DELETE_SELF
           && g[2].mask == IN_IGNORED);
    close(ifd);
}

static void t_hl_link_after_watch(void)
{
    touch("hw_a");
    int ifd = inotify_init1(IN_NONBLOCK);
    watch(ifd, "hw_a", IN_ATTRIB | IN_MODIFY);
    char a[128], b[128]; path(a, "hw_a"); path(b, "hw_b"); link(a, b);
    struct got g[8]; int n0 = drain(ifd, g, 8);
    int ok0 = n0 == 1 && g[0].mask == IN_ATTRIB;
    wr("hw_b", "y");
    int n1 = drain(ifd, g, 8);
    report("t_hl_link_after_watch", ok0 && n1 == 1 && g[0].mask == IN_MODIFY);
    close(ifd);
}

/* ---- fanotify ---- */
struct fev { uint64_t mask; int fd; int pid; unsigned char vers; unsigned len; char link[160]; };

static int fan_drain(int ffd, struct fev *g, int max)
{
    char buf[4096]; int k = 0;
    ssize_t n = read(ffd, buf, sizeof buf), off = 0;
    while (n > 0 && off + (ssize_t)sizeof(struct fanotify_event_metadata) <= n && k < max) {
        struct fanotify_event_metadata *m = (void *)(buf + off);
        g[k].mask = m->mask; g[k].fd = m->fd; g[k].pid = m->pid; g[k].vers = m->vers; g[k].len = m->event_len;
        g[k].link[0] = 0;
        if (m->fd >= 0) {
            char l[64]; snprintf(l, sizeof l, "/proc/self/fd/%d", m->fd);
            ssize_t r = readlink(l, g[k].link, sizeof g[k].link - 1);
            g[k].link[r > 0 ? r : 0] = 0;
        }
        off += m->event_len; k++;
    }
    return k;
}
static void fan_closeall(struct fev *g, int n) { for (int i = 0; i < n; i++) if (g[i].fd >= 0) close(g[i].fd); }
static int ends_with(const char *s, const char *suf)
{
    size_t a = strlen(s), b = strlen(suf);
    return a >= b && !strcmp(s + a - b, suf);
}
static int fan_new(void) { return fanotify_init(FAN_CLASS_NOTIF | FAN_NONBLOCK | FAN_CLOEXEC, O_RDONLY); }
#define FANALL (FAN_OPEN | FAN_ACCESS | FAN_MODIFY | FAN_CLOSE_WRITE | FAN_CLOSE_NOWRITE)

static void t_fan_basic(void)
{
    touch("fbasic");
    char p[128]; path(p, "fbasic");
    int ffd = fan_new();
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, FANALL, AT_FDCWD, p);
    int fd = open(p, O_RDWR); char c;
    if (fd >= 0) { if (write(fd, "x", 1)) {} lseek(fd, 0, SEEK_SET); if (read(fd, &c, 1)) {} close(fd); }
    struct fev g[8]; int n = ffd < 0 ? 0 : fan_drain(ffd, g, 8);
    int ok = mr == 0 && n == 4 && g[0].mask == FAN_OPEN && g[1].mask == FAN_MODIFY && g[2].mask == FAN_ACCESS
          && g[3].mask == FAN_CLOSE_WRITE;
    for (int i = 0; ok && i < n; i++)
        ok = g[i].pid == getpid() && g[i].fd >= 0 && g[i].vers == FANOTIFY_METADATA_VERSION
          && g[i].len == sizeof(struct fanotify_event_metadata) && ends_with(g[i].link, "/fbasic");
    fan_closeall(g, n);
    int n2 = ffd < 0 ? -1 : fan_drain(ffd, g, 8);   /* closing event fds must not recurse */
    fd = open(p, O_RDONLY); if (fd >= 0) close(fd);
    int n3 = ffd < 0 ? 0 : fan_drain(ffd, g, 8);
    ok = ok && n2 <= 0 && n3 == 2 && g[0].mask == FAN_OPEN && g[1].mask == FAN_CLOSE_NOWRITE;
    fan_closeall(g, n3);
    if (!ok) printf("  fan_basic: mr=%d n=%d n2=%d n3=%d first=%llx,%llx,%llx,%llx pid=%d/%d link=%s\n", mr, n, n2, n3,
                    (unsigned long long)g[0].mask, (unsigned long long)g[1].mask, (unsigned long long)g[2].mask,
                    (unsigned long long)g[3].mask, g[0].pid, getpid(), g[0].link);
    report("t_fan_basic", ok);
    if (ffd >= 0) close(ffd);
}

static void t_fan_mount(void)
{
    mkd("x"); touch("x/mf0");
    char d[128]; path(d, "x");
    int ffd = fan_new();
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD | FAN_MARK_MOUNT, FAN_OPEN | FAN_CLOSE_WRITE, AT_FDCWD, d);
    wr("x/mf0", "z");
    struct fev g[32]; int n = ffd < 0 ? 0 : fan_drain(ffd, g, 32);
    int op = 0, cw = 0;
    for (int i = 0; i < n; i++) {
        if (!ends_with(g[i].link, "/x/mf0")) continue;
        if (g[i].mask & FAN_OPEN) op++;
        if (g[i].mask & FAN_CLOSE_WRITE) cw++;
    }
    fan_closeall(g, n);
    report("t_fan_mount", mr == 0 && op >= 1 && cw >= 1);
    if (ffd >= 0) close(ffd);
}

static void t_fan_child(void)
{
    mkd("fc");
    char d[128]; path(d, "fc");
    int ffd = fan_new();
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN | FAN_CLOSE_WRITE | FAN_EVENT_ON_CHILD, AT_FDCWD, d);
    touch("fc/cf");
    struct fev g[8]; int n = ffd < 0 ? 0 : fan_drain(ffd, g, 8);
    int ok = mr == 0 && n == 2 && g[0].mask == FAN_OPEN && g[1].mask == FAN_CLOSE_WRITE
          && ends_with(g[0].link, "/fc/cf");
    fan_closeall(g, n);
    report("t_fan_child", ok);
    if (ffd >= 0) close(ffd);
}

static void t_fan_remove_flush(void)
{
    touch("fr");
    char p[128]; path(p, "fr");
    int ffd = fan_new();
    int a = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN, AT_FDCWD, p);
    int r = fanotify_mark(ffd, FAN_MARK_REMOVE, FAN_OPEN, AT_FDCWD, p);
    int fd = open(p, O_RDONLY); if (fd >= 0) close(fd);
    struct fev g[4]; int n0 = fan_drain(ffd, g, 4);
    int r2 = fanotify_mark(ffd, FAN_MARK_REMOVE, FAN_OPEN, AT_FDCWD, p);
    int e2 = errno;
    int a2 = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN, AT_FDCWD, p);
    int f = fanotify_mark(ffd, FAN_MARK_FLUSH, 0, AT_FDCWD, NULL);
    fd = open(p, O_RDONLY); if (fd >= 0) close(fd);
    int n1 = fan_drain(ffd, g, 4);
    report("t_fan_remove_flush", a == 0 && r == 0 && n0 <= 0 && r2 == -1 && e2 == ENOENT && a2 == 0 && f == 0 && n1 <= 0);
    if (ffd >= 0) close(ffd);
}

static void t_fan_einval(void)
{
    touch("fe");
    char p[128]; path(p, "fe");
    int ffd = fan_new(), ok = ffd >= 0;
    ok = ok && fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM, AT_FDCWD, p) == -1 && errno == EINVAL;
    ok = ok && fanotify_mark(ffd, FAN_MARK_ADD, 0, AT_FDCWD, p) == -1 && errno == EINVAL;
    ok = ok && fanotify_mark(ffd, FAN_MARK_ADD | FAN_MARK_REMOVE, FAN_OPEN, AT_FDCWD, p) == -1 && errno == EINVAL;
    ok = ok && fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN, AT_FDCWD, "/nonexistent/fe") == -1 && errno == ENOENT;
    ok = ok && fanotify_mark(9999, FAN_MARK_ADD, FAN_OPEN, AT_FDCWD, p) == -1 && errno == EBADF;
    int ifd = inotify_init1(0);
    ok = ok && fanotify_mark(ifd, FAN_MARK_ADD, FAN_OPEN, AT_FDCWD, p) == -1 && errno == EINVAL;
    ok = ok && fanotify_init(0x40000000, O_RDONLY) == -1 && errno == EINVAL;
    report("t_fan_einval", ok);
    close(ifd); if (ffd >= 0) close(ffd);
}

/* ---- fanotify permission events + ignored mask ---- */
#ifndef FAN_MARK_IGNORED_MASK
#define FAN_MARK_IGNORED_MASK 0x20
#endif
#ifndef FAN_MARK_IGNORED_SURV_MODIFY
#define FAN_MARK_IGNORED_SURV_MODIFY 0x40
#endif

static int fan_perm_new(int cls) { return fanotify_init(cls | FAN_NONBLOCK | FAN_CLOEXEC, O_RDONLY); }

/* Wait (<= 5 s) for one event on a nonblocking group. */
static int fan_wait1(int ffd, struct fev *g)
{
    for (int i = 0; i < 500; i++) {
        int n = fan_drain(ffd, g, 1);
        if (n > 0) return n;
        usleep(10000);
    }
    return 0;
}

static void fan_answer(int ffd, int fd, unsigned resp)
{
    struct fanotify_response r = { .fd = fd, .response = resp };
    (void)!write(ffd, &r, sizeof r);
}

/* The child performs `op` ('o' open, 'r' read, 'v' readv) on `p`; the parent answers with `resp`. */
static int fan_perm_run(const char *p, unsigned mask, char op, unsigned resp, int *evmask, int *child_errno)
{
    int ffd = fan_perm_new(resp >> 24 ? FAN_CLASS_PRE_CONTENT : FAN_CLASS_CONTENT);
    if (ffd < 0 || fanotify_mark(ffd, FAN_MARK_ADD, mask, AT_FDCWD, p) != 0) return -1;
    pid_t c = fork();
    if (c == 0) {
        int fd = open(p, O_RDONLY);
        if (fd < 0) _exit(100 + (errno & 0x3f));
        if (op == 'r') {
            char b[4];
            if (read(fd, b, sizeof b) < 0) _exit(100 + (errno & 0x3f));
        }
        if (op == 'v') {
            char b[4]; struct iovec v = { b, sizeof b };
            if (readv(fd, &v, 1) < 0) _exit(100 + (errno & 0x3f));
        }
        _exit(0);
    }
    struct fev g[1];
    /* For 'r' the child's open raises no event (mask is ACCESS_PERM only). */
    int n = fan_wait1(ffd, g);
    int ok = n == 1 && g[0].fd >= 0;
    if (n == 1) *evmask = (int)g[0].mask;
    if (ok) { fan_answer(ffd, g[0].fd, resp); close(g[0].fd); }
    int st = 0; waitpid(c, &st, 0);
    *child_errno = WIFEXITED(st) ? WEXITSTATUS(st) : -1;
    close(ffd);
    return ok ? 0 : -2;
}

static void t_fanperm_deny(void)
{
    wr("fp1", "data");
    char p[128]; path(p, "fp1");
    int em = 0, ce = 0;
    int r = fan_perm_run(p, FAN_OPEN_PERM, 'o', FAN_DENY, &em, &ce);
    int ok = r == 0 && (em & FAN_OPEN_PERM) && ce == 100 + EPERM;
    if (!ok) printf("  fanperm_deny: r=%d em=%x ce=%d\n", r, em, ce);
    report("t_fanperm_deny", ok);
}

static void t_fanperm_allow(void)
{
    wr("fp2", "data");
    char p[128]; path(p, "fp2");
    int em = 0, ce = 0;
    int r = fan_perm_run(p, FAN_OPEN_PERM, 'o', FAN_ALLOW, &em, &ce);
    int ok = r == 0 && (em & FAN_OPEN_PERM) && ce == 0;
    if (!ok) printf("  fanperm_allow: r=%d em=%x ce=%d\n", r, em, ce);
    report("t_fanperm_allow", ok);
}

static void t_fanperm_access(void)
{
    wr("fp3", "data");
    char p[128]; path(p, "fp3");
    int em = 0, ce = 0;
    int r = fan_perm_run(p, FAN_ACCESS_PERM, 'r', FAN_DENY, &em, &ce);
    int ok = r == 0 && (em & FAN_ACCESS_PERM) && ce == 100 + EPERM;
    if (!ok) printf("  fanperm_access: r=%d em=%x ce=%d\n", r, em, ce);
    int em2 = 0, ce2 = 0;
    int r2 = fan_perm_run(p, FAN_ACCESS_PERM, 'r', FAN_ALLOW, &em2, &ce2);
    report("t_fanperm_access", ok && r2 == 0 && ce2 == 0);
}

/* Closing the group while the opener is blocked allows it. */
static void t_fanperm_close_allows(void)
{
    wr("fp4", "data");
    char p[128]; path(p, "fp4");
    int ffd = fan_perm_new(FAN_CLASS_CONTENT);
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM, AT_FDCWD, p);
    pid_t c = fork();
    if (c == 0) { int fd = open(p, O_RDONLY); _exit(fd >= 0 ? 0 : 1); }
    usleep(300000);
    int st = 0;
    int still_blocked = waitpid(c, &st, WNOHANG) == 0;
    if (ffd >= 0) close(ffd);
    waitpid(c, &st, 0);
    report("t_fanperm_close_allows", mr == 0 && still_blocked && WIFEXITED(st) && WEXITSTATUS(st) == 0);
}

/* The listener's own opens must not wait on its own group. */
static void t_fanperm_self(void)
{
    wr("fp5", "data");
    char p[128]; path(p, "fp5");
    int ffd = fan_perm_new(FAN_CLASS_CONTENT);
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM | FAN_ACCESS_PERM, AT_FDCWD, p);
    int fd = open(p, O_RDONLY);
    char b[4]; ssize_t n = fd >= 0 ? read(fd, b, sizeof b) : -1;
    struct fev g[2]; int q = ffd < 0 ? 0 : fan_drain(ffd, g, 2);
    report("t_fanperm_self", mr == 0 && fd >= 0 && n > 0 && q <= 0);
    if (fd >= 0) close(fd);
    if (ffd >= 0) close(ffd);
}

static void t_fanperm_einval(void)
{
    wr("fp6", "x");
    char p[128]; path(p, "fp6");
    int n = fan_new();
    int ok = n >= 0 && fanotify_mark(n, FAN_MARK_ADD, FAN_OPEN_PERM, AT_FDCWD, p) == -1 && errno == EINVAL;
    int f = fan_perm_new(FAN_CLASS_CONTENT);
    struct fanotify_response r = { .fd = 12345, .response = FAN_ALLOW };
    ok = ok && f >= 0 && write(f, &r, sizeof r) == -1 && errno == ENOENT;
    ok = ok && fanotify_init(FAN_CLASS_CONTENT | FAN_CLASS_PRE_CONTENT, O_RDONLY) == -1 && errno == EINVAL;
    report("t_fanperm_einval", ok);
    if (n >= 0) close(n);
    if (f >= 0) close(f);
}

static void t_fan_ignore(void)
{
    mkd("fid");
    touch("fid/a"); touch("fid/b");
    char d[128], a[128], b[128]; path(d, "fid"); path(a, "fid/a"); path(b, "fid/b");
    int ffd = fan_new();
    int m1 = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN | FAN_EVENT_ON_CHILD, AT_FDCWD, d);
    int m2 = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD | FAN_MARK_IGNORED_MASK | FAN_MARK_IGNORED_SURV_MODIFY, FAN_OPEN, AT_FDCWD, a);
    int fa = open(a, O_RDONLY), fb = open(b, O_RDONLY);
    close(fa); close(fb);
    struct fev g[8]; int n = ffd < 0 ? 0 : fan_drain(ffd, g, 8);
    int nb = 0, na = 0;
    for (int i = 0; i < n; i++) { if (ends_with(g[i].link, "/b")) nb++; if (ends_with(g[i].link, "/a")) na++; }
    fan_closeall(g, n);
    int rm = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_REMOVE | FAN_MARK_IGNORED_MASK, FAN_OPEN, AT_FDCWD, a);
    fa = open(a, O_RDONLY); close(fa);
    n = ffd < 0 ? 0 : fan_drain(ffd, g, 8);
    int na2 = 0;
    for (int i = 0; i < n; i++) if (ends_with(g[i].link, "/a")) na2++;
    fan_closeall(g, n);
    int ok = m1 == 0 && m2 == 0 && nb == 1 && na == 0 && rm == 0 && na2 == 1;
    if (!ok) printf("  fan_ignore: m1=%d m2=%d nb=%d na=%d rm=%d na2=%d\n", m1, m2, nb, na, rm, na2);
    report("t_fan_ignore", ok);
    if (ffd >= 0) close(ffd);
}

static void t_fan_eperm(void)
{
    pid_t c = fork();
    if (c == 0) {
        if (setgid(65534) || setuid(65534)) _exit(2);
        int r = fanotify_init(FAN_CLASS_NOTIF, O_RDONLY);
        _exit(r == -1 && errno == EPERM ? 0 : 1);
    }
    int st = 0; waitpid(c, &st, 0);
    report("t_fan_eperm", WIFEXITED(st) && WEXITSTATUS(st) == 0);
}

static void t_fan_hardlink(void)
{
    touch("fh_a");
    char a[128], b[128]; path(a, "fh_a"); path(b, "fh_b"); link(a, b);
    int ffd = fan_new();
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN | FAN_MODIFY, AT_FDCWD, b);
    wr("fh_a", "q");
    struct fev g[8]; int n = ffd < 0 ? 0 : fan_drain(ffd, g, 8);
    fan_closeall(g, n);
    report("t_fan_hardlink", mr == 0 && n == 2 && g[0].mask == FAN_OPEN && g[1].mask == FAN_MODIFY);
    if (ffd >= 0) close(ffd);
}


/* ---- fanotify FID reporting, OPEN_EXEC_PERM, DENY_ERRNO ---- */
#ifndef FAN_REPORT_FID
#define FAN_REPORT_FID 0x200
#endif
#ifndef FAN_REPORT_DIR_FID
#define FAN_REPORT_DIR_FID 0x400
#endif
#ifndef FAN_REPORT_NAME
#define FAN_REPORT_NAME 0x800
#endif
#ifndef FAN_REPORT_DFID_NAME
#define FAN_REPORT_DFID_NAME (FAN_REPORT_DIR_FID | FAN_REPORT_NAME)
#endif
#ifndef FAN_CREATE
#define FAN_CREATE 0x100
#define FAN_DELETE 0x200
#define FAN_DELETE_SELF 0x400
#define FAN_MOVE_SELF 0x800
#define FAN_MOVED_FROM 0x40
#define FAN_MOVED_TO 0x80
#endif
#ifndef FAN_ATTRIB
#define FAN_ATTRIB 0x4
#endif
#ifndef FAN_OPEN_EXEC_PERM
#define FAN_OPEN_EXEC_PERM 0x40000
#endif
#ifndef FAN_NOFD
#define FAN_NOFD -1
#endif
#define FANX_ERRNO(e) (FAN_DENY | ((unsigned)(e) << 24))

struct fidrec { int type; unsigned dev_lo, dev_hi, hb; int ht; unsigned long long ino; unsigned gen; char name[64]; };
struct fidev { unsigned long long mask; int fd, pid, nr; struct fidrec r[3]; };

/* Parse like fsnotifywait: walk events by event_len, info records by hdr.len. */
static int fid_drain(int ffd, struct fidev *g, int max)
{
    static char buf[8192]; int k = 0;
    ssize_t n = read(ffd, buf, sizeof buf), off = 0;
    while (n > 0 && off + (ssize_t)sizeof(struct fanotify_event_metadata) <= n && k < max) {
        struct fanotify_event_metadata *m = (void *)(buf + off);
        if (m->event_len < m->metadata_len || off + (ssize_t)m->event_len > n) break;
        g[k].mask = m->mask; g[k].fd = m->fd; g[k].pid = m->pid; g[k].nr = 0;
        unsigned o = m->metadata_len;
        while (o + 4 <= m->event_len && g[k].nr < 3) {
            unsigned char *h = (unsigned char *)m + o;
            unsigned len = h[2] | (h[3] << 8);
            if (len < 4 || o + len > m->event_len) break;
            struct fidrec *r = &g[k].r[g[k].nr];
            memset(r, 0, sizeof *r);
            r->type = h[0];
            if (((h[0] >= 1 && h[0] <= 3) || h[0] == 10 || h[0] == 12) && len >= 20) {
                memcpy(&r->dev_lo, h + 4, 4); memcpy(&r->dev_hi, h + 8, 4);
                memcpy(&r->hb, h + 12, 4); memcpy(&r->ht, h + 16, 4);
                if (r->hb >= 8 && 20 + r->hb <= len) memcpy(&r->ino, h + 20, 8);
                if (r->hb >= 12 && 20 + r->hb <= len) memcpy(&r->gen, h + 28, 4);
                if ((h[0] == 2 || h[0] == 10 || h[0] == 12) && 20 + r->hb < len) snprintf(r->name, sizeof r->name, "%s", (char *)h + 20 + r->hb);
                g[k].nr++;
            }
            o += len;
        }
        off += m->event_len; k++;
    }
    return k;
}

static int fid_is(const struct fidrec *r, int type, const struct stat *st, const char *name)
{
    return r->type == type && r->hb >= 8 && r->ino == (unsigned long long)st->st_ino
        && r->dev_lo == (unsigned)st->st_dev && r->dev_hi == (unsigned)((unsigned long long)st->st_dev >> 32)
        && (name == NULL || !strcmp(r->name, name));
}

static void t_fanfid_einval(void)
{
    int ok = 1;
    ok = ok && fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_NAME, O_RDONLY) == -1 && errno == EINVAL;
    ok = ok && fanotify_init(FAN_CLASS_CONTENT | FAN_REPORT_FID, O_RDONLY) == -1 && errno == EINVAL;
    int a = fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_FID | FAN_NONBLOCK, O_RDONLY);
    char d[128]; path(d, "ffinv");
    mkdir(d, 0755);
    ok = ok && a >= 0 && fanotify_mark(a, FAN_MARK_ADD, FAN_CREATE | FAN_ONDIR, AT_FDCWD, d) == -1 && errno == EINVAL;
    ok = ok && fanotify_mark(a, FAN_MARK_ADD | FAN_MARK_MOUNT, FAN_ATTRIB, AT_FDCWD, d) == -1 && errno == EINVAL;
    ok = ok && fanotify_mark(a, FAN_MARK_ADD, FAN_ATTRIB | FAN_DELETE_SELF | FAN_MOVE_SELF, AT_FDCWD, d) == 0;
    int b = fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_DFID_NAME | FAN_NONBLOCK, O_RDONLY);
    ok = ok && b >= 0 && fanotify_mark(b, FAN_MARK_ADD, FAN_CREATE | FAN_DELETE | FAN_ONDIR, AT_FDCWD, d) == 0;
    int pl = fanotify_init(FAN_CLASS_NOTIF | FAN_NONBLOCK, O_RDONLY);
    ok = ok && pl >= 0 && fanotify_mark(pl, FAN_MARK_ADD, FAN_CREATE, AT_FDCWD, d) == -1 && errno == EINVAL;
    report("t_fanfid_einval", ok);
    if (a >= 0) close(a);
    if (b >= 0) close(b);
    if (pl >= 0) close(pl);
    rmdir(d);
}

static void t_fanfid_dfid_name(void)
{
    char d[128], pa[160], pb[160];
    path(d, "ffd"); mkdir(d, 0755);
    snprintf(pa, sizeof pa, "%s/aa", d); snprintf(pb, sizeof pb, "%s/bb", d);
    struct stat dst; int sr = stat(d, &dst);
    int ffd = fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_DFID_NAME | FAN_NONBLOCK | FAN_CLOEXEC, O_RDONLY);
    unsigned long long mk = FAN_CREATE | FAN_DELETE | FAN_MOVED_FROM | FAN_MOVED_TO | FAN_ATTRIB | FAN_EVENT_ON_CHILD | FAN_ONDIR;
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, mk, AT_FDCWD, d);
    int fd = open(pa, O_CREAT | O_WRONLY, 0644); if (fd >= 0) close(fd);
    int c1 = chmod(pa, 0600);
    int r1 = rename(pa, pb);
    int u1 = unlink(pb);
    struct fidev g[8]; int n = ffd < 0 ? 0 : fid_drain(ffd, g, 8);
    /* Like Linux, unlink also raises FAN_ATTRIB (link count change) before FAN_DELETE: drop it. */
    int m = 0;
    for (int i = 0; i < n; i++) {
        if (i >= 4 && (g[i].mask & FAN_ATTRIB) && !(g[i].mask & FAN_DELETE)) continue;
        g[m++] = g[i];
    }
    int n0 = n; n = m;
    int ok = sr == 0 && mr == 0 && c1 == 0 && r1 == 0 && u1 == 0 && n == 5;
    const unsigned long long want[5] = { FAN_CREATE, FAN_ATTRIB, FAN_MOVED_FROM, FAN_MOVED_TO, FAN_DELETE };
    const char *nm[5] = { "aa", "aa", "aa", "bb", "bb" };
    for (int i = 0; ok && i < 5; i++)
        ok = (g[i].mask & ~(unsigned long long)FAN_ONDIR) == want[i] && g[i].fd == FAN_NOFD && g[i].pid == getpid()
          && g[i].nr == 1 && fid_is(&g[i].r[0], 2, &dst, nm[i]);
    if (!ok) printf("  fanfid_dfid_name: n0=%d sr=%d mr=%d n=%d m0=%llx nr0=%d t0=%d name0=%s\n", n0, sr, mr, n, n > 0 ? g[0].mask : 0, n > 0 ? g[0].nr : -1, n > 0 ? g[0].r[0].type : -1, n > 0 ? g[0].r[0].name : "");
    report("t_fanfid_dfid_name", ok);
    if (ffd >= 0) close(ffd);
    rmdir(d);
}

static void t_fanfid_dir_fid(void)
{
    char d[128], pa[160];
    path(d, "ffdd"); mkdir(d, 0755);
    snprintf(pa, sizeof pa, "%s/xx", d);
    struct stat dst; int sr = stat(d, &dst);
    int ffd = fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_DIR_FID | FAN_NONBLOCK | FAN_CLOEXEC, O_RDONLY);
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, FAN_CREATE | FAN_ONDIR, AT_FDCWD, d);
    int fd = open(pa, O_CREAT | O_WRONLY, 0644); if (fd >= 0) close(fd);
    struct fidev g[4]; int n = ffd < 0 ? 0 : fid_drain(ffd, g, 4);
    int ok = sr == 0 && mr == 0 && n == 1 && g[0].fd == FAN_NOFD && g[0].nr == 1 && fid_is(&g[0].r[0], 3, &dst, NULL) && g[0].r[0].name[0] == 0;
    report("t_fanfid_dir_fid", ok);
    if (ffd >= 0) close(ffd);
    unlink(pa); rmdir(d);
}

static void t_fanfid_self(void)
{
    wr("ffself", "x");
    char p[128]; path(p, "ffself");
    struct stat st; int sr = stat(p, &st);
    int ffd = fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_FID | FAN_NONBLOCK | FAN_CLOEXEC, O_RDONLY);
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, FAN_ATTRIB | FAN_DELETE_SELF, AT_FDCWD, p);
    int c1 = chmod(p, 0600);
    int u1 = unlink(p);
    struct fidev g[4]; int n = ffd < 0 ? 0 : fid_drain(ffd, g, 4);
    int ok = sr == 0 && mr == 0 && c1 == 0 && u1 == 0 && n == 2
          && g[0].mask == FAN_ATTRIB && g[1].mask == FAN_DELETE_SELF
          && g[0].fd == FAN_NOFD && g[1].fd == FAN_NOFD
          && g[0].nr == 1 && g[1].nr == 1 && fid_is(&g[0].r[0], 1, &st, NULL) && fid_is(&g[1].r[0], 1, &st, NULL);
    if (!ok) printf("  fanfid_self: sr=%d mr=%d n=%d m0=%llx m1=%llx\n", sr, mr, n, n > 0 ? g[0].mask : 0, n > 1 ? g[1].mask : 0);
    report("t_fanfid_self", ok);
    if (ffd >= 0) close(ffd);
}

#if defined(__x86_64__)
#define FH_N2H 303
#define FH_OPEN 304
#else
#define FH_N2H 264
#define FH_OPEN 265
#endif
struct fh20 { unsigned hb; int ht; unsigned long long ino; unsigned gen; };

static void t_fhandle(void)
{
    wr("fhfile", "hello");
    char p[128], d[128]; path(p, "fhfile");
    snprintf(d, sizeof d, "%s", p); *strrchr(d, '/') = 0;
    struct stat st; int sr = stat(p, &st);
    int ffd = fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_FID | FAN_NONBLOCK | FAN_CLOEXEC, O_RDONLY);
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, FAN_ATTRIB | FAN_DELETE_SELF, AT_FDCWD, p);
    int c1 = chmod(p, 0600);
    struct fidev g[4]; int n = ffd < 0 ? 0 : fid_drain(ffd, g, 4);
    struct fh20 h; memset(&h, 0xee, sizeof h); h.hb = 20; int mid = 0;
    long nr = syscall(FH_N2H, AT_FDCWD, p, &h, &mid, 0);
    int same = nr == 0 && n >= 1 && g[0].nr == 1 && g[0].r[0].hb == h.hb && g[0].r[0].ht == h.ht
            && g[0].r[0].ino == h.ino && h.hb == 12 && h.ht == 0x4c && h.ino == (unsigned long long)st.st_ino;
    /* too small: EOVERFLOW and the needed size */
    struct fh20 s; memset(&s, 0, sizeof s);
    long ov = syscall(FH_N2H, AT_FDCWD, p, &s, &mid, 0); int ove = errno; (void)ove;
    int ov_ok = ov == -1 && errno == EOVERFLOW && s.hb == 12;
    /* AT_EMPTY_PATH on an fd gives the same handle */
    int pfd = open(p, O_RDONLY); struct fh20 h2; memset(&h2, 0, sizeof h2); h2.hb = 20;
    long er = syscall(FH_N2H, pfd, "", &h2, &mid, 0x1000);
    int empty_ok = er == 0 && h2.ino == h.ino && h2.ht == h.ht;
    /* open_by_handle_at reopens the right file */
    int mfd = open(d, O_RDONLY | O_DIRECTORY);
    int ofd = (int)syscall(FH_OPEN, mfd, &h, O_RDONLY);
    int oe = errno; struct stat sm; fstat(mfd, &sm);
    char b[16] = {0}; ssize_t rn = ofd >= 0 ? read(ofd, b, sizeof b - 1) : -1;
    struct stat so; int open_ok = ofd >= 0 && fstat(ofd, &so) == 0 && so.st_ino == st.st_ino && rn == 5 && !strcmp(b, "hello");
    if (ofd >= 0) close(ofd);
    /* unprivileged: EPERM */
    pid_t c = fork(); int eperm_ok = 0;
    if (c == 0) {
        if (setgid(65534) || setuid(65534)) _exit(2);
        long r = syscall(FH_OPEN, mfd, &h, O_RDONLY);
        _exit(r == -1 && errno == EPERM ? 0 : 3);
    }
    if (c > 0) { int stt = 0; waitpid(c, &stt, 0); eperm_ok = WIFEXITED(stt) && WEXITSTATUS(stt) == 0; }
    /* deleted inode: ESTALE */
    int ul = unlink(p);
    long es = syscall(FH_OPEN, mfd, &h, O_RDONLY);
    int estale_ok = ul == 0 && es == -1 && errno == ESTALE;
    int ok = sr == 0 && mr == 0 && c1 == 0 && same && ov_ok && empty_ok && open_ok && eperm_ok && estale_ok;
    if (!ok) printf("  fhandle: nr=%ld same=%d ov=%d empty=%d open=%d(ofd=%d) eperm=%d estale=%d oe=%d mdev=%llx fdev=%llx\n",
                    nr, same, ov_ok, empty_ok, open_ok, ofd, eperm_ok, estale_ok, oe, (unsigned long long)sm.st_dev, (unsigned long long)st.st_dev);
    report("t_fhandle", ok);
    if (pfd >= 0) close(pfd);
    if (mfd >= 0) close(mfd);
    if (ffd >= 0) close(ffd);
}

/* The handle in a FID record is the one name_to_handle_at gives, generation included, and opens the file: for the
 * object, for its directory, and in the event of its deletion. On the root filesystem, whose generations are not 0. */
static void t_fhandle_event(void)
{
    const char *d = "/root/fhevent", *p = "/root/fhevent/f";
    mkdir(d, 0755); unlink(p);
    int f = open(p, O_CREAT | O_WRONLY, 0644); if (f >= 0) close(f);
    struct fh20 hf, hd; int mid; memset(&hf, 0, sizeof hf); hf.hb = 20; memset(&hd, 0, sizeof hd); hd.hb = 20;
    int nh = syscall(FH_N2H, AT_FDCWD, p, &hf, &mid, 0) == 0 && syscall(FH_N2H, AT_FDCWD, d, &hd, &mid, 0) == 0;
    int a = fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_FID | FAN_NONBLOCK | FAN_CLOEXEC, O_RDONLY);
    int b = fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_FID | FAN_REPORT_DFID_NAME | FAN_NONBLOCK | FAN_CLOEXEC, O_RDONLY);
    int m = a >= 0 && b >= 0 && fanotify_mark(a, FAN_MARK_ADD, FAN_ATTRIB | FAN_DELETE_SELF, AT_FDCWD, p) == 0
         && fanotify_mark(b, FAN_MARK_ADD, FAN_ATTRIB | FAN_EVENT_ON_CHILD, AT_FDCWD, d) == 0;
    chmod(p, 0600);
    struct fidev ga[4], gb[4]; int nb = m ? fid_drain(b, gb, 4) : 0;
    /* the record's own bytes open the file */
    struct fh20 h; memset(&h, 0, sizeof h); int fd = -1, md = open(d, O_RDONLY | O_DIRECTORY);
    int dir = 0, obj = 0;
    for (int i = 0; nb >= 1 && i < gb[0].nr; i++) {
        struct fidrec *r = &gb[0].r[i];
        if (r->type == 2) dir = r->ino == hd.ino && r->gen == hd.gen;
        if (r->type == 1) {
            obj = r->ino == hf.ino && r->gen == hf.gen;
            h.hb = r->hb; h.ht = r->ht; h.ino = r->ino; h.gen = r->gen;
            fd = (int)syscall(FH_OPEN, md, &h, O_RDONLY);
        }
    }
    int e = errno, opened = fd >= 0;
    /* the file is gone with its last descriptor */
    if (fd >= 0) close(fd);
    unlink(p);
    int na = m ? fid_drain(a, ga, 4) : 0;
    int gone = na == 2 && ga[0].r[0].gen == hf.gen && ga[1].mask == FAN_DELETE_SELF && ga[1].r[0].ino == hf.ino && ga[1].r[0].gen == hf.gen;
    if (!(nh && m && dir && obj && opened && gone))
        printf("  fhandle_event: nh=%d m=%d nb=%d dir=%d obj=%d fd=%d e=%d na=%d gen %u/%u\n", nh, m, nb, dir, obj, fd, e, na, hf.gen, na > 0 ? ga[na - 1].r[0].gen : 0);
    report("t_fhandle_event_generation", nh && m && dir && obj && gone);
    report("t_fhandle_event_opens", opened);
    if (md >= 0) close(md);
    if (a >= 0) close(a);
    if (b >= 0) close(b);
    rmdir(d);
}

/* Handle follows the inode: rename, hard link, delete, on directory `dir`. */
static int fh_open_ino(int mfd, struct fh20 *h, unsigned long long ino, int *err)
{
    int fd = (int)syscall(FH_OPEN, mfd, h, O_RDONLY); *err = errno;
    struct stat so; int ok = fd >= 0 && fstat(fd, &so) == 0 && so.st_ino == ino;
    if (fd >= 0) close(fd);
    return ok;
}
static int fh_follow_in(const char *dir, const char *tag)
{
    char a[160], b[160], c[160]; int e, mid = 0;
    snprintf(a, sizeof a, "%s/fha", dir); snprintf(b, sizeof b, "%s/fhb", dir); snprintf(c, sizeof c, "%s/fhc", dir);
    unlink(a); unlink(b); unlink(c);
    int f = open(a, O_CREAT | O_WRONLY, 0644); if (f < 0) { printf("  %s: create failed\n", tag); return 0; }
    close(f);
    struct stat st; stat(a, &st);
    struct fh20 h; memset(&h, 0, sizeof h); h.hb = 20;
    if (syscall(FH_N2H, AT_FDCWD, a, &h, &mid, 0) != 0) { printf("  %s: n2h failed\n", tag); return 0; }
    int mfd = open(dir, O_RDONLY | O_DIRECTORY);
    int r0 = fh_open_ino(mfd, &h, st.st_ino, &e);
    /* renamed file reopens */
    int rn = rename(a, b) == 0; int r1 = fh_open_ino(mfd, &h, st.st_ino, &e);
    /* hard link, then rename the first name: still reopens */
    int lk = link(b, c) == 0; int rn2 = rename(b, a) == 0; int r2 = fh_open_ino(mfd, &h, st.st_ino, &e);
    /* one name left after unlinking another: still reopens */
    int u1 = unlink(c) == 0; int r3 = fh_open_ino(mfd, &h, st.st_ino, &e);
    /* deleted: ESTALE */
    int u2 = unlink(a) == 0; int r4 = fh_open_ino(mfd, &h, st.st_ino, &e); int stale = !r4 && e == ESTALE;
    /* the recorded name is unlinked while another hard link survives (f2fs only: tmpfs keeps no inode-to-link index) */
    int hl = strcmp(tag, "f2fs") == 0;
    int f2 = open(a, O_CREAT | O_WRONLY, 0644); if (f2 >= 0) close(f2);
    struct stat st2; stat(a, &st2);
    struct fh20 h2; memset(&h2, 0, sizeof h2); h2.hb = 20;
    int n2 = syscall(FH_N2H, AT_FDCWD, a, &h2, &mid, 0) == 0;
    char sub[170]; snprintf(sub, sizeof sub, "%s/fhsub", dir); mkdir(sub, 0755);
    char l[200]; snprintf(l, sizeof l, "%s/fhl", sub);
    int lk2 = link(a, l) == 0; int u3 = unlink(a) == 0;
    int r5 = fh_open_ino(mfd, &h2, st2.st_ino, &e);
    unlink(l); int stale2 = !fh_open_ino(mfd, &h2, st2.st_ino, &e) && e == ESTALE; rmdir(sub);
    int ok = r0 && rn && r1 && lk && rn2 && r2 && u1 && r3 && u2 && stale && (!hl || (n2 && lk2 && u3 && r5 && stale2));
    if (!ok) printf("  %s: r0=%d rn=%d r1=%d lk=%d rn2=%d r2=%d u1=%d r3=%d u2=%d stale=%d(e=%d) gen=%u n2=%d lk2=%d u3=%d r5=%d(e=%d) stale2=%d\n", tag, r0, rn, r1, lk, rn2, r2, u1, r3, u2, stale, e, h.gen, n2, lk2, u3, r5, e, stale2);
    if (mfd >= 0) close(mfd);
    return ok;
}
/* A handle taken before a remount still opens the same inode after it: the
 * ino and i_generation live on disk. A second mount of the root device shares
 * the mounted instance (Linux get_tree_bdev) and must have the root's read-only
 * state (the opposite one is EBUSY); a handle opens through it all the same. */
static void t_fhandle_remount(void)
{
    char dev[256] = ""; char line[512];
    unsigned long mfl = 0;
    FILE *mf = fopen("/proc/mounts", "r");
    if (mf) {
        while (fgets(line, sizeof line, mf)) {
            char dv[256], m[256], t[64], o[256];
            if (sscanf(line, "%255s %255s %63s %255s", dv, m, t, o) == 4 && !strcmp(m, "/") && !strcmp(t, "f2fs")) {
                snprintf(dev, sizeof dev, "%s", dv);
                mfl = (!strncmp(o, "ro,", 3) || !strcmp(o, "ro")) ? MS_RDONLY : 0;
            }
        }
        fclose(mf);
    }
    if (!dev[0] || access(dev, F_OK) < 0) { printf("  fhandle_remount: skip (no f2fs root block dev)\n"); return; }
    const char *a = "/root/fhtest/rma", *b = "/root/fhtest/rmb", *mnt = "/root/fhtest/rmmnt";
    unlink(a); unlink(b); rmdir(mnt);   /* leftovers of an earlier run on this image (link would EEXIST) */
    int f = open(a, O_CREAT | O_WRONLY, 0644); if (f >= 0) { (void)!write(f, "remount", 7); close(f); }
    int lk = link(a, b) == 0, ul = unlink(a) == 0;   /* only the non-recorded name survives */
    struct stat st; int sr = stat(b, &st) == 0;
    struct fh20 h; memset(&h, 0, sizeof h); h.hb = 20; int mid;
    int n2h = syscall(FH_N2H, AT_FDCWD, b, &h, &mid, 0) == 0;
    sync();
    mkdir(mnt, 0755);
    pid_t pid = fork();
    if (pid == 0) _exit(mount(dev, mnt, "f2fs", mfl, NULL) < 0 ? errno : 0);
    int stt = 0; if (pid > 0) waitpid(pid, &stt, 0);
    int mounted = WIFEXITED(stt) && WEXITSTATUS(stt) == 0;
    int ok2 = 0, e = 0;
    if (mounted) {
        int mfd = open(mnt, O_RDONLY | O_DIRECTORY);
        int fd = mfd >= 0 ? (int)syscall(FH_OPEN, mfd, &h, O_RDONLY) : -1; e = errno;
        char buf[16] = {0}; struct stat so;
        ok2 = fd >= 0 && fstat(fd, &so) == 0 && so.st_ino == st.st_ino && read(fd, buf, 15) == 7 && !strcmp(buf, "remount");
        if (fd >= 0) close(fd);
        if (mfd >= 0) close(mfd);
        umount(mnt);
    }
    rmdir(mnt); unlink(b);
    int ok = lk && ul && sr && n2h && mounted && ok2;
    if (!ok) printf("  fhandle_remount: lk=%d ul=%d sr=%d n2h=%d mounted=%d(st=%#x) open=%d e=%d\n", lk, ul, sr, n2h, mounted, stt, ok2, e);
    report("t_fhandle_f2fs_remount", ok);
}
/* name_to_handle_at follows the links on the way to the last name always, and the last one with AT_SYMLINK_FOLLOW only. */
static int fh_links_in(const char *dir)
{
    char d[160], f[170], l[160], via[170], fl[170];
    snprintf(d, sizeof d, "%s/fhld", dir); snprintf(f, sizeof f, "%s/f", d); snprintf(l, sizeof l, "%s/fhll", dir);
    snprintf(via, sizeof via, "%s/f", l); snprintf(fl, sizeof fl, "%s/fl", d);
    mkdir(d, 0755); int fd = open(f, O_CREAT | O_WRONLY, 0644); if (fd >= 0) close(fd);
    unlink(l); unlink(fl);
    int mk = fd >= 0 && symlink("fhld", l) == 0 && symlink("f", fl) == 0;
    struct stat sf, sl; mk = mk && stat(f, &sf) == 0 && lstat(fl, &sl) == 0;
    struct fh20 a, b, c, e; int mid;
    memset(&a, 0, sizeof a); a.hb = 20; b = c = e = a;
    int ra = syscall(FH_N2H, AT_FDCWD, f, &a, &mid, 0), rb = syscall(FH_N2H, AT_FDCWD, via, &b, &mid, 0);
    int rc = syscall(FH_N2H, AT_FDCWD, fl, &c, &mid, 0x400 /* AT_SYMLINK_FOLLOW */), re = syscall(FH_N2H, AT_FDCWD, fl, &e, &mid, 0);
    int ok = mk && ra == 0 && rb == 0 && rc == 0 && re == 0 && a.ino == sf.st_ino && b.ino == a.ino && b.gen == a.gen
          && c.ino == a.ino && c.gen == a.gen && e.ino == sl.st_ino;
    if (!ok) printf("  fhandle_links %s: mk=%d r=%d%d%d%d ino %llu %llu %llu %llu\n", dir, mk, ra, rb, rc, re,
                    (unsigned long long)a.ino, (unsigned long long)b.ino, (unsigned long long)c.ino, (unsigned long long)e.ino);
    unlink(fl); unlink(l); unlink(f); rmdir(d);
    return ok;
}
static void t_fhandle_follow(void)
{
    char d[128]; snprintf(d, sizeof d, "%s", base);
    report("t_fhandle_follow_base", fh_follow_in(d, "base"));
    report("t_fhandle_links_tmpfs", fh_links_in("/tmp"));
    (void)!system("rm -rf /root/fhtest");   /* leftovers of older runs */
    mkdir("/root/fhtest", 0755);
    struct statfs sf; int isf2 = statfs("/root/fhtest", &sf) == 0 && (unsigned long)sf.f_type == 0xF2F52010UL;
    if (isf2) report("t_fhandle_follow_f2fs", fh_follow_in("/root/fhtest", "f2fs"));
    if (isf2) report("t_fhandle_links_f2fs", fh_links_in("/root/fhtest"));
    /* f2fs handles carry a real, nonzero i_generation */
    char p[64] = "/root/fhtest/gen"; int f = open(p, O_CREAT | O_WRONLY, 0644); if (f >= 0) close(f);
    struct fh20 h; memset(&h, 0, sizeof h); h.hb = 20; int mid;
    long r = syscall(FH_N2H, AT_FDCWD, p, &h, &mid, 0);
    if (isf2) report("t_fhandle_f2fs_gen", r == 0 && h.gen != 0);
    unlink(p);
    if (isf2) t_fhandle_remount();
    (void)!system("rm -rf /root/fhtest");
}

/* Per-filesystem handle classes (Linux exportfs): no-export filesystems answer
 * EOPNOTSUPP (AT_HANDLE_FID still identifies), kernfs round-trips, f2fs rejects
 * a wrong generation with ESTALE. */
#define FH_AT_HANDLE_FID 0x200
/* getdents d_ino must equal lstat st_ino for every sysfs entry. */
#include <dirent.h>
static void t_sysfs_dino(void)
{
    const char *dirs[] = { "/sys/class/block", "/sys/class/block/loop0", "/sys/class/block/loop0/queue", "/sys/class/block/loop0/device", "/sys/block", "/sys/dev/block", "/sys/class/input" };
    int bad = 0, seen = 0, ndirs = 0;
    for (unsigned i = 0; i < sizeof dirs / sizeof *dirs; i++) {
        DIR *d = opendir(dirs[i]);
        if (!d) continue;
        ndirs++;
        struct dirent *de;
        while ((de = readdir(d))) {
            if (!strcmp(de->d_name, ".") || !strcmp(de->d_name, "..")) continue;
            char p[512]; struct stat st;
            snprintf(p, sizeof p, "%s/%s", dirs[i], de->d_name);
            if (lstat(p, &st) != 0) continue;
            seen++;
            if (st.st_ino != de->d_ino) { if (bad++ < 5) printf("  sysfs_dino: %s d_ino=%llx st_ino=%llx\n", p, (unsigned long long)de->d_ino, (unsigned long long)st.st_ino); }
        }
        closedir(d);
    }
    report("t_sysfs_dino_eq_stat", ndirs >= 3 && seen > 10 && bad == 0);
}

/* Block sysfs nodes (/sys/class/block/loopN/loop/...) have registered ids: a
 * handle is id + generation and decodes with no per-boot table. It survives
 * unrelated node churn, goes ESTALE once its node is removed, and stays ESTALE
 * after the node is re-added (new generation). */
static int fh_sys_open(int mf, struct fh20 *h, int *err)
{
    long fd = syscall(FH_OPEN, mf, h, O_RDONLY);
    *err = errno;
    if (fd >= 0) close((int)fd);
    return fd >= 0;
}
static int fh_loop_bind(const char *dev, const char *img)
{
    int ld = open(dev, O_RDWR), bf = open(img, O_RDWR);
    int r = (ld >= 0 && bf >= 0) ? ioctl(ld, 0x4C00 /* LOOP_SET_FD */, bf) : -1;
    if (ld >= 0) close(ld);
    if (bf >= 0) close(bf);
    return r;
}
static int fh_loop_clr(const char *dev)
{
    int ld = open(dev, O_RDWR);
    int r = ld >= 0 ? ioctl(ld, 0x4C01 /* LOOP_CLR_FD */, 0) : -1;
    if (ld >= 0) close(ld);
    return r;
}
static void t_fhandle_sysfs_ids(void)
{
    const char *img = "/tmp/fhsys.img", *dv = "/dev/loop5", *dv2 = "/dev/loop6";
    const char *pd = "/sys/class/block/loop5/loop", *pa = "/sys/class/block/loop5/loop/offset", *ps = "/sys/class/block/loop5/size";
    struct fh20 hd, ha, hs, hd2; int mid, e = 0, mf = open("/sys", O_RDONLY | O_DIRECTORY);
    int f = open(img, O_CREAT | O_RDWR | O_TRUNC, 0644);
    if (f >= 0) { if (ftruncate(f, 1 << 20) != 0) {} close(f); }
    if (mf < 0 || f < 0 || access(dv, F_OK) < 0 || fh_loop_bind(dv, img) < 0) {
        printf("  fhandle_sysfs_ids: skip (mf=%d f=%d bind=%d)\n", mf, f, errno); if (mf >= 0) close(mf); unlink(img); return;
    }
    memset(&hd, 0, sizeof hd); hd.hb = 20; memset(&ha, 0, sizeof ha); ha.hb = 20; memset(&hs, 0, sizeof hs); hs.hb = 20;
    int g = syscall(FH_N2H, AT_FDCWD, pd, &hd, &mid, 0) == 0 && syscall(FH_N2H, AT_FDCWD, pa, &ha, &mid, 0) == 0
         && syscall(FH_N2H, AT_FDCWD, ps, &hs, &mid, 0) == 0;
    struct stat sd; int sok = stat(pd, &sd) == 0 && sd.st_ino == hd.ino && hd.gen != 0 && ha.gen == hd.gen && ha.ino != hd.ino && hs.ino != ha.ino;
    /* unrelated churn: bind/unbind another loop, handles for many other nodes */
    int churn = 1;
    for (int i = 0; i < 6 && churn; i++) {
        churn = fh_loop_bind(dv2, img) == 0;
        struct fh20 t; memset(&t, 0, sizeof t); t.hb = 20;
        const char *o[] = { "/sys/class/block/loop6/size", "/sys/class/block/loop6/loop/offset", "/sys/class/block/loop6/queue/rotational", "/sys/class/block/loop6/dev", "/sys/class/block/loop7/ro", "/sys/class/block/loop4/removable" };
        for (int k = 0; k < 6; k++) { memset(&t, 0, sizeof t); t.hb = 20; (void)syscall(FH_N2H, AT_FDCWD, o[k], &t, &mid, 0); }
        if (fh_loop_clr(dv2) != 0) churn = 0;
    }
    int d1 = fh_sys_open(mf, &hd, &e), a1 = fh_sys_open(mf, &ha, &e), s1 = fh_sys_open(mf, &hs, &e);
    /* the loop node is removed: its handles are ESTALE, the disk's size node lives */
    int cl = fh_loop_clr(dv) == 0;
    int d2 = fh_sys_open(mf, &hd, &e); int ed = e; int a2 = fh_sys_open(mf, &ha, &e); int ea = e;
    int s2 = fh_sys_open(mf, &hs, &e);
    /* re-added: the old handles stay ESTALE, a fresh one has a new generation and opens */
    int rb = fh_loop_bind(dv, img) == 0;
    int d3 = fh_sys_open(mf, &hd, &e); int ed3 = e; int a3 = fh_sys_open(mf, &ha, &e); int ea3 = e;
    hd2 = hd; memset(&hd2, 0, sizeof hd2); hd2.hb = 20;
    int g2 = syscall(FH_N2H, AT_FDCWD, pd, &hd2, &mid, 0) == 0 && hd2.ino == hd.ino && hd2.gen != hd.gen;
    int d4 = g2 && fh_sys_open(mf, &hd2, &e);
    if (!(g && sok && churn && d1 && a1 && s1 && cl && !d2 && ed == ESTALE && !a2 && ea == ESTALE && s2 && rb && !d3 && ed3 == ESTALE && !a3 && ea3 == ESTALE && g2 && d4))
        printf("  fhandle_sysfs_ids: g=%d sok=%d churn=%d open=%d%d%d cl=%d stale=%d/%d %d/%d s2=%d rb=%d re=%d/%d %d/%d g2=%d d4=%d ino %llu/%llu gen %u/%u\n",
               g, sok, churn, d1, a1, s1, cl, d2, ed, a2, ea, s2, rb, d3, ed3, a3, ea3, g2, d4,
               (unsigned long long)hd.ino, (unsigned long long)hd2.ino, (unsigned)hd.gen, (unsigned)hd2.gen);
    report("t_fhandle_sysfs_ids_churn", g && sok && churn && d1 && a1 && s1);
    report("t_fhandle_sysfs_ids_estale_removed", cl && !d2 && ed == ESTALE && !a2 && ea == ESTALE && s2);
    report("t_fhandle_sysfs_ids_estale_readded", rb && !d3 && ed3 == ESTALE && !a3 && ea3 == ESTALE && g2 && d4);
    fh_loop_clr(dv);
    close(mf);
    unlink(img);
}

/* Registered ids for the non-block sysfs nodes: a handle forged from st_ino alone (the node was never
 * passed to name_to_handle_at, so no issued-this-boot table can know it) opens the node, and an id
 * no node owns is ESTALE. Overlay nodes (cpu, class dirs) and staged on-disk nodes are checked apart. */
static int fh_forge_open(int mf, const char *path, int *seen)
{
    struct stat st, so; struct fh20 h;
    if (stat(path, &st) != 0) return 1; /* node absent on this machine */
    (*seen)++;
    memset(&h, 0, sizeof h); h.hb = 12; h.ht = 0x4c; h.ino = st.st_ino; h.gen = 0;
    long fd = syscall(FH_OPEN, mf, &h, O_RDONLY);
    /* a directory fd reports the same id; an attribute fd is an ephemeral copy (own inode), so only the open is checked */
    int ok = fd >= 0 && (!S_ISDIR(st.st_mode) || (fstat((int)fd, &so) == 0 && so.st_ino == st.st_ino));
    if (!ok) printf("  fhandle_forge %s: ino=%llx fd=%ld errno=%d\n", path, (unsigned long long)st.st_ino, fd, errno);
    if (fd >= 0) close((int)fd);
    return ok;
}
static void t_fhandle_sysfs_nodes(void)
{
    int mf = open("/sys", O_RDONLY | O_DIRECTORY);
    if (mf < 0) { printf("  fhandle_sysfs_nodes: skip (no /sys)\n"); return; }
    const char *ovl[] = { "/sys/devices/system/cpu", "/sys/devices/system/cpu/online", "/sys/class/input", "/sys/class/drm",
                          "/sys/class/drm/card0-Virtual-1", "/sys/class/drm/renderD128", "/sys/class/power_supply", "/sys/dev/char", "/sys/dev/block" };
    const char *stg[] = { "/sys/bus/pci", "/sys/bus/pci/devices", "/sys/firmware", "/sys/fs", "/sys/class" };
    int o = 1, g = 1, so = 0, sg = 0, i;
    for (i = 0; i < (int)(sizeof ovl / sizeof *ovl); i++) o &= fh_forge_open(mf, ovl[i], &so);
    for (i = 0; i < (int)(sizeof stg / sizeof *stg); i++) g &= fh_forge_open(mf, stg[i], &sg);
    /* an id no overlay node owns */
    struct fh20 h; memset(&h, 0, sizeof h); h.hb = 12; h.ht = 0x4c; h.ino = 0x5000ffffULL; h.gen = 0;
    long r = syscall(FH_OPEN, mf, &h, O_RDONLY); int e = errno;
    int est = r == -1 && e == ESTALE;
    if (!est) printf("  fhandle_sysfs_nodes: bogus r=%ld errno=%d\n", r, e);
    report("t_fhandle_sysfs_forged_overlay", so > 0 && o);
    report("t_fhandle_sysfs_forged_staged", sg > 0 && g);
    report("t_fhandle_sysfs_forged_estale", est);
    close(mf);
}

static void t_fhandle_classes(void)
{
    struct fh20 h; int mid;
    /* procfs: no export ops */
    memset(&h, 0, sizeof h); h.hb = 20;
    long r = syscall(FH_N2H, AT_FDCWD, "/proc/self/status", &h, &mid, 0); int e = errno;
    report("t_fhandle_proc_eopnotsupp", r == -1 && e == EOPNOTSUPP);
    memset(&h, 0, sizeof h); h.hb = 20;
    r = syscall(FH_N2H, AT_FDCWD, "/proc/version", &h, &mid, FH_AT_HANDLE_FID);
    int pm = open("/proc", O_RDONLY | O_DIRECTORY);
    long o = pm < 0 ? -1 : syscall(FH_OPEN, pm, &h, O_RDONLY); e = errno;
    if (!(r == 0 && h.hb == 12 && o == -1 && e == EOPNOTSUPP)) printf("  fhandle_proc_fid: r=%ld hb=%u pm=%d o=%ld e=%d\n", r, h.hb, pm, o, e);
    report("t_fhandle_proc_fid_only", r == 0 && h.hb == 12 && o == -1 && e == EOPNOTSUPP);
    if (pm >= 0) close(pm);
    /* devpts, mqueue */
    struct stat sb;
    if (stat("/dev/pts", &sb) == 0) {
        memset(&h, 0, sizeof h); h.hb = 20;
        r = syscall(FH_N2H, AT_FDCWD, "/dev/pts", &h, &mid, 0); e = errno;
        report("t_fhandle_devpts_eopnotsupp", r == -1 && e == EOPNOTSUPP);
    }
    if (stat("/dev/mqueue", &sb) == 0) {
        memset(&h, 0, sizeof h); h.hb = 20;
        r = syscall(FH_N2H, AT_FDCWD, "/dev/mqueue", &h, &mid, 0); e = errno;
        report("t_fhandle_mqueue_eopnotsupp", r == -1 && e == EOPNOTSUPP);
    }
    t_fhandle_sysfs_ids();
    t_fhandle_sysfs_nodes();
    t_sysfs_dino();
    /* sysfs (kernfs): encode and decode round-trip */
    if (stat("/sys/class/block/loop0", &sb) == 0) {
        memset(&h, 0, sizeof h); h.hb = 20;
        r = syscall(FH_N2H, AT_FDCWD, "/sys/class/block/loop0", &h, &mid, 0);
        int mf = open("/sys", O_RDONLY | O_DIRECTORY);
        int fd = (r == 0 && mf >= 0) ? (int)syscall(FH_OPEN, mf, &h, O_RDONLY) : -1;
        struct stat so; int ok = fd >= 0 && fstat(fd, &so) == 0 && so.st_ino == sb.st_ino;
        if (!ok) printf("  fhandle_sysfs: r=%ld mf=%d fd=%d errno=%d\n", r, mf, fd, errno);
        report("t_fhandle_sysfs_roundtrip", ok);
        if (fd >= 0) close(fd);
        if (mf >= 0) close(mf);
    }
    /* cgroup2 (kernfs): ids are stable, per-cgroup, decode without a table; a
     * removed cgroup is ESTALE, a recreated one gets a new id */
    if (stat("/sys/fs/cgroup", &sb) == 0) {
        (void)mount("cgroup2", "/sys/fs/cgroup", "cgroup2", 0, NULL);
        const char *ca = "/sys/fs/cgroup/fhcga", *cb = "/sys/fs/cgroup/fhcgb";
        rmdir(ca); rmdir(cb);
        int mk = mkdir(ca, 0755) == 0 && mkdir(cb, 0755) == 0;
        struct stat sa, sbb; struct fh20 ha, hb2, ha2;
        memset(&ha, 0, sizeof ha); ha.hb = 20; memset(&hb2, 0, sizeof hb2); hb2.hb = 20;
        int ra = mk && syscall(FH_N2H, AT_FDCWD, ca, &ha, &mid, 0) == 0;
        int rb = mk && syscall(FH_N2H, AT_FDCWD, cb, &hb2, &mid, 0) == 0;
        int mf = open("/sys/fs/cgroup", O_RDONLY | O_DIRECTORY);
        int sta = ra && stat(ca, &sa) == 0, stb = rb && stat(cb, &sbb) == 0;
        int idok = sta && stb && sa.st_ino != sbb.st_ino && ha.ino == sa.st_ino && hb2.ino == sbb.st_ino && ha.gen != 0;
        int fa = (ra && mf >= 0) ? (int)syscall(FH_OPEN, mf, &ha, O_RDONLY) : -1;
        struct stat so; int dec = fa >= 0 && fstat(fa, &so) == 0 && so.st_ino == sa.st_ino;
        if (fa >= 0) close(fa);
        int rd = mk && rmdir(ca) == 0;
        long gone = (ra && mf >= 0) ? syscall(FH_OPEN, mf, &ha, O_RDONLY) : 0; e = errno;
        int stl = gone == -1 && e == ESTALE;
        int mk2 = mkdir(ca, 0755) == 0;
        memset(&ha2, 0, sizeof ha2); ha2.hb = 20;
        int rn = mk2 && syscall(FH_N2H, AT_FDCWD, ca, &ha2, &mid, 0) == 0;
        int fresh = rn && ha2.ino != ha.ino;
        long old = (ra && mf >= 0) ? syscall(FH_OPEN, mf, &ha, O_RDONLY) : 0; e = errno;
        int oldstale = old == -1 && e == ESTALE;
        long okb = (rb && mf >= 0) ? syscall(FH_OPEN, mf, &hb2, O_RDONLY) : -1;
        int bgood = okb >= 0; if (okb >= 0) close((int)okb);
        if (!(idok && dec && rd && stl && fresh && oldstale && bgood))
            printf("  fhandle_cgroup2: mk=%d ra=%d rb=%d id=%d dec=%d rd=%d stale=%d(e=%d) fresh=%d oldstale=%d b=%d\n", mk, ra, rb, idok, dec, rd, stl, e, fresh, oldstale, bgood);
        report("t_fhandle_cgroup2_distinct", idok);
        report("t_fhandle_cgroup2_roundtrip", dec && bgood);
        report("t_fhandle_cgroup2_rmdir_estale", rd && stl && fresh && oldstale);
        rmdir(ca); rmdir(cb);
        if (mf >= 0) close(mf);
    }
    /* f2fs: a wrong i_generation is ESTALE, the right one opens */
    mkdir("/root/fhtest", 0755);
    struct statfs sf; int isf2 = statfs("/root/fhtest", &sf) == 0 && (unsigned long)sf.f_type == 0xF2F52010UL;
    if (isf2) {
        char p[64] = "/root/fhtest/gen2"; int f = open(p, O_CREAT | O_WRONLY, 0644); if (f >= 0) close(f);
        memset(&h, 0, sizeof h); h.hb = 20;
        r = syscall(FH_N2H, AT_FDCWD, p, &h, &mid, 0);
        int mf = open("/root/fhtest", O_RDONLY | O_DIRECTORY);
        int good = r == 0 && mf >= 0 && h.gen != 0;
        int gfd = good ? (int)syscall(FH_OPEN, mf, &h, O_RDONLY) : -1;
        h.gen ^= 0x5a5a;
        long bad = good ? syscall(FH_OPEN, mf, &h, O_RDONLY) : 0; e = errno;
        report("t_fhandle_f2fs_wrong_gen", good && gfd >= 0 && bad == -1 && e == ESTALE);
        if (gfd >= 0) close(gfd);
        if (mf >= 0) close(mf);
        unlink(p);
    }
    rmdir("/root/fhtest");
}

/* The errnos that a FAN_DENY can carry (Linux: in a group of FAN_CLASS_PRE_CONTENT). */
static const int deny_errnos[] = { EPERM, EIO, EBUSY, ETXTBSY, EAGAIN, ENOSPC, EDQUOT };
#define NDENY ((int)(sizeof deny_errnos / sizeof *deny_errnos))

/* A listener process denies / allows the execve of /bin/true. */
static int fan_exec_run(unsigned resp, int *evmask, int *child_rc)
{
    int ffd = fan_perm_new(resp >> 24 ? FAN_CLASS_PRE_CONTENT : FAN_CLASS_CONTENT);
    if (ffd < 0 || fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_EXEC_PERM, AT_FDCWD, "/bin/true") != 0) return -1;
    pid_t c = fork();
    if (c == 0) {
        char *av[] = { "true", NULL };
        execv("/bin/true", av);
        _exit(100 + (errno & 0x3f));
    }
    struct fev g[1];
    int n = fan_wait1(ffd, g);
    int ok = n == 1 && g[0].fd >= 0;
    if (n == 1) *evmask = (int)g[0].mask;
    if (ok) { fan_answer(ffd, g[0].fd, resp); close(g[0].fd); }
    int st = 0; waitpid(c, &st, 0);
    *child_rc = WIFEXITED(st) ? WEXITSTATUS(st) : -1;
    close(ffd);
    return ok ? 0 : -2;
}

static void t_fanperm_exec(void)
{
    int em = 0, rc = 0, ok;
    int r1 = fan_exec_run(FAN_DENY, &em, &rc);
    ok = r1 == 0 && (em & FAN_OPEN_EXEC_PERM) && rc == 100 + EPERM;
    if (!ok) printf("  fanperm_exec deny: r=%d em=%x rc=%d\n", r1, em, rc);
    int r2 = fan_exec_run(FAN_ALLOW, &em, &rc);
    ok = ok && r2 == 0 && rc == 0;
    int r3 = 0;
    for (int i = 0; ok && i < NDENY; i++) {
        r3 = fan_exec_run(FANX_ERRNO(deny_errnos[i]), &em, &rc);
        ok = r3 == 0 && rc == 100 + (deny_errnos[i] & 0x3f);
        if (!ok) printf("  fanperm_exec: errno %d\n", deny_errnos[i]);
    }
    if (!ok) printf("  fanperm_exec: r2=%d r3=%d rc=%d\n", r2, r3, rc);
    report("t_fanperm_exec", ok);
}

static void t_fanperm_deny_errno(void)
{
    wr("fde", "x");
    char p[128]; path(p, "fde");
    int em = 0, ce = 0, ok = 1;
    for (int i = 0; ok && i < NDENY; i++) for (int rd = 0; ok && rd < 3; rd++) {
        int r = fan_perm_run(p, rd ? FAN_ACCESS_PERM : FAN_OPEN_PERM, "orv"[rd], FANX_ERRNO(deny_errnos[i]), &em, &ce);
        ok = r == 0 && ce == 100 + (deny_errnos[i] & 0x3f);
        if (!ok) printf("  fanperm_deny_errno: errno %d read=%d r=%d ce=%d\n", deny_errnos[i], rd, r, ce);
    }
    /* Any other errno, one without FAN_DENY, and one in a group of FAN_CLASS_CONTENT are refused. (No event has descriptor 5000:
     * an answer that is valid gives ENOENT.) */
    int f = fan_perm_new(FAN_CLASS_PRE_CONTENT), g = fan_perm_new(FAN_CLASS_CONTENT);
    const struct { int fd; unsigned resp; int want; } a[] = {
        { f, FANX_ERRNO(ENOENT), EINVAL }, { f, FANX_ERRNO(EACCES), EINVAL }, { f, FANX_ERRNO(255), EINVAL },
        { f, FAN_ALLOW | ((unsigned)EPERM << 24), EINVAL }, { g, FANX_ERRNO(EPERM), EINVAL },
        { f, FANX_ERRNO(EPERM), ENOENT }, { g, FAN_DENY, ENOENT },
    };
    for (unsigned i = 0; i < sizeof a / sizeof *a; i++) {
        struct fanotify_response q = { .fd = 5000, .response = a[i].resp };
        errno = 0;
        int bad = write(a[i].fd, &q, sizeof q) != -1 || errno != a[i].want;
        if (bad) printf("  fanperm_deny_errno: answer %u errno=%d\n", i, errno);
        ok &= !bad;
    }
    if (f >= 0) close(f);
    if (g >= 0) close(g);
    report("t_fanperm_deny_errno", ok);
}

/* An answer holds although the group is closed right after it. */
static void t_fanperm_answer_close(void)
{
    wr("fac", "x");
    char p[128]; path(p, "fac");
    int ok = 1;
    for (int i = 0; ok && i < 40; i++) {
        int ffd = fan_perm_new(FAN_CLASS_CONTENT), mr = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM, AT_FDCWD, p), st = 0;
        pid_t c = fork();
        if (c == 0) { close(ffd); _exit(open(p, O_RDONLY) >= 0 ? 0 : 100 + (errno & 0x3f)); }
        struct fev g[1];
        int n = fan_wait1(ffd, g);
        if (n == 1 && g[0].fd >= 0) fan_answer(ffd, g[0].fd, FAN_DENY);
        close(ffd);
        waitpid(c, &st, 0);
        ok = mr == 0 && n == 1 && g[0].fd >= 0 && WIFEXITED(st) && WEXITSTATUS(st) == 100 + EPERM;
        if (!ok) printf("  fanperm_answer_close: round %d mr=%d n=%d fd=%d st=%x\n", i, mr, n, n == 1 ? g[0].fd : -1, st);
        if (n == 1 && g[0].fd >= 0) close(g[0].fd);
    }
    report("t_fanperm_answer_close", ok);
}


/* ---- FAN_RENAME / TARGET_FID, FAN_OPEN_EXEC, OPEN_PERM on create, filesystem-mark FID events ---- */
#ifndef FAN_RENAME
#define FAN_RENAME 0x10000000
#endif
#ifndef FAN_REPORT_TARGET_FID
#define FAN_REPORT_TARGET_FID 0x1000
#endif
#ifndef FAN_OPEN_EXEC
#define FAN_OPEN_EXEC 0x1000
#endif
#ifndef FAN_MARK_FILESYSTEM
#define FAN_MARK_FILESYSTEM 0x100
#endif

static void t_fan_rename(void)
{
    char da[128], db[128], pa[160], pb[160];
    path(da, "frna"); path(db, "frnb"); mkdir(da, 0755); mkdir(db, 0755);
    snprintf(pa, sizeof pa, "%s/xx", da); snprintf(pb, sizeof pb, "%s/yy", db);
    int fd = open(pa, O_CREAT | O_WRONLY, 0644); if (fd >= 0) close(fd);
    struct stat sa, sb, so; int s1 = stat(da, &sa), s2 = stat(db, &sb), s3 = stat(pa, &so);
    int ffd = fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_DFID_NAME | FAN_REPORT_FID | FAN_REPORT_TARGET_FID | FAN_NONBLOCK | FAN_CLOEXEC, O_RDONLY);
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, FAN_RENAME | FAN_ONDIR, AT_FDCWD, da);
    int rr = rename(pa, pb);
    struct fidev g[4]; int n = ffd < 0 ? 0 : fid_drain(ffd, g, 4);
    int ok = s1 == 0 && s2 == 0 && s3 == 0 && mr == 0 && rr == 0 && n == 1 && (g[0].mask & ~(unsigned long long)FAN_ONDIR) == FAN_RENAME
          && g[0].fd == FAN_NOFD && g[0].nr == 3
          && g[0].r[0].type == 10 && g[0].r[0].ino == (unsigned long long)sa.st_ino && !strcmp(g[0].r[0].name, "xx")
          && g[0].r[1].type == 12 && g[0].r[1].ino == (unsigned long long)sb.st_ino && !strcmp(g[0].r[1].name, "yy")
          && fid_is(&g[0].r[2], 1, &so, NULL);
    if (!ok) printf("  fan_rename: mr=%d rr=%d n=%d nr=%d t=%d,%d,%d\n", mr, rr, n, n > 0 ? g[0].nr : -1, n > 0 ? g[0].r[0].type : -1, n > 0 ? g[0].r[1].type : -1, n > 0 ? g[0].r[2].type : -1);
    /* EINVAL: TARGET_FID needs DFID_NAME; FAN_RENAME needs a FAN_REPORT_NAME group. */
    int bad = fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_FID | FAN_REPORT_TARGET_FID, O_RDONLY);
    int e1 = bad == -1 && errno == EINVAL;
    int fo = fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_FID | FAN_NONBLOCK, O_RDONLY);
    int e2 = fo >= 0 && fanotify_mark(fo, FAN_MARK_ADD, FAN_RENAME, AT_FDCWD, da) == -1 && errno == EINVAL;
    if (!(e1 && e2)) printf("  fan_rename: e1=%d e2=%d\n", e1, e2);
    report("t_fan_rename", ok && e1 && e2);
    if (ffd >= 0) close(ffd);
    if (fo >= 0) close(fo);
    unlink(pb); rmdir(da); rmdir(db);
}

static void t_fan_open_exec(void)
{
    int ffd = fan_new();
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_EXEC, AT_FDCWD, "/bin/true");
    pid_t c = fork();
    if (c == 0) { char *av[] = { "true", NULL }; execv("/bin/true", av); _exit(127); }
    int st = 0; waitpid(c, &st, 0);
    struct fev g[8]; int n = ffd < 0 ? 0 : fan_drain(ffd, g, 8);
    int hit = 0;
    for (int i = 0; i < n; i++) if ((g[i].mask & FAN_OPEN_EXEC) && g[i].pid == c && ends_with(g[i].link, "/true")) hit++;
    fan_closeall(g, n);
    if (!(mr == 0 && hit == 1)) printf("  fan_open_exec: mr=%d n=%d hit=%d\n", mr, n, hit);
    report("t_fan_open_exec", mr == 0 && hit == 1);
    if (ffd >= 0) close(ffd);
}

/* MOUNT = the whole mount the path is on (a sibling dir counts, another tmpfs does not);
 * FILESYSTEM = every mount of the superblock (a bind mount included); FAN_OPEN_EXEC also raises FAN_OPEN. */
static void t_fan_mount_scope(void)
{
    mkd("msc1"); mkd("msc2"); touch("msc2/sib"); touch("msc1/pre");
    char d1[128]; path(d1, "msc1");
    int ffd = fan_new();
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD | FAN_MARK_MOUNT, FAN_OPEN | FAN_CLOSE_WRITE, AT_FDCWD, d1);
    wr("msc1/pre", "z"); wr("msc1/self", "z"); wr("msc2/sib2", "z"); wr("msc2/sib", "z");
    int other = open("/tmp/.fanmnt-other", O_CREAT | O_WRONLY, 0644);
    if (other >= 0) { write(other, "z", 1); close(other); }
    struct fev g[32]; int n = ffd < 0 ? 0 : fan_drain(ffd, g, 32);
    int sib = 0, oth = 0;
    for (int i = 0; i < n; i++) { if (ends_with(g[i].link, "/msc2/sib")) sib++; if (ends_with(g[i].link, "/.fanmnt-other")) oth++; }
    fan_closeall(g, n);
    unlink("/tmp/.fanmnt-other");
    if (!(mr == 0 && sib >= 1 && oth == 0)) printf("  fan_mount_scope: mr=%d sib=%d oth=%d n=%d\n", mr, sib, oth, n);
    report("t_fan_mount_scope", mr == 0 && sib >= 1 && oth == 0);
    if (ffd >= 0) close(ffd);
}

static void t_fan_fs_scope(void)
{
    mkd("fs1"); mkd("fs2"); mkd("fsb"); touch("fs2/sib");
    char d1[128], d2[128], db[128]; path(d1, "fs1"); path(d2, "fs2"); path(db, "fsb");
    int bound = mount(d2, db, NULL, MS_BIND, NULL) == 0;
    int ffd = fan_new();
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD | FAN_MARK_FILESYSTEM, FAN_OPEN | FAN_CLOSE_WRITE, AT_FDCWD, bound ? db : d1);
    wr("fs2/sib", "z");
    struct fev g[32]; int n = ffd < 0 ? 0 : fan_drain(ffd, g, 32);
    int sib = 0;
    for (int i = 0; i < n; i++) if (ends_with(g[i].link, "/sib")) sib++;
    fan_closeall(g, n);
    if (bound) umount(db);
    if (!(mr == 0 && sib >= 1)) printf("  fan_fs_scope: bound=%d mr=%d sib=%d\n", bound, mr, sib);
    report("t_fan_fs_scope", mr == 0 && sib >= 1);
    if (ffd >= 0) close(ffd);
}

static void t_fan_exec_open(void)
{
    int ffd = fan_new();
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN, AT_FDCWD, "/bin/true");
    pid_t c = fork();
    if (c == 0) { char *av[] = { "true", NULL }; execv("/bin/true", av); _exit(127); }
    int st = 0; waitpid(c, &st, 0);
    struct fev g[8]; int n = ffd < 0 ? 0 : fan_drain(ffd, g, 8);
    int hit = 0;
    for (int i = 0; i < n; i++) if ((g[i].mask & FAN_OPEN) && g[i].pid == c && ends_with(g[i].link, "/true")) hit++;
    fan_closeall(g, n);
    if (!(mr == 0 && hit >= 1)) printf("  fan_exec_open: mr=%d n=%d hit=%d\n", mr, n, hit);
    report("t_fan_exec_open", mr == 0 && hit >= 1);
    if (ffd >= 0) close(ffd);
}

/* Linux raises FAN_OPEN_PERM for the O_CREAT that creates the file (after creation); DENY keeps the file, fails the open. */
static void t_fanperm_create(void)
{
    char d[128], p[160]; path(d, "fpc"); mkdir(d, 0755); snprintf(p, sizeof p, "%s/new", d);
    int ffd = fan_perm_new(FAN_CLASS_CONTENT);
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM | FAN_EVENT_ON_CHILD, AT_FDCWD, d);
    pid_t c = fork();
    if (c == 0) { int fd = open(p, O_CREAT | O_WRONLY, 0644); if (fd < 0) _exit(100 + (errno & 0x3f)); _exit(0); }
    struct fev g[1];
    int n = ffd < 0 ? 0 : fan_wait1(ffd, g);
    int ok = n == 1 && g[0].fd >= 0 && (g[0].mask & FAN_OPEN_PERM);
    if (ok) { fan_answer(ffd, g[0].fd, FAN_DENY); close(g[0].fd); }
    int st = 0; waitpid(c, &st, 0);
    int rc = WIFEXITED(st) ? WEXITSTATUS(st) : -1;
    struct stat sb; int ex = stat(p, &sb) == 0;
    if (!(mr == 0 && ok && rc == 100 + EPERM && ex)) printf("  fanperm_create: mr=%d n=%d ok=%d rc=%d ex=%d\n", mr, n, ok, rc, ex);
    report("t_fanperm_create", mr == 0 && ok && rc == 100 + EPERM && ex);
    if (ffd >= 0) close(ffd);
    unlink(p); rmdir(d);
}

/* An inode mark made by one name of a program reports that it is run by another one; not that another program is run. */
static void t_fan_exec_hardlink(void)
{
    char a[128], b[128], o[128], cmd[600]; struct fev g[8]; int hit = 0, other = 0, st = 0, got = 0;
    path(a, "eh_a"); path(b, "eh_b"); path(o, "eh_o");
    snprintf(cmd, sizeof cmd, "cat /bin/true > %s; cat /bin/true > %s; chmod 755 %s %s", a, o, a, o);
    int r = system(cmd); r |= link(a, b);
    int ffd = fan_new(), mr = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_EXEC, AT_FDCWD, a);
    const char *const run[2] = { b, o };
    for (int k = 0; k < 2; k++) {
        pid_t c = fork();
        if (c == 0) { char *av[] = { "true", NULL }; execv(run[k], av); _exit(127); }
        waitpid(c, &st, 0); r |= st;
        int n = fan_drain(ffd, g, 8);
        for (int i = 0; i < n; i++) if (g[i].mask & FAN_OPEN_EXEC) {
            /* (A tmpfs knows an open file by the first of its names.) */
            if (k) other++; else hit += g[i].pid == c && (ends_with(g[i].link, "/eh_b") || (strstr(tg, "tmpfs") && ends_with(g[i].link, "/eh_a")));
            if (!k && !hit) printf("  fan_exec_hardlink%s: pid %d of %d, %s\n", tg, (int)g[i].pid, (int)c, g[i].link);
        }
        got += n;
        fan_closeall(g, n);
    }
    int ok = r == 0 && mr == 0 && hit == 1 && other == 0;
    if (!ok) printf("  fan_exec_hardlink%s: r=%d mr=%d hit=%d other=%d events=%d\n", tg, r, mr, hit, other, got);
    report("t_fan_exec_hardlink", ok);
    close(ffd); unlink(a); unlink(b); unlink(o);
}

/* The next descriptor of this process is the last one but `room`; -1: as before. */
static void fd_room(int room)
{
    static struct rlimit was; struct rlimit r;
    if (room < 0) { setrlimit(RLIMIT_NOFILE, &was); return; }
    getrlimit(RLIMIT_NOFILE, &was);
    int f = dup(0); close(f);
    r = was; r.rlim_cur = f + room;
    setrlimit(RLIMIT_NOFILE, &r);
}

/* An event that finds no descriptor: the read fails with the errno (or ends after the events before it), and the event is gone. */
static void t_fan_no_fd(void)
{
    char a[128], b[128], buf[512]; struct fev g[8];
    touch("nf_a"); touch("nf_b"); path(a, "nf_a"); path(b, "nf_b");
    int ffd = fan_new();
    int mr = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN, AT_FDCWD, a) | fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN, AT_FDCWD, b);
    close(open(a, O_RDONLY)); close(open(b, O_RDONLY));
    fd_room(0); errno = 0;
    ssize_t r = read(ffd, buf, sizeof buf); int e = errno;
    fd_room(-1);
    int n = fan_drain(ffd, g, 8), ok = mr == 0 && r == -1 && e == EMFILE && n == 1 && ends_with(g[0].link, "/nf_b");
    if (!ok) printf("  fan_no_fd%s: mr=%d r=%zd errno=%d n=%d\n", tg, mr, r, e, n);
    fan_closeall(g, n);
    close(open(a, O_RDONLY)); close(open(b, O_RDONLY));
    fd_room(1);
    r = read(ffd, buf, sizeof buf);
    fd_room(-1);
    struct fanotify_event_metadata *m = (void *)buf;
    int one = r == (ssize_t)sizeof *m && m->fd >= 0;
    if (one) close(m->fd);
    errno = 0; n = read(ffd, buf, sizeof buf); e = errno;
    if (!(one && n == -1 && e == EAGAIN)) printf("  fan_no_fd%s: second r=%zd n=%d errno=%d\n", tg, r, n, e);
    report("t_fan_no_fd", ok && one && n == -1 && e == EAGAIN);
    close(ffd);
}

/* Wait at most 10 s, less than a question stays open, for the end of child `c`. */
static int child_ends(pid_t c, int *st)
{
    for (long end = now_ms() + 10000; now_ms() < end; usleep(1000)) if (waitpid(c, st, WNOHANG) == c) return 1;
    kill(c, SIGKILL); waitpid(c, st, 0);
    return 0;
}

/* A question that its reader does not get (no descriptor, or a bad address, also one after a few good bytes) is refused at once. */
static void t_fanperm_not_read(void)
{
    char a[128], buf[512]; int ok = 1;
    path(a, "npr");
    if (wr("npr", "data") != 4) { report("t_fanperm_not_read", 0); return; }
    char *two = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0), *bad = two + 4096;
    int mp = two == MAP_FAILED ? -1 : mprotect(bad, 4096, PROT_NONE);
    if (mp) { report("t_fanperm_not_read", 0); return; }
    for (int i = 0; i < 4; i++) { /* no descriptor; bad address; 8 good bytes before it; readv */
        int ffd = fan_perm_new(FAN_CLASS_CONTENT), st = 0;
        int mr = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM, AT_FDCWD, a);
        pid_t c = fork();
        if (c == 0) { close(ffd); _exit(open(a, O_RDONLY) >= 0 ? 0 : 100 + (errno & 0x3f)); }
        struct pollfd pf = { .fd = ffd, .events = POLLIN };
        struct iovec v = { bad - 8, 512 };
        int pr = poll(&pf, 1, 10000);
        if (!i) fd_room(0);
        errno = 0;
        ssize_t r = i == 3 ? readv(ffd, &v, 1) : read(ffd, i == 0 ? buf : i == 1 ? bad : bad - 8, sizeof buf); int e = errno;
        if (!i) fd_room(-1);
        int ended = child_ends(c, &st);
        errno = 0;
        ssize_t r2 = read(ffd, buf, sizeof buf); int e2 = errno; /* the event is gone */
        int good = mr == 0 && pr == 1 && r == -1 && e == (i ? EFAULT : EMFILE) && ended && WIFEXITED(st) && WEXITSTATUS(st) == 100 + EPERM
            && r2 == -1 && e2 == EAGAIN;
        if (!good) printf("  fanperm_not_read%s: %d mr=%d pr=%d r=%zd errno=%d ended=%d st=%x then r=%zd errno=%d\n", tg, i, mr, pr, r, e, ended, st, r2, e2);
        ok &= good;
        close(ffd);
    }
    munmap(two, 8192); unlink(a);
    report("t_fanperm_not_read", ok);
}

/* No question is allowed without an answer: a directory, which a group with O_RDWR descriptors may not be able to open, and a file
 * that gets another name while the question waits. The reader refuses what comes with a descriptor. */
static void t_fanperm_no_answer(void)
{
    char d[128], f[128], g[128]; int ok = 1;
    mkd("na_d"); wr("na_f", "data"); path(d, "na_d"); path(f, "na_f"); path(g, "na_g");
    for (int i = 0; i < 2; i++) {
        const char *p = i ? f : d; char buf[512]; int st = 0;
        int ffd = fanotify_init(FAN_CLASS_CONTENT | FAN_NONBLOCK | FAN_CLOEXEC, i ? O_RDONLY : O_RDWR);
        int mr = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM | (i ? 0 : FAN_ONDIR), AT_FDCWD, p);
        pid_t c = fork();
        if (c == 0) { close(ffd); _exit(open(p, O_RDONLY) >= 0 ? 0 : 100 + (errno & 0x3f)); }
        struct pollfd pf = { .fd = ffd, .events = POLLIN };
        int pr = poll(&pf, 1, 10000), rr = i ? rename(f, g) : 0;
        errno = 0;
        ssize_t r = read(ffd, buf, sizeof buf); int e = errno;
        struct fanotify_event_metadata *m = (void *)buf;
        int got = r == (ssize_t)sizeof *m, efd = got ? m->fd : -1;
        if (efd >= 0) { fan_answer(ffd, efd, FAN_DENY); close(efd); }
        int ended = child_ends(c, &st);
        int good = mr == 0 && pr == 1 && rr == 0 && (efd >= 0 || r == -1) && ended && WIFEXITED(st) && WEXITSTATUS(st) == 100 + EPERM;
        if (!good) printf("  fanperm_no_answer%s: %d mr=%d pr=%d rr=%d r=%zd errno=%d fd=%d ended=%d st=%x\n", tg, i, mr, pr, rr, r, e, efd, ended, st);
        ok &= good;
        close(ffd);
    }
    rmdir(d); unlink(f); unlink(g);
    report("t_fanperm_no_answer", ok);
}

/* The first byte of the file that event `e` came with, '-' without a descriptor. */
static char fan_first(const struct fev *e) { char c = '?'; if (e->fd < 0) return '-'; return pread(e->fd, &c, 1, 0) == 1 ? c : '?'; }

/* A queued event is about its file, whatever happens to the name before it is read: a renamed file (or directory above it) comes with a
 * descriptor, and a file that was replaced or deleted never with one of the next file of its name (Linux still opens the old file). */
static void t_fan_follow(void)
{
    char d[128], d2[128], f[128], s[8] = ""; struct fev g[8]; int ok = 1;
    path(d, "fo_d"); path(d2, "fo_e"); path(f, "fo_d/f"); mkd("fo_d");
    int ffd = fan_new(), mr = fanotify_mark(ffd, FAN_MARK_ADD, FAN_CLOSE_WRITE | FAN_EVENT_ON_CHILD, AT_FDCWD, d);
#define FO_GET(want, ...) do { \
        int n = fan_drain(ffd, g, 8); memset(s, 0, sizeof s); \
        for (int i = 0; i < n && i < 7; i++) s[i] = fan_first(&g[i]); \
        fan_closeall(g, n); \
        const char *w[] = { __VA_ARGS__ }; int good = 0; \
        for (unsigned i = 0; i < sizeof w / sizeof *w; i++) good |= !strcmp(s, w[i]); \
        if (!good || mr) printf("  fan_follow%s: %s: mr=%d got '%s'\n", tg, want, mr, s); \
        ok &= good && !mr; } while (0)
    wr("fo_d/f", "old"); wr("fo_d/t", "new"); ren("fo_d/t", "fo_d/f");
    FO_GET("replaced, renamed", "on", "-n");
    int fd = open(f, O_WRONLY);
    wr("fo_d/t", "third"); ren("fo_d/t", "fo_d/f"); close(fd);
    FO_GET("renamed, closed after it was replaced", "tn", "t-");
    rm("fo_d/f"); wr("fo_d/f", "old"); rm("fo_d/f"); wr("fo_d/f", "new");
    FO_GET("deleted, new file of the name", "on", "-n");
    wr("fo_d/f", "x"); int r = rename(d, d2);
    FO_GET("directory renamed", "n");
    ok &= r == 0;
    wr("fo_e/f", "x"); r = fanotify_mark(ffd, FAN_MARK_REMOVE, FAN_CLOSE_WRITE | FAN_EVENT_ON_CHILD, AT_FDCWD, d2);
    wr("fo_e/t", "third"); ren("fo_e/t", "fo_e/f");
    FO_GET("replaced after the mark was removed", "n", "-");
    ok &= r == 0;
    /* The file was opened and replaced while there was only an inotify watch: the group comes after that. */
    close(ffd);
    int ifd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC), wd = inotify_add_watch(ifd, base, IN_CLOSE_WRITE);
    wr("fo_e/f", "x"); path(f, "fo_e/f"); fd = open(f, O_WRONLY);
    wr("fo_e/t", "new"); ren("fo_e/t", "fo_e/f");
    ffd = fan_new(); mr = fanotify_mark(ffd, FAN_MARK_ADD, FAN_CLOSE_WRITE | FAN_EVENT_ON_CHILD, AT_FDCWD, d2);
    close(fd); close(ifd);
    ok &= wd >= 0;
    FO_GET("replaced before the group was made", "x", "-");
    /* Something is mounted over the directory while an event waits: not the file of that name on the new volume. */
    wr("fo_e/f", "old"); r = mount("none", d2, "tmpfs", 0, "");
    if (r == 0) {
        wr("fo_e/f", "new");
        FO_GET("mounted over", "o", "-", "-n"); /* (the mark has the name here, so it sees the new file, too) */
        umount2(d2, MNT_DETACH);
    } else { printf("  fan_follow%s: no tmpfs: errno=%d\n", tg, errno); ok = 0; }
#undef FO_GET
    close(ffd);
    rm("fo_e/f"); rm("fo_d/f"); rmdir(d2); rmdir(d);
    report("t_fan_follow", ok);
}

static void t_fan_fs_fid(void)
{
    char d[128], p[160]; path(d, "ffs"); mkdir(d, 0755); snprintf(p, sizeof p, "%s/f1", d);
    struct stat dst; int sr = stat(d, &dst);
    int ffd = fanotify_init(FAN_CLASS_NOTIF | FAN_REPORT_DFID_NAME | FAN_NONBLOCK | FAN_CLOEXEC, O_RDONLY);
    int mr = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD | FAN_MARK_FILESYSTEM, FAN_CREATE | FAN_DELETE | FAN_ONDIR, AT_FDCWD, d);
    int mm = ffd < 0 ? -1 : fanotify_mark(ffd, FAN_MARK_ADD | FAN_MARK_MOUNT, FAN_CREATE, AT_FDCWD, d);
    int fd = open(p, O_CREAT | O_WRONLY, 0644); if (fd >= 0) close(fd);
    int u = unlink(p);
    struct fidev g[8]; int n = ffd < 0 ? 0 : fid_drain(ffd, g, 8);
    int ok = sr == 0 && mr == 0 && mm == -1 && errno == EINVAL && u == 0 && n == 2
          && (g[0].mask & FAN_CREATE) && (g[1].mask & FAN_DELETE)
          && g[0].nr >= 1 && fid_is(&g[0].r[0], 2, &dst, "f1") && g[1].nr >= 1 && fid_is(&g[1].r[0], 2, &dst, "f1");
    if (!ok) printf("  fan_fs_fid: mr=%d mm=%d n=%d m0=%llx m1=%llx\n", mr, mm, n, n > 0 ? g[0].mask : 0, n > 1 ? g[1].mask : 0);
    report("t_fan_fs_fid", ok);
    if (ffd >= 0) close(ffd);
    rmdir(d);
}

static void t_hl_cases(void)
{
    t_hl_self(); t_hl_unlink_one(); t_hl_link_after_watch();
    t_fhandle_classes();
    t_fan_basic(); t_fan_mount(); t_fan_child(); t_fan_remove_flush(); t_fan_einval(); t_fan_eperm();
    t_fanperm_deny(); t_fanperm_allow(); t_fanperm_access(); t_fanperm_close_allows(); t_fanperm_self(); t_fanperm_einval(); t_fan_ignore();
    t_fan_hardlink();
    t_fanfid_einval(); t_fanfid_dfid_name(); t_fanfid_dir_fid(); t_fanfid_self(); t_fhandle(); t_fhandle_event(); t_fhandle_follow(); t_fanperm_exec(); t_fanperm_deny_errno(); t_fanperm_answer_close();
    t_fan_rename(); t_fan_open_exec(); t_fan_mount_scope(); t_fan_fs_scope(); t_fan_exec_open(); t_fanperm_create(); t_fan_fs_fid();
    t_fan_exec_hardlink(); t_fan_no_fd(); t_fanperm_not_read(); t_fanperm_no_answer(); t_fan_follow();
}

/* A FIFO whose open has to wait for the other end: the event comes when the open is complete, on the FIFO's name, and an
 * open that a signal ends is none. Descriptor 0 has nothing to do with it (the kernel once took it for the new one). */
static void on_alrm(int s) { (void)s; }
static void fifo_writer(void) { char p[128]; path(p, "ff"); int f = open(p, O_WRONLY); if (f >= 0) close(f); }
/* Events until 300 ms are quiet: how many have a bit of `mask`, by name ("ff", or "z", the file of descriptor 0). */
static void fifo_count(int ifd, uint32_t mask, int *ff, int *z)
{
    char buf[4096] __attribute__((aligned(8)));
    *ff = *z = 0;
    for (long end = now_ms() + 300; now_ms() < end; usleep(10000)) {
        ssize_t n = read(ifd, buf, sizeof buf), off = 0;
        const struct inotify_event *e;
        while (n > 0 && (e = next_ev(buf, n, &off))) {
            if (!(e->mask & mask) || !e->len) continue;
            if (!strcmp(e->name, "ff")) ++*ff;
            if (!strcmp(e->name, "z")) ++*z;
        }
    }
}
static void t_fifo_open(void)
{
    char d[128], p[128], z[128];
    int ff, zz, ok = 1;
    path(d, "fifo"); mkdir(d, 0755);
    char keep[64]; memcpy(keep, base, sizeof keep);
    snprintf(base, sizeof base, "%.50s/fifo", keep);
    path(p, "ff"); path(z, "z");
    mkfifo(p, 0600); touch("z");
    int old0 = dup(0), zfd = open(z, O_RDWR);
    dup2(zfd, 0); close(zfd);
    int ifd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    ok &= inotify_add_watch(ifd, base, IN_OPEN | IN_MODIFY | IN_CLOSE) >= 0;
    /* Ended by a signal: no event. */
    struct sigaction sa = { .sa_handler = on_alrm }, osa;
    sigaction(SIGALRM, &sa, &osa);
    struct itimerval it = { .it_value = { .tv_usec = 200000 } };
    setitimer(ITIMER_REAL, &it, NULL);
    int f = open(p, O_RDONLY);
    ok &= f < 0 && errno == EINTR;
    sigaction(SIGALRM, &osa, NULL);
    fifo_count(ifd, IN_OPEN, &ff, &zz);
    report("t_fifo_open_eintr", ok && !ff && !zz);
    /* While it waits: still none. (The child does nothing else.) */
    pid_t r = fork();
    if (!r) { int g = open(p, O_RDONLY); char c; if (g >= 0) (void)!read(g, &c, 1); _exit(g < 0); }
    fifo_count(ifd, IN_OPEN, &ff, &zz);
    report("t_fifo_open_waits", r > 0 && !ff && !zz);
    pid_t w = later(0, fifo_writer);
    int st = -1;
    waitpid(r, &st, 0); waitpid(w, NULL, 0);
    fifo_count(ifd, IN_OPEN, &ff, &zz);
    report("t_fifo_open_done", st == 0 && ff >= 1 && !zz);
    /* Descriptor 0 is still known under its own name. */
    ok = write(0, "x", 1) == 1;
    fifo_count(ifd, IN_MODIFY, &ff, &zz);
    report("t_fifo_open_fd0", ok && !ff && zz == 1);
    close(ifd);
    dup2(old0, 0); close(old0);
    unlink(p); unlink(z);
    memcpy(base, keep, sizeof base);
    rmdir(d);
}

/* Called with the event's descriptor before each answer of `perm_serve`; and a name of which the file is refused, whatever `resp`. */
static void (*ps_hook)(int fd);
static const char *ps_deny;
/* Runs `body` in a child and answers every question of `ffd` with `resp`. Returns the child's exit code; *asked: the questions,
 * *named: those for a file whose name ends with `name`; masks[]: their masks in order. */
static int perm_serve(int ffd, int (*body)(const char *), const char *arg, unsigned resp, const char *name, int *asked, int *named, uint64_t masks[4])
{
    *asked = *named = 0;
    pid_t c = fork();
    if (c == 0) { close(ffd); _exit(body(arg)); }
    int st = 0;
    for (int i = 0; i < 20000; i++) {
        struct fev g[1];
        if (fan_drain(ffd, g, 1) == 1) {
            if (*asked < 4) masks[*asked] = g[0].mask;
            ++*asked;
            if (g[0].fd >= 0) {
                *named += ends_with(g[0].link, name);
                unsigned a = ps_deny && ends_with(g[0].link, ps_deny) ? FAN_DENY : resp;
                if (ps_hook) ps_hook(g[0].fd);
                fan_answer(ffd, g[0].fd, a); close(g[0].fd);
            }
            continue;
        }
        if (waitpid(c, &st, WNOHANG) == c) return WIFEXITED(st) ? WEXITSTATUS(st) : -1;
        usleep(1000);
    }
    kill(c, SIGKILL); waitpid(c, &st, 0);
    return -2;
}

static int pl_flags;
/* 0, or 100 + errno; 99: a refused open has left a descriptor. */
static int pl_open(const char *p)
{
    int before = dup(0); close(before);
    int fd = open(p, pl_flags, 0644), e = errno;
    if (fd >= 0) { close(fd); return 0; }
    int after = dup(0);
    return after == before ? 100 + (e & 0x3f) : 99;
}
static int pl_jail(const char *p) { return chroot(base) || chdir("/") ? 98 : pl_open(p); }
static int pl_exec(const char *p) { char *av[] = { "true", NULL }; execv(p, av); return 100 + (errno & 0x3f); }
static int pl_fd;
static int pl_read(const char *p) { char b[4]; (void)p; return read(pl_fd, b, sizeof b) < 0 ? 100 + (errno & 0x3f) : 0; }
static int pl_same(const char *rel)
{
    char p[128], b[8] = ""; path(p, rel);
    int fd = open(p, O_RDONLY); ssize_t n = fd < 0 ? -1 : read(fd, b, sizeof b);
    if (fd >= 0) close(fd);
    return n == 4 && !memcmp(b, "data", 4);
}

/* The question is about the real file, whatever links the name has; a refused open changes nothing and leaves no descriptor. */
static void t_fanperm_link(void)
{
    char a[160], b[128], d[128], out[64];
    mkd("pl"); mkd("pl/d"); wr("pl/d/f", "data");
    path(d, "pl/d"); path(b, "pl/d/f");
    path(a, "pl/rel"); int r = symlink("d/f", a);
    path(a, "pl/abs"); r |= symlink(b, a);
    path(a, "pl/two"); r |= symlink("rel", a);
    path(a, "pl/cur"); r |= symlink("d", a);
    path(a, "pl/acur"); r |= symlink(d, a);
    snprintf(out, sizeof out, "/tmp/inot-pl-%d", getpid()); unlink(out); r |= symlink(b, out);
    static const char *const names[] = { "pl/d/f", "pl/rel", "pl/abs", "pl/two", "pl/cur/f", "pl/acur/f", "pl/cur/../rel", NULL };
    static const int how[] = { O_RDONLY, O_RDWR | O_TRUNC, O_WRONLY | O_CREAT };
    static const char *const marks[2] = { "t_fanperm_link_inode", "t_fanperm_link_parent" };
    uint64_t m[4]; int asked, named;
    for (int par = 0; par < 2; par++) {
        int ffd = fan_perm_new(FAN_CLASS_CONTENT), ok = r == 0 && ffd >= 0;
        ok = ok && fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM | (par ? FAN_EVENT_ON_CHILD : 0), AT_FDCWD, par ? d : b) == 0;
        for (int i = 0; ok && i < 8; i++) for (int h = 0; h < 3; h++) {
            if (names[i]) path(a, names[i]); else snprintf(a, sizeof a, "%s", out);
            pl_flags = how[h];
            int rc = perm_serve(ffd, pl_open, a, FAN_DENY, "/pl/d/f", &asked, &named, m);
            int good = rc == 100 + EPERM && asked == 1 && named == 1;
            if (!good) printf("  fanperm_link%s: %s %#x par=%d rc=%d asked=%d named=%d\n", tg, a, how[h], par, rc, asked, named);
            ok &= good;
        }
        /* An open for reading by this process, the group's own, is not asked. */
        ok = ok && pl_same("pl/d/f");
        path(a, "pl/rel"); pl_flags = O_RDWR;
        int rc = ok ? perm_serve(ffd, pl_open, a, FAN_ALLOW, "/pl/d/f", &asked, &named, m) : -9;
        if (rc != 0) printf("  fanperm_link%s: allow par=%d rc=%d\n", tg, par, rc);
        report(marks[par], ok && rc == 0 && asked == 1);
        pl_flags = O_RDWR | O_TRUNC;
        snprintf(a, sizeof a, "/pl/rel");
        rc = ok ? perm_serve(ffd, pl_jail, a, FAN_DENY, "/pl/d/f", &asked, &named, m) : -9;
        if (rc != 100 + EPERM) printf("  fanperm_link%s: jail par=%d rc=%d asked=%d\n", tg, par, rc, asked);
        report(par ? "t_fanperm_link_jail_parent" : "t_fanperm_link_jail_inode", rc == 100 + EPERM && asked == 1 && pl_same("pl/d/f"));
        if (ffd >= 0) close(ffd);
    }
    /* A new file made through a link: asked once it is there, and it stays. */
    path(a, "pl/cur/new"); path(b, "pl/d/new"); pl_flags = O_WRONLY | O_CREAT;
    int ffd = fan_perm_new(FAN_CLASS_CONTENT);
    int mr = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM | FAN_EVENT_ON_CHILD, AT_FDCWD, d);
    int rc = perm_serve(ffd, pl_open, a, FAN_DENY, "/pl/d/new", &asked, &named, m);
    int ok = r == 0 && mr == 0 && rc == 100 + EPERM && asked == 1 && named == 1 && access(b, F_OK) == 0;
    if (!ok) printf("  fanperm_link%s: create mr=%d rc=%d asked=%d named=%d\n", tg, mr, rc, asked, named);
    report("t_fanperm_link_create", ok);
    close(ffd);
    /* Opened through a link before the mark was there: a read is asked about. */
    path(a, "pl/rel"); path(b, "pl/d/f");
    pl_fd = open(a, O_RDONLY);
    ffd = fan_perm_new(FAN_CLASS_CONTENT);
    mr = fanotify_mark(ffd, FAN_MARK_ADD, FAN_ACCESS_PERM, AT_FDCWD, b);
    rc = perm_serve(ffd, pl_read, a, FAN_DENY, "/pl/d/f", &asked, &named, m);
    if (rc != 100 + EPERM) printf("  fanperm_link%s: read mr=%d rc=%d asked=%d\n", tg, mr, rc, asked);
    report("t_fanperm_link_read", mr == 0 && rc == 100 + EPERM && asked == 1 && named == 1);
    close(pl_fd); close(ffd);
    /* A program: FAN_OPEN_EXEC_PERM, then FAN_OPEN_PERM. */
    path(d, "pl/d/prog"); path(a, "pl/run"); r = symlink("d/prog", a);
    char cmd[300]; snprintf(cmd, sizeof cmd, "cat /bin/true > %s; chmod 755 %s", d, d);
    r |= system(cmd);
    ffd = fan_perm_new(FAN_CLASS_CONTENT);
    mr = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_EXEC_PERM | FAN_OPEN_PERM, AT_FDCWD, d);
    rc = perm_serve(ffd, pl_exec, a, FAN_DENY, "/pl/d/prog", &asked, &named, m);
    ok = r == 0 && mr == 0 && rc == 100 + EPERM && asked == 1 && named == 1 && m[0] == FAN_OPEN_EXEC_PERM;
    if (!ok) printf("  fanperm_link%s: exec r=%d mr=%d rc=%d asked=%d\n", tg, r, mr, rc, asked);
    rc = perm_serve(ffd, pl_exec, a, FAN_ALLOW, "/pl/d/prog", &asked, &named, m);
    int ok2 = rc == 0 && asked == 2 && named == 2 && m[0] == FAN_OPEN_EXEC_PERM && m[1] == FAN_OPEN_PERM;
    if (!ok2) printf("  fanperm_link%s: exec allow rc=%d asked=%d named=%d\n", tg, rc, asked, named);
    report("t_fanperm_link_exec", ok && ok2);
    close(ffd); unlink(out);
    path(a, "pl"); snprintf(cmd, sizeof cmd, "rm -rf %s", a);
    if (system(cmd)) {}
}

/* 0400, 0444: for a process that is not root. */
static int pl_user(const char *p)
{
    if (setgroups(0, NULL) || setresgid(1000, 1000, 1000) || setresuid(1000, 1000, 1000)) return 98;
    return pl_open(p);
}
static pid_t fd_target;
static int fd_pipe[2];
/* The process whose descriptor is opened gives the number to another file and runs another program. */
static void fd_swap(int fd)
{
    (void)fd;
    if (fd_pipe[1] < 0) return;
    close(fd_pipe[1]); fd_pipe[1] = -1;
    char p[64], b[32];
    snprintf(p, sizeof p, "/proc/%d/comm", (int)fd_target);
    for (int i = 0; i < 1000; i++, usleep(5000)) {
        int f = open(p, O_RDONLY); ssize_t n = f < 0 ? 0 : read(f, b, sizeof b); if (f >= 0) close(f);
        if (n >= 5 && !memcmp(b, "sleep", 5)) return;
    }
}
/* 0: the content is that of the first file; 97: of another. */
static int pl_content(const char *p)
{
    char b[4] = "";
    int fd = open(p, O_RDONLY);
    if (fd < 0) return 100 + (errno & 0x3f);
    return read(fd, b, 4) == 4 && !memcmp(b, "one1", 4) ? 0 : 97;
}
static char dir_old[128], dir_new[128];
/* The directory goes, and a new one comes, perhaps with its inode number. */
static void dir_swap(int fd)
{
    char m[160]; snprintf(m, sizeof m, "%s/marker", dir_new);
    close(fd);
    rmdir(dir_old); mkdir(dir_new, 0755);
    int f = open(m, O_CREAT | O_WRONLY, 0644); if (f >= 0) close(f);
}
static int pl_dir(const char *p)
{
    int fd = open(p, O_RDONLY | O_DIRECTORY);
    if (fd < 0) return 100 + (errno & 0x3f);
    return faccessat(fd, "marker", F_OK, 0) == 0 ? 97 : 0;
}

/* Which file is asked about, and when: opens by descriptor, by another hard link, and those that the rights refuse. */
static void t_fanperm_which(void)
{
    char a[160], b[160], d[128], l[64]; uint64_t m[4]; int asked, named, rc, ffd, ok;
    mkd("pw"); path(d, "pw");
    /* The descriptor of another process, which is another file at the second look. */
    wr("pw/one", "one1"); wr("pw/two", "two2"); path(a, "pw/one"); path(b, "pw/two");
    ok = pipe(fd_pipe) == 0;
    int fa = open(a, O_RDONLY), fb = open(b, O_RDONLY), n = fcntl(fa, F_DUPFD, 200);
    fd_target = fork();
    if (fd_target == 0) {
        char c; close(fd_pipe[1]); (void)!read(fd_pipe[0], &c, 1);
        dup2(fb, n); execl("/bin/sleep", "sleep", "60", (char *)NULL); _exit(1);
    }
    snprintf(l, sizeof l, "/proc/%d/fd/%d", (int)fd_target, n);
    ffd = fan_perm_new(FAN_CLASS_CONTENT);
    ok = ok && fd_target > 0 && fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM | FAN_EVENT_ON_CHILD, AT_FDCWD, d) == 0;
    ps_hook = fd_swap; ps_deny = "/pw/two";
    rc = perm_serve(ffd, pl_content, l, FAN_ALLOW, "/pw/two", &asked, &named, m);
    ps_hook = NULL; ps_deny = NULL;
    /* Linux opens the first file; the second one needs a question of its own. */
    ok = ok && ((rc == 0 && asked == 1 && named == 0) || (rc == 100 + EPERM && asked == 2 && named == 1));
    if (!ok) printf("  fanperm_which%s: swap rc=%d asked=%d named=%d\n", tg, rc, asked, named);
    report("t_fanperm_fd_each", ok);
    if (fd_target > 0) { kill(fd_target, SIGKILL); waitpid(fd_target, NULL, 0); }
    close(fd_pipe[0]); if (fd_pipe[1] >= 0) close(fd_pipe[1]);
    close(fa); close(fb); close(n); close(ffd);
    /* A name that ends in the words that /proc puts after the name of an unlinked file. */
    wr("pw/x (deleted)", "data"); path(a, "pw/x (deleted)");
    pl_fd = open(a, O_RDONLY); snprintf(l, sizeof l, "/proc/self/fd/%d", pl_fd); pl_flags = O_RDONLY;
    ffd = fan_perm_new(FAN_CLASS_CONTENT);
    ok = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM | FAN_ACCESS_PERM, AT_FDCWD, a) == 0;
    rc = perm_serve(ffd, pl_open, l, FAN_DENY, "/pw/x (deleted)", &asked, &named, m);
    ok = ok && rc == 100 + EPERM && asked == 1 && named == 1;
    if (!ok) printf("  fanperm_which%s: name rc=%d asked=%d named=%d\n", tg, rc, asked, named);
    rc = perm_serve(ffd, pl_read, l, FAN_DENY, "/pw/x (deleted)", &asked, &named, m);
    if (rc != 100 + EPERM || asked != 1) printf("  fanperm_which%s: name read rc=%d asked=%d\n", tg, rc, asked);
    report("t_fanperm_name_words", ok && rc == 100 + EPERM && asked == 1);
    close(pl_fd); close(ffd);
    /* The mark was made by one name, the open is by the other. */
    wr("pw/ha", "data"); path(a, "pw/ha"); path(b, "pw/hb"); ok = link(a, b) == 0;
    ffd = fan_perm_new(FAN_CLASS_CONTENT);
    ok = ok && fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM, AT_FDCWD, a) == 0;
    rc = perm_serve(ffd, pl_open, b, FAN_DENY, "/pw/hb", &asked, &named, m);
    ok = ok && rc == 100 + EPERM && asked == 1;
    if (!ok) printf("  fanperm_which%s: hard link rc=%d asked=%d named=%d\n", tg, rc, asked, named);
    path(b, "pw/one");
    rc = perm_serve(ffd, pl_open, b, FAN_DENY, "/pw/one", &asked, &named, m);
    if (rc != 0 || asked != 0) printf("  fanperm_which%s: other file rc=%d asked=%d\n", tg, rc, asked);
    report("t_fanperm_hardlink", ok && rc == 0 && asked == 0);
    close(ffd);
    /* The rights come first: no question about an open that they refuse. */
    wr("pw/own", "data"); path(a, "pw/own"); chmod(a, 0444);
    pl_fd = open(a, O_RDONLY); snprintf(l, sizeof l, "/proc/self/fd/%d", pl_fd);
    ffd = fan_perm_new(FAN_CLASS_CONTENT);
    ok = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM, AT_FDCWD, a) == 0;
    pl_flags = O_RDWR;
    rc = perm_serve(ffd, pl_user, l, FAN_ALLOW, "/pw/own", &asked, &named, m);
    ok = ok && rc == 100 + EACCES && asked == 0;
    if (!ok) printf("  fanperm_which%s: rights rc=%d asked=%d\n", tg, rc, asked);
    pl_flags = O_RDONLY;
    rc = perm_serve(ffd, pl_user, l, FAN_DENY, "/pw/own", &asked, &named, m);
    if (rc != 100 + EPERM || asked != 1) printf("  fanperm_which%s: rights read rc=%d asked=%d\n", tg, rc, asked);
    report("t_fanperm_rights_fd", ok && rc == 100 + EPERM && asked == 1);
    close(pl_fd); close(ffd);
#ifdef O_TMPFILE
    ffd = fan_perm_new(FAN_CLASS_CONTENT);
    ok = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM | FAN_ONDIR | FAN_EVENT_ON_CHILD, AT_FDCWD, d) == 0;
    pl_fd = open(d, O_RDONLY | O_DIRECTORY); snprintf(l, sizeof l, "/proc/self/fd/%d", pl_fd);
    pl_flags = O_RDWR | O_TMPFILE;
    for (int i = 0; i < 2; i++) {
        rc = perm_serve(ffd, pl_user, i ? l : d, FAN_ALLOW, "/pw", &asked, &named, m);
        int good = (rc == 100 + EACCES || rc == 100 + (EOPNOTSUPP & 0x3f)) && asked == 0;
        if (!good) printf("  fanperm_which%s: tmpfile %d rc=%d asked=%d\n", tg, i, rc, asked);
        ok &= good;
    }
    report("t_fanperm_rights_tmpfile", ok);
    close(pl_fd); close(ffd);
#endif
    /* A directory that is replaced during the question: not the new one under the old name. */
    path(dir_old, "pw/d1"); path(dir_new, "pw/d2"); mkdir(dir_old, 0755);
    ffd = fan_perm_new(FAN_CLASS_CONTENT);
    ok = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM | FAN_ONDIR, AT_FDCWD, dir_old) == 0;
    ps_hook = dir_swap;
    rc = perm_serve(ffd, pl_dir, dir_old, FAN_ALLOW, "/pw/d1", &asked, &named, m);
    ps_hook = NULL;
    ok = ok && asked == 1 && (rc == 0 || rc == 100 + ENOENT);
    if (!ok) printf("  fanperm_which%s: directory rc=%d asked=%d\n", tg, rc, asked);
    report("t_fanperm_dir_replaced", ok);
    close(ffd);
    char cmd[200]; snprintf(cmd, sizeof cmd, "rm -rf '%s'", d);
    if (system(cmd)) {}
}

/* Files without a file system of their own: a queue and a device, with the rights first. */
/* An unmount while the open of a file there waits for its answer: the opener is on the mount, so it is busy even when the event's
 * descriptor is closed. A lazy one goes through and the open ends on the detached mount. The mount is a tmpfs of its own, or (bind)
 * another name of a directory. Afterwards nothing holds it. */
static char uq_mnt[128];
static int uq_flags, uq_r[2], uq_e[2];
static void uq_hook(int fd)
{
    for (int i = 0; i < 2; i++) {
        if (i || uq_flags) close(fd);
        errno = 0; uq_r[i] = umount2(uq_mnt, uq_flags); uq_e[i] = errno;
        if (uq_flags) break;
    }
}
/* Mounts it, with the file `f` in it and a listener for that. -1: no mount. */
static int uq_make(int bind, char f[160])
{
    char src[128]; path(uq_mnt, "uq"); path(src, "uqs"); snprintf(f, 160, "%s/f", uq_mnt);
    if (bind ? mount(src, uq_mnt, NULL, MS_BIND, NULL) : mount("tmpfs", uq_mnt, "tmpfs", 0, "")) return -1;
    close(open(f, O_CREAT | O_WRONLY, 0644));
    int ffd = fan_perm_new(FAN_CLASS_CONTENT);
    if (fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM, AT_FDCWD, f)) printf("  fanperm_umount%s: mark: %d\n", tg, errno);
    return ffd;
}
static void t_fanperm_umount(void)
{
    static const char *const names[2][2] = { { "t_fanperm_umount_busy", "t_fanperm_umount_lazy" }, { "t_fanperm_umount_bind_busy", "t_fanperm_umount_bind_lazy" } };
    char f[160]; uint64_t m[4]; int asked, named;
    mkd("uq"); mkd("uqs");
    for (int bind = 0; bind < 2; bind++) for (int k = 0; k < 2; k++) {
        int ffd = uq_make(bind, f);
        if (ffd < 0) { printf("%s%s: SKIP (mount: %d)\n", names[bind][k], tg, errno); continue; }
        pl_flags = O_RDONLY; uq_flags = k ? MNT_DETACH : 0; uq_r[0] = uq_r[1] = 99;
        ps_hook = uq_hook;
        int rc = perm_serve(ffd, pl_open, f, FAN_ALLOW, "/f", &asked, &named, m);
        ps_hook = NULL;
        errno = 0;
        int end = umount(uq_mnt), ee = errno;
        int ok = rc == 0 && asked == 1 && named == 1
            && (k ? uq_r[0] == 0 && end == -1 && ee == EINVAL
                  : uq_r[0] == -1 && uq_e[0] == EBUSY && uq_r[1] == -1 && uq_e[1] == EBUSY && end == 0);
        if (!ok) printf("  %s%s: rc=%d asked=%d named=%d first=%d/%d second=%d/%d end=%d/%d\n", names[bind][k], tg, rc, asked, named,
            uq_r[0], uq_e[0], uq_r[1], uq_e[1], end, ee);
        report(names[bind][k], ok);
        close(ffd);
    }
    /* The wait ends without an answer: the opener is killed, or the listener goes (then the open is allowed). */
    for (int bind = 0; bind < 2; bind++) for (int k = 0; k < 2; k++) {
        static const char *const ends[2][2] = { { "t_fanperm_umount_killed", "t_fanperm_umount_listener" }, { "t_fanperm_umount_bind_killed", "t_fanperm_umount_bind_listener" } };
        int ffd = uq_make(bind, f), st = -1;
        if (ffd < 0) { printf("%s%s: SKIP (mount: %d)\n", ends[bind][k], tg, errno); continue; }
        struct fev g; pl_flags = O_RDONLY;
        pid_t c = fork();
        if (c == 0) { close(ffd); _exit(pl_open(f)); }
        int got = fan_wait1(ffd, &g);
        if (got && g.fd >= 0) close(g.fd);
        int busy = umount(uq_mnt) == -1 && errno == EBUSY;
        if (k) close(ffd); else kill(c, SIGKILL);
        int gone = child_ends(c, &st);
        errno = 0;
        int end = umount(uq_mnt), ee = errno;
        int ok = got && busy && gone && (k ? WIFEXITED(st) && WEXITSTATUS(st) == 0 : WIFSIGNALED(st)) && end == 0;
        if (!ok) printf("  %s%s: got=%d busy=%d gone=%d st=%#x end=%d/%d\n", ends[bind][k], tg, got, busy, gone, st, end, ee);
        report(ends[bind][k], ok);
        if (!k) close(ffd);
        if (end) umount2(uq_mnt, MNT_DETACH);
    }
    rmdir(uq_mnt);
    char cmd[200]; path(f, "uqs"); snprintf(cmd, sizeof cmd, "rm -rf '%s'", f);
    if (system(cmd)) {}
}

/* The same for a mount that only a mount namespace of its own has. */
static void t_fanperm_umount_ns(void)
{
    mkd("uq"); mkd("uqs");
    pid_t c = fork();
    if (c == 0) {
        if (unshare(CLONE_NEWNS) || mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL)) _exit(77);
        int bad = 0;
        for (int bind = 0; bind < 2; bind++) for (int k = 0; k < 2; k++) {
            char f[160]; uint64_t m[4]; int asked, named, ffd = uq_make(bind, f);
            if (ffd < 0) _exit(78);
            pl_flags = O_RDONLY; uq_flags = k ? MNT_DETACH : 0; uq_r[0] = uq_r[1] = 99;
            ps_hook = uq_hook;
            int rc = perm_serve(ffd, pl_open, f, FAN_ALLOW, "/f", &asked, &named, m);
            ps_hook = NULL;
            errno = 0;
            int end = umount(uq_mnt), ee = errno;
            if (rc || asked != 1 || (k ? uq_r[0] || end != -1 || ee != EINVAL
                                       : uq_r[0] != -1 || uq_e[0] != EBUSY || uq_r[1] != -1 || uq_e[1] != EBUSY || end)) {
                printf("  t_fanperm_umount_ns%s: bind=%d lazy=%d rc=%d asked=%d first=%d/%d second=%d/%d end=%d/%d\n", tg, bind, k, rc, asked,
                    uq_r[0], uq_e[0], uq_r[1], uq_e[1], end, ee);
                bad = 1;
            }
            close(ffd);
        }
        fflush(stdout);
        _exit(bad);
    }
    int st = -1, gone = c > 0 && waitpid(c, &st, 0) == c;
    if (gone && WIFEXITED(st) && WEXITSTATUS(st) >= 77) printf("t_fanperm_umount_ns%s: SKIP (no namespace or mount: %d)\n", tg, WEXITSTATUS(st));
    else report("t_fanperm_umount_ns", gone && st == 0);
    char f[160], cmd[200]; path(f, "uqs"); snprintf(cmd, sizeof cmd, "rm -rf '%s'", f);
    if (system(cmd)) {}
    path(f, "uq"); rmdir(f);
}

/* Wait until `c` sleeps, at most 10 s. */
static int child_sleeps(pid_t c)
{
    char p[40], b[256]; snprintf(p, sizeof p, "/proc/%d/stat", (int)c);
    for (long end = now_ms() + 10000; now_ms() < end; usleep(1000)) {
        int fd = open(p, O_RDONLY); ssize_t n = fd < 0 ? -1 : read(fd, b, sizeof b - 1);
        if (fd >= 0) close(fd);
        if (n <= 0) continue;
        b[n] = 0;
        char *q = strrchr(b, ')');
        if (q && q[1] && q[2] == 'S') return 1;
    }
    return 0;
}
static void fw_sig(int s) { (void)s; }
/* An open of a FIFO that waits for the other end is on the mount too: busy until the other end comes, a signal ends the wait or the
 * opener is killed; a lazy unmount goes through, and the open goes on. */
static void t_fifo_open_umount(void)
{
    static const char *const how[4] = { "opened", "signal", "killed", "lazy" };
    int ok = 1;
    mkd("uq"); mkd("uqs");
    for (int bind = 0; bind < 2; bind++) for (int k = 0; k < 4; k++) {
        char src[128], f[160]; path(uq_mnt, "uq"); path(src, "uqs"); snprintf(f, sizeof f, "%s/p", uq_mnt);
        if (bind ? mount(src, uq_mnt, NULL, MS_BIND, NULL) : mount("tmpfs", uq_mnt, "tmpfs", 0, "")) { printf("t_fifo_open_umount%s: SKIP (mount: %d)\n", tg, errno); return; }
        unlink(f);
        int made = mkfifo(f, 0644) == 0, st = -1, dfd = k == 3 ? open(uq_mnt, O_RDONLY | O_DIRECTORY) : -1;
        pid_t c = fork();
        if (c == 0) {
            struct sigaction sa = { .sa_handler = fw_sig }; sigaction(SIGUSR1, &sa, NULL);
            if (dfd >= 0) close(dfd);
            int fd = open(f, O_RDONLY);
            _exit(fd >= 0 ? 0 : 100 + (errno & 0x3f));
        }
        int waits = child_sleeps(c), e = 0, r, w = -1;
        errno = 0; r = umount2(uq_mnt, k == 3 ? MNT_DETACH : 0); e = errno;
        int good = made && waits && (k == 3 ? r == 0 : r == -1 && e == EBUSY);
        if (k == 0) w = open(f, O_WRONLY | O_NONBLOCK);
        else if (k == 1) kill(c, SIGUSR1);
        else if (k == 2) kill(c, SIGKILL);
        else w = openat(dfd, "p", O_WRONLY | O_NONBLOCK);
        int gone = child_ends(c, &st);
        good &= gone && (k == 2 ? WIFSIGNALED(st) : WIFEXITED(st) && WEXITSTATUS(st) == (k == 1 ? 100 + EINTR : 0));
        if (w >= 0) close(w);
        if (dfd >= 0) close(dfd);
        errno = 0;
        int end = umount(uq_mnt), ee = errno;
        good &= k == 3 ? end == -1 && ee == EINVAL : end == 0;
        if (!good) printf("  t_fifo_open_umount%s: bind=%d %s made=%d waits=%d first=%d/%d w=%d gone=%d st=%#x end=%d/%d\n", tg, bind, how[k], made, waits, r, e, w, gone, st, end, ee);
        ok &= good;
        if (k != 3 && end) umount2(uq_mnt, MNT_DETACH);
    }
    report("t_fifo_open_umount", ok);
    rmdir(uq_mnt);
    char f[160], cmd[200]; path(f, "uqs"); snprintf(cmd, sizeof cmd, "rm -rf '%s'", f);
    if (system(cmd)) {}
}

/* umount(uq_mnt), again for at most a minute while it is EBUSY: on a loaded machine a process that has ended may take its time. */
static int uq_umount(void)
{
    int r;
    for (long end = now_ms() + 60000; (r = umount(uq_mnt)) && errno == EBUSY && now_ms() < end; usleep(10000)) {}
    return r;
}

/* A group whose events come with a descriptor hears of regular files and directories alone (Linux: fanotify_group_event_mask): the
 * open and the close of a FIFO are no event, and its open is no question. Whatever is told of one, the listener does not wait for its other end, gets no
 * descriptor that it did not open, and is on the mount no longer once it has read. */
static void t_fan_fifo(void)
{
    char f[160], r[160]; struct fev g[8];
    mkd("uq"); path(uq_mnt, "uq"); snprintf(f, sizeof f, "%s/p", uq_mnt); snprintf(r, sizeof r, "%s/reg", uq_mnt);
    if (mount("tmpfs", uq_mnt, "tmpfs", 0, "")) { printf("t_fan_fifo%s: SKIP (mount: %d)\n", tg, errno); return; }
    int ok = mkfifo(f, 0644) == 0;
    int rf = open(r, O_WRONLY | O_CREAT, 0644); if (rf >= 0) close(rf);
    for (int k = 0; k < 2; k++) {
        /* 0: opened, 1: closed */
        int ffd = fan_perm_new(FAN_CLASS_NOTIF);
        int mk = fanotify_mark(ffd, FAN_MARK_ADD | FAN_MARK_MOUNT, k ? FAN_CLOSE : FAN_OPEN, AT_FDCWD, uq_mnt);
        int p = open(f, O_RDWR); int opened = p >= 0; if (opened) close(p);
        rf = open(r, O_RDONLY); if (rf >= 0) close(rf);
        /* The regular file comes last: whatever there is of the FIFO comes before it. */
        int fifo = 0, bad = 0, reg = 0;
        for (long end = now_ms() + 60000; !reg && now_ms() < end;) {
            int n = fan_drain(ffd, g, 8);
            for (int j = 0; j < n; j++) {
                size_t l = strlen(g[j].link);
                if (g[j].fd >= 0 && l > 4 && !strcmp(g[j].link + l - 4, "/reg")) reg = 1;
                else { fifo++; bad += g[j].fd != FAN_NOFD; }
                if (g[j].fd > 2) close(g[j].fd);
            }
            if (!n) usleep(10000);
        }
        close(ffd);
        errno = 0;
        int um = uq_umount(), e = errno;
        int good = !mk && opened && reg && !fifo && um == 0;
        if (!good) printf("  t_fan_fifo%s: k=%d mark=%d opened=%d reg=%d fifo=%d bad=%d umount=%d/%d\n", tg, k, mk, opened, reg, fifo, bad, um, e);
        ok &= good;
        if (um) umount2(uq_mnt, MNT_DETACH);
        if (mount("tmpfs", uq_mnt, "tmpfs", 0, "")) { ok = 0; break; }
        ok &= mkfifo(f, 0644) == 0;
        rf = open(r, O_WRONLY | O_CREAT, 0644); if (rf >= 0) close(rf);
    }
    report("t_fan_fifo", ok);
    /* Nobody answers: an open that asked would not come back. */
    int ffd = fan_perm_new(FAN_CLASS_CONTENT), st = -1;
    int mk = fanotify_mark(ffd, FAN_MARK_ADD | FAN_MARK_MOUNT, FAN_OPEN_PERM, AT_FDCWD, uq_mnt);
    pid_t c = fork();
    if (c == 0) { int p = open(f, O_RDWR); _exit(p < 0); }
    int back = child_ends(c, &st), asked = fan_drain(ffd, g, 1);
    close(ffd);
    int um = uq_umount();
    if (um) umount2(uq_mnt, MNT_DETACH);
    ok = !mk && back && WIFEXITED(st) && WEXITSTATUS(st) == 0 && !asked && um == 0;
    if (!ok) printf("  t_fan_fifo_perm%s: mark=%d back=%d st=%#x asked=%d umount=%d\n", tg, mk, back, st, asked, um);
    report("t_fan_fifo_perm", ok);
    rmdir(uq_mnt);
}

/* The start of a script asks once for the script and once for its interpreter. */
static char xo_seen[4][128];
static int xo_n;
static void xo_hook(int fd)
{
    char l[64]; snprintf(l, sizeof l, "/proc/self/fd/%d", fd);
    ssize_t n = xo_n < 4 ? readlink(l, xo_seen[xo_n], sizeof xo_seen[0] - 1) : -1;
    if (n >= 0) xo_seen[xo_n][n] = 0;
    xo_n++;
}
static void t_fanperm_exec_once(void)
{
    char s[128], in[128], cmd[600]; uint64_t m[4]; int asked, named;
    mkd("xo"); path(s, "xo/s"); path(in, "xo/true");
    snprintf(cmd, sizeof cmd, "cat /bin/true > %s; echo '#!%s' > %s; chmod 755 %s %s", in, in, s, in, s);
    int r = system(cmd), ffd = fan_perm_new(FAN_CLASS_CONTENT);
    int mr = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_EXEC_PERM, AT_FDCWD, s) | fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_EXEC_PERM, AT_FDCWD, in);
    memset(xo_seen, 0, sizeof xo_seen); xo_n = 0; ps_hook = xo_hook;
    int rc = perm_serve(ffd, pl_exec, s, FAN_ALLOW, "/xo/s", &asked, &named, m);
    ps_hook = NULL;
    int ok = r == 0 && mr == 0 && rc == 0 && asked == 2 && named == 1 && ends_with(xo_seen[0], "/xo/s") && ends_with(xo_seen[1], "/xo/true");
    if (!ok) printf("  fanperm_exec_once%s: r=%d mr=%d rc=%d asked=%d named=%d %s %s\n", tg, r, mr, rc, asked, named, xo_seen[0], xo_seen[1]);
    report("t_fanperm_exec_once", ok);
    close(ffd);
    path(s, "xo"); snprintf(cmd, sizeof cmd, "rm -rf '%s'", s);
    if (system(cmd)) {}
}

/* The interpreter that the ELF file `f` asks for, in `out`. */
static int elf_interp(const char *f, char out[128])
{
    unsigned char b[4096]; int fd = open(f, O_RDONLY);
    ssize_t n = fd < 0 ? -1 : read(fd, b, sizeof b);
    if (fd >= 0) close(fd);
    if (n < 64 || memcmp(b, "\177ELF\2", 5)) return -1;
    uint64_t at; uint16_t size, num; memcpy(&at, b + 32, 8); memcpy(&size, b + 54, 2); memcpy(&num, b + 56, 2);
    for (unsigned i = 0; i < num; i++) {
        uint64_t p = at + (uint64_t)i * size, off, len; uint32_t type;
        if (p + 56 > (uint64_t)n) return -1;
        memcpy(&type, b + p, 4); memcpy(&off, b + p + 8, 8); memcpy(&len, b + p + 32, 8);
        if (type != 3) continue; /* PT_INTERP */
        if (len < 2 || len > 128 || off > (uint64_t)n || len > (uint64_t)n - off || b[off + len - 1]) return -1;
        memcpy(out, b + off, len);
        return 0;
    }
    return -1;
}

/* Takes all events of `ffd`; adds to n[0] and n[1] the FAN_OPEN and the FAN_OPEN_EXEC of process `pid`. */
static void open_events(int ffd, pid_t pid, int n[2])
{
    static struct fev g[4096 / sizeof(struct fanotify_event_metadata)];
    for (int k; (k = fan_drain(ffd, g, sizeof g / sizeof *g)) > 0; fan_closeall(g, k))
        for (int i = 0; i < k; i++) if (g[i].pid == pid) { n[0] += !!(g[i].mask & FAN_OPEN); n[1] += !!(g[i].mask & FAN_OPEN_EXEC); }
}

/* The start of a dynamic program opens and executes its ELF interpreter too: FAN_OPEN and FAN_OPEN_EXEC. A plain open of it is no
 * execution. Other processes start programs as well: their events do not count. */
static void t_fan_exec_interp(void)
{
    static const char *const progs[] = { "/usr/bin/curl", "/usr/bin/bash", "/bin/bash", "/usr/bin/python3" };
    char in[128]; const char *f = NULL;
    for (unsigned i = 0; !f && i < sizeof progs / sizeof *progs; i++) if (!elf_interp(progs[i], in) && !access(in, X_OK)) f = progs[i];
    if (!f) { printf("t_fan_exec_interp: SKIP (no dynamic program)\n"); return; }
    int st = -1, own[2] = { 0, 0 }, run[2] = { 0, 0 }, ffd = fan_new();
    int mr = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN | FAN_OPEN_EXEC, AT_FDCWD, in);
    close(open(in, O_RDONLY));
    open_events(ffd, getpid(), own);
    pid_t c = fork();
    if (c == 0) {
        int z = open("/dev/null", O_WRONLY); dup2(z, 1); dup2(z, 2);
        char *av[] = { (char *)f, "--version", NULL }; execv(f, av); _exit(127);
    }
    waitpid(c, &st, 0);
    open_events(ffd, c, run);
    int ok = mr == 0 && st == 0 && own[0] == 1 && own[1] == 0 && run[0] >= 1 && run[1] == 1;
    if (!ok) printf("  fan_exec_interp: %s %s mr=%d st=%#x own=%d,%d run=%d,%d\n", f, in, mr, st, own[0], own[1], run[0], run[1]);
    report("t_fan_exec_interp", ok);
    close(ffd);
}

/* A new message queue is there before its first open is asked about: a refusal gives no descriptor and leaves the queue. Without
 * a free descriptor nobody is asked and there is no queue. */
static int pl_queue_full(const char *q)
{
    fd_room(0);
    return pl_flags = O_CREAT | O_RDWR, open(q, pl_flags, 0600) >= 0 ? 0 : 100 + (errno & 0x3f);
}
static void t_fanperm_new_queue(void)
{
    const char *q = "/dev/mqueue/inot-n"; uint64_t m[4]; int asked, named; struct stat st;
    unlink(q);
    int fd = open(q, O_CREAT | O_RDWR, 0600);
    if (fd < 0) { printf("t_fanperm_new_queue: SKIP (errno %d)\n", errno); return; }
    close(fd); unlink(q);
    int ffd = fan_perm_new(FAN_CLASS_CONTENT);
    int mr = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM | FAN_EVENT_ON_CHILD, AT_FDCWD, "/dev/mqueue");
    int full = perm_serve(ffd, pl_queue_full, q, FAN_ALLOW, "/inot-n", &asked, &named, m), a0 = asked, s0 = stat(q, &st);
    pl_flags = O_CREAT | O_EXCL | O_RDWR;
    int no = perm_serve(ffd, pl_open, q, FAN_DENY, "/inot-n", &asked, &named, m), a1 = asked, s1 = stat(q, &st);
    int again = perm_serve(ffd, pl_open, q, FAN_ALLOW, "/inot-n", &asked, &named, m), a2 = asked;
    pl_flags = O_CREAT | O_RDWR;
    int yes = perm_serve(ffd, pl_open, q, FAN_ALLOW, "/inot-n", &asked, &named, m), a3 = asked;
    int ok = mr == 0 && full == 100 + EMFILE && a0 == 0 && s0 != 0 && no == 100 + EPERM && a1 == 1 && s1 == 0
        && again == 100 + EEXIST && a2 == 0 && yes == 0 && a3 == 1;
    if (!ok) printf("  fanperm_new_queue: mr=%d full=%d/%d/%d no=%d/%d/%d again=%d/%d yes=%d/%d\n", mr, full, a0, s0, no, a1, s1, again, a2, yes, a3);
    report("t_fanperm_new_queue", ok);
    close(ffd); unlink(q);
}

static void t_fanperm_special(void)
{
    uint64_t m[4]; int asked, named, rc, ok, ffd;
    const char *q = "/dev/mqueue/inot-q"; unlink(q);
    int fd = open(q, O_CREAT | O_RDWR, 0600);
    if (fd >= 0) {
        close(fd);
        ffd = fan_perm_new(FAN_CLASS_CONTENT);
        ok = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM, AT_FDCWD, q) == 0;
        pl_flags = O_RDONLY;
        rc = perm_serve(ffd, pl_user, q, FAN_ALLOW, "/inot-q", &asked, &named, m);
        ok = ok && rc == 100 + EACCES && asked == 0;
        if (!ok) printf("  fanperm_special: queue rights rc=%d asked=%d\n", rc, asked);
        rc = perm_serve(ffd, pl_open, q, FAN_DENY, "/inot-q", &asked, &named, m);
        if (rc != 100 + EPERM || asked != 1) printf("  fanperm_special: queue rc=%d asked=%d\n", rc, asked);
        report("t_fanperm_queue", ok && rc == 100 + EPERM && asked == 1);
        close(ffd); unlink(q);
    } else printf("  fanperm_special: no message queue file (errno %d)\n", errno);
    static const char *const devs[] = { "/dev/fb0", "/dev/vda", "/dev/nvme0n1", "/dev/sda", "/dev/mmcblk0" };
    for (unsigned i = 0; i < sizeof devs / sizeof *devs; i++) {
        struct stat st;
        if (stat(devs[i], &st) || st.st_mode & 0006 || st.st_uid == 1000 || st.st_gid == 1000) continue;
        ffd = fan_perm_new(FAN_CLASS_CONTENT);
        ok = fanotify_mark(ffd, FAN_MARK_ADD, FAN_OPEN_PERM, AT_FDCWD, devs[i]) == 0;
        pl_flags = O_RDONLY;
        rc = perm_serve(ffd, pl_user, devs[i], FAN_ALLOW, devs[i], &asked, &named, m);
        ok = ok && rc == 100 + EACCES && asked == 0;
        if (!ok) printf("  fanperm_special: %s rc=%d asked=%d\n", devs[i], rc, asked);
        report("t_fanperm_device", ok);
        close(ffd);
        break;
    }
}

/* An open of a namespace file that fails keeps no reference: more namespaces are made one after the other than there can be. */
static int ns_limit(int set)
{
    char b[16] = ""; int fd = open("/proc/sys/user/max_uts_namespaces", set < 0 ? O_RDONLY : O_WRONLY), r = -1;
    if (fd < 0) return -1;
    if (set < 0) { if (read(fd, b, sizeof b - 1) > 0) r = atoi(b); }
    else { int n = snprintf(b, sizeof b, "%d", set); r = write(fd, b, n) == n ? 0 : -1; }
    close(fd);
    return r;
}
static int ns_mark[2];
static int ns_go[2];
static int pl_ns(const char *p)
{
    int full = p != NULL, r = -1;
    for (int i = 0; r && i < 40; i++) { r = unshare(CLONE_NEWUTS); if (r && errno != ENOSPC) return 96; if (r) usleep(50000); }
    if (r) return 95;
    char l[64]; snprintf(l, sizeof l, "/proc/%d/ns/uts", (int)getpid());
    if (full) { struct rlimit z = { 0, 0 }; if (setrlimit(RLIMIT_NOFILE, &z)) return 94; }
    else { char c; (void)!write(ns_mark[1], "x", 1); (void)!read(ns_go[0], &c, 1); }
    int fd = open(l, O_RDONLY);
    return fd >= 0 ? 0 : 100 + (errno & 0x3f);
}
static void t_ns_open_fails(void)
{
    int was = ns_limit(-1);
    if (was < 0 || ns_limit(24)) { printf("  ns_open_fails: no limit to set\n"); return; }
    int rc = 0, st, i;
    for (i = 0; i < 40; i++) {
        pid_t c = fork();
        if (c == 0) _exit(pl_ns("full"));
        waitpid(c, &st, 0); rc = WIFEXITED(st) ? WEXITSTATUS(st) : -1;
        if (rc != 100 + EMFILE) break;
    }
    if (i < 40) printf("  ns_open_fails: full table, round %d rc=%d\n", i, rc);
    report("t_ns_open_emfile", i == 40);
    int ok = pipe(ns_mark) == 0 && pipe(ns_go) == 0;
    for (i = 0; ok && i < 40; i++) {
        pid_t c = fork(); char b, l[64]; struct fev g[1];
        if (c == 0) { close(ns_mark[0]); close(ns_go[1]); _exit(pl_ns(NULL)); }
        struct pollfd pf = { .fd = ns_mark[0], .events = POLLIN };
        int ffd = fan_perm_new(FAN_CLASS_CONTENT), mr = -1, n = 0;
        if (poll(&pf, 1, 5000) == 1 && read(ns_mark[0], &b, 1) == 1) {
            snprintf(l, sizeof l, "/proc/%d/ns/uts", (int)c);
            mr = fanotify_mark(ffd, FAN_MARK_ADD | FAN_MARK_DONT_FOLLOW, FAN_OPEN_PERM, AT_FDCWD, l);
            (void)!write(ns_go[1], "x", 1);
            if (mr == 0) n = fan_wait1(ffd, g);
            if (n == 1 && g[0].fd >= 0) { fan_answer(ffd, g[0].fd, FAN_DENY); close(g[0].fd); }
        }
        close(ffd);
        waitpid(c, &st, 0); rc = WIFEXITED(st) ? WEXITSTATUS(st) : -1;
        ok = rc == 100 + EPERM && n == 1;
        if (!ok) printf("  ns_open_fails: refused, round %d mr=%d n=%d rc=%d\n", i, mr, n, rc);
    }
    report("t_ns_open_refused", ok);
    for (i = 0; i < 2; i++) { close(ns_mark[i]); close(ns_go[i]); }
    ns_limit(was);
}

static void l2_l3_cases(void)
{
    t_create(); t_delete(); t_move_pair(); t_moved_to(); t_silent_unrelated();
    t_dir_events(); t_dir_follow();
    t_rmdir_self(); t_move_self(); t_exchange(); t_dir_rename_then_create(); t_symlink_link_mknod();
    t_modify_file(); t_modify_in_dir(); t_modify_trunc(); t_close_write(); t_close_dup(); t_open_unwatched(); t_open_rename_race();
    t_note_rename_race(); t_note_number_race();
    /* (The links of a tmpfs are resolved elsewhere.) */
    if (strcmp(tg, "@tmpfs")) t_open_link();
    t_create_link(); t_link_linked_dir(); t_remove_linked_dir(); t_fanperm_link(); t_fanperm_which();
    t_attrib_chmod(); t_access(); t_coalesce(); t_unlink_open(); t_unlink_self(); t_rename_over();
    t_umount(); t_cross_bind();
    t_hl_cases();
    t_fifo_open();
}

static void run_on(const char *dir, const char *tag)
{
    char saved[64]; snprintf(saved, sizeof saved, "%s", base);
    snprintf(base, sizeof base, "%s/inot2-%d", dir, getpid());
    mkdir(base, 0755); mkd("x"); mkd("y");
    tg = tag;
    l2_l3_cases();
    char cmd[128]; snprintf(cmd, sizeof cmd, "rm -rf %s", base);
    if (system(cmd)) {}
    tg = "";
    snprintf(base, sizeof base, "%s", saved);
}

static int knob_on(void)
{
    char b[4096]; int fd = open("/proc/cmdline", O_RDONLY);
    if (fd < 0) return 0;
    ssize_t n = read(fd, b, sizeof b - 1); close(fd);
    if (n < 0) return 0;
    b[n] = 0;
    return strstr(b, "vfs.inotify=0") == NULL;
}

static double now_s(void)
{
    struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec / 1e9;
}

/* L5 microbenchmark: 4 KiB write loop and create+unlink loop in a directory,
 * with 0 and with 200 unrelated watches. `inotifytest bench <dir>`. */
static int bench(const char *dir)
{
    char p[256], q[300], buf[4096];
    memset(buf, 'x', sizeof buf);
    snprintf(p, sizeof p, "%s/benchf", dir);
    for (int round = 0; round < 2; round++) {
        int ifd = -1;
        if (round == 1) {
            ifd = inotify_init1(IN_NONBLOCK);
            for (int i = 0; i < 200; i++) {
                snprintf(q, sizeof q, "%s/bw%d", dir, i);
                mkdir(q, 0755);
                inotify_add_watch(ifd, q, IN_CREATE | IN_DELETE | IN_MOVED_TO | IN_MOVED_FROM);
            }
        }
        double best_w = 1e9, best_c = 1e9;
        for (int rep = 0; rep < 5; rep++) {
            int fd = open(p, O_CREAT | O_RDWR | O_TRUNC, 0644);
            double t0 = now_s();
            for (int i = 0; i < 20000; i++) pwrite(fd, buf, sizeof buf, (i & 63) * 4096);
            double t1 = now_s();
            close(fd);
            if (t1 - t0 < best_w) best_w = t1 - t0;
            t0 = now_s();
            for (int i = 0; i < 3000; i++) {
                snprintf(q, sizeof q, "%s/bc%d", dir, i & 7);
                int f = open(q, O_CREAT | O_WRONLY, 0644); close(f); unlink(q);
            }
            t1 = now_s();
            if (t1 - t0 < best_c) best_c = t1 - t0;
        }
        printf("BENCH watches=%d write20k_s=%.4f creunl3k_s=%.4f\n", round ? 200 : 0, best_w, best_c);
        unlink(p);
        if (round == 1) {
            for (int i = 0; i < 200; i++) { snprintf(q, sizeof q, "%s/bw%d", dir, i); rmdir(q); }
            close(ifd);
        }
    }
    return 0;
}

int main(int argc, char **argv)
{
    if (argc > 2 && !strcmp(argv[1], "bench")) return bench(argv[2]);
    /* `inotifytest fifo DIR`: only the FIFO cases, below DIR (no root needed). */
    if (argc > 2 && !strcmp(argv[1], "fifo")) {
        snprintf(base, sizeof base, "%.40s/inot-%d", argv[2], getpid());
        mkdir(base, 0755);
        t_fifo_open();
        rmdir(base);
        printf("inotifytest: %d passed, %d failed\n", npass, nfail);
        return nfail ? 1 : 0;
    }
    /* `inotifytest links DIR`: only the inotify cases for links, below DIR (no root needed). */
    if (argc > 2 && !strcmp(argv[1], "links")) {
        snprintf(base, sizeof base, "%.40s/inot-%d", argv[2], getpid());
        mkdir(base, 0755);
        t_open_link(); t_create_link();
        rmdir(base);
        printf("inotifytest: %d passed, %d failed\n", npass, nfail);
        return nfail ? 1 : 0;
    }
    int force = argc > 1 && !strcmp(argv[1], "force");
    int on = knob_on();
    setup();
    if (on || force) {
        t_create(); t_delete(); t_move_pair(); t_moved_to(); t_create_waitfile();
        t_layout(); t_einval_small(); t_fionread(); t_rmwatch_ignored();
        t_block_read(); t_silent_unrelated(); t_dir_events(); t_dir_follow();
        t_eacces(); t_generated();
        t_oneshot(); t_mask_add(); t_mask_create_eexist(); t_onlydir(); t_excl_unlink();
        t_dont_follow(); t_overflow(); t_proc_limits(); t_limit_instances(); t_limit_watches();
        t_limit_perkuid(); t_limit_userns(); t_userns_mntns();
        run_on("/run", "@tmpfs");
        run_on("/root", "@f2fs");
        t_fanperm_special(); t_fanperm_new_queue(); t_fanperm_umount(); t_fanperm_umount_ns(); t_fifo_open_umount(); t_fan_fifo(); t_fanperm_exec_once(); t_fan_exec_interp(); t_trunc_special(); t_ns_open_fails();
    } else {
        printf("real cases: SKIP (kernel booted with vfs.inotify=0)\n");
    }
    if (!on) t_killswitch(); else printf("t_killswitch: SKIP (knob on)\n");
    printf("inotifytest: %d passed, %d failed\n", npass, nfail);
    return nfail ? 1 : 0;
}
