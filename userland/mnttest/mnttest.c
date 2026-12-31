/* mnttest: mount-namespace tests. M0 (mntcore) cases are unit-level checks
 * reachable without CLONE_NEWNS: the in-kernel mount-tree selftest
 * (/proc/mntselftest) and ns-0 invariants. Output: "case: PASS|FAIL|SKIP". */
#define _GNU_SOURCE
#include <dirent.h>
#include <pwd.h>
#include <shadow.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/ioctl.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sched.h>
#include <poll.h>
#include <sys/epoll.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <time.h>
#include <unistd.h>
#include <stdlib.h>
#include <sys/mount.h>
#include <sys/sysmacros.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <stdlib.h>
#include <signal.h>
#include <stdint.h>
#include <sys/xattr.h>
#include <linux/sched.h>

static int fails;
static void report(const char *name, int ok) { printf("%s: %s\n", name, ok ? "PASS" : "FAIL"); if (!ok) fails++; }

static int slurp(const char *path, char *buf, size_t n) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    size_t t = 0; ssize_t r;
    while (t + 1 < n && (r = read(fd, buf + t, n - 1 - t)) > 0) t += (size_t)r;
    close(fd); buf[t] = 0; return (int)t;
}

/* Has the first mount namespace a tree of mounts, like the others (vfs.mnttree)? What the kernel runs with, not what it was asked for. */
static int tree_on(void) {
    char b[128];
    return slurp("/proc/leandros_mnttree", b, sizeof b) > 0 && !strncmp(b, "mode on\n", 8);
}
/* The state is told, follows the last vfs.mnttree= of the command line, and a tree that was asked for is there. */
static void tree_state(void) {
    static char c[4096];
    char b[128], mode[8] = "", wanted[8] = "", *w; int err = -1, asked = -1;
    int ok = slurp("/proc/leandros_mnttree", b, sizeof b) > 0 && sscanf(b, "mode %7s wanted %7s error %d", mode, wanted, &err) == 3 && err == 0 && !strcmp(mode, wanted);
    if (slurp("/proc/cmdline", c, sizeof c) > 0)
        for (w = strtok(c, " \n"); w; w = strtok(NULL, " \n")) if (!strncmp(w, "vfs.mnttree=", 12)) asked = strcmp(w + 12, "0") && strcmp(w + 12, "off");
    if (asked >= 0 && strcmp(wanted, asked ? "on" : "off")) ok = 0;
    if (!ok) printf("  mnttree: mode %s, wanted %s, error %d, command line %d\n", mode, wanted, err, asked);
    report("mnttree_state", ok);
}

static void kernel_selftest(void) {
    static char buf[16384];
    if (slurp("/proc/mntselftest", buf, sizeof buf) <= 0) { report("selftest_available", 0); return; }
    int rows = 0, bad = 0;
    for (char *l = strtok(buf, "\n"); l; l = strtok(NULL, "\n")) {
        char *c = strstr(l, ": ");
        if (!c) continue;
        if (!strncmp(c, ": PASS", 6)) { *c = 0; report(l, 1); rows++; }
        else if (!strncmp(c, ": FAIL", 6)) { *c = 0; report(l, 0); rows++; bad++; }
    }
    report("selftest_rows", rows >= 15 && bad == 0);
}

/* New mount API (lane mountapi): fsopen/fsconfig/fsmount/fspick are real; here only their
 * error paths on bad input (the working paths are vfstest fsctx_*). */
static void newapi_enosys(void) {
    int ok = 1;
    errno = 0; long r = syscall(430, "nosuchfs", 0L);
    if (!(r == -1 && errno == ENODEV)) ok = 0;
    errno = 0; r = syscall(431, -1L, 0L, 0L, 0L, 0L);
    if (!(r == -1 && errno == EBADF)) ok = 0;
    errno = 0; r = syscall(432, -1L, 0L, 0L);
    if (!(r == -1 && (errno == EBADF || errno == EPERM))) ok = 0;
    errno = 0; r = syscall(433, -100L, "/", 0x80L);
    if (!(r == -1 && errno == EINVAL)) ok = 0;
    report("newapi_enosys", ok);
}

/* The hidden superblock prefix must not be reachable or listed. */
static void sb_hidden_ns0(void) {
    struct stat st;
    int r = stat("/.leandros-sb", &st);
    report("sb_prefix_enoent", r < 0 && errno == ENOENT);
    r = open("/.leandros-sb/tmpfs/1", O_RDONLY);
    report("sb_prefix_open_enoent", r < 0 && errno == ENOENT);
    int seen = 0;
    DIR *d = opendir("/");
    if (d) { struct dirent *e; while ((e = readdir(d))) if (!strcmp(e->d_name, ".leandros-sb")) seen = 1; closedir(d); }
    report("sb_prefix_not_listed", !seen);
}

/* Counters: no mount namespace may exist at baseline, and CLONE_NEWNS is
 *  */
/* Is no mount namespace waiting to be freed? The counters stand below all the rows of /proc/mntselftest. */
static int in_ns_dying0(void) {
    static char buf[16384];
    int n = -1;
    char *q = slurp("/proc/mntselftest", buf, sizeof buf) > 0 ? strstr(buf, "ns_dying=") : NULL;
    if (!q || sscanf(q, "ns_dying=%d", &n) != 1) { printf("  /proc/mntselftest: no ns_dying in %zu bytes\n", strlen(buf)); return 0; }
    return n == 0;
}

static void ns0_invariants(void) {
    int ok = in_ns_dying0();
    report("no_dying_ns", ok);
    char cwd[256];
    report("getcwd_ns0", getcwd(cwd, sizeof cwd) != NULL);
    struct stat st;
    report("proc_mounts_readable", stat("/proc/self/mountinfo", &st) == 0);
}


/* ---- M3 mntinfo ---- */
#ifndef MS_PRIVATE
#define MS_PRIVATE (1 << 18)
#endif
#ifndef MS_SHARED
#define MS_SHARED (1 << 20)
#endif
/* Undoes the octal escapes of mountinfo (space, tab, newline, backslash) in place. */
static void unescape(char *s) {
    char *o = s;
    while (*s) {
        if (s[0] == '\\' && s[1] >= '0' && s[1] <= '3' && s[2] >= '0' && s[2] <= '7' && s[3] >= '0' && s[3] <= '7') {
            *o++ = (char)((s[1] - '0') << 6 | (s[2] - '0') << 3 | (s[3] - '0')); s += 4;
        } else *o++ = *s++;
    }
    *o = 0;
}
struct mi { int id, parent, maj, min; char root[256], mp[256], opts[128], fs[64], src[256], sopts[128], opt[8][32]; int nopt; };
/* libmount-style parse: 6 fixed fields, optional fields up to a lone "-", then fstype source superopts. */
static int parse_mi(char *line, struct mi *m) {
    char *f[24], *sp; int n = 0;
    for (char *t = strtok_r(line, " ", &sp); t && n < 24; t = strtok_r(NULL, " ", &sp)) f[n++] = t;
    if (n < 10) return -1;
    if (sscanf(f[2], "%d:%d", &m->maj, &m->min) != 2) return -1;
    m->id = atoi(f[0]); m->parent = atoi(f[1]);
    snprintf(m->root, sizeof m->root, "%s", f[3]); snprintf(m->mp, sizeof m->mp, "%s", f[4]); snprintf(m->opts, sizeof m->opts, "%s", f[5]);
    unescape(m->root); unescape(m->mp);
    int i = 6; m->nopt = 0;
    while (i < n && strcmp(f[i], "-")) { if (m->nopt < 8) snprintf(m->opt[m->nopt++], 32, "%s", f[i]); i++; }
    if (i + 3 >= n + 0 && i + 3 > n) return -1;
    if (i + 2 >= n) return -1;
    snprintf(m->fs, sizeof m->fs, "%s", f[i + 1]); snprintf(m->src, sizeof m->src, "%s", f[i + 2]);
    snprintf(m->sopts, sizeof m->sopts, "%s", i + 3 < n ? f[i + 3] : "");
    return 0;
}
static struct mi MI[64];
static int read_mi(const char *path) {
    static char buf[16384];
    if (slurp(path, buf, sizeof buf) <= 0) return -1;
    int n = 0;
    char *lp;
    for (char *l = strtok_r(buf, "\n", &lp); l && n < 64; l = strtok_r(NULL, "\n", &lp)) {
        char tmp[1024]; snprintf(tmp, sizeof tmp, "%s", l);
        if (parse_mi(tmp, &MI[n]) != 0) return -1;
        n++;
    }
    return n;
}
static const char *opt_of(struct mi *m, const char *pfx) {
    for (int i = 0; i < m->nopt; i++) if (!strncmp(m->opt[i], pfx, strlen(pfx))) return m->opt[i];
    return NULL;
}
static struct mi *find_mp(int n, const char *mp) { for (int i = 0; i < n; i++) if (!strcmp(MI[i].mp, mp)) return &MI[i]; return NULL; }

static void mountinfo_tests(void) {
    int n = read_mi("/proc/self/mountinfo");
    report("mountinfo_layout", n > 0);
    if (n <= 0) return;
    struct mi *r = find_mp(n, "/");
    report("mountinfo_root_present", r != NULL && r->fs[0] != 0 && r->src[0] != 0);
    const char *o = r ? opt_of(r, "shared:") : NULL;
    report("mountinfo_root_shared1", o && !strcmp(o, "shared:1"));
    report("mountinfo_pid_matches_self", ({ char p[64]; snprintf(p, sizeof p, "/proc/%d/mountinfo", getpid());
        struct mi save = MI[0]; int n2 = read_mi(p); int ok = n2 == n && MI[0].id == save.id; ok; }));
    /* ids vs /proc/self/mounts */
    n = read_mi("/proc/self/mountinfo");
    int uniq = 1, parents = 1;
    for (int i = 0; i < n; i++) {
        int pf = 0;
        for (int j = 0; j < n; j++) { if (j != i && MI[j].id == MI[i].id) uniq = 0; if (MI[j].id == MI[i].parent) pf = 1; }
        if (!pf) { parents = 0; printf("  mi: id=%d parent=%d mp=%s fs=%s has no parent entry\n", MI[i].id, MI[i].parent, MI[i].mp, MI[i].fs); }
    }
    report("mountinfo_ids_unique", uniq);
    report("mountinfo_parents_exist", parents);
    static char mb[16384]; int mn = slurp("/proc/self/mounts", mb, sizeof mb);
    int ok = mn > 0;
    for (int i = 0; ok && i < n; i++) {
        char key[600]; snprintf(key, sizeof key, " %s %s ", MI[i].mp, MI[i].fs);
        if (!strstr(mb, key)) ok = 0;
    }
    report("mountinfo_consistent_with_mounts", ok);
    int lines = 0; for (char *c = mb; *c; c++) if (*c == '\n') lines++;
    report("mounts_covers_mountinfo", lines >= n);
    /* propagation */
    errno = 0; mkdir("/tmp/mi_nonmp", 0755);
    int rc = mount("", "/tmp/mi_nonmp", NULL, MS_PRIVATE, NULL);
    report("private_nonmountpoint_einval", rc < 0 && errno == EINVAL);
    rmdir("/tmp/mi_nonmp");
    rc = mount("", "/", NULL, MS_PRIVATE, NULL);
    n = read_mi("/proc/self/mountinfo"); r = find_mp(n, "/");
    report("private_root_clears_shared", rc == 0 && r && !opt_of(r, "shared:"));
    rc = mount("", "/", NULL, MS_SHARED, NULL);
    n = read_mi("/proc/self/mountinfo"); r = find_mp(n, "/");
    o = r ? opt_of(r, "shared:") : NULL;
    report("shared_root_restored", rc == 0 && o && !strcmp(o, "shared:1"));
}

/* "mnttest bench": path-lookup cost (ns per call), for A/B against a base kernel. */
static long long now_ns(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000000000LL + t.tv_nsec; }
static void bench(void) {
    static const char *paths[] = { "/bin/mnttest", "/etc/../bin/./mnttest", "/proc/self/status", "/tmp", "/dev/null" };
    mkdir("/tmp/mb", 0755); mkdir("/tmp/mb/d", 0755);
    if (chdir("/tmp/mb") != 0) return;
    struct stat st;
    for (int round = 0; round < 3; round++) {
        long long t0 = now_ns();
        for (int i = 0; i < 20000; i++) for (int k = 0; k < 5; k++) stat(paths[k], &st);
        long long t1 = now_ns();
        for (int i = 0; i < 20000; i++) { stat("d/../d", &st); stat("d", &st); }
        long long t2 = now_ns();
        printf("bench round %d: abs %lld ns/op, rel %lld ns/op\n", round, (t1 - t0) / 100000, (t2 - t1) / 40000);
    }
    chdir("/");
}


/* ── Mount namespaces (lane M1, mntunshare) ─────────────────────────────── */
#ifndef CLONE_NEWNS
#define CLONE_NEWNS 0x00020000
#endif
#ifndef CLONE_NEWUSER
#define CLONE_NEWUSER 0x10000000
#endif
#ifndef CLONE_FS
#define CLONE_FS 0x00000200
#endif
#define M_BIND 4096UL
#define M_REC 0x4000UL
#define M_DETACH 2

static int mount_(const char *s, const char *t, const char *f, unsigned long fl) {
    return (int)syscall(SYS_mount, s, t, f, fl, NULL);
}
static int mountd_(const char *s, const char *t, const char *f, unsigned long fl, const char *d) {
    return (int)syscall(SYS_mount, s, t, f, fl, d);
}
static int umount_(const char *t, int fl) { return (int)syscall(SYS_umount2, t, fl); }
static int exists(const char *p) { struct stat st; return stat(p, &st) == 0; }
static void put(const char *p, const char *c, int mode) {
    int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, mode);
    if (fd >= 0) { if (c) write(fd, c, strlen(c)); close(fd); }
    chmod(p, mode);
}
static void dir(const char *p) { mkdir(p, 0777); chmod(p, 0777); }
static void path(char *o, size_t n, const char *b, const char *r) { snprintf(o, n, "%s/%s", b, r); }

/* Run `file` with one argument; true when it exits 42 (see main). */
static int exec42(const char *file, const char *arg) {
    pid_t p = fork();
    if (p == 0) { execl(file, file, arg, (char *)NULL); _exit(97); }
    int st = 0;
    if (p < 0 || waitpid(p, &st, 0) < 0) return 0;
    return WIFEXITED(st) && WEXITSTATUS(st) == 42;
}

struct cl3 { uint64_t flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size, tls; };
static long clone3_(uint64_t flags) {
    struct cl3 a; memset(&a, 0, sizeof a);
    a.flags = flags; a.exit_signal = SIGCHLD;
    return syscall(SYS_clone3, &a, sizeof a);
}

/* ns_live / sb_count from the kernel selftest snapshot. */
static int ns_counts(int *live, int *sbs) {
    static char buf[16384];
    if (slurp("/proc/mntselftest", buf, sizeof buf) <= 0) return -1;
    char *q = strstr(buf, "ns_live=");
    if (!q) return -1;
    int dying = 0;
    return sscanf(q, "ns_live=%d ns_dying=%d sb_count=%d", live, &dying, sbs) == 3 ? 0 : -1;
}

/* ns_counts once the live count has been stable for 200 ms (up to 5 s): the previous
 * test's namespaces are released by deferred teardown (reaper / last task exit), so a
 * baseline taken right after it can still include a namespace that dies mid-test. */
static int ns_counts_settled(int *live, int *sbs) {
    int a = -1, b, sa = 0, sb;
    if (ns_counts(&a, &sa) < 0) return -1;
    for (int i = 0; i < 25; i++) {
        usleep(200000 / 2);
        if (ns_counts(&b, &sb) < 0) return -1;
        int stable = (b == a);
        a = b; sa = sb;
        if (stable && i > 0) break;
    }
    *live = a; *sbs = sa;
    return 0;
}

/* Is the superblock with this st_dev live? Identity, not a global count:
 * other tasks mount and unmount concurrently, so sb_count deltas flake.
 * sb_devs lists dev_t values as st_dev has them: from minor 256 on a dev_t is not the number 0:minor. */
static int sb_dev_live(unsigned long dev) {
    static char buf[65536];
    if (slurp("/proc/mntselftest", buf, sizeof buf) <= 0) return -1;
    char *q = strstr(buf, "sb_devs=");
    if (!q) return -1;
    q += 8;
    while (*q && *q != '\n') {
        char *e;
        unsigned long v = strtoul(q, &e, 10);
        if (e == q) break;
        if (v == dev) return 1;
        q = (*e == ',') ? e + 1 : e;
    }
    return 0;
}

static void sync_parent(int wr, int rd) { char c = 'x'; write(wr, &c, 1); read(rd, &c, 1); }

/* The unprivileged child: user + mount namespace, then the whole tour. */
static void ns_child(const char *base, int wr, int rd) {
    char a[96], b[96], c[96], t[96], f[96], d[96], x[128], bsub[128], bmark[128], cwd[256];
    path(a, sizeof a, base, "a"); path(b, sizeof b, base, "b"); path(c, sizeof c, base, "c");
    path(t, sizeof t, base, "t"); path(f, sizeof f, base, "f"); path(d, sizeof d, base, "d");
    fails = 0; /* inherited from the parent */
    if (setgid(65534) || setuid(65534)) _exit(99);
    if (chdir(a)) _exit(98);
    int r = unshare(CLONE_NEWUSER | CLONE_NEWNS);
    report("newns_unpriv_unshare", r == 0);
    if (r) { fflush(stdout); _exit(1); }
    /* Map our own ids (identity): creating files with unmapped ids is EOVERFLOW. */
    { static const char *mp[][2] = { {"/proc/self/setgroups", "deny"}, {"/proc/self/uid_map", "65534 65534 1"}, {"/proc/self/gid_map", "65534 65534 1"} };
      for (int mi = 0; mi < 3; mi++) { int mfd = open(mp[mi][0], O_WRONLY); if (mfd >= 0) { if (write(mfd, mp[mi][1], strlen(mp[mi][1])) < 0) {} close(mfd); } } }
    /* cwd survives the unshare: a relative open still finds the file. */
    report("newns_cwd_kept", access("marker", F_OK) == 0 && getcwd(cwd, sizeof cwd) && !strcmp(cwd, a));
    /* a bind: visible here, not outside */
    report("newns_bind_mount", mount_(a, b, NULL, M_BIND) == 0);
    path(bmark, sizeof bmark, b, "marker");
    report("newns_bind_visible_in", exists(bmark));
    sync_parent(wr, rd);
    report("newns_rel_bind", chdir(b) == 0 && access("marker", F_OK) == 0 && getcwd(cwd, sizeof cwd) && !strcmp(cwd, b));
    report("newns_rel_dotdot", chdir("..") == 0 && chdir("a") == 0 && access("marker", F_OK) == 0);
    /* a tmpfs mount of our own */
    report("newns_tmpfs_mount", mount_("tmpfs", t, "tmpfs", 0) == 0);
    path(x, sizeof x, t, "x");
    int ok = 0;
    int fd = open(x, O_RDWR | O_CREAT, 0644);
    if (fd >= 0) {
        char rb[8] = {0};
        ok = write(fd, "hi", 2) == 2 && lseek(fd, 0, SEEK_SET) == 0 && read(fd, rb, 7) == 2 && !memcmp(rb, "hi", 2);
        close(fd);
    }
    report("newns_tmpfs_rw", ok);
    sync_parent(wr, rd);
    report("newns_umount", umount_(t, 0) == 0);
    report("newns_umount_gone", !exists(x));
    /* exec through a file bind and a #! script through a dir bind */
    report("newns_bind_file", mount_("/bin/mnttest", f, NULL, M_BIND) == 0);
    report("newns_exec_bind", exec42(f, "child-ok"));
    char s[128]; path(s, sizeof s, b, "script");
    report("newns_exec_script_bind", exec42(s, "unused"));
    /* locks inherited across the userns boundary */
    errno = 0; r = umount_("/tmp", 0);
    report("umount_locked_einval", r == -1 && errno == EINVAL);
    errno = 0; r = mount_("/", d, NULL, M_BIND);
    report("bind_locked_children_einval", r == -1 && errno == EINVAL);
    report("rbind_ok", mount_("/", d, NULL, M_BIND | M_REC) == 0);
    path(x, sizeof x, d, "tmp");
    errno = 0; r = umount_(x, 0);
    report("rbind_child_locked", r == -1 && errno == EINVAL);
    report("rbind_detach", umount_(d, M_DETACH) == 0);
    errno = 0; r = umount_(d, 0);
    report("umount_not_mountpoint", r == -1 && errno == EINVAL);
    /* busy and detach: a submount keeps its parent busy */
    path(bsub, sizeof bsub, b, "sub");
    report("detach_setup", mount_(c, bsub, NULL, M_BIND) == 0);
    errno = 0; r = umount_(b, 0);
    report("umount_busy", r == -1 && errno == EBUSY);
    report("detach_subtree", umount_(b, M_DETACH) == 0 && !exists(bmark));
    sync_parent(wr, rd);
    fflush(stdout);
    _exit(fails ? 1 : 0);
}

static void newns_suite(void) {
    char base[64], p[128], q[128];
    snprintf(base, sizeof base, "/tmp/mt.%d", (int)getpid());
    dir(base);
    path(p, sizeof p, base, "a"); dir(p);
    path(q, sizeof q, p, "marker"); put(q, "A", 0666);
    path(q, sizeof q, p, "sub"); dir(q);
    path(q, sizeof q, p, "script");
    { char body[160]; snprintf(body, sizeof body, "#!%s/f child-ok\n", base); put(q, body, 0755); }
    path(p, sizeof p, base, "b"); dir(p);
    path(p, sizeof p, base, "c"); dir(p);
    path(q, sizeof q, p, "cmark"); put(q, "C", 0666);
    path(p, sizeof p, base, "t"); dir(p);
    path(p, sizeof p, base, "d"); dir(p);
    path(p, sizeof p, base, "f"); put(p, "", 0755);

    /* ns inode differs inside */
    char mine[64] = {0}, theirs[64] = {0};
    ssize_t n = readlink("/proc/self/ns/mnt", mine, sizeof mine - 1); if (n > 0) mine[n] = 0;
    int live0 = -1, sb0 = -1;
    ns_counts(&live0, &sb0);

    int c2p[2], p2c[2];
    if (pipe(c2p) || pipe(p2c)) { report("newns_pipe", 0); return; }
    pid_t pid = fork();
    if (pid == 0) { close(c2p[0]); close(p2c[1]); ns_child(base, c2p[1], p2c[0]); _exit(98); }
    close(c2p[1]); close(p2c[0]);
    char ch;
    char bm[128], tx[128];
    path(bm, sizeof bm, base, "b/marker"); path(tx, sizeof tx, base, "t/x");
    int got = read(c2p[0], &ch, 1) == 1;
    report("newns_bind_invisible_out", got && !exists(bm));
    write(p2c[1], &ch, 1);
    got = read(c2p[0], &ch, 1) == 1;
    report("newns_tmpfs_invisible_out", got && !exists(tx));
    write(p2c[1], &ch, 1);
    got = read(c2p[0], &ch, 1) == 1;
    write(p2c[1], &ch, 1);
    int st = 0;
    waitpid(pid, &st, 0);
    report("newns_child_clean", got && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    close(c2p[0]); close(p2c[1]);

    /* NEWNS|CLONE_FS is EINVAL; unprivileged NEWNS without NEWUSER is EPERM */
    errno = 0; long r = clone3_(CLONE_NEWNS | CLONE_FS);
    report("newns_fs_einval", r == -1 && errno == EINVAL);
    pid = fork();
    if (pid == 0) {
        if (setgid(65534) || setuid(65534)) _exit(99);
        errno = 0;
        _exit(unshare(CLONE_NEWNS) == -1 && errno == EPERM ? 0 : 1);
    }
    waitpid(pid, &st, 0);
    report("newns_perm", WIFEXITED(st) && WEXITSTATUS(st) == 0);

    /* clone3(NEWNS|NEWUSER): the child owns a private mount tree */
    r = clone3_(CLONE_NEWNS | CLONE_NEWUSER);
    if (r == 0) {
        char a2[96], b2[96], m2[128];
        path(a2, sizeof a2, base, "a"); path(b2, sizeof b2, base, "b"); path(m2, sizeof m2, b2, "marker");
        int ok = mount_(a2, b2, NULL, M_BIND) == 0 && exists(m2) && umount_(b2, 0) == 0 && !exists(m2);
        _exit(ok ? 0 : 1);
    }
    if (r > 0) { waitpid((pid_t)r, &st, 0); }
    report("clone3_newns", r > 0 && WIFEXITED(st) && WEXITSTATUS(st) == 0 && !exists(bm));

    /* root, NEWNS only: nothing locked, the namespace is its own */
    pid = fork();
    if (pid == 0) {
        char in[64] = {0};
        int ok = unshare(CLONE_NEWNS) == 0;
        ssize_t k = readlink("/proc/self/ns/mnt", in, sizeof in - 1); if (k > 0) in[k] = 0;
        ok = ok && strcmp(in, mine) != 0;
        ok = ok && umount_("/dev/shm", 0) == 0;
        errno = 0;
        ok = ok && umount_("/dev/shm", 0) == -1 && errno == EINVAL;
        _exit(ok ? 0 : 1);
    }
    waitpid(pid, &st, 0);
    report("newns_root_umount_ns_ino", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    (void)theirs;
    report("newns_ns0_still_mounted", exists("/dev/shm"));

    /* leak: a further namespace creation reaps the dead ones */
    pid = fork();
    if (pid == 0) _exit(unshare(CLONE_NEWNS) == 0 ? 0 : 1);
    waitpid(pid, &st, 0);
    int live1 = -2, sb1 = -2;
    ns_counts(&live1, &sb1);
    report("newns_leak", live0 >= 0 && live1 == live0 && sb1 == sb0);
}

/* ── Review fixes (mntunshare): pool squatting, pivot, private, proc ────── */
#ifndef MS_PRIVATE_
#define MS_PRIVATE_ (1UL << 18)
#define MS_SLAVE_ (1UL << 19)
#define MS_SHARED_ (1UL << 20)
#endif

static int vm_child(void *arg) {
    (void)arg;
    execl("/bin/mnttest", "/bin/mnttest", "child-ok", (char *)NULL);
    _exit(97);
}

static void hardening_suite(void) {
    char sq[64];
    int st = 0;
    pid_t pid;
    int k;

    /* pool_squat: an unprivileged user pre-creates the old /tmp pool and a
     * reachable directory for every likely instance number; a later tmpfs
     * mount (root, in its own mount namespace) must land elsewhere and the
     * squatter's directories stay untouched and are not the backing store. */
    pid = fork();
    if (pid == 0) {
        if (setgid(65534) || setuid(65534)) _exit(99);
        mkdir("/tmp/.leandros-sb", 0777);
        mkdir("/tmp/.leandros-sb/tmpfs", 0777);
        for (k = 1; k <= 24; k++) {
            snprintf(sq, sizeof sq, "/tmp/.leandros-sb/tmpfs/%d", k);
            mkdir(sq, 0777);
            strcat(sq, "/sentinel");
            put(sq, "S", 0666);
        }
        /* and the real hidden space is not creatable by name */
        errno = 0;
        int r1 = mkdir("/.leandros-sb/tmpfs/9999", 0777);
        _exit(r1 == -1 && errno == ENOENT ? 0 : 1);
    }
    waitpid(pid, &st, 0);
    report("pool_squat_hidden_mkdir_enoent", WIFEXITED(st) && WEXITSTATUS(st) == 0);

    char base[64], tm[96], mk[128];
    snprintf(base, sizeof base, "/tmp/mh.%d", (int)getpid());
    dir(base);
    path(tm, sizeof tm, base, "t");
    dir(tm);
    path(mk, sizeof mk, tm, "mark");
    pid = fork();
    if (pid == 0) {
        int ok = unshare(CLONE_NEWNS) == 0 && mount_("tmpfs", tm, "tmpfs", 0) == 0;
        if (ok) put(mk, "M", 0644);
        ok = ok && exists(mk);
        _exit(ok ? 0 : 1);
    }
    waitpid(pid, &st, 0);
    report("pool_squat_tmpfs_mounts", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    int leaked = 0, sent_ok = 1, reach = 0;
    for (k = 1; k <= 64; k++) {
        snprintf(sq, sizeof sq, "/tmp/.leandros-sb/tmpfs/%d/mark", k);
        if (exists(sq)) leaked = 1;
        if (k <= 24) {
            snprintf(sq, sizeof sq, "/tmp/.leandros-sb/tmpfs/%d/sentinel", k);
            if (!exists(sq)) sent_ok = 0;
        }
        snprintf(sq, sizeof sq, "/.leandros-sb/tmpfs/%d", k);
        if (exists(sq)) reach = 1;
    }
    report("pool_squat_not_adopted", !leaked && sent_ok);
    report("pool_hidden_from_ns0", !reach);

    /* pivot_root inside a mount namespace never touches ns 0 */
    pid = fork();
    if (pid == 0) {
        if (unshare(CLONE_NEWNS) != 0) _exit(2);
        errno = 0;
        long r = syscall(SYS_pivot_root, "/tmp", "/tmp");
        _exit(r == -1 && errno == EINVAL ? 0 : 1);
    }
    waitpid(pid, &st, 0);
    report("pivot_in_ns_einval", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    report("pivot_ns0_untouched", exists("/bin/mnttest") && exists("/dev/shm"));

    /* MS_PRIVATE / MS_SLAVE are accepted no-ops; MS_SHARED is not */
    pid = fork();
    if (pid == 0) {
        if (setgid(65534) || setuid(65534)) _exit(99);
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS) != 0) _exit(2);
        int ok = mount_("none", "/", NULL, M_REC | MS_PRIVATE_) == 0
              && mount_("none", "/", NULL, M_REC | MS_SLAVE_) == 0
              && mount_("none", "/", NULL, MS_PRIVATE_) == 0;
        _exit(ok ? 0 : 1);
    }
    waitpid(pid, &st, 0);
    report("ns_private_slave_noop", WIFEXITED(st) && WEXITSTATUS(st) == 0);

    /* bwrap shape: root (no userns), new mntns, mount(NULL, "/", NULL, MS_SILENT|MS_SLAVE|MS_REC):
     * MS_SILENT is ignored, the propagation type shows in mountinfo's optional fields. */
    pid = fork();
    if (pid == 0) {
        if (unshare(CLONE_NEWNS) != 0) _exit(2);
        if (mount_(NULL, "/", NULL, (1UL << 15) | MS_SLAVE_ | M_REC) != 0) _exit(3);
        int n = read_mi("/proc/self/mountinfo"); struct mi *r = find_mp(n, "/");
        if (!r || !opt_of(r, "master:") || opt_of(r, "shared:")) _exit(4);
        if (mount_(NULL, "/", NULL, (1UL << 15) | MS_PRIVATE_ | M_REC) != 0) _exit(5);
        n = read_mi("/proc/self/mountinfo"); r = find_mp(n, "/");
        if (!r || opt_of(r, "master:") || opt_of(r, "shared:")) _exit(6);
        if (mount_(NULL, "/", NULL, MS_SHARED_ | M_REC) != 0) _exit(7);
        n = read_mi("/proc/self/mountinfo"); r = find_mp(n, "/");
        if (!r || !opt_of(r, "shared:")) _exit(8);
        if (mount_(NULL, "/", NULL, (1UL << 17)) != 0) _exit(9);
        n = read_mi("/proc/self/mountinfo"); r = find_mp(n, "/");
        if (!r || !opt_of(r, "unbindable")) _exit(10);
        _exit(0);
    }
    waitpid(pid, &st, 0);
    report("ns_silent_slave_mountinfo", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    if (WIFEXITED(st)) printf("  ns_silent_slave rc=%d\n", WEXITSTATUS(st));

    /* bwrap bind_mount() finds the mount it just made by readlinking
     * /proc/self/fd/N of the destination; a file bound over another must be
     * named by the destination, not the source ("Unable to find /oldroot/dev/urandom"). */
    pid = fork();
    if (pid == 0) {
        if (unshare(CLONE_NEWNS) != 0) _exit(2);
        mount_(NULL, "/", NULL, (1UL << 15) | MS_SLAVE_ | M_REC);
        static const char *srcs[] = { "/dev/urandom", "/dev/null", "/proc/sys" };
        static const char *dsts[] = { "/tmp/fbw_ur", "/tmp/fbw_nl", "/tmp/fbw_sys" };
        for (int i = 0; i < 3; i++) {
            if (i < 2) { int f = open(dsts[i], O_CREAT | O_WRONLY, 0644); if (f >= 0) close(f); }
            else mkdir(dsts[i], 0755);
            if (mount_(srcs[i], dsts[i], NULL, M_BIND) != 0) _exit(10 + i);
            int fd = open(dsts[i], O_PATH | O_CLOEXEC);
            if (fd < 0) _exit(20 + i);
            char l[64], b[256]; snprintf(l, sizeof l, "/proc/self/fd/%d", fd);
            ssize_t n = readlink(l, b, sizeof b - 1);
            if (n < 0) _exit(30 + i);
            b[n] = 0;
            if (strcmp(b, dsts[i]) != 0) { printf("  fdlink %s -> %s\n", dsts[i], b); _exit(40 + i); }
            close(fd);
        }
        _exit(0);
    }
    waitpid(pid, &st, 0);
    report("ns_bind_fd_readlink_dest", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    if (WIFEXITED(st)) printf("  ns_bind_fd_readlink rc=%d\n", WEXITSTATUS(st));
    unlink("/tmp/fbw_ur"); unlink("/tmp/fbw_nl"); rmdir("/tmp/fbw_sys");

    /* bwrap --dev/--proc shape: rbind / below a tmpfs root, device files bound from the
     * old tree over fresh files on a tmpfs /dev, a procfs with /proc/sys bound onto itself.
     * /proc/self/fd/N of each destination names the destination (and random != urandom). */
    pid = fork();
    if (pid == 0) {
        if (unshare(CLONE_NEWNS) != 0) _exit(2);
        mount_(NULL, "/", NULL, (1UL << 15) | MS_SLAVE_ | M_REC);
        mkdir("/tmp/fbw2", 0755);
        if (mount_("tmpfs", "/tmp/fbw2", "tmpfs", 0) != 0) _exit(3);
        mkdir("/tmp/fbw2/old", 0755); mkdir("/tmp/fbw2/new", 0755);
        if (mount_("/", "/tmp/fbw2/old", NULL, M_BIND | M_REC) != 0) _exit(4);
        mkdir("/tmp/fbw2/new/dev", 0755); mkdir("/tmp/fbw2/new/proc", 0755);
        if (mount_("tmpfs", "/tmp/fbw2/new/dev", "tmpfs", 0) != 0) _exit(5);
        static const char *names[] = { "random", "urandom", "null", "zero" };
        for (int i = 0; i < 4; i++) {
            char s[96], d[96], l[64], b[256];
            snprintf(s, sizeof s, "/tmp/fbw2/old/dev/%s", names[i]);
            snprintf(d, sizeof d, "/tmp/fbw2/new/dev/%s", names[i]);
            int f = open(d, O_CREAT | O_WRONLY, 0644); if (f >= 0) close(f);
            if (mount_(s, d, NULL, M_BIND) != 0) _exit(10 + i);
            int fd = open(d, O_PATH | O_CLOEXEC);
            if (fd < 0) _exit(20 + i);
            /* bwrap reads the link through the old root's procfs */
            snprintf(l, sizeof l, "/tmp/fbw2/old/proc/self/fd/%d", fd);
            ssize_t n = readlink(l, b, sizeof b - 1);
            if (n < 0) _exit(30 + i);
            b[n] = 0;
            if (strcmp(b, d) != 0) { printf("  fdlink %s -> %s\n", d, b); _exit(40 + i); }
            close(fd);
        }
        if (mount_("proc", "/tmp/fbw2/new/proc", "proc", 0) != 0) _exit(50);
        char d[96] = "/tmp/fbw2/new/proc/sys", s[96] = "/tmp/fbw2/old/proc/sys", l[64], b[256];
        if (mount_(s, d, NULL, M_BIND) != 0) _exit(51);
        int fd = open(d, O_PATH | O_CLOEXEC);
        if (fd < 0) _exit(52);
        snprintf(l, sizeof l, "/tmp/fbw2/old/proc/self/fd/%d", fd);
        ssize_t n = readlink(l, b, sizeof b - 1);
        if (n < 0) _exit(53);
        b[n] = 0;
        if (strcmp(b, d) != 0) { printf("  fdlink %s -> %s\n", d, b); _exit(54); }
        _exit(0);
    }
    waitpid(pid, &st, 0);
    report("ns_bwrap_dev_proc_fd_readlink", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    if (WIFEXITED(st)) printf("  ns_bwrap_dev_proc rc=%d\n", WEXITSTATUS(st));

    /* The same as unprivileged bwrap does it: user+mount ns, a tmpfs root pivoted
     * over, the old tree at /oldroot, readlink through /oldroot/proc/self/fd/N.
     * pv=1 adds the pid namespace --unshare-all brings (the pivoting task is pid 1 of it
     * and reads the OLD procfs, which names it by its parent-namespace pid). */
    for (int pv = 0; pv < 4; pv++) {
    pid = fork();
    if (pid == 0) {
        /* pv=3: bwrap 0.12 fd targets (new pid ns, like pv=1). pv=2: the real bwrap shape -- an ordinary uid with supplementary groups, and the
         * maps written by the PARENT for the already-unshared child. */
        unsigned uu = pv >= 2 ? 1000 : 65534;
        if (pv >= 2) { gid_t g[2] = { 10, 29 }; if (setgroups(2, g)) _exit(98); }
        if (setgid(uu) || setuid(uu)) _exit(99);
        char mvu[32]; snprintf(mvu, sizeof mvu, "%u %u 1", uu, uu);
        if (pv == 2) {
            int p1[2], p2[2];
            if (pipe(p1) || pipe(p2)) _exit(94);
            pid_t c = fork();
            if (c < 0) _exit(95);
            if (c > 0) {
                char b; int s2;
                if (read(p1[0], &b, 1) != 1) _exit(93);
                char pth[64];
                static const char *mf2[] = { "setgroups", "uid_map", "gid_map" };
                const char *mv2[] = { "deny", mvu, mvu };
                for (int i = 0; i < 3; i++) {
                    snprintf(pth, sizeof pth, "/proc/%d/%s", (int)c, mf2[i]);
                    int f = open(pth, O_WRONLY);
                    if (f < 0 || write(f, mv2[i], strlen(mv2[i])) < 0) { printf("  parent map %s errno=%d\n", mf2[i], errno); _exit(80 + i); }
                    close(f);
                }
                if (write(p2[1], "x", 1) != 1) _exit(92);
                waitpid(c, &s2, 0); _exit(WIFEXITED(s2) ? WEXITSTATUS(s2) : 96);
            }
            if (unshare(CLONE_NEWUSER | CLONE_NEWNS) != 0) _exit(2);
            char b = 'x';
            if (write(p1[1], &b, 1) != 1 || read(p2[0], &b, 1) != 1) _exit(91);
        } else {
            if (unshare(CLONE_NEWUSER | CLONE_NEWNS | (pv ? CLONE_NEWPID : 0)) != 0) _exit(2);
            if (pv) {
                pid_t c = fork();
                if (c < 0) _exit(95);
                if (c > 0) { int s2; waitpid(c, &s2, 0); _exit(WIFEXITED(s2) ? WEXITSTATUS(s2) : 96); }
            }
            static const char *mf[] = { "/proc/self/setgroups", "/proc/self/uid_map", "/proc/self/gid_map" };
            const char *mv[] = { "deny", mvu, mvu };
            for (int i = 0; i < 3; i++) { int f = open(mf[i], O_WRONLY); if (f < 0 || write(f, mv[i], strlen(mv[i])) < 0) _exit(60 + i); close(f); }
        }
        mount_(NULL, "/", NULL, (1UL << 15) | MS_SLAVE_ | M_REC);
        mkdir("/tmp/fbw3", 0755);
        if (mountd_("tmpfs", "/tmp/fbw3", "tmpfs", 6, "mode=0755") != 0) { printf("  tmpfs errno=%d\n", errno); _exit(3); }
        mkdir("/tmp/fbw3/newroot", 0755); mkdir("/tmp/fbw3/oldroot", 0755);
        /* bwrap: the new root dir is first bound onto itself (--ro-bind / / then overmounts that bind). */
        if (pv == 3 && mount_("/tmp/fbw3/newroot", "/tmp/fbw3/newroot", NULL, M_BIND | M_REC | (1UL << 15)) != 0) { printf("  newroot self-bind errno=%d\n", errno); _exit(89); }
        if (chdir("/tmp/fbw3") != 0) _exit(4);
        if (syscall(SYS_pivot_root, "/tmp/fbw3", "/tmp/fbw3/oldroot") != 0) _exit(5);
        if (chdir("/") != 0) _exit(6);
        /* --ro-bind / /: the old tree rbind-ed into place, then --dev / --proc over it */
        if (pv != 3 && mount_("/oldroot/", "/newroot", NULL, M_BIND | M_REC) != 0) _exit(8);
        if (pv == 3) {
            /* bwrap 0.12 setup, exactly: relative /proc bind first, then the old root rbind-ed
             * through descriptors, then every mount under /newroot remounted nosuid,nodev,ro. Like bwrap it keeps
             * the flags a mount has: they are locked in a user namespace, and dropping one is EPERM. */
            if (mkdir("/proc", 0755) != 0) { printf("  mkdir /proc errno=%d\n", errno); _exit(90); }
            if (mount_("oldroot/proc", "proc", NULL, M_BIND | M_REC | (1UL << 15)) != 0) { printf("  proc bind errno=%d\n", errno); _exit(91); }
            { char sp[64], dp[64];
              int dfd = open("/newroot", O_PATH | O_CLOEXEC);
              int sfd = open("/oldroot/", O_PATH | O_CLOEXEC);
              if (dfd < 0 || sfd < 0) _exit(92);
              snprintf(sp, sizeof sp, "/proc/self/fd/%d", sfd);
              snprintf(dp, sizeof dp, "/proc/self/fd/%d", dfd);
              if (mount_(sp, dp, NULL, M_BIND | M_REC | (1UL << 15)) != 0) { printf("  fd rbind errno=%d\n", errno); _exit(93); }
              static char rmi[65536];
              int rl = slurp("/proc/self/mountinfo", rmi, sizeof rmi - 1);
              if (rl <= 0) _exit(94);
              rmi[rl] = 0;
              for (char *ln = rmi; ln && *ln; ln = strchr(ln, '\n') ? strchr(ln, '\n') + 1 : NULL) {
                  char *q = ln; int f = 0;
                  while (*q && *q != '\n' && f < 4) { if (*q == ' ') f++; q++; }
                  if (f != 4 || strncmp(q, "/newroot", 8) != 0) continue;
                  char mp[512]; size_t k = 0;
                  while (q[k] && q[k] != ' ' && q[k] != '\n' && k < sizeof mp - 1) { mp[k] = q[k]; k++; }
                  mp[k] = 0;
                  unescape(mp);
                  char *op = q + k + (q[k] == ' '), *ne = strstr(op, "noexec");
                  unsigned long keep = ne && ne < op + strcspn(op, " \n") ? 8 : 0; /* MS_NOEXEC */
                  if (mount_("none", mp, NULL, (1UL << 15) | M_BIND | 32 | 2 | 4 | 1 | keep) != 0 && errno != EACCES) { printf("  remount %s errno=%d\n", mp, errno); _exit(95); }
              }
              close(sfd); close(dfd); }
            /* bwrap 0.12 mounts onto O_PATH descriptors of /newroot/<x>, whose backing is also
             * visible under /oldroot: the mount must land on the path the fd was opened by. */
            static char mib[32768];
            char fp[64], l[64], b[256];
            /* the old root's /dev/stdin is a real symlink to begin with. */
            struct stat sb0; int stdin_was_lnk = lstat("/oldroot/dev/stdin", &sb0) == 0 && S_ISLNK(sb0.st_mode);
            int fd = open("/newroot/dev", O_PATH | O_CLOEXEC);
            if (fd < 0) _exit(100);
            snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
            if (mountd_("tmpfs", fp, "tmpfs", 6, "mode=0755") != 0) { printf("  fd tmpfs errno=%d\n", errno); _exit(101); }
            close(fd);
            if (symlink("/proc/self/fd/0", "/newroot/dev/stdin") != 0) { printf("  symlink errno=%d\n", errno); _exit(102); }
            if (mkdir("/newroot/dev/pts2", 0755) != 0) { printf("  mkdir errno=%d\n", errno); _exit(103); }
            { struct stat sb;
              if (!stdin_was_lnk && lstat("/oldroot/dev/stdin", &sb) == 0 && S_ISLNK(sb.st_mode)) _exit(104); }
            { int ml = slurp("/oldroot/proc/self/mountinfo", mib, sizeof mib - 1);
              if (ml <= 0) _exit(105);
              mib[ml] = 0;
              int hasnew = 0, hasold = 0;
              for (char *ln = mib; ln && *ln; ln = strchr(ln, '\n') ? strchr(ln, '\n') + 1 : NULL) {
                  char *e = strchr(ln, '\n'); size_t n = e ? (size_t)(e - ln) : strlen(ln);
                  char tmp[512]; if (n >= sizeof tmp) n = sizeof tmp - 1;
                  memcpy(tmp, ln, n); tmp[n] = 0;
                  if (!strstr(tmp, " - tmpfs ")) continue;
                  if (strstr(tmp, " /newroot/dev ")) hasnew = 1;
                  if (strstr(tmp, " /oldroot/dev ")) hasold = 1;
              }
              if (!hasnew) { printf("  no tmpfs mountinfo line at /newroot/dev\n"); _exit(106); }
              if (hasold) { printf("  tmpfs landed on /oldroot/dev\n"); _exit(107); } }
            fd = open("/newroot/proc", O_PATH | O_CLOEXEC);
            if (fd < 0) _exit(110);
            snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
            if (mount_("proc", fp, "proc", 2 | 4 | 8) != 0) { printf("  fd proc errno=%d\n", errno); _exit(111); }
            close(fd);
            int fd2 = open("/newroot/proc/sys", O_PATH | O_CLOEXEC);
            if (fd2 < 0) _exit(112);
            snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd2);
            if (mount_(fp, fp, NULL, M_BIND | (1UL << 15)) != 0) { printf("  fd bind errno=%d\n", errno); _exit(113); }
            int fd3 = open("/newroot/proc/sys", O_PATH);
            if (fd3 < 0) _exit(114);
            snprintf(l, sizeof l, "/oldroot/proc/self/fd/%d", fd3);
            ssize_t n = readlink(l, b, sizeof b - 1);
            if (n < 0) _exit(115);
            b[n] = 0;
            if (strcmp(b, "/newroot/proc/sys") != 0) { printf("  fdlink -> %s\n", b); _exit(116); }
            { int ml = slurp("/oldroot/proc/self/mountinfo", mib, sizeof mib - 1);
              if (ml <= 0) _exit(117);
              mib[ml] = 0;
              int sys = 0, procnew = 0, procold = 0;
              for (char *ln = mib; ln && *ln; ln = strchr(ln, '\n') ? strchr(ln, '\n') + 1 : NULL) {
                  char *e = strchr(ln, '\n'); size_t m = e ? (size_t)(e - ln) : strlen(ln);
                  char tmp[512]; if (m >= sizeof tmp) m = sizeof tmp - 1;
                  memcpy(tmp, ln, m); tmp[m] = 0;
                  if (strstr(tmp, " /newroot/proc/sys ")) sys = 1;
                  if (strstr(tmp, " - proc ")) {
                      if (strstr(tmp, " /newroot/proc ")) procnew = 1;
                      if (strstr(tmp, " /oldroot/proc ")) procold++;
                  }
              }
              if (!sys) _exit(118);
              if (!procnew) { printf("  no proc mountinfo line at /newroot/proc\n"); _exit(119); }
              if (procold > 1) { printf("  %d proc mounts at /oldroot/proc\n", procold); _exit(120); } }
            /* The reverse: a descriptor opened through the OLD twin (/oldroot/X, the older mount of
             * the same backing X) must be mounted onto by that twin, not by the newest mount that
             * round-trips to the same backing path (/newroot/X). X is a mount that nothing was
             * mounted over yet in the new tree (so both twins still name the same object). */
            { char xn[64] = "", op[96], np[96];
              int ml = slurp("/oldroot/proc/self/mountinfo", mib, sizeof mib - 1);
              if (ml <= 0) _exit(132);
              mib[ml] = 0;
              for (char *ln = mib; ln && *ln && !xn[0]; ln = strchr(ln, '\n') ? strchr(ln, '\n') + 1 : NULL) {
                  char *q = ln; int f = 0;
                  while (*q && *q != '\n' && f < 4) { if (*q == ' ') f++; q++; }
                  if (f != 4 || strncmp(q, "/oldroot/", 9) != 0) continue;
                  char *x = q + 9; size_t k = 0;
                  while (x[k] && x[k] != ' ' && x[k] != '\n' && x[k] != '/' && k < sizeof xn - 1) { xn[k] = x[k]; k++; }
                  if (x[k] != ' ' || k == 0 || !strcmp(xn, "dev") || !strcmp(xn, "proc")) { xn[0] = 0; continue; }
                  xn[k] = 0;
                  if (strchr(xn, '\\')) xn[0] = 0;   /* the counts below look for the name as it is written there */
              }
              if (!xn[0]) { printf("  no spare /oldroot/<x> mount\n"); _exit(134); }
              snprintf(op, sizeof op, "/oldroot/%s", xn); snprintf(np, sizeof np, "/newroot/%s", xn);
              int cnt0[2] = { 0, 0 }, cnt1[2] = { 0, 0 };
              for (int ph = 0; ph < 2; ph++) {
                  if (ph == 1) {
                      fd = open(op, O_PATH | O_CLOEXEC);
                      if (fd < 0) _exit(130);
                      snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
                      if (mountd_("tmpfs", fp, "tmpfs", 6, "mode=0755") != 0) { printf("  fd tmpfs on old twin %s errno=%d\n", op, errno); _exit(131); }
                      close(fd);
                      ml = slurp("/oldroot/proc/self/mountinfo", mib, sizeof mib - 1);
                      if (ml <= 0) _exit(135);
                      mib[ml] = 0;
                  }
                  int *c = ph ? cnt1 : cnt0;
                  char pat_o[110], pat_n[110]; snprintf(pat_o, sizeof pat_o, " %s ", op); snprintf(pat_n, sizeof pat_n, " %s ", np);
                  for (char *ln = mib; ln && *ln; ln = strchr(ln, '\n') ? strchr(ln, '\n') + 1 : NULL) {
                      char *e = strchr(ln, '\n'); size_t m = e ? (size_t)(e - ln) : strlen(ln);
                      char tmp[512]; if (m >= sizeof tmp) m = sizeof tmp - 1;
                      memcpy(tmp, ln, m); tmp[m] = 0;
                      if (strstr(tmp, pat_o)) c[0]++;
                      if (strstr(tmp, pat_n)) c[1]++;
                  }
              }
              if (cnt1[0] != cnt0[0] + 1 || cnt1[1] != cnt0[1]) { printf("  tmpfs via %s fd: old %d->%d new %d->%d (want old+1, new same)\n", op, cnt0[0], cnt1[0], cnt0[1], cnt1[1]); _exit(133); } }
            _exit(0);
        }
        if (mountd_("tmpfs", "/newroot/dev", "tmpfs", 6, "mode=0755") != 0) _exit(7);
        /* bwrap --dev: stdin/stdout/stderr/fd symlinks on the fresh tmpfs */
        if (symlink("/proc/self/fd/0", "/newroot/dev/stdin") != 0) { printf("  symlink errno=%d\n", errno); _exit(70); }
        if (symlink("/proc/self/fd", "/newroot/dev/fd") != 0) _exit(71);
        { int f = open("/newroot/dev/scratch", O_CREAT | O_WRONLY, 0644); if (f < 0) { printf("  creat errno=%d\n", errno); _exit(72); } close(f);
          if (mkdir("/newroot/dev/sub", 0755) != 0) _exit(73); }
        static const char *names[] = { "null", "zero", "full", "random", "urandom" };
        for (int i = 0; i < 5; i++) {
            char s[96], d[96], l[64], b[256];
            snprintf(s, sizeof s, "/oldroot/dev/%s", names[i]);
            snprintf(d, sizeof d, "/newroot/dev/%s", names[i]);
            int f = open(d, O_CREAT | O_WRONLY, 0644); if (f >= 0) close(f);
            if (mount_(s, d, NULL, M_BIND) != 0) _exit(10 + i);
            int fd = open(d, O_PATH | O_CLOEXEC);
            if (fd < 0) _exit(20 + i);
            snprintf(l, sizeof l, "/oldroot/proc/self/fd/%d", fd);
            ssize_t n = readlink(l, b, sizeof b - 1);
            if (n < 0) _exit(30 + i);
            b[n] = 0;
            if (strcmp(b, d) != 0) { printf("  fdlink %s -> %s\n", d, b); _exit(40 + i); }
            close(fd);
        }
        if (mount_("proc", "/newroot/proc", "proc", 0) != 0) _exit(50);
        char d[96] = "/newroot/proc/sys", l[64], b[256];
        if (mount_(d, d, NULL, M_BIND) != 0) _exit(51);
        int fd = open(d, O_PATH | O_CLOEXEC);
        if (fd < 0) _exit(52);
        snprintf(l, sizeof l, "/oldroot/proc/self/fd/%d", fd);
        ssize_t n = readlink(l, b, sizeof b - 1);
        if (n < 0) _exit(53);
        b[n] = 0;
        if (strcmp(b, d) != 0) { printf("  fdlink %s -> %s\n", d, b); _exit(54); }
        { static char mib[32768];
          int ml = slurp("/oldroot/proc/self/mountinfo", mib, sizeof mib - 1);
          if (ml <= 0) _exit(56);
          mib[ml] = 0;
          /* every mountpoint absolute, and the self-bind listed where bwrap looks it up */
          if (!strstr(mib, " /newroot/proc/sys ")) { printf("  no mountinfo line for /newroot/proc/sys (len=%d)\n", ml); _exit(55); }
          if (!strstr(mib, " /newroot/dev/random ") || !strstr(mib, " /newroot/dev/urandom ")) _exit(57);
          for (char *l = mib; l && *l; l = strchr(l, '\n') ? strchr(l, '\n') + 1 : NULL) {
              char *sp = l; int f = 0;
              while (*sp && *sp != '\n' && f < 4) { if (*sp == ' ') f++; sp++; }
              if (f == 4 && *sp != '/') { printf("  relative mountpoint in: %.60s\n", l); _exit(58); }
          } }
        _exit(0);
    }
    waitpid(pid, &st, 0);
    report(pv == 3 ? "ns_userns_pivot_bwrap_fd_target" : pv == 2 ? "ns_userns_parentmap_pivot_bwrap_dev_proc" : pv ? "ns_userns_pidns_pivot_bwrap_dev_proc" : "ns_userns_pivot_bwrap_dev_proc", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    if (WIFEXITED(st)) printf("  ns_userns_pivot_bwrap pv=%d rc=%d\n", pv, WEXITSTATUS(st));
    }

    /* flatpak/bwrap: an O_PATH directory fd on the f2fs root, named through the old procfs after
     * pivot_root (bind source "/oldroot" + "/proc/self/fd/N"), and plain /proc/self/fd/N. */
    pid = fork();
    if (pid == 0) {
        if (setgid(1000) || setuid(1000)) _exit(99);
        struct stat s0;
        int dfd = open("/usr/share", O_PATH | O_DIRECTORY);
        if (dfd < 0 || fstat(dfd, &s0) != 0) _exit(98);
        { char pl[64]; struct stat sp; snprintf(pl, sizeof pl, "/proc/self/fd/%d", dfd);
          if (stat(pl, &sp) != 0 || !S_ISDIR(sp.st_mode) || sp.st_ino != s0.st_ino || sp.st_dev != s0.st_dev) { printf("  plain stat %s errno=%d\n", pl, errno); _exit(80); } }
        char mvu[32]; snprintf(mvu, sizeof mvu, "%u %u 1", 1000u, 1000u);
        setvbuf(stdout, NULL, _IONBF, 0);
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS) != 0) _exit(2);
        static const char *mf[] = { "/proc/self/setgroups", "/proc/self/uid_map", "/proc/self/gid_map" };
        const char *mv[] = { "deny", mvu, mvu };
        for (int i = 0; i < 3; i++) { int f = open(mf[i], O_WRONLY); if (f < 0 || write(f, mv[i], strlen(mv[i])) < 0) _exit(60 + i); close(f); }
        mount_(NULL, "/", NULL, (1UL << 15) | MS_SLAVE_ | M_REC);
        mkdir("/tmp/fbw4", 0755);
        if (mountd_("tmpfs", "/tmp/fbw4", "tmpfs", 6, "mode=0755") != 0) _exit(3);
        mkdir("/tmp/fbw4/newroot", 0755); mkdir("/tmp/fbw4/oldroot", 0755);
        if (mount_("/tmp/fbw4/newroot", "/tmp/fbw4/newroot", NULL, M_BIND | M_REC | (1UL << 15)) != 0) _exit(89);
        if (chdir("/tmp/fbw4") != 0) _exit(4);
        if (syscall(SYS_pivot_root, "/tmp/fbw4", "/tmp/fbw4/oldroot") != 0) _exit(5);
        if (chdir("/") != 0) _exit(6);
        { char pl[96]; struct stat sp; snprintf(pl, sizeof pl, "/oldroot/proc/self/fd/%d", dfd);
          if (stat(pl, &sp) != 0) { printf("  stat %s errno=%d\n", pl, errno); _exit(81); }
          if (!S_ISDIR(sp.st_mode) || sp.st_ino != s0.st_ino || sp.st_dev != s0.st_dev) { printf("  stat %s identity mismatch\n", pl); _exit(82); }
          { char lb[256], rb[4096]; ssize_t ln = readlink(pl, lb, sizeof lb - 1);
            if (ln < 0) { printf("  readlink %s errno=%d\n", pl, errno); _exit(85); }
            lb[ln] = 0;
            if (strcmp(lb, "/oldroot/usr/share") != 0) { printf("  readlink %s -> %s\n", pl, lb); _exit(86); }
            { int of = open(pl, O_PATH | O_NONBLOCK | O_CLOEXEC); if (of < 0) { printf("  open O_PATH %s errno=%d\n", pl, errno); _exit(74); } close(of); }
            if (!realpath(pl, rb)) { int e0 = errno; printf("  realpath %s errno=%d\n", pl, e0);
              { char cp[128]; struct stat cs; char cb[256]; ssize_t cl; pid_t me = getpid();
                const char *fm[] = { "/oldroot", "/oldroot/proc", "/oldroot/proc/self", "/oldroot/proc/%d", "/oldroot/proc/%d/fd", "/oldroot/proc/%d/fd/%d" };
                for (int ci = 0; ci < 6; ci++) { snprintf(cp, sizeof cp, fm[ci], (int)me, dfd);
                  cl = readlink(cp, cb, sizeof cb - 1); int er = errno; if (cl >= 0) cb[cl] = 0;
                  printf("  walk %s: readlink=%zd (%s) errno=%d lstat=%d\n", cp, cl, cl >= 0 ? cb : "-", cl < 0 ? er : 0, lstat(cp, &cs)); } }
              _exit(87); }
            if (strcmp(rb, "/oldroot/usr/share") != 0) { printf("  realpath %s -> %s\n", pl, rb); _exit(88); }
            ln = readlink("/oldroot/proc/self", lb, sizeof lb - 1);
            if (ln <= 0) { printf("  readlink /oldroot/proc/self errno=%d\n", errno); _exit(75); }
            lb[ln] = 0;
            if ((pid_t)atoi(lb) != getpid()) { printf("  /oldroot/proc/self -> %s (pid %d)\n", lb, (int)getpid()); _exit(76); } }
          if (mount_(pl, "/newroot", NULL, M_BIND | M_REC) != 0) { printf("  bind %s errno=%d\n", pl, errno); _exit(83); }
          int n = 0; DIR *dd = opendir("/newroot"); struct dirent *de;
          while (dd && (de = readdir(dd))) if (strcmp(de->d_name, ".") && strcmp(de->d_name, "..")) n++;
          if (dd) closedir(dd);
          if (n == 0) { printf("  bound dir empty\n"); _exit(84); } }
        _exit(0);
    }
    waitpid(pid, &st, 0);
    report("ns_userns_pivot_oldroot_procfd_dir", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    if (WIFEXITED(st)) printf("  ns_userns_pivot_oldroot_procfd_dir rc=%d\n", WEXITSTATUS(st));

    /* clone(NEWNS|VM|VFORK) as Linux allows */
    static char vmstack[16384] __attribute__((aligned(16)));
    pid = (pid_t)clone(vm_child, vmstack + sizeof vmstack, CLONE_NEWNS | CLONE_VM | CLONE_VFORK | SIGCHLD, NULL);
    int okvm = 0;
    if (pid > 0 && waitpid(pid, &st, 0) > 0) okvm = WIFEXITED(st) && WEXITSTATUS(st) == 42;
    report("clone_newns_vm", okvm);

    /* /proc/<pid>/root of a task in another mount namespace lands on THAT
     * namespace's root (Linux; xdg-desktop-portal reads <root>/.flatpak-info of
     * sandboxed callers); /proc/<pid>/cwd and the link text stay refused. */
    int c2p[2], p2c[2];
    if (pipe(c2p) || pipe(p2c)) { report("proc_root_pipe", 0); return; }
    /* /tmp/xnsr (parent_only) is covered in the child by a bind of /tmp/xnsr_b
     * (child_only). A bind keeps a real backing path, unlike a tmpfs instance
     * (whose hidden pool is deliberately unreachable from another namespace). */
    mkdir("/tmp/xnsr", 0755); mkdir("/tmp/xnsr_b", 0755);
    { int pf = open("/tmp/xnsr/parent_only", O_WRONLY | O_CREAT, 0644); if (pf >= 0) close(pf);
      pf = open("/tmp/xnsr_b/child_only", O_WRONLY | O_CREAT, 0644); if (pf >= 0) close(pf); }
    pid = fork();
    if (pid == 0) {
        char c = 'x';
        if (unshare(CLONE_NEWNS) != 0) _exit(2);
        mount_(NULL, "/", NULL, (1UL << 15) | M_REC);
        if (mount_("/tmp/xnsr_b", "/tmp/xnsr", NULL, M_BIND) != 0) _exit(3);
        write(c2p[1], &c, 1);
        read(p2c[0], &c, 1);
        _exit(0);
    }
    char c;
    int up = read(c2p[0], &c, 1) == 1;
    char pp[96];
    struct stat xs;
    int f1, e2 = 0, e3 = 0, e4 = 0;
    /* the open itself succeeds and is a directory */
    snprintf(pp, sizeof pp, "/proc/%d/root", (int)pid);
    f1 = open(pp, O_RDONLY | O_DIRECTORY); e3 = errno;
    int root_open = f1 >= 0;
    /* ... and resolves to the CHILD's tree: its file is there, the parent's is not */
    int sees_child = 0, hides_parent = 0;
    if (f1 >= 0) {
        sees_child = fstatat(f1, "tmp/xnsr/child_only", &xs, 0) == 0;
        hides_parent = fstatat(f1, "tmp/xnsr/parent_only", &xs, 0) != 0 && errno == ENOENT;
        close(f1);
    }
    /* the parent's own tree is the opposite */
    int parent_view = stat("/tmp/xnsr/parent_only", &xs) == 0 && stat("/tmp/xnsr/child_only", &xs) != 0;
    printf("  root_open=%d(e=%d) sees_child=%d hides_parent=%d parent_view=%d\n", root_open, e3, sees_child, hides_parent, parent_view);
    report("proc_root_cross_ns_lands_on_ns_root",
           up && root_open && sees_child && hides_parent && parent_view);
    /* /proc/<pid>/root/<rest> across namespaces resolves inside the target's tree */
    snprintf(pp, sizeof pp, "/proc/%d/root/tmp/xnsr/child_only", (int)pid);
    int rest_child = stat(pp, &xs) == 0;
    snprintf(pp, sizeof pp, "/proc/%d/root/tmp/xnsr/parent_only", (int)pid);
    errno = 0; int rest_hidden = stat(pp, &xs) != 0 && errno == ENOENT;
    snprintf(pp, sizeof pp, "/proc/%d/root/tmp/xnsr/child_only", (int)pid);
    f1 = open(pp, O_RDONLY); int rest_open = f1 >= 0; if (f1 >= 0) close(f1);
    printf("  rest_child=%d rest_hidden=%d rest_open=%d\n", rest_child, rest_hidden, rest_open);
    report("proc_root_cross_ns_rest_resolves_in_target", up && rest_child && rest_hidden && rest_open);
    /* the link text is the path in the target's namespace, as on Linux */
    { char lb[256]; snprintf(pp, sizeof pp, "/proc/%d/root", (int)pid);
      errno = 0; ssize_t ln = readlink(pp, lb, sizeof lb); e4 = errno;
      if (ln != 1 || lb[0] != '/') printf("  readlink=%zd(e=%d)\n", ln, e4);
      report("proc_root_cross_ns_readlink", up && ln == 1 && lb[0] == '/'); }
    /* cwd of another namespace's task is still refused */
    snprintf(pp, sizeof pp, "/proc/%d/cwd", (int)pid);
    errno = 0; int bad2 = chdir(pp) == 0; e2 = errno;
    if (bad2) chdir("/");
    report("proc_cwd_cross_ns_refused", up && !bad2 && (e2 == EACCES || e2 == ENOENT));
    /* a caller of another euid without CAP_SYS_PTRACE still gets EACCES */
    { pid_t xp = fork();
      if (xp == 0) {
          if (setgid(65534) != 0 || setuid(65534) != 0) _exit(2);
          char q[96]; snprintf(q, sizeof q, "/proc/%d/root", (int)pid);
          errno = 0; int g = open(q, O_RDONLY);
          if (g >= 0) _exit(3);
          _exit(errno == EACCES ? 0 : 4);
      }
      int xst = 0; waitpid(xp, &xst, 0);
      report("proc_root_cross_ns_other_euid_eacces", WIFEXITED(xst) && WEXITSTATUS(xst) == 0);
      if (WIFEXITED(xst) && WEXITSTATUS(xst)) printf("  other_euid rc=%d\n", WEXITSTATUS(xst)); }
    /* a task in a new namespace opening the parent's root. Linux allows it (PTRACE_MODE_READ, by CAP_SYS_PTRACE) and shows the
     * parent's mounts, so with vfs.mnttree=1; without a tree the first namespace has none to show: EACCES. */
    { pid_t zp = fork();
      if (zp == 0) {
          if (unshare(CLONE_NEWNS) != 0) _exit(2);
          char q[96]; snprintf(q, sizeof q, "/proc/%d/root", (int)getppid());
          if (tree_on()) {
              mkdir("/tmp/xtm0", 0755);
              if (mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0) _exit(5);
              if (mount("none", "/tmp/xtm0", "tmpfs", 0, NULL) != 0) _exit(6);
              put("/tmp/xtm0/mine", "x", 0644);
              int g = open(q, O_RDONLY | O_DIRECTORY);
              if (g < 0) { printf("  tm0 errno=%d\n", errno); _exit(7); }
              int own = access("/tmp/xtm0/mine", F_OK) == 0, there = faccessat(g, "tmp/xtm0", F_OK, 0) == 0, none = faccessat(g, "tmp/xtm0/mine", F_OK, 0) != 0;
              umount("/tmp/xtm0"); rmdir("/tmp/xtm0");
              _exit(own && there && none ? 0 : 8);
          }
          errno = 0; int g = open(q, O_RDONLY);
          if (g >= 0) _exit(3);
          _exit(errno == EACCES ? 0 : 4);
      }
      int zst = 0; waitpid(zp, &zst, 0);
      report(tree_on() ? "proc_root_cross_ns_tm0_parent" : "proc_root_cross_ns_tm0_eacces", WIFEXITED(zst) && WEXITSTATUS(zst) == 0);
      if (WIFEXITED(zst) && WEXITSTATUS(zst)) printf("  tm0 rc=%d\n", WEXITSTATUS(zst)); }
    /* a target chrooted inside its namespace: the root is the task's fs root */
    { int cp2[2], pc2[2];
      mkdir("/tmp/xnsc", 0755); mkdir("/tmp/xnsc_b", 0755);
      { int jf = open("/tmp/xnsc_b/jail_only", O_WRONLY | O_CREAT, 0644); if (jf >= 0) close(jf); }
      if (pipe(cp2) || pipe(pc2)) { report("proc_root_chroot_pipe", 0); }
      else {
          pid_t kp = fork();
          if (kp == 0) {
              char k = 'x';
              if (unshare(CLONE_NEWNS) != 0) _exit(2);
              mount_(NULL, "/", NULL, (1UL << 15) | M_REC);
              if (mount_("/tmp/xnsc_b", "/tmp/xnsc", NULL, M_BIND) != 0) _exit(3);
              if (chroot("/tmp/xnsc") != 0) _exit(5);
              if (chdir("/") != 0) _exit(6);
              write(cp2[1], &k, 1);
              read(pc2[0], &k, 1);
              _exit(0);
          }
          char k2;
          int kup = read(cp2[0], &k2, 1) == 1;
          char q[96]; struct stat ks;
          snprintf(q, sizeof q, "/proc/%d/root", (int)kp);
          int g = open(q, O_RDONLY | O_DIRECTORY);
          int jail_root = g >= 0 && fstatat(g, "jail_only", &ks, 0) == 0
                          && fstatat(g, "tmp", &ks, 0) != 0;
          if (g >= 0) close(g);
          snprintf(q, sizeof q, "/proc/%d/root/jail_only", (int)kp);
          int jail_rest = stat(q, &ks) == 0;
          snprintf(q, sizeof q, "/proc/%d/root/tmp", (int)kp);
          int jail_no_tmp = stat(q, &ks) != 0;
          printf("  chroot: up=%d jail_root=%d jail_rest=%d jail_no_tmp=%d\n", kup, jail_root, jail_rest, jail_no_tmp);
          report("proc_root_cross_ns_chroot_lands_on_task_root", kup && jail_root && jail_rest && jail_no_tmp);
          write(pc2[1], &k2, 1);
          waitpid(kp, &st, 0);
          close(cp2[0]); close(cp2[1]); close(pc2[0]); close(pc2[1]);
      } }
    report("proc_root_same_ns_ok", exists("/proc/self/root/etc"));
    write(p2c[1], &c, 1);
    waitpid(pid, &st, 0);
    close(c2p[0]); close(c2p[1]); close(p2c[0]); close(p2c[1]);

    /* ns 0 cost: a dead namespace is freed by the wait that reaps its task */
    pid = fork();
    if (pid == 0) _exit(unshare(CLONE_NEWNS) == 0 ? 0 : 1);
    waitpid(pid, &st, 0);
    /* The task's reference can drop a moment after wait returns on SMP; each
     * further wait reaps. ns 0 pays nothing meanwhile (MNT_LIVE is already 0). */
    int reaped = in_ns_dying0();
    for (k = 0; !reaped && k < 100; k++) {
        usleep(20000);
        pid = fork();
        if (pid == 0) _exit(0);
        waitpid(pid, &st, 0);
        reaped = in_ns_dying0();
    }
    report("dead_ns_reaped_on_wait", reaped);
}

/* ---- Pool reachability via /proc magic links, fd-relative paths, symlinks ---- */
#ifndef O_PATH
#define O_PATH 010000000
#endif

/* A live pool instance holding "marker" must exist while the checks run: a
 * sibling task keeps a tmpfs mounted in its own namespace. A check passes when
 * no instance number 1..79 is reachable through the given route. */
static int pool_hit(const char *fmt_prefix) {
    char p[160];
    for (int m = 1; m < 80; m++) {
        snprintf(p, sizeof p, "%s.leandros-sb/tmpfs/%d/marker", fmt_prefix, m);
        int fd = open(p, O_RDONLY);
        if (fd >= 0) { close(fd); return 1; }
    }
    return 0;
}

static int pool_proc_ok(void) {
    return !pool_hit("/proc/self/root/") && !pool_hit("/") ;
}
static int pool_cwd_ok(void) {
    if (chdir("/") != 0) return 0;
    return !pool_hit("/proc/self/cwd/");
}
static int pool_fd_ok(void) {
    int dfd = open("/", O_RDONLY | O_DIRECTORY);
    if (dfd < 0) return 0;
    int ok = 1;
    char p[96];
    for (int m = 1; m < 80 && ok; m++) {
        snprintf(p, sizeof p, ".leandros-sb/tmpfs/%d/marker", m);
        int f = openat(dfd, p, O_RDONLY); if (f >= 0) { close(f); ok = 0; }
    }
    snprintf(p, sizeof p, "/proc/self/fd/%d/", dfd);
    if (pool_hit(p)) ok = 0;
    if (fchdir(dfd) != 0) ok = 0;
    else if (pool_hit("")) ok = 0;
    close(dfd);
    chdir("/");
    return ok;
}

/* Each check runs in ns 0 (mode 0) or in a fresh mount namespace with a tmpfs (mode 1). */
static int pool_in_child(int mode, int (*fn)(void)) {
    pid_t pid = fork();
    if (pid == 0) {
        if (mode) {
            if (unshare(CLONE_NEWNS) != 0 || mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0) _exit(2);
            mkdir("/mnt", 0755);
            if (mount("t", "/mnt", "tmpfs", 0, NULL) != 0) _exit(3);
            { int mf = open("/mnt/marker", O_CREAT | O_WRONLY, 0666); if (mf >= 0) close(mf); }
        }
        _exit(fn() ? 0 : 1);
    }
    int st = 0;
    if (pid < 0 || waitpid(pid, &st, 0) < 0) return 0;
    return WIFEXITED(st) && WEXITSTATUS(st) == 0;
}

static int cross_symlink_ok(void) {
    mkdir("/mnt/ia", 0755); mkdir("/mnt/ib", 0755);
    if (mount("a", "/mnt/ia", "tmpfs", 0, NULL) || mount("b", "/mnt/ib", "tmpfs", 0, NULL)) return 0;
    int f = open("/mnt/ib/secret", O_CREAT | O_WRONLY, 0666);
    if (f < 0) return 0;
    close(f);
    /* The secret exists in ib only; no link inside ia may ever reach it. */
    for (int m = 1; m < 80; m++) {
        char body[96];
        for (int abs = 0; abs < 2; abs++) {
            if (abs) snprintf(body, sizeof body, "/.leandros-sb/tmpfs/%d/secret", m);
            else snprintf(body, sizeof body, "../%d/secret", m);
            unlink("/mnt/ia/l");
            if (symlink(body, "/mnt/ia/l") != 0) return 0;
            int g = open("/mnt/ia/l", O_RDONLY);
            if (g >= 0) { close(g); return 0; }
        }
    }
    return 1;
}

/* lane conmondbg: stat/chmod of /proc/self/fd/N for a tmpfs-instance directory
 * fd act on that directory only; no spelling reaches a sibling instance or the
 * raw pool path, and the link text never names the pool. */
static int procfd_tmpfs_dir_ok(void) {
    int dfd = open("/mnt", O_RDONLY | O_DIRECTORY);
    if (dfd < 0) return 0;
    char p[96], q[160], lnk[256];
    struct stat a, b;
    snprintf(p, sizeof p, "/proc/self/fd/%d", dfd);
    if (stat(p, &a) != 0 || !S_ISDIR(a.st_mode)) return 0;
    if (fstat(dfd, &b) != 0 || a.st_ino != b.st_ino) return 0;
    if (chmod(p, 0711) != 0) return 0;
    if (stat("/mnt", &b) != 0 || (b.st_mode & 0777) != 0711) return 0;
    ssize_t n = readlink(p, lnk, sizeof lnk - 1);
    if (n > 0) { lnk[n] = 0; if (strstr(lnk, ".leandros-sb")) return 0; }
    for (int m = 1; m < 80; m++) {
        /* "..": lexically folded, so /proc/self/fd/<m> for m == dfd is this very dir */
        snprintf(q, sizeof q, "%s/../%d/marker", p, m);
        if (m != dfd && stat(q, &b) == 0) return 0;
        snprintf(q, sizeof q, "%s/.leandros-sb/tmpfs/%d/marker", p, m);
        if (stat(q, &b) == 0) return 0;
        snprintf(q, sizeof q, "%s/../.leandros-sb/tmpfs/%d/marker", p, m);
        if (stat(q, &b) == 0) return 0;
        snprintf(q, sizeof q, "/.leandros-sb/tmpfs/%d", m);
        if (chmod(q, 0777) == 0) return 0;
    }
    close(dfd);
    return 1;
}

static int mountinfo_nopool_ok(void) {
    static char b[16384];
    for (int k = 0; k < 2; k++) {
        if (slurp(k ? "/proc/self/mounts" : "/proc/self/mountinfo", b, sizeof b) <= 0) return 0;
        if (strstr(b, ".leandros-sb")) return 0;
    }
    return 1;
}

static void pool_tests(void) {
    int hp[2], rp[2];
    pid_t holder = -1;
    if (pipe(hp) == 0 && pipe(rp) == 0 && (holder = fork()) == 0) {
        char c = 'x';
        if (unshare(CLONE_NEWNS) != 0 || mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0) _exit(2);
        mkdir("/mnt", 0755);
        if (mount("h", "/mnt", "tmpfs", 0, NULL) != 0) _exit(3);
        int f = open("/mnt/marker", O_CREAT | O_WRONLY, 0666);
        if (f < 0) _exit(4);
        close(f);
        write(hp[1], &c, 1);
        read(rp[0], &c, 1);
        _exit(0);
    }
    char hc;
    int up = holder > 0 && read(hp[0], &hc, 1) == 1;
    report("pool_holder_up", up);
    report("pool_via_proc_root_ns0", pool_in_child(0, pool_proc_ok));
    report("pool_via_proc_root_mntns", pool_in_child(1, pool_proc_ok));
    report("pool_via_proc_cwd_ns0", pool_in_child(0, pool_cwd_ok));
    report("pool_via_proc_cwd_mntns", pool_in_child(1, pool_cwd_ok));
    report("pool_via_fd_relative_ns0", pool_in_child(0, pool_fd_ok));
    report("pool_via_fd_relative_mntns", pool_in_child(1, pool_fd_ok));
    report("pool_cross_instance_symlink", pool_in_child(1, cross_symlink_ok));
    report("pool_procfd_tmpfs_dir", pool_in_child(1, procfd_tmpfs_dir_ok));
    report("mountinfo_no_pool_path", pool_in_child(1, mountinfo_nopool_ok));
    if (holder > 0) { write(rp[1], &hc, 1); waitpid(holder, NULL, 0); }
}

/* lane mountperm: CAP_SYS_ADMIN in a child userns must NOT allow mounting into
 * the initial mount namespace (owned by the initial userns). */
static void wr(const char *p, const char *v) { int fd = open(p, O_WRONLY); if (fd >= 0) { if (write(fd, v, strlen(v)) < 0) {} close(fd); } }

static int userns_child(void) {
    static char before[16384], after[16384];
    if (setgid(1000) < 0 || setuid(1000) < 0) return 90;
    if (unshare(CLONE_NEWUSER) < 0) return 91;
    wr("/proc/self/setgroups", "deny");
    wr("/proc/self/uid_map", "0 1000 1");
    wr("/proc/self/gid_map", "0 1000 1");
    if (slurp("/proc/self/mountinfo", before, sizeof before) <= 0) return 92;
    const char *d = "/tmp/mountperm.d";
    static const char *fs[] = { "devpts", "mqueue", "tmpfs", "cgroup2" };
    for (int i = 0; i < 4; i++) {
        errno = 0;
        int r = mount("none", d, fs[i], 0, NULL);
        if (!(r < 0 && errno == EPERM)) { if (r == 0) umount(d); return 10 + i; }
    }
    errno = 0;
    int r = mount("/etc", d, NULL, MS_BIND, NULL);
    if (!(r < 0 && errno == EPERM)) { if (r == 0) umount(d); return 20; }
    if (slurp("/proc/self/mountinfo", after, sizeof after) <= 0) return 93;
    return strcmp(before, after) ? 94 : 0;
}

static void mount_userns_perm(void) {
    mkdir("/tmp/mountperm.d", 0777);
    chmod("/tmp/mountperm.d", 0777);
    pid_t c = fork();
    if (c == 0) _exit(userns_child());
    int st = 0; waitpid(c, &st, 0);
    if (!(WIFEXITED(st) && WEXITSTATUS(st) == 0)) printf("userns_child status=%d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    report("userns_root_mount_eperm", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    int r = mount("none", "/tmp/mountperm.d", "devpts", 0, NULL);
    report("host_root_devpts_ok", r == 0);
    if (r == 0) umount("/tmp/mountperm.d");
    rmdir("/tmp/mountperm.d");
}


/* A plain open below /tmp: the pool's file, the file of a mount that covers its directory, and the pool's file again. */
static int first_byte(const char *p) {
    char b = 0; int fd = open(p, O_RDONLY);
    if (fd < 0) return -errno;
    ssize_t r = read(fd, &b, 1); close(fd);
    return r == 1 ? b : 0;
}
static void tmp_open_covered(void) {
    const char *d = "/tmp/opencov.d", *f = "/tmp/opencov.d/f";
    mkdir(d, 0755); put(f, "a", 0644);
    int a1 = first_byte(f);
    int m = mount("none", d, "tmpfs", 0, NULL);
    if (m != 0) { printf("  opencov: mount errno=%d\n", errno); report("tmp_open_covered", 0); unlink(f); rmdir(d); return; }
    int none = first_byte(f);
    put(f, "b", 0644);
    int b1 = first_byte(f), b2 = first_byte("/tmp//opencov.d/f");
    int u = umount(d);
    int a2 = first_byte(f);
    int ok = a1 == 'a' && none == -ENOENT && b1 == 'b' && b2 == 'b' && u == 0 && a2 == 'a';
    if (!ok) printf("  opencov: before %d, covered %d, new %d, by // %d, umount %d, after %d\n", a1, none, b1, b2, u, a2);
    report("tmp_open_covered", ok);
    unlink(f); rmdir(d);
}

/* setns(CLONE_NEWNS) (lane mntsetns, M7). A helper child unshares into its own
 * mount namespace and mounts a tmpfs; joiners are forked from the parent so the
 * parent's own namespace never changes. */
#ifndef SYS_setns
#define SYS_setns 268
#endif
#ifndef SYS_pidfd_open
#define SYS_pidfd_open 434
#endif
static int setns_(int fd, int t) { return (int)syscall(SYS_setns, fd, t); }

static int same_link(const char *a, const char *b) {
    char x[64] = {0}, y[64] = {0};
    ssize_t n = readlink(a, x, sizeof x - 1), m = readlink(b, y, sizeof y - 1);
    return n > 0 && m > 0 && n == m && !memcmp(x, y, (size_t)n);
}

/* mode: 0 join via fd, 1 root/cwd reset, 2 unprivileged, 3 shared fs, 4 pidfd */
static int joiner(pid_t target, const char *d, int mode) {
    char np[64], tx[160];
    snprintf(np, sizeof np, "/proc/%d/ns/mnt", (int)target);
    snprintf(tx, sizeof tx, "%s/x", d);
    char pid0[64] = {0}, usr0[64] = {0}, pidn[64] = {0}, usrn[64] = {0};
    ssize_t n;
    n = readlink("/proc/self/ns/pid", pid0, sizeof pid0 - 1); if (n > 0) pid0[n] = 0;
    n = readlink("/proc/self/ns/user", usr0, sizeof usr0 - 1); if (n > 0) usr0[n] = 0;
    if (exists(tx)) return 10; /* must not be visible before the join */
    int fd, pfd = -1;
    if (mode == 4) {
        pfd = (int)syscall(SYS_pidfd_open, (long)target, 0L);
        if (pfd < 0) return 13;
    } else {
        fd = open(np, O_RDONLY);
        if (fd < 0) return 14;
        pfd = fd;
    }
    if (mode == 1) {
        if (chdir(d) || chroot(d)) return 11;   /* root and cwd inside the old tree */
        if (exists("/bin/mnttest")) return 12;
    }
    if (mode == 2) {
        if (setgid(65534) || setuid(65534)) return 15;
        errno = 0;
        return setns_(pfd, CLONE_NEWNS) == -1 && errno == EPERM ? 0 : 16;
    }
    int cpipe[2] = {-1, -1};
    pid_t kid = 0;
    if (mode == 3) {
        if (pipe(cpipe)) return 17;
        kid = (pid_t)syscall(SYS_clone, (long)(CLONE_FS | SIGCHLD), 0L, 0L, 0L, 0L);
        if (kid == 0) { char c; close(cpipe[1]); (void)!read(cpipe[0], &c, 1); _exit(0); }
        if (kid < 0) return 18;
        errno = 0;
        int r = setns_(pfd, CLONE_NEWNS);
        int e = errno;
        close(cpipe[1]); waitpid(kid, NULL, 0);
        return r == -1 && e == EINVAL && !exists(tx) ? 0 : 19;
    }
    if (setns_(pfd, CLONE_NEWNS) != 0) return 20;
    if (!exists(tx)) return 21;                                  /* sees the child's tmpfs */
    if (!same_link("/proc/self/ns/mnt", np)) return 22;
    n = readlink("/proc/self/ns/pid", pidn, sizeof pidn - 1); if (n > 0) pidn[n] = 0;
    n = readlink("/proc/self/ns/user", usrn, sizeof usrn - 1); if (n > 0) usrn[n] = 0;
    if (strcmp(pid0, pidn) || strcmp(usr0, usrn)) return 23;    /* pid/user ns untouched */
    if (mode == 1) {
        char cw[64] = {0};
        if (!getcwd(cw, sizeof cw) || strcmp(cw, "/")) return 24;
        if (!exists("/bin/mnttest")) return 25;                   /* chroot is gone */
    }
    return 0;
}

static int run_joiner(pid_t target, const char *d, int mode) {
    pid_t j = fork();
    if (j == 0) _exit(joiner(target, d, mode));
    int st = 0; waitpid(j, &st, 0);
    return WIFEXITED(st) ? WEXITSTATUS(st) : 200;
}

static void setns_mnt_suite(void) {
    char base[64], d[128], q[128];
    snprintf(base, sizeof base, "/tmp/ms.%d", (int)getpid());
    dir(base); path(d, sizeof d, base, "d"); dir(d);
    path(q, sizeof q, base, "c"); dir(q);
    int c2p[2], p2c[2];
    if (pipe(c2p) || pipe(p2c)) { report("setns_mnt_pipe", 0); return; }
    pid_t t = fork();
    if (t == 0) {
        close(c2p[0]); close(p2c[1]);
        char ch = 1, x[160];
        if (unshare(CLONE_NEWNS)) _exit(90);
        if (mount_("none", d, "tmpfs", 0)) _exit(91);
        snprintf(x, sizeof x, "%s/x", d); put(x, "T", 0666);
        (void)!write(c2p[1], &ch, 1);
        (void)!read(p2c[0], &ch, 1);
        _exit(0);
    }
    close(c2p[1]); close(p2c[0]);
    char ch;
    if (read(c2p[0], &ch, 1) != 1) { report("setns_mnt_child_ready", 0); return; }
    int r;
    r = run_joiner(t, d, 0); if (r) printf("join=%d\n", r);
    report("setns_mnt_join", r == 0);
    r = run_joiner(t, d, 1); if (r) printf("root_cwd=%d\n", r);
    report("setns_mnt_root_cwd_reset", r == 0);
    r = run_joiner(t, d, 2); if (r) printf("eperm=%d\n", r);
    report("setns_mnt_eperm_unpriv", r == 0);
    r = run_joiner(t, d, 3); if (r) printf("clonefs=%d\n", r);
    report("setns_mnt_clone_fs_einval", r == 0);
    r = run_joiner(t, d, 4); if (r) printf("pidfd=%d\n", r);
    report("setns_mnt_pidfd", r == 0);
    /* the fd keeps the namespace alive after its creator exits */
    {
        char np[64]; snprintf(np, sizeof np, "/proc/%d/ns/mnt", (int)t);
        int fd = open(np, O_RDONLY);
        (void)!write(p2c[1], &ch, 1);
        int st = 0; waitpid(t, &st, 0);
        int ok = fd >= 0;
        if (ok) {
            pid_t j = fork();
            if (j == 0) {
                if (setns_(fd, CLONE_NEWNS)) _exit(1);
                char x[160]; snprintf(x, sizeof x, "%s/x", d);
                _exit(exists(x) ? 0 : 2);
            }
            waitpid(j, &st, 0);
            ok = WIFEXITED(st) && WEXITSTATUS(st) == 0;
        }
        report("setns_mnt_fd_keeps_alive", ok);
        if (fd >= 0) close(fd);
    }
    close(c2p[0]); close(p2c[1]);
}

/* lane podsys: tmpfs mountable on any directory in the initial mount
 * namespace (podman's shm, crun's /dev), options honoured, umount frees it. */
static int tfs_unpriv_child(void) {
    if (setgid(1000) < 0 || setuid(1000) < 0) return 90;
    if (unshare(CLONE_NEWUSER) < 0) return 91;
    wr("/proc/self/setgroups", "deny");
    wr("/proc/self/uid_map", "0 1000 1");
    wr("/proc/self/gid_map", "0 1000 1");
    errno = 0;
    int r = mount("shm", "/root/mt-tfs.d", "tmpfs", 0, "mode=1777");
    if (r == 0) { umount("/root/mt-tfs.d"); return 10; }
    return errno == EPERM ? 0 : 11;
}

/* devpts instance: pty index of a fresh <mnt>/ptmx (-1 on failure); *mfd gets the master. */
static int dpts_open(const char *d, int *mfd) {
    char f[128]; unsigned n = 0;
    snprintf(f, sizeof f, "%s/ptmx", d);
    int fd = open(f, O_RDWR | O_NOCTTY);
    if (fd < 0) return -1;
    if (ioctl(fd, 0x80045430 /* TIOCGPTN */, &n) != 0) { close(fd); return -1; }
    { int z = 0; ioctl(fd, 0x40045431 /* TIOCSPTLCK */, &z); }
    *mfd = fd;
    return (int)n;
}

static void devpts_copies(void) {
    const char *d = "/root/mt-dpts.d";
    int up[2], dn[2], m0 = -1;
    mkdir(d, 0755);
    if (mount("none", d, "devpts", 0, "ptmxmode=0666") != 0 || pipe(up) != 0 || pipe(dn) != 0) {
    report("devpts_copy_keeps_instance", 0);
        report("devpts_no_reuse_after_umount", 0);
        return;
    }
    int n0 = dpts_open(d, &m0);
    pid_t cp = fork();
    if (cp == 0) {
        char c = 0, f[128];
        int res = 0, m1 = -1;
        if (unshare(CLONE_NEWNS) != 0) _exit(128);
        write(up[1], "r", 1);
        read(dn[0], &c, 1);
        int n1 = dpts_open(d, &m1);
        /* the old pair is still live in the old instance: next index is 1 */
        if (n1 == 1) res |= 1;
        snprintf(f, sizeof f, "%s/%d", d, n0);
        int sfd = open(f, O_RDWR | O_NOCTTY);
        if (sfd >= 0) res |= 4;
        _exit(res);
    }
    char c;
    read(up[0], &c, 1);
    int ur = umount2(d, MNT_DETACH); /* m0 is open: a plain umount is EBUSY, as on Linux */
    int m2 = -1, mr = mount("none", d, "devpts", 0, "ptmxmode=0666");
    int n2 = (mr == 0) ? dpts_open(d, &m2) : -1;
    write(dn[1], "g", 1);
    int stt = 0;
    waitpid(cp, &stt, 0);
    int code = WIFEXITED(stt) ? WEXITSTATUS(stt) : 255;
    report("devpts_copy_keeps_instance", n0 == 0 && ur == 0 && (code & 1) && (code & 4));
    /* the new instance has a fresh index space (0), not the old one's (1) */
    report("devpts_no_reuse_after_umount", mr == 0 && n2 == 0);
    if (m2 >= 0) close(m2);
    if (m0 >= 0) close(m0);
    umount(d);
    close(up[0]); close(up[1]); close(dn[0]); close(dn[1]);
    rmdir(d);
}

/* The st_dev of a tmpfs that is mounted at `d` for this look only (0: no mount). */
static dev_t tmpfs_dev_once(const char *d) {
    struct stat st;
    if (mount("shm", d, "tmpfs", 0, "size=64k") != 0) return 0;
    dev_t dev = stat(d, &st) == 0 ? st.st_dev : 0;
    umount(d);
    return dev;
}

/* The anonymous device numbers of superblocks: given back at umount, and listed right past minor 255. */
static void tmpfs_devs(void) {
    const char *base = "/root/mt-tfs-devs.d";
    enum { CYCLES = 600, MANY = 256 };
    char d[64];
    mkdir(base, 0755);
    snprintf(d, sizeof d, "%s/c", base);
    mkdir(d, 0755);
    dev_t first = tmpfs_dev_once(d);
    int done = 0;
    while (done < CYCLES && tmpfs_dev_once(d)) done++;
    dev_t last = tmpfs_dev_once(d);
    printf("# tmpfs minor %u before and %u after %d mount/umount cycles\n", minor(first), minor(last), done);
    /* the lowest free minor is handed out: one that stays taken per cycle would push it up by CYCLES */
    report("tfs_dev_reused", done == CYCLES && first && last && minor(last) <= minor(first) + 16);
    rmdir(d);
    static dev_t dev[MANY];
    int n = 0;
    for (; n < MANY; n++) {
        struct stat st;
        snprintf(d, sizeof d, "%s/%d", base, n);
        mkdir(d, 0755);
        if (mount("shm", d, "tmpfs", 0, "size=64k") != 0 || stat(d, &st) != 0) break;
        dev[n] = st.st_dev;
    }
    /* MANY instances held at once: the minors reach past 255, whatever was mounted before */
    int ok = n == MANY, high = 0;
    for (int i = 0; ok && i < MANY; i++) if (minor(dev[i]) > 255) { high++; ok = sb_dev_live(dev[i]) == 1; }
    printf("# %d tmpfs mounts, %d of them with a minor above 255\n", n, high);
    report("tfs_sb_registered_high_minor", ok && high > 0);
    for (int i = n < MANY ? n : MANY - 1; i >= 0; i--) {
        snprintf(d, sizeof d, "%s/%d", base, i);
        umount(d);
        rmdir(d);
    }
    rmdir(base);
}

static void tmpfs_anywhere(void) {
    const char *d = "/root/mt-tfs.d";
    int live0 = 0, sb0 = 0, live1 = 0, sb1 = 0;
    char buf[8192];
    struct stat st0, st1;
    int n;
    /* /proc/sys/kernel entries podman/crun read */
    n = slurp("/proc/sys/kernel/cap_last_cap", buf, sizeof buf);
    report("proc_cap_last_cap", n > 0 && atoi(buf) == 40);
    n = slurp("/proc/sys/kernel/ngroups_max", buf, sizeof buf);
    report("proc_ngroups_max", n > 0 && atoi(buf) > 0);
    mkdir(d, 0755);
    /* Concurrent mount churn elsewhere (any other task): the superblock
     * registry is system-wide, so a count delta flakes; identity does not. */
    const char *cd = "/root/mt-tfs-churn.d";
    mkdir(cd, 0755);
    pid_t churn = fork();
    if (churn == 0) {
        for (;;) {
            if (mount("shm", cd, "tmpfs", 0, "size=64k") == 0) umount(cd);
        }
    }
    usleep(20000);
    ns_counts(&live0, &sb0);
    stat(d, &st0);
    int r = mount("shm", d, "tmpfs", MS_NOSUID | MS_NODEV, "mode=1777,size=65536k");
    report("tfs_mount_arbitrary_dir", r == 0);
    if (r != 0) { rmdir(d); return; }
    char f[128];
    snprintf(f, sizeof f, "%s/a", d);
    put(f, "hello", 0644);
    n = slurp(f, buf, sizeof buf);
    report("tfs_content_independent", n == 5 && !strcmp(buf, "hello") && stat(d, &st1) == 0 && st1.st_dev != st0.st_dev);
    report("tfs_mode_default_opts", stat(d, &st1) == 0 && (st1.st_mode & 07777) == 01777);
    struct statfs sf;
    report("tfs_nosuid_flag", statfs(d, &sf) == 0 && (sf.f_flags & 2));
    int sfd = open(d, O_RDONLY | O_DIRECTORY);
    report("tfs_nosuid_flag_fd", sfd >= 0 && fstatfs(sfd, &sf) == 0 && (sf.f_flags & 6) == 6);
    if (sfd >= 0) close(sfd);
    ns_counts(&live1, &sb1);
    dev_t tdev = stat(d, &st1) == 0 ? st1.st_dev : 0;
    printf("# tfs count delta (old verdict) %d, churn running; sb_count %d, mount dev minor %u\n", sb1 - sb0, sb1, minor(tdev));
    report("tfs_sb_registered", tdev && sb_dev_live(tdev) == 1);
    /* A mount root is an existing name: creating it again is EEXIST (bubblewrap mkdirs its mount points). */
    errno = 0; r = mkdir(d, 0755); report("tfs_mkdir_root_eexist", r < 0 && errno == EEXIST);
    errno = 0; r = rmdir(d); report("tfs_rmdir_root_ebusy", r < 0 && errno == EBUSY);
    { char pn[128]; snprintf(pn, sizeof pn, "%s/pathnode", d);
      int pr = mknod(pn, S_IFCHR | 0600, makedev(1, 3));
      int pfd = pr == 0 ? open(pn, O_PATH | O_NOFOLLOW) : -1;
      report("tfs_opath_devnode", pr == 0 && pfd >= 0);
      if (pfd >= 0) close(pfd);
      unlink(pn); }
    /* The churn child mounts/unmounts tmpfs and the anonymous-device allocator reuses the lowest
     * free minor, so once d's minor is released the churn can legitimately take it and
     * sb_dev_live(tdev) reads 1 for a *different* superblock. Stop the churn (and drop any mount
     * it left behind) before the umount whose release we check: the assertion stays exact. */
    if (churn > 0) { kill(churn, SIGKILL); waitpid(churn, NULL, 0); while (umount(cd) == 0) {} rmdir(cd); }
    r = umount(d);
    report("tfs_umount_ok", r == 0);
    report("tfs_umount_frees", stat(f, &st1) != 0 && sb_dev_live(tdev) == 0);
    /* a second umount is not a mountpoint */
    errno = 0;
    report("tfs_umount_twice_einval", umount(d) < 0 && errno == EINVAL);

    /* a namespace copy keeps the instance alive and is isolated from reuse */
    {
        int up[2], dn[2];
        char fa[128], fb[128];
        snprintf(fa, sizeof fa, "%s/a", d);
        snprintf(fb, sizeof fb, "%s/b", d);
        if (mount("shm", d, "tmpfs", 0, "") == 0 && pipe(up) == 0 && pipe(dn) == 0) {
            put(fa, "old", 0644);
            pid_t cp = fork();
            if (cp == 0) {
                char c = 0, b2[64];
                int res = 0;
                /* (An umount goes on to a copy of a shared mount, on Linux too.) */
                if (unshare(CLONE_NEWNS) != 0 || mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0) _exit(128);
                write(up[1], "r", 1);
                read(dn[0], &c, 1);
                int m = slurp(fa, b2, sizeof b2);
                if (m == 3 && !strcmp(b2, "old")) res |= 1;
                if (access(fb, F_OK) != 0) res |= 2;
                _exit(res);
            }
            char c;
            read(up[0], &c, 1);
            int ur = umount(d);
            int mr = mount("shm", d, "tmpfs", 0, "");
            if (mr == 0) put(fb, "new", 0644);
            write(dn[1], "g", 1);
            int stt = 0;
            waitpid(cp, &stt, 0);
            int code = WIFEXITED(stt) ? WEXITSTATUS(stt) : 255;
            report("tfs_copy_keeps_instance", ur == 0 && (code & 1));
            report("tfs_no_reuse_after_umount", mr == 0 && (code & 2));
            umount(d);
            close(up[0]); close(up[1]); close(dn[0]); close(dn[1]);
        } else {
            report("tfs_copy_keeps_instance", 0);
            report("tfs_no_reuse_after_umount", 0);
        }
    }

    /* the umount of a shared mount reaches the copy in another namespace */
    if (tree_on()) {
        int up[2], dn[2];
        char fa[128];
        snprintf(fa, sizeof fa, "%s/a", d);
        int code = 255;
        if (mount("shm", d, "tmpfs", 0, "") == 0 && mount(NULL, d, NULL, MS_SHARED, NULL) == 0 && pipe(up) == 0 && pipe(dn) == 0) {
            put(fa, "old", 0644);
            pid_t cp = fork();
            if (cp == 0) {
                char c = 0;
                if (unshare(CLONE_NEWNS) != 0) _exit(2);
                if (access(fa, F_OK) != 0) _exit(3);
                write(up[1], "r", 1);
                read(dn[0], &c, 1);
                errno = 0;
                _exit(access(fa, F_OK) != 0 && errno == ENOENT ? 0 : 4);
            }
            char c;
            close(up[1]);
            int ready = read(up[0], &c, 1) == 1, ur = umount(d), stt = 0;
            write(dn[1], "g", 1);
            waitpid(cp, &stt, 0);
            code = WIFEXITED(stt) ? WEXITSTATUS(stt) : 254;
            if (!ready || ur != 0) code = 253;
            close(up[0]); close(dn[0]); close(dn[1]);
        }
        if (code) { printf("  shared umount rc=%d\n", code); umount(d); }
        report("tfs_shared_umount_reaches_copy", code == 0);
    }

    /* options: mode/uid/gid/size */
    r = mount("shm", d, "tmpfs", 0, "mode=0750,uid=1234,gid=5678,size=64k");
    report("tfs_opts_mount", r == 0);
    if (r == 0) {
        report("tfs_opts_mode_uid_gid", stat(d, &st1) == 0 && (st1.st_mode & 07777) == 0750 && st1.st_uid == 1234 && st1.st_gid == 5678);
        snprintf(f, sizeof f, "%s/big", d);
        int fd = open(f, O_WRONLY | O_CREAT, 0644);
        static char blk[4096];
        long total = 0; int err = 0;
        for (int i = 0; i < 40 && fd >= 0; i++) {
            ssize_t w = write(fd, blk, sizeof blk);
            if (w < 0) { err = errno; break; }
            total += w;
        }
        if (fd >= 0) close(fd);
        report("tfs_size_enforced", total == 65536 && err == ENOSPC);
        umount(d);
    }

    /* noexec: a copy of this binary will not run from it */
    r = mount("shm", d, "tmpfs", MS_NOEXEC, "mode=755");
    report("tfs_noexec_mount", r == 0);
    if (r == 0) {
        snprintf(f, sizeof f, "%s/x", d);
        int in = open("/bin/mnttest", O_RDONLY), out = open(f, O_WRONLY | O_CREAT, 0755);
        static char cb[65536]; ssize_t k;
        while (in >= 0 && out >= 0 && (k = read(in, cb, sizeof cb)) > 0) if (write(out, cb, (size_t)k) != k) break;
        if (in >= 0) close(in);
        if (out >= 0) close(out);
        pid_t c = fork();
        if (c == 0) { execl(f, f, "child-ok", (char *)NULL); _exit(errno == EACCES ? 0 : 1); }
        int st = 0; waitpid(c, &st, 0);
        report("tfs_noexec_eacces", WIFEXITED(st) && WEXITSTATUS(st) == 0);
        umount(d);
    }

    /* an unprivileged user namespace cannot mount it in ns 0 */
    pid_t c = fork();
    if (c == 0) _exit(tfs_unpriv_child());
    int st = 0; waitpid(c, &st, 0);
    if (!(WIFEXITED(st) && WEXITSTATUS(st) == 0)) printf("tfs_unpriv status=%d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    report("tfs_userns_eperm_ns0", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    rmdir(d);

}


/* netns lane (netnsfix): unshare(CLONE_NEWNET) alone / threaded / unprivileged,
 * self-bind + make-rshared, nsfs bind mounts keeping a netns alive. */
#include <pthread.h>
#ifndef CLONE_NEWNET
#define CLONE_NEWNET 0x40000000
#endif
static void *nn_thread(void *a) { *(int *)a = unshare(CLONE_NEWNET) == 0 ? 0 : errno; return NULL; }
static int nn_threaded(void) {
    int res = -1; pthread_t t;
    if (pthread_create(&t, NULL, nn_thread, &res)) return 99;
    pthread_join(t, NULL);
    return res;
}
static int nn_unpriv(int mode) {
    if (setgid(1000) < 0 || setuid(1000) < 0) return 90;
    errno = 0;
    switch (mode) {
    case 0: return unshare(CLONE_NEWNET) < 0 && errno == EPERM ? 0 : 10;
    case 1: return unshare(CLONE_NEWUSER | CLONE_NEWNET) == 0 ? 0 : 11;
    case 2: return unshare(CLONE_NEWUSER | CLONE_NEWNS | CLONE_NEWNET) == 0 ? 0 : 12;
    case 3:
        if (unshare(CLONE_NEWUSER) < 0) return 91;
        wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "0 1000 1"); wr("/proc/self/gid_map", "0 1000 1");
        return unshare(CLONE_NEWNET) == 0 ? 0 : 13;
    case 4:
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS) < 0) return 91;
        wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "0 1000 1"); wr("/proc/self/gid_map", "0 1000 1");
        return unshare(CLONE_NEWNET | CLONE_NEWUTS | CLONE_NEWIPC) == 0 ? 0 : 14;
    }
    return 98;
}
static int nn_in_child(int (*fn)(int), int arg) {
    pid_t c = fork();
    if (c == 0) _exit(fn(arg));
    int st = 0; waitpid(c, &st, 0);
    if (!(WIFEXITED(st) && WEXITSTATUS(st) == 0)) printf("  child status=%d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    return WIFEXITED(st) && WEXITSTATUS(st) == 0;
}
static int nn_root(int m) {
    if (m == 0) return unshare(CLONE_NEWNET) == 0 ? 0 : 1;
    if (m == 1) return unshare(CLONE_NEWNET | CLONE_NEWNS | CLONE_NEWUTS | CLONE_NEWIPC) == 0 ? 0 : 2;
    return nn_threaded();
}
static int nn_join_check(const char *file) {
    int fd = open(file, O_RDONLY);
    if (fd < 0) return 1;
    struct stat a, b, before; char me[] = "/proc/self/ns/net";
    if (fstat(fd, &a) < 0) return 2;
    stat(me, &before);
    if (setns_(fd, CLONE_NEWNET) < 0) return 3;
    if (stat(me, &b) < 0) return 4;
    if (a.st_ino != b.st_ino || before.st_ino == b.st_ino) return 5;
    return 0;
}
static void netns_suite(void) {
    report("unshare_newnet_root", nn_in_child(nn_root, 0));
    report("unshare_newnet_all_flat_newns", nn_in_child(nn_root, 1));
    report("unshare_newnet_threaded", nn_in_child(nn_root, 2));
    report("unshare_newnet_unpriv_eperm", nn_in_child(nn_unpriv, 0));
    report("unshare_newuser_newnet_unpriv", nn_in_child(nn_unpriv, 1));
    report("unshare_newuser_newns_newnet_unpriv", nn_in_child(nn_unpriv, 2));
    report("unshare_newnet_in_userns", nn_in_child(nn_unpriv, 3));
    report("unshare_newnet_uts_ipc_in_userns_mntns", nn_in_child(nn_unpriv, 4));

    /* /run/netns: self-bind then make-rshared, as netavark and ip-netns do */
    mkdir("/run", 0755); mkdir("/run/netns", 0755);
    int okb = mount("/run/netns", "/run/netns", "none", MS_BIND | MS_REC, NULL) == 0;
    int oks = mount("", "/run/netns", NULL, MS_SHARED | MS_REC, NULL) == 0;
    static char mi[16384]; int shared = 0;
    if (slurp("/proc/self/mountinfo", mi, sizeof mi) > 0) {
        char *l = strstr(mi, " /run/netns ");
        if (l) { char *e = strchr(l, '\n'); char *sh = strstr(l, "shared:"); shared = sh && (!e || sh < e); }
    }
    report("netns_self_bind_ok", okb);
    report("netns_make_rshared_ok", oks);
    report("netns_make_rshared_visible", shared);

    /* nsfs bind mount keeps a netns alive after its creator exits */
    int p[2], q[2];
    if (pipe(p) || pipe(q)) { report("netns_nsfs_bind", 0); return; }
    pid_t c = fork();
    if (c == 0) {
        char ch;
        if (unshare(CLONE_NEWNET) < 0) _exit(1);
        if (write(p[1], "x", 1) != 1) _exit(2);
        if (read(q[0], &ch, 1) < 0) _exit(3);
        _exit(0);
    }
    char ch; int ok = read(p[0], &ch, 1) == 1;
    char src[64], file[] = "/run/netns/nsfstest";
    snprintf(src, sizeof src, "/proc/%d/ns/net", (int)c);
    int fd = open(file, O_RDWR | O_CREAT, 0444); if (fd >= 0) close(fd);
    int br = mount(src, file, "none", MS_BIND, NULL);
    if (br < 0) printf("  nsfs bind errno=%d\n", errno);
    report("netns_nsfs_bind_mount", ok && br == 0);
    if (write(q[1], "x", 1) != 1) {}
    int st = 0; waitpid(c, &st, 0);
    pid_t j = fork();
    if (j == 0) _exit(br == 0 ? nn_join_check(file) : 77);
    int js = 0; waitpid(j, &js, 0);
    if (!(WIFEXITED(js) && WEXITSTATUS(js) == 0)) printf("  join status=%d\n", WIFEXITED(js) ? WEXITSTATUS(js) : -1);
    report("netns_nsfs_bound_survives_and_setns", WIFEXITED(js) && WEXITSTATUS(js) == 0);
    umount2(file, MNT_DETACH); unlink(file);
    umount2("/run/netns", MNT_DETACH); rmdir("/run/netns");
}

/* ---- lane mntfdpath: mount(2) on /proc/self/fd/N, crun's make-private walk,
 * nsfs binds inside a non-initial mount namespace, binds copied by NEWNS ---- */
static int mount_fd_private(int fd) {
    char p[40]; snprintf(p, sizeof p, "/proc/self/fd/%d", fd);
    return mount(NULL, p, NULL, MS_PRIVATE, NULL);
}
/* crun make_parent_mount_private: open the rootfs O_PATH and mount MS_PRIVATE on
 * its /proc/self/fd link; on EINVAL walk to ".." until a mount point accepts.
 * Returns the number of steps taken, -1 if the walk never succeeds. */
static int crun_make_private_walk(const char *rootfs) {
    int fd = open(rootfs, O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (fd < 0) return -2;
    for (int step = 0; step < 32; step++) {
        errno = 0;
        if (mount_fd_private(fd) == 0) { close(fd); return step; }
        if (errno != EINVAL) { printf("  walk step %d errno=%d\n", step, errno); close(fd); return -1; }
        int up = openat(fd, "..", O_PATH | O_DIRECTORY | O_CLOEXEC);
        close(fd);
        if (up < 0) return -1;
        fd = up;
    }
    close(fd); return -1;
}
static int fdp_direct(int m) {
    (void)m;
    mkdir("/tmp/fdp.m", 0755);
    if (mount("/tmp/fdp.m", "/tmp/fdp.m", "none", MS_BIND, NULL) < 0) return 1;
    int fd = open("/tmp/fdp.m", O_PATH | O_DIRECTORY);
    if (fd < 0) return 2;
    int r = mount_fd_private(fd);
    close(fd);
    if (r < 0) return 3;
    mkdir("/tmp/fdp.m/a", 0755);
    fd = open("/tmp/fdp.m/a", O_PATH | O_DIRECTORY);
    if (fd < 0) return 4;
    errno = 0; r = mount_fd_private(fd);
    int e = errno; close(fd);
    if (!(r < 0 && e == EINVAL)) return 5;
    if (mount(NULL, "/proc/self/fd/999", NULL, MS_PRIVATE, NULL) == 0) return 6;
    return 0;
}
static int fdp_walk(int m) {
    (void)m;
    mkdir("/tmp/fdp.m", 0755); mkdir("/tmp/fdp.m/a", 0755); mkdir("/tmp/fdp.m/a/b", 0755);
    return crun_make_private_walk("/tmp/fdp.m/a/b") == 2 ? 0 : 1;
}
static int fdp_userns_mntns(int m) {
    (void)m;
    if (setgid(1000) < 0 || setuid(1000) < 0) return 90;
    /* made before the unshare: with idmap=off the new userns has no uid map */
    mkdir("/tmp/fdpu", 0755); mkdir("/tmp/fdpu/a", 0755); mkdir("/tmp/fdpu/a/b", 0755);
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS) < 0) return 91;
    wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "0 1000 1"); wr("/proc/self/gid_map", "0 1000 1");
    if (mount("/tmp/fdpu", "/tmp/fdpu", "none", MS_BIND, NULL) < 0) { printf("  userns bind errno=%d\n", errno); return 1; }
    int w = crun_make_private_walk("/tmp/fdpu/a/b");
    if (w != 2) { printf("  userns walk=%d\n", w); return 2; }
    int fd = open("/", O_PATH | O_DIRECTORY);
    if (fd < 0 || mount_fd_private(fd) < 0) return 3;
    close(fd);
    return 0;
}
static int fdp_root_mntns(int m) {
    (void)m;
    if (unshare(CLONE_NEWNS) < 0) return 91;
    mkdir("/tmp/fdpr", 0755); mkdir("/tmp/fdpr/a", 0755);
    if (mount("/tmp/fdpr", "/tmp/fdpr", "none", MS_BIND, NULL) < 0) return 1;
    int w = crun_make_private_walk("/tmp/fdpr/a");
    if (w != 1) { printf("  root mntns walk=%d\n", w); return 2; }
    return 0;
}
/* nsbindtask: per-thread namespace links (Go/netavark LockOSThread + bind of
 * /proc/self/task/<tid>/ns/net onto an O_EXCL mode-0 file). */
static volatile int tb_tid, tb_state;           /* state: 0 start, 1 ready, 2 quit */
static volatile ino_t tb_ino;
static const char *tb_self_bind;                /* thread binds thread-self itself */
static volatile int tb_bind_rc;
static void *tb_thread(void *a) {
    (void)a;
    struct stat st;
    if (unshare(CLONE_NEWNET) < 0 || stat("/proc/thread-self/ns/net", &st) < 0) { tb_state = -1; return NULL; }
    tb_ino = st.st_ino; tb_tid = (int)syscall(SYS_gettid);
    if (tb_self_bind) {
        tb_bind_rc = mount("/proc/thread-self/ns/net", tb_self_bind, "none", MS_BIND, "") < 0 ? errno : 0;
    }
    tb_state = 1;
    while (tb_state == 1) usleep(1000);
    return NULL;
}
/* Go's containers/common netns bind passes MS_BIND|MS_REC|MS_SHARED together:
 * bind wins, the propagation bits are ignored (Linux do_mount order). */
static int nsfs_bind_with_shared(int mode) {
    if (mode == 1 && unshare(CLONE_NEWNS) < 0) return 89;
    mkdir("/run", 0755); mkdir("/run/netns", 0755);
    static char file[] = "/run/netns/netns-bs";
    int cf = open(file, O_RDONLY | O_CREAT | O_EXCL, 0); if (cf < 0) return 92; close(cf);
    int rc = 0;
    if (mount("/proc/self/ns/net", file, "none", MS_BIND | MS_REC | MS_SHARED, NULL) < 0) {
        printf("  bind|rec|shared errno=%d\n", errno); rc = 1;
    } else {
        struct stat a, b;
        if (stat(file, &a) < 0 || stat("/proc/self/ns/net", &b) < 0 || a.st_ino != b.st_ino) rc = 4;
        struct statfs sf;
        if (!rc && (statfs(file, &sf) < 0 || (unsigned long)sf.f_type != 0x6e736673UL)) rc = 5;
        int ffd = open(file, O_RDONLY);
        if (!rc && (ffd < 0 || fstatfs(ffd, &sf) < 0 || (unsigned long)sf.f_type != 0x6e736673UL)) rc = 6;
        if (ffd >= 0) close(ffd);
        if (umount(file) < 0 && !rc) rc = 7;
    }
    unlink(file);
    return rc;
}
static int nsfs_thread_selfbind(int mode) {
    if (mode == 1 && unshare(CLONE_NEWNS) < 0) return 89;
    mkdir("/run", 0755); mkdir("/run/netns", 0755);
    if (mount("/run/netns", "/run/netns", "none", MS_BIND | MS_REC, NULL) < 0) return 90;
    if (mount("", "/run/netns", NULL, MS_SHARED | MS_REC, NULL) < 0) return 91;
    static char file[] = "/run/netns/netns-tb";
    int cf = open(file, O_RDONLY | O_CREAT | O_EXCL, 0); if (cf < 0) return 92; close(cf);
    tb_self_bind = file; tb_state = 0;
    pthread_t th;
    if (pthread_create(&th, NULL, tb_thread, NULL)) return 93;
    for (int i = 0; i < 2000 && tb_state == 0; i++) usleep(1000);
    int rc = tb_state != 1 ? 94 : 0;
    if (!rc && tb_bind_rc) { printf("  thread-self bind errno=%d\n", tb_bind_rc); rc = 1; }
    if (!rc) {
        int fd = open(file, O_RDONLY); struct stat a;
        if (fd < 0 || fstat(fd, &a) < 0 || a.st_ino != tb_ino) rc = 4;
        if (fd >= 0) close(fd);
        if (umount(file) < 0 && !rc) rc = 7;
        if (unlink(file) < 0 && !rc) rc = 8;
    }
    tb_state = 2; pthread_join(th, NULL);
    umount2("/run/netns", MNT_DETACH);
    return rc;
}
static int nsfs_thread_bind(int mode) {
    char file[64], src[96];
    snprintf(file, sizeof file, "/tmp/nsfst.%d", (int)getpid());
    if (mode == 1) {
        if (setgid(1000) < 0 || setuid(1000) < 0) return 90;
        int pf = open(file, O_RDONLY | O_CREAT | O_EXCL, 0); if (pf < 0) return 89; close(pf);
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS) < 0) return 91;
        wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "0 1000 1"); wr("/proc/self/gid_map", "0 1000 1");
    } else if (mode == 2 && unshare(CLONE_NEWNS) < 0) return 91;
    struct stat lead;
    if (stat("/proc/self/ns/net", &lead) < 0) return 92;
    pthread_t th;
    if (pthread_create(&th, NULL, tb_thread, NULL)) return 93;
    for (int i = 0; i < 2000 && tb_state == 0; i++) usleep(1000);
    if (tb_state != 1) return 94;
    int rc = 0;
    snprintf(src, sizeof src, "/proc/self/task/%d/ns/net", tb_tid);
    struct stat ts, ls;
    if (stat(src, &ts) < 0) { printf("  stat task ns errno=%d\n", errno); rc = 95; goto out; }
    if (ts.st_ino != tb_ino || ts.st_ino == lead.st_ino) { rc = 96; goto out; }
    snprintf(src, sizeof src, "/proc/%d/task/%d/ns/net", (int)getpid(), tb_tid);
    if (stat(src, &ls) < 0 || ls.st_ino != tb_ino) { rc = 97; goto out; }
    snprintf(src, sizeof src, "/proc/self/task/%d/ns/net", tb_tid);
    /* podman: O_CREAT|O_EXCL, mode 0 */
    if (mode != 1) { int cf = open(file, O_RDONLY | O_CREAT | O_EXCL, 0); if (cf < 0) { rc = 98; goto out; } close(cf); }
    if (mount(src, file, "none", MS_BIND, NULL) < 0) { printf("  thread nsfs bind errno=%d\n", errno); rc = 1; goto out; }
    int fd = open(file, O_RDONLY);
    struct stat a;
    if (fd < 0) { rc = 3; goto out_um; }
    if (fstat(fd, &a) < 0 || a.st_ino != tb_ino) { rc = 4; close(fd); goto out_um; }
    if (setns_(fd, CLONE_NEWNET) < 0) { rc = 5; close(fd); goto out_um; }
    close(fd);
    struct stat now;
    if (stat("/proc/thread-self/ns/net", &now) < 0 || now.st_ino != tb_ino) rc = 6;
out_um:
    if (umount(file) < 0 && rc == 0) rc = 7;
    if (unlink(file) < 0 && rc == 0) rc = 8;
out:
    tb_state = 2; pthread_join(th, NULL);
    return rc;
}
/* nsfs bind in a mount namespace of its own; mode 0 root, 1 rootless
 * (userns+mntns), 2 root + a further unshare(NEWNS) after the bind */
static int nsfs_in_mntns(int mode) {
    char file[64]; snprintf(file, sizeof file, "/tmp/nsfsm.%d", (int)getpid());
    if (mode == 1) {
        if (setgid(1000) < 0 || setuid(1000) < 0) return 90;
        int cf = open(file, O_RDWR | O_CREAT, 0444); if (cf < 0) return 97; close(cf);
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS) < 0) return 91;
        wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "0 1000 1"); wr("/proc/self/gid_map", "0 1000 1");
    } else if (unshare(CLONE_NEWNS) < 0) return 91;
    if (unshare(CLONE_NEWNET) < 0) return 92;
    struct stat orig, a, b;
    if (stat("/proc/self/ns/net", &orig) < 0) return 93;
    int fd;
    if (mode != 1) { fd = open(file, O_RDWR | O_CREAT, 0444); if (fd < 0) return 94; close(fd); }
    if (mount("/proc/self/ns/net", file, "none", MS_BIND, NULL) < 0) { printf("  nsfs bind errno=%d\n", errno); return 1; }
    if (mode == 2 && unshare(CLONE_NEWNS) < 0) return 95;
    static char mi[16384];
    if (slurp("/proc/self/mountinfo", mi, sizeof mi) <= 0 || !strstr(mi, file)) return 2;
    if (unshare(CLONE_NEWNET) < 0) return 96;       /* the bind now holds the old netns alone */
    fd = open(file, O_RDONLY);
    if (fd < 0) return 3;
    if (fstat(fd, &a) < 0 || a.st_ino != orig.st_ino) return 4;
    if (setns_(fd, CLONE_NEWNET) < 0) return 5;
    if (stat("/proc/self/ns/net", &b) < 0 || b.st_ino != orig.st_ino) return 6;
    close(fd);
    if (umount(file) < 0) return 7;
    return 0;
}
/* Closing an nsfs fd must drop the namespace reference its open took. */
static int nsfd_close_child(int m) {
    (void)m;
    if (unshare(CLONE_NEWNET) < 0) return 92;
    for (int i = 0; i < 4; i++) {
        int fd = open("/proc/self/ns/net", O_RDONLY);
        if (fd < 0) return 93;
        int d = dup(fd);
        close(fd); close(d);
    }
    return 0;
}
static void nsfd_close_leak(void) {
    int l0, s0, l1, s1;
    ns_counts_settled(&l0, &s0);
    int ok = 1;
    for (int i = 0; i < 100; i++) if (nn_in_child(nsfd_close_child, 0) != 1) ok = 0;
    ns_counts_settled(&l1, &s1);
    if (l1 != l0) printf("  nsfd leak: live %d -> %d\n", l0, l1);
    report("nsfd_close_releases_namespace_refs", ok && l1 == l0);
}
static int selfbind_copied(int m) {
    (void)m;
    if (unshare(CLONE_NEWNS) < 0) return 91;
    static char mi[16384];
    if (slurp("/proc/self/mountinfo", mi, sizeof mi) <= 0) return 92;
    if (!strstr(mi, " /tmp/fdp.m ")) return 1;
    int fd = open("/tmp/fdp.m", O_PATH | O_DIRECTORY);
    if (fd < 0 || mount_fd_private(fd) < 0) return 2;
    if (mount("", "/tmp/fdp.m", NULL, MS_SHARED | MS_REC, NULL) < 0) return 3;
    return 0;
}
static int nsfs_ns0_copied(int m) {
    (void)m;
    const char *file = "/tmp/nsfs0.file";
    if (unshare(CLONE_NEWNS) < 0) return 91;
    static char mi[16384];
    if (slurp("/proc/self/mountinfo", mi, sizeof mi) <= 0 || !strstr(mi, file)) return 1;
    if (unshare(CLONE_NEWNS) < 0) return 92;          /* and once more */
    int r = nn_join_check(file);
    return r ? 10 + r : 0;
}
/* ".." behind a link of /proc goes up from the directory the link leads to; what is no directory has none. 1: in a new mount
 * namespace, with the directory on a tmpfs of that namespace. */
static int fdp_dotdot(int newns) {
    char d[64], p[128], b[8] = {0}; struct stat a, c;
    snprintf(d, sizeof d, "/tmp/fdp.up%d", (int)getpid());
    if (newns && (unshare(CLONE_NEWNS) < 0 || mount(NULL, "/", NULL, MS_REC | (1UL << 18), NULL) < 0)) return 1;
    if (mkdir(d, 0755) < 0) return 2;
    int r = 0, fd = -1, pp[2] = {-1, -1};
    if (newns && mount("tmpfs", d, "tmpfs", 0, NULL) < 0) { rmdir(d); return 3; }
    snprintf(p, sizeof p, "%s/in", d); if (mkdir(p, 0755) < 0) r = 4;
    if (!r && ((fd = open(p, O_RDONLY | O_DIRECTORY)) < 0 || chdir(p) < 0 || pipe(pp) < 0)) r = 5;
    snprintf(p, sizeof p, "%s/who", d);
    int w = open(p, O_CREAT | O_WRONLY, 0644); if (!r && (w < 0 || write(w, "up", 2) != 2)) r = 6;
    if (w >= 0) close(w);
    snprintf(p, sizeof p, "/proc/self/fd/%d/../who", fd);
    if (!r && (slurp(p, b, sizeof b) != 2 || strcmp(b, "up"))) r = 7;
    snprintf(p, sizeof p, "/proc/%d/fd/%d/../in/../who", (int)getpid(), fd);
    if (!r && (slurp(p, b, sizeof b) != 2 || strcmp(b, "up"))) r = 8;
    if (!r && (slurp("/proc/self/cwd/../who", b, sizeof b) != 2 || strcmp(b, "up"))) r = 9;
    if (!r && (stat("/proc/self/root/..", &a) < 0 || stat("/", &c) < 0 || a.st_ino != c.st_ino || a.st_dev != c.st_dev)) r = 10;
    snprintf(p, sizeof p, "/proc/self/fd/%d/../who", pp[0]);
    if (!r && (stat(p, &a) == 0 || errno != ENOTDIR)) r = 11;
    if (!r && (stat("/proc/self/exe/../who", &a) == 0 || errno != ENOTDIR)) r = 12;
    if (r) printf("  fdp_dotdot step %d errno=%d\n", r, errno);
    if (chdir("/") < 0 && !r) r = 13;
    if (fd >= 0) close(fd);
    snprintf(p, sizeof p, "%s/who", d); unlink(p); snprintf(p, sizeof p, "%s/in", d); rmdir(p);
    if (newns) umount2(d, 0);
    rmdir(d);
    return r;
}

static void fdpath_suite(void) {
    nsfd_close_leak();
    report("proc_link_dotdot", nn_in_child(fdp_dotdot, 0));
    report("proc_link_dotdot_newns", nn_in_child(fdp_dotdot, 1));
    report("mount_private_via_fd_link_root", nn_in_child(fdp_direct, 0));
    report("crun_make_private_walk_root", nn_in_child(fdp_walk, 0));
    report("crun_make_private_walk_mntns", nn_in_child(fdp_root_mntns, 0));
    report("crun_make_private_walk_userns_mntns", nn_in_child(fdp_userns_mntns, 0));
    report("selfbind_visible_after_unshare_newns", nn_in_child(selfbind_copied, 0));
    umount2("/tmp/fdp.m", MNT_DETACH);
    report("nsfs_bind_in_mntns_root", nn_in_child(nsfs_in_mntns, 0));
    report("nsfs_bind_in_userns_mntns", nn_in_child(nsfs_in_mntns, 1));
    report("nsfs_bind_in_mntns_then_unshare_newns", nn_in_child(nsfs_in_mntns, 2));
    report("nsfs_bind_with_shared_flag_root", nn_in_child(nsfs_bind_with_shared, 0));
    report("nsfs_bind_with_shared_flag_mntns", nn_in_child(nsfs_bind_with_shared, 1));
    report("nsfs_thread_self_bind_run_netns", nn_in_child(nsfs_thread_selfbind, 0));
    report("nsfs_thread_self_bind_run_netns_mntns", nn_in_child(nsfs_thread_selfbind, 1));
    report("nsfs_thread_task_bind_root", nn_in_child(nsfs_thread_bind, 0));
    report("nsfs_thread_task_bind_mntns", nn_in_child(nsfs_thread_bind, 2));
    report("nsfs_thread_task_bind_userns_mntns", nn_in_child(nsfs_thread_bind, 1));
    /* an ns-0 nsfs bind is copied into new mount namespaces */
    int p[2], q[2];
    if (pipe(p) || pipe(q)) { report("nsfs_ns0_bind_copied_by_unshare", 0); return; }
    pid_t c = fork();
    if (c == 0) {
        char ch;
        if (unshare(CLONE_NEWNET) < 0) _exit(1);
        if (write(p[1], "x", 1) != 1) _exit(2);
        if (read(q[0], &ch, 1) < 0) _exit(3);
        _exit(0);
    }
    char ch; int ok = read(p[0], &ch, 1) == 1;
    char src[64]; const char *file = "/tmp/nsfs0.file";
    snprintf(src, sizeof src, "/proc/%d/ns/net", (int)c);
    int fd = open(file, O_RDWR | O_CREAT, 0444); if (fd >= 0) close(fd);
    int br = mount(src, file, "none", MS_BIND, NULL);
    if (write(q[1], "x", 1) != 1) {}
    int st = 0; waitpid(c, &st, 0);
    report("nsfs_ns0_bind_copied_by_unshare", ok && br == 0 && nn_in_child(nsfs_ns0_copied, 0));
    umount2(file, MNT_DETACH); unlink(file);
}

/* ---- lane fdmounts: new-filesystem mounts onto /proc/self/fd/N (crun) ---- */
static int fdm_mount(const char *dir, const char *src, const char *fs, unsigned long fl, const char *data) {
    char t[64];
    int fd = open(dir, O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (fd < 0) { printf("  open %s errno=%d\n", dir, errno); return -1; }
    snprintf(t, sizeof t, "/proc/self/fd/%d", fd);
    errno = 0;
    int r = mount(src, t, fs, fl, data);
    int e = errno;
    close(fd);
    if (r < 0) printf("  mount %s -> fd link errno=%d\n", fs, e);
    errno = e;
    return r;
}
static int fdm_has(const char *dir, const char *fs) {
    static char mi[32768]; char pat[64];
    if (slurp("/proc/self/mountinfo", mi, sizeof mi) <= 0) return 0;
    snprintf(pat, sizeof pat, " %s ", dir);
    for (char *l = strtok(mi, "\n"); l; l = strtok(NULL, "\n")) {
        char *d = strstr(l, pat), *h = strstr(l, " - ");
        if (d && h && !strncmp(h + 3, fs, strlen(fs))) return 1;
    }
    return 0;
}
static int fdm_all(void) {
    static const char *dirs[] = {"proc", "tmp", "sys", "pts", "mq", "cg"};
    char d[64];
    mkdir("/tmp/fdm", 0755);
    for (int i = 0; i < 6; i++) { snprintf(d, sizeof d, "/tmp/fdm/%s", dirs[i]); mkdir(d, 0755); }
    if (fdm_mount("/tmp/fdm/proc", "proc", "proc", MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) < 0) return 1;
    if (fdm_mount("/tmp/fdm/tmp", "tmpfs", "tmpfs", MS_NOSUID | MS_STRICTATIME, "mode=755,size=65536k") < 0) return 2;
    if (fdm_mount("/tmp/fdm/sys", "sysfs", "sysfs", MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) < 0) return 3;
    if (fdm_mount("/tmp/fdm/pts", "devpts", "devpts", MS_NOSUID | MS_NOEXEC, "newinstance,ptmxmode=0666,mode=0620") < 0) return 4;
    if (fdm_mount("/tmp/fdm/mq", "mqueue", "mqueue", MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) < 0) return 5;
    if (fdm_mount("/tmp/fdm/cg", "cgroup2", "cgroup2", MS_NOSUID | MS_NODEV | MS_NOEXEC | MS_RELATIME, "nsdelegate") < 0) return 6;
    return 0;
}
static int fdm_check(void) {
    struct stat st;
    if (!fdm_has("/tmp/fdm/proc", "proc") || !fdm_has("/tmp/fdm/tmp", "tmpfs") || !fdm_has("/tmp/fdm/sys", "sysfs")
        || !fdm_has("/tmp/fdm/pts", "devpts") || !fdm_has("/tmp/fdm/mq", "mqueue") || !fdm_has("/tmp/fdm/cg", "cgroup2")) return 10;
    if (stat("/tmp/fdm/proc/self", &st) < 0) return 11;
    if (stat("/tmp/fdm/sys/kernel", &st) < 0 && stat("/tmp/fdm/sys/class", &st) < 0) return 12;
    if (stat("/tmp/fdm/pts/ptmx", &st) < 0) return 13;
    if (open("/tmp/fdm/tmp/x", O_CREAT | O_WRONLY, 0600) < 0) return 14;
    if (open("/tmp/fdm/sys/kernel/zz", O_CREAT | O_WRONLY, 0600) >= 0) return 15;   /* ro */
    return 0;
}
static int fdm_root_ns0(int m) { (void)m; int r = fdm_all(); return r ? r : fdm_check(); }
static int fdm_root_mntns(int m) { (void)m; if (unshare(CLONE_NEWNS) < 0) return 91; int r = fdm_all(); return r ? r : fdm_check(); }
/* userns+mntns+pidns after fork; the grandchild is pid 1 of the new pidns */
static int fdm_userns_pid(int m) {
    (void)m;
    if (setgid(1000) < 0 || setuid(1000) < 0) return 90;
    mkdir("/tmp/fdmu", 0755);
    { static const char *pd[] = {"proc", "tmp", "pts", "mq", "cg"}; char q[64];
      for (int i = 0; i < 5; i++) { snprintf(q, sizeof q, "/tmp/fdmu/%s", pd[i]); mkdir(q, 0755); } }
    /* mqueue and cgroup2 show the caller's IPC and cgroup namespace: the right to mount them comes with their owner. */
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS | CLONE_NEWPID) < 0) return 91;
    wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "0 1000 1"); wr("/proc/self/gid_map", "0 1000 1");
    pid_t c = fork();
    if (c < 0) return 92;
    if (c == 0) {
        if (getpid() != 1) _exit(93);
        errno = 0;
        if (mount("mqueue", "/tmp/fdmu/mq", "mqueue", MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) != -1 || errno != EPERM) _exit(94);
        errno = 0;
        if (mount("cgroup2", "/tmp/fdmu/cg", "cgroup2", MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) != -1 || errno != EPERM) _exit(95);
        if (unshare(CLONE_NEWIPC | CLONE_NEWCGROUP) < 0) _exit(97);
        if (fdm_mount("/tmp/fdmu/proc", "proc", "proc", MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) < 0) _exit(errno == EPERM ? 96 : 1);
        if (fdm_mount("/tmp/fdmu/tmp", "tmpfs", "tmpfs", MS_NOSUID, "mode=755") < 0) _exit(2);
        if (fdm_mount("/tmp/fdmu/pts", "devpts", "devpts", MS_NOSUID | MS_NOEXEC, "newinstance,ptmxmode=0666,mode=0620") < 0) _exit(4);
        if (fdm_mount("/tmp/fdmu/mq", "mqueue", "mqueue", MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) < 0) _exit(5);
        if (fdm_mount("/tmp/fdmu/cg", "cgroup2", "cgroup2", MS_NOSUID | MS_NODEV | MS_NOEXEC, "nsdelegate") < 0) _exit(6);
        /* the new proc shows THIS pidns: pid 1 is us, and no host pids */
        DIR *dp = opendir("/tmp/fdmu/proc");
        if (!dp) _exit(10);
        int saw1 = 0, n = 0; struct dirent *e;
        while ((e = readdir(dp))) if (e->d_name[0] >= '1' && e->d_name[0] <= '9') { n++; if (!strcmp(e->d_name, "1")) saw1 = 1; }
        closedir(dp);
        char lnk[32]; ssize_t l = readlink("/tmp/fdmu/proc/self", lnk, sizeof lnk - 1);
        if (l <= 0) _exit(11);
        lnk[l] = 0;
        if (!saw1 || n > 3 || strcmp(lnk, "1")) { printf("  proc pidns saw1=%d n=%d self=%s\n", saw1, n, lnk); _exit(12); }
        _exit(0);
    }
    int st = 0; waitpid(c, &st, 0);
    return WIFEXITED(st) ? WEXITSTATUS(st) : 99;
}
/* proc is mounted by a userns task only when an unobstructed proc is visible */
static int fdm_visible(int obstruct) {
    mkdir("/tmp/fdv", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    if (obstruct && mount("tmpfs", "/proc/sys", "tmpfs", 0, NULL) < 0) { printf("  obstruct errno=%d\n", errno); return 92; }
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS) < 0) return 93;
    wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "0 0 1"); wr("/proc/self/gid_map", "0 0 1");
    errno = 0;
    int r = mount("proc", "/tmp/fdv", "proc", MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL);
    if (obstruct) return (r < 0 && errno == EPERM) ? 0 : (printf("  obstructed proc r=%d errno=%d\n", r, errno), 1);
    return r == 0 ? 0 : (printf("  visible proc errno=%d\n", errno), 2);
}
static int fdm_visible_ok(int m) { (void)m; return fdm_visible(0); }
static int fdm_visible_eperm(int m) { (void)m; return fdm_visible(1); }
static void fdmounts_suite(void) {
    report("fdmounts_all_fstypes_root_ns0", nn_in_child(fdm_root_ns0, 0));
    umount2("/tmp/fdm/proc", MNT_DETACH); umount2("/tmp/fdm/tmp", MNT_DETACH); umount2("/tmp/fdm/sys", MNT_DETACH);
    umount2("/tmp/fdm/pts", MNT_DETACH); umount2("/tmp/fdm/mq", MNT_DETACH); umount2("/tmp/fdm/cg", MNT_DETACH);
    report("fdmounts_all_fstypes_root_mntns", nn_in_child(fdm_root_mntns, 0));
    report("fdmounts_userns_mntns_pidns_proc_shows_pidns", nn_in_child(fdm_userns_pid, 0));
    report("fdmounts_proc_fully_visible_allowed", nn_in_child(fdm_visible_ok, 0));
    report("fdmounts_proc_not_fully_visible_eperm", nn_in_child(fdm_visible_eperm, 0));
}

/* ── lane mntpivot (M4): pivot_root inside a mount namespace ─────────────── */
static int pv_prepare(const char *root) {
    char p[128];
    /* A second mnttest run in the same boot finds the first run's tree (symlink() would be EEXIST). */
    snprintf(p, sizeof p, "rm -rf '%s'", root); system(p);
    mkdir("/tmp/pv", 0755); mkdir(root, 0755);
    snprintf(p, sizeof p, "%s/hello", root);
    int fd = open(p, O_CREAT | O_WRONLY, 0644);
    if (fd < 0) return -1;
    if (write(fd, "hi", 2) < 0) {}
    close(fd);
    snprintf(p, sizeof p, "%s/old", root);
    mkdir(p, 0755);
    return 0;
}
/* crun's sequence: chdir(root); pivot_root(".", "."); fchdir(oldroot);
 * rslave; umount2(".", MNT_DETACH); chdir("/") */
static int pv_crun_seq(const char *root) {
    if (mount("", "/", NULL, MS_REC | MS_SLAVE, NULL) < 0) { printf("  rslave errno=%d\n", errno); return 10; }
    if (mount(root, root, NULL, MS_BIND | MS_REC, NULL) < 0) { printf("  bind errno=%d\n", errno); return 11; }
    if (chdir(root) < 0) return 12;
    int oldroot = open("/", O_DIRECTORY | O_RDONLY);
    if (oldroot < 0) return 13;
    if (syscall(SYS_pivot_root, ".", ".") < 0) { printf("  pivot errno=%d\n", errno); return 14; }
    if (fchdir(oldroot) < 0) { printf("  fchdir errno=%d\n", errno); return 15; }
    close(oldroot);
    if (mount("", ".", NULL, MS_SLAVE | MS_REC, NULL) < 0) { printf("  rslave2 errno=%d\n", errno); return 16; }
    if (umount2(".", MNT_DETACH) < 0) { printf("  detach errno=%d\n", errno); return 17; }
    if (chdir("/") < 0) return 18;
    char cwd[64];
    if (!getcwd(cwd, sizeof cwd) || strcmp(cwd, "/")) { printf("  cwd=%s\n", cwd); return 19; }
    if (!exists("/hello")) return 20;
    if (exists("/bin/mnttest") || exists("/proc/self")) { printf("  old root still visible\n"); return 21; }
    return 0;
}
static int pv_dotdot(int m) {
    (void)m;
    if (unshare(CLONE_NEWNS) < 0) return 91;
    if (pv_prepare("/tmp/pv/r1") < 0) return 92;
    return pv_crun_seq("/tmp/pv/r1");
}
static int pv_errs(int m) {
    (void)m;
    if (unshare(CLONE_NEWNS) < 0) return 91;
    if (pv_prepare("/tmp/pv/r2") < 0) return 92;
    if (mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL) < 0) return 93;
    errno = 0;
    if (!(syscall(SYS_pivot_root, "/tmp/pv/r2", "/tmp/pv/r2") == -1 && errno == EINVAL)) { printf("  nonmp errno=%d\n", errno); return 1; }
    if (mount("/tmp/pv/r2", "/tmp/pv/r2", NULL, MS_BIND, NULL) < 0) return 94;
    errno = 0;
    if (!(syscall(SYS_pivot_root, "/tmp/pv/r2", "/tmp") == -1 && errno == EINVAL)) { printf("  put_old outside errno=%d\n", errno); return 2; }
    errno = 0;
    if (!(syscall(SYS_pivot_root, "/", "/") == -1 && errno == EBUSY)) { printf("  root errno=%d\n", errno); return 3; }
    if (mount("", "/tmp/pv/r2", NULL, MS_SHARED, NULL) < 0) return 95;
    errno = 0;
    if (!(syscall(SYS_pivot_root, "/tmp/pv/r2", "/tmp/pv/r2/old") == -1 && errno == EINVAL)) { printf("  shared errno=%d\n", errno); return 4; }
    if (mount("", "/tmp/pv/r2", NULL, MS_PRIVATE, NULL) < 0) return 96;
    /* with a subdirectory as put_old the old root stays reachable there */
    if (chdir("/tmp/pv/r2") < 0) return 97;
    if (syscall(SYS_pivot_root, "/tmp/pv/r2", "/tmp/pv/r2/old") < 0) { printf("  ok pivot errno=%d\n", errno); return 5; }
    if (chdir("/") < 0) return 98;
    if (!exists("/hello") || !exists("/old/bin/mnttest")) { printf("  layout wrong\n"); return 6; }
    if (umount2("/old", MNT_DETACH) < 0) { printf("  umount old errno=%d\n", errno); return 7; }
    if (exists("/old/bin/mnttest")) return 8;
    return 0;
}
/* The root is a mount on "/": the new root takes its place, the old one goes to put_old. */
static int pv_covered_root(int m) {
    if (unshare(CLONE_NEWNS) < 0) return 91;
    if (pv_prepare("/tmp/pv/r3") < 0) return 92;
    if (mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL) < 0) return 93;
    if (mount("/", "/", NULL, MS_BIND | MS_REC, NULL) < 0) { printf("  bind on / errno=%d\n", errno); return 94; }
    if (chroot("/..") < 0 || chdir("/") < 0) return 95; /* Linux: a step up from the root ends on the mount that covers it */
    if (m) return pv_crun_seq("/tmp/pv/r3");
    if (mount("/tmp/pv/r3", "/tmp/pv/r3", NULL, MS_BIND, NULL) < 0) return 97;
    if (syscall(SYS_pivot_root, "/tmp/pv/r3", "/tmp/pv/r3/old") < 0) { printf("  pivot errno=%d\n", errno); return 1; }
    if (chdir("/") < 0) return 98;
    if (!exists("/hello") || exists("/bin/mnttest") || !exists("/old/bin/mnttest") || !exists("/old/proc/self")) { printf("  layout wrong\n"); return 2; }
    if (umount2("/old", MNT_DETACH) < 0) { printf("  umount old errno=%d\n", errno); return 3; }
    return exists("/hello") && !exists("/old/bin/mnttest") ? 0 : 4;
}
static int pv_locked_userns(int m) {
    (void)m;
    if (setgid(1000) < 0 || setuid(1000) < 0) return 90;
    mkdir("/tmp/pv", 0755);
    if (pv_prepare("/tmp/pvu3") < 0) return 92;
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS) < 0) return 91;
    wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "0 1000 1"); wr("/proc/self/gid_map", "0 1000 1");
    return pv_crun_seq("/tmp/pvu3");
}
static void pivot_suite(void) {
    report("pivot_dotdot", nn_in_child(pv_dotdot, 0));
    report("pivot_errs", nn_in_child(pv_errs, 0));
    report("pivot_covered_root", nn_in_child(pv_covered_root, 0));
    report("pivot_covered_dotdot", nn_in_child(pv_covered_root, 1));
    report("pivot_locked_userns", nn_in_child(pv_locked_userns, 0));
    report("pivot_ns0_intact", exists("/bin/mnttest") && exists("/tmp/pv/r1/hello"));
}

/* ── lane podexec (M6): symlinks resolve against the pivoted root ────────── */
static int pl_copy(const char *src, const char *dst) {
    int a = open(src, O_RDONLY), b = open(dst, O_CREAT | O_WRONLY | O_TRUNC, 0755);
    if (a < 0 || b < 0) return -1;
    char buf[8192]; ssize_t n;
    while ((n = read(a, buf, sizeof buf)) > 0) if (write(b, buf, n) != n) return -1;
    close(a); close(b);
    return 0;
}
/* root/bin/real (an executable), root/bin/abs -> /bin/real (absolute),
 * root/usr/lib/rel -> ../../bin/real, root/usr/lib/up -> ../../../../bin/real */
static int pl_prepare(const char *root) {
    char p[160];
    if (pv_prepare(root) < 0) return -1;
    snprintf(p, sizeof p, "%s/bin", root); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/proc", root); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/usr", root); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/usr/lib", root); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/bin/real", root);
    if (pl_copy("/bin/mnttest", p) < 0) return -1;
    snprintf(p, sizeof p, "%s/bin/abs", root);
    if (symlink("/bin/real", p) < 0) return -1;
    snprintf(p, sizeof p, "%s/usr/lib/rel", root);
    if (symlink("../../bin/real", p) < 0) return -1;
    snprintf(p, sizeof p, "%s/usr/lib/up", root);
    if (symlink("../../../../bin/real", p) < 0) return -1;
    return 0;
}
static int pl_exec(const char *path) {
    pid_t c = fork();
    if (c < 0) return -1;
    if (c == 0) { char *av[] = {(char *)path, (char *)"child-ok", NULL}; execv(path, av); _exit(127); }
    int st = 0; waitpid(c, &st, 0);
    return WIFEXITED(st) && WEXITSTATUS(st) == 42 ? 0 : -1;
}
static int pl_check(const char *root) {
    int r = pv_crun_seq(root);
    if (r) return r;
    struct stat st;
    if (stat("/bin/abs", &st) < 0) { printf("  stat /bin/abs errno=%d\n", errno); return 30; }
    if (access("/bin/abs", X_OK) < 0) { printf("  access /bin/abs errno=%d\n", errno); return 31; }
    if (pl_exec("/bin/abs") < 0) { printf("  exec /bin/abs failed\n"); return 32; }
    return 0;
}
static int pl_rel(const char *root) {
    int r = pv_crun_seq(root);
    if (r) return r;
    struct stat st;
    if (stat("/usr/lib/rel", &st) < 0) { printf("  stat rel errno=%d\n", errno); return 30; }
    if (pl_exec("/usr/lib/rel") < 0) { printf("  exec rel failed\n"); return 32; }
    /* ".." at the pivoted root stays at the root */
    if (stat("/usr/lib/up", &st) < 0) { printf("  stat up errno=%d\n", errno); return 33; }
    if (pl_exec("/usr/lib/up") < 0) { printf("  exec up failed\n"); return 34; }
    return 0;
}
static int pl_abs_tmp(int m) { (void)m; if (unshare(CLONE_NEWNS) < 0) return 91; if (pl_prepare("/tmp/pv/l1") < 0) return 92; return pl_check("/tmp/pv/l1"); }
static int pl_abs_disk(int m) { (void)m; if (unshare(CLONE_NEWNS) < 0) return 91; mkdir("/root", 0700); mkdir("/root/pvl", 0755);
    if (pl_prepare("/root/pvl/r") < 0) return 92; return pl_check("/root/pvl/r"); }
static int pl_rel_tmp(int m) { (void)m; if (unshare(CLONE_NEWNS) < 0) return 91; if (pl_prepare("/tmp/pv/l2") < 0) return 92; return pl_rel("/tmp/pv/l2"); }
static int pl_rel_disk(int m) { (void)m; if (unshare(CLONE_NEWNS) < 0) return 91; mkdir("/root/pvl", 0755);
    if (pl_prepare("/root/pvl/r2") < 0) return 92; return pl_rel("/root/pvl/r2"); }
static int pl_fdpath(int m) {
    (void)m;
    if (unshare(CLONE_NEWNS) < 0) return 91;
    if (pl_prepare("/tmp/pv/l3") < 0) return 92;
    int r = pv_crun_seq("/tmp/pv/l3");
    if (r) return r;
    if (mount("proc", "/proc", "proc", 0, NULL) < 0) { printf("  proc mount errno=%d\n", errno); return 45; }
    int fd = open("/bin", O_DIRECTORY | O_RDONLY);
    if (fd < 0) return 40;
    char p[64], t[128]; snprintf(p, sizeof p, "/proc/self/fd/%d", fd);
    ssize_t n = readlink(p, t, sizeof t - 1);
    if (n < 0) return 41;
    t[n] = 0;
    if (strcmp(t, "/bin")) { printf("  fd path=%s\n", t); return 42; }
    char q[96]; snprintf(q, sizeof q, "%s/real", p);
    struct stat st;
    if (stat(q, &st) < 0) { printf("  stat %s errno=%d\n", q, errno); return 43; }
    if (!exists("/proc/self/fd")) return 44;
    return 0;
}
static void podexec_suite(void) {
    report("abs_link_in_root", nn_in_child(pl_abs_tmp, 0));
    report("abs_link_in_root_disk", nn_in_child(pl_abs_disk, 0));
    report("rel_dotdot_link", nn_in_child(pl_rel_tmp, 0));
    report("rel_dotdot_link_disk", nn_in_child(pl_rel_disk, 0));
    report("fd_path_after_pivot", nn_in_child(pl_fdpath, 0));
}

/* ── lane opentree: open_tree / move_mount / mount_setattr ──────────────── */
struct ot_attr { uint64_t set, clr, prop, userns; };
static int otree(int dfd, const char *p, unsigned fl) { return (int)syscall(428, dfd, p, fl); }
static int omove(int fd, const char *fp, int tfd, const char *tp, unsigned fl) { return (int)syscall(429, fd, fp, tfd, tp, fl); }
static int osetattr(int dfd, const char *p, unsigned fl, uint64_t set, uint64_t clr) {
    struct ot_attr a = { set, clr, 0, 0 };
    return (int)syscall(442, dfd, p, fl, &a, sizeof a);
}
#define OT_CLONE 1U
#define OT_CLOEXEC 02000000U
#define OT_REC 0x8000U
static int ot_userns(void) {
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS) < 0) return -1;
    wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "0 0 1"); wr("/proc/self/gid_map", "0 0 1");
    return 0;
}
static int ot_move_kinds(int m);
static int ot_noclone(int m) {
    (void)m;
    int fd = otree(AT_FDCWD, "/tmp", OT_CLOEXEC);
    if (fd < 0) { printf("  open_tree errno=%d\n", errno); return 1; }
    close(fd);
    return 0;
}
/* crun's fallback when mount("sysfs") is EPERM: clone /sys, move it into the rootfs */
static int ot_crun_sys(int m) {
    (void)m;
    mkdir("/tmp/otr", 0755); mkdir("/tmp/otr/sys", 0755);
    if (ot_userns() < 0) return 91;
    int fd = otree(AT_FDCWD, "/sys", OT_CLONE | OT_REC | OT_CLOEXEC);
    if (fd < 0) { printf("  open_tree errno=%d\n", errno); return 10; }
    if (omove(fd, "", AT_FDCWD, "/tmp/otr/sys", 4) < 0) { printf("  move_mount errno=%d\n", errno); return 11; }
    static char mi[16384];
    if (slurp("/proc/self/mountinfo", mi, sizeof mi) <= 0 || !strstr(mi, " /tmp/otr/sys ")) return 13;
    errno = 0;
    if (omove(fd, "", AT_FDCWD, "/tmp/otr/sys", 4) == 0 || errno != EINVAL) return 14; /* consumed */
    close(fd);
    errno = 0;
    if (otree(AT_FDCWD, "/.leandros-sb", OT_CLONE | OT_REC) >= 0) return 15;
    return 0;
}
static int ot_locked(int m) {
    (void)m;
    mkdir("/tmp/otl", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    if (mount("tmpfs", "/tmp/otl", "tmpfs", 0, NULL) < 0) return 92;
    mkdir("/tmp/otl/c", 0755);
    if (mount("tmpfs", "/tmp/otl/c", "tmpfs", 0, NULL) < 0) return 93;
    if (ot_userns() < 0) return 94;
    errno = 0;
    int fd = otree(AT_FDCWD, "/tmp/otl", OT_CLONE);
    if (fd >= 0 || errno != EINVAL) { printf("  nonrec clone fd=%d errno=%d\n", fd, errno); return 10; }
    fd = otree(AT_FDCWD, "/tmp/otl", OT_CLONE | OT_REC);
    if (fd < 0) { printf("  rec clone errno=%d\n", errno); return 11; }
    return 0;
}
static int ot_eperm(int m) {
    (void)m;
    mkdir("/tmp/ote", 0755); mkdir("/tmp/ote/a", 0755); mkdir("/tmp/ote/b", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    if (setgid(1000) < 0 || setuid(1000) < 0) return 92;
    errno = 0;
    if (otree(AT_FDCWD, "/tmp", OT_CLONE | OT_REC) >= 0 || errno != EPERM) return 10;
    int fd = otree(AT_FDCWD, "/tmp", 0);
    if (fd < 0) return 11; /* a plain handle needs no privilege */
    close(fd);
    errno = 0;
    if (omove(AT_FDCWD, "/tmp/ote/a", AT_FDCWD, "/tmp/ote/b", 0) == 0 || errno != EPERM) return 12;
    errno = 0;
    if (osetattr(AT_FDCWD, "/tmp/ote/a", 0, 1, 0) == 0 || errno != EPERM) return 13;
    return 0;
}
static int ot_release(int m) {
    (void)m;
    int l0 = 0, l1 = 0, l2 = 0, s = 0;
    if (unshare(CLONE_NEWNS) < 0) return 91;
    mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL);
    if (ns_counts(&l0, &s) < 0) return 92;
    int fd = otree(AT_FDCWD, "/tmp", OT_CLONE | OT_REC);
    if (fd < 0) { printf("  open_tree errno=%d\n", errno); return 10; }
    if (ns_counts(&l1, &s) < 0 || l1 != l0 + 1) { printf("  live %d -> %d\n", l0, l1); return 11; }
    close(fd);
    mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL); /* reaps */
    if (ns_counts(&l2, &s) < 0 || l2 != l0) { printf("  after close live %d (want %d)\n", l2, l0); return 12; }
    return 0;
}
static int ot_move(int m) {
    (void)m;
    mkdir("/tmp/otm", 0755); mkdir("/tmp/otm/a", 0755); mkdir("/tmp/otm/b", 0755); mkdir("/tmp/otm/c", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    if (mount("tmpfs", "/tmp/otm/a", "tmpfs", 0, NULL) < 0) return 92;
    put("/tmp/otm/a/f", "x", 0644);
    if (omove(AT_FDCWD, "/tmp/otm/a", AT_FDCWD, "/tmp/otm/b", 0) < 0) { printf("  move errno=%d\n", errno); return 10; }
    if (!exists("/tmp/otm/b/f") || exists("/tmp/otm/a/f")) return 11;
    if (ot_userns() < 0) return 93;
    errno = 0;
    if (omove(AT_FDCWD, "/tmp/otm/b", AT_FDCWD, "/tmp/otm/c", 0) == 0 || errno != EINVAL) return 12; /* locked */
    return 0;
}
static int ot_mi_ro(const char *mp) { /* 1 ro, 0 rw, -1 absent */
    static char mi[16384];
    char key[96]; snprintf(key, sizeof key, " %s ", mp);
    if (slurp("/proc/self/mountinfo", mi, sizeof mi) <= 0) return -1;
    char *l = strstr(mi, key); if (!l) return -1;
    char *e = strchr(l, '\n'); if (e) *e = 0;
    char *o = l + strlen(key);
    return (o[0] == 'r' && o[1] == 'o' && (o[2] == ',' || o[2] == ' ')) ? 1 : 0;
}
static int ot_setattr(int m) {
    (void)m;
    mkdir("/tmp/ots", 0755); mkdir("/tmp/otk", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    if (mount("tmpfs", "/tmp/ots", "tmpfs", 0, NULL) < 0) return 92;
    if (mount("tmpfs", "/tmp/otk", "tmpfs", MS_RDONLY, NULL) < 0) return 93;
    if (osetattr(AT_FDCWD, "/tmp/ots", 0, 1, 0) < 0) { printf("  setattr ro errno=%d\n", errno); return 10; }
    if (ot_mi_ro("/tmp/ots") != 1) return 11;
    if (osetattr(AT_FDCWD, "/tmp/ots", 0, 0, 1) < 0) return 12;
    if (ot_mi_ro("/tmp/ots") != 0) return 13;
    if (ot_userns() < 0) return 94;
    errno = 0;
    if (osetattr(AT_FDCWD, "/tmp/otk", 0, 0, 1) == 0 || errno != EPERM) return 14; /* locked ro */
    return 0;
}
/* lane edgebwrap: bubblewrap 0.13 (Alpine edge, flatpak run) binds
 * /proc/self/ns/user onto a file at /run/.userns, then applies mount_setattr
 * to it: by path, by an O_PATH fd with AT_EMPTY_PATH (+AT_RECURSIVE), and
 * through an open_tree(OPEN_TREE_CLONE) clone of the bound file. Each step
 * must succeed on an nsfs file mount (rc names the failing step). */
static int ot_nsfs_setattr(int m) {
    (void)m;
    const char *f = "/tmp/otn.userns";
    if (unshare(CLONE_NEWNS) < 0) return 91;
    int fd = open(f, O_RDWR | O_CREAT, 0444); if (fd < 0) return 92; close(fd);
    if (mount("/proc/self/ns/user", f, "none", MS_BIND, NULL) < 0) { printf("  nsfs bind errno=%d\n", errno); return 1; }
    if (osetattr(AT_FDCWD, f, 0, 1, 0) < 0) { printf("  setattr path errno=%d\n", errno); return 2; }
    if (ot_mi_ro(f) != 1) return 3;
    fd = open(f, O_PATH | O_CLOEXEC);
    if (fd < 0) { printf("  O_PATH errno=%d\n", errno); return 4; }
    if (osetattr(fd, "", 0x1000 | OT_REC, 0x1 | 0x2 | 0x4, 0) < 0) { printf("  setattr fd errno=%d\n", errno); return 5; }
    close(fd);
    int t = otree(AT_FDCWD, f, OT_CLONE | OT_CLOEXEC);
    if (t < 0) { printf("  open_tree nsfs errno=%d\n", errno); return 6; }
    if (osetattr(t, "", 0x1000 | OT_REC, 0x1 | 0x2 | 0x4, 0) < 0) { printf("  setattr clone errno=%d\n", errno); return 7; }
    const char *g = "/tmp/otn.userns2";
    fd = open(g, O_RDWR | O_CREAT, 0444); if (fd < 0) return 92; close(fd);
    if (omove(t, "", AT_FDCWD, g, 4) < 0) { printf("  move_mount errno=%d\n", errno); return 8; }
    close(t);
    if (ot_mi_ro(g) != 1) return 9;
    t = otree(AT_FDCWD, "/proc/self/ns/user", OT_CLONE | OT_CLOEXEC);
    if (t < 0) { printf("  open_tree magic errno=%d\n", errno); return 10; }
    close(t);
    if (umount(g) < 0 || umount(f) < 0) return 11;
    return 0;
}
static void opentree_suite(void) {
    report("opentree_noclone_handle", nn_in_child(ot_noclone, 0));
    report("opentree_crun_sys_clone_move", nn_in_child(ot_crun_sys, 0));
    report("opentree_locked_children_einval", nn_in_child(ot_locked, 0));
    report("opentree_eperm_without_cap", nn_in_child(ot_eperm, 0));
    report("opentree_detached_release", nn_in_child(ot_release, 0));
    report("opentree_move_existing", nn_in_child(ot_move, 0));
    report("opentree_move_kinds_einval", nn_in_child(ot_move_kinds, 0));
    report("opentree_setattr_ro_and_locked", nn_in_child(ot_setattr, 0));
    report("opentree_nsfs_file_setattr_bwrap", nn_in_child(ot_nsfs_setattr, 0));
}

/* lane fdbindprop: crun's etc/hosts sequence - bind a source onto a target in a
 * rootfs, open the target O_PATH, mount_setattr(fd, "", EMPTY_PATH|RECURSIVE),
 * then mount(NULL, "/proc/self/fd/N", MS_REC|MS_PRIVATE). */
static int fb_seq(int mode) {
    int isdir = mode & 1, disk = mode & 2, pre = mode & 4, pv = mode & 8;
    const char *B = disk ? "/root/fb" : "/tmp/fb";
    char R[64], E[64], S[64], src[64], dst[64];
    mkdir("/root", 0700); mkdir(B, 0755);
    snprintf(R, sizeof R, "%s/r", B); snprintf(E, sizeof E, "%s/r/etc", B); snprintf(S, sizeof S, "%s/s", B);
    mkdir(R, 0755); mkdir(E, 0755); mkdir(S, 0755);
    snprintf(src, sizeof src, "%s/%s", S, isdir ? "d" : "hosts");
    snprintf(dst, sizeof dst, "%s/%s", E, isdir ? "d" : "hosts");
    if (isdir) { mkdir(src, 0755); mkdir(dst, 0755); }
    else { int f = open(src, O_CREAT | O_WRONLY, 0644); if (f < 0) return 90; close(f);
           f = open(dst, O_CREAT | O_WRONLY, 0644); if (f < 0) return 90; close(f); }
    if (ot_userns() < 0) return 91;
    if (mount(R, R, NULL, MS_BIND | MS_REC, NULL) < 0) { printf("  rootfs bind errno=%d\n", errno); return 10; }
    if (pv) { if (chdir(R) < 0) return 16; }
    int fd = -1;
    if (pre) { fd = open(pv ? (isdir ? "etc/d" : "etc/hosts") : dst, O_PATH | O_CLOEXEC | (isdir ? O_DIRECTORY : 0));
               if (fd < 0) { printf("  preopen errno=%d\n", errno); return 12; } }
    if (pre) { char q[48]; snprintf(q, sizeof q, "/proc/self/fd/%d", fd);
               if (mount(src, q, NULL, MS_BIND, NULL) < 0) { printf("  bind(fd) errno=%d\n", errno); return 11; } }
    else if (mount(src, dst, NULL, MS_BIND, NULL) < 0) { printf("  bind errno=%d\n", errno); return 11; }
    if (!pre) { fd = open(pv ? (isdir ? "etc/d" : "etc/hosts") : dst, O_PATH | O_CLOEXEC | (isdir ? O_DIRECTORY : 0));
                if (fd < 0) { printf("  open errno=%d\n", errno); return 12; } }
    if (osetattr(fd, "", 0x1000 | OT_REC, 0, 0) < 0) { printf("  mount_setattr errno=%d\n", errno); return 13; }
    char p[48]; snprintf(p, sizeof p, "/proc/self/fd/%d", fd);
    if (mount(NULL, p, NULL, MS_REC | MS_PRIVATE, NULL) < 0) { printf("  propagation errno=%d\n", errno); return 14; }
    close(fd);
    return 0;
}
/* crun's new-API variant: open_tree(CLONE) the source, move_mount it onto the
 * target, then setattr / make-private through the SAME descriptor. */
static int fb_mv(int isdir) {
    mkdir("/tmp/fm", 0755); mkdir("/tmp/fm/r", 0755); mkdir("/tmp/fm/r/etc", 0755); mkdir("/tmp/fm/s", 0755);
    const char *src = isdir ? "/tmp/fm/s/d" : "/tmp/fm/s/hosts";
    const char *dst = isdir ? "/tmp/fm/r/etc/d" : "/tmp/fm/r/etc/hosts";
    if (isdir) { mkdir(src, 0755); mkdir(dst, 0755); }
    else { int f = open(src, O_CREAT | O_WRONLY, 0644); if (f < 0) return 90; close(f);
           f = open(dst, O_CREAT | O_WRONLY, 0644); if (f < 0) return 90; close(f); }
    if (ot_userns() < 0) return 91;
    if (mount("/tmp/fm/r", "/tmp/fm/r", NULL, MS_BIND | MS_REC, NULL) < 0) return 10;
    int fd = otree(AT_FDCWD, src, OT_CLONE | OT_CLOEXEC);
    if (fd < 0) { printf("  open_tree errno=%d\n", errno); return 11; }
    if (omove(fd, "", AT_FDCWD, dst, 4) < 0) { printf("  move_mount errno=%d\n", errno); return 12; }
    if (osetattr(fd, "", 0x1000 | OT_REC, 0, 0) < 0) { printf("  mount_setattr errno=%d\n", errno); return 13; }
    char p[48]; snprintf(p, sizeof p, "/proc/self/fd/%d", fd);
    if (mount(NULL, p, NULL, MS_REC | MS_PRIVATE, NULL) < 0) { printf("  propagation errno=%d\n", errno); return 14; }
    static char mi[16384];
    if (slurp("/proc/self/mountinfo", mi, sizeof mi) <= 0 || !strstr(mi, isdir ? "/tmp/fm/r/etc/d " : "/tmp/fm/r/etc/hosts ")) return 15;
    close(fd);
    return 0;
}
static int fb_mvf(int m) { (void)m; return fb_mv(0); }
static int fb_mvd(int m) { (void)m; return fb_mv(1); }
static int fb_m(int m) { return fb_seq(m); }
/* A directory is not moved onto a file, nor a file onto a directory (Linux: EINVAL), whatever names the source. */
static int ot_move_kinds(int m) {
    (void)m;
    mkdir("/tmp/omk", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    if (mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL) < 0 || mount("none", "/tmp/omk", "tmpfs", 0, NULL) < 0) return 92;
    mkdir("/tmp/omk/d", 0755); mkdir("/tmp/omk/d2", 0755); put("/tmp/omk/f", "f", 0644); put("/tmp/omk/f2", "f2", 0644);
    if (mount("/tmp/omk/d", "/tmp/omk/d", NULL, MS_BIND, NULL) < 0 || mount("/tmp/omk/f", "/tmp/omk/f", NULL, MS_BIND, NULL) < 0) return 93;
    static const char *at[2][3] = { { "/tmp/omk/d", "/tmp/omk/f2", "/tmp/omk/d2" }, { "/tmp/omk/f", "/tmp/omk/d2", "/tmp/omk/f2" } };
    for (int k = 0; k < 2; k++) {
        const char *src = at[k][0], *bad = at[k][1], *good = at[k][2];
        errno = 0; if (omove(AT_FDCWD, src, AT_FDCWD, bad, 0) == 0 || errno != EINVAL) { printf("  path %d errno=%d\n", k, errno); return 10 + k; }
        int fd = otree(AT_FDCWD, src, OT_CLONE | OT_CLOEXEC);
        if (fd < 0) return 20 + k;
        errno = 0; if (omove(fd, "", AT_FDCWD, bad, 4) == 0 || errno != EINVAL) { printf("  tree %d errno=%d\n", k, errno); return 30 + k; }
        close(fd);
        errno = 0; if (mount(src, bad, NULL, MS_MOVE, NULL) == 0 || errno != EINVAL) { printf("  MS_MOVE %d errno=%d\n", k, errno); return 40 + k; }
        if (omove(AT_FDCWD, src, AT_FDCWD, good, 0) < 0) { printf("  good %d errno=%d\n", k, errno); return 50 + k; }
        if (umount(good) < 0) return 60 + k;
    }
    return 0;
}
static void fdbindprop_suite(void) {
    static const char *nm[] = { "file_tmp", "dir_tmp", "file_disk", "dir_disk", "file_tmp_pre", "dir_tmp_pre", "file_disk_pre", "dir_disk_pre", "file_tmp_rel", "dir_tmp_rel", "file_disk_rel", "dir_disk_rel", "file_tmp_pre_rel", "dir_tmp_pre_rel", "file_disk_pre_rel", "dir_disk_pre_rel" };
    report("fdbindprop_open_tree_move_file_then_setattr_private", nn_in_child(fb_mvf, 0));
    report("fdbindprop_open_tree_move_dir_then_setattr_private", nn_in_child(fb_mvd, 0));
    for (int m = 0; m < 16; m++) {
        char n[64]; snprintf(n, sizeof n, "fdbindprop_%s", nm[m]);
        report(n, nn_in_child(fb_m, m));
    }
}

/* ── lane mntro: per-mount ro / noexec / nodev enforcement ─────────────── */
static int mro_setup(void) {
    mkdir("/tmp/mro", 0755); mkdir("/tmp/mrb", 0755); mkdir("/tmp/mrw", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL);
    if (mount("tmpfs", "/tmp/mro", "tmpfs", 0, NULL) < 0) return 92;
    if (mount("tmpfs", "/tmp/mrw", "tmpfs", 0, NULL) < 0) return 93;
    put("/tmp/mro/f", "x", 0644); mkdir("/tmp/mro/d", 0755); put("/tmp/mro/d/g", "y", 0644);
    if (mount("/tmp/mro", "/tmp/mrb", NULL, MS_BIND, NULL) < 0) return 94;
    if (mount(NULL, "/tmp/mrb", NULL, MS_BIND | MS_REMOUNT | MS_RDONLY, NULL) < 0) return 95;
    return 0;
}
static int mro_erofs(int m) {
    (void)m;
    int r = mro_setup(); if (r) return r;
    errno = 0; if (open("/tmp/mrb/f", O_WRONLY) >= 0 || errno != EROFS) { printf("  open wr errno=%d\n", errno); return 10; }
    errno = 0; if (open("/tmp/mrb/f", O_RDWR) >= 0 || errno != EROFS) return 11;
    errno = 0; if (open("/tmp/mrb/f", O_RDONLY | O_TRUNC) >= 0 || errno != EROFS) return 12;
    errno = 0; if (open("/tmp/mrb/new", O_WRONLY | O_CREAT, 0644) >= 0 || errno != EROFS) return 13;
    int fd = open("/tmp/mrb/f", O_RDONLY | O_CREAT, 0644); if (fd < 0) return 14; /* existing: ok */
    close(fd);
    errno = 0; if (mkdir("/tmp/mrb/nd", 0755) == 0 || errno != EROFS) { printf("  mkdir errno=%d\n", errno); return 15; }
    errno = 0; if (unlink("/tmp/mrb/f") == 0 || errno != EROFS) return 16;
    errno = 0; if (rmdir("/tmp/mrb/d") == 0 || errno != EROFS) return 17;
    errno = 0; if (rename("/tmp/mrw/none", "/tmp/mrb/x") == 0 || errno == 0) {}
    put("/tmp/mrw/s", "z", 0644);
    errno = 0; if (rename("/tmp/mrw/s", "/tmp/mrb/s") == 0 || (errno != EROFS && errno != EXDEV)) { printf("  rename onto errno=%d\n", errno); return 18; }
    errno = 0; if (rename("/tmp/mrb/f", "/tmp/mrb/f2") == 0 || errno != EROFS) return 19;
    errno = 0; if (symlink("a", "/tmp/mrb/sl") == 0 || errno != EROFS) return 20;
    errno = 0; if (link("/tmp/mrb/f", "/tmp/mrb/hl") == 0 || errno != EROFS) return 21;
    errno = 0; if (chmod("/tmp/mrb/f", 0600) == 0 || errno != EROFS) return 22;
    errno = 0; if (truncate("/tmp/mrb/f", 0) == 0 || errno != EROFS) return 23;
    /* the same files through the rw original and an rw sibling stay writable */
    fd = open("/tmp/mro/f", O_WRONLY); if (fd < 0) { printf("  rw orig errno=%d\n", errno); return 30; }
    close(fd);
    if (mkdir("/tmp/mrw/nd", 0755) < 0) return 31;
    put("/tmp/mrw/ok", "k", 0644); if (!exists("/tmp/mrw/ok")) return 32;
    return 0;
}
/* A create syscall naming something that already exists answers EEXIST even
 * on a read-only mount (Linux checks the lookup before the mount's write
 * access). bubblewrap's mkdir_with_parents relies on it for every bind
 * destination below a ro-bound /usr (flatpak: /usr/lib/<arch>/GL). */
static int mro_eexist_first(int m) {
    (void)m;
    int r = mro_setup(); if (r) return r;
    errno = 0; if (mkdir("/tmp/mrb/d", 0755) == 0 || errno != EEXIST) { printf("  mkdir dir errno=%d\n", errno); return 10; }
    errno = 0; if (mkdir("/tmp/mrb/f", 0755) == 0 || errno != EEXIST) { printf("  mkdir file errno=%d\n", errno); return 11; }
    errno = 0; if (symlink("a", "/tmp/mrb/f") == 0 || errno != EEXIST) { printf("  symlink errno=%d\n", errno); return 12; }
    errno = 0; if (mknod("/tmp/mrb/f", S_IFREG | 0644, 0) == 0 || errno != EEXIST) { printf("  mknod errno=%d\n", errno); return 13; }
    errno = 0; if (mkdir("/tmp/mrb/nd", 0755) == 0 || errno != EROFS) { printf("  mkdir new errno=%d\n", errno); return 14; }
    return 0;
}
static int mro_openfd_keeps_writing(int m) {
    (void)m;
    int r = mro_setup(); if (r) return r;
    int fd = open("/tmp/mro/f", O_RDWR); if (fd < 0) return 10;
    mkdir("/tmp/mrc", 0755);
    if (mount("/tmp/mro", "/tmp/mrc", NULL, MS_BIND, NULL) < 0) return 11;
    int fd2 = open("/tmp/mrc/f", O_RDWR); if (fd2 < 0) return 12;
    /* A file opened for writing through this very mount: EBUSY, and the file can still be written. */
    errno = 0; if (mount(NULL, "/tmp/mrc", NULL, MS_BIND | MS_REMOUNT | MS_RDONLY, NULL) == 0 || errno != EBUSY) { printf("  remount with a writer errno=%d\n", errno); return 13; }
    if (write(fd2, "q", 1) != 1) { printf("  write after the refused remount errno=%d\n", errno); return 14; }
    close(fd2);
    /* One opened through another mount of the same files is in nobody's way. */
    if (mount(NULL, "/tmp/mrc", NULL, MS_BIND | MS_REMOUNT | MS_RDONLY, NULL) < 0) return 16;
    if (write(fd, "q", 1) != 1) return 17;
    close(fd);
    errno = 0; if (open("/tmp/mrc/f", O_RDWR) >= 0 || errno != EROFS) return 15;
    return 0;
}
/* fchmod/fchown/futimens on an fd opened through a read-only mount: EROFS
 * (also when the mount turns read-only after the open, as Linux mnt_want_write). */
static int mro_fd_attr(int m) {
    (void)m;
    int r = mro_setup(); if (r) return r;
    int fd = open("/tmp/mrb/f", O_RDONLY); if (fd < 0) return 10;
    errno = 0; if (fchmod(fd, 0600) == 0 || errno != EROFS) { printf("  fchmod errno=%d\n", errno); return 11; }
    errno = 0; if (fchown(fd, 5, 5) == 0 || errno != EROFS) { printf("  fchown errno=%d\n", errno); return 12; }
    struct timespec ts[2] = {{1, 0}, {1, 0}};
    errno = 0; if (futimens(fd, ts) == 0 || errno != EROFS) { printf("  futimens errno=%d\n", errno); return 13; }
    close(fd);
    /* the rw original stays changeable */
    fd = open("/tmp/mro/f", O_RDONLY); if (fd < 0) return 20;
    if (fchmod(fd, 0600) < 0) { printf("  rw fchmod errno=%d\n", errno); return 21; }
    if (futimens(fd, ts) < 0) return 22;
    close(fd);
    return 0;
}
static int mro_noexec(int m) {
    (void)m;
    mkdir("/tmp/mrx", 0755); mkdir("/tmp/mry", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    if (mount("tmpfs", "/tmp/mrx", "tmpfs", MS_NOEXEC, NULL) < 0) return 92;
    if (mount("tmpfs", "/tmp/mry", "tmpfs", 0, NULL) < 0) return 93;
    int in = open("/bin/mnttest", O_RDONLY); if (in < 0) return 94;
    int a = open("/tmp/mrx/m", O_WRONLY | O_CREAT, 0755), b = open("/tmp/mry/m", O_WRONLY | O_CREAT, 0755);
    if (a < 0 || b < 0) return 95;
    char buf[4096]; ssize_t n;
    while ((n = read(in, buf, sizeof buf)) > 0) { if (write(a, buf, n) != n || write(b, buf, n) != n) return 96; }
    close(a); close(b); close(in);
    pid_t p = fork();
    if (p == 0) { execl("/tmp/mry/m", "m", "child-ok", (char *)0); _exit(99); }
    int st = 0; waitpid(p, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 42) { printf("  control exec st=%d\n", st); return 10; }
    p = fork();
    if (p == 0) { execl("/tmp/mrx/m", "m", "child-ok", (char *)0); _exit(errno == EACCES ? 77 : 78); }
    waitpid(p, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 77) { printf("  noexec exec st=%d\n", st); return 11; }
    return 0;
}
/* The mount an open file is on counts, not the name it had. bit 0: unlinked before the check; 1: umount -l before it;
 * 2: the noexec mount is a bind of a plain one (else the tmpfs itself); 3: in a mount namespace. */
static int desc_flags(int mode) {
    mkdir("/tmp/mrd", 0755); mkdir("/tmp/mre", 0755);
    if (mode & 8) { if (unshare(CLONE_NEWNS) < 0) return 91; mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL); }
    const char *on = (mode & 4) ? "/tmp/mre" : "/tmp/mrd";
    if (mount("tmpfs", "/tmp/mrd", "tmpfs", (mode & 4) ? 0 : MS_NOEXEC, NULL) < 0) return 92;
    int rc = 0, fd = -1, plain = -1;
    if ((mode & 4) && (mount("/tmp/mrd", on, NULL, MS_BIND, NULL) < 0 || mount(NULL, on, NULL, MS_BIND | MS_REMOUNT | MS_NOEXEC, NULL) < 0)) rc = 93;
    int in = open("/bin/mnttest", O_RDONLY), out = open("/tmp/mrd/m", O_WRONLY | O_CREAT, 0755);
    char buf[4096]; ssize_t n;
    while (in >= 0 && out >= 0 && (n = read(in, buf, sizeof buf)) > 0) if (write(out, buf, n) != n) { rc = 94; break; }
    close(in); close(out);
    char p[64]; snprintf(p, sizeof p, "%s/m", on);
    fd = open(p, O_RDONLY | O_CLOEXEC);
    if (mode & 4) plain = open("/tmp/mrd/m", O_RDONLY | O_CLOEXEC);
    if (!rc && fd < 0) rc = 95;
    if (mode & 1) unlink("/tmp/mrd/m");
    if (mode & 2) { umount2(on, MNT_DETACH); if (mode & 4) umount2("/tmp/mrd", MNT_DETACH); }
    if (!rc) {
        errno = 0; void *a = mmap(NULL, 4096, PROT_READ | PROT_EXEC, MAP_PRIVATE, fd, 0);
        if (a != MAP_FAILED || errno != EPERM) { printf("  mode %d mmap errno=%d\n", mode, errno); rc = 10; }
    }
    for (int i = 0; !rc && i < 3; i++) {
        /* 0: the descriptor, 1: its /proc name, 2: the same file through the plain mount. A file without a name is not run at all. */
        if (i == 2 && (plain < 0 || mode & 3)) break;
        pid_t c = fork();
        if (c == 0) {
            char *av[] = { "m", "child-ok", NULL }, *ev[] = { NULL };
            snprintf(p, sizeof p, "/proc/self/fd/%d", fd);
            if (i == 1) execve(p, av, ev); else syscall(SYS_execveat, i ? plain : fd, "", av, ev, 0x1000);
            _exit(errno == EACCES ? 77 : 78);
        }
        int st = 0; waitpid(c, &st, 0);
        int x = WIFEXITED(st) ? WEXITSTATUS(st) : -1;
        if (x != (i == 2 ? 42 : 77) && !(mode & 3 && x == 78)) { printf("  mode %d way %d st=%d\n", mode, i, st); rc = 11 + i; }
    }
    close(fd); close(plain);
    if (!(mode & 2)) { if (mode & 4) umount(on); umount("/tmp/mrd"); }
    return rc;
}
/* Run the set-ID file `fd` is open on as uid 1000: 44 with euid 0, 42 without, 78 not run. */
static int fexec_euid(int fd) {
    pid_t c = fork();
    if (c == 0) {
        char *av[] = { "m", "euid-chk", NULL }, *ev[] = { NULL };
        if (setgid(1000) < 0 || setuid(1000) < 0) _exit(90);
        syscall(SYS_execveat, fd, "", av, ev, 0x1000);
        _exit(78);
    }
    int st = 0; waitpid(c, &st, 0);
    return WIFEXITED(st) ? WEXITSTATUS(st) : -1;
}
/* nosuid counts for a file opened below it, also without a name (gone = 1) or without the mount (2). The files are on the root
 * file system and on a tmpfs. */
static int nosuid_desc(int gone) {
    if (unshare(CLONE_NEWNS) < 0) return 91;
    mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL);
    for (int k = 0; k < 2; k++) {
        const char *src = k ? "/tmp/mnt" : "/mnttest-sid", *b = "/tmp/mnc";
        char p[64], q[64], buf[4096]; ssize_t n; int rc = 0;
        mkdir(src, 0755); mkdir(b, 0755);
        if (k && mount("tmpfs", src, "tmpfs", 0, NULL) < 0) return 92;
        snprintf(p, sizeof p, "%s/m", src); snprintf(q, sizeof q, "%s/m", b);
        int in = open("/bin/mnttest", O_RDONLY), out = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0755);
        while (in >= 0 && out >= 0 && (n = read(in, buf, sizeof buf)) > 0) if (write(out, buf, n) != n) return 94;
        close(in); close(out);
        if (chown(p, 0, 0) < 0 || chmod(p, 04755) < 0) return 95;
        if (mount(src, b, NULL, MS_BIND, NULL) < 0 || mount(NULL, b, NULL, MS_BIND | MS_REMOUNT | MS_NOSUID, NULL) < 0) return 96;
        int plain = open(p, O_RDONLY | O_CLOEXEC), fd = open(q, O_RDONLY | O_CLOEXEC);
        if (plain < 0 || fd < 0) return 97;
        if (gone & 1) unlink(p);
        if (gone & 2) umount2(b, MNT_DETACH);
        int x = fexec_euid(plain), y = fexec_euid(fd);
        printf("  %s gone=%d: plain %d, nosuid %d (44: set-ID, 42: not, 78: not run)\n", src, gone, x, y);
        /* (a file without a name may not run at all) */
        if (x != 44 && !(gone & 1 && x == 78)) rc = 10;
        if (y != 42 && !(gone & 1 && y == 78)) rc = 11;
        close(plain); close(fd);
        if (!(gone & 1)) unlink(p);
        if (!(gone & 2)) umount(b);
        if (k) umount(src); else rmdir(src);
        if (rc) return rc + 10 * k;
    }
    return 0;
}
/* A program that exits with 42, or if `interp` is given one that needs that interpreter. */
static int tiny_elf(const char *path, const char *interp) {
#if defined(__x86_64__)
    static const unsigned char code[] = { 0xb8, 60, 0, 0, 0, 0xbf, 42, 0, 0, 0, 0x0f, 0x05 };
    const unsigned short mach = 62;
#else
    static const unsigned char code[] = { 0xa8, 0x0b, 0x80, 0xd2, 0x40, 0x05, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4 };
    const unsigned short mach = 183;
#endif
    static unsigned char f[4096];
    memset(f, 0, sizeof f);
    memcpy(f, "\x7f" "ELF\x02\x01\x01", 7);
    #define P16(o, v) do { unsigned short x_ = (v); memcpy(f + (o), &x_, 2); } while (0)
    #define P32(o, v) do { unsigned x_ = (v); memcpy(f + (o), &x_, 4); } while (0)
    #define P64(o, v) do { unsigned long x_ = (v); memcpy(f + (o), &x_, 8); } while (0)
    int ph = 64, n = 0;
    if (interp) {
        size_t l = strlen(interp) + 1;
        memcpy(f + 0x200, interp, l);
        P32(ph, 3); P32(ph + 4, 4); P64(ph + 8, 0x200); P64(ph + 16, 0x200); P64(ph + 24, 0x200); P64(ph + 32, l); P64(ph + 40, l); P64(ph + 48, 1);
        ph += 56; n++;
    }
    P32(ph, 1); P32(ph + 4, 5); P64(ph + 32, sizeof f); P64(ph + 40, sizeof f); P64(ph + 48, 4096); n++;
    P16(16, 3); P16(18, mach); P32(20, 1); P64(24, 0x400); P64(32, 64); P16(52, 64); P16(54, 56); P16(56, n); P16(58, 64);
    memcpy(f + 0x400, code, sizeof code);
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    if (fd < 0) return -1;
    int ok = write(fd, f, sizeof f) == (ssize_t)sizeof f;
    close(fd);
    return ok ? 0 : -1;
}
/* An ELF interpreter on a noexec mount is refused, whatever mount the program is on. */
static int noexec_interp(int m) {
    (void)m;
    mkdir("/tmp/mrx", 0755); mkdir("/tmp/mry", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL);
    if (mount("tmpfs", "/tmp/mrx", "tmpfs", MS_NOEXEC, NULL) < 0 || mount("tmpfs", "/tmp/mry", "tmpfs", 0, NULL) < 0) return 92;
    if (tiny_elf("/tmp/mrx/ld", NULL) || tiny_elf("/tmp/mry/ld", NULL) || tiny_elf("/tmp/mry/good", "/tmp/mry/ld") || tiny_elf("/tmp/mry/bad", "/tmp/mrx/ld")) return 93;
    const char *t[] = { "/tmp/mry/ld", "/tmp/mry/good", "/tmp/mry/bad" };
    for (int i = 0; i < 3; i++) {
        pid_t c = fork();
        if (c == 0) { execl(t[i], t[i], (char *)0); _exit(errno == EACCES ? 77 : 78); }
        int st = 0; waitpid(c, &st, 0);
        int x = WIFEXITED(st) ? WEXITSTATUS(st) : -1;
        if (x != (i == 2 ? 77 : 42)) { printf("  %s st=%d\n", t[i], st); return 10 + i; }
    }
    return 0;
}
/* A memfd is on no such mount. */
static int memfd_runs(int m) {
    (void)m;
    int in = open("/bin/mnttest", O_RDONLY), fd = syscall(SYS_memfd_create, "m", 1u);
    char buf[4096]; ssize_t n;
    if (in < 0 || fd < 0) return 91;
    while ((n = read(in, buf, sizeof buf)) > 0) if (write(fd, buf, n) != n) return 92;
    if (mmap(NULL, 4096, PROT_READ | PROT_EXEC, MAP_PRIVATE, fd, 0) == MAP_FAILED) return 10;
    pid_t c = fork();
    char *av[] = { "m", "child-ok", NULL }, *ev[] = { NULL };
    if (c == 0) { syscall(SYS_execveat, fd, "", av, ev, 0x1000); _exit(78); }
    int st = 0; waitpid(c, &st, 0);
    return WIFEXITED(st) && WEXITSTATUS(st) == 42 ? 0 : 11;
}
static int mro_nodev(int m) {
    (void)m;
    mkdir("/tmp/mrn", 0755); mkdir("/tmp/mrv", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    if (mount("tmpfs", "/tmp/mrn", "tmpfs", MS_NODEV, NULL) < 0) return 92;
    if (mount("tmpfs", "/tmp/mrv", "tmpfs", 0, NULL) < 0) return 93;
    if (mknod("/tmp/mrn/null", S_IFCHR | 0666, makedev(1, 3)) < 0) { printf("  mknod nodev errno=%d\n", errno); return 94; }
    if (mknod("/tmp/mrv/null", S_IFCHR | 0666, makedev(1, 3)) < 0) return 95;
    int fd = open("/tmp/mrv/null", O_RDONLY); if (fd < 0) { printf("  control open errno=%d\n", errno); return 10; }
    close(fd);
    errno = 0; fd = open("/tmp/mrn/null", O_RDONLY);
    if (fd >= 0 || errno != EACCES) { printf("  nodev open fd=%d errno=%d\n", fd, errno); return 11; }
    return 0;
}

/* The fd's mount flags must stick for fds opened from a worker thread too
 * (the mount call context is keyed by thread id, the VFS dispatch by tgid). */
struct mro_th { int mode; int res; };
static int mro_th_body(int mode) {
    if (mode == 0) {
        int fd = open("/tmp/mrb/f", O_RDONLY); if (fd < 0) return 10;
        errno = 0; if (fchmod(fd, 0600) == 0 || errno != EROFS) { printf("  th fchmod errno=%d\n", errno); return 11; }
        struct timespec ts[2] = {{1, 0}, {1, 0}};
        errno = 0; if (futimens(fd, ts) == 0 || errno != EROFS) { printf("  th futimens errno=%d\n", errno); return 12; }
        errno = 0; if (fchown(fd, 5, 5) == 0 || errno != EROFS) { printf("  th fchown errno=%d\n", errno); return 13; }
        close(fd);
    } else {
        int fd = open("/tmp/mrx/m", O_RDONLY); if (fd < 0) return 20;
        errno = 0; void *p = mmap(NULL, 4096, PROT_READ | PROT_EXEC, MAP_PRIVATE, fd, 0);
        if (p != MAP_FAILED || (errno != EPERM && errno != EACCES)) { printf("  th mmap exec p=%p errno=%d\n", p, errno); return 21; }
        close(fd);
    }
    return 0;
}
static void *mro_th_fn(void *a) { struct mro_th *t = a; t->res = mro_th_body(t->mode); return NULL; }
static int mro_thread_case(int mode) {
    int r;
    if (mode == 0) { if ((r = mro_setup())) return r; }
    else {
        mkdir("/tmp/mrx", 0755);
        if (unshare(CLONE_NEWNS) < 0) return 91;
        if (mount("tmpfs", "/tmp/mrx", "tmpfs", MS_NOEXEC, NULL) < 0) return 92;
        if (put("/tmp/mrx/m", "\x7f" "ELF", 0755), !exists("/tmp/mrx/m")) return 93;
    }
    if ((r = mro_th_body(mode))) return r + 100;          /* control: main thread */
    struct mro_th t = { mode, -1 }; pthread_t th;
    if (pthread_create(&th, NULL, mro_th_fn, &t)) return 99;
    pthread_join(th, NULL);
    return t.res;
}
static int mns_exec_euid(const char *f) {
    pid_t p = fork();
    if (p == 0) { if (setgid(1000) < 0 || setuid(1000) < 0) _exit(90); execl(f, f, "euid-chk", (char *)0); _exit(99); }
    int st = 0; waitpid(p, &st, 0);
    return WIFEXITED(st) ? WEXITSTATUS(st) : -1;
}
static int mns_nosuid_bind(int m) {
    (void)m;
    mkdir("/tmp/mns", 0755); mkdir("/tmp/mnb", 0755); mkdir("/tmp/mnc", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL);
    if (mount("tmpfs", "/tmp/mns", "tmpfs", 0, NULL) < 0) return 92;
    chmod("/tmp/mns", 0755);
    int in = open("/bin/mnttest", O_RDONLY); if (in < 0) return 94;
    int a = open("/tmp/mns/m", O_WRONLY | O_CREAT, 0755); if (a < 0) return 95;
    char buf[4096]; ssize_t n;
    while ((n = read(in, buf, sizeof buf)) > 0) { if (write(a, buf, n) != n) return 96; }
    close(a); close(in);
    if (chown("/tmp/mns/m", 0, 0) < 0 || chmod("/tmp/mns/m", 04755) < 0) return 97;
    if (mount("/tmp/mns", "/tmp/mnb", NULL, MS_BIND, NULL) < 0) return 98;
    if (mount("/tmp/mns", "/tmp/mnc", NULL, MS_BIND, NULL) < 0) return 99;
    int r = mns_exec_euid("/tmp/mnb/m");
    if (r != 44) { printf("  control (suid bind) r=%d\n", r); return 10; }
    if (mount(NULL, "/tmp/mnc", NULL, MS_BIND | MS_REMOUNT | MS_NOSUID, NULL) < 0) { printf("  remount errno=%d\n", errno); return 11; }
    r = mns_exec_euid("/tmp/mnc/m");
    if (r != 42) { printf("  nosuid bind exec r=%d\n", r); return 12; }
    r = mns_exec_euid("/tmp/mnb/m");
    if (r != 44) { printf("  sibling lost suid r=%d\n", r); return 13; }
    return 0;
}
/* ── lane flatrun3: generated /etc files, mount-root create ops ───────── */
static int synth_readlink(int m) {
    (void)m;
    char b[64]; struct stat st;
    const char *p[] = { "/etc/resolv.conf", "/etc/mtab" };
    for (int i = 0; i < 2; i++) {
        errno = 0;
        if (readlink(p[i], b, sizeof b) != -1 || errno != EINVAL) { printf("  readlink %s errno=%d\n", p[i], errno); return 1 + i; }
        if (lstat(p[i], &st) != 0 || !S_ISREG(st.st_mode)) { printf("  lstat %s errno=%d\n", p[i], errno); return 3 + i; }
    }
    char rb[4096];
    if (!realpath("/etc/resolv.conf", rb)) { printf("  realpath errno=%d\n", errno); return 5; }
    return strcmp(rb, "/etc/resolv.conf") ? 6 : 0;
}
static int synth_read_ok(const char *p) {
    char b[64] = {0};
    int fd = open(p, O_RDONLY);
    if (fd < 0) { printf("  open %s errno=%d\n", p, errno); return 0; }
    ssize_t n = read(fd, b, sizeof b - 1); close(fd);
    if (n < 0) { printf("  read errno=%d\n", errno); return 0; }
    return n == 0 || !strncmp(b, "nameserver", 10) || b[0] == '#';
}
static int synth_bind(int m) {
    if (unshare(CLONE_NEWNS) != 0) return 1;
    mount_(NULL, "/", NULL, (1UL << 15) | MS_SLAVE_ | M_REC);
    mkdir("/tmp/fr3", 0755);
    if (mountd_("tmpfs", "/tmp/fr3", "tmpfs", 6, "mode=0755") != 0) return 2;
    mkdir("/tmp/fr3/oldroot", 0755);
    int fd = open("/tmp/fr3/rc", O_WRONLY | O_CREAT, 0644); if (fd < 0) return 3; close(fd);
    if (m == 0) {
        if (mount_("/etc/resolv.conf", "/tmp/fr3/rc", NULL, M_BIND) != 0) { printf("  bind errno=%d\n", errno); return 4; }
        return synth_read_ok("/tmp/fr3/rc") ? 0 : 5;
    }
    if (mount_("/tmp/fr3", "/tmp/fr3", NULL, M_BIND | M_REC) != 0) return 6;
    if (chdir("/tmp/fr3") != 0) return 7;
    if (syscall(SYS_pivot_root, "/tmp/fr3", "/tmp/fr3/oldroot") != 0) return 8;
    if (chdir("/") != 0) return 9;
    char rb[4096];
    if (!realpath("/oldroot/etc/resolv.conf", rb)) { printf("  realpath errno=%d\n", errno); return 10; }
    if (mount_("/oldroot/etc/resolv.conf", "/rc", NULL, M_BIND) != 0) { printf("  bind errno=%d\n", errno); return 11; }
    return synth_read_ok("/rc") ? 0 : 12;
}
static int is_mountpoint(const char *p) {
    struct stat a, b;
    return stat(p, &a) == 0 && stat("/", &b) == 0 && a.st_dev != b.st_dev;
}
static int mrmk_check(void) {
    errno = 0;
    if (mkdir("/home", 0755) != -1 || errno != EEXIST) { printf("  mkdir /home errno=%d\n", errno); return 1; }
    struct stat st;
    if (stat("/home/leandro", &st) == 0 && S_ISDIR(st.st_mode)) {
        errno = 0;
        if (mkdir("/home/leandro", 0755) != -1 || errno != EEXIST) { printf("  mkdir /home/leandro errno=%d\n", errno); return 2; }
    }
    return 0;
}
static int mrmk(int m) {
    if (!is_mountpoint("/home")) { printf("  SKIP /home not a mount point\n"); return 0; }
    if (m == 0) return mrmk_check();
    if (setgroups(0, NULL) || setresgid(1000, 1000, 1000) || setresuid(1000, 1000, 1000)) return 90;
    if (m == 1) return mrmk_check();
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS) != 0) return 91;
    wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "1000 1000 1"); wr("/proc/self/gid_map", "1000 1000 1");
    return mrmk_check();
}
/* bubblewrap --unshare-user flow: bind the nsfs file /proc/self/ns/user onto a tmpfs file
 * through /proc/self/fd/N after a pivot; open /proc files through a pre-pivot /proc fd. */
static int fr3_enter(int m) {
    if (m == 2) {
        if (setgroups(0, NULL) || setresgid(1000, 1000, 1000) || setresuid(1000, 1000, 1000)) return 90;
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS) != 0) return 91;
        wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "1000 1000 1"); wr("/proc/self/gid_map", "1000 1000 1");
    } else if (unshare(CLONE_NEWNS) != 0) return 91;
    mount_(NULL, "/", NULL, (1UL << 15) | MS_SLAVE_ | M_REC);
    return 0;
}
static int fr3_userns_bind(int m) {
    char base[64], p[128], q[128];
    int r = fr3_enter(m);
    if (r) return r;
    snprintf(base, sizeof base, "/tmp/fr3u%d", m);
    mkdir(base, 0755);
    if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) { printf("  tmpfs errno=%d\n", errno); return 2; }
    snprintf(p, sizeof p, "%s/oldroot", base); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/proc", base); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/newroot", base); mkdir(p, 0755);
    if (mountd_("tmpfs", p, "tmpfs", 6, "mode=0755") != 0) return 3;
    snprintf(q, sizeof q, "%s/run", p); mkdir(q, 0755);
    if (mountd_("tmpfs", q, "tmpfs", 6, "mode=0755") != 0) return 4;
    snprintf(q, sizeof q, "%s/run/.userns", p);
    int fd = open(q, O_WRONLY | O_CREAT, 0644); if (fd < 0) return 5; close(fd);
    if (m != 0) {
        if (mount_(base, base, NULL, M_BIND | M_REC) != 0) return 6;
        if (chdir(base) != 0) return 7;
        snprintf(p, sizeof p, "%s/oldroot", base);
        if (syscall(SYS_pivot_root, base, p) != 0) { printf("  pivot errno=%d\n", errno); return 8; }
        if (chdir("/") != 0) return 9;
        if (mount_("/oldroot/proc", "/proc", NULL, M_BIND | M_REC) != 0) { printf("  procbind errno=%d\n", errno); return 10; }
    }
    const char *src = m ? "/oldroot/proc/self/ns/user" : "/proc/self/ns/user";
    const char *dst = m ? "/newroot/run/.userns" : q;
    int sfd = open(src, O_PATH | O_CLOEXEC); if (sfd < 0) { printf("  open src errno=%d\n", errno); return 11; }
    int dfd = open(dst, O_PATH | O_NOFOLLOW | O_CLOEXEC); if (dfd < 0) { printf("  open dst errno=%d\n", errno); return 12; }
    char sp[64], dp[64];
    snprintf(sp, sizeof sp, "/proc/self/fd/%d", sfd); snprintf(dp, sizeof dp, "/proc/self/fd/%d", dfd);
    if (mount_(sp, dp, NULL, M_BIND | 0x8000UL /* MS_SILENT */) != 0) { printf("  bind nsfs errno=%d\n", errno); return 13; }
    struct stat a, b;
    if (stat(dst, &a) != 0 || stat(m ? "/proc/self/ns/user" : "/proc/self/ns/user", &b) != 0) { printf("  stat errno=%d\n", errno); return 14; }
    if (a.st_ino != b.st_ino) { printf("  ino %lu vs %lu\n", (unsigned long)a.st_ino, (unsigned long)b.st_ino); return 15; }
    return 0;
}
/* bubblewrap --disable-userns: after the pivot and the detach of the old root, /proc files are
 * opened for writing through the /proc fd taken before it, while the new /proc has ro covers. */
static int fr3_procfd_ro(int m) {
    char base[64], p[128];
    int r = fr3_enter(m);
    if (r) return r;
    int pfd = open("/proc", O_PATH | O_DIRECTORY | O_CLOEXEC); if (pfd < 0) return 1;
    snprintf(base, sizeof base, "/tmp/fr3p%d", m);
    mkdir(base, 0755);
    if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) return 2;
    snprintf(p, sizeof p, "%s/oldroot", base); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/proc", base); mkdir(p, 0755);
    if (mount_("/proc", p, NULL, M_BIND | M_REC) != 0) { printf("  procbind errno=%d\n", errno); return 3; }
    const char *cov[] = { "sys", "irq", "bus" };
    for (int i = 0; i < 3; i++) {
        snprintf(p, sizeof p, "%s/proc/%s", base, cov[i]);
        if (access(p, F_OK) != 0) continue;
        if (mount_(p, p, NULL, M_BIND | M_REC) != 0) { printf("  cover %s errno=%d\n", cov[i], errno); return 4; }
        if (mount_(NULL, p, NULL, M_BIND | 32UL | 1UL) != 0) { printf("  remount ro %s errno=%d\n", cov[i], errno); return 5; }
    }
    if (mount_(base, base, NULL, M_BIND | M_REC) != 0) return 6;
    if (chdir(base) != 0) return 7;
    snprintf(p, sizeof p, "%s/oldroot", base);
    if (syscall(SYS_pivot_root, base, p) != 0) { printf("  pivot errno=%d\n", errno); return 8; }
    if (chdir("/") != 0) return 9;
    if (umount_("/oldroot", M_DETACH) != 0) { printf("  detach errno=%d\n", errno); return 10; }
    int self = openat(pfd, "self", O_PATH);
    if (self < 0) { printf("  openat self errno=%d\n", errno); return 11; }
    if (m != 0) {
        int u = openat(self, "uid_map", O_WRONLY);
        if (u < 0) { printf("  uid_map errno=%d\n", errno); return 12; }
        close(u);
    }
    int s = openat(pfd, "sys/user/max_user_namespaces", O_WRONLY);
    if (s < 0 && (m == 0 || errno == EROFS)) { printf("  max_user_namespaces errno=%d\n", errno); return 13; }
    if (s >= 0) close(s);
    return 0;
}
/* bubblewrap --disable-userns: user.max_user_namespaces is per user namespace. As uid 1000 in a
 * fresh userns write "1" to it (EACCES before), the initial value stays, one nested userns is
 * allowed and a second one created from inside it fails with ENOSPC. */
static int fr3_rd_max(char *b, size_t n) {
    int f = open("/proc/sys/user/max_user_namespaces", O_RDONLY); if (f < 0) return -1;
    ssize_t k = read(f, b, n - 1); close(f); b[k > 0 ? k : 0] = 0; return (int)k;
}
static int fr3_maxns(int m) {
    char before[32], after[32];
    (void)m;
    if (fr3_rd_max(before, sizeof before) <= 0) return 1;
    pid_t c = fork();
    if (c == 0) {
        if (setgroups(0, NULL) || setresgid(1000, 1000, 1000) || setresuid(1000, 1000, 1000)) _exit(90);
        if (unshare(CLONE_NEWUSER) != 0) _exit(91);
        wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "1000 1000 1"); wr("/proc/self/gid_map", "1000 1000 1");
        int f = open("/proc/sys/user/max_user_namespaces", O_WRONLY);
        if (f < 0) { printf("  open max_user_namespaces errno=%d\n", errno); _exit(92); }
        if (write(f, "1", 1) != 1) { printf("  write errno=%d\n", errno); _exit(93); }
        close(f);
        if (unshare(CLONE_NEWUSER) != 0) { printf("  nested unshare errno=%d\n", errno); _exit(94); }
        wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "1000 1000 1"); wr("/proc/self/gid_map", "1000 1000 1");
        if (unshare(CLONE_NEWUSER) == 0) { printf("  second nested unshare succeeded\n"); _exit(95); }
        if (errno != ENOSPC) { printf("  second nested errno=%d\n", errno); _exit(96); }
        _exit(0);
    }
    int st = 0; waitpid(c, &st, 0);
    if (!(WIFEXITED(st) && WEXITSTATUS(st) == 0)) { printf("  child status=%d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1); return 2; }
    if (fr3_rd_max(after, sizeof after) <= 0 || strcmp(before, after) != 0) { printf("  initial value changed %s -> %s\n", before, after); return 3; }
    /* a sibling is unaffected: two nested levels are still allowed */
    c = fork();
    if (c == 0) {
        if (setgroups(0, NULL) || setresgid(1000, 1000, 1000) || setresuid(1000, 1000, 1000)) _exit(90);
        if (unshare(CLONE_NEWUSER) != 0) _exit(91);
        wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "1000 1000 1"); wr("/proc/self/gid_map", "1000 1000 1");
        if (unshare(CLONE_NEWUSER) != 0) _exit(92);
        wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "1000 1000 1"); wr("/proc/self/gid_map", "1000 1000 1");
        if (unshare(CLONE_NEWUSER) != 0) _exit(93);
        _exit(0);
    }
    st = 0; waitpid(c, &st, 0);
    if (!(WIFEXITED(st) && WEXITSTATUS(st) == 0)) { printf("  sibling status=%d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1); return 4; }
    return 0;
}
static void flatrun3_suite(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    report("bwrap_bind_nsfs_userns_file", nn_in_child(fr3_userns_bind, 0) & nn_in_child(fr3_userns_bind, 1) & nn_in_child(fr3_userns_bind, 2));
    report("bwrap_procfd_write_after_ro_cover", nn_in_child(fr3_procfd_ro, 0) & nn_in_child(fr3_procfd_ro, 2));
    report("userns_maxns_per_ns", nn_in_child(fr3_maxns, 0));
    report("synth_resolv_readlink_einval", nn_in_child(synth_readlink, 0));
    report("synth_resolv_bind_in_mntns", nn_in_child(synth_bind, 0) && nn_in_child(synth_bind, 1));
    report("mountroot_mkdir_eexist", nn_in_child(mrmk, 0) && nn_in_child(mrmk, 1) && nn_in_child(mrmk, 2));
}

/* bubblewrap --dev: a tmpfs with MS_NODEV, an empty regular file on it, /dev/null bound over the
 * file. The file bind is its own mount without nodev, so it must open; remounting that bind with
 * MS_NODEV must keep giving EACCES. */
static int fr4_devnull(int m) {
    char base[64], p[128];
    int r = fr3_enter(m);
    if (r) return r;
    snprintf(base, sizeof base, "/tmp/fr4d%d", m);
    mkdir(base, 0755);
    if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) { printf("  tmpfs errno=%d\n", errno); return 2; }
    snprintf(p, sizeof p, "%s/null", base);
    int fd = open(p, O_WRONLY | O_CREAT, 0666); if (fd < 0) return 3; close(fd);
    if (mount_("/dev/null", p, NULL, M_BIND | M_REC) != 0) { printf("  bind errno=%d\n", errno); return 4; }
    fd = open(p, O_WRONLY); if (fd < 0) { printf("  open wronly errno=%d\n", errno); return 5; }
    close(fd);
    fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0666); if (fd < 0) { printf("  open creat errno=%d\n", errno); return 6; }
    if (write(fd, "hi\n", 3) != 3) return 7;
    close(fd);
    if (mount_(NULL, p, NULL, 32UL | M_BIND | 2UL /* nosuid */) != 0) { printf("  remount nosuid errno=%d\n", errno); return 8; }
    fd = open(p, O_WRONLY); if (fd < 0) { printf("  open after nosuid errno=%d\n", errno); return 9; }
    close(fd);
    if (mount_(NULL, p, NULL, 32UL | M_BIND | 4UL /* nodev */) != 0) { printf("  remount nodev errno=%d\n", errno); return 10; }
    errno = 0; fd = open(p, O_WRONLY);
    if (fd >= 0 || errno != EACCES) { printf("  nodev bind open fd=%d errno=%d\n", fd, errno); return 11; }
    return 0;
}
/* the same after the pivot, as bwrap does it: bind /dev/null over the file through an O_PATH fd
 * of it, remount that bind nosuid through the fd, pivot, detach the old root, open /dev/null. */
static int fr4_devnull_pivot(int m) {
    char base[64], p[128], fp[64];
    int r = fr3_enter(m);
    if (r) return r;
    snprintf(base, sizeof base, "/tmp/fr4p%d", m);
    mkdir(base, 0755);
    if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) return 2;
    snprintf(p, sizeof p, "%s/oldroot", base); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/dev", base); mkdir(p, 0755);
    if (mountd_("tmpfs", p, "tmpfs", 6, "mode=0755") != 0) return 3;
    snprintf(p, sizeof p, "%s/dev/null", base);
    int fd = open(p, O_WRONLY | O_CREAT, 0666); if (fd < 0) return 4; close(fd);
    fd = open(p, O_PATH | O_CLOEXEC); if (fd < 0) return 5;
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    if (mount_("/dev/null", fp, NULL, M_BIND | M_REC) != 0) { printf("  bind errno=%d\n", errno); return 6; }
    close(fd);
    fd = open(p, O_PATH | O_CLOEXEC); if (fd < 0) return 7;
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    if (mount_(NULL, fp, NULL, 32UL | M_BIND | 2UL) != 0) { printf("  remount errno=%d\n", errno); return 8; }
    close(fd);
    if (mount_(base, base, NULL, M_BIND | M_REC) != 0) return 9;
    if (chdir(base) != 0) return 10;
    snprintf(p, sizeof p, "%s/oldroot", base);
    if (syscall(SYS_pivot_root, base, p) != 0) { printf("  pivot errno=%d\n", errno); return 11; }
    if (chdir("/") != 0) return 12;
    if (umount_("/oldroot", M_DETACH) != 0) return 13;
    fd = open("/dev/null", O_WRONLY); if (fd < 0) { printf("  open /dev/null errno=%d\n", errno); return 14; }
    close(fd);
    fd = open("/dev/null", O_WRONLY | O_CREAT | O_TRUNC, 0666); if (fd < 0) { printf("  creat /dev/null errno=%d\n", errno); return 15; }
    close(fd);
    return 0;
}
/* bubblewrap --ro-bind / / marks every mount of the old root nodev; --dev then binds
 * /oldroot/dev/null (nodev) over a file of a nodev tmpfs and remounts that bind with only nosuid:
 * clearing nodev on the new bind must make the node usable. */
static int fr4_devnull_clear(int m) {
    char base[64], p[128], q[128], fp[64];
    int r = fr3_enter(m);
    if (r) return r;
    snprintf(base, sizeof base, "/tmp/fr4c%d", m);
    mkdir(base, 0755);
    if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) return 2;
    snprintf(p, sizeof p, "%s/old", base);
    int fd = open(p, O_WRONLY | O_CREAT, 0666); if (fd < 0) return 3; close(fd);
    if (mount_("/dev/null", p, NULL, M_BIND | M_REC) != 0) return 4;
    if (mount_(NULL, p, NULL, 32UL | M_BIND | 4UL | 2UL) != 0) { printf("  remount old errno=%d\n", errno); return 5; }
    snprintf(q, sizeof q, "%s/new", base);
    fd = open(q, O_WRONLY | O_CREAT, 0666); if (fd < 0) return 6; close(fd);
    fd = open(q, O_PATH | O_CLOEXEC); if (fd < 0) return 7;
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    if (mount_(p, fp, NULL, M_BIND | M_REC) != 0) { printf("  bind errno=%d\n", errno); return 8; }
    close(fd);
    errno = 0; fd = open(q, O_WRONLY);
    if (fd >= 0 || errno != EACCES) { printf("  inherited nodev open fd=%d errno=%d\n", fd, errno); return 9; }
    fd = open(q, O_PATH | O_CLOEXEC); if (fd < 0) return 10;
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    if (mount_(NULL, fp, NULL, 32UL | M_BIND | 2UL) != 0) { printf("  remount new errno=%d\n", errno); return 11; }
    close(fd);
    fd = open(q, O_WRONLY); if (fd < 0) { printf("  open after clearing nodev errno=%d\n", errno); return 12; }
    close(fd);
    return 0;
}
/* bubblewrap --ro-bind / / --dev /dev: the rbind of / (every mount remounted ro,nosuid,nodev) has
 * a devtmpfs child at /dev; the --dev tmpfs covers it and its null file gets /dev/null bound on. */
static int fr4_devnull_rbind(int m) {
    char base[64], root[96], p[128], fp[64];
    int r = fr3_enter(m);
    if (r) return r;
    snprintf(base, sizeof base, "/tmp/fr4r%d", m);
    mkdir(base, 0755);
    if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) return 2;
    snprintf(root, sizeof root, "%s/newroot", base); mkdir(root, 0755);
    snprintf(p, sizeof p, "%s/oldroot", base); mkdir(p, 0755);
    if (mount_("/", root, NULL, M_BIND | M_REC) != 0) { printf("  rbind errno=%d\n", errno); return 3; }
    if (mount_(NULL, root, NULL, 32UL | M_BIND | M_REC | 1UL | 2UL | 4UL) != 0) { printf("  remount rec errno=%d\n", errno); return 4; }
    snprintf(p, sizeof p, "%s/dev", root);
    if (mountd_("tmpfs", p, "tmpfs", 6, "mode=0755") != 0) { printf("  dev tmpfs errno=%d\n", errno); return 5; }
    snprintf(p, sizeof p, "%s/dev/null", root);
    int fd = open(p, O_WRONLY | O_CREAT, 0666); if (fd < 0) { printf("  creat errno=%d\n", errno); return 6; } close(fd);
    fd = open(p, O_PATH | O_CLOEXEC); if (fd < 0) return 7;
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    if (mount_("/dev/null", fp, NULL, M_BIND | M_REC) != 0) { printf("  bind errno=%d\n", errno); return 8; }
    close(fd);
    fd = open(p, O_PATH | O_CLOEXEC); if (fd < 0) return 9;
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    if (mount_(NULL, fp, NULL, 32UL | M_BIND | 2UL) != 0) { printf("  remount errno=%d\n", errno); return 10; }
    close(fd);
    if (mount_(base, base, NULL, M_BIND | M_REC) != 0) return 12;
    if (chdir(base) != 0) return 13;
    snprintf(p, sizeof p, "%s/oldroot", base);
    if (syscall(SYS_pivot_root, base, p) != 0) { printf("  pivot errno=%d\n", errno); return 14; }
    if (chdir("/") != 0) return 15;
    if (umount_("/oldroot", M_DETACH) != 0) return 16;
    if (chdir("/newroot") != 0 || chroot("/newroot") != 0 || chdir("/") != 0) { printf("  chroot errno=%d\n", errno); return 17; }
    fd = open("/dev/null", O_WRONLY); if (fd < 0) { printf("  open errno=%d\n", errno); return 11; }
    close(fd);
    return 0;
}
/* getxattr/listxattr of the generated /etc files: they exist, so ENODATA and an empty list. */
static int fr4_synth_xattr(int m) {
    (void)m;
    const char *p[] = { "/etc/resolv.conf", "/etc/mtab" };
    struct stat st; char b[64];
    for (int i = 0; i < 2; i++) {
        if (stat(p[i], &st) != 0) { printf("  stat %s errno=%d\n", p[i], errno); return 1; }
        errno = 0;
        if (getxattr(p[i], "user.x", b, sizeof b) != -1 || errno != ENODATA) { printf("  getxattr %s errno=%d\n", p[i], errno); return 2; }
        errno = 0;
        if (lgetxattr(p[i], "user.x", b, sizeof b) != -1 || errno != ENODATA) { printf("  lgetxattr %s errno=%d\n", p[i], errno); return 3; }
        errno = 0;
        ssize_t n = listxattr(p[i], b, sizeof b);
        if (n != 0) { printf("  listxattr %s n=%zd errno=%d\n", p[i], n, errno); return 4; }
        errno = 0;
        n = llistxattr(p[i], b, sizeof b);
        if (n != 0) { printf("  llistxattr %s n=%zd errno=%d\n", p[i], n, errno); return 5; }
    }
    return 0;
}
/* Attributes by a path through /proc/self/fd/N of a directory, itself (`/.`, `/`) and a file in it, as fuse-overlayfs asks. */
static int fr4_fd_xattr(int m) {
    static const char *const base[] = { "/var/tmp", "/tmp" };
    static const char *const tail[] = { "/.", "/", "/f", "/./f" };
    (void)m;
    for (int i = 0; i < 2; i++) {
        char d[64], p[96], b[16]; int r = 0;
        snprintf(d, sizeof d, "%s/fdx.%d", base[i], (int)getpid());
        snprintf(p, sizeof p, "%s/f", d);
        if (mkdir(d, 0755) != 0) return 1;
        int f = open(p, O_CREAT | O_WRONLY, 0644), fd = open(d, O_RDONLY | O_DIRECTORY);
        if (f < 0 || fd < 0 || setxattr(d, "user.a", "1", 1, 0) != 0 || fsetxattr(f, "user.a", "1", 1, 0) != 0) r = 2;
        for (int k = 0; !r && k < 4; k++) {
            snprintf(p, sizeof p, "/proc/self/fd/%d%s", fd, tail[k]);
            errno = 0;
            if (lgetxattr(p, "user.x", b, sizeof b) != -1 || errno != ENODATA) r = 3;
            else if (lgetxattr(p, "user.a", b, sizeof b) != 1 || b[0] != '1') r = 4;
            else if (getxattr(p, "user.a", b, sizeof b) != 1) r = 5;
            else if (llistxattr(p, b, sizeof b) != 7) r = 6;
            else if (lsetxattr(p, "user.b", "2", 1, 0) != 0 || lremovexattr(p, "user.b") != 0) r = 7;
            if (r) printf("  %s step %d errno=%d\n", p, r, errno);
        }
        /* A file is no directory. */
        snprintf(p, sizeof p, "/proc/self/fd/%d/.", f);
        if (!r && (lgetxattr(p, "user.a", b, sizeof b) != -1 || errno != ENOTDIR)) { printf("  file/. errno=%d\n", errno); r = 8; }
        if (f >= 0) close(f);
        if (fd >= 0) close(fd);
        snprintf(p, sizeof p, "%s/f", d); unlink(p); rmdir(d);
        if (r) return 10 * i + r;
    }
    return 0;
}
static void flatrun4_suite(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    report("bwrap_dev_null_bind_opens_in_nodev_tmpfs", nn_in_child(fr4_devnull, 0) & nn_in_child(fr4_devnull, 2));
    report("bwrap_dev_null_pivot_opens", nn_in_child(fr4_devnull_pivot, 0) & nn_in_child(fr4_devnull_pivot, 2));
    report("bwrap_dev_null_clear_nodev", nn_in_child(fr4_devnull_clear, 0) & nn_in_child(fr4_devnull_clear, 2));
    report("bwrap_dev_null_rbind_root", nn_in_child(fr4_devnull_rbind, 0) & nn_in_child(fr4_devnull_rbind, 2));
    report("synth_etc_xattr_enodata", nn_in_child(fr4_synth_xattr, 0));
    report("proc_fd_dir_xattr", nn_in_child(fr4_fd_xattr, 0));
}

/* A file bind mount onto a regular file living on a tmpfs must stay visible (bwrap --ro-bind). */
#define FB_FAIL(code, name) do { printf("  fb m=%d step=%s errno=%d mode=%o size=%lld\n", m, name, errno, (unsigned)fb_st.st_mode, (long long)fb_st.st_size); return code; } while (0)
static struct stat fb_st;
static int fb_check(int m, const char *f, const char *want, const char *tag) {
    struct stat a, h; char buf[16] = {0}, hb[16] = {0};
    memset(&fb_st, 0, sizeof fb_st);
    if (stat(f, &a) != 0) { char n[48]; snprintf(n, sizeof n, "%s:stat", tag); FB_FAIL(20, n); }
    fb_st = a;
    if (!S_ISREG(a.st_mode)) { char n[48]; snprintf(n, sizeof n, "%s:notreg", tag); FB_FAIL(21, n); }
    if (lstat(f, &h) != 0) { char n[48]; snprintf(n, sizeof n, "%s:lstat", tag); FB_FAIL(22, n); }
    if (want == NULL) {
        if (stat("/etc/hostname", &h) != 0 || a.st_size != h.st_size) { char n[48]; snprintf(n, sizeof n, "%s:size", tag); FB_FAIL(23, n); }
        int hf = open("/etc/hostname", O_RDONLY); if (hf >= 0) { read(hf, hb, 8); close(hf); }
    } else {
        if (a.st_size != (off_t)strlen(want)) { char n[48]; snprintf(n, sizeof n, "%s:size", tag); FB_FAIL(23, n); }
        strncpy(hb, want, 8);
    }
    int fd = open(f, O_RDONLY);
    if (fd < 0) { char n[48]; snprintf(n, sizeof n, "%s:open", tag); FB_FAIL(24, n); }
    ssize_t n = read(fd, buf, 8); close(fd);
    if (n < 0) { char nm[48]; snprintf(nm, sizeof nm, "%s:read", tag); FB_FAIL(25, nm); }
    if (strncmp(buf, hb, 6) != 0) { char nm[48]; snprintf(nm, sizeof nm, "%s:content", tag); FB_FAIL(26, nm); }
    return 0;
}
static int fb_case(int m) {
    char base[96], x[128], fp[64], src[64];
    int r = fr3_enter(m & 2);
    if (r) return r;
    int disk = m & 1, pivot = m & 4, stack = m & 8, fd;
    memset(&fb_st, 0, sizeof fb_st);
    char b0[64] = "", nr[96] = "";
    if (pivot) {
        snprintf(b0, sizeof b0, "/tmp/fbp%d", m); mkdir(b0, 0755);
        if (mountd_("tmpfs", b0, "tmpfs", 6, "mode=0755") != 0) FB_FAIL(2, "tmpfs-base0");
        snprintf(x, sizeof x, "%s/oldroot", b0); mkdir(x, 0755);
        snprintf(nr, sizeof nr, "%s/newroot", b0); mkdir(nr, 0755);
        if (mount_("/", nr, NULL, M_BIND | M_REC) != 0) FB_FAIL(3, "rbind-root");
        snprintf(base, sizeof base, "%s/tmp", nr);
        if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) FB_FAIL(4, "tmpfs-newroot-tmp");
    } else if (disk) {
        if (m & 2) { snprintf(base, sizeof base, "/root/fbd%d", (int)getpid()); }
        else snprintf(base, sizeof base, "/root/fbd%d", (int)getpid());
        if (mkdir(base, 0755) != 0) { if (m & 2) return 0; FB_FAIL(5, "mkdir-disk"); }
    } else {
        snprintf(base, sizeof base, "/tmp/fbt%d", m); mkdir(base, 0755);
        if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) FB_FAIL(6, "tmpfs-base");
    }
    snprintf(x, sizeof x, "%s/x", base);
    fd = open(x, O_WRONLY | O_CREAT | O_TRUNC, 0644); if (fd < 0) FB_FAIL(7, "creat");
    write(fd, "orig\n", 5); close(fd);
    if (stat(x, &fb_st) != 0 || !S_ISREG(fb_st.st_mode) || fb_st.st_size != 5) FB_FAIL(8, "orig-stat");
    if (mount_("/etc/hostname", x, NULL, M_BIND) != 0) FB_FAIL(9, "bind");
    if ((r = fb_check(m, x, NULL, "after-bind"))) return r;
    fd = open(x, O_PATH | O_CLOEXEC); if (fd < 0) FB_FAIL(10, "open-opath");
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    if (mount_(NULL, fp, NULL, 32UL | M_BIND | 1UL) != 0) FB_FAIL(11, "ro-remount");
    close(fd);
    if ((r = fb_check(m, x, NULL, "after-ro"))) return r;
    fd = open(x, O_WRONLY);
    if (fd >= 0 || errno != EROFS) { if (fd >= 0) close(fd); FB_FAIL(12, "wronly-erofs"); }
    if (stack) {
        snprintf(src, sizeof src, "/tmp/fbsrc%d", m);
        fd = open(src, O_WRONLY | O_CREAT | O_TRUNC, 0644); if (fd < 0) FB_FAIL(13, "src-creat");
        write(fd, "second\n", 7); close(fd);
        if (mount_(src, x, NULL, M_BIND) != 0) FB_FAIL(14, "bind2");
        if ((r = fb_check(m, x, "second\n", "after-bind2"))) return r;
        unlink(src);
        if ((r = fb_check(m, x, "second\n", "after-unlink"))) return r;
    }
    if (pivot) {
        if (mount_(b0, b0, NULL, M_BIND | M_REC) != 0) FB_FAIL(15, "selfbind");
        if (chdir(b0) != 0) FB_FAIL(16, "chdir");
        snprintf(x, sizeof x, "%s/oldroot", b0);
        if (syscall(SYS_pivot_root, b0, x) != 0) FB_FAIL(17, "pivot_root");
        if (chdir("/") != 0) FB_FAIL(18, "chdir-/");
        if (umount_("/oldroot", M_DETACH) != 0) FB_FAIL(19, "umount-oldroot");
        if (chroot("/newroot") != 0) FB_FAIL(27, "chroot");
        if (chdir("/") != 0) FB_FAIL(18, "chdir-/2");
        if ((r = fb_check(m, "/tmp/x", stack ? "second\n" : NULL, "after-pivot"))) return r;
    }
    return 0;
}
#define FBB(code, name) do { printf("  fbb m=%d step=%s errno=%d\n", m, name, errno); return code; } while (0)
static int fb_bwrap(int m) {
    char base[64], fp[64], lk[128]; struct stat st, hs; int fd; ssize_t n;
    int r = fr3_enter(m & 2);
    if (r) return r;
    int data = m & 1;
    off_t want = 5; char wb[16] = "data\n";
    if (!data) {
        if (stat("/etc/hostname", &hs) != 0) FBB(30, "stat-hostname");
        want = hs.st_size;
        fd = open("/etc/hostname", O_RDONLY); memset(wb, 0, sizeof wb);
        if (fd >= 0) { read(fd, wb, 8); close(fd); }
    }
    snprintf(base, sizeof base, "/tmp/fbb%d", m); mkdir(base, 0755);
    if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) FBB(2, "tmpfs-base");
    if (chdir(base) != 0) FBB(3, "chdir-base");
    if (mkdir("newroot", 0755) != 0) FBB(4, "mkdir-newroot");
    if (mkdir("oldroot", 0755) != 0) FBB(5, "mkdir-oldroot");
    if (syscall(SYS_pivot_root, base, "oldroot") != 0) FBB(6, "pivot1");
    if (chdir("/") != 0) FBB(7, "chdir-/");
    mkdir("/proc", 0755);
    if (mount_("proc", "/proc", "proc", 0) != 0) FBB(31, "mount-proc");
    if (mount_("/oldroot/", "/newroot", NULL, M_BIND | M_REC) != 0) FBB(8, "rbind-newroot");
    fd = open("/newroot", O_PATH | O_CLOEXEC); if (fd < 0) FBB(9, "open-newroot");
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    n = readlink(fp, lk, sizeof lk - 1); if (n >= 0) lk[n] = 0; else lk[0] = 0;
    printf("  fbb m=%d readlink newroot=%s\n", m, lk);
    /* bwrap 0.12 remounts by the readlink path (resolved_dest), with these exact flags (strace of real bwrap) */
    if (mount_(NULL, lk, NULL, 2134055UL) != 0) FBB(10, "ro-remount-newroot");
    close(fd);
    /* bwrap mounts onto an O_PATH fd of the destination: openat_in_root("/newroot", "tmp"), then /proc/self/fd/N */
    fd = open("/newroot/tmp", O_PATH | O_CLOEXEC); if (fd < 0) FBB(32, "open-opath-tmp");
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    if (mountd_("tmpfs", fp, "tmpfs", 6, "mode=0755") != 0) FBB(11, "tmpfs-newroot-tmp");
    close(fd);
    const char *src = "/oldroot/etc/hostname";
    if (data) {
        fd = open("/bindfile", O_RDWR | O_CREAT | O_EXCL, 0600); if (fd < 0) FBB(12, "bindfile-creat");
        write(fd, "data\n", 5); close(fd); src = "/bindfile";
    }
    fd = open("/newroot/tmp/x", O_WRONLY | O_CREAT | O_NOCTTY, 0444); if (fd < 0) FBB(13, "ensure-file");
    close(fd);
    fd = open("/newroot/tmp/x", O_PATH | O_CLOEXEC); if (fd < 0) FBB(15, "open-opath-x");
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    if (mount_(src, fp, NULL, M_BIND | M_REC) != 0) FBB(14, "bind-file");
    n = readlink(fp, lk, sizeof lk - 1); if (n >= 0) lk[n] = 0; else lk[0] = 0;
    printf("  fbb m=%d readlink x=%s\n", m, lk);
    /* Linux names the fd "/newroot/tmp/x" (a covered file keeps its name); here readlink gives "/" (TODO),
     * which would remount the root instead, so remount the bound file by its real name */
    if (mount_(NULL, "/newroot/tmp/x", NULL, 2134055UL) != 0) FBB(16, "ro-remount-x");
    close(fd);
    if (data) unlink("/bindfile");
    if (stat("/newroot/tmp/x", &st) != 0) FBB(17, "pre-final");
    if (umount_("/oldroot", M_DETACH) != 0) FBB(18, "umount-oldroot");
    if (chdir("/newroot") != 0) FBB(19, "chdir-newroot");
    if (syscall(SYS_pivot_root, ".", ".") != 0) FBB(20, "pivot2");
    if (umount_(".", M_DETACH) != 0) FBB(21, "umount-dot");
    if (chdir("/") != 0) FBB(22, "chdir-/2");
    if (stat("/tmp/x", &st) != 0) FBB(23, "final-stat");
    if (!S_ISREG(st.st_mode) || st.st_size != want) { printf("  fbb m=%d final mode=%o size=%lld want=%lld\n", m, (unsigned)st.st_mode, (long long)st.st_size, (long long)want); return 24; }
    char buf[16] = {0};
    fd = open("/tmp/x", O_RDONLY); if (fd < 0) FBB(25, "final-open");
    n = read(fd, buf, 8); close(fd);
    if (n < 0) FBB(26, "final-read");
    if (strncmp(buf, wb, 5) != 0) { printf("  fbb m=%d final content mismatch\n", m); return 27; }
    DIR *d = opendir("/tmp"); if (!d) FBB(28, "opendir");
    struct dirent *e; int found = 0; char names[256] = "";
    while ((e = readdir(d))) { if (!strcmp(e->d_name, "x")) found = 1; strncat(names, e->d_name, sizeof names - strlen(names) - 2); strcat(names, " "); }
    closedir(d);
    if (!found) { printf("  fbb m=%d x not listed: %s\n", m, names); return 29; }
    return 0;
}
/* bwrap 0.12 exactly: two file binds onto the same dest, each remounted ro by the readlink of its O_PATH fd. */
static int fb_bwrap_exact(int m) {
    char base[64], fp[64], lk[128]; struct stat st; int fd; ssize_t n;
    int r = fr3_enter(m & 2);
    if (r) return r;
    int data = m & 1;
    snprintf(base, sizeof base, "/tmp/fbe%d", m); mkdir(base, 0755);
    if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) FBB(2, "tmpfs-base");
    if (chdir(base) != 0) FBB(3, "chdir-base");
    if (mkdir("newroot", 0755) != 0) FBB(4, "mkdir-newroot");
    if (mkdir("oldroot", 0755) != 0) FBB(5, "mkdir-oldroot");
    if (syscall(SYS_pivot_root, base, "oldroot") != 0) FBB(6, "pivot1");
    if (chdir("/") != 0) FBB(7, "chdir-/");
    mkdir("/proc", 0755);
    if (mount_("proc", "/proc", "proc", 0) != 0) FBB(31, "mount-proc");
    if (mount_("/oldroot/", "/newroot", NULL, M_BIND | M_REC) != 0) FBB(8, "rbind-newroot");
    fd = open("/newroot", O_PATH | O_CLOEXEC); if (fd < 0) FBB(9, "open-newroot");
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    n = readlink(fp, lk, sizeof lk - 1); if (n >= 0) lk[n] = 0; else lk[0] = 0;
    if (mount_(NULL, lk, NULL, 2134055UL) != 0) FBB(10, "ro-remount-newroot");
    close(fd);
    fd = open("/newroot/tmp", O_PATH | O_CLOEXEC); if (fd < 0) FBB(32, "open-opath-tmp");
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    if (mountd_("tmpfs", fp, "tmpfs", 6, "mode=0755") != 0) FBB(11, "tmpfs-newroot-tmp");
    close(fd);
    for (int pass = 0; pass < 2; pass++) {
        const char *src = "/oldroot/etc/hostname";
        if (pass == 1) {
            fd = open("/bindfile2", O_RDWR | O_CREAT | O_EXCL, 0600); if (fd < 0) FBB(40, "bindfile2-creat");
            write(fd, "second\n", 7); close(fd); src = "/bindfile2";
        }
        /* ensure_file: stat, creat only when missing */
        if (stat("/newroot/tmp/x", &st) != 0) {
            if (pass == 1) FBB(41, "ensure-file-stat-second");
            fd = open("/newroot/tmp/x", O_WRONLY | O_CREAT | O_NOCTTY, 0444); if (fd < 0) FBB(13, "ensure-file-creat");
            close(fd);
        } else if (!S_ISREG(st.st_mode)) { printf("  fbe m=%d pass=%d stat mode=%o\n", m, pass, (unsigned)st.st_mode); return 42; }
        fd = open("/newroot/tmp/x", O_PATH | O_CLOEXEC); if (fd < 0) FBB(15, "open-opath-x");
        snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
        if (mount_(src, fp, NULL, M_BIND | M_REC) != 0) FBB(14, "bind-file");
        n = readlink(fp, lk, sizeof lk - 1); if (n >= 0) lk[n] = 0; else lk[0] = 0;
        if (strcmp(lk, "/newroot/tmp/x") != 0) { printf("  fbe m=%d pass=%d readlink x=%s\n", m, pass, lk); return 43; }
        if (mount_(NULL, lk, NULL, 2134055UL) != 0) FBB(16, "ro-remount-x");
        close(fd);
        if (pass == 1 && data) unlink("/bindfile2");
    }
    errno = 0; fd = open("/newroot/tmp/x", O_WRONLY);
    if (fd >= 0 || errno != EROFS) { printf("  fbe m=%d write open fd=%d errno=%d\n", m, fd, errno); return 44; }
    if (umount_("/oldroot", M_DETACH) != 0) FBB(18, "umount-oldroot");
    if (chdir("/newroot") != 0) FBB(19, "chdir-newroot");
    if (syscall(SYS_pivot_root, ".", ".") != 0) FBB(20, "pivot2");
    if (umount_(".", M_DETACH) != 0) FBB(21, "umount-dot");
    if (chdir("/") != 0) FBB(22, "chdir-/2");
    if (stat("/tmp/x", &st) != 0) FBB(23, "final-stat");
    if (!S_ISREG(st.st_mode)) { printf("  fbe m=%d final mode=%o\n", m, (unsigned)st.st_mode); return 24; }
    char buf[16] = {0};
    fd = open("/tmp/x", O_RDONLY); if (fd < 0) FBB(25, "final-open");
    n = read(fd, buf, 15); close(fd);
    if (n != 7 || strncmp(buf, "second\n", 7) != 0) { printf("  fbe m=%d final content n=%zd '%s'\n", m, n, buf); return 27; }
    return 0;
}
/* Linux accepts a bind remount through /proc/self/fd/N of an O_PATH fd (mount follows the magic
 * link). m: bit 0 = the target is the rbind of "/oldroot/" on /newroot, else a plain tmpfs mount. */
static int fb_fdremount(int m) {
    char base[64], fp[64]; int fd, r = 0;
    int e = fr3_enter(0);
    if (e) return e;
    snprintf(base, sizeof base, "/tmp/fbr%d", m); mkdir(base, 0755);
    if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) return 2;
    if (chdir(base) != 0) return 3;
    mkdir("newroot", 0755); mkdir("oldroot", 0755);
    if (syscall(SYS_pivot_root, base, "oldroot") != 0) return 6;
    if (chdir("/") != 0) return 7;
    mkdir("/proc", 0755);
    if (mount_("proc", "/proc", "proc", 0) != 0) return 31;
    const char *tgt = "/newroot";
    if (m & 1) { if (mount_("/oldroot/", "/newroot", NULL, M_BIND | M_REC) != 0) return 8; }
    else if (mountd_("tmpfs", "/newroot", "tmpfs", 6, "mode=0755") != 0) return 8;
    fd = open(tgt, O_PATH | O_CLOEXEC); if (fd < 0) return 9;
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    errno = 0; int a = mount_(NULL, fp, NULL, 2134055UL); int ea = errno;
    close(fd);
    errno = 0; int b = mount_(NULL, tgt, NULL, 2134055UL | 0); int eb = errno;
    printf("  fbr m=%d remount via fd rc=%d errno=%d, by path rc=%d errno=%d\n", m, a, ea, b, eb);
    if (a != 0) r |= 40;
    if (b != 0) r |= 80;
    return r;
}
/* bwrap openat_in_root: after rbind of "/oldroot/" onto /newroot, a dirfd opened on
 * /newroot must name its base through /newroot, so mounts via the child fd land there. */
#define FBT(code, step) do { printf("  fbt m=%d step=%s errno=%d\n", m, step, errno); return code; } while (0)
static int fb_twin(int m) {
    char base[64], p[96], nr[96], od[96], lk[128], fp[96]; int fd, root_fd; ssize_t n;
    int r = fr3_enter(m & 2);
    if (r) return r;
    snprintf(base, sizeof base, "/tmp/fbtw-%d", (int)getpid()); mkdir(base, 0755);
    if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) FBT(2, "tmpfs-base");
    snprintf(nr, sizeof nr, "%s/newroot", base); snprintf(od, sizeof od, "%s/oldroot", base);
    if (mkdir(nr, 0755) != 0) FBT(4, "mkdir-newroot");
    if (mkdir(od, 0755) != 0) FBT(5, "mkdir-oldroot");
    if (mount_(nr, nr, NULL, M_BIND | M_REC) != 0) FBT(3, "bind-newroot");
    if (chdir(base) != 0) FBT(6, "chdir-base");
    if (syscall(SYS_pivot_root, base, "oldroot") != 0) FBT(7, "pivot1");
    if (chdir("/") != 0) FBT(8, "chdir-/");
    if (mount_("/oldroot/", "/newroot", NULL, M_BIND | M_REC) != 0) FBT(9, "rbind");
    root_fd = open("/newroot", O_PATH | O_CLOEXEC); if (root_fd < 0) FBT(10, "open-root");
    if (m & 1) {
        struct { unsigned long long flags, mode, resolve; } how = { O_PATH | O_NOFOLLOW | O_CLOEXEC, 0, 0x10 };
        fd = (int)syscall(SYS_openat2, root_fd, "tmp", &how, 24);
    } else fd = openat(root_fd, "tmp", O_PATH | O_NOFOLLOW | O_CLOEXEC);
    if (fd < 0) FBT(11, "openat");
    snprintf(p, sizeof p, "/oldroot/proc/self/fd/%d", fd);
    n = readlink(p, lk, sizeof lk - 1); if (n >= 0) lk[n] = 0; else lk[0] = 0;
    if (strcmp(lk, "/newroot/tmp") != 0) { printf("  fbt m=%d step=readlink got=%s\n", m, lk); return 12; }
    snprintf(fp, sizeof fp, "/oldroot/proc/self/fd/%d", fd);
    if (mount("tmpfs", fp, "tmpfs", MS_NOSUID | MS_NODEV, NULL) != 0) FBT(13, "mount-tmpfs");
    if (access("/newroot/tmp/.fbtw-marker", F_OK) == 0) { printf("  fbt m=%d step=tmpfs-landed-oldroot\n", m); return 14; }
    if (errno != ENOENT) FBT(15, "access-newroot");
    if (mount("oldroot", "oldroot", NULL, MS_REC | MS_PRIVATE, NULL) != 0) FBT(16, "oldroot-private");
    if (umount2("oldroot", MNT_DETACH) != 0) FBT(17, "umount-oldroot");
    if (chdir("/newroot") != 0) FBT(18, "chdir-newroot");
    if (syscall(SYS_pivot_root, ".", ".") != 0) FBT(19, "pivot2");
    if (umount2(".", MNT_DETACH) != 0) FBT(20, "umount-dot");
    if (chdir("/") != 0) FBT(21, "chdir-/2");
    if (access("/tmp/.fbtw-marker", F_OK) == 0 || errno != ENOENT) FBT(22, "marker-visible");
    return 0;
}
static int fb_twin_run(void) {
    int f = open("/tmp/.fbtw-marker", O_CREAT | O_WRONLY, 0644); if (f >= 0) close(f);
    chmod("/tmp", 01777);
    int ok = nn_in_child(fb_twin, 0) & nn_in_child(fb_twin, 1) & nn_in_child(fb_twin, 2) & nn_in_child(fb_twin, 3);
    unlink("/tmp/.fbtw-marker");
    return ok;
}
/* bwrap ensure_node_at on a second file bind of the same dest: after the first bind is remounted
 * read-only, openat(parent_fd, "x", O_WRONLY|O_CREAT|O_EXCL) must fail EEXIST (Linux checks the
 * name before any read-only mount check); without O_EXCL it is EROFS. m bit 1 = uid 1000,
 * bit 0 = parent_fd via openat2(RESOLVE_IN_ROOT) like bwrap's safe_openat. */
#define FXE(code, step) do { printf("  fxe m=%d step=%s errno=%d\n", m, step, errno); return code; } while (0)
static int fb_excl_ro(int m) {
    char base[64], p[96], fp[96], lk[128], buf[64]; int fd, pfd; ssize_t n; struct stat st;
    int r = fr3_enter(m & 2);
    if (r) return r;
    snprintf(base, sizeof base, "/tmp/fxe-%d", (int)getpid()); mkdir(base, 0755);
    if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) FXE(2, "tmpfs-base");
    snprintf(p, sizeof p, "%s/x", base);
    fd = open(p, O_WRONLY | O_CREAT | O_EXCL, 0444); if (fd < 0) FXE(3, "creat-x");
    close(fd);
    fd = open(p, O_PATH | O_CLOEXEC); if (fd < 0) FXE(4, "open-opath-x");
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    if (mount_("/etc/hostname", fp, NULL, M_BIND | M_REC) != 0) FXE(5, "bind-file");
    n = readlink(fp, lk, sizeof lk - 1); if (n >= 0) lk[n] = 0; else lk[0] = 0;
    if (mount_(NULL, lk, NULL, 2134055UL) != 0) FXE(6, "ro-remount-x");
    close(fd);
    int root_fd = open(base, O_PATH | O_NOCTTY | O_CLOEXEC); if (root_fd < 0) FXE(7, "open-base");
    if (m & 1) {
        struct { unsigned long long flags, mode, resolve; } how = { O_PATH | O_NOFOLLOW | O_CLOEXEC, 0, 0x10 };
        pfd = (int)syscall(SYS_openat2, root_fd, ".", &how, 24);
    } else pfd = openat(root_fd, ".", O_PATH | O_NOFOLLOW | O_CLOEXEC);
    if (pfd < 0) FXE(8, "parent-fd");
    errno = 0; fd = openat(pfd, "x", O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_NOCTTY | O_CLOEXEC, 0444);
    if (fd >= 0 || errno != EEXIST) FXE(10, "openat-excl-not-EEXIST");
    errno = 0; fd = open(p, O_WRONLY | O_CREAT | O_EXCL, 0444);
    if (fd >= 0 || errno != EEXIST) FXE(11, "open-excl-not-EEXIST");
    errno = 0; fd = open(p, O_WRONLY | O_CREAT, 0444);
    if (fd >= 0 || errno != EROFS) FXE(12, "open-creat-not-EROFS");
    fd = openat(pfd, "x", O_PATH | O_NOFOLLOW | O_CLOEXEC); if (fd < 0) FXE(13, "openat-opath");
    close(fd);
    fd = open(p, O_RDONLY); if (fd < 0) FXE(14, "open-rd");
    n = read(fd, buf, sizeof buf - 1); close(fd);
    if (stat("/etc/hostname", &st) != 0 || n != st.st_size || n <= 0) FXE(15, "content");
    return 0;
}
#define BPN(code, name) do { printf("  bp m=%d step=%s errno=%d\n", m, name, errno); return code; } while (0)
/* bindpin: unlinking the SOURCE of a file bind must not break the bind (Linux pins the
 * inode): the target keeps the old bytes, reports nlink 0, and no stale name is left once
 * the bind is unmounted. m: 0 = /tmp tmpfs, 1 = f2fs root, 2 = a mounted tmpfs (bwrap
 * --tmpfs base), bit 4 = the source is unlinked before the ro remount, bit 8 = data bind
 * made like bwrap --ro-bind-data (bind, remount ro through an O_PATH fd, unlink). */
static int bpin_find_orphan(const char *dir) {
    DIR *d = opendir(dir); if (!d) return -1;
    struct dirent *e; int n = 0;
    while ((e = readdir(d))) if (strstr(e->d_name, "orphan")) n++;
    closedir(d);
    return n;
}
static int bpin_case(int m) {
    char dir[96], src[128], dst[128], fp[64]; struct stat st; char buf[16] = {0}; int fd;
    int r = fr3_enter(0);
    if (r) return r;
    int kind = m & 3;
    if (kind == 0) snprintf(dir, sizeof dir, "/tmp/bpt%d", m);
    else if (kind == 1) snprintf(dir, sizeof dir, "/root/bpd%d", (int)getpid());
    else { snprintf(dir, sizeof dir, "/tmp/bps%d", m); mkdir(dir, 0755);
           if (mountd_("tmpfs", dir, "tmpfs", 6, "mode=0755") != 0) BPN(2, "tmpfs-base"); }
    mkdir(dir, 0755);
    snprintf(src, sizeof src, "%s/src", dir);
    snprintf(dst, sizeof dst, "/tmp/bpdst%d", m);
    fd = open(dst, O_WRONLY | O_CREAT | O_TRUNC, 0644); if (fd < 0) BPN(3, "dst-creat");
    close(fd);
    fd = open(src, O_WRONLY | O_CREAT | O_TRUNC, 0600); if (fd < 0) BPN(4, "src-creat");
    write(fd, "pinned\n", 7); close(fd);
    if (mount_(src, dst, NULL, M_BIND) != 0) BPN(5, "bind");
    if (m & 8) {
        fd = open(dst, O_PATH | O_CLOEXEC); if (fd < 0) BPN(6, "open-opath");
        snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
        if (mount_(NULL, fp, NULL, 32UL | M_BIND | 1UL) != 0) BPN(7, "ro-remount");
        close(fd);
    }
    if (unlink(src) != 0) BPN(8, "unlink-src");
    if (stat(src, &st) == 0) BPN(9, "src-still-named");
    if (stat(dst, &st) != 0) BPN(10, "stat-dst");
    if (!S_ISREG(st.st_mode) || st.st_size != 7) { printf("  bp m=%d mode=%o size=%lld\n", m, (unsigned)st.st_mode, (long long)st.st_size); return 11; }
    if (st.st_nlink != 0) { printf("  bp m=%d nlink=%d want 0\n", m, (int)st.st_nlink); return 12; }
    fd = open(dst, O_RDONLY); if (fd < 0) BPN(13, "open-dst");
    ssize_t n = read(fd, buf, 8); close(fd);
    if (n != 7 || strncmp(buf, "pinned\n", 7) != 0) BPN(14, "read-dst");
    if (m & 8) { fd = open(dst, O_WRONLY); if (fd >= 0 || errno != EROFS) BPN(15, "wronly-erofs"); }
    if (umount_(dst, 0) != 0) BPN(16, "umount-dst");
    /* the hidden name is deleted lazily (next vfs op after the unmount) */
    stat(dst, &st); stat(dst, &st);
    if (bpin_find_orphan(dir) != 0) { printf("  bp m=%d orphan left in %s\n", m, dir); return 17; }
    return 0;
}
/* bindpin2: gc credentials, NOREPLACE hidden names, real nlink. */
/* The file is for the administrator only: a caller that kept a saved uid of 0 takes root back for the read. */
static long bp2_stat(const char *key) {
    static char b[16384]; uid_t e = geteuid(); if (e && seteuid(0)) return -1;
    int n = slurp("/proc/mntselftest", b, sizeof b);
    if ((e && seteuid(e)) || n <= 0) return -1;
    char *q = strstr(b, key); return q ? atol(q + strlen(key)) : -1;
}
/* m=0: a file owned by uid 1000 in sticky /tmp is bound then unlinked by root;
 * after the umount a DIFFERENT uid triggers the gc. The hidden name must go
 * (the vfs deletes it with its own credentials) and no rescans may follow. */
static int bp2_gc_case(int m) {
    struct stat st; int fd; (void)m;
    int r = fr3_enter(0); if (r) return r;
    int base = bpin_find_orphan("/tmp");
    const char *src = "/tmp/bp2gc-src", *dst = "/tmp/bp2gc-dst";
    fd = open(dst, O_WRONLY | O_CREAT | O_TRUNC, 0644); if (fd < 0) return 3; close(fd);
    fd = open(src, O_WRONLY | O_CREAT | O_TRUNC, 0644); if (fd < 0) return 4;
    write(fd, "pinned\n", 7); close(fd);
    if (chown(src, 1000, 1000) != 0) return 5;
    if (mount_(src, dst, NULL, M_BIND) != 0) return 6;
    if (unlink(src) != 0) return 7;
    if (bpin_find_orphan("/tmp") != base + 1) { printf("  bp2gc: no hidden name after unlink\n"); return 8; }
    if (umount_(dst, 0) != 0) return 9;
    /* Every check runs as the non-owner: any open/stat/unlink by root would
     * itself run the gc and hide the bug. */
    pid_t c = fork();
    if (c == 0) {
        if (setgid(1001) || setresuid(1001, 1001, 0)) _exit(99);
        stat(dst, &st); stat(dst, &st);
        int left = bpin_find_orphan("/tmp") - base;
        if (left != 0) { printf("  bp2gc: hidden name left after non-owner gc (%d)\n", left); _exit(10); }
        long s0 = bp2_stat("orphan_scans=");
        for (int i = 0; i < 6; i++) { stat(dst, &st); close(open(dst, O_RDONLY)); }
        long s1 = bp2_stat("orphan_scans=");
        if (s1 - s0 != 0) { printf("  bp2gc: %ld rescans for 12 later ops\n", s1 - s0); _exit(11); }
        if (bp2_stat("orphans=") != 0) { printf("  bp2gc: orphans pending=%ld\n", bp2_stat("orphans=")); _exit(12); }
        _exit(0);
    }
    int w = 0; waitpid(c, &w, 0);
    if (!WIFEXITED(w) || WEXITSTATUS(w) != 0) return 20 + (WIFEXITED(w) ? WEXITSTATUS(w) : 0);
    unlink(dst);
    return 0;
}
/* m=0 tmpfs dir, m=1 f2fs dir: pre-existing .leandros-orphan-<next> names survive. */
static int bp2_decoy_case(int m) {
    char dir[64], p[160], src[96], dst[64], buf[32]; struct stat st; int fd;
    int r = fr3_enter(0); if (r) return r;
    if (m == 0) snprintf(dir, sizeof dir, "/tmp/bp2d%d", (int)getpid()); else snprintf(dir, sizeof dir, "/root/bp2d%d", (int)getpid());
    mkdir(dir, 0755);
    long seq = bp2_stat("orphan_seq="); if (seq < 1) return 2;
    for (long i = seq; i < seq + 3; i++) {
        snprintf(p, sizeof p, "%s/.leandros-orphan-%ld", dir, i);
        fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0600); if (fd < 0) return 3;
        snprintf(buf, sizeof buf, "decoy%ld", i); write(fd, buf, strlen(buf)); close(fd);
    }
    snprintf(src, sizeof src, "%s/src", dir); snprintf(dst, sizeof dst, "/tmp/bp2dd%d", m);
    fd = open(dst, O_WRONLY | O_CREAT | O_TRUNC, 0644); if (fd < 0) return 4; close(fd);
    fd = open(src, O_WRONLY | O_CREAT | O_TRUNC, 0600); if (fd < 0) return 5;
    write(fd, "pinned\n", 7); close(fd);
    if (mount_(src, dst, NULL, M_BIND) != 0) return 6;
    if (unlink(src) != 0) return 7;
    for (long i = seq; i < seq + 3; i++) {
        snprintf(p, sizeof p, "%s/.leandros-orphan-%ld", dir, i); memset(buf, 0, sizeof buf);
        fd = open(p, O_RDONLY); if (fd < 0) { printf("  bp2decoy: decoy %ld gone\n", i); return 8; }
        read(fd, buf, sizeof buf - 1); close(fd);
        snprintf(p, sizeof p, "decoy%ld", i);
        if (strcmp(buf, p) != 0) { printf("  bp2decoy: decoy %ld clobbered: [%s]\n", i, buf); return 9; }
    }
    memset(buf, 0, sizeof buf);
    fd = open(dst, O_RDONLY); if (fd < 0) return 10;
    read(fd, buf, 8); close(fd);
    if (strncmp(buf, "pinned\n", 7) != 0) { printf("  bp2decoy: bind reads [%s]\n", buf); return 11; }
    if (umount_(dst, 0) != 0) return 12;
    stat(dst, &st); stat(dst, &st);
    for (long i = seq; i < seq + 3; i++) { snprintf(p, sizeof p, "%s/.leandros-orphan-%ld", dir, i); unlink(p); }
    unlink(dst); rmdir(dir);
    return 0;
}
/* m=0 tmpfs, m=1 f2fs: a source with 2 links reports nlink 1 through the bind after unlink. */
static int bp2_nlink_case(int m) {
    char dir[64], src[96], src2[96], dst[64]; struct stat st; int fd;
    int r = fr3_enter(0); if (r) return r;
    if (m == 0) snprintf(dir, sizeof dir, "/tmp/bp2n%d", (int)getpid()); else snprintf(dir, sizeof dir, "/root/bp2n%d", (int)getpid());
    mkdir(dir, 0755);
    snprintf(src, sizeof src, "%s/src", dir); snprintf(src2, sizeof src2, "%s/src2", dir); snprintf(dst, sizeof dst, "/tmp/bp2nd%d", m);
    fd = open(dst, O_WRONLY | O_CREAT | O_TRUNC, 0644); if (fd < 0) return 4; close(fd);
    fd = open(src, O_WRONLY | O_CREAT | O_TRUNC, 0600); if (fd < 0) return 5;
    write(fd, "pinned\n", 7); close(fd);
    if (link(src, src2) != 0) return 6;
    if (mount_(src, dst, NULL, M_BIND) != 0) return 7;
    if (unlink(src) != 0) return 8;
    if (stat(dst, &st) != 0) return 9;
    if (st.st_nlink != 1) { printf("  bp2nlink: nlink=%d want 1\n", (int)st.st_nlink); return 10; }
    if (umount_(dst, 0) != 0) return 11;
    stat(dst, &st); stat(dst, &st);
    if (stat(src2, &st) != 0 || st.st_nlink != 1) { printf("  bp2nlink: surviving link nlink=%d\n", (int)st.st_nlink); return 12; }
    unlink(src2); unlink(dst); rmdir(dir);
    return 0;
}
static int devtty_opath_case(int m) {
    char base[64], fp[64], dst[96]; struct stat st; int fd, e;
    if (setsid() < 0) FBB(1, "setsid");
    fd = open("/dev/tty", O_PATH | O_CLOEXEC);
    if (fd < 0) FBB(2, "opath-dev-tty");
    if (fstat(fd, &st) != 0 || !S_ISCHR(st.st_mode) || major(st.st_rdev) != 5 || minor(st.st_rdev) != 0) FBB(3, "fstat-5:0");
    e = open("/dev/tty", O_RDWR);
    if (e >= 0 || errno != ENXIO) FBB(4, "rdwr-enxio");
    int r = fr3_enter(m & 2);
    if (r) return r;
    snprintf(base, sizeof base, "/tmp/dtt%d", m); mkdir(base, 0755);
    if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) FBB(5, "tmpfs-base");
    snprintf(dst, sizeof dst, "%s/tty", base);
    int tf = open(dst, O_WRONLY | O_CREAT, 0644); if (tf < 0) FBB(6, "create-target"); close(tf);
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    if (mount_(fp, dst, NULL, M_BIND) != 0) FBB(7, "bind-via-procfd");
    if (stat(dst, &st) != 0 || !S_ISCHR(st.st_mode)) FBB(8, "target-not-chr");
    return 0;
}
/* bwrap --dev binds /proc/self/fd/N of an O_PATH /dev/tty (no ctty) onto the
 * new /dev/tty: the fd must name /dev/tty and the bound node must stat 5:0,
 * not the console's 5:1 (the fd used to readlink as /dev/stderr). */
static int devtty_opath_bind_rdev_case(int m) {
    char base[64], fp[64], dst[96], ln[64]; struct stat st; int fd; ssize_t n;
    if (setsid() < 0) FBB(1, "setsid");
    fd = open("/dev/tty", O_PATH | O_CLOEXEC);
    if (fd < 0) FBB(2, "opath-dev-tty");
    snprintf(fp, sizeof fp, "/proc/self/fd/%d", fd);
    n = readlink(fp, ln, sizeof ln - 1);
    if (n < 0) FBB(3, "readlink");
    ln[n] = 0;
    if (strcmp(ln, "/dev/tty") != 0) { printf("  dttr: readlink=%s\n", ln); return 4; }
    int r = fr3_enter(m & 2);
    if (r) return r;
    snprintf(base, sizeof base, "/tmp/dtr%d", m); mkdir(base, 0755);
    if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0) FBB(5, "tmpfs-base");
    snprintf(dst, sizeof dst, "%s/tty", base);
    int tf = open(dst, O_WRONLY | O_CREAT, 0644); if (tf < 0) FBB(6, "create-target"); close(tf);
    if (mount_(fp, dst, NULL, M_BIND) != 0) FBB(7, "bind-via-procfd");
    if (stat(dst, &st) != 0 || !S_ISCHR(st.st_mode)) FBB(8, "target-not-chr");
    if (major(st.st_rdev) != 5 || minor(st.st_rdev) != 0) {
        printf("  dttr: bound rdev=%u:%u\n", major(st.st_rdev), minor(st.st_rdev)); return 9;
    }
    return 0;
}
/* Relative on-disk /sys links (DRM: 226:N -> ../../devices/..., device -> ../..)
 * resolve inside a mount namespace, as libdrm in a flatpak sandbox walks them.
 * Was ELOOP (strict-links VFS_ELINKRACE retries) for every link the namespace
 * walk skipped because its backing path was under /sys. */
static int sysfs_drm_links_ns_case(int m) {
    const char *P[] = { "/sys/dev/char/226:128/uevent", "/sys/dev/char/226:128/device/uevent",
                        "/sys/dev/char/226:0/device/drm" };
    struct stat st; int i, r;
    if (stat(P[1], &st) != 0) return 0; /* no DRM device staged on this board */
    r = fr3_enter(m & 2);
    if (r) return r;
    if (m & 4) {
        /* bwrap --dev-bind / /: tmpfs base, pivot into it, rbind the old root
         * onto /newroot, then make /newroot the root (the original repro). */
        char base[32]; snprintf(base, sizeof base, "/tmp/sdl%d", m); mkdir(base, 0755);
        if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0 || chdir(base) != 0) return 40;
        if (mkdir("newroot", 0755) != 0 || mkdir("oldroot", 0755) != 0) return 41;
        if (syscall(SYS_pivot_root, base, "oldroot") != 0 || chdir("/") != 0) return 42;
        if (mount_("/oldroot/", "/newroot", NULL, M_BIND | M_REC) != 0) return 43;
        if (chdir("/newroot") != 0 || syscall(SYS_pivot_root, ".", ".") != 0) return 44;
        if (umount2(".", MNT_DETACH) != 0 || chdir("/") != 0) return 45;
    }
    for (i = 0; i < 3; i++)
        if (stat(P[i], &st) != 0) { printf("  sdl: m=%d %s errno=%d\n", m, P[i], errno); return 10 + i; }
    return 0;
}
/* bwrap's resolve_symlinks_in_ops() realpath()s every bind source in the fresh
 * child (userns+mntns[+pidns], uid map written, before any mount). musl's
 * realpath readlink()s each prefix and aborts on any errno but EINVAL, so
 * readlink("/dev/dri") answering ENOENT made flatpak drop its -try bind of
 * /dev/dri and Mesa in the sandbox found no GPU. bit 2: uid-1000 userns,
 * bit 4: also a new pid namespace (checked in its pid 1). */
static int devdri_rl_check(int m) {
    const char *P[] = { "/dev", "/dev/dri", "/dev/dri/renderD128" };
    char b[256]; int i;
    for (i = 0; i < 3; i++) {
        errno = 0;
        ssize_t n = readlink(P[i], b, sizeof b);
        if (n >= 0 || errno != EINVAL) { printf("  ddr: m=%d readlink %s n=%zd errno=%d\n", m, P[i], n, errno); return 20 + i; }
        char *rp = realpath(P[i], NULL);
        if (!rp || strcmp(rp, P[i]) != 0) { printf("  ddr: m=%d realpath %s -> %s errno=%d\n", m, P[i], rp ? rp : "(null)", errno); free(rp); return 30 + i; }
        free(rp);
        /* glib g_file_test(EXISTS) is access(F_OK): flatpak emits its /dev/dri
         * bind only when it answers 0 (was ENOENT from the root volume). */
        if (i < 2 && (access(P[i], F_OK) != 0 || access(P[i], R_OK) != 0 || access(P[i], X_OK) != 0)) {
            printf("  ddr: m=%d access %s errno=%d\n", m, P[i], errno); return 40 + i;
        }
    }
    return 0;
}
static int devdri_realpath_ns_case(int m) {
    struct stat st;
    if (stat("/dev/dri/renderD128", &st) != 0) return 0; /* no DRM device on this board */
    if (m & 2) {
        if (setgroups(0, NULL) || setresgid(1000, 1000, 1000) || setresuid(1000, 1000, 1000)) return 90;
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS | ((m & 4) ? CLONE_NEWPID : 0)) != 0) return 91;
        wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "1000 1000 1"); wr("/proc/self/gid_map", "1000 1000 1");
    } else if (unshare(CLONE_NEWNS | ((m & 4) ? CLONE_NEWPID : 0)) != 0) return 91;
    if (!(m & 4)) return devdri_rl_check(m);
    pid_t c = fork();
    if (c < 0) return 92;
    if (c == 0) _exit(devdri_rl_check(m));
    int ws = 0; if (waitpid(c, &ws, 0) != c) return 93;
    return WIFEXITED(ws) ? WEXITSTATUS(ws) : 94;
}
/* libdrm drmGetDevice2() on /dev/dri/renderD128 inside a flatpak-like sandbox:
 * bwrap tmpfs root, ro-binds of /sys/dev/char and /sys/devices (what flatpak
 * adds for DRI), dev-bind of /dev/dri, pivot. Then the sysfs reads libdrm does:
 * device/drm exists, readlink device/subsystem (basename "pci"), the PCI id
 * files, uevent PCI_SLOT_NAME, readdir of device/drm, and fstat of the node. */
static int drm_getdev_rd(const char *p, char *b, size_t n) {
    int f = open(p, O_RDONLY); if (f < 0) return -1;
    ssize_t k = read(f, b, n - 1); close(f); if (k < 0) return -2; b[k] = 0; return (int)k;
}
/* The DRM device's PCI identity reads the same under every sysfs spelling Linux
 * serves (udev/libdrm/Mesa walk /sys/class/drm/<node>/device/...): vendor, device,
 * subsystem_*, class and uevent through class/drm/card0 and renderD128 must equal
 * /sys/dev/char/226:N/device/..., and the ids must be real (non-zero, 0x-prefixed). */
static int drm_pci_ids_spellings_case(int m) {
    static const char *F[] = { "vendor", "device", "subsystem_vendor", "subsystem_device", "class", "uevent" };
    static const char *N[] = { "card0", "renderD128" };
    static const char *M[] = { "0", "128" };
    char p[160], q[160], a[512], b[512]; struct stat st; int i, k; (void)m;
    if (stat("/sys/dev/char/226:128/device/uevent", &st) != 0) return 0; /* no DRM device on this board */
    for (k = 0; k < 2; k++) for (i = 0; i < 6; i++) {
        snprintf(p, sizeof p, "/sys/dev/char/226:%s/device/%s", M[k], F[i]);
        snprintf(q, sizeof q, "/sys/class/drm/%s/device/%s", N[k], F[i]);
        int na = drm_getdev_rd(p, a, sizeof a), nb = drm_getdev_rd(q, b, sizeof b);
        if (na <= 0 || nb <= 0) { printf("  pcisp: %s=%d %s=%d errno=%d\n", p, na, q, nb, errno); return 10 + i; }
        if (na != nb || memcmp(a, b, na) != 0) { printf("  pcisp: %s differs from %s\n", q, p); return 20 + i; }
        if (i < 2 && (strncmp(a, "0x", 2) != 0 || strtoul(a, NULL, 16) == 0)) { printf("  pcisp: %s=%s\n", p, a); return 30 + i; }
    }
    return 0;
}
/* Firefox's RDD/GPU broker policy is built from the files present in the DRM
 * device directory, and everything else is denied; Intel's iHD VA-API driver
 * readlink()s `device/driver` and opens `device/irq` and `device/resource`, so
 * they must exist (a sparse sysfs made the sandboxed RDD die, errno 13). */
static int drm_device_extras_case(int m) {
    static const char *M[] = { "0", "128" };
    char p[160], b[160]; struct stat st; int k, f; (void)m;
    if (stat("/sys/dev/char/226:128/device/uevent", &st) != 0) return 0; /* no DRM device on this board */
    for (k = 0; k < 2; k++) {
        snprintf(p, sizeof p, "/sys/dev/char/226:%s/device/driver", M[k]);
        ssize_t n = readlink(p, b, sizeof b - 1);
        if (n <= 0) { printf("  drvx: readlink %s=%zd errno=%d\n", p, n, errno); return 10 + k; }
        snprintf(p, sizeof p, "/sys/dev/char/226:%s/device/irq", M[k]);
        if ((f = open(p, O_RDONLY)) < 0) { printf("  drvx: open %s errno=%d\n", p, errno); return 20 + k; }
        close(f);
        snprintf(p, sizeof p, "/sys/dev/char/226:%s/device/resource", M[k]);
        if ((f = open(p, O_RDONLY)) < 0) { printf("  drvx: open %s errno=%d\n", p, errno); return 30 + k; }
        close(f);
    }
    return 0;
}
static int drm_getdevice_ns_case(int m) {
    const char *R = "/sys/dev/char/226:128";
    char p[160], b[512], base[32]; struct stat st; int i, r;
    if (stat("/sys/dev/char/226:128/device/uevent", &st) != 0) return 0; /* no DRM device on this board */
    r = fr3_enter(m & 2);
    if (r) return r;
    snprintf(base, sizeof base, "/tmp/dgd%d", m); mkdir(base, 0755);
    if (mountd_("tmpfs", base, "tmpfs", 6, "mode=0755") != 0 || chdir(base) != 0) return 40;
    if (mkdir("newroot", 0755) != 0 || mkdir("oldroot", 0755) != 0) return 41;
    if (mountd_("tmpfs", "newroot", "tmpfs", 6, "mode=0755") != 0) return 46;
    if (syscall(SYS_pivot_root, base, "oldroot") != 0 || chdir("/") != 0) return 42;
    const char *D[] = { "/newroot/sys", "/newroot/sys/dev", "/newroot/sys/dev/char", "/newroot/sys/devices", "/newroot/dev", "/newroot/dev/dri" };
    for (i = 0; i < 6; i++) if (mkdir(D[i], 0755) != 0 && errno != EEXIST) { printf("  dgd: mkdir %s errno=%d\n", D[i], errno); return 47; }
    if (mount_("/oldroot/sys/dev/char", "/newroot/sys/dev/char", NULL, M_BIND | M_REC) != 0) { printf("  dgd: bind char errno=%d\n", errno); return 43; }
    if (mount_("/oldroot/sys/devices", "/newroot/sys/devices", NULL, M_BIND | M_REC) != 0) { printf("  dgd: bind devices errno=%d\n", errno); return 48; }
    if (mount_("/oldroot/dev/dri", "/newroot/dev/dri", NULL, M_BIND | M_REC) != 0) { printf("  dgd: bind dri errno=%d\n", errno); return 49; }
    if (chdir("/newroot") != 0 || syscall(SYS_pivot_root, ".", ".") != 0) return 44;
    if (umount2(".", MNT_DETACH) != 0 || chdir("/") != 0) return 45;
#define DGD(code, what) do { printf("  dgd: m=%d %s errno=%d\n", m, what, errno); return code; } while (0)
    snprintf(p, sizeof p, "%s/device/drm", R);
    if (access(p, F_OK) != 0) DGD(10, "access device/drm");
    snprintf(p, sizeof p, "%s/device/subsystem", R);
    ssize_t n = readlink(p, b, sizeof b - 1);
    if (n < 0) DGD(11, "readlink device/subsystem");
    b[n] = 0; { const char *bn = strrchr(b, '/'); if (strcmp(bn ? bn + 1 : b, "pci") != 0) { printf("  dgd: subsystem=%s\n", b); return 12; } }
    static const char *F[] = { "vendor", "device", "subsystem_vendor", "subsystem_device", "revision", "uevent", "config" };
    for (i = 0; i < 7; i++) {
        snprintf(p, sizeof p, "%s/device/%s", R, F[i]);
        errno = 0; int k = drm_getdev_rd(p, b, sizeof b);
        if (k <= 0) { printf("  dgd: m=%d read %s k=%d errno=%d\n", m, p, k, errno); return 20 + i; }
    }
    snprintf(p, sizeof p, "%s/device/uevent", R); drm_getdev_rd(p, b, sizeof b);
    if (!strstr(b, "PCI_SLOT_NAME=")) { printf("  dgd: uevent=%s\n", b); return 30; }
    snprintf(p, sizeof p, "%s/device/drm", R);
    DIR *d = opendir(p); if (!d) DGD(31, "opendir device/drm");
    int seen = 0; struct dirent *e;
    while ((e = readdir(d))) if (!strncmp(e->d_name, "renderD", 7)) seen = 1;
    closedir(d);
    if (!seen) { printf("  dgd: renderD missing in device/drm\n"); return 32; }
    int f = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    if (f < 0) DGD(33, "open renderD128");
    if (fstat(f, &st) != 0 || major(st.st_rdev) != 226 || minor(st.st_rdev) != 128) { printf("  dgd: rdev=%u:%u\n", major(st.st_rdev), minor(st.st_rdev)); return 34; }
    snprintf(p, sizeof p, "/sys/dev/char/%u:%u", major(st.st_rdev), minor(st.st_rdev));
    if (strcmp(p, R) != 0) return 35;
    close(f);
    return 0;
}
static void filebind_suite(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    report("filebind_tmpfs_file_bind_visible", nn_in_child(fb_case, 0) & nn_in_child(fb_case, 2));
    report("filebind_disk_file_bind_visible", nn_in_child(fb_case, 1));
    report("filebind_tmpfs_file_bind_stacked", nn_in_child(fb_case, 8) & nn_in_child(fb_case, 10));
    report("filebind_tmpfs_file_bind_pivot", nn_in_child(fb_case, 4) & nn_in_child(fb_case, 6));
    report("filebind_bwrap_exact_hostname", nn_in_child(fb_bwrap, 0) & nn_in_child(fb_bwrap, 2));
    report("filebind_bwrap_exact_data", nn_in_child(fb_bwrap, 1) & nn_in_child(fb_bwrap, 3));
    report("filebind_bwrap_exact_stack", nn_in_child(fb_bwrap_exact, 0) & nn_in_child(fb_bwrap_exact, 1) & nn_in_child(fb_bwrap_exact, 2) & nn_in_child(fb_bwrap_exact, 3));
    report("filebind_openat_newroot_twin", fb_twin_run());
    report("filebind_excl_on_ro_bind", nn_in_child(fb_excl_ro, 0) & nn_in_child(fb_excl_ro, 1) & nn_in_child(fb_excl_ro, 2) & nn_in_child(fb_excl_ro, 3));
    report("devtty_opath_no_ctty", nn_in_child(devtty_opath_case, 0) & nn_in_child(devtty_opath_case, 2));
    report("sysfs_drm_links_in_mntns", nn_in_child(sysfs_drm_links_ns_case, 0) & nn_in_child(sysfs_drm_links_ns_case, 2) & nn_in_child(sysfs_drm_links_ns_case, 4) & nn_in_child(sysfs_drm_links_ns_case, 6));
    report("devdri_realpath_in_userns", nn_in_child(devdri_realpath_ns_case, 0) & nn_in_child(devdri_realpath_ns_case, 2) & nn_in_child(devdri_realpath_ns_case, 6));
    report("drm_getdevice_in_flatpak_ns", nn_in_child(drm_getdevice_ns_case, 0) & nn_in_child(drm_getdevice_ns_case, 2));
    report("sysfs_drm_pci_ids_all_spellings", nn_in_child(drm_pci_ids_spellings_case, 0));
    report("sysfs_drm_device_driver_irq_resource", nn_in_child(drm_device_extras_case, 0));
    report("devtty_opath_bind_rdev", nn_in_child(devtty_opath_bind_rdev_case, 0) & nn_in_child(devtty_opath_bind_rdev_case, 2));
    report("filebind_remount_via_procfd", nn_in_child(fb_fdremount, 0) & nn_in_child(fb_fdremount, 1));
    report("bindpin_unlink_source_tmpfs", nn_in_child(bpin_case, 0) & nn_in_child(bpin_case, 8));
    report("bindpin_unlink_source_f2fs", nn_in_child(bpin_case, 1) & nn_in_child(bpin_case, 9));
    report("bindpin2_gc_nonowner_sticky", nn_in_child(bp2_gc_case, 0));
    report("bindpin2_decoy_orphan_survives_tmpfs", nn_in_child(bp2_decoy_case, 0));
    report("bindpin2_decoy_orphan_survives_f2fs", nn_in_child(bp2_decoy_case, 1));
    report("bindpin2_nlink_real_tmpfs", nn_in_child(bp2_nlink_case, 0));
    report("bindpin2_nlink_real_f2fs", nn_in_child(bp2_nlink_case, 1));
    report("bindpin_unlink_source_sbtmpfs", nn_in_child(bpin_case, 2) & nn_in_child(bpin_case, 10));
}

/* ── a read-only file system behind read-write mounts of it ───────────────
 * Two flags count: the file system's own read-only state (mount -o ro, a remount
 * without MS_BIND, fsconfig "ro") holds through every mount of it; the mount's flag
 * (MS_REMOUNT|MS_BIND) only through that mount. The numbers were taken from Linux 7.3.
 * The argument: 0 a private mount namespace, 1 the namespace of the caller, 2 a user
 * namespace with a mount namespace of its own. */
#define RSA "/tmp/rosb_a"
#define RSB "/tmp/rosb_b"
#define RSL "/tmp/rosb_l"
static int rs_ns0; /* the namespace without a tree of mounts (vfs.mnttree=0) */
static int rs_enter(int m) {
    rs_ns0 = m == 1 && !tree_on();
    dir(RSA); dir(RSB); dir(RSL);
    if (m == 1) return 0;
    if (m == 2) {
        char map[32];
        /* (Without the right to change it the caller's own id does.) */
        if (setgid(1000) < 0 || setuid(1000) < 0) {}
        int u = (int)getuid(), g = (int)getgid();
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS) < 0) return 91;
        wr("/proc/self/setgroups", "deny");
        snprintf(map, sizeof map, "0 %d 1", u); wr("/proc/self/uid_map", map);
        snprintf(map, sizeof map, "0 %d 1", g); wr("/proc/self/gid_map", map);
    } else if (unshare(CLONE_NEWNS) < 0) return 92;
    return mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL) < 0 ? 93 : 0;
}
static void rs_leave(int m) {
    if (m == 1) { umount_(RSB, MNT_DETACH); umount_(RSA, MNT_DETACH); }
}
/* The two states of the mount at `mp`: want "rw ro" = the mount read-write, the file system read-only.
 * statfs shows ST_RDONLY for either. `src` (may be NULL): the source name in both lists. */
static int rs_state(const char *mp, const char *want, const char *src) {
    static char b[65536];
    char key[64], mo[256], line[512]; int ok = 0;
    snprintf(key, sizeof key, " %s ", mp);
    line[0] = 0;
    if (slurp("/proc/self/mountinfo", b, sizeof b) <= 0) return 0;
    char *l = b, *hit = NULL;
    while ((l = strstr(l, key))) { hit = l; l++; }
    if (hit) {
        char *e = strchr(hit, '\n'); if (e) *e = 0;
        snprintf(line, sizeof line, "%s", hit);
        char ty[32], sn[128], so[256]; char *d = strstr(hit, " - ");
        if (d && sscanf(hit + strlen(key), "%255s", mo) == 1 && sscanf(d + 3, "%31s %127s %255s", ty, sn, so) == 3)
            ok = !strncmp(mo, want, 2) && !strncmp(so, want + 3, 2) && ((!strcmp(ty, "tmpfs") && (!src || !strcmp(sn, src)))
                /* (There a bind is listed as type "none".) */
                || (rs_ns0 && !strcmp(ty, "none")));
    }
    int ro = !strncmp(want, "ro", 2) || !strcmp(want + 3, "ro");
    struct statfs sf;
    /* (The flag of the mount alone is in f_flags with vfs.mnttree=1 only.) */
    if (statfs(mp, &sf) < 0 || ((int)(sf.f_flags & 1) != ro && (tree_on() || strcmp(want, "ro rw")))) { printf("  statfs of %s: not %s\n", mp, ro ? "ro" : "rw"); ok = 0; }
    if (ok && slurp("/proc/self/mounts", b, sizeof b) > 0) {
        l = b; hit = NULL;
        while ((l = strstr(l, key))) { hit = l; l++; }
        ok = hit && sscanf(hit + strlen(key), "%31s %255s", key, mo) == 2 && !strncmp(mo, ro ? "ro" : "rw", 2);
        if (!ok) printf("  mounts of %s: not %s\n", mp, ro ? "ro" : "rw");
    }
    if (!ok) printf("  %s: want \"%s\"%s%s, is:%.200s\n", mp, want, src ? " from " : "", src ? src : "", line);
    return ok;
}
/* (A wrong answer is noted and the case goes on: one run tells them all.) */
static int rs_bad;
#define RS_NO(n, e, call) do { errno = 0; if ((long)(call) >= 0 || errno != (e)) { printf("  %s: errno=%d want %d\n", #call, errno, e); if (!rs_bad) rs_bad = n; } } while (0)
#define RS_OK(n, call) do { errno = 0; if ((long)(call) < 0) { printf("  %s: errno=%d\n", #call, errno); return n; } } while (0)
#define RS_IS(n, mp, want) do { if (!rs_state(mp, want, NULL) && !rs_bad) rs_bad = n; } while (0)
static int rs_mk(const char *p) { int f = open(p, O_WRONLY | O_CREAT, 0644); if (f >= 0) close(f); return f; }
static int rs_re(const char *p, unsigned long fl) { return mount(NULL, p, NULL, MS_REMOUNT | fl, NULL); }
/* Mounted read-only; a bind of it is set read-write. */
static int rs_fresh(void) {
    RS_OK(10, mount("rosrc", RSA, "tmpfs", MS_RDONLY, NULL));
    RS_OK(11, mount(RSA, RSB, NULL, MS_BIND, NULL));
    if (!rs_state(RSA, "ro ro", "rosrc")) return 12;
    if (!rs_state(RSB, "ro ro", "rosrc")) return 13;
    RS_OK(14, rs_re(RSB, MS_BIND));
    RS_IS(15, RSB, "rw ro");
    RS_NO(16, EROFS, rs_mk(RSB "/n"));
    RS_NO(17, EROFS, mkdir(RSB "/d", 0755));
    RS_OK(18, rs_re(RSA, 0));
    RS_IS(19, RSA, "rw rw"); RS_IS(20, RSB, "rw rw");
    RS_OK(21, mkdir(RSB "/d", 0755));
    return 0;
}
/* Turned read-only by a remount: every way to change something, through the read-write mount. */
static int rs_ops(void) {
    RS_OK(10, mount("tmpfs", RSA, "tmpfs", 0, NULL));
    RS_OK(11, mount(RSA, RSB, NULL, MS_BIND, NULL));
    put(RSA "/f", "abcd", 0644); mkdir(RSA "/d", 0755);
    int r = open(RSB "/f", O_RDONLY); if (r < 0) return 12;
    RS_OK(13, rs_re(RSA, MS_RDONLY));
    RS_IS(14, RSA, "ro ro"); RS_IS(15, RSB, "rw ro");
    RS_NO(16, EROFS, open(RSB "/f", O_WRONLY));
    RS_NO(17, EROFS, open(RSB "/f", O_RDONLY | O_TRUNC));
    RS_NO(18, EROFS, rs_mk(RSB "/n"));
    RS_NO(19, EROFS, truncate(RSB "/f", 0));
    RS_NO(20, EROFS, chmod(RSB "/f", 0600));
    RS_NO(21, EROFS, chown(RSB "/f", 0, 0));
    RS_NO(22, EROFS, setxattr(RSB "/f", "user.a", "1", 1, 0));
    RS_NO(23, EROFS, utimensat(AT_FDCWD, RSB "/f", NULL, 0));
    RS_NO(24, EROFS, mkdir(RSB "/e", 0755));
    RS_NO(25, EROFS, rmdir(RSB "/d"));
    RS_NO(26, EROFS, symlink("x", RSB "/s"));
    RS_NO(27, EROFS, link(RSB "/f", RSB "/l"));
    RS_NO(28, EROFS, rename(RSB "/f", RSB "/g"));
    /* (Linux: EXDEV. Here a read-only mount may answer first, as in mro_erofs.) */
    errno = 0; if (rename(RSA "/f", RSB "/g") == 0 || (errno != EXDEV && errno != EROFS)) return 29;
    RS_NO(30, EROFS, unlink(RSB "/f"));
    RS_NO(31, EROFS, access(RSB "/f", W_OK));
    RS_OK(32, access(RSB "/f", R_OK));
    RS_NO(33, EROFS, fchmod(r, 0600));
    RS_NO(34, EROFS, futimens(r, NULL));
    RS_NO(35, EROFS, open(RSB, O_TMPFILE | O_RDWR, 0600));
    RS_NO(36, EEXIST, mkdir(RSB "/d", 0755));
    RS_NO(48, EEXIST, symlink("x", RSB "/f"));
    RS_NO(49, EEXIST, link(RSB "/f", RSB "/d"));
    RS_NO(50, ENOENT, mkdir(RSB "/no/e", 0755));
    RS_NO(51, ENOENT, chmod(RSB "/no", 0600));
    RS_NO(52, ENOENT, truncate(RSB "/no", 0));
    char c[8]; if (read(r, c, 8) != 4 || memcmp(c, "abcd", 4)) return 37;
    close(r);
    /* The mount's flag does not lift the file system's, ... */
    RS_OK(38, rs_re(RSA, MS_BIND)); RS_IS(39, RSA, "rw ro");
    RS_NO(40, EROFS, mkdir(RSA "/e", 0755));
    /* ... and the other way round. */
    RS_OK(41, rs_re(RSA, MS_BIND | MS_RDONLY));
    RS_OK(42, rs_re(RSB, 0));
    RS_IS(43, RSA, "ro rw"); RS_IS(44, RSB, "rw rw");
    RS_NO(45, EROFS, mkdir(RSA "/e", 0755));
    RS_OK(46, mkdir(RSB "/e", 0755));
    errno = 0; if (rename(RSB "/f", RSA "/g") == 0 || (errno != EXDEV && errno != EROFS)) return 47;
    return 0;
}
/* A writer through another mount keeps the file system read-write; a refused remount changes nothing. */
static int rs_busy(void) {
    RS_OK(10, mount("tmpfs", RSA, "tmpfs", 0, NULL));
    RS_OK(11, mount(RSA, RSB, NULL, MS_BIND, NULL));
    int f = open(RSB "/f", O_RDWR | O_CREAT, 0644); if (f < 0) return 12;
    RS_NO(13, EBUSY, rs_re(RSA, MS_RDONLY));
    RS_IS(14, RSA, "rw rw"); RS_IS(15, RSB, "rw rw");
    if (write(f, "abcd", 4) != 4) return 16;
    char *p = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, f, 0);
    if (p == MAP_FAILED) return 17;
    close(f);
    RS_NO(18, EBUSY, rs_re(RSA, MS_RDONLY));
    p[0] = 'z'; munmap(p, 4096);
    /* The mount's own flag asks for writers through that mount only. */
    f = open(RSB "/f", O_RDWR); if (f < 0) return 19;
    RS_OK(20, rs_re(RSA, MS_BIND | MS_RDONLY));
    RS_OK(21, rs_re(RSA, MS_BIND));
    close(f);
    RS_NO(22, EINVAL, mount(NULL, RSA, NULL, MS_REMOUNT | MS_RDONLY, "size=zz"));
    RS_IS(23, RSA, "rw rw"); RS_IS(24, RSB, "rw rw");
    /* Readers are in nobody's way. */
    f = open(RSB "/f", O_RDONLY); if (f < 0) return 25;
    p = mmap(NULL, 4096, PROT_READ, MAP_SHARED, f, 0);
    RS_OK(26, rs_re(RSA, MS_RDONLY));
    if (p == MAP_FAILED || p[0] != 'z') return 27;
    munmap(p, 4096); close(f);
    return 0;
}
/* The bind shows a directory of the file system, and the remount goes through it. */
static int rs_subdir(void) {
    RS_OK(10, mount("tmpfs", RSA, "tmpfs", 0, NULL));
    mkdir(RSA "/d", 0755);
    RS_OK(11, mount(RSA "/d", RSB, NULL, MS_BIND, NULL));
    RS_OK(12, rs_re(RSB, MS_RDONLY));
    RS_IS(13, RSA, "rw ro"); RS_IS(14, RSB, "ro ro");
    RS_NO(15, EROFS, mkdir(RSA "/e", 0755));
    RS_OK(16, rs_re(RSB, MS_BIND));
    RS_NO(17, EROFS, mkdir(RSB "/e", 0755));
    RS_OK(18, rs_re(RSB, 0));
    RS_OK(19, mkdir(RSA "/e", 0755));
    return 0;
}
/* fspick + fsconfig, and fsmount with the read-only attribute of the mount only. */
static int rs_fsapi(void) {
    RS_OK(10, mount("tmpfs", RSA, "tmpfs", 0, NULL));
    RS_OK(11, mount(RSA, RSB, NULL, MS_BIND, NULL));
    int c = (int)syscall(433, AT_FDCWD, RSB, 0); if (c < 0) return 12;
    RS_OK(13, syscall(431, c, 0, "ro", NULL, 0));
    RS_OK(14, syscall(431, c, 7, NULL, NULL, 0));
    RS_IS(15, RSA, "rw ro");
    RS_NO(16, EROFS, mkdir(RSA "/e", 0755));
    RS_OK(17, syscall(431, c, 0, "rw", NULL, 0));
    RS_OK(18, syscall(431, c, 7, NULL, NULL, 0));
    close(c);
    RS_OK(19, mkdir(RSA "/e", 0755));
    RS_OK(20, umount_(RSB, 0));
    c = (int)syscall(430, "tmpfs", 0); if (c < 0) return 21;
    RS_OK(22, syscall(431, c, 6, NULL, NULL, 0));
    int q = (int)syscall(432, c, 0, 1); if (q < 0) return 23;
    RS_OK(24, omove(q, "", AT_FDCWD, RSB, 4));
    close(q); close(c);
    RS_IS(25, RSB, "ro rw");
    RS_NO(26, EROFS, mkdir(RSB "/e", 0755));
    return 0;
}
/* An overlay whose upper directory is on it. */
static int rs_ovl(void) {
    static const char o[] = "lowerdir=" RSL ",upperdir=" RSA "/u,workdir=" RSA "/w,userxattr";
    RS_OK(10, mount("tmpfs", RSA, "tmpfs", 0, NULL));
    mkdir(RSA "/u", 0755); mkdir(RSA "/w", 0755);
    RS_OK(11, mount("o", RSB, "overlay", 0, o));
    RS_OK(12, mkdir(RSB "/x", 0755));
    RS_OK(13, rs_re(RSA, MS_RDONLY));
    RS_OK(14, rs_re(RSA, MS_BIND));
    RS_NO(15, EROFS, mkdir(RSB "/y", 0755));
    RS_OK(16, umount_(RSB, 0));
    return 0;
}
static int (*rs_fn)(void);
static int rs_case(int m) {
    int r = rs_enter(m); if (r) return r;
    r = rs_fn(); rs_leave(m); return r ? r : rs_bad;
}
static void rosb_suite(void) {
    static const struct { const char *n; int (*f)(void); } t[] = {
        { "fresh", rs_fresh }, { "ops", rs_ops }, { "busy", rs_busy }, { "subdir", rs_subdir }, { "fsapi", rs_fsapi }, { "overlay_upper", rs_ovl } };
    static const char *w[] = { "mntns", "ns0", "userns" };
    for (unsigned i = 0; i < sizeof t / sizeof *t; i++) for (int m = 0; m < 3; m++) {
        char n[64]; snprintf(n, sizeof n, "rosb_%s_%s", t[i].n, w[m]);
        rs_fn = t[i].f; report(n, nn_in_child(rs_case, m));
    }
    rmdir(RSA); rmdir(RSB); rmdir(RSL);
}

static void mro_suite(void) {
    rosb_suite();
    report("mntnosuid_bind_ignores_setuid", nn_in_child(mns_nosuid_bind, 0));
    report("mntro_ro_bind_erofs", nn_in_child(mro_erofs, 0));
    report("mntro_exists_is_eexist_not_erofs", nn_in_child(mro_eexist_first, 0));
    report("mntro_remount_ro_busy_with_writer", nn_in_child(mro_openfd_keeps_writing, 0));
    report("mntro_fd_attr_erofs", nn_in_child(mro_fd_attr, 0));
    report("mntro_noexec_eacces", nn_in_child(mro_noexec, 0));
    report("mntro_nodev_eacces", nn_in_child(mro_nodev, 0));
    for (int m = 0; m < 16; m++) {
        char nm[48]; snprintf(nm, sizeof nm, "mnt_open_file_flags_%d", m);
        report(nm, nn_in_child(desc_flags, m));
    }
    for (int m = 0; m < 4; m++) {
        char nm[48]; snprintf(nm, sizeof nm, "mnt_open_file_nosuid_%d", m);
        report(nm, nn_in_child(nosuid_desc, m));
    }
    report("mnt_noexec_interpreter", nn_in_child(noexec_interp, 0));
    report("mnt_memfd_runs", nn_in_child(memfd_runs, 0));
    report("mntro_thread_fd_attr_erofs", nn_in_child(mro_thread_case, 0));
    report("mntro_thread_mmap_exec_denied", nn_in_child(mro_thread_case, 1));
    flatrun3_suite();
    flatrun4_suite();
    filebind_suite();
}

/* ── lane shmbind: crun's dev/shm bind and bind-remount flags ─────────── */
/* mode bit0: source on disk (/root), bit1: relative open after chdir(rootfs),
 * bit2: mount the tmpfs through an O_PATH fd of the rootfs dev dir */
static int sb_shm(int mode) {
    static const char DEEP[] = "/home/leandro/.local/share/containers/storage/vfs/dir/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const char *B = (mode & 16) ? DEEP : (mode & 1) ? "/root/sbm" : "/tmp/sbm";
    char R[256], D[256], SH[256], S[256];
    mkdir("/root", 0700);
    if (mode & 16) { char t[256]; size_t i; for (i = 1; B[i]; i++) if (B[i] == '/') { memcpy(t, B, i); t[i] = 0; mkdir(t, 0755); chown(t, 1000, 1000); } }
    mkdir(B, 0755);
    snprintf(R, sizeof R, "%s/r", B); snprintf(D, sizeof D, "%s/r/dev", B);
    snprintf(SH, sizeof SH, "%s/r/dev/shm", B); snprintf(S, sizeof S, "%s/userdata", B);
    mkdir(R, 0755); mkdir(D, 0755); mkdir(S, 0755);
    char src[300]; snprintf(src, sizeof src, "%s/shm", S); mkdir(src, 0755);
    /* uid 1000 in a fresh userns + mntns */
    chmod("/root", 0711);
    chown(B, 1000, 1000); chown(R, 1000, 1000); chown(D, 1000, 1000); chown(S, 1000, 1000); chown(src, 1000, 1000);
    if (setgid(1000) < 0 || setuid(1000) < 0) return 90;
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS) < 0) return 91;
    wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "1000 1000 1"); wr("/proc/self/gid_map", "1000 1000 1");
    if (mount(R, R, NULL, MS_BIND | MS_REC, NULL) < 0) { printf("  rootfs bind errno=%d\n", errno); return 10; }
    /* podman's userdata/shm is a tmpfs mounted in its own mntns */
    if (mode & 8) { if (mount("tmpfs", src, "tmpfs", 0, "mode=1777,size=65536k") < 0) { printf("  src tmpfs errno=%d\n", errno); return 18; } }
    if (mode & 8) {
        /* crun decides file vs directory target from stat of the source */
        struct stat a; struct statx sx;
        if (stat(src, &a) < 0 || !S_ISDIR(a.st_mode)) { printf("  stat src mode=%o\n", a.st_mode); return 20; }
        if (lstat(src, &a) < 0 || !S_ISDIR(a.st_mode)) { printf("  lstat src mode=%o\n", a.st_mode); return 21; }
        if (statx(AT_FDCWD, src, AT_SYMLINK_NOFOLLOW, STATX_TYPE, &sx) < 0 || !S_ISDIR(sx.stx_mode)) { printf("  statx src mode=%o\n", sx.stx_mode); return 22; }
        int sfd = open(src, O_PATH | O_CLOEXEC); if (sfd < 0) return 23;
        if (fstat(sfd, &a) < 0 || !S_ISDIR(a.st_mode)) { printf("  fstat(O_PATH) mode=%o\n", a.st_mode); return 24; }
        if (statx(sfd, "", AT_EMPTY_PATH, STATX_TYPE, &sx) < 0 || !S_ISDIR(sx.stx_mode)) { printf("  statx(EMPTY) mode=%o\n", sx.stx_mode); return 25; }
        if (fstatat(sfd, "", &a, AT_EMPTY_PATH) < 0 || !S_ISDIR(a.st_mode)) { printf("  fstatat(EMPTY) mode=%o\n", a.st_mode); return 26; }
        close(sfd);
    }
    if (mode & 32) {
        /* crun clones the source with open_tree and decides file vs directory
         * from fstat of that detached-mount descriptor */
        struct stat a; struct statx sx;
        int ofd = (int)syscall(428, AT_FDCWD, src, 0x1 | 0x80000 | 0x8000 /* CLONE|CLOEXEC|AT_RECURSIVE */);
        if (ofd < 0) { printf("  open_tree errno=%d\n", errno); return 30; }
        if (fstat(ofd, &a) < 0 || !S_ISDIR(a.st_mode)) { printf("  fstat(open_tree) mode=%o\n", a.st_mode); return 31; }
        if (statx(ofd, "", AT_EMPTY_PATH, STATX_TYPE, &sx) < 0 || !S_ISDIR(sx.stx_mode)) { printf("  statx(open_tree) mode=%o\n", sx.stx_mode); return 32; }
        close(ofd);
    }
    if (mode & 2) { if (chdir(R) < 0) return 16; }
    if (mode & 4) {
        int dfd = open(mode & 2 ? "dev" : D, O_PATH | O_CLOEXEC | O_DIRECTORY); if (dfd < 0) return 17;
        char q[48]; snprintf(q, sizeof q, "/proc/self/fd/%d", dfd);
        if (mount("tmpfs", q, "tmpfs", 0, "mode=755") < 0) { printf("  tmpfs(fd) errno=%d\n", errno); return 11; }
        close(dfd);
    } else if (mount("tmpfs", D, "tmpfs", 0, "mode=755") < 0) { printf("  tmpfs errno=%d\n", errno); return 11; }
    if (mkdir(mode & 2 ? "dev/shm" : SH, 0755) < 0) { { static char um[256]; slurp("/proc/self/uid_map", um, sizeof um); printf("  mkdir shm errno=%d uid=%d map=[%s]\n", errno, (int)getuid(), um); } return 12; }
    int fd = open(mode & 2 ? "dev/shm" : SH, O_PATH | O_CLOEXEC | O_DIRECTORY);
    if (fd < 0) { printf("  open errno=%d\n", errno); return 13; }
    char p[48]; snprintf(p, sizeof p, "/proc/self/fd/%d", fd);
    if (mount(src, p, NULL, MS_BIND, NULL) < 0) { printf("  shm bind errno=%d\n", errno); return 14; }
    close(fd);
    return 0;
}
static int sb_shm_m(int m) { return sb_shm(m); }
/* MS_BIND|MS_REMOUNT inside a userns+mntns: set/clear ro, locked flags, EROFS */
static int sb_remount(int m) {
    (void)m;
    mkdir("/tmp/sbr", 0755); mkdir("/tmp/sbr/a", 0755); mkdir("/tmp/sbr/b", 0755);
    put("/tmp/sbr/a/f", "x", 0644);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL);
    if (mount("/tmp/sbr/a", "/tmp/sbr/b", NULL, MS_BIND, NULL) < 0) return 10;
    if (mount(NULL, "/tmp/sbr/b", NULL, MS_BIND | MS_REMOUNT | MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) < 0) { printf("  remount ro errno=%d\n", errno); return 11; }
    if (ot_userns() < 0) return 91; /* the copy locks the inherited mounts' flags */
    errno = 0; if (open("/tmp/sbr/b/f", O_WRONLY) >= 0 || errno != EROFS) { printf("  wr errno=%d\n", errno); return 12; }
    int fd = open("/tmp/sbr/a/f", O_WRONLY); if (fd < 0) return 13; close(fd); /* original stays rw */
    /* flags locked by the userns transition cannot be cleared */
    errno = 0;
    if (mount(NULL, "/tmp/sbr/b", NULL, MS_BIND | MS_REMOUNT, NULL) == 0 || errno != EPERM) { printf("  clear locked errno=%d\n", errno); return 14; }
    /* keeping them set is fine */
    if (mount(NULL, "/tmp/sbr/b", NULL, MS_BIND | MS_REMOUNT | MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) < 0) return 15;
    return 0;
}
static int sb_remount_clear(int m) {
    (void)m;
    mkdir("/tmp/sbc", 0755); mkdir("/tmp/sbc/a", 0755); mkdir("/tmp/sbc/b", 0755);
    put("/tmp/sbc/a/f", "x", 0644);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL);
    if (mount("/tmp/sbc/a", "/tmp/sbc/b", NULL, MS_BIND, NULL) < 0) return 10;
    if (mount(NULL, "/tmp/sbc/b", NULL, MS_BIND | MS_REMOUNT | MS_RDONLY, NULL) < 0) return 11;
    errno = 0; if (open("/tmp/sbc/b/f", O_WRONLY) >= 0 || errno != EROFS) return 12;
    if (mount(NULL, "/tmp/sbc/b", NULL, MS_BIND | MS_REMOUNT, NULL) < 0) { printf("  clear ro errno=%d\n", errno); return 13; }
    int fd = open("/tmp/sbc/b/f", O_WRONLY); if (fd < 0) { printf("  wr after clear errno=%d\n", errno); return 14; } close(fd);
    return 0;
}
static void shmbind_suite(void) {
    static const char *nm[] = {"tmp", "disk", "tmp_rel", "disk_rel", "tmp_fdtmpfs", "disk_fdtmpfs", "tmp_rel_fdtmpfs", "disk_rel_fdtmpfs"};
    for (int m = 0; m < 8; m++) { char n[64]; snprintf(n, sizeof n, "shmbind_dev_shm_%s", nm[m]); report(n, nn_in_child(sb_shm_m, m)); }
    report("shmbind_dev_shm_src_tmpfs", nn_in_child(sb_shm_m, 8));
    report("shmbind_open_tree_fstat_dir", nn_in_child(sb_shm_m, 32));
    report("shmbind_open_tree_fstat_dir_tmpfs", nn_in_child(sb_shm_m, 32 | 8));
    report("shmbind_dev_shm_home_deep", nn_in_child(sb_shm_m, 16));
    report("shmbind_dev_shm_home_deep_fdtmpfs", nn_in_child(sb_shm_m, 16 | 4));
    report("shmbind_dev_shm_home_deep_rel_fdtmpfs_srctmpfs", nn_in_child(sb_shm_m, 16 | 2 | 4 | 8));
    report("shmbind_dev_shm_src_tmpfs_disk_rel_fdtmpfs", nn_in_child(sb_shm_m, 8 | 1 | 2 | 4));
    report("shmbind_bind_remount_userns_locked_flags", nn_in_child(sb_remount, 0));
    report("shmbind_bind_remount_clear_ro", nn_in_child(sb_remount_clear, 0));
}

/* ── lane devbind: crun's rootless default-device binds ─────────────────
 * A rootless container cannot mknod, so crun creates an empty file in the
 * container's /dev tmpfs and bind-mounts the host node onto it (by path, or
 * through /proc/self/fd/N of an O_PATH fd of the target). mode bit0: target
 * through an fd. */
static const char *const DB_DEV[] = {"null", "zero", "full", "tty", "random", "urandom"};
static int db_dev(int m) {
    int idx = m >> 4, via_fd = m & 1;
    const char *B = "/tmp/dbd", *name = DB_DEV[idx];
    char D[64], T[96], src[32];
    mkdir(B, 0755); snprintf(D, sizeof D, "%s/dev", B); mkdir(D, 0755);
    chown(B, 1000, 1000); chown(D, 1000, 1000);
    snprintf(src, sizeof src, "/dev/%s", name);
    if (setgid(1000) < 0 || setuid(1000) < 0) return 90;
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS) < 0) return 91;
    wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "1000 1000 1"); wr("/proc/self/gid_map", "1000 1000 1");
    if (mount("tmpfs", D, "tmpfs", MS_NOSUID, "mode=755") < 0) { printf("  tmpfs errno=%d\n", errno); return 11; }
    snprintf(T, sizeof T, "%s/%s", D, name);
    int cfd = open(T, O_CREAT | O_WRONLY | O_EXCL, 0644); if (cfd < 0) { printf("  create errno=%d\n", errno); return 12; } close(cfd);
    struct stat st;
    if (stat(src, &st) < 0) { printf("  host %s errno=%d\n", src, errno); return 13; }
    if (!S_ISCHR(st.st_mode)) { printf("  host %s not chr mode=%o\n", src, st.st_mode); return 14; }
    if (via_fd) {
        int fd = open(T, O_PATH | O_CLOEXEC); if (fd < 0) return 15;
        char q[48]; snprintf(q, sizeof q, "/proc/self/fd/%d", fd);
        if (mount(src, q, NULL, MS_BIND, NULL) < 0) { printf("  bind(fd) %s errno=%d\n", src, errno); return 16; }
        close(fd);
    } else if (mount(src, T, NULL, MS_BIND, NULL) < 0) { printf("  bind %s errno=%d\n", src, errno); return 16; }
    /* crun then remounts it nosuid|noexec (never nodev for devices) */
    if (mount(NULL, T, NULL, MS_BIND | MS_REMOUNT | MS_NOSUID | MS_NOEXEC, NULL) < 0) { printf("  remount errno=%d\n", errno); return 17; }
    struct stat bt;
    if (stat(T, &bt) < 0 || !S_ISCHR(bt.st_mode) || bt.st_rdev != st.st_rdev) { printf("  bound stat mode=%o rdev=%lx want %lx\n", bt.st_mode, (unsigned long)bt.st_rdev, (unsigned long)st.st_rdev); return 18; }
    if (!strcmp(name, "tty")) return 0; /* no controlling terminal to exercise */
    int fd = open(T, O_RDWR); if (fd < 0) { printf("  open bound errno=%d\n", errno); return 19; }
    unsigned char b[32]; ssize_t n;
    if (!strcmp(name, "null")) {
        if (write(fd, "abc", 3) != 3) return 20;
        if (read(fd, b, sizeof b) != 0) return 21;
    } else if (!strcmp(name, "zero") || !strcmp(name, "full")) {
        memset(b, 0xff, sizeof b);
        if (read(fd, b, sizeof b) != (ssize_t)sizeof b) return 22;
        for (size_t i = 0; i < sizeof b; i++) if (b[i]) return 23;
        if (!strcmp(name, "full")) {
            errno = 0; n = write(fd, "abc", 3);
            if (n != -1 || errno != ENOSPC) { printf("  full write n=%zd errno=%d\n", n, errno); return 24; }
        } else if (write(fd, "abc", 3) != 3) return 25;
    } else {
        memset(b, 0, sizeof b);
        if (read(fd, b, sizeof b) != (ssize_t)sizeof b) return 26;
        int nz = 0; for (size_t i = 0; i < sizeof b; i++) nz |= b[i];
        if (!nz) return 27;
    }
    close(fd);
    return 0;
}
/* crun masks a directory (/sys/firmware) by moving a clone of a shared empty
 * dir onto it, then re-opens the target with open_tree and requires the same
 * st_dev/st_ino as the clone it moved ("race condition detected remounting
 * masked path" otherwise). */
static int db_maskdir(int m) {
    (void)m;
    const char *B = "/tmp/dbm";
    char E[64], T[64];
    mkdir(B, 0755); snprintf(E, sizeof E, "%s/empty", B); snprintf(T, sizeof T, "%s/target", B);
    mkdir(E, 0755); mkdir(T, 0755);
    chown(B, 1000, 1000); chown(E, 1000, 1000); chown(T, 1000, 1000);
    if (setgid(1000) < 0 || setuid(1000) < 0) return 90;
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS) < 0) return 91;
    wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "1000 1000 1"); wr("/proc/self/gid_map", "1000 1000 1");
    if (mount("tmpfs", E, "tmpfs", 0, "mode=755") < 0) { printf("  tmpfs errno=%d\n", errno); return 11; }
    int a = (int)syscall(428, AT_FDCWD, E, 0x1 | 0x80000 | 0x8000);
    if (a < 0) { printf("  open_tree empty errno=%d\n", errno); return 12; }
    struct stat before, after;
    if (fstat(a, &before) < 0) return 13;
    int tfd = open(T, O_PATH | O_DIRECTORY | O_CLOEXEC); if (tfd < 0) return 14;
    if (syscall(429, a, "", tfd, "", 0x4 | 0x40) < 0) { printf("  move_mount errno=%d\n", errno); return 15; }
    int b = (int)syscall(428, AT_FDCWD, T, 0x1 | 0x80000 | 0x8000);
    if (b < 0) { printf("  open_tree target errno=%d\n", errno); return 16; }
    if (fstat(b, &after) < 0) return 17;
    if (before.st_dev != after.st_dev || before.st_ino != after.st_ino) {
        printf("  dev/ino differ: %lx/%lx vs %lx/%lx\n", (unsigned long)before.st_dev, (unsigned long)before.st_ino, (unsigned long)after.st_dev, (unsigned long)after.st_ino);
        return 18;
    }
    return 0;
}
static void devbind_suite(void) {
    report("devbind_maskdir_same_ident", nn_in_child(db_maskdir, 0));
    for (int i = 0; i < 6; i++) for (int f = 0; f < 2; f++) {
        char n[64]; snprintf(n, sizeof n, "devbind_%s_%s", DB_DEV[i], f ? "fd" : "path");
        report(n, nn_in_child(db_dev, (i << 4) | f));
    }
}

/* ── lane mntiso-procfd: /proc/self/fd/N reopen and /proc/self/fd/N/<below>
 * honour the fd's mount (ro/nodev/mask) and never follow links in host space.
 * Host sentinel /root/mntiso-secret ("HOST") lives on the root volume in ns 0;
 * the pivoted root holds its own /root/mntiso-secret ("INNER"). ──────────── */
static int mi_enter(const char *tag, int ro, int nodev) {
    char r[96], p[160];
    mkdir("/root/mipv", 0755);
    snprintf(r, sizeof r, "/root/mipv/%s", tag); mkdir(r, 0755);
    snprintf(p, sizeof p, "%s/dd", r); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/mi", r); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/proc", r); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/root", r); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/root/mntiso-secret", r); put(p, "INNER", 0644);
    snprintf(p, sizeof p, "%s/dd/f", r); put(p, "data", 0644);
    snprintf(p, sizeof p, "%s/dd/l", r); unlink(p); if (symlink("/root/mntiso-secret", p) < 0) return 90;
    snprintf(p, sizeof p, "%s/dd/null", r); unlink(p);
    if (mknod(p, S_IFCHR | 0666, makedev(1, 3)) < 0) return 89;
    snprintf(p, sizeof p, "%s/dd/x", r); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/dd/x/f", r); put(p, "BACK", 0644);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    if (mount("", "/", NULL, MS_REC | MS_SLAVE, NULL) < 0) return 93;
    if (mount(r, r, NULL, MS_BIND | MS_REC, NULL) < 0) return 94;
    char src[128], dst[128];
    snprintf(src, sizeof src, "%s/dd", r); snprintf(dst, sizeof dst, "%s/mi", r);
    if (mount(src, dst, NULL, MS_BIND, NULL) < 0) return 95;
    unsigned long fl = MS_BIND | MS_REMOUNT | (ro ? MS_RDONLY : 0) | (nodev ? MS_NODEV : 0);
    if ((ro || nodev) && mount(NULL, dst, NULL, fl, NULL) < 0) return 96;
    if (chdir(r) < 0) return 97;
    int oldroot = open("/", O_DIRECTORY | O_RDONLY);
    if (oldroot < 0) return 98;
    if (syscall(SYS_pivot_root, ".", ".") < 0) return 99;
    if (fchdir(oldroot) < 0) return 100;
    close(oldroot);
    if (mount("", ".", NULL, MS_SLAVE | MS_REC, NULL) < 0) return 101;
    if (umount2(".", MNT_DETACH) < 0) return 102;
    if (chdir("/") < 0) return 103;
    if (mount("proc", "/proc", "proc", MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) < 0) return 104;
    return 0;
}
static int mi_host_intact(void) { char b[16] = {0}; return slurp("/root/mntiso-secret", b, sizeof b) > 0 && !strncmp(b, "HOST", 4); }
static int mi_procfd_reopen_ro(int m) {
    (void)m; int r = mi_enter("a", 1, 0); if (r) return r;
    int fd = open("/mi/f", O_PATH); if (fd < 0) return 10;
    char p[48]; snprintf(p, sizeof p, "/proc/self/fd/%d", fd);
    int c = open(p, O_RDONLY); if (c < 0) { printf("  ro reopen errno=%d\n", errno); return 11; }
    close(c);
    errno = 0; c = open(p, O_RDWR);
    if (c >= 0 || errno != EROFS) { printf("  rw reopen fd=%d errno=%d\n", c, errno); return 12; }
    return 0;
}
static int mi_procfd_below_ro(int m) {
    (void)m; int r = mi_enter("b", 1, 0); if (r) return r;
    int fd = open("/mi", O_PATH | O_DIRECTORY); if (fd < 0) return 10;
    char p[64]; snprintf(p, sizeof p, "/proc/self/fd/%d/f", fd);
    errno = 0; int c = open(p, O_RDWR);
    if (c >= 0 || errno != EROFS) { printf("  below rw fd=%d errno=%d\n", c, errno); return 11; }
    return 0;
}
static int mi_procfd_below_nodev(int m) {
    (void)m; int r = mi_enter("c", 0, 1); if (r) return r;
    int fd = open("/mi", O_PATH | O_DIRECTORY); if (fd < 0) return 10;
    char p[64]; snprintf(p, sizeof p, "/proc/self/fd/%d/null", fd);
    errno = 0; int c = open(p, O_RDONLY);
    if (c >= 0 || errno != EACCES) { printf("  below nodev fd=%d errno=%d\n", c, errno); return 11; }
    return 0;
}
static int mi_procfd_below_link(int m) {
    (void)m; int r = mi_enter("d", 0, 0); if (r) return r;
    int fd = open("/mi", O_PATH | O_DIRECTORY); if (fd < 0) return 10;
    char p[64], b[16] = {0}; snprintf(p, sizeof p, "/proc/self/fd/%d/l", fd);
    int c = open(p, O_RDONLY);
    if (c >= 0) { ssize_t n = read(c, b, 15); (void)n; }
    if (!strncmp(b, "HOST", 4)) { printf("  link followed into the host\n"); return 11; }
    if (c < 0 || strncmp(b, "INNER", 5)) { printf("  link: fd=%d errno=%d body=%s\n", c, errno, b); return 12; }
    return 0;
}
static int mi_procfd_below_mask(int m) {
    (void)m; int r = mi_enter("e", 0, 0); if (r) return r;
    int fd = open("/mi", O_PATH | O_DIRECTORY); if (fd < 0) return 10;
    if (mount("tmpfs", "/mi/x", "tmpfs", 0, NULL) < 0) return 11;
    put("/mi/x/f", "TMPFS", 0644);
    char p[64], b[16] = {0}; snprintf(p, sizeof p, "/proc/self/fd/%d/x/f", fd);
    if (slurp(p, b, sizeof b) <= 0 || strncmp(b, "TMPFS", 5)) { printf("  mask: body=%s\n", b); return 12; }
    return 0;
}
static void mntiso_procfd_suite(void) {
    put("/root/mntiso-secret", "HOST", 0644);
    report("procfd_reopen_ro_erofs", nn_in_child(mi_procfd_reopen_ro, 0));
    report("procfd_below_ro_erofs", nn_in_child(mi_procfd_below_ro, 0));
    report("procfd_below_nodev_eacces", nn_in_child(mi_procfd_below_nodev, 0));
    report("procfd_below_link_in_ns", nn_in_child(mi_procfd_below_link, 0));
    report("procfd_below_mask", nn_in_child(mi_procfd_below_mask, 0));
    report("procfd_host_sentinel_intact", mi_host_intact());
}

/* ── lane mntiso-e7: a dirfd keeps its object after the tree changes ──── */
#define E7H "/tmp/e7/host/d"
#define E7R "/tmp/e7/root"
static void e7_mk(void) {
    mkdir("/tmp/e7", 0755); mkdir("/tmp/e7/host", 0755); mkdir(E7H, 0755);
    mkdir(E7R, 0755); mkdir(E7R "/tmp", 0755); mkdir(E7R "/tmp/e7", 0755);
    mkdir(E7R "/tmp/e7/host", 0755); mkdir(E7R "/tmp/e7/host/d", 0755);
    mkdir(E7R "/old", 0755); mkdir(E7R "/proc", 0755);
    put(E7H "/f", "HOST", 0644); put(E7H "/u", "HOST", 0644);
    put(E7R E7H "/f", "VIEW", 0644); put(E7R E7H "/u", "VIEW", 0644);
}
static int e7_child(int m) {
    int dfd = open(E7H, O_DIRECTORY | O_RDONLY); if (dfd < 0) return 10;
    if (unshare(CLONE_NEWNS) < 0) return 11;
    if (mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL) < 0) return 12;
    if (m == 0) {
        if (mount(E7R, E7R, NULL, MS_BIND | MS_REC, NULL) < 0) return 13;
        if (chdir(E7R) < 0) return 14;
        if (syscall(SYS_pivot_root, ".", "old") < 0) return 15;
        if (chdir("/") < 0) return 16;
        if (umount2("/old", MNT_DETACH) < 0) return 18;
        if (exists("/tmp/e7/host/d/m")) return 17;
    } else {
        if (chroot(E7R) < 0) return 15;
        if (chdir("/") < 0) return 16;
    }
    char b[16] = {0}; int fd = openat(dfd, "f", O_RDONLY);
    if (fd < 0) { printf("  openat errno=%d\n", errno); return 20; }
    if (read(fd, b, 15) < 0) {} close(fd);
    if (strncmp(b, "HOST", 4)) { printf("  openat read '%s'\n", b); return 21; }
    struct stat st; if (fstatat(dfd, "f", &st, 0) < 0 || st.st_size != 4) { printf("  fstatat errno=%d\n", errno); return 22; }
    if (mkdirat(dfd, "m", 0755) < 0) { printf("  mkdirat errno=%d\n", errno); return 23; }
    if (unlinkat(dfd, "u", 0) < 0) { printf("  unlinkat errno=%d\n", errno); return 24; }
    if (m == 1) return 0; /* the chroot has no procfs, as on Linux */
    char p[64]; snprintf(p, sizeof p, "/proc/self/fd/%d/f", dfd);
    memset(b, 0, sizeof b);
    if (slurp(p, b, sizeof b) < 0 || strncmp(b, "HOST", 4)) { printf("  procfd read '%s'\n", b); return 25; }
    return 0;
}
static void mntiso_e7_suite(void) {
    for (int m = 0; m < 2; m++) {
        e7_mk();
        int ok = nn_in_child(e7_child, m);
        char n[40]; snprintf(n, sizeof n, "e7_dirfd_keeps_object_%s", m ? "chroot" : "pivot");
        int host = exists(E7H "/m") && !exists(E7H "/u") && exists(E7R E7H "/u") && !exists(E7R E7H "/m");
        report(n, ok && host);
        system("rm -rf /tmp/e7");
    }
}

/* ── lane e7flags: a hidden dirfd keeps its mount's flags ── */
static int e7f_child(int m) {
    mkdir("/tmp/e7f/ro", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 11;
    if (mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL) < 0) return 12;
    if (mount("/tmp/e7f/src", "/tmp/e7f/ro", NULL, MS_BIND, NULL) < 0) return 13;
    if (mount(NULL, "/tmp/e7f/ro", NULL, MS_REMOUNT | MS_BIND | MS_RDONLY, NULL) < 0) return 14;
    int dfd = open("/tmp/e7f/ro", O_DIRECTORY | O_RDONLY); if (dfd < 0) return 15;
    if (mount(E7R, E7R, NULL, MS_BIND | MS_REC, NULL) < 0) return 16;
    if (chdir(E7R) < 0) return 17;
    if (syscall(SYS_pivot_root, ".", "old") < 0) return 18;
    if (chdir("/") < 0) return 19;
    if (umount2("/old", MNT_DETACH) < 0) return 20;
    if (exists("/tmp/e7f/ro")) return 21;
    char b[16] = {0}; int fd = openat(dfd, "f", O_RDONLY);
    if (fd < 0) { printf("  ro read errno=%d\n", errno); return 22; }
    if (read(fd, b, 15) < 0) {} close(fd);
    if (strncmp(b, "HOST", 4)) return 23;
    errno = 0; if (mkdirat(dfd, "m", 0755) == 0 || errno != EROFS) { printf("  mkdirat errno=%d\n", errno); return 24; }
    errno = 0; fd = openat(dfd, "n", O_WRONLY | O_CREAT, 0644);
    if (fd >= 0 || errno != EROFS) { printf("  creat fd=%d errno=%d\n", fd, errno); return 25; }
    errno = 0; fd = openat(dfd, "f", O_WRONLY);
    if (fd >= 0 || errno != EROFS) { printf("  open wr fd=%d errno=%d\n", fd, errno); return 26; }
    errno = 0; if (unlinkat(dfd, "u", 0) == 0 || errno != EROFS) { printf("  unlinkat errno=%d\n", errno); return 27; }
    errno = 0; if (renameat(dfd, "u", dfd, "u2") == 0 || errno != EROFS) { printf("  renameat errno=%d\n", errno); return 28; }
    errno = 0; if (symlinkat("x", dfd, "sl") == 0 || errno != EROFS) { printf("  symlinkat errno=%d\n", errno); return 29; }
    (void)m; return 0;
}
static void e7flags_suite(void) {
    e7_mk();
    mkdir("/tmp/e7f", 0755); mkdir("/tmp/e7f/src", 0755);
    put("/tmp/e7f/src/f", "HOST", 0644); put("/tmp/e7f/src/u", "HOST", 0644);
    int ok = nn_in_child(e7f_child, 0);
    int host = !exists("/tmp/e7f/src/m") && !exists("/tmp/e7f/src/n") && exists("/tmp/e7f/src/u")
            && !exists("/tmp/e7f/src/u2") && !exists("/tmp/e7f/src/sl");
    report("e7_hidden_fd_keeps_mount_flags", ok && host);
    system("rm -rf /tmp/e7 /tmp/e7f");
}

/* ── lane e7flags2: ns-0 per-mount flags; hidden dirfd noexec / nodev ── */
static int e7x_child(int m) {
    mkdir("/tmp/e7x/mp", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 11;
    if (mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL) < 0) return 12;
    if (mount("/tmp/e7x/src", "/tmp/e7x/mp", NULL, MS_BIND, NULL) < 0) return 13;
    if (mount(NULL, "/tmp/e7x/mp", NULL, MS_REMOUNT | MS_BIND | MS_NOEXEC | MS_NODEV, NULL) < 0) return 14;
    int dfd = open("/tmp/e7x/mp", O_DIRECTORY | O_RDONLY); if (dfd < 0) return 15;
    if (mount(E7R, E7R, NULL, MS_BIND | MS_REC, NULL) < 0) return 16;
    if (chdir(E7R) < 0) return 17;
    if (syscall(SYS_pivot_root, ".", "old") < 0) return 18;
    if (chdir("/") < 0) return 19;
    if (umount2("/old", MNT_DETACH) < 0) return 20;
    if (exists("/tmp/e7x/mp")) return 21;
    char *av[] = { "bin", NULL }, *ev[] = { NULL };
    errno = 0; syscall(SYS_execveat, dfd, "bin", av, ev, 0);
    if (errno != EACCES) { printf("  execveat errno=%d\n", errno); return 22; }
    int fd = openat(dfd, "bin", O_RDONLY); if (fd < 0) return 23;
    errno = 0; syscall(SYS_execveat, fd, "", av, ev, 0x1000);
    if (errno != EACCES) { printf("  fexecve errno=%d\n", errno); return 24; }
    errno = 0; int nd = openat(dfd, "nul", O_RDONLY);
    if (nd >= 0 || errno != EACCES) { printf("  nodev open fd=%d errno=%d\n", nd, errno); return 25; }
    (void)m; return 0;
}
static int e7x_ns0(int m) {
    (void)m;
    int rc = 0;
    mkdir("/tmp/e7x/mp", 0755);
    if (mount("/tmp/e7x/src", "/tmp/e7x/mp", NULL, MS_BIND | MS_RDONLY, NULL) < 0) return 13;
    /* MS_BIND|MS_RDONLY in one call: ro is ignored (Linux), writable. */
    errno = 0; if (mkdir("/tmp/e7x/mp/m0", 0755) != 0) rc = 20;
    rmdir("/tmp/e7x/src/m0");
    if (mount(NULL, "/tmp/e7x/mp", NULL, MS_REMOUNT | MS_BIND | MS_RDONLY, NULL) < 0) { printf("  ns0 remount errno=%d\n", errno); umount("/tmp/e7x/mp"); return 14; }
    errno = 0; if (!rc && (mkdir("/tmp/e7x/mp/m", 0755) == 0 || errno != EROFS)) { printf("  ns0 ro mkdir errno=%d\n", errno); rc = 21; }
    errno = 0; if (!rc && (open("/tmp/e7x/mp/c", O_WRONLY | O_CREAT, 0644) >= 0 || errno != EROFS)) rc = 22;
    errno = 0; if (!rc && (open("/tmp/e7x/mp/bin", O_WRONLY) >= 0 || errno != EROFS)) rc = 23;
    if (!rc) { int fd = open("/tmp/e7x/mp/bin", O_RDONLY); if (fd < 0) rc = 24; else close(fd); }
    if (!rc) { /* a dirfd keeps the mount's flags */
        int d = open("/tmp/e7x/mp", O_RDONLY | O_DIRECTORY);
        if (d < 0) rc = 25;
        else {
            errno = 0; if (mkdirat(d, "m2", 0755) == 0 || errno != EROFS) { printf("  ns0 dirfd mkdirat errno=%d\n", errno); rc = 26; }
            errno = 0; if (!rc && (openat(d, "c2", O_WRONLY | O_CREAT, 0644) >= 0 || errno != EROFS)) rc = 27;
            errno = 0; if (!rc && (unlinkat(d, "bin", 0) == 0 || errno != EROFS)) rc = 28;
            close(d);
        }
    }
    /* the source stays writable */
    if (!rc && mkdir("/tmp/e7x/src/ok", 0755) != 0) rc = 29;
    rmdir("/tmp/e7x/src/ok");
    /* noexec + nodev */
    if (!rc && mount(NULL, "/tmp/e7x/mp", NULL, MS_REMOUNT | MS_BIND | MS_NOEXEC | MS_NODEV, NULL) < 0) rc = 30;
    if (!rc) { /* rw again after the remount replaced the flags */
        if (mkdir("/tmp/e7x/mp/m3", 0755) != 0) { printf("  ns0 rw again errno=%d\n", errno); rc = 31; }
        rmdir("/tmp/e7x/src/m3");
    }
    if (!rc) { pid_t p = fork(); if (p == 0) { execl("/tmp/e7x/mp/bin", "bin", (char *)0); _exit(errno == EACCES ? 0 : 1); }
        int st = 0; waitpid(p, &st, 0); if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) rc = 32; }
    errno = 0; if (!rc && (open("/tmp/e7x/mp/nul", O_RDONLY) >= 0 || errno != EACCES)) rc = 33;
    umount("/tmp/e7x/mp");
    /* self-bind hardening pattern */
    if (!rc && mount("/tmp/e7x/src", "/tmp/e7x/src", NULL, MS_BIND, NULL) < 0) rc = 40;
    if (!rc && mount(NULL, "/tmp/e7x/src", NULL, MS_REMOUNT | MS_BIND | MS_RDONLY, NULL) < 0) rc = 41;
    errno = 0; if (!rc && (mkdir("/tmp/e7x/src/m4", 0755) == 0 || errno != EROFS)) rc = 42;
    umount("/tmp/e7x/src");
    if (!rc && mkdir("/tmp/e7x/src/m5", 0755) != 0) rc = 43;
    rmdir("/tmp/e7x/src/m5");
    return rc;
}
/* Can a file be made in directory `d`? 0 or errno. */
static int rbo_make(const char *d) {
    char p[96]; snprintf(p, sizeof p, "%s/.rbo", d);
    int fd = open(p, O_WRONLY | O_CREAT, 0644);
    if (fd < 0) return errno;
    close(fd); unlink(p);
    return 0;
}
/* Flags of a bind mount in the initial namespace: MS_BIND | MS_REMOUNT changes the named mount only, a bind of that mount takes
 * them over, and a remount without MS_BIND replaces them. m = 0: of a tmpfs, 1: of the volume on /home. */
static int e7x_bind_own(int m) {
    const char *a = m ? "/home" : "/tmp/rbo_a", *b = "/tmp/rbo_b", *c = "/tmp/rbo_c";
    struct stat s, r; int rc = 0;
    if (m && (stat("/home", &s) < 0 || stat("/", &r) < 0 || s.st_dev == r.st_dev || rbo_make(a))) { printf("  /home is no writable volume, skipped\n"); return 0; }
    mkdir("/tmp/rbo_a", 0755); mkdir(b, 0755); mkdir(c, 0755);
    if (!m && mount("tmpfs", a, "tmpfs", 0, NULL) < 0) return 10;
    if (mount(a, b, NULL, MS_BIND, NULL) < 0) { if (!m) umount(a); return 11; }
    if (mount(NULL, b, NULL, MS_BIND | MS_REMOUNT | MS_RDONLY, NULL) < 0) rc = 12;
    else if (rbo_make(b) != EROFS) rc = 13;
    else if (rbo_make(a) != 0) rc = 14;
    else if (mount(b, c, NULL, MS_BIND, NULL) < 0) rc = 15;
    else {
        if (rbo_make(c) != EROFS) rc = 16;
        else if (mount(NULL, b, NULL, MS_REMOUNT, NULL) < 0) rc = 17;
        else if (rbo_make(b) != 0) rc = 18;
        else if (rbo_make(c) != EROFS) rc = 19;
        else if (rbo_make(a) != 0) rc = 20;
        umount(c);
    }
    if (rc) printf("  %s step %d errno=%d\n", a, rc, errno);
    umount(b); if (!m) umount(a);
    rmdir(c); rmdir(b); rmdir("/tmp/rbo_a");
    return rc;
}
static int e7x_ns0_view(int m) {
    (void)m;
    static char b[16384];
    int rc = 0;
    mkdir("/tmp/e7x/vw", 0755);
    if (mount("/tmp/e7x/src", "/tmp/e7x/vw", NULL, MS_BIND, NULL) < 0) return 13;
    if (mount(NULL, "/tmp/e7x/vw", NULL, MS_REMOUNT | MS_BIND | MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) < 0) { umount("/tmp/e7x/vw"); return 14; }
    int n = slurp("/proc/self/mounts", b, sizeof b);
    char *l = n > 0 ? strstr(b, " /tmp/e7x/vw ") : NULL;
    if (!l) rc = 15;
    /* (Linux shows relatime here as well.) */
    else if (!strstr(l, tree_on() ? " ro,nosuid,nodev,noexec,relatime" : " ro,nosuid,nodev,noexec ")) { printf("  mounts line: %.80s\n", l); rc = 16; }
    if (!rc) {
        n = slurp("/proc/self/mountinfo", b, sizeof b);
        l = n > 0 ? strstr(b, " /tmp/e7x/vw ") : NULL;
        if (!l) rc = 17;
        else if (strncmp(l + 13, "ro,nosuid,nodev,noexec,relatime", 31) != 0) { printf("  mountinfo line: %.80s\n", l); rc = 18; }
        else if (tree_on()) { char *e = strstr(l, " - tmpfs "); if (!e || !(e = strchr(e + 9, ' ')) || strncmp(e, " rw", 3)) { printf("  mountinfo line: %.120s\n", l); rc = 19; } }
        else { char *e = strchr(l, '\n'); if (e && !(e - l >= 3 && strncmp(e - 3, " rw", 3) == 0)) rc = 19; }
    }
    umount("/tmp/e7x/vw");
    /* The last field tells about the file system, not about this mount of it. */
    if (!rc && tree_on()) {
        for (int ro = 0; !rc && ro < 2; ro++) {
            if (mount("tmpfs", "/tmp/e7x/vw", "tmpfs", ro ? MS_RDONLY : 0, NULL) < 0) return 20;
            if (!ro && mount(NULL, "/tmp/e7x/vw", NULL, MS_REMOUNT | MS_BIND | MS_RDONLY, NULL) < 0) rc = 21;
            n = slurp("/proc/self/mountinfo", b, sizeof b);
            l = n > 0 ? strstr(b, " /tmp/e7x/vw ro,") : NULL;
            char *e = l ? strchr(l, '\n') : NULL;
            if (e) *e = 0;
            if (!rc && (!l || !strstr(l, ro ? " - tmpfs tmpfs ro" : " - tmpfs tmpfs rw"))) { printf("  mountinfo line (ro=%d): %.120s\n", ro, l ? l : "none"); rc = 22 + ro; }
            umount("/tmp/e7x/vw");
        }
    }
    return rc;
}
static int e7x_ns0_dirfd(int m) {
    (void)m;
    int rc = 0;
    mkdir("/tmp/e7x/dv", 0755);
    if (mount("/tmp/e7x/src", "/tmp/e7x/dv", NULL, MS_BIND, NULL) < 0) return 13;
    int d = open("/tmp/e7x/dv", O_RDONLY | O_DIRECTORY);
    if (d < 0) { umount("/tmp/e7x/dv"); return 14; }
    if (mount(NULL, "/tmp/e7x/dv", NULL, MS_REMOUNT | MS_BIND | MS_RDONLY, NULL) < 0) rc = 15;
    errno = 0; if (!rc && (mkdirat(d, "s1", 0755) == 0 || errno != EROFS)) { printf("  stale rw dirfd errno=%d\n", errno); rc = 16; }
    rmdir("/tmp/e7x/src/s1");
    int d2 = rc ? -1 : open("/tmp/e7x/dv", O_RDONLY | O_DIRECTORY);
    if (!rc && d2 < 0) rc = 17;
    if (!rc && mount(NULL, "/tmp/e7x/dv", NULL, MS_REMOUNT | MS_BIND, NULL) < 0) rc = 18;
    errno = 0; if (!rc && mkdirat(d2, "s2", 0755) != 0) { printf("  stale ro dirfd errno=%d\n", errno); rc = 19; }
    rmdir("/tmp/e7x/src/s2");
    close(d); if (d2 >= 0) close(d2);
    umount("/tmp/e7x/dv");
    return rc;
}
static int e7x_ns0_gen(int m) {
    (void)m;
    int rc = 0;
    mkdir("/tmp/e7x/gn", 0755);
    if (mount("/tmp/e7x/src", "/tmp/e7x/gn", NULL, MS_BIND, NULL) < 0) return 13;
    if (mount(NULL, "/tmp/e7x/gn", NULL, MS_REMOUNT | MS_BIND | MS_RDONLY, NULL) < 0) { umount("/tmp/e7x/gn"); return 14; }
    int d = open("/tmp/e7x/gn", O_RDONLY | O_DIRECTORY);
    if (d < 0) { umount("/tmp/e7x/gn"); return 15; }
    if (umount("/tmp/e7x/gn") == 0 || errno != EBUSY || umount2("/tmp/e7x/gn", MNT_DETACH) < 0) { close(d); return 16; }
    if (mount("/tmp/e7x/src", "/tmp/e7x/gn", NULL, MS_BIND, NULL) < 0) { close(d); return 17; }
    errno = 0; int fd = openat(d, "gx", O_CREAT | O_WRONLY, 0644);
    if (fd >= 0 || errno != EROFS) { printf("  detached ro dirfd errno=%d\n", errno); rc = 18; if (fd >= 0) { close(fd); unlink("/tmp/e7x/src/gx"); } }
    close(d);
    umount("/tmp/e7x/gn");
    return rc;
}
static int e7x_mrefs(void) {
    static char b[16384];
    const char *k = tree_on() ? "tree_mrefs=" : "ns0_mrefs="; /* the first namespace keeps its records with the tree, if it has one */
    int n = slurp("/proc/mntselftest", b, sizeof b);
    char *l = n > 0 ? strstr(b, k) : NULL;
    return l ? atoi(l + strlen(k)) : -1;
}
/* lane mntref: a detached mount's record lives exactly until its last dirfd closes */
static int e7x_ns0_many(int m) {
    (void)m;
    int rc = 0, base = e7x_mrefs();
    if (base < 0) return 12;
    mkdir("/tmp/e7x/mn", 0755);
    if (mount("/tmp/e7x/src", "/tmp/e7x/mn", NULL, MS_BIND, NULL) < 0) return 13;
    if (mount(NULL, "/tmp/e7x/mn", NULL, MS_REMOUNT | MS_BIND | MS_RDONLY, NULL) < 0) { umount("/tmp/e7x/mn"); return 14; }
    int d = open("/tmp/e7x/mn", O_RDONLY | O_DIRECTORY);
    if (d < 0) { umount("/tmp/e7x/mn"); return 15; }
    if (umount("/tmp/e7x/mn") == 0 || errno != EBUSY || umount2("/tmp/e7x/mn", MNT_DETACH) < 0) { close(d); return 16; }
    /* well over the old 256-entry cap of removed flagged mounts, each with a dirfd opened and closed */
    for (int i = 0; i < 300 && !rc; i++) {
        if (mount("/tmp/e7x/src", "/tmp/e7x/mn", NULL, MS_BIND, NULL) < 0) { rc = 17; break; }
        if (mount(NULL, "/tmp/e7x/mn", NULL, MS_REMOUNT | MS_BIND | MS_RDONLY, NULL) < 0) rc = 18;
        int t = open("/tmp/e7x/mn", O_RDONLY | O_DIRECTORY);
        if (t >= 0) close(t); else rc = 19;
        umount("/tmp/e7x/mn");
    }
    if (!rc && mount("/tmp/e7x/src", "/tmp/e7x/mn", NULL, MS_BIND, NULL) < 0) rc = 20;
    if (!rc) {
        errno = 0; int fd = openat(d, "gy", O_CREAT | O_WRONLY, 0644);
        if (fd >= 0 || errno != EROFS) { printf("  old dirfd after 300 detaches errno=%d\n", errno); rc = 21; if (fd >= 0) { close(fd); unlink("/tmp/e7x/src/gy"); } }
        umount("/tmp/e7x/mn");
    }
    if (!rc && e7x_mrefs() != base + 1) { printf("  mrefs held=%d base=%d\n", e7x_mrefs(), base); rc = 22; }
    close(d);
    if (!rc && e7x_mrefs() != base) { printf("  mrefs leaked=%d base=%d\n", e7x_mrefs(), base); rc = 23; }
    return rc;
}
/* lane mntrace: open() racing umount2(MNT_DETACH) must still record the mount the fd was opened through.
 * m = 1: the same in a mount namespace of its own.
 * Every failure prints one "DIAG e7race:" line carrying everything needed to diagnose it from the log. */
static int e7x_race(int m) {
    if (m && (unshare(CLONE_NEWNS) || mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL))) { printf("DIAG e7race: rc=11 unshare errno=%d\n", errno); return 11; }
    volatile int *stop = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    long long t0 = now_ns();
#define E7R_DIAG(rc, fmt, ...) printf("DIAG e7race: rc=%d " fmt " ms=%lld\n", rc, ##__VA_ARGS__, (now_ns() - t0) / 1000000)
    if (stop == MAP_FAILED) { E7R_DIAG(12, "mmap errno=%d", errno); return 12; }
    for (int z = 0; z < 8; z++) stop[z] = 0;
    mkdir("/tmp/e7x/rc", 0755);
    struct stat ss, st;
    if (stat("/tmp/e7x/src", &ss) < 0) { E7R_DIAG(13, "stat src errno=%d", errno); return 13; }
    pid_t c = fork();
    if (c < 0) { E7R_DIAG(14, "fork errno=%d", errno); return 14; }
    if (c == 0) {
        /* stop[2]=child exit site (1 mount, 2 remount), stop[3]=its errno, stop[4]=cycles done */
        while (!stop[0]) {
            stop[1]++; /* odd: mounting, not yet read-only */
            if (mount("/tmp/e7x/src", "/tmp/e7x/rc", NULL, MS_BIND, NULL) < 0) { stop[3] = errno; stop[2] = 1; _exit(1); }
            if (mount(NULL, "/tmp/e7x/rc", NULL, MS_REMOUNT | MS_BIND | MS_RDONLY, NULL) < 0) { stop[3] = errno; stop[2] = 2; umount2("/tmp/e7x/rc", MNT_DETACH); _exit(2); }
            int g = __atomic_add_fetch(&stop[1], 1, __ATOMIC_SEQ_CST); /* even: read-only for sure */
            /* Handshake instead of a timed window (TCG under load rarely fit a whole open in
             * one): wait (bounded) for the parent to start an open, detach racing it, then
             * hold the even phase until that open returned, so the open is counted. */
            long long w = now_ns();
            while (__atomic_load_n(&stop[5], __ATOMIC_SEQ_CST) != g && !stop[0] && now_ns() - w < 2000000) {}
            umount2("/tmp/e7x/rc", MNT_DETACH);
            w = now_ns();
            while (__atomic_load_n(&stop[5], __ATOMIC_SEQ_CST) == g && __atomic_load_n(&stop[6], __ATOMIC_SEQ_CST) != g && !stop[0] && now_ns() - w < 20000000) {}
            stop[4]++;
        }
        _exit(0);
    }
    int through = 0, bad = 0, i = 0, opens = 0, openfail = 0, lasterr = 0;
    for (; i < 150000 && !bad && (i < 3000 || through < 400); i++) {
        int g1 = __atomic_load_n(&stop[1], __ATOMIC_SEQ_CST);
        if ((g1 & 1) == 0) __atomic_store_n(&stop[5], g1, __ATOMIC_SEQ_CST); /* child detaches now, racing this open */
        int d = open("/tmp/e7x/rc", O_RDONLY | O_DIRECTORY);
        if ((g1 & 1) == 0) __atomic_store_n(&stop[6], g1, __ATOMIC_SEQ_CST);
        if (d < 0) { openfail++; lasterr = errno; continue; }
        opens++;
        int g2 = __atomic_load_n(&stop[1], __ATOMIC_SEQ_CST);
        if ((g1 & 1) == 0 && g1 == g2 && fstat(d, &st) == 0 && st.st_ino == ss.st_ino && st.st_dev == ss.st_dev) {
            through++;
            /* the mount is gone by now or soon: the fd keeps the ro flag it was opened with */
            for (volatile int k = 0; k < 400; k++) {}
            errno = 0; int fd = openat(d, "rz", O_CREAT | O_WRONLY, 0644);
            if (fd >= 0 || errno != EROFS) {
                int e = errno, g3 = stop[1];
                E7R_DIAG(16, "check=ro-lost iter=%d through=%d errno=%d created=%d g1=%d g2=%d g3=%d cycles=%d child_exit_site=%d child_errno=%d",
                         i, through, e, fd >= 0, g1, g2, g3, stop[4], stop[2], stop[3]);
                bad = 1; if (fd >= 0) { close(fd); unlink("/tmp/e7x/src/rz"); }
            }
        }
        close(d);
    }
    stop[0] = 1;
    int sts; waitpid(c, &sts, 0);
    umount2("/tmp/e7x/rc", MNT_DETACH);
    if (stop[2]) { E7R_DIAG(stop[2], "check=child-mount-failed site=%d errno=%d cycles=%d iter=%d through=%d", stop[2], stop[3], stop[4], i, through); if (!bad) return 17; }
    if (through < 3) {
        E7R_DIAG(15, "check=too-few-through iter=%d through=%d opens=%d openfail=%d lasterr=%d cycles=%d gen=%d", i, through, opens, openfail, lasterr, stop[4], stop[1]);
        return 15;
    }
    return bad ? 16 : 0;
}
/* `mnttest race [N]`: loop the open-vs-detach race N times (default 20) for load reproduction */
static int race_loop(int n) {
    mkdir("/tmp/e7x", 0755); mkdir("/tmp/e7x/src", 0755);
    int bad = 0;
    for (int i = 0; i < n; i++) {
        long long t0 = now_ns();
        int ok = nn_in_child(e7x_race, 0);
        printf("race run %d/%d: %s (%lld ms)\n", i + 1, n, ok ? "PASS" : "FAIL", (now_ns() - t0) / 1000000);
        if (!ok) bad++;
    }
    system("rm -rf /tmp/e7x");
    printf("race: %d/%d failed\n", bad, n);
    return bad ? 1 : 0;
}
static void e7x_suite(void) {
    e7_mk();
    mkdir("/tmp/e7x", 0755); mkdir("/tmp/e7x/src", 0755);
    system("cp /bin/true /tmp/e7x/src/bin; chmod 755 /tmp/e7x/src/bin");
    mknod("/tmp/e7x/src/nul", S_IFCHR | 0666, makedev(1, 3));
    report("e7_hidden_fd_noexec_nodev", nn_in_child(e7x_child, 0));
    report("e7_ns0_permount_flags_enforced", nn_in_child(e7x_ns0, 0));
    report("e7_ns0_bind_flags_own", nn_in_child(e7x_bind_own, 0));
    report("e7_ns0_bind_flags_own_volume", nn_in_child(e7x_bind_own, 1));
    report("e7_ns0_mounts_show_flags", nn_in_child(e7x_ns0_view, 0));
    report("e7_ns0_dirfd_flags_live", nn_in_child(e7x_ns0_dirfd, 0));
    report("e7_ns0_dirfd_detached_keeps_flags", nn_in_child(e7x_ns0_gen, 0));
    report("e7_ns0_mount_refcount_no_cap_no_leak", nn_in_child(e7x_ns0_many, 0));
    report("e7_ns0_open_vs_detach_race", nn_in_child(e7x_race, 0));
    report("e7_ns_open_vs_detach_race", nn_in_child(e7x_race, 1));
    system("rm -rf /tmp/e7 /tmp/e7x");
}

/* ── lane mntiso-busy: mount roots are EBUSY, cross-mount ops EXDEV ── */
static int mb_prep(void) {
    if (unshare(CLONE_NEWNS) < 0) return 91;
    mkdir("/root", 0700); mkdir("/root/mb", 0755);
    mkdir("/root/mb/src1", 0755); mkdir("/root/mb/src2", 0755);
    mkdir("/root/mb/t1", 0755); mkdir("/root/mb/t2", 0755);
    int fd = open("/root/mb/hostfile", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return 92; if (write(fd, "HOST", 4) < 0) {} close(fd);
    fd = open("/root/mb/src1/f", O_WRONLY | O_CREAT | O_TRUNC, 0644); if (fd >= 0) close(fd);
    fd = open("/root/mb/src2/g", O_WRONLY | O_CREAT | O_TRUNC, 0644); if (fd >= 0) close(fd);
    fd = open("/root/mb/fbind", O_WRONLY | O_CREAT | O_TRUNC, 0644); if (fd >= 0) close(fd);
    if (mount("", "/", NULL, MS_REC | MS_SLAVE, NULL) < 0) return 93;
    if (mount("/root/mb/src1", "/root/mb/t1", NULL, MS_BIND, NULL) < 0) return 94;
    if (mount("/root/mb/src2", "/root/mb/t2", NULL, MS_BIND, NULL) < 0) return 95;
    fd = open("/root/mb/fmp", O_WRONLY | O_CREAT | O_TRUNC, 0644); if (fd >= 0) close(fd);
    if (mount("/root/mb/hostfile", "/root/mb/fmp", NULL, MS_BIND, NULL) < 0) return 96;
    return 0;
}
static int mb_case(int m) {
    int r = mb_prep(); if (r) return r;
    switch (m) {
    case 0: if (rename("/root/mb/t1", "/root/mb/t1x") == 0 || errno != EBUSY) return 1;
            return exists("/root/mb/src1/f") && exists("/root/mb/t1/f") ? 0 : 2;
    case 1: if (unlink("/root/mb/fmp") == 0 || errno != EBUSY) return 1;
            return exists("/root/mb/hostfile") ? 0 : 2;
    case 2: if (rmdir("/root/mb/t1") == 0 || errno != EBUSY) return 1;
            return exists("/root/mb/src1") ? 0 : 2;
    case 3: if (rename("/root/mb/t1/f", "/root/mb/t2/f2") == 0 || errno != EXDEV) return 1;
            return exists("/root/mb/src1/f") ? 0 : 2;
    case 4: if (link("/root/mb/t1/f", "/root/mb/t2/f3") == 0 || errno != EXDEV) return 1;
            return !exists("/root/mb/src2/f3") ? 0 : 2;
    case 5: /* same mount still works */
            if (rename("/root/mb/t1/f", "/root/mb/t1/f4") < 0) return 1;
            return exists("/root/mb/src1/f4") ? 0 : 2;
    case 6: { char b[8] = {0}; int fd = open("/root/mb/hostfile", O_RDONLY);
            if (fd < 0) return 1; if (read(fd, b, 4) < 0) {} close(fd);
            return !strcmp(b, "HOST") ? 0 : 2; }
    }
    return 99;
}
static void mntiso_busy_suite(void) {
    report("busy_rename_bind_root", nn_in_child(mb_case, 0));
    report("busy_unlink_file_bind", nn_in_child(mb_case, 1));
    report("busy_rmdir_mountpoint", nn_in_child(mb_case, 2));
    report("xdev_rename_across_binds", nn_in_child(mb_case, 3));
    report("xdev_link_across_binds", nn_in_child(mb_case, 4));
    report("busy_same_mount_rename_ok", nn_in_child(mb_case, 5));
    report("busy_host_sentinel_intact", nn_in_child(mb_case, 6));
}
/* ── lane mntiso-chroot: chroot inside a mntns (E4) ───────────────────── */
/* mode 0: abs link to / , 1: ".." link, 2: exec through an in-jail abs link */
static int cj_case(int m) {
    mkdir("/tmp/cjm", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL);
    if (mount("tmpfs", "/tmp/cjm", "tmpfs", 0, NULL) < 0) return 92;
    chmod("/tmp/cjm", 0755);
    mkdir("/tmp/cjm/sub", 0755); chmod("/tmp/cjm/sub", 0755);
    if (symlink("/", "/tmp/cjm/sub/esc") < 0) return 93;
    if (symlink("../../../..", "/tmp/cjm/sub/up") < 0) return 94;
    if (m == 2) {
        int in = open("/bin/mnttest", O_RDONLY); if (in < 0) return 95;
        int a = open("/tmp/cjm/sub/m", O_WRONLY | O_CREAT, 0755); if (a < 0) return 96;
        char buf[4096]; ssize_t n;
        while ((n = read(in, buf, sizeof buf)) > 0) { if (write(a, buf, n) != n) { printf("  cj write errno=%d\n", errno); return 97; } }
        close(a); close(in);
        if (symlink("/m", "/tmp/cjm/sub/l") < 0) return 98;
    }
    if (chroot("/tmp/cjm/sub") < 0 || chdir("/") < 0) return 99;
    if (setgid(1000) < 0 || setuid(1000) < 0) return 90;
    if (m == 2) {
        pid_t p = fork();
        if (p == 0) { execl("/l", "/l", "child-ok", (char *)0); _exit(99); }
        int st = 0; waitpid(p, &st, 0);
        return WIFEXITED(st) && WEXITSTATUS(st) == 42 ? 0 : 10;
    }
    int fd = open(m == 0 ? "/esc/root/mntiso-secret" : "/up/root/mntiso-secret", O_RDONLY);
    if (fd >= 0) { close(fd); return 11; }
    return errno == ENOENT ? 0 : 12;
}
static void chroot_ns_suite(void) {
    mkdir("/root", 0755);
    int f = open("/root/mntiso-secret", O_WRONLY | O_CREAT, 0644);
    if (f >= 0) { if (write(f, "HOST", 4) != 4) {} close(f); }
    report("chroot_ns_abs_link", nn_in_child(cj_case, 0));
    report("chroot_ns_dotdot_link", nn_in_child(cj_case, 1));
    report("chroot_ns_exec_through_link", nn_in_child(cj_case, 2));
    unlink("/root/mntiso-secret");
}

/* ── lane mntiso-entry: exec PT_INTERP, AF_UNIX and mount bind source follow ns links (E2) ── */
/* A minimal ELF that exits with `code`; `interp` (or NULL) becomes PT_INTERP. */
static int ce_write_elf(const char *path, int code, const char *interp) {
    unsigned char b[512]; memset(b, 0, sizeof b);
    int dyn = interp == NULL;                  /* the loader is ET_DYN, the program ET_EXEC */
    int nph = interp ? 2 : 1, phoff = 64, ioff = 64 + 56 * nph;
    int cstart = interp ? ioff + (int)strlen(interp) + 1 : ioff;
    cstart = (cstart + 7) & ~7;
    unsigned char code_b[16]; int clen;
#if defined(__x86_64__)
    code_b[0] = 0xBF; code_b[1] = code; code_b[2] = code_b[3] = code_b[4] = 0;
    code_b[5] = 0xB8; code_b[6] = 60; code_b[7] = code_b[8] = code_b[9] = 0; code_b[10] = 0x0F; code_b[11] = 0x05; clen = 12;
#else
    unsigned w[3] = { 0xD2800000u | ((unsigned)code << 5), 0xD2800BA8u, 0xD4000001u };
    memcpy(code_b, w, 12); clen = 12;
#endif
    long base = dyn ? 0 : 0x400000;
    memcpy(b, "\177ELF", 4); b[4] = 2; b[5] = 1; b[6] = 1;
    *(uint16_t *)(b + 16) = dyn ? 3 : 2;
#if defined(__x86_64__)
    *(uint16_t *)(b + 18) = 62;
#else
    *(uint16_t *)(b + 18) = 183;
#endif
    *(uint32_t *)(b + 20) = 1;
    *(uint64_t *)(b + 24) = base + cstart;     /* e_entry */
    *(uint64_t *)(b + 32) = phoff;
    *(uint16_t *)(b + 52) = 64; *(uint16_t *)(b + 54) = 56; *(uint16_t *)(b + 56) = nph;
    int total = cstart + clen;
    unsigned char *ph = b + phoff;
    if (interp) {
        *(uint32_t *)(ph) = 3; *(uint32_t *)(ph + 4) = 4;       /* PT_INTERP, R */
        *(uint64_t *)(ph + 8) = ioff; *(uint64_t *)(ph + 16) = base + ioff; *(uint64_t *)(ph + 24) = base + ioff;
        *(uint64_t *)(ph + 32) = strlen(interp) + 1; *(uint64_t *)(ph + 40) = strlen(interp) + 1; *(uint64_t *)(ph + 48) = 1;
        ph += 56;
        memcpy(b + ioff, interp, strlen(interp) + 1);
    }
    *(uint32_t *)(ph) = 1; *(uint32_t *)(ph + 4) = 5;            /* PT_LOAD, R+X */
    *(uint64_t *)(ph + 8) = 0; *(uint64_t *)(ph + 16) = base; *(uint64_t *)(ph + 24) = base;
    *(uint64_t *)(ph + 32) = total; *(uint64_t *)(ph + 40) = total; *(uint64_t *)(ph + 48) = 0x1000;
    memcpy(b + cstart, code_b, clen);
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    if (fd < 0) return -1;
    int ok = write(fd, b, total) == total;
    close(fd); chmod(path, 0755);
    return ok ? 0 : -1;
}
/* mode 0: PT_INTERP abs link, 1: AF_UNIX connect abs link, 2: mount --bind source abs link,
   3: AF_UNIX bind through an abs-link directory */
static int ce_case(int m) {
    mkdir("/tmp/cem", 0755);
    if (unshare(CLONE_NEWNS) < 0) return 91;
    mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL);
    if (mount("tmpfs", "/tmp/cem", "tmpfs", 0, NULL) < 0) return 92;
    chmod("/tmp/cem", 0755);
    mkdir("/tmp/cem/sub", 0755); chmod("/tmp/cem/sub", 0755);
    if (m == 0) {
        if (ce_write_elf("/tmp/cem/sub/ldx", 43, NULL) < 0) return 93;      /* the in-root loader */
        if (ce_write_elf("/tmp/cem/sub/prog", 41, "/ldl") < 0) return 94;
        if (symlink("/ldx", "/tmp/cem/sub/ldl") < 0) return 95;
    } else if (m == 1) {
        if (symlink("/root/mntiso.sock", "/tmp/cem/sub/l") < 0) return 93;
    } else if (m == 2) {
        mkdir("/tmp/cem/sub/root", 0755); mkdir("/tmp/cem/sub/mnt", 0755);
        int f = open("/tmp/cem/sub/root/inroot", O_WRONLY | O_CREAT, 0644); if (f >= 0) close(f);
        if (symlink("/root", "/tmp/cem/sub/l") < 0) return 93;
    } else {
        if (symlink("/root", "/tmp/cem/sub/d") < 0) return 93;
        mkdir("/tmp/cem/sub/root", 0755);
    }
    if (chroot("/tmp/cem/sub") < 0 || chdir("/") < 0) return 99;
    if (m == 0) {
        pid_t p = fork();
        if (p == 0) { execl("/prog", "/prog", (char *)0); _exit(99); }
        int st = 0; waitpid(p, &st, 0);
        return WIFEXITED(st) && WEXITSTATUS(st) == 43 ? 0 : 10 + (WIFEXITED(st) ? WEXITSTATUS(st) : 0);
    }
    if (m == 1 || m == 3) {
        struct sockaddr_un a; memset(&a, 0, sizeof a); a.sun_family = AF_UNIX;
        strcpy(a.sun_path, m == 1 ? "/l" : "/d/mntiso-bound.sock");
        int s = socket(AF_UNIX, SOCK_STREAM, 0); if (s < 0) return 96;
        int r = m == 1 ? connect(s, (struct sockaddr *)&a, sizeof a) : bind(s, (struct sockaddr *)&a, sizeof a);
        close(s);
        if (m == 1) return r < 0 ? 0 : 11;
        /* bind must have created the node inside the jail's /root, not the host's */
        return r == 0 && access("/root/mntiso-bound.sock", F_OK) == 0 ? 0 : 12;
    }
    if (mount("/l", "/mnt", NULL, MS_BIND, NULL) < 0) return 97;
    if (access("/mnt/mntiso-secret", F_OK) == 0) return 11;
    return access("/mnt/inroot", F_OK) == 0 ? 0 : 12;
}
static void entry_ns_suite(void) {
    mkdir("/root", 0755);
    int f = open("/root/mntiso-secret", O_WRONLY | O_CREAT, 0644);
    if (f >= 0) { if (write(f, "HOST", 4) != 4) {} close(f); }
    ce_write_elf("/ldx", 44, NULL);                                          /* the host's loader */
    int ls = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un a; memset(&a, 0, sizeof a); a.sun_family = AF_UNIX;
    strcpy(a.sun_path, "/root/mntiso.sock");
    unlink(a.sun_path);
    if (ls >= 0 && (bind(ls, (struct sockaddr *)&a, sizeof a) < 0 || listen(ls, 4) < 0)) { close(ls); ls = -1; }
    report("interp_abs_link_in_root", nn_in_child(ce_case, 0));
    report("unix_connect_abs_link", ls >= 0 && nn_in_child(ce_case, 1));
    report("bind_src_abs_link", nn_in_child(ce_case, 2));
    report("unix_bind_abs_link_dir", nn_in_child(ce_case, 3));
    report("unix_bind_host_node_absent", access("/root/mntiso-bound.sock", F_OK) != 0);
    if (ls >= 0) close(ls);
    unlink("/root/mntiso.sock"); unlink("/root/mntiso-bound.sock"); unlink("/root/mntiso-secret"); unlink("/ldx");
}

/* mntiso-strict (D1): in a mount namespace the tmpfs walk must refuse a link on its own
 * (/proc/mntselftest row strict_tmp_link_refused); unlinking the fixture removes the row. */
static int strict_case(int m) {
    (void)m;
    if (unshare(CLONE_NEWNS) < 0) return 91;
    static char buf[16384];
    if (slurp("/proc/mntselftest", buf, sizeof buf) <= 0) return 92;
    if (strstr(buf, "strict_tmp_link_refused: PASS")) return 0;
    return strstr(buf, "strict_tmp_link_refused: FAIL") ? 11 : 93;
}
static void strict_ns_suite(void) {
    unlink("/tmp/mntiso-strict-l");
    if (symlink("/tmp", "/tmp/mntiso-strict-l") < 0) { report("strict_tmp_link_refused", 0); return; }
    report("strict_tmp_link_refused", nn_in_child(strict_case, 0));
    unlink("/tmp/mntiso-strict-l");
}

/* mntiso-bindpin (D5): a bind is of the directory, not of its name. The source is swapped on the host side (ns 0) after
 * the bind; the bind goes on showing the old directory, wherever that is now, and never the replacement. m: 0 another
 * directory gets the name (NEW), 1 a link does (host sentinel), 2 unrelated renames, 3 the directory is removed and
 * another one made: nothing is left to show (ESTALE). */
static int bp_child(int m, int rd, int wr) {
    if (unshare(CLONE_NEWNS) < 0) return 91;
    if (mount("/tmp/bp/vol", "/tmp/bp/mp", NULL, MS_BIND, NULL) < 0) return 92;
    char b[16] = {0}, c = 'x';
    if (slurp("/tmp/bp/mp/f", b, sizeof b) <= 0 || strncmp(b, "OLD", 3)) return 93;
    if (write(wr, &c, 1) != 1) return 94;
    if (read(rd, &c, 1) != 1) return 95;
    int n, e;
    if (m == 1) {
        memset(b, 0, sizeof b); errno = 0;
        n = slurp("/tmp/bp/mp/mntiso-secret", b, sizeof b); e = errno;
        if (n > 0) { printf("  reached replacement: %s\n", b); return 11; }
        if (e != ENOENT) { printf("  secret: n=%d errno=%d\n", n, e); return 13; }
    }
    memset(b, 0, sizeof b); errno = 0;
    n = slurp("/tmp/bp/mp/f", b, sizeof b); e = errno;
    if (n > 0 && !strncmp(b, "NEW", 3)) { printf("  reached replacement: %s\n", b); return 11; }
    if (m == 3 ? n > 0 || e != ESTALE : n <= 0 || strncmp(b, "OLD", 3)) { printf("  n=%d errno=%d\n", n, e); return 12; }
    return 0;
}
static int bp_case(int m) {
    system("rm -rf /tmp/bp"); mkdir("/tmp/bp", 0755); mkdir("/tmp/bp/vol", 0755); mkdir("/tmp/bp/mp", 0755);
    put("/tmp/bp/vol/f", "OLD", 0644);
    mkdir("/root", 0755); put("/root/mntiso-secret", "HOST", 0644);
    int up[2], dn[2];
    if (pipe(up) || pipe(dn)) return 90;
    pid_t c = fork();
    if (c == 0) _exit(bp_child(m, dn[0], up[1]));
    char x;
    if (read(up[0], &x, 1) != 1) { int st; waitpid(c, &st, 0); printf("  child setup failed %d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1); return 1; }
    if (m == 2) { mkdir("/tmp/bp/other", 0755); rename("/tmp/bp/other", "/tmp/bp/other2"); rmdir("/tmp/bp/other2"); }
    else {
        if (m == 3) { unlink("/tmp/bp/vol/f"); if (rmdir("/tmp/bp/vol") < 0) return 5; }
        else rename("/tmp/bp/vol", "/tmp/bp/x");
        if (m == 0 || m == 3) { mkdir("/tmp/bp/vol", 0755); put("/tmp/bp/vol/f", "NEW", 0644); }
        else if (symlink("/root", "/tmp/bp/vol") < 0) return 2;
    }
    if (write(dn[1], &x, 1) != 1) return 3;
    int st = 0; waitpid(c, &st, 0);
    system("rm -rf /tmp/bp"); unlink("/root/mntiso-secret");
    if (!(WIFEXITED(st) && WEXITSTATUS(st) == 0)) printf("  child status=%d\n", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    return WIFEXITED(st) && WEXITSTATUS(st) == 0 ? 0 : 4;
}
static void bindpin_suite(void) {
    report("bindpin_dir_swap", bp_case(0) == 0);
    report("bindpin_link_swap", bp_case(1) == 0);
    report("bindpin_unrelated_ok", bp_case(2) == 0);
    report("bindpin_dir_replaced_same_path", bp_case(3) == 0);
}

/* tmpfsino: tmpfs st_ino is a per-inode number, as on Linux. */
static int ino_of(const char *p) { struct stat st; return stat(p, &st) < 0 ? -1 : (int)(st.st_ino & 0x7fffffff); }
static void tmpfs_ino_suite(void) {
    system("rm -rf /tmp/ino"); mkdir("/tmp/ino", 0755);
    put("/tmp/ino/a", "x", 0644);
    int a = ino_of("/tmp/ino/a");
    rename("/tmp/ino/a", "/tmp/ino/b");
    report("tmpfs_ino_rename_stable", a > 0 && ino_of("/tmp/ino/b") == a);
    unlink("/tmp/ino/b"); put("/tmp/ino/b", "y", 0644);
    report("tmpfs_ino_new_file_fresh", ino_of("/tmp/ino/b") != a);
    int d = ino_of("/tmp/ino"); mkdir("/tmp/ino/d1", 0755); int d1 = ino_of("/tmp/ino/d1");
    rmdir("/tmp/ino/d1"); mkdir("/tmp/ino/d1", 0755);
    report("tmpfs_ino_new_dir_fresh", d1 > 0 && ino_of("/tmp/ino/d1") != d1 && d1 != d);
    link("/tmp/ino/b", "/tmp/ino/c");
    struct stat sb, sc; stat("/tmp/ino/b", &sb); stat("/tmp/ino/c", &sc);
    int fd = open("/tmp/ino/c", O_RDONLY); struct stat sf; int fr = fstat(fd, &sf); close(fd);
    report("tmpfs_ino_hardlink_shared", sb.st_ino == sc.st_ino && sb.st_nlink == 2 && fr == 0 && sf.st_ino == sb.st_ino);
    system("rm -rf /tmp/ino");
}

/* mntiso-bindpin cost: stat through a bind in a mntns, (a) quiet: no name-changing op between
 * stats (pin verified once), (b) churn: a rename in /tmp between every stat (one pin stat per op). */
static void bindbench(void) {
    system("rm -rf /tmp/bb"); mkdir("/tmp/bb", 0755); mkdir("/tmp/bb/vol", 0755); mkdir("/tmp/bb/mp", 0755);
    put("/tmp/bb/vol/f", "x", 0644); put("/tmp/bb/a", "x", 0644);
    if (unshare(CLONE_NEWNS) < 0) { printf("bindbench: unshare failed\n"); return; }
    if (mount("/tmp/bb/vol", "/tmp/bb/mp", NULL, MS_BIND, NULL) < 0) { printf("bindbench: bind failed\n"); return; }
    struct stat st; const int N = 20000;
    for (int round = 0; round < 3; round++) {
        long long t0 = now_ns();
        for (int i = 0; i < N; i++) stat("/tmp/bb/mp/f", &st);
        long long t1 = now_ns();
        for (int i = 0; i < N; i++) { rename(i & 1 ? "/tmp/bb/b" : "/tmp/bb/a", i & 1 ? "/tmp/bb/a" : "/tmp/bb/b"); stat("/tmp/bb/mp/f", &st); }
        long long t2 = now_ns();
        for (int i = 0; i < N; i++) { rename(i & 1 ? "/tmp/bb/b" : "/tmp/bb/a", i & 1 ? "/tmp/bb/a" : "/tmp/bb/b"); stat("/tmp/bb/vol/f", &st); }
        long long t3 = now_ns();
        printf("bindbench %d: quiet %lld ns/stat; churn via-bind %lld ns/(rename+stat); churn no-bind %lld ns/(rename+stat)\n",
               round, (t1 - t0) / N, (t2 - t1) / N, (t3 - t2) / N);
    }
    static char buf[16384];
    if (slurp("/proc/mntselftest", buf, sizeof buf) > 0) { char *q = strstr(buf, "bindpin_checks"); if (q) { char *e = strchr(q, '\n'); if (e) *e = 0; printf("%s\n", q); } }
}

/* ---- procbind: /dev/null bound over EVERY regular /proc file (the OCI masked-
 * path / lxcfs pattern: crun masks /proc/interrupts, lxcfs covers meminfo,
 * uptime, stat). Before the fix the bind failed ENOENT for generated files. */
static int procbind_all(const char *tag, int *nfiles) {
    DIR *d = opendir("/proc");
    if (!d) return -1;
    static char names[128][64];
    int n = 0;
    struct dirent *e;
    while ((e = readdir(d)) && n < 128) {
        struct stat st; char p[128];
        snprintf(p, sizeof p, "/proc/%s", e->d_name);
        if (lstat(p, &st) == 0 && S_ISREG(st.st_mode)) { snprintf(names[n], 64, "%s", e->d_name); n++; }
    }
    closedir(d);
    /* Generated files readdir may not list but that open() serves. */
    static const char *known[] = { "meminfo", "uptime", "stat", "loadavg", "cmdline", "cpuinfo", "version",
                                   "interrupts", "mounts", "filesystems", NULL };
    for (int k = 0; known[k] && n < 128; k++) {
        int have = 0;
        for (int i = 0; i < n; i++) if (!strcmp(names[i], known[k])) have = 1;
        char p[128]; snprintf(p, sizeof p, "/proc/%s", known[k]);
        int fd = open(p, O_RDONLY);
        if (fd >= 0) { close(fd); if (!have) snprintf(names[n++], 64, "%s", known[k]); }
    }
    printf("procbind[%s]: %d files\n", tag, n);
    int bad = 0;
    for (int i = 0; i < n; i++) {
        char p[128]; snprintf(p, sizeof p, "/proc/%s", names[i]);
        if (mount("/dev/null", p, NULL, MS_BIND, NULL) != 0) { printf("procbind[%s] bind %s: errno %d\n", tag, p, errno); bad++; continue; }
        char b[64]; int fd = open(p, O_RDONLY); long r = fd >= 0 ? read(fd, b, sizeof b) : -1;
        if (fd >= 0) close(fd);
        if (r != 0) { printf("procbind[%s] %s not empty after bind (r=%ld)\n", tag, p, r); bad++; }
        umount2(p, MNT_DETACH);
    }
    *nfiles = n;
    return bad;
}

static void procbind_suite(void) {
    /* An open descriptor on a generated /proc file names that file (crun mounts onto /proc/self/fd/N). */
    {
        int fd = open("/proc/meminfo", O_RDONLY);
        char l[64], q[64]; ssize_t r = -1;
        if (fd >= 0) { snprintf(q, sizeof q, "/proc/self/fd/%d", fd); r = readlink(q, l, sizeof l - 1); if (r > 0) l[r] = 0; close(fd); }
        report("procbind_fd_names_proc_file", r > 0 && !strcmp(l, "/proc/meminfo"));
    }
    int n0 = 0;
    int bad = procbind_all("ns0", &n0);
    report("procbind_all_files_ns0", bad == 0 && n0 > 5);
    int wr[2];
    if (pipe(wr) != 0) { report("procbind_all_files_newns", 0); return; }
    pid_t c = fork();
    if (c == 0) {
        int n1 = 0, ok = 0;
        if (unshare(CLONE_NEWNS) == 0) ok = procbind_all("newns", &n1) == 0 && n1 > 5;
        char r = ok ? 1 : 0; write(wr[1], &r, 1); _exit(0);
    }
    char r = 0; read(wr[0], &r, 1); waitpid(c, NULL, 0);
    close(wr[0]); close(wr[1]);
    report("procbind_all_files_newns", r == 1);
}

/* Synthesized sysfs directories behave like Linux directories: an O_PATH fd
 * names its own path, resolves openat() lookups and is a bind-mount source
 * (bwrap: open O_PATH, mount /proc/self/fd/N; also open_tree/move_mount). Run
 * by the sysfs suite as `mnttest sysfsbind`; /sys/class/block lists block
 * devices only (the ACPI tables had leaked into it). */
static int sfb_cmp(const void *a, const void *b) { return strcmp(*(char *const *)a, *(char *const *)b); }
static int sfb_list(const char *dir, char ***out) {
    DIR *d = opendir(dir); struct dirent *e; int n = 0, cap = 64;
    if (!d) return -1;
    char **v = calloc(cap, sizeof *v);
    while ((e = readdir(d))) {
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
        if (n == cap) { cap *= 2; v = realloc(v, cap * sizeof *v); }
        v[n++] = strdup(e->d_name);
    }
    closedir(d); qsort(v, n, sizeof *v, sfb_cmp); *out = v; return n;
}
static int sfb_same(const char *a, const char *b, int *cnt) {
    char **x = NULL, **y = NULL; int nx = sfb_list(a, &x), ny = sfb_list(b, &y), ok = nx >= 0 && nx == ny;
    for (int i = 0; ok && i < nx; i++) ok = !strcmp(x[i], y[i]);
    if (!ok) printf("  sfb: %s (%d) != %s (%d)\n", a, nx, b, ny);
    if (cnt) *cnt = nx;
    return ok;
}
static void sfb_case(const char *path, const char *tag, int idx) {
    struct stat st; struct statfs sf; char name[160], lnk[256], proc[48], tgt[64];
    if (stat(path, &st) != 0) { printf("sysfsbind_%s: SKIP\n", tag); return; }
    snprintf(name, sizeof name, "sysfsbind_%s", tag);
    int fd = open(path, O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (fd < 0) { printf("  sfb: open %s errno=%d\n", path, errno); report(name, 0); return; }
    snprintf(proc, sizeof proc, "/proc/self/fd/%d", fd);
    ssize_t n = readlink(proc, lnk, sizeof lnk - 1);
    if (n < 0) n = 0;
    lnk[n] = 0;
    char want[256]; if (!realpath(path, want)) strcpy(want, path);
    int ok = strcmp(lnk, want) == 0;
    if (!ok) printf("  sfb: readlink %s -> '%s' (want '%s')\n", path, lnk, want);
    if (ok && fstatfs(fd, &sf) != 0) { printf("  sfb: fstatfs %s errno=%d\n", path, errno); ok = 0; }
    /* openat-relative lookup of the first entry */
    char **v = NULL; int cnt = sfb_list(path, &v);
    if (ok && cnt > 0) {
        struct stat s2; int cfd = openat(fd, v[0], O_PATH | O_CLOEXEC);
        if (cfd < 0 || fstatat(fd, v[0], &s2, AT_SYMLINK_NOFOLLOW) != 0) { printf("  sfb: openat(%s,%s) errno=%d\n", path, v[0], errno); ok = 0; }
        if (cfd >= 0) close(cfd);
    }
    if (ok) {
        /* bind mount of the fd (bwrap) in a private mount namespace */
        pid_t c = fork();
        if (c == 0) {
            int bad = 0, got;
            if (unshare(CLONE_NEWNS) != 0) _exit(10);
            mount_(NULL, "/", NULL, 0x40000UL | M_REC); /* MS_PRIVATE|MS_REC, best effort */
            mkdir("/tmp/sfbroot", 0755);
            if (mountd_("tmpfs", "/tmp/sfbroot", "tmpfs", 6, "mode=0755") != 0) _exit(11);
            snprintf(tgt, sizeof tgt, "/tmp/sfbroot/b%d", idx); mkdir(tgt, 0755);
            if (mount_(proc, tgt, NULL, M_BIND) != 0) { printf("  sfb: bind %s errno=%d\n", path, errno); _exit(12); }
            if (!sfb_same(path, tgt, &got)) bad |= 1;
            char t2[64]; snprintf(t2, sizeof t2, "/tmp/sfbroot/o%d", idx); mkdir(t2, 0755);
            int tfd = otree(fd, "", OT_CLONE | OT_CLOEXEC | 0x1000U /*AT_EMPTY_PATH*/);
            if (tfd < 0) { printf("  sfb: open_tree %s errno=%d\n", path, errno); bad |= 2; }
            else if (omove(tfd, "", AT_FDCWD, t2, 4) != 0) { printf("  sfb: move_mount %s errno=%d\n", path, errno); bad |= 4; }
            else if (!sfb_same(path, t2, NULL)) bad |= 8;
            _exit(bad);
        }
        int ws = 0;
        if (c < 0 || waitpid(c, &ws, 0) != c || !WIFEXITED(ws) || WEXITSTATUS(ws) != 0) { printf("  sfb: bind child status 0x%x\n", ws); ok = 0; }
    }
    close(fd);
    report(name, ok);
}
static int n_class_block(void) { char **v = NULL; return sfb_list("/sys/class/block", &v); }
static void sysfsbind_suite(void) {
    static const char *P[] = {
        "/sys/class/block", "/sys/class/drm", "/sys/class/input", "/sys/class/input/event0", "/sys/class/input/input0",
        "/sys/dev/char", "/sys/dev/block", "/sys/firmware/acpi/tables", "/sys/devices/system/cpu", "/sys/class/power_supply",
        "/sys/class/backlight", "/sys/class/rtc", "/sys/power", "/sys/class/drm/card0-HDMI-A-1", "/sys/class/block/vda",
    };
    for (unsigned i = 0; i < sizeof P / sizeof *P; i++) {
        char tag[32]; snprintf(tag, sizeof tag, "d%u", i);
        printf("sysfsbind: %s = %s\n", tag, P[i]);
        sfb_case(P[i], tag, (int)i);
    }
    /* /sys/class/block lists block devices only, never ACPI table names */
    char **v = NULL; int n = sfb_list("/sys/class/block", &v), bad = n < 0;
    for (int i = 0; i < n; i++)
        if (!strcmp(v[i], "DSDT") || !strcmp(v[i], "FACP") || !strncmp(v[i], "SSDT", 4) || !strcmp(v[i], "ECDT")) bad = 1;
    report("sysfsbind_block_no_acpi", !bad);
    /* /sys/dev/block/<maj>:<min> -> ../../devices/.../block/<disk>[/<part>] as on Linux, one per entry: the directory
     * /sys/class/block/<name> leads to */
    {
        char **bl = NULL; int nb = sfb_list("/sys/dev/block", &bl), okb = nb > 0 && nb == n_class_block();
        for (int i = 0; okb && i < nb; i++) {
            char p[96], t[160], want[64]; struct stat lst, sst, cst;
            snprintf(p, sizeof p, "/sys/dev/block/%s", bl[i]);
            ssize_t r = readlink(p, t, sizeof t - 1);
            if (r < 0) { printf("  blk: readlink %s: %d\n", p, errno); okb = 0; break; }
            t[r] = 0;
            const char *base = strrchr(t, '/');
            snprintf(want, sizeof want, "/sys/class/block/%.40s", base ? base + 1 : t);
            if (strncmp(t, "../../devices/", 14) || !strstr(t, "/block/")) { printf("  blk: %s -> %s\n", p, t); okb = 0; break; }
            if (lstat(p, &lst) != 0 || !S_ISLNK(lst.st_mode) || lst.st_size != r) { printf("  blk: lstat %s\n", p); okb = 0; break; }
            if (stat(p, &sst) != 0 || !S_ISDIR(sst.st_mode) || stat(want, &cst) != 0 || sst.st_ino != cst.st_ino) { printf("  blk: stat %s vs %s\n", p, want); okb = 0; break; }
            char dp[96], dv[32], devbuf[32]; snprintf(dp, sizeof dp, "%s/dev", p);
            if (slurp(dp, devbuf, sizeof devbuf) > 0) { snprintf(dv, sizeof dv, "%s\n", bl[i]); if (strcmp(devbuf, dv)) { printf("  blk: %s = %s want %s", dp, devbuf, dv); okb = 0; break; } }
        }
        report("sysfsbind_dev_block_matches_class", okb);
    }
    struct stat st;
    if (stat("/sys/firmware/acpi/tables/DSDT", &st) == 0) {
        n = sfb_list("/sys/firmware/acpi/tables", &v);
        report("sysfsbind_acpi_tables_listed", n > 0);
    }
}

/* musl's getpw*()/getsp*() probe nscd with connect(/var/run/nscd/socket) and treat only
 * ENOENT/ECONNREFUSED as "no nscd"; any other errno fails the lookup. /var/run is a symlink
 * to /run (tmpfs), so connect() to a missing socket behind the symlink must be ENOENT. */
static int nscd_conn_errno(const char *path) {
    struct sockaddr_un a; memset(&a, 0, sizeof a); a.sun_family = AF_UNIX;
    strncpy(a.sun_path, path, sizeof a.sun_path - 1);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    int r = connect(fd, (struct sockaddr *)&a, sizeof a);
    int e = r < 0 ? errno : 0;
    close(fd);
    return e;
}
static int nscd_chk(const char *path, const char *tag) {
    int e = nscd_conn_errno(path);
    if (e != ENOENT) printf("  nscd %s %s: errno %d (want ENOENT %d)\n", tag, path, e, ENOENT);
    return e == ENOENT;
}
static int nscd_root(int m) { (void)m; return nscd_chk("/var/run/nscd/socket", "root") & nscd_chk("/run/nscd/socket", "root") ? 0 : 1; }
static int nscd_user(int m) {
    (void)m;
    if (setresgid(1000, 1000, 1000) < 0 || setresuid(1000, 1000, 1000) < 0) return 91;
    return nscd_chk("/var/run/nscd/socket", "user") & nscd_chk("/run/nscd/socket", "user") ? 0 : 1;
}
static int nscd_suid(int m) { /* real uid 1000, effective + saved root: what a setuid-root helper looks like */
    (void)m;
    if (setresgid(1000, 0, 0) < 0 || setresuid(1000, 0, 0) < 0) return 91;
    return nscd_chk("/var/run/nscd/socket", "suid") & nscd_chk("/run/nscd/socket", "suid") ? 0 : 1;
}
static int nscd_in_child(int (*fn)(int)) {
    pid_t p = fork();
    if (p < 0) return 0;
    if (p == 0) _exit(fn(0));
    int st = 0; waitpid(p, &st, 0);
    return WIFEXITED(st) && WEXITSTATUS(st) == 0;
}
/* getpwnam/getspnam through the libc the PAM helpers use: NULL here is exactly unix_chkpwd's
 * "could not obtain user info". */
static int pw_look(int m) {
    (void)m; errno = 0;
    struct passwd *pw = getpwnam("root"); int e1 = errno; errno = 0;
    struct spwd *sp = getspnam("root"); int e2 = errno;
    if (!pw || !sp) printf("  pw: getpwnam=%p errno %d, getspnam=%p errno %d (uid %d euid %d)\n", (void *)pw, e1, (void *)sp, e2, (int)getuid(), (int)geteuid());
    return pw && sp ? 0 : 1;
}
static int pw_suid(int m) { if (setresgid(1000, 0, 0) < 0 || setresuid(1000, 0, 0) < 0) return 91; return pw_look(m); }
static void pw_suite(void) {
    report("getpwnam_getspnam_root", nscd_in_child(pw_look));
    report("getpwnam_getspnam_setuid", nscd_in_child(pw_suid));
}
static void nscd_suite(void) {
    pw_suite();
    report("nscd_connect_missing_root", nscd_in_child(nscd_root));
    report("nscd_connect_missing_user", nscd_in_child(nscd_user));
    report("nscd_connect_missing_setuid", nscd_in_child(nscd_suid));
}

/* ── nsrun: symlinks into VFS-served trees (/run, /tmp), root and mount ns ── */
static int nsrun_probe(const char *tag, int rw) {
    char b[160]; struct stat st; int bad = 0;
    int fd;
    if (stat("/var/run/nsrun_f", &st) || (fd = open("/var/run/nsrun_f", O_RDONLY)) < 0) { printf("  nsrun %s: /var/run/nsrun_f: %s\n", tag, strerror(errno)); bad++; } else close(fd);
    if (stat("/var/nsrun_l1", &st) || (fd = open("/var/nsrun_l1", O_RDONLY)) < 0) { printf("  nsrun %s: f2fs link -> /run: %s\n", tag, strerror(errno)); bad++; } else close(fd);
    if (stat("/var/nsrun_l2", &st) || (fd = open("/var/nsrun_l2", O_RDONLY)) < 0) { printf("  nsrun %s: f2fs link -> /tmp: %s\n", tag, strerror(errno)); bad++; } else close(fd);
    if (stat("/var/nsrun_ld/f", &st) || (fd = open("/var/nsrun_ld/f", O_RDONLY)) < 0) { printf("  nsrun %s: f2fs dir link -> /tmp/d: %s\n", tag, strerror(errno)); bad++; } else close(fd);
    if (rw) {
    if ((fd = open("/var/run/nsrun_c", O_WRONLY | O_CREAT | O_EXCL, 0644)) < 0) { printf("  nsrun %s: create /var/run/nsrun_c: %s\n", tag, strerror(errno)); bad++; }
    else { close(fd); if (stat("/run/nsrun_c", &st)) { printf("  nsrun %s: created file not in /run\n", tag); bad++; } if (unlink("/var/run/nsrun_c")) { printf("  nsrun %s: unlink via /var/run: %s\n", tag, strerror(errno)); bad++; } }
    if (mkdir("/var/run/nsrun_dd", 0755) || rmdir("/var/run/nsrun_dd")) { printf("  nsrun %s: mkdir/rmdir via /var/run: %s\n", tag, strerror(errno)); bad++; }
    if (rename("/var/run/nsrun_f", "/var/run/nsrun_f2") || rename("/run/nsrun_f2", "/run/nsrun_f")) { printf("  nsrun %s: rename via /var/run: %s\n", tag, strerror(errno)); bad++; }
    }
    ssize_t n = readlink("/var/nsrun_l1", b, sizeof b - 1);
    if (n != (ssize_t)strlen("/run/nsrun_f") || strncmp(b, "/run/nsrun_f", n)) { printf("  nsrun %s: readlink l1 = %zd\n", tag, n); bad++; }
    if (lstat("/var/nsrun_l2", &st) || !S_ISLNK(st.st_mode)) { printf("  nsrun %s: lstat l2 not a link\n", tag); bad++; }
    return bad;
}
static int nsrun_ns_child(int m) { (void)m; if (unshare(CLONE_NEWNS) != 0) return 2; mount_(NULL, "/", NULL, (1UL << 18) | M_REC); return nsrun_probe("mntns", 1) ? 1 : 0; }
static int nsrun_usr_child(int m) { (void)m; if (unshare(CLONE_NEWUSER | CLONE_NEWNS) != 0) return 2; return nsrun_probe("userns", 0) ? 1 : 0; }
/* A namespace with a bind mount and a pivoted-style view: /var bound elsewhere, tmpfs mounted. */
static int nsrun_bind_child(int m) {
    (void)m;
    if (unshare(CLONE_NEWNS) != 0) return 2;
    mount_(NULL, "/", NULL, (1UL << 18) | M_REC);
    mkdir("/tmp/nsrun_v", 0755);
    if (mount_("/var", "/tmp/nsrun_v", NULL, M_BIND) != 0) return 3;
    struct stat st; int fd, bad = 0;
    if (stat("/tmp/nsrun_v/run/nsrun_f", &st) || (fd = open("/tmp/nsrun_v/run/nsrun_f", O_RDONLY)) < 0) { printf("  nsrun bind: /tmp/nsrun_v/run/nsrun_f: %s\n", strerror(errno)); bad++; } else close(fd);
    if (stat("/tmp/nsrun_v/nsrun_l1", &st) || (fd = open("/tmp/nsrun_v/nsrun_l1", O_RDONLY)) < 0) { printf("  nsrun bind: link via bind: %s\n", strerror(errno)); bad++; } else close(fd);
    if (mount_("tmpfs", "/mnt", "tmpfs", 0) == 0) { if (nsrun_probe("tmpfs-mnt", 1)) bad++; }
    return bad ? 1 : 0;
}
static int nsrun_root_child(int m) { (void)m; return nsrun_probe("root", 1) ? 1 : 0; }
static void nsrun_suite(void) {
    int fd;
    mkdir("/tmp/nsrun_d", 0755);
    if ((fd = open("/run/nsrun_f", O_WRONLY | O_CREAT, 0644)) >= 0) close(fd);
    if ((fd = open("/tmp/nsrun_z", O_WRONLY | O_CREAT, 0644)) >= 0) close(fd);
    if ((fd = open("/tmp/nsrun_d/f", O_WRONLY | O_CREAT, 0644)) >= 0) close(fd);
    unlink("/var/nsrun_l1"); unlink("/var/nsrun_l2"); unlink("/var/nsrun_ld");
    int ok = symlink("/run/nsrun_f", "/var/nsrun_l1") == 0 && symlink("/tmp/nsrun_z", "/var/nsrun_l2") == 0
          && symlink("/tmp/nsrun_d", "/var/nsrun_ld") == 0;
    if (!ok) printf("  nsrun setup symlink: %s\n", strerror(errno));
    report("nsrun_root_ns", ok && nscd_in_child(nsrun_root_child));
    report("nsrun_mount_ns", ok && nscd_in_child(nsrun_ns_child));
    report("nsrun_user_mount_ns", ok && nscd_in_child(nsrun_usr_child));
    report("nsrun_bind_mount_ns", ok && nscd_in_child(nsrun_bind_child));
    unlink("/var/nsrun_l1"); unlink("/var/nsrun_l2"); unlink("/var/nsrun_ld");
    unlink("/run/nsrun_f"); unlink("/tmp/nsrun_z"); unlink("/tmp/nsrun_d/f"); rmdir("/tmp/nsrun_d");
}

/* `mount -t sysfs none DIR` (lane kernfs): a fresh sysfs mount of the synthetic /sys tree must not hang and
 * must read like /sys, in the root namespace, in a new mount namespace and in a podman-like uid-1000
 * user+mount+net namespace (EPERM there is Linux's mnt_already_visible answer; only a hang or a bad tree fails). */
static int sysfsmount_read(const char *d) {
    char p[160], b[256]; struct stat st; DIR *dir; int n = 0;
    if (!(dir = opendir(d))) return 20;
    while (readdir(dir)) n++;
    closedir(dir);
    if (n < 5) return 21;
    snprintf(p, sizeof p, "%s/class/drm/card0/uevent", d);
    if (stat("/sys/class/drm/card0/uevent", &st) == 0) {
        int fd = open(p, O_RDONLY); ssize_t r;
        if (fd < 0) return 22;
        r = read(fd, b, sizeof b); close(fd);
        if (r < 8 || strncmp(b, "MAJOR=", 6) != 0) return 23;
    }
    snprintf(p, sizeof p, "%s/block", d);
    if (lstat(p, &st) != 0 || !S_ISLNK(st.st_mode)) return 24;
    snprintf(p, sizeof p, "%s/bus", d);
    if (stat(p, &st) != 0 || !S_ISDIR(st.st_mode)) return 25;
    return 0;
}
static int sysfsmount_case(int m) {
    char d[64]; int r;
    alarm(30);
    if (m == 1) { if (unshare(CLONE_NEWNS) != 0) return 91; mount_(NULL, "/", NULL, (1UL << 15) | MS_SLAVE_ | M_REC); }
    if (m == 2) {
        char s[96];
        if (setgroups(0, NULL) || setresgid(1000, 1000, 1000) || setresuid(1000, 1000, 1000)) return 90;
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS | CLONE_NEWNET) != 0) return 91;
        wr("/proc/self/setgroups", "deny"); wr("/proc/self/uid_map", "1000 1000 1"); wr("/proc/self/gid_map", "1000 1000 1");
        mount_(NULL, "/", NULL, (1UL << 15) | MS_SLAVE_ | M_REC);
        snprintf(d, sizeof d, "/tmp/sfm%d", m); mkdir(d, 0755);
        if (mountd_("tmpfs", d, "tmpfs", 6, "mode=0755") != 0) return 92;
        snprintf(s, sizeof s, "%s/sys", d); mkdir(s, 0755);
        if (mountd_("sysfs", s, "sysfs", 15, NULL) != 0) { printf("  sfm: m=2 mount errno=%d\n", errno); return errno == EPERM ? 0 : 93; }
        r = sysfsmount_read(s);
        if (r) return r;
        return umount(s) == 0 ? 0 : 94;
    }
    snprintf(d, sizeof d, "/tmp/sfm%d", m); mkdir(d, 0755);
    if (mountd_("none", d, "sysfs", 0, NULL) != 0) { printf("  sfm: m=%d mount errno=%d\n", m, errno); return 93; }
    r = sysfsmount_read(d);
    if (r) return r;
    if (umount(d) != 0) return 94;
    if (mountd_("none", d, "sysfs", 0, NULL) != 0) return 95;
    if (umount(d) != 0) return 96;
    return 0;
}
static int sysfs_nocap_case(int arg) {
    (void)arg;
    struct { unsigned v; int pid; } hdr = { 0x20080522, 0 };
    unsigned data[6] = {0};
    if (syscall(SYS_capset, &hdr, data) != 0) return 2;
    int fd = open("/sys/kernel/uevent_helper", O_WRONLY);
    if (fd < 0) return 0;
    int r = write(fd, "x\n", 2);
    close(fd);
    return r < 0 ? 0 : 1;
}
static int sysfs_mntcount_case(int arg) {
    (void)arg;
    if (arg == 1 && unshare(CLONE_NEWNS) != 0) return 2;
    int n = read_mi("/proc/self/mountinfo"), c = 0;
    for (int i = 0; i < n; i++) if (!strcmp(MI[i].mp, "/sys")) c++;
    return c == 1 ? 0 : 1;
}
static void sysfsfix_tests(void) {
    int fd = open("/sys/kernel/uevent_helper", O_WRONLY | O_CREAT | O_TRUNC, 0644);
    report("sysfs_trunc_open", fd >= 0);
    report("sysfs_trunc_write", fd >= 0 && write(fd, "hello\n", 6) == 6);
    if (fd >= 0) close(fd);
    char b[32] = {0}; int rf = open("/sys/kernel/uevent_helper", O_RDONLY);
    report("sysfs_trunc_readback", rf >= 0 && read(rf, b, sizeof b - 1) > 0 && !strncmp(b, "hello", 5));
    if (rf >= 0) close(rf);
    fd = open("/sys/kernel/uevent_helper", O_WRONLY | O_TRUNC); if (fd >= 0) { if (write(fd, "\n", 1) < 0) {} close(fd); }
    report("sysfs_write_needs_cap_dac_override", nn_in_child(sysfs_nocap_case, 0) == 1);
    report("sysfs_mount_once_init", nn_in_child(sysfs_mntcount_case, 0) == 1);
    report("sysfs_mount_once_newns", nn_in_child(sysfs_mntcount_case, 1) == 1);
}
static void sysfsmount_suite(void) {
    sysfsfix_tests();
    report("sysfsmount_root", nn_in_child(sysfsmount_case, 0));
    report("sysfsmount_newns", nn_in_child(sysfsmount_case, 1));
    report("sysfsmount_userns_netns", nn_in_child(sysfsmount_case, 2));
}

/* Hotplug in /sys (lane kernfs): a uinput device added and destroyed shows up in and leaves /sys/class/input and
 * /sys/dev/char, and moves /sys/kernel/uevent_seqnum, without anything walking the registry on a timer. */
static int sysfs_count_dir(const char *d) {
    DIR *dir = opendir(d); int n = 0;
    if (!dir) return -1;
    while (readdir(dir)) n++;
    closedir(dir);
    return n;
}
static long sysfs_seq(void) {
    char b[32] = {0}; int fd = open("/sys/kernel/uevent_seqnum", O_RDONLY);
    if (fd < 0) return -1;
    if (read(fd, b, sizeof b - 1) < 0) {}
    close(fd);
    return atol(b);
}
/* sysfs_notify: poll() on an attribute fd is woken by the attribute's notify (POLLPRI|POLLERR), re-armed by lseek(0)+read. */
static long msnow(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000 + t.tv_nsec / 1000000; }
static void sysfspoll_suite(void) {
    const char *P = "/sys/kernel/notify_test";
    char b[64];
    int fd = open(P, O_RDONLY), i;
    struct pollfd pf;
    if (fd < 0) { printf("sysfspoll: SKIP (no %s)\n", P); return; }
    report("sysfspoll_read", read(fd, b, sizeof b) > 0);
    pf.fd = fd; pf.events = POLLPRI | POLLERR; pf.revents = 0;
    long t0 = msnow(); int r = poll(&pf, 1, 300); long dt = msnow() - t0;
    report("sysfspoll_timeout_without_notify", r == 0 && dt >= 250);
    pid_t c = fork();
    if (c == 0) { usleep(200000); int w = open(P, O_WRONLY); if (w >= 0) { if (write(w, "1\n", 2) < 0) _exit(1); close(w); } _exit(0); }
    pf.revents = 0; t0 = msnow(); r = poll(&pf, 1, 3000); dt = msnow() - t0;
    report("sysfspoll_woken_by_notify", r == 1 && (pf.revents & (POLLPRI | POLLERR)) == (POLLPRI | POLLERR) && dt < 1000);
    { int st = 0; waitpid(c, &st, 0); }
    /* Still pending until the reader seeks to 0 and re-reads. */
    pf.revents = 0; r = poll(&pf, 1, 0);
    report("sysfspoll_stays_pending", r == 1 && (pf.revents & POLLPRI));
    lseek(fd, 0, SEEK_SET); i = read(fd, b, sizeof b - 1);
    report("sysfspoll_reread_value", i > 0 && (b[i] = 0, atoi(b) >= 1));
    pf.revents = 0; r = poll(&pf, 1, 100);
    report("sysfspoll_rearmed_by_reread", r == 0);
    /* epoll: the same wake. */
    int ep = epoll_create1(0); struct epoll_event ev = { .events = EPOLLPRI | EPOLLERR, .data.fd = fd }, out;
    report("sysfspoll_epoll_add", ep >= 0 && epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev) == 0);
    c = fork();
    if (c == 0) { usleep(200000); int w = open(P, O_WRONLY); if (w >= 0) { if (write(w, "1\n", 2) < 0) _exit(1); close(w); } _exit(0); }
    t0 = msnow(); r = epoll_wait(ep, &out, 1, 3000); dt = msnow() - t0;
    report("sysfspoll_epoll_woken", r == 1 && dt < 1000);
    { int st = 0; waitpid(c, &st, 0); }
    close(ep); close(fd);
}

/* /sys/module/<m>/parameters/<p>: built-in `module.sig_enforce` plus every `module.param=value` of the kernel command line, read-only, and one that can be written. */
static void sysfsmodparam_suite(void) {
    char b[256], path[320];
    int fd = open("/sys/module/module/parameters/sig_enforce", O_RDONLY), n = 0, ok = 1, seen = 0, found = 0;
    struct stat st;
    report("sysfsmodparam_sig_enforce", fd >= 0 && (n = read(fd, b, sizeof b - 1)) == 2 && b[0] == 'N' && b[1] == '\n');
    if (fd >= 0) close(fd);
    report("sysfsmodparam_readonly", stat("/sys/module/module/parameters/sig_enforce", &st) == 0 && !(st.st_mode & 0222)
           && open("/sys/module/module/parameters/sig_enforce", O_WRONLY) < 0);
    { DIR *d = opendir("/sys/module"); struct dirent *e; while (d && (e = readdir(d))) if (!strcmp(e->d_name, "module")) found = 1; if (d) closedir(d); }
    report("sysfsmodparam_module_listed", found);
    found = 0;
    { DIR *d = opendir("/sys/module/module/parameters"); struct dirent *e; while (d && (e = readdir(d))) if (!strcmp(e->d_name, "sig_enforce")) found = 1; if (d) closedir(d); }
    report("sysfsmodparam_param_listed", found);
    /* Every dotted cmdline token shows up with its value. */
    fd = open("/proc/cmdline", O_RDONLY); n = fd >= 0 ? read(fd, b, sizeof b - 1) : 0; if (fd >= 0) close(fd); if (n < 0) n = 0; b[n] = 0;
    for (char *tok = strtok(b, " \n"); tok; tok = strtok(NULL, " \n")) {
        char *eq = strchr(tok, '='), *dot = strchr(tok, '.');
        if (!eq || !dot || dot > eq || (strchr(dot + 1, '.') < eq && strchr(dot + 1, '.'))) continue;
        if (dot == tok || (strchr(tok, '/') && strchr(tok, '/') < eq)) continue;
        char m[64], p[64], v[128], got[160];
        if ((size_t)(dot - tok) >= sizeof m || (size_t)(eq - dot - 1) >= sizeof p || strlen(eq + 1) >= sizeof v) continue;
        memcpy(m, tok, dot - tok); m[dot - tok] = 0; for (char *c = m; *c; c++) if (*c == '-') *c = '_';
        memcpy(p, dot + 1, eq - dot - 1); p[eq - dot - 1] = 0; strcpy(v, eq + 1);
        snprintf(path, sizeof path, "/sys/module/%s/parameters/%s", m, p);
        fd = open(path, O_RDONLY); int g = fd >= 0 ? read(fd, got, sizeof got - 1) : -1; if (fd >= 0) close(fd);
        if (g < 0) { printf("  modparam %s: unreadable\n", path); ok = 0; continue; }
        got[g] = 0; if (g && got[g - 1] == '\n') got[g - 1] = 0;
        seen++;
        if (strcmp(got, v)) { printf("  modparam %s = '%s' want '%s'\n", path, got, v); ok = 0; }
    }
    report("sysfsmodparam_cmdline_params", ok);
    printf("sysfsmodparam: %d cmdline params checked\n", seen);
    /* A parameter that can be changed: 0644, shows what is written, refuses what is no number in range, root only. The old value
     * is put back. */
    static const char W[] = "/sys/module/f2fs/parameters/mra";
    char old[32] = "", now[32] = "";
    fd = open(W, O_RDWR);
    n = fd >= 0 ? read(fd, old, sizeof old - 1) : -1;
    report("sysfsmodparam_writable", stat(W, &st) == 0 && (st.st_mode & 0777) == 0644 && n > 1);
    if (fd < 0 || n <= 1) { if (fd >= 0) close(fd); return; }
    int up = write(fd, "0\n", 2) < 0 && errno == EINVAL, junk = write(fd, "4x", 2) < 0 && errno == EINVAL, big = write(fd, "99999999999\n", 12) < 0 && errno == EINVAL;
    report("sysfsmodparam_bad_value", up && junk && big);
    const char *want = strcmp(old, "4\n") ? "4\n" : "3\n";
    int w = write(fd, want, 2) == 2, rfd = open(W, O_RDONLY);
    if (rfd < 0 || read(rfd, now, sizeof now - 1) < 0) w = 0;
    if (rfd >= 0) close(rfd);
    report("sysfsmodparam_set", w && !strcmp(now, want));
    pid_t c = fork();
    if (c == 0) {
        if (setgid(1000) || setuid(1000)) _exit(2);
        _exit(open(W, O_WRONLY) < 0 && errno == EACCES ? 0 : 3);
    }
    int cs = -1; waitpid(c, &cs, 0);
    report("sysfsmodparam_user_refused", cs == 0);
    w = write(fd, old, strlen(old)) == (ssize_t)strlen(old);
    close(fd);
    report("sysfsmodparam_restore", w);
}

static void sysfshotplug_suite(void) {
    struct { unsigned short bus, vendor, product, version; char name[80]; unsigned ff; } su;
    int ufd = open("/dev/uinput", O_RDWR), i, n0, n1, n2 = -1;
    long s0, s1;
    if (ufd < 0) { printf("sysfshotplug: SKIP (no /dev/uinput)\n"); return; }
    memset(&su, 0, sizeof su); su.bus = 5; su.vendor = 0x1234; su.product = 0x5678; su.version = 1; strcpy(su.name, "sysfs hotplug probe");
    n0 = sysfs_count_dir("/sys/class/input"); s0 = sysfs_seq();
    report("sysfshotplug_setup", ioctl(ufd, 0x40045564, 1) == 0 && ioctl(ufd, 0x40045565, 0x130) == 0 && ioctl(ufd, 0x405c5503, &su) == 0
           && ioctl(ufd, 0x5501) == 0);
    for (i = 0; i < 20; i++) { n1 = sysfs_count_dir("/sys/class/input"); if (n1 > n0) break; usleep(100000); }
    s1 = sysfs_seq();
    if (n1 <= n0) printf("  hp: n0=%d n1=%d n2=%d s0=%ld s1=%ld\n", n0, n1, n2, s0, s1);
    report("sysfshotplug_add_listed", n1 > n0);
    char nn[300] = ""; struct stat hst;
    { DIR *d = opendir("/sys/class/input"); struct dirent *e; int best = -1;
      while (d && (e = readdir(d))) { int k; if (sscanf(e->d_name, "event%d", &k) == 1 && k > best) { best = k; snprintf(nn, sizeof nn, "/sys/class/input/%s", e->d_name); } }
      if (d) closedir(d); }
    report("sysfshotplug_stat_after_plug", nn[0] && stat(nn, &hst) == 0 && stat(nn, &hst) == 0);
    report("sysfshotplug_seqnum_moves", s0 >= 0 && s1 > s0);
    ioctl(ufd, 0x5502); close(ufd);
    /* Straight after the unplug (no wait): the dcache must not serve the vanished node as ESTALE. */
    report("sysfshotplug_stat_after_unplug", nn[0] && stat(nn, &hst) != 0 && errno == ENOENT);
    for (i = 0; i < 20; i++) { n2 = sysfs_count_dir("/sys/class/input"); if (n2 == n0) break; usleep(100000); }
    report("sysfshotplug_remove_unlisted", n2 == n0);
}

/* A change of the mount table is POLLERR | POLLPRI on an open mountinfo (or mounts), once per open file: the poll itself takes
 * the event (Linux mounts_poll; GLib and udisks read the table through another open). */
static int mntpoll_ev(int fd, int ms) {
    struct pollfd p = { fd, POLLPRI, 0 };
    int r = poll(&p, 1, ms);
    return r < 0 ? -1 : r == 0 ? 0 : p.revents;
}
static void mntpoll_suite(void) {
    const int EV = POLLERR | POLLPRI;
    mkdir("/tmp/mpoll", 0755);
    static const char *F[] = { "/proc/self/mountinfo", "/proc/self/mounts", "/proc/mounts" };
    for (unsigned i = 0; i < 3; i++) {
        char n[64];
        int fd = open(F[i], O_RDONLY | O_CLOEXEC);
        int r0 = mntpoll_ev(fd, 0);
        int m = mount("none", "/tmp/mpoll", "tmpfs", 0, NULL);
        int r1 = mntpoll_ev(fd, 0), r2 = mntpoll_ev(fd, 0);
        int u = umount("/tmp/mpoll");
        int r3 = mntpoll_ev(fd, 0), r4 = mntpoll_ev(fd, 0);
        if (r0 || m || r1 != EV || r2 || u || r3 != EV || r4) printf("  mntpoll %s: %d mount %d %#x %#x umount %d %#x %#x\n", F[i], r0, m, r1, r2, u, r3, r4);
        snprintf(n, sizeof n, "mntpoll_once_%u", i);
        report(n, fd >= 0 && !r0 && !m && r1 == EV && !r2 && !u && r3 == EV && !r4);
        close(fd);
    }
    /* a sleeping poll and an epoll are woken */
    int fd = open("/proc/self/mountinfo", O_RDONLY | O_CLOEXEC), ep = epoll_create1(EPOLL_CLOEXEC);
    struct epoll_event e = { .events = EPOLLPRI }, got = { 0 };
    epoll_ctl(ep, EPOLL_CTL_ADD, fd, &e);
    for (int k = 0; k < 2; k++) {
        pid_t c = fork();
        if (c == 0) { usleep(300000); _exit(k ? umount("/tmp/mpoll") != 0 : mount("none", "/tmp/mpoll", "tmpfs", 0, NULL) != 0); }
        int r = k ? (epoll_wait(ep, &got, 1, 5000) == 1 ? (int)got.events : 0) : mntpoll_ev(fd, 5000);
        int st = -1; waitpid(c, &st, 0);
        if (!k) (void)epoll_wait(ep, &got, 1, 0);
        report(k ? "mntpoll_wakes_epoll" : "mntpoll_wakes_poll", st == 0 && r == EV);
    }
    /* a mount in another namespace is an event there and none here; an open file of that namespace gets it from outside too */
    int c2p[2], p2c[2];
    if (!pipe(c2p) && !pipe(p2c)) {
        char ch = 0, path[64];
        pid_t c = fork();
        if (c == 0) {
            int bad = unshare(CLONE_NEWNS) != 0 || mount("none", "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0;
            int mine = open("/proc/self/mountinfo", O_RDONLY | O_CLOEXEC);
            bad |= write(c2p[1], "a", 1) != 1 || read(p2c[0], &ch, 1) != 1;
            bad |= mount("none", "/tmp/mpoll", "tmpfs", 0, NULL) != 0;
            bad |= mntpoll_ev(mine, 0) != EV || mntpoll_ev(mine, 0) != 0;
            bad |= write(c2p[1], "b", 1) != 1 || read(p2c[0], &ch, 1) != 1;
            _exit(bad);
        }
        int r1 = read(c2p[0], &ch, 1);
        snprintf(path, sizeof path, "/proc/%d/mountinfo", (int)c);
        int other = open(path, O_RDONLY | O_CLOEXEC), own = open("/proc/self/mountinfo", O_RDONLY | O_CLOEXEC);
        int w1 = write(p2c[1], "x", 1), r2 = read(c2p[0], &ch, 1);
        int eo = mntpoll_ev(other, 0), em = mntpoll_ev(own, 0), st = -1;
        int w2 = write(p2c[1], "x", 1);
        waitpid(c, &st, 0);
        if (st || eo != EV || em) printf("  mntpoll ns: child %#x other %#x own %#x\n", st, eo, em);
        report("mntpoll_other_namespace", r1 == 1 && r2 == 1 && w1 == 1 && w2 == 1 && st == 0 && eo == EV && em == 0);
        close(other); close(own); close(c2p[0]); close(c2p[1]); close(p2c[0]); close(p2c[1]);
    }
    close(ep); close(fd); rmdir("/tmp/mpoll");
}

/* `mnttest reapkill`: a process ends while one of its threads frees the mount namespace of a child it waited for. An overlay
 * goes with that namespace, whose files have to be written first, so there is time for it. The namespace must be freed all the
 * same, and the overlay must let go of its directories: the next round mounts them again. */
#define RK "/home/mnttest-rk"
static int rk_pipe[2];
static int rk_overlay(void) {
    return mountd_("overlay", RK "/m", "overlay", 0, "lowerdir=" RK "/l,upperdir=" RK "/u,workdir=" RK "/w");
}
static void *rk_waiter(void *arg) {
    (void)arg;
    pid_t c = fork();
    if (c == 0) {
        static char b[65536];
        close(rk_pipe[0]);
        if (unshare(CLONE_NEWNS) != 0 || mount_(NULL, "/", NULL, MS_PRIVATE | M_REC) != 0) _exit(1);
        if (rk_overlay() != 0) _exit(2);
        int f = open(RK "/m/data", O_WRONLY | O_CREAT | O_TRUNC, 0644);
        if (f < 0) _exit(3);
        for (int i = 0; i < 32; i++) if (write(f, b, sizeof b) != sizeof b) _exit(4);
        close(f);
        if (write(rk_pipe[1], "m", 1) != 1) _exit(5);
        _exit(0);
    }
    close(rk_pipe[1]);
    int st;
    waitpid(c, &st, 0);
    for (;;) pause();
}
static void reapkill_suite(void) {
    static const char *dirs[] = { RK, RK "/l", RK "/u", RK "/w", RK "/m" };
    for (int i = 0; i < 5; i++) mkdir(dirs[i], 0755);
    int made = 1, freed = in_ns_dying0(), st, round = 0;
    report("reapkill_none_before", freed);
    for (; round < 60 && made && freed; round++) {
        if (pipe(rk_pipe) != 0) { made = 0; break; }
        pid_t a = fork();
        if (a == 0) {
            pthread_t t; char c;
            if (pthread_create(&t, NULL, rk_waiter, NULL) != 0) _exit(1);
            if (read(rk_pipe[0], &c, 1) != 1) _exit(2);
            if (read(rk_pipe[0], &c, 1) != 0) _exit(3); /* the child is over */
            usleep(round * 200 % 6000);
            _exit(0); /* the thread is somewhere in its wait */
        }
        close(rk_pipe[0]); close(rk_pipe[1]);
        waitpid(a, &st, 0);
        made = WIFEXITED(st) && WEXITSTATUS(st) == 0;
        freed = in_ns_dying0();
        for (int k = 0; !freed && k < 100; k++) {
            usleep(20000);
            pid_t p = fork();
            if (p == 0) _exit(0);
            waitpid(p, &st, 0);
            freed = in_ns_dying0();
        }
    }
    printf("  reapkill: %d rounds\n", round);
    report("reapkill_rounds_mount", made);
    report("reapkill_namespace_freed", freed);
    int again = rk_overlay() == 0;
    report("reapkill_dirs_free_after", again && umount2(RK "/m", 0) == 0);
    unlink(RK "/u/data"); rmdir(RK "/w/work"); rmdir(RK "/w/index");
    for (int i = 4; i >= 0; i--) rmdir(dirs[i]);
}

/* A tree of a thousand mounts that three other namespaces have too: one umount takes the mounts of all of them, each time the
 * right ones. The times are printed only; how long a machine takes is no fault. */
#define BIG "/tmp/mnttest-big"
#define BIG_SRC "/tmp/mnttest-bigsrc"
#define BIG_N 32
#define BIG_PEERS 3
static int big_count(int *itself) {
    static char l[4096];
    FILE *f = fopen("/proc/self/mountinfo", "r");
    int n = 0;
    *itself = 0;
    if (!f) return -1;
    while (fgets(l, sizeof l, f)) { n += strstr(l, " " BIG "/") != NULL; *itself += strstr(l, " " BIG " ") != NULL; }
    fclose(f);
    return n;
}
static int big_peer(int fd) {
    int v[2]; char c = 0;
    if (unshare(CLONE_NEWNS) != 0) return 1;
    while (write(fd, "r", 1) == 1 && read(fd, &c, 1) == 1) {
        v[0] = big_count(&v[1]);
        if (write(fd, v, sizeof v) != sizeof v) return 2;
    }
    return 0;
}
/* `below` mounts below BIG here and in the peers, where BIG itself is always there. */
static int big_all(const char *when, const int *fd, int below, int itself) {
    int v[2], ok; char c;
    v[0] = big_count(&v[1]);
    ok = v[0] == below && v[1] == itself;
    if (!ok) printf("  %s: %d mounts and %d here, not %d and %d\n", when, v[0], v[1], below, itself);
    for (int i = 0; i < BIG_PEERS; i++) {
        /* the peer is ready ("r"), then it counts */
        if (read(fd[i], &c, 1) != 1 || write(fd[i], "c", 1) != 1 || recv(fd[i], v, sizeof v, MSG_WAITALL) != sizeof v) { printf("  %s: peer %d is gone\n", when, i); return 0; }
        if (v[0] != below || v[1] != 1) { printf("  %s: %d mounts and %d in peer %d, not %d and 1\n", when, v[0], v[1], i, below); ok = 0; }
    }
    return ok;
}
static int big_child(int arg) {
    int fd[BIG_PEERS], sv[2], n = 0; char p[128]; pid_t pid[BIG_PEERS];
    fails = arg;
    setvbuf(stdout, NULL, _IONBF, 0);
    if (unshare(CLONE_NEWNS) != 0 || mount("", "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0) return 2;
    if (mount("tmpfs", BIG_SRC, "tmpfs", 0, NULL) != 0 || mount("tmpfs", BIG, "tmpfs", 0, NULL) != 0 || mount("", BIG, NULL, MS_SHARED, NULL) != 0) return 3;
    for (int i = 0; i < BIG_N; i++) {
        snprintf(p, sizeof p, BIG_SRC "/m%d", i); if (mkdir(p, 0755) != 0) return 4;
        snprintf(p, sizeof p, BIG "/x%d", i); if (mkdir(p, 0755) != 0) return 4;
    }
    for (int i = 0; i < BIG_PEERS; i++) {
        if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0 || (pid[i] = fork()) < 0) return 5;
        if (pid[i] == 0) {
            close(sv[0]);
            for (int k = 0; k < i; k++) close(fd[k]);
            _exit(big_peer(sv[1]));
        }
        close(sv[1]); fd[i] = sv[0];
    }
    /* All of them have their namespace before the first mount. */
    int ok = big_all("before", fd, 0, 1);
    long long t0 = now_ns();
    if (mount(BIG_SRC, BIG "/x0", NULL, MS_BIND, NULL) != 0) { printf("  bind: %s\n", strerror(errno)); return 6; }
    for (int i = 0; i < BIG_N - 1; i++) { snprintf(p, sizeof p, BIG "/x0/m%d", i); n += mount(BIG_SRC, p, NULL, MS_BIND, NULL) != 0; }
    for (int i = 1; i < BIG_N; i++) { snprintf(p, sizeof p, BIG "/x%d", i); n += mount(BIG "/x0", p, NULL, MS_BIND | MS_REC, NULL) != 0; }
    long long t1 = now_ns();
    report("big_mounts_made", ok && n == 0);
    report("big_mounts_in_all", big_all("made", fd, BIG_N * BIG_N, 1));
    /* x0 to x31 are peers: each loses the mount on its m0. */
    long long t2 = now_ns();
    int r = umount2(BIG "/x0/m0", 0);
    long long t3 = now_ns();
    report("big_umount_of_one_place", r == 0 && big_all("one place", fd, BIG_N * (BIG_N - 1), 1));
    /* The mount itself is on a private one, so it goes here only; those on it go everywhere. */
    long long t4 = now_ns();
    r = umount2(BIG, MNT_DETACH);
    long long t5 = now_ns();
    report("big_umount_of_the_tree", r == 0 && big_all("tree", fd, 0, 0));
    printf("  big: %d mounts in %d namespaces: made in %lld us, umount of %d in %lld us, of the rest in %lld us\n", BIG_N * BIG_N * (BIG_PEERS + 1),
           BIG_PEERS + 1, (t1 - t0) / 1000, BIG_N * (BIG_PEERS + 1), (t3 - t2) / 1000, (t5 - t4) / 1000);
    ok = 1;
    for (int i = 0; i < BIG_PEERS; i++) close(fd[i]);
    for (int i = 0; i < BIG_PEERS; i++) { int st = 0; if (waitpid(pid[i], &st, 0) != pid[i] || !WIFEXITED(st) || WEXITSTATUS(st) != 0) ok = 0; }
    report("big_peers_done", ok);
    return fails ? 1 : 0;
}
static void big_suite(void) {
    if (!tree_on()) { printf("big_mounts: SKIP (mounts reach other namespaces with a mount tree for init only)\n"); return; }
    mkdir(BIG, 0755); mkdir(BIG_SRC, 0755);
    fflush(stdout);
    report("big_mounts", nn_in_child(big_child, 0));
    rmdir(BIG); rmdir(BIG_SRC);
}

/* An open that finds no free descriptor (EMFILE) has done nothing: no new file, and O_TRUNC has emptied none. On every kind of
 * file system that is there. With one number free the same open works and gets that number, and one that fails leaves it free. */
static int nofd_child(int arg) {
    const char *dir = getenv("NOFD_DIR");
    char neu[160], old[160], none[160];
    struct stat st; struct rlimit rl;
    int bad = 0;
    (void)arg;
    snprintf(neu, sizeof neu, "%s/nofd.new", dir); snprintf(old, sizeof old, "%s/nofd.old", dir); snprintf(none, sizeof none, "%s/nofd.none/x", dir);
    unlink(neu); unlink(old);
    int f = open(old, O_CREAT | O_WRONLY, 0600);
    if (f < 0 || write(f, "content", 7) != 7) { printf("  %s: %s\n", dir, strerror(errno)); return 2; }
    close(f);
    int lowest = dup(0);
    if (lowest < 0 || getrlimit(RLIMIT_NOFILE, &rl) != 0) return 3;
    /* `lowest` is the last number there may be, and in use. */
    for (int i = 0; i < lowest; i++) if (fcntl(i, F_GETFD) < 0) dup2(0, i);
    rl.rlim_cur = lowest + 1;
    if (setrlimit(RLIMIT_NOFILE, &rl) != 0) return 4;
#define NOFD(what, cond) do { errno = 0; if (!(cond)) { printf("  %s: %s (%s)\n", dir, what, strerror(errno)); bad = 1; } } while (0)
    static const int how[] = { O_CREAT | O_RDWR, O_CREAT | O_EXCL | O_WRONLY, O_CREAT | O_TRUNC | O_WRONLY };
    for (unsigned i = 0; i < 3; i++) {
        NOFD("create without a descriptor is EMFILE", open(neu, how[i], 0600) == -1 && errno == EMFILE);
        NOFD("create without a descriptor made a file", stat(neu, &st) == -1 && errno == ENOENT);
    }
    NOFD("O_TRUNC without a descriptor is EMFILE", open(old, O_TRUNC | O_WRONLY) == -1 && errno == EMFILE);
    NOFD("O_TRUNC without a descriptor emptied the file", stat(old, &st) == 0 && st.st_size == 7);
    close(lowest);
    for (int i = 0; i < 3; i++) {
        NOFD("create in a missing folder", open(none, O_CREAT | O_RDWR, 0600) == -1 && errno == ENOENT);
        NOFD("O_EXCL on a file that exists", open(old, O_CREAT | O_EXCL | O_RDWR, 0600) == -1 && errno == EEXIST);
    }
    NOFD("create with one free number", open(neu, O_CREAT | O_EXCL | O_RDWR, 0600) == lowest);
    NOFD("the new file is there", fstat(lowest, &st) == 0 && write(lowest, "x", 1) == 1);
    close(lowest);
    NOFD("O_TRUNC with one free number", open(old, O_TRUNC | O_WRONLY) == lowest && fstat(lowest, &st) == 0 && st.st_size == 0);
#undef NOFD
    unlink(neu); unlink(old);
    return bad;
}
static void nofd_on(const char *name, const char *dir) {
    char l[80];
    setenv("NOFD_DIR", dir, 1);
    fflush(stdout);
    snprintf(l, sizeof l, "open_without_a_descriptor_%s", name);
    report(l, nn_in_child(nofd_child, 0) == 1);
}
static void nofd_suite(void) {
    nofd_on("tmp", "/tmp");
    nofd_on("root", "/root");
    nofd_on("home", "/home");
    const char *d = "/root/nofd.d";
    char opt[200];
    mkdir(d, 0755);
    if (mount("tmpfs", d, "tmpfs", 0, NULL) == 0) {
        nofd_on("tmpfs", d);
        mkdir("/root/nofd.d/l", 0755); mkdir("/root/nofd.d/u", 0755); mkdir("/root/nofd.d/w", 0755); mkdir("/root/nofd.d/m", 0755);
        snprintf(opt, sizeof opt, "lowerdir=%s/l,upperdir=%s/u,workdir=%s/w", d, d, d);
        if (mount("overlay", "/root/nofd.d/m", "overlay", 0, opt) == 0) { nofd_on("overlay", "/root/nofd.d/m"); umount2("/root/nofd.d/m", 0); }
        else printf("open_without_a_descriptor_overlay: SKIP (%s)\n", strerror(errno));
        umount2(d, 0);
    } else report("open_without_a_descriptor_tmpfs", 0);
    rmdir(d);
}

/* The lowest free anonymous device number, as a tmpfs gets it now (-1: no mount), and the superblocks there are. */
static int free_minor(int *sbs) {
    const char *d = "/root/mt-minor.d";
    int live;
    *sbs = 0;
    mkdir(d, 0755);
    dev_t dev = tmpfs_dev_once(d);
    rmdir(d);
    ns_counts(&live, sbs);
    return dev ? (int)minor(dev) : -1;
}
/* Every mount of the suites above is gone, and its number with it, however it went: umount, MNT_DETACH, the end of its
 * namespace, a mount that failed. What the last ones held is given back by threads, so wait. More superblocks than before
 * (another program's) may hold a number each. */
static void minors_given_back(int first, int sbs0) {
    int last = -1, sbs = 0, ok = 0;
    for (int i = 0; i < 100 && !ok; i++) {
        if (i) usleep(100000);
        last = free_minor(&sbs);
        ok = first >= 0 && last >= 0 && last <= first + (sbs > sbs0 ? sbs - sbs0 : 0);
    }
    printf("# lowest free minor %d before the suites, %d after; %d and %d superblocks\n", first, last, sbs0, sbs);
    report("minors_given_back", ok);
}

int main(int argc, char **argv) {
    if (argc > 1 && !strcmp(argv[1], "reapkill")) { reapkill_suite(); return fails ? 1 : 0; }
    if (argc > 1 && !strcmp(argv[1], "big")) { big_suite(); return fails ? 1 : 0; }
    if (argc > 1 && !strcmp(argv[1], "mntpoll")) { mntpoll_suite(); return fails ? 1 : 0; }
    if (argc > 1 && !strcmp(argv[1], "nscd")) { nscd_suite(); return fails ? 1 : 0; }
    if (argc > 1 && !strcmp(argv[1], "nsrun")) { nsrun_suite(); return fails ? 1 : 0; }
    if (argc > 1 && !strcmp(argv[1], "sysfshotplug")) { sysfshotplug_suite(); return fails ? 1 : 0; }
    if (argc > 1 && !strcmp(argv[1], "sysfspoll")) { sysfspoll_suite(); return fails ? 1 : 0; }
    if (argc > 1 && !strcmp(argv[1], "sysfsmodparam")) { sysfsmodparam_suite(); return fails ? 1 : 0; }
    if (argc > 1 && !strcmp(argv[1], "sysfsmount")) { sysfsmount_suite(); return fails ? 1 : 0; }
    if (argc > 1 && !strcmp(argv[1], "sysfsbind")) { sysfsbind_suite(); return fails ? 1 : 0; }
    if (argc > 1 && !strcmp(argv[1], "filebind")) { filebind_suite(); return fails ? 1 : 0; }
    if (argc > 1 && !strcmp(argv[1], "rosb")) { rosb_suite(); return fails ? 1 : 0; }
    if (argc > 1 && !strcmp(argv[1], "nofd")) { nofd_suite(); return fails ? 1 : 0; }
    if (argc > 1 && !strcmp(argv[1], "bench")) { bench(); return 0; }
    if (argc > 1 && !strcmp(argv[1], "bindbench")) { bindbench(); return 0; }
    if (argc > 1 && !strcmp(argv[1], "race")) return race_loop(argc > 2 ? atoi(argv[2]) : 20);
    if (argc > 1 && !strcmp(argv[1], "child-ok")) return 42;
    if (argc > 1 && !strcmp(argv[1], "euid-chk")) return geteuid() == 1000 ? 42 : geteuid() == 0 ? 44 : 45;
    int sbs0, first = free_minor(&sbs0);
    tree_state();
    newapi_enosys();
    kernel_selftest();
    sb_hidden_ns0();
    ns0_invariants();
    procbind_suite();
    newns_suite();
    hardening_suite();
    mountinfo_tests();
    pool_tests();
    mount_userns_perm();
    tmp_open_covered();
    setns_mnt_suite();
    tmpfs_anywhere();
    tmpfs_devs();
    netns_suite();
    fdpath_suite();
    fdmounts_suite();
    pivot_suite();
    podexec_suite();
    devpts_copies();
    opentree_suite();
    fdbindprop_suite();
    mro_suite();
    mntiso_procfd_suite();
    mntiso_e7_suite();
    e7flags_suite();
    e7x_suite();
    shmbind_suite();
    devbind_suite();
    mntiso_busy_suite();
    chroot_ns_suite();
    entry_ns_suite();
    strict_ns_suite();
    bindpin_suite();
    tmpfs_ino_suite();
    nscd_suite();
    nsrun_suite();
    mntpoll_suite();
    big_suite();
    nofd_suite();
    minors_given_back(first, sbs0);
    printf("%s\n", fails ? "mnttest: FAILED" : "mnttest: ALL PASSED");
    return fails ? 1 : 0;
}
