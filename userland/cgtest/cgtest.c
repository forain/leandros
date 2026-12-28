/*
 * cgtest: cgroup v2 core, cgroup namespace and cgroupfs (design-cgroup lanes
 * CG0/CG1/CG2).
 *
 * ns_*: the cgroup namespace (/proc/<pid>/ns/cgroup, unshare, clone,
 * inheritance across fork, threads and exec) and task membership accounting
 * under fork/exit/thread churn. cg_*: the cgroup2 filesystem at
 * /sys/fs/cgroup (statfs magic, mkdir/rmdir, no-internal-process rule,
 * migration and /proc/<pid>/cgroup, ns-relative paths incl. "/..", delegation
 * with a chowned directory, pids.current balance, /proc/filesystems,
 * /proc/cgroups and mountinfo). cpu_*: the cpu controller; `cgtest cpu` runs
 * only these, with the ones that measure CPU shares. They work below any
 * cgroup the caller may write to, so they also run on Linux without root:
 *   systemd-run --user --scope -p Delegate=yes sh -c \
 *     'exec ./cgtest cpu /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)'
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <grp.h>
#include <unistd.h>

#ifndef CLONE_NEWCGROUP
#define CLONE_NEWCGROUP 0x02000000
#endif
#ifndef CLONE_NEWUSER
#define CLONE_NEWUSER 0x10000000
#endif

static int npass, nfail, nskip;
#define CHECK(c) do { if (!(c)) { printf("  FAIL line %d: %s (errno %d)\n", __LINE__, #c, errno); fflush(stdout); return 1; } } while (0)

static int link_of(const char *path, char *buf, size_t n)
{
    ssize_t r = readlink(path, buf, n - 1);
    if (r < 0) return -1;
    buf[r] = 0;
    return 0;
}
static int self_link(char *buf, size_t n) { return link_of("/proc/self/ns/cgroup", buf, n); }

static int wait_ok(pid_t p)
{
    int st = 0;
    return p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0;
}

static int t_initial(void)
{
    char a[64];
    CHECK(self_link(a, sizeof a) == 0);
    CHECK(strncmp(a, "cgroup:[", 8) == 0);
    struct stat st;
    CHECK(stat("/proc/self/ns/cgroup", &st) == 0);
    char want[64]; snprintf(want, sizeof want, "cgroup:[%lu]", (unsigned long)st.st_ino);
    CHECK(strcmp(a, want) == 0);
    return 0;
}

static int t_unshare_changes(void)
{
    char a[64], b[64];
    CHECK(self_link(a, sizeof a) == 0);
    CHECK(unshare(CLONE_NEWCGROUP) == 0);
    CHECK(self_link(b, sizeof b) == 0);
    CHECK(strcmp(a, b) != 0);
    struct stat st;
    CHECK(stat("/proc/self/ns/cgroup", &st) == 0);
    char want[64]; snprintf(want, sizeof want, "cgroup:[%lu]", (unsigned long)st.st_ino);
    CHECK(strcmp(b, want) == 0);
    char pidpath[64]; snprintf(pidpath, sizeof pidpath, "/proc/%d/ns/cgroup", getpid());
    char c[64]; CHECK(link_of(pidpath, c, sizeof c) == 0 && !strcmp(b, c));
    return 0;
}

static int t_fork_inherits(void)
{
    char a[64], b[64];
    CHECK(unshare(CLONE_NEWCGROUP) == 0);
    CHECK(self_link(a, sizeof a) == 0);
    pid_t p = fork();
    if (p == 0) _exit(self_link(b, sizeof b) == 0 && !strcmp(a, b) ? 0 : 1);
    CHECK(wait_ok(p));
    return 0;
}

static char thr_link[64];
static void *thr_fn(void *a) { (void)a; self_link(thr_link, sizeof thr_link); return 0; }
static int t_thread_shares(void)
{
    char a[64];
    CHECK(unshare(CLONE_NEWCGROUP) == 0);
    CHECK(self_link(a, sizeof a) == 0);
    pthread_t t;
    CHECK(pthread_create(&t, 0, thr_fn, 0) == 0);
    pthread_join(t, 0);
    CHECK(strcmp(a, thr_link) == 0);
    return 0;
}

static int t_exec_keeps(void)
{
    char a[64];
    CHECK(unshare(CLONE_NEWCGROUP) == 0);
    CHECK(self_link(a, sizeof a) == 0);
    int pfd[2]; CHECK(pipe(pfd) == 0);
    pid_t p = fork();
    if (p == 0) {
        dup2(pfd[1], 1);
        execl("/bin/cgtest", "cgtest", "--print", (char *)0);
        _exit(127);
    }
    close(pfd[1]);
    char b[64] = {0};
    ssize_t n = read(pfd[0], b, sizeof b - 1);
    CHECK(n > 0);
    while (n > 0 && (b[n - 1] == '\n')) b[--n] = 0;
    CHECK(wait_ok(p));
    CHECK(strcmp(a, b) == 0);
    return 0;
}

static int t_clone_new(void)
{
    char a[64], b[64];
    CHECK(self_link(a, sizeof a) == 0);
    int pfd[2]; CHECK(pipe(pfd) == 0);
    long r = syscall(SYS_clone, SIGCHLD | CLONE_NEWCGROUP, 0, 0, 0, 0);
    CHECK(r >= 0);
    if (r == 0) { char x[64]; if (self_link(x, sizeof x)) _exit(2); (void)!write(pfd[1], x, strlen(x) + 1); _exit(0); }
    CHECK(wait_ok(r));
    CHECK(read(pfd[0], b, sizeof b) > 0 && strcmp(a, b) != 0);
    char a2[64]; CHECK(self_link(a2, sizeof a2) == 0 && !strcmp(a, a2));
    return 0;
}

static int t_eperm_nonroot(void)
{
    CHECK(setgid(1000) == 0 && setuid(1000) == 0);
    CHECK(unshare(CLONE_NEWCGROUP) == -1 && errno == EPERM);
    return 0;
}

static int t_userns_unshare(void)
{
    CHECK(setgid(1000) == 0 && setuid(1000) == 0);
    char a[64], b[64];
    CHECK(self_link(a, sizeof a) == 0);
    CHECK(unshare(CLONE_NEWUSER | CLONE_NEWCGROUP) == 0);
    CHECK(self_link(b, sizeof b) == 0 && strcmp(a, b) != 0);
    CHECK(unshare(CLONE_NEWCGROUP) == 0);
    return 0;
}

static void *noop_thr(void *a) { (void)a; return 0; }
static int t_churn(void)
{
    /* membership accounting: heavy fork/exit/thread churn must neither fail
     * nor wedge (a charge/uncharge imbalance would break rmdir later) */
    for (int i = 0; i < 300; i++) {
        pid_t p = fork();
        if (p == 0) {
            pthread_t t;
            if (pthread_create(&t, 0, noop_thr, 0) == 0) pthread_join(t, 0);
            _exit(0);
        }
        CHECK(wait_ok(p));
    }
    return 0;
}

static int t_ns_leak(void)
{
    /* the namespace table holds 256 ids: 600 create/exit cycles must not run it dry */
    for (int i = 0; i < 600; i++) {
        pid_t p = fork();
        if (p == 0) _exit(unshare(CLONE_NEWCGROUP) == 0 ? 0 : 1);
        CHECK(wait_ok(p));
    }
    char a[64]; CHECK(unshare(CLONE_NEWCGROUP) == 0 && self_link(a, sizeof a) == 0);
    return 0;
}


/* ---- CG2: cgroupfs ------------------------------------------------------ */
#define CGR "/sys/fs/cgroup"
#ifndef CGROUP2_SUPER_MAGIC
#define CGROUP2_SUPER_MAGIC 0x63677270
#endif

static int mnt(void)
{
    if (mount("none", CGR, "cgroup2", 0, NULL) != 0 && errno != EBUSY) return -1;
    return 0;
}

static int rd(const char *path, char *buf, size_t n)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    ssize_t r = read(fd, buf, n - 1);
    close(fd);
    if (r < 0) return -1;
    buf[r] = 0;
    return (int)r;
}

/* write a string; 0 or -errno (from open or write) */
static int wr(const char *path, const char *s)
{
    int fd = open(path, O_WRONLY);
    if (fd < 0) return -errno;
    ssize_t r = write(fd, s, strlen(s));
    int e = r < 0 ? -errno : 0;
    close(fd);
    return e;
}

static int wrpid(const char *path, pid_t p)
{
    char b[32]; snprintf(b, sizeof b, "%d", (int)p);
    return wr(path, b);
}

static int cg_of(pid_t p, char *out, size_t n)
{
    char path[64]; snprintf(path, sizeof path, "/proc/%d/cgroup", (int)p);
    return rd(path, out, n);
}

static int rmdir_retry(const char *p)
{
    for (int i = 0; i < 100; i++) {
        if (rmdir(p) == 0) return 0;
        if (errno != EBUSY) return -1;
        usleep(20000);
    }
    return -1;
}

/* Booted by init: /sys/fs/cgroup is cgroup2 before anything mounts it. */
static int t_cg_boot_mounted(void)
{
    struct statfs sf;
    CHECK(statfs(CGR, &sf) == 0);
    CHECK((unsigned long)sf.f_type == CGROUP2_SUPER_MAGIC);
    return 0;
}

static int t_cg_magic(void)
{
    CHECK(mnt() == 0);
    struct statfs sf;
    CHECK(statfs(CGR, &sf) == 0);
    CHECK((unsigned long)sf.f_type == CGROUP2_SUPER_MAGIC);
    int fd = open(CGR, O_RDONLY | O_DIRECTORY);
    CHECK(fd >= 0);
    CHECK(fstatfs(fd, &sf) == 0 && (unsigned long)sf.f_type == CGROUP2_SUPER_MAGIC);
    close(fd);
    fd = open(CGR "/cgroup.procs", O_RDONLY);
    CHECK(fd >= 0);
    CHECK(fstatfs(fd, &sf) == 0 && (unsigned long)sf.f_type == CGROUP2_SUPER_MAGIC);
    close(fd);
    /* the rest of /sys is not ours */
    CHECK(statfs("/sys", &sf) == 0 && (unsigned long)sf.f_type != CGROUP2_SUPER_MAGIC);
    struct stat st;
    CHECK(stat(CGR, &st) == 0 && S_ISDIR(st.st_mode));
    CHECK(stat("/sys/class", &st) == 0 && S_ISDIR(st.st_mode));
    return 0;
}

static int t_cg_mkdir_rmdir(void)
{
    CHECK(mnt() == 0);
    struct stat st;
    CHECK(mkdir(CGR "/cgt_a", 0755) == 0);
    CHECK(mkdir(CGR "/cgt_a", 0755) == -1 && errno == EEXIST);
    CHECK(stat(CGR "/cgt_a", &st) == 0 && S_ISDIR(st.st_mode));
    CHECK(stat(CGR "/cgt_a/cgroup.procs", &st) == 0 && S_ISREG(st.st_mode));
    char b[256];
    CHECK(rd(CGR "/cgt_a/cgroup.events", b, sizeof b) > 0 && strstr(b, "populated 0"));
    CHECK(rd(CGR "/cgt_a/cgroup.type", b, sizeof b) > 0 && !strncmp(b, "domain", 6));
    /* readdir lists the control files and the child */
    CHECK(mkdir(CGR "/cgt_a/sub", 0755) == 0);
    DIR *d = opendir(CGR "/cgt_a");
    CHECK(d != NULL);
    int procs = 0, sub = 0;
    struct dirent *e;
    while ((e = readdir(d))) {
        if (!strcmp(e->d_name, "cgroup.procs")) procs = 1;
        if (!strcmp(e->d_name, "sub") && e->d_type == DT_DIR) sub = 1;
    }
    closedir(d);
    CHECK(procs && sub);
    CHECK(rmdir(CGR "/cgt_a") == -1 && errno == EBUSY);     /* has a child */
    CHECK(rmdir(CGR "/cgt_a/sub") == 0);
    CHECK(rmdir(CGR "/cgt_a") == 0);
    CHECK(stat(CGR "/cgt_a", &st) == -1 && errno == ENOENT);
    CHECK(unlink(CGR "/cgroup.procs") == -1);
    CHECK(rmdir(CGR) == -1);
    return 0;
}

/* What was opened in a cgroup stays with it: removed, it answers ENODEV, also when a new one took its place. */
static int t_cg_open_files_of_a_removed_one(void)
{
    CHECK(mnt() == 0);
    char b[256];
    struct stat was, now;
    CHECK(mkdir(CGR "/cgt_old", 0755) == 0);
    int w = open(CGR "/cgt_old/cgroup.max.depth", O_RDWR), r = open(CGR "/cgt_old/cgroup.events", O_RDONLY);
    int d = open(CGR "/cgt_old", O_RDONLY | O_DIRECTORY);
    CHECK(w >= 0 && r >= 0 && d >= 0);
    CHECK(write(w, "7", 1) == 1 && fstat(d, &was) == 0);
    CHECK(rmdir(CGR "/cgt_old") == 0);
    CHECK(mkdir(CGR "/cgt_new", 0755) == 0);
    int e1 = write(w, "3", 1) == -1 ? errno : 0, e2 = pread(r, b, sizeof b, 0) == -1 ? errno : 0;
    int e4 = pread(w, b, sizeof b, 0) == -1 ? errno : 0;
    int e3 = openat(d, "cgroup.procs", O_RDONLY) == -1 ? errno : 0;
    int same = fstat(d, &now) == 0 && now.st_ino == was.st_ino, taken = stat(CGR "/cgt_new", &now) == 0 && now.st_ino == was.st_ino;
    int depth = rd(CGR "/cgt_new/cgroup.max.depth", b, sizeof b) > 0 && !strncmp(b, "max", 3);
    close(w); close(r); close(d);
    CHECK(rmdir(CGR "/cgt_new") == 0);
    CHECK(e1 == ENODEV && e2 == ENODEV && e3 == ENOENT && e4 == ENODEV);
    CHECK(same && !taken && depth);
    return 0;
}

static int t_cg_files(void)
{
    CHECK(mnt() == 0);
    char b[256];
    CHECK(rd(CGR "/cgroup.controllers", b, sizeof b) > 0 && strstr(b, "pids"));
    CHECK(wr(CGR "/cgroup.subtree_control", "+bogus") == -2);   /* ENOENT */
    CHECK(wr(CGR "/cgroup.subtree_control", "pids") == -22);    /* EINVAL */
    CHECK(wr(CGR "/cgroup.controllers", "x") == -13);           /* read-only */
    CHECK(rd(CGR "/cgroup.stat", b, sizeof b) > 0 && strstr(b, "nr_descendants"));
    CHECK(rd(CGR "/cgroup.max.depth", b, sizeof b) > 0 && !strncmp(b, "max", 3));
    return 0;
}

/* a process that parks in `cg` (a path below CGR) until told to exit */
static pid_t spawn_in(const char *procs_file, int *kill_fd)
{
    int p[2];
    if (pipe(p) != 0) return -1;
    pid_t c = fork();
    if (c == 0) {
        close(p[1]);
        char x;
        (void)read(p[0], &x, 1);
        _exit(0);
    }
    close(p[0]);
    *kill_fd = p[1];
    if (wrpid(procs_file, c) != 0) { close(p[1]); return -1; }
    return c;
}

static int t_cg_busy_noproc(void)
{
    CHECK(mnt() == 0);
    CHECK(mkdir(CGR "/cgt_b", 0755) == 0);
    int k;
    pid_t c = spawn_in(CGR "/cgt_b/cgroup.procs", &k);
    CHECK(c > 0);
    char b[256];
    CHECK(rd(CGR "/cgt_b/cgroup.procs", b, sizeof b) > 0 && atoi(b) == c);
    CHECK(rd(CGR "/cgt_b/cgroup.events", b, sizeof b) > 0 && strstr(b, "populated 1"));
    CHECK(rmdir(CGR "/cgt_b") == -1 && errno == EBUSY);      /* has a task */
    /* no-internal-process: a cgroup holding a task cannot enable controllers */
    CHECK(wr(CGR "/cgroup.subtree_control", "+pids") == 0);
    CHECK(wr(CGR "/cgt_b/cgroup.subtree_control", "+pids") == -EBUSY);
    /* and a cgroup with subtree_control set cannot receive tasks */
    CHECK(mkdir(CGR "/cgt_c", 0755) == 0);
    CHECK(wr(CGR "/cgt_c/cgroup.subtree_control", "+pids") == 0);
    CHECK(wrpid(CGR "/cgt_c/cgroup.procs", c) == -EBUSY);
    CHECK(wr(CGR "/cgt_c/cgroup.subtree_control", "-pids") == 0);
    CHECK(rmdir(CGR "/cgt_c") == 0);
    /* back to the root, then the directory can go */
    CHECK(wrpid(CGR "/cgroup.procs", c) == 0);
    CHECK(rmdir(CGR "/cgt_b") == 0);
    close(k);
    CHECK(waitpid(c, NULL, 0) == c);
    /* init keeps the controllers enabled on the root; nothing to undo */
    return 0;
}

static int t_cg_migrate(void)
{
    CHECK(mnt() == 0);
    CHECK(mkdir(CGR "/cgt_m", 0755) == 0);
    char b[256], want[64];
    pid_t me = getpid();
    CHECK(cg_of(me, b, sizeof b) > 0 && !strcmp(b, "0::/\n"));
    CHECK(wrpid(CGR "/cgt_m/cgroup.procs", me) == 0);
    CHECK(rd("/proc/self/cgroup", b, sizeof b) > 0 && !strcmp(b, "0::/cgt_m\n"));
    CHECK(rd(CGR "/cgt_m/cgroup.procs", b, sizeof b) > 0);
    snprintf(want, sizeof want, "%d\n", (int)me);
    CHECK(strstr(b, want) != NULL);
    /* a fork inherits the cgroup */
    pid_t c = fork();
    if (c == 0) {
        char x[64];
        _exit(rd("/proc/self/cgroup", x, sizeof x) > 0 && !strcmp(x, "0::/cgt_m\n") ? 0 : 1);
    }
    CHECK(wait_ok(c));
    CHECK(wr(CGR "/cgt_m/cgroup.procs", "999999") == -3);     /* ESRCH */
    CHECK(wrpid(CGR "/cgroup.procs", me) == 0);
    CHECK(rd("/proc/self/cgroup", b, sizeof b) > 0 && !strcmp(b, "0::/\n"));
    CHECK(rmdir(CGR "/cgt_m") == 0);
    return 0;
}

/* ns-relative paths, including "/.." for a task outside the namespace root */
static int t_cg_cgns_rel(void)
{
    CHECK(mnt() == 0);
    CHECK(mkdir(CGR "/cgt_n", 0755) == 0);
    CHECK(mkdir(CGR "/cgt_n/b", 0755) == 0);
    int qp[2], go[2], qgo[2];
    CHECK(pipe(qp) == 0 && pipe(go) == 0 && pipe(qgo) == 0);
    pid_t p = fork();
    if (p == 0) {
        char x[128];
        if (wrpid(CGR "/cgt_n/b/cgroup.procs", getpid()) != 0) _exit(1);
        if (unshare(CLONE_NEWCGROUP) != 0) _exit(2);
        if (rd("/proc/self/cgroup", x, sizeof x) <= 0 || strcmp(x, "0::/\n")) _exit(3);
        pid_t q = fork();
        if (q == 0) { char z; (void)read(qgo[0], &z, 1); _exit(0); }
        (void)write(qp[1], &q, sizeof q);
        char z; (void)read(go[0], &z, 1);   /* parent moved q to cgt_n */
        char path[64]; snprintf(path, sizeof path, "/proc/%d/cgroup", (int)q);
        if (rd(path, x, sizeof x) <= 0 || strcmp(x, "0::/..\n")) _exit(4);
        /* q is outside this namespace: the move is ENOENT here */
        if (wrpid(CGR "/cgroup.procs", q) != -2) _exit(5);
        /* the filesystem root is the namespace root */
        struct stat st;
        if (stat(CGR "/cgt_n", &st) == 0) _exit(6);
        (void)write(qgo[1], "x", 1);
        waitpid(q, NULL, 0);
        _exit(0);
    }
    pid_t q;
    CHECK(read(qp[0], &q, sizeof q) == sizeof q);
    char b[128];
    CHECK(cg_of(q, b, sizeof b) > 0 && !strcmp(b, "0::/cgt_n/b\n"));   /* initial ns view */
    CHECK(wrpid(CGR "/cgt_n/cgroup.procs", q) == 0);
    CHECK(cg_of(q, b, sizeof b) > 0 && !strcmp(b, "0::/cgt_n\n"));
    CHECK(write(go[1], "x", 1) == 1);
    CHECK(wait_ok(p));
    CHECK(wrpid(CGR "/cgroup.procs", getpid()) == 0);
    CHECK(rmdir_retry(CGR "/cgt_n/b") == 0);
    CHECK(rmdir_retry(CGR "/cgt_n") == 0);
    return 0;
}

static int t_cg_delegate(void)
{
    CHECK(mnt() == 0);
    CHECK(mkdir(CGR "/cgt_d", 0755) == 0);
    int up[2], dn[2];
    CHECK(pipe(up) == 0 && pipe(dn) == 0);
    pid_t c = fork();
    if (c == 0) {
        char z;
        if (setgid(1000) != 0 || setuid(1000) != 0) _exit(1);
        (void)write(up[1], "r", 1);          /* ready */
        (void)read(dn[0], &z, 1);            /* moved into cgt_d by root */
        if (mkdir(CGR "/cgt_d/sub", 0755) == 0 || errno != EACCES) _exit(2);   /* not delegated yet */
        (void)write(up[1], "d", 1);
        (void)read(dn[0], &z, 1);            /* now chowned */
        if (mkdir(CGR "/cgt_d/sub", 0755) != 0) _exit(3);
        if (wrpid(CGR "/cgt_d/sub/cgroup.procs", getpid()) != 0) _exit(4);
        /* leaving the delegated subtree needs write on the common ancestor (root) */
        if (wrpid(CGR "/cgroup.procs", getpid()) != -EACCES) _exit(5);
        /* siblings outside are root's */
        if (mkdir(CGR "/cgt_d_other", 0755) == 0 || errno != EACCES) _exit(6);
        if (wr(CGR "/cgroup.subtree_control", "+pids") != -EACCES) _exit(8);
        /* back inside, remove the child we made */
        if (wrpid(CGR "/cgt_d/cgroup.procs", getpid()) != 0) _exit(9);
        if (rmdir(CGR "/cgt_d/sub") != 0) _exit(10);
        (void)write(up[1], "k", 1);
        (void)read(dn[0], &z, 1);
        _exit(0);
    }
    char z;
    CHECK(read(up[0], &z, 1) == 1);
    CHECK(wrpid(CGR "/cgt_d/cgroup.procs", c) == 0);
    CHECK(write(dn[1], "x", 1) == 1);
    CHECK(read(up[0], &z, 1) == 1 && z == 'd');
    CHECK(chown(CGR "/cgt_d", 1000, 1000) == 0);
    struct stat st;
    CHECK(stat(CGR "/cgt_d", &st) == 0 && st.st_uid == 1000 && st.st_gid == 1000);
    CHECK(write(dn[1], "x", 1) == 1);
    CHECK(read(up[0], &z, 1) == 1 && z == 'k');
    CHECK(write(dn[1], "x", 1) == 1);
    CHECK(wait_ok(c));
    CHECK(rmdir_retry(CGR "/cgt_d") == 0);
    return 0;
}

static int wr_fd(int fd, const char *s) { return write(fd, s, strlen(s)) < 0 ? -errno : 0; }

#define CHECK_EXIT(n, c) do { if (!(c)) _exit(n); } while (0)

/* the rights of an open cgroup.procs are those of the process that opened it */
static int t_cg_open_rights(void)
{
    CHECK(mnt() == 0);
    if (geteuid() != 0) { printf("  not root, skipped\n"); return 0; }
    CHECK(mkdir(CGR "/cgt_r", 0755) == 0);
    int st;
    char b[256];
    /* opened by root, written by a user: allowed */
    pid_t c = fork();
    if (c == 0) {
        int fd = open(CGR "/cgt_r/cgroup.procs", O_WRONLY);
        char pw[64], pr[64];
        snprintf(pw, sizeof pw, "/proc/self/fd/%d", fd);
        int ro = open(pw, O_RDONLY);
        snprintf(pr, sizeof pr, "/proc/self/fd/%d", ro);
        if (fd < 0 || ro < 0 || setgid(1000) || setuid(1000)) _exit(1);
        if (wr(CGR "/cgt_r/cgroup.procs", "0") != -EACCES) _exit(2);
        if (open(pw, O_WRONLY) >= 0 || errno != EACCES) _exit(5);
        if (open(pr, O_WRONLY) >= 0 || errno != EACCES) _exit(6);
        if (open(pr, O_RDWR) >= 0 || errno != EACCES) _exit(7);
        if (wr_fd(fd, "0") != 0) _exit(3);
        if (cg_of(getpid(), b, sizeof b) <= 0 || strcmp(b, "0::/cgt_r\n")) _exit(4);
        _exit(0);
    }
    CHECK(waitpid(c, &st, 0) == c && WIFEXITED(st));
    if (WEXITSTATUS(st)) { printf("  opened by root: step %d\n", WEXITSTATUS(st)); return 1; }
    /* opened by the user it is delegated to, written by root: a process from outside is not the user's to move */
    CHECK(chown(CGR "/cgt_r", 1000, 1000) == 0);
    c = fork();
    if (c == 0) {
        if (seteuid(1000)) _exit(1);
        int fd = open(CGR "/cgt_r/cgroup.procs", O_WRONLY);
        if (fd < 0 || seteuid(0)) _exit(2);
        if (wr_fd(fd, "0") != -EACCES) _exit(3);
        /* opened again through /proc: that is a new open, by whoever does it */
        char q[64];
        int w = open(CGR "/cgt_r/cgroup.procs", O_WRONLY);
        snprintf(q, sizeof q, "/proc/self/fd/%d", w);
        if (w < 0 || seteuid(1000)) _exit(4);
        int w2 = open(q, O_WRONLY);
        if (w2 < 0 || seteuid(0)) _exit(5);
        if (wr_fd(w2, "0") != -EACCES) _exit(6);
        if (wr_fd(w, "0") != 0) _exit(7);
        _exit(0);
    }
    CHECK(waitpid(c, &st, 0) == c && WIFEXITED(st));
    if (WEXITSTATUS(st)) { printf("  opened by the user: step %d\n", WEXITSTATUS(st)); return 1; }
    /* its owner opens a file again for writing that was open for reading; not through a mount that is read-only */
    c = fork();
    if (c == 0) {
        char q[64];
        CHECK_EXIT(1, seteuid(1000) == 0);
        int ro = open(CGR "/cgt_r/cgroup.procs", O_RDONLY);
        snprintf(q, sizeof q, "/proc/self/fd/%d", ro);
        int w = open(q, O_WRONLY);
        CHECK_EXIT(2, ro >= 0 && w >= 0);
        CHECK_EXIT(3, seteuid(0) == 0);
        CHECK_EXIT(4, wr(CGR "/cgt_r/cgroup.procs", "0") == 0);
        CHECK_EXIT(5, mkdir(CGR "/cgt_r/in", 0755) == 0 && chown(CGR "/cgt_r/in", 1000, 1000) == 0);
        CHECK_EXIT(6, seteuid(1000) == 0);
        ro = open(CGR "/cgt_r/in/cgroup.procs", O_RDONLY);
        snprintf(q, sizeof q, "/proc/self/fd/%d", ro);
        CHECK_EXIT(7, wr(q, "0") == 0);
        CHECK_EXIT(8, cg_of(getpid(), b, sizeof b) > 0 && !strcmp(b, "0::/cgt_r/in\n"));
        CHECK_EXIT(9, wr(CGR "/cgt_r/cgroup.procs", "0") == 0);
        CHECK_EXIT(10, seteuid(0) == 0 && rmdir_retry(CGR "/cgt_r/in") == 0);
        if (unshare(CLONE_NEWNS) != 0) _exit(77);
        mkdir("/tmp/cgt_ro", 0755);
        CHECK_EXIT(11, mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) == 0);
        CHECK_EXIT(12, mount(CGR "/cgt_r", "/tmp/cgt_ro", NULL, MS_BIND, NULL) == 0);
        CHECK_EXIT(13, mount(NULL, "/tmp/cgt_ro", NULL, MS_BIND | MS_REMOUNT | MS_RDONLY, NULL) == 0);
        ro = open("/tmp/cgt_ro/cgroup.procs", O_RDONLY);
        snprintf(q, sizeof q, "/proc/self/fd/%d", ro);
        CHECK_EXIT(14, ro >= 0 && open(q, O_WRONLY) < 0 && errno == EROFS);
        _exit(0);
    }
    CHECK(waitpid(c, &st, 0) == c && WIFEXITED(st));
    rmdir("/tmp/cgt_ro");
    if (WEXITSTATUS(st) == 77) printf("  no mount namespaces here, skipped\n");
    else if (WEXITSTATUS(st)) { printf("  opened again: step %d\n", WEXITSTATUS(st)); return 1; }
    /* numbers are those of the pid namespace */
    c = fork();
    if (c == 0) {
        if (unshare(CLONE_NEWPID) != 0) _exit(77);
        pid_t in = fork();
        if (in == 0) {
            if (wr(CGR "/cgt_r/cgroup.procs", "1") != 0) _exit(5);
            if (rd(CGR "/cgt_r/cgroup.procs", b, sizeof b) < 0 || strcmp(b, "1\n")) _exit(6);
            _exit(0);
        }
        _exit(in > 0 && waitpid(in, &st, 0) == in && WIFEXITED(st) ? WEXITSTATUS(st) : 7);
    }
    CHECK(waitpid(c, &st, 0) == c && WIFEXITED(st));
    if (WEXITSTATUS(st) == 77) printf("  no pid namespaces here, skipped\n");
    else if (WEXITSTATUS(st)) { printf("  pid namespace: step %d\n", WEXITSTATUS(st)); return 1; }
    CHECK(rmdir_retry(CGR "/cgt_r") == 0);
    return 0;
}

/* A cgroup handed to a user who runs a user namespace with a range of ids in it (Delegate= with User=): root of that
 * namespace has the rights over the files whose owner and group are mapped, and over no others. */
static int t_cg_userns_rights(void)
{
    CHECK(mnt() == 0);
    if (geteuid() != 0) { printf("  not root, skipped\n"); return 0; }
    CHECK(mkdir(CGR "/cgt_u", 0755) == 0 && mkdir(CGR "/cgt_v", 0755) == 0);
    CHECK(mkdir(CGR "/cgt_w", 0755) == 0 && chown(CGR "/cgt_w", 100000, 0) == 0);
    CHECK(chown(CGR "/cgt_u", 1000, 1000) == 0);
    int up[2], dn[2], st;
    char z, q[64];
    CHECK(pipe(up) == 0 && pipe(dn) == 0);
    pid_t c = fork();
    if (c == 0) {
        close(up[0]); close(dn[1]);
        if (wr(CGR "/cgt_u/cgroup.procs", "0") || setgroups(0, NULL) || setgid(1000) || setuid(1000)) _exit(1);
        if (unshare(CLONE_NEWUSER) != 0) _exit(77);
        /* no maps yet: whose would it be? */
        if (mkdir(CGR "/cgt_u/early", 0755) == 0 || errno != EOVERFLOW) _exit(15);
        if (write(up[1], "r", 1) != 1 || read(dn[0], &z, 1) != 1) _exit(2);
        if (geteuid() != 0) _exit(3);
        /* its own directory goes to another id of the namespace, and stays writable for the namespace's root */
        if (mkdir(CGR "/cgt_u/sub", 0755) || chown(CGR "/cgt_u/sub", 1, 1)) _exit(4);
        struct stat s;
        if (stat(CGR "/cgt_u/sub", &s) || s.st_uid != 1 || s.st_gid != 1) _exit(5);
        if (chown(CGR "/cgt_u/sub", 5000, 5000) == 0 || errno != EINVAL) _exit(6);      /* not mapped */
        if (mkdir(CGR "/cgt_u/sub/in", 0755) || rmdir(CGR "/cgt_u/sub/in")) _exit(7);
        /* a process of another id */
        pid_t p = fork();
        if (p == 0) {
            if (setgid(1) || setuid(1) || write(up[1], "p", 1) != 1) _exit(1);
            for (;;) pause();
        }
        if (p < 0 || read(dn[0], &z, 1) != 1) _exit(8);
        int r = wrpid(CGR "/cgt_u/sub/cgroup.procs", p), r2 = wrpid(CGR "/cgt_u/cgroup.procs", p);
        kill(p, SIGKILL);
        waitpid(p, NULL, 0);
        if (r || r2) _exit(9);
        /* what belongs to the host's root does not */
        if (wr(CGR "/cgt_v/cgroup.procs", "0") != -EACCES || wr(CGR "/cgroup.procs", "0") != -EACCES) _exit(10);
        if (chown(CGR "/cgt_v", 0, 0) == 0 || errno != EPERM) _exit(11);
        if (mkdir(CGR "/cgt_v/in", 0755) == 0 || errno != EACCES) _exit(12);
        if (wr(CGR "/cgt_u/cgroup.max.depth", "7") != -EACCES) _exit(13);               /* limits stay with their owner */
        /* a mapped owner with a group that is not mapped */
        if (wr(CGR "/cgt_w/cgroup.procs", "0") != -EACCES) _exit(16);
        if (chown(CGR "/cgt_w", 0, 0) == 0 || errno != EPERM) _exit(17);
        if (mkdir(CGR "/cgt_w/in", 0755) == 0 || errno != EACCES) _exit(18);
        /* the same through descriptors */
        int d = open(CGR "/cgt_u/sub", O_RDONLY | O_DIRECTORY), f = open(CGR "/cgt_u/sub/cgroup.procs", O_RDONLY);
        if (d < 0 || f < 0 || fchown(d, 2, 2) || fchown(f, 3, 3)) _exit(19);
        if (stat(CGR "/cgt_u/sub", &s) || s.st_uid != 2 || s.st_gid != 2) _exit(20);
        if (stat(CGR "/cgt_u/sub/cgroup.procs", &s) || s.st_uid != 3 || s.st_gid != 3) _exit(21);
        close(d); close(f);
        d = open(CGR "/cgt_w", O_RDONLY | O_DIRECTORY); f = open(CGR "/cgt_w/cgroup.procs", O_RDONLY);
        if (d < 0 || f < 0) _exit(22);
        if (fchown(d, 0, 0) == 0 || errno != EPERM || fchown(f, 0, 0) == 0 || errno != EPERM) _exit(23);
        close(d); close(f);
        if (rmdir_retry(CGR "/cgt_u/sub")) _exit(14);
        _exit(0);
    }
    close(up[1]); close(dn[0]);
    if (read(up[0], &z, 1) == 1) {
        snprintf(q, sizeof q, "/proc/%d/uid_map", (int)c);
        CHECK(wr(q, "0 1000 1\n1 100000 1000\n") == 0);
        snprintf(q, sizeof q, "/proc/%d/gid_map", (int)c);
        CHECK(wr(q, "0 1000 1\n1 100000 1000\n") == 0);
        CHECK(write(dn[1], "m", 1) == 1);
        if (read(up[0], &z, 1) == 1) CHECK(write(dn[1], "g", 1) == 1);
    }
    CHECK(waitpid(c, &st, 0) == c && WIFEXITED(st));
    if (WEXITSTATUS(st) == 77) printf("  no user namespaces here, skipped\n");
    else if (WEXITSTATUS(st)) { printf("  user namespace: step %d\n", WEXITSTATUS(st)); return 1; }
    CHECK(rmdir_retry(CGR "/cgt_u") == 0 && rmdir_retry(CGR "/cgt_v") == 0 && rmdir_retry(CGR "/cgt_w") == 0);
    return 0;
}

/* pids.current must return to its baseline: CG1's charge/uncharge balance */
static int cur(const char *path)
{
    char b[64];
    if (rd(path, b, sizeof b) <= 0) return -1;
    return atoi(b);
}

static void *idle_thread(void *a) { (void)a; usleep(1000); return NULL; }

static int t_cg_pids_balance(void)
{
    CHECK(mnt() == 0);
    CHECK(wr(CGR "/cgroup.subtree_control", "+pids") == 0);
    CHECK(mkdir(CGR "/cgt_p", 0755) == 0);
    CHECK(cur(CGR "/cgt_p/pids.current") == 0);
    int up[2], dn[2];
    CHECK(pipe(up) == 0 && pipe(dn) == 0);
    pid_t c = fork();
    if (c == 0) {
        char z;
        (void)read(dn[0], &z, 1);                       /* parent moved us in */
        for (int i = 0; i < 40; i++) {
            pid_t k = fork();
            if (k == 0) _exit(0);
            if (k < 0 || waitpid(k, NULL, 0) != k) _exit(1);
        }
        for (int r = 0; r < 4; r++) {
            pthread_t t[8];
            for (int i = 0; i < 8; i++) if (pthread_create(&t[i], NULL, idle_thread, NULL)) _exit(2);
            for (int i = 0; i < 8; i++) pthread_join(t[i], NULL);
        }
        (void)write(up[1], "d", 1);
        (void)read(dn[0], &z, 1);
        _exit(0);
    }
    CHECK(wrpid(CGR "/cgt_p/cgroup.procs", c) == 0);
    CHECK(cur(CGR "/cgt_p/pids.current") == 1);
    char z;
    CHECK(write(dn[1], "x", 1) == 1);
    CHECK(read(up[0], &z, 1) == 1);                    /* churn done, c still alive */
    int v = -1;
    for (int i = 0; i < 100 && (v = cur(CGR "/cgt_p/pids.current")) != 1; i++) usleep(20000);
    CHECK(v == 1);
    CHECK(write(dn[1], "x", 1) == 1);
    CHECK(wait_ok(c));
    for (int i = 0; i < 100 && (v = cur(CGR "/cgt_p/pids.current")) != 0; i++) usleep(20000);
    CHECK(v == 0);
    char b[64];
    CHECK(rd(CGR "/cgt_p/cgroup.procs", b, sizeof b) == 0);
    CHECK(rmdir(CGR "/cgt_p") == 0);
    /* init keeps the controllers enabled on the root; nothing to undo */
    return 0;
}

static int t_cg_pids_max(void)
{
    CHECK(mnt() == 0);
    CHECK(wr(CGR "/cgroup.subtree_control", "+pids") == 0);
    CHECK(mkdir(CGR "/cgt_q", 0755) == 0);
    CHECK(wr(CGR "/cgt_q/pids.max", "2") == 0);
    int up[2], dn[2];
    CHECK(pipe(up) == 0 && pipe(dn) == 0);
    pid_t c = fork();
    if (c == 0) {
        char z;
        (void)read(dn[0], &z, 1);
        pid_t k1 = fork();
        if (k1 == 0) { (void)read(dn[0], &z, 1); _exit(0); }
        if (k1 < 0) _exit(1);
        pid_t k2 = fork();
        if (k2 >= 0 || errno != EAGAIN) _exit(2);
        (void)write(up[1], "d", 1);
        (void)write(dn[1], "x", 1);                    /* release k1 (we hold both ends) */
        waitpid(k1, NULL, 0);
        _exit(0);
    }
    CHECK(wrpid(CGR "/cgt_q/cgroup.procs", c) == 0);
    CHECK(write(dn[1], "x", 1) == 1);
    char z;
    CHECK(read(up[0], &z, 1) == 1);
    CHECK(wait_ok(c));
    char b[64];
    CHECK(rd(CGR "/cgt_q/pids.events", b, sizeof b) > 0 && !strncmp(b, "max 1", 5));
    CHECK(rmdir_retry(CGR "/cgt_q") == 0);
    /* init keeps the controllers enabled on the root; nothing to undo */
    return 0;
}

static int has_word(const char *buf, const char *w)
{
    size_t n = strlen(w);
    for (const char *p = buf; (p = strstr(p, w)); p++)
        if ((p == buf || p[-1] == ' ' || p[-1] == '\n') && (p[n] == ' ' || p[n] == '\n' || p[n] == 0)) return 1;
    return 0;
}

/* init enables the controllers at boot, and the user slice too. */
static int t_cg_boot_controllers(void)
{
    char b[128];
    CHECK(rd(CGR "/cgroup.subtree_control", b, sizeof b) > 0);
    CHECK(has_word(b, "cpu") && has_word(b, "io") && has_word(b, "memory") && has_word(b, "pids"));
    struct stat st;
    CHECK(stat(CGR "/user.slice", &st) == 0 && S_ISDIR(st.st_mode));
    CHECK(rd(CGR "/user.slice/cgroup.subtree_control", b, sizeof b) > 0 && has_word(b, "pids"));
    return 0;
}

/* A fresh child exposes every enabled controller's files; knobs round-trip. */
static int t_cg_child_ctrl_files(void)
{
    char b[256];
    CHECK(mnt() == 0);
    CHECK(mkdir(CGR "/cgt_cf", 0755) == 0);
    CHECK(rd(CGR "/cgt_cf/cgroup.controllers", b, sizeof b) > 0);
    CHECK(has_word(b, "cpu") && has_word(b, "io") && has_word(b, "memory") && has_word(b, "pids"));
    static const char *const f[] = { "pids.max", "pids.current", "memory.max", "memory.current",
        "memory.high", "cpu.max", "cpu.weight", "cpu.stat", "io.max", "io.weight" };
    for (unsigned i = 0; i < sizeof f / sizeof *f; i++) {
        char p[96]; snprintf(p, sizeof p, CGR "/cgt_cf/%s", f[i]);
        struct stat st;
        if (stat(p, &st) != 0) { printf("  missing %s\n", f[i]); return 1; }
    }
    CHECK(rd(CGR "/cgt_cf/pids.max", b, sizeof b) > 0 && !strncmp(b, "max", 3));
    CHECK(wr(CGR "/cgt_cf/pids.max", "7") == 0);
    CHECK(rd(CGR "/cgt_cf/pids.max", b, sizeof b) > 0 && !strncmp(b, "7\n", 2));
    CHECK(wr(CGR "/cgt_cf/memory.max", "67108864") == 0);
    CHECK(rd(CGR "/cgt_cf/memory.max", b, sizeof b) > 0 && !strncmp(b, "67108864\n", 9));
    CHECK(wr(CGR "/cgt_cf/cpu.weight", "200") == 0);
    CHECK(rd(CGR "/cgt_cf/cpu.weight", b, sizeof b) > 0 && !strncmp(b, "200\n", 4));
    CHECK(wr(CGR "/cgt_cf/cpu.weight", "0") == -ERANGE);     /* as Linux; it was EINVAL while the file was only text */
    CHECK(wr(CGR "/cgt_cf/cpu.max", "50000 100000") == 0);
    CHECK(rd(CGR "/cgt_cf/cpu.max", b, sizeof b) > 0 && !strncmp(b, "50000 100000", 12));
    CHECK(wr(CGR "/cgt_cf/memory.current", "1") == -EACCES);
    /* a grandchild gets nothing: the child enabled no controller for it */
    CHECK(mkdir(CGR "/cgt_cf/g", 0755) == 0);
    CHECK(rd(CGR "/cgt_cf/g/cgroup.controllers", b, sizeof b) >= 0 && !has_word(b, "pids"));
    struct stat st;
    CHECK(stat(CGR "/cgt_cf/g/pids.max", &st) == -1 && errno == ENOENT);
    CHECK(rmdir(CGR "/cgt_cf/g") == 0);
    /* a recreated cgroup starts from defaults */
    CHECK(rmdir(CGR "/cgt_cf") == 0);
    CHECK(mkdir(CGR "/cgt_cf", 0755) == 0);
    CHECK(rd(CGR "/cgt_cf/pids.max", b, sizeof b) > 0 && !strncmp(b, "max", 3));
    CHECK(rd(CGR "/cgt_cf/cpu.weight", b, sizeof b) > 0 && !strncmp(b, "100\n", 4));
    CHECK(rmdir(CGR "/cgt_cf") == 0);
    return 0;
}

/* pids.max of a child is enforced without anyone enabling +pids first. */
static int t_cg_child_pids_enforced(void)
{
    CHECK(mnt() == 0);
    CHECK(mkdir(CGR "/cgt_pe", 0755) == 0);
    CHECK(wr(CGR "/cgt_pe/pids.max", "2") == 0);
    int up[2], dn[2];
    CHECK(pipe(up) == 0 && pipe(dn) == 0);
    pid_t c = fork();
    if (c == 0) {
        char z;
        (void)read(dn[0], &z, 1);
        pid_t k1 = fork();
        if (k1 == 0) { (void)read(dn[0], &z, 1); _exit(0); }
        if (k1 < 0) _exit(1);
        pid_t k2 = fork();
        if (k2 >= 0 || errno != EAGAIN) _exit(2);
        (void)write(up[1], "d", 1);
        (void)write(dn[1], "x", 1);
        waitpid(k1, NULL, 0);
        _exit(0);
    }
    CHECK(wrpid(CGR "/cgt_pe/cgroup.procs", c) == 0);
    CHECK(write(dn[1], "x", 1) == 1);
    char z;
    CHECK(read(up[0], &z, 1) == 1);
    CHECK(wait_ok(c));
    CHECK(rmdir_retry(CGR "/cgt_pe") == 0);
    return 0;
}

/* crun opens control files relative to a cgroup directory fd (openat, openat2). */
static int t_cg_dirfd_open(void)
{
    char b[64];
    CHECK(mnt() == 0);
    CHECK(mkdir(CGR "/cgt_df", 0755) == 0);
    int d = open(CGR "/cgt_df", O_RDONLY | O_DIRECTORY);
    CHECK(d >= 0);
    int f = openat(d, "pids.max", O_WRONLY);
    CHECK(f >= 0);
    CHECK(write(f, "9", 1) == 1);
    close(f);
    struct { unsigned long long flags, mode, resolve; } how = { O_RDONLY, 0, 0 };
    long r = syscall(SYS_openat2, d, "pids.max", &how, sizeof how);
    CHECK(r >= 0);
    CHECK(read((int)r, b, sizeof b) > 0 && b[0] == '9');
    close((int)r);
    struct stat was, st;
    CHECK(fstat(d, &was) == 0 && was.st_nlink > 0);
    CHECK(rmdir(CGR "/cgt_df") == 0);
    CHECK(fstat(d, &st) == 0 && st.st_ino == was.st_ino);
    /* the descriptor stays that directory's, also when other cgroups are made */
    char n[64];
    for (int i = 0; i < 8; i++) { snprintf(n, sizeof n, CGR "/cgt_df%d", i); CHECK(mkdir(n, 0755) == 0); }
    CHECK(openat(d, "pids.max", O_RDONLY) < 0 && errno == ENOENT);
    CHECK(fstat(d, &st) == 0 && st.st_ino == was.st_ino);
    if (geteuid() == 0) (void)!fchown(d, 1000, 1000);
    for (int i = 0; i < 8; i++) {
        snprintf(n, sizeof n, CGR "/cgt_df%d", i);
        CHECK(stat(n, &st) == 0 && st.st_uid == geteuid() && st.st_ino != was.st_ino);
        CHECK(rmdir(n) == 0);
    }
    close(d);
    return 0;
}

static int t_cg_proc_files(void)
{
    CHECK(mnt() == 0);
    char b[4096];
    CHECK(rd("/proc/filesystems", b, sizeof b) > 0 && strstr(b, "cgroup2"));
    CHECK(rd("/proc/cgroups", b, sizeof b) > 0 && !strncmp(b, "#subsys_name", 12) && strstr(b, "pids"));
    CHECK(rd("/proc/self/mountinfo", b, sizeof b) > 0);
    char *l = strstr(b, " - cgroup2 ");
    CHECK(l != NULL);
    CHECK(strstr(b, "/sys/fs/cgroup ") != NULL);
    CHECK(rd("/proc/mounts", b, sizeof b) > 0 && strstr(b, "cgroup2 /sys/fs/cgroup cgroup2"));
    return 0;
}

static pid_t sleeper(void)
{
    pid_t c = fork();
    if (c == 0) { for (;;) pause(); }
    return c;
}
static int killed(pid_t c)
{
    int st = 0;
    return waitpid(c, &st, 0) == c && WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL;
}

/* cgroup.kill: write-only 0200, "1" SIGKILLs the whole subtree */
static int t_cg_kill_tree(void)
{
    CHECK(mnt() == 0);
    CHECK(mkdir(CGR "/cgt_k", 0755) == 0);
    CHECK(mkdir(CGR "/cgt_k/sub", 0755) == 0);
    struct stat st;
    CHECK(stat(CGR "/cgt_k/cgroup.kill", &st) == 0 && (st.st_mode & 0777) == 0200);
    char b[64];
    int fd = open(CGR "/cgt_k/cgroup.kill", O_RDONLY);
    CHECK(fd < 0 ? errno == EINVAL : (read(fd, b, sizeof b) < 0 && errno == EINVAL));
    if (fd >= 0) close(fd);
    CHECK(wr(CGR "/cgt_k/cgroup.kill", "0") == -EINVAL);
    pid_t a = sleeper(), c = sleeper();
    CHECK(a > 0 && c > 0);
    CHECK(wrpid(CGR "/cgt_k/cgroup.procs", a) == 0);
    CHECK(wrpid(CGR "/cgt_k/sub/cgroup.procs", c) == 0);
    CHECK(wr(CGR "/cgt_k/cgroup.kill", "1") == 0);
    CHECK(killed(a) && killed(c));
    CHECK(rmdir_retry(CGR "/cgt_k/sub") == 0);
    CHECK(rmdir_retry(CGR "/cgt_k") == 0);
    return 0;
}


/* cgroup.freeze really stops tasks: counter freezes, events says frozen 1 only
 * once parked, SIGCONT does not thaw, thaw resumes, SIGKILL still works. */
static int t_cg_freeze_real(void)
{
    CHECK(mnt() == 0);
    CHECK(mkdir(CGR "/cgt_z", 0755) == 0);
    volatile unsigned long *ctr = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    CHECK(ctr != MAP_FAILED);
    pid_t c = fork();
    if (c == 0) { for (;;) (*ctr)++; }
    CHECK(c > 0);
    CHECK(wrpid(CGR "/cgt_z/cgroup.procs", c) == 0);
    usleep(100000);
    CHECK(*ctr > 0);
    CHECK(wr(CGR "/cgt_z/cgroup.freeze", "1") == 0);
    char b[128];
    int ok = 0;
    for (int i = 0; i < 100 && !ok; i++) {
        if (rd(CGR "/cgt_z/cgroup.events", b, sizeof b) > 0 && strstr(b, "frozen 1")) ok = 1;
        else usleep(50000);
    }
    CHECK(ok);
    unsigned long a = *ctr;
    usleep(300000);
    CHECK(*ctr == a);
    kill(c, SIGCONT);
    usleep(300000);
    CHECK(*ctr == a);
    CHECK(wr(CGR "/cgt_z/cgroup.freeze", "0") == 0);
    usleep(300000);
    CHECK(*ctr > a);
    CHECK(rd(CGR "/cgt_z/cgroup.events", b, sizeof b) > 0 && strstr(b, "frozen 0"));
    CHECK(wr(CGR "/cgt_z/cgroup.freeze", "1") == 0);
    usleep(200000);
    CHECK(wr(CGR "/cgt_z/cgroup.kill", "1") == 0);
    CHECK(killed(c));
    CHECK(rmdir_retry(CGR "/cgt_z") == 0);
    return 0;
}

/* A task migrated into an already-frozen cgroup is frozen; migrated back out
 * of it into a thawed cgroup it resumes (Linux cgroup_freezer semantics). */
static int t_cg_freeze_join(void)
{
    CHECK(mnt() == 0);
    CHECK(mkdir(CGR "/cgt_j", 0755) == 0);
    CHECK(wr(CGR "/cgt_j/cgroup.freeze", "1") == 0);
    volatile unsigned long *ctr = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    CHECK(ctr != MAP_FAILED);
    pid_t c = fork();
    if (c == 0) { for (;;) (*ctr)++; }
    CHECK(c > 0);
    usleep(100000);
    CHECK(*ctr > 0);
    CHECK(wrpid(CGR "/cgt_j/cgroup.procs", c) == 0);
    char b[128];
    int ok = 0;
    for (int i = 0; i < 100 && !ok; i++) {
        if (rd(CGR "/cgt_j/cgroup.events", b, sizeof b) > 0 && strstr(b, "frozen 1")) ok = 1;
        else usleep(50000);
    }
    CHECK(ok);
    unsigned long a = *ctr;
    usleep(300000);
    CHECK(*ctr == a);
    /* back out to the root cgroup: thawed */
    CHECK(wrpid(CGR "/cgroup.procs", c) == 0);
    usleep(300000);
    CHECK(*ctr > a);
    CHECK(wrpid(CGR "/cgt_j/cgroup.procs", c) == 0);
    usleep(200000);
    CHECK(wr(CGR "/cgt_j/cgroup.kill", "1") == 0);
    CHECK(killed(c));
    CHECK(rmdir_retry(CGR "/cgt_j") == 0);
    return 0;
}

/* clone3 with CLONE_INTO_CGROUP: fork into the cgroup that `dir` names */
struct c3args { unsigned long long flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size, tls, set_tid, set_tid_size, cgroup; };
static long fork_into(const char *dir)
{
    int fd = open(dir, O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (fd < 0) return -errno;
    struct c3args a;
    memset(&a, 0, sizeof a);
    a.flags = 0x200000000ULL; a.exit_signal = SIGCHLD; a.cgroup = (unsigned)fd;
    long r = syscall(435, &a, sizeof a);
    int e = errno;
    if (r != 0) close(fd);
    return r < 0 ? -e : r;
}

/* The child is in the cgroup from its first step, with the rights, limits and states of a write to cgroup.procs. */
static int t_cg_clone_into(void)
{
    CHECK(mnt() == 0);
    CHECK(mkdir(CGR "/cgt_i", 0755) == 0 && mkdir(CGR "/cgt_i/sub", 0755) == 0);
    char b[256];
    long c = fork_into(CGR "/cgt_i/sub");
    if (c == 0) _exit(cg_of(getpid(), b, sizeof b) > 0 && strstr(b, "0::/cgt_i/sub\n") ? 0 : 1);
    CHECK(c > 0 && wait_ok(c));
    /* it can go on to exec and is counted there */
    c = fork_into(CGR "/cgt_i/sub");
    if (c == 0) { pause(); _exit(0); }
    CHECK(c > 0);
    CHECK(rd(CGR "/cgt_i/sub/pids.current", b, sizeof b) <= 0 || atoi(b) == 1);
    CHECK(rd(CGR "/cgt_i/sub/cgroup.procs", b, sizeof b) > 0 && atol(b) == c);
    CHECK(rmdir(CGR "/cgt_i/sub") != 0 && errno == EBUSY);
    CHECK(wr(CGR "/cgt_i/cgroup.kill", "1") == 0 && killed(c));
    /* what is no cgroup directory, and a cgroup that is gone */
    long r = fork_into("/tmp");
    if (r == 0) _exit(0);
    CHECK(r == -EBADF);
    int fd = open(CGR "/cgt_i/sub", O_RDONLY | O_DIRECTORY);
    CHECK(fd >= 0 && rmdir_retry(CGR "/cgt_i/sub") == 0);
    struct c3args a;
    memset(&a, 0, sizeof a);
    a.flags = 0x200000000ULL; a.exit_signal = SIGCHLD; a.cgroup = (unsigned)fd;
    r = syscall(435, &a, sizeof a);
    if (r == 0) _exit(0);
    CHECK(r == -1 && errno == ENODEV);
    close(fd);
    /* no process in a cgroup that hands out controllers */
    CHECK(mkdir(CGR "/cgt_i/sub", 0755) == 0);
    if (wr(CGR "/cgroup.subtree_control", "+pids") == 0 && wr(CGR "/cgt_i/cgroup.subtree_control", "+pids") == 0) {
        r = fork_into(CGR "/cgt_i");
        if (r == 0) _exit(0);
        CHECK(r == -EBUSY);
        CHECK(wr(CGR "/cgt_i/sub/pids.max", "0") == 0);
        r = fork_into(CGR "/cgt_i/sub");
        if (r == 0) _exit(0);
        CHECK(r == -EAGAIN);
        CHECK(wr(CGR "/cgt_i/sub/pids.max", "max") == 0);
    }
    /* another user may not; not even into a cgroup of its own from one that is not */
    CHECK(chown(CGR "/cgt_i/sub", 1000, 1000) == 0 && chown(CGR "/cgt_i/sub/cgroup.procs", 1000, 1000) == 0);
    pid_t u = fork();
    if (u == 0) {
        if (setgid(1000) != 0 || setuid(1000) != 0) _exit(1);
        long x = fork_into(CGR "/cgt_i");
        if (x == 0) _exit(0);
        if (x != -EACCES) _exit(2);
        x = fork_into(CGR "/cgt_i/sub");
        if (x == 0) _exit(0);
        _exit(x == -EACCES ? 0 : 3);
    }
    CHECK(u > 0 && wait_ok(u));
    /* a frozen one: the child does not run on */
    CHECK(wr(CGR "/cgt_i/sub/cgroup.freeze", "1") == 0);
    volatile unsigned long *ctr = mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    CHECK(ctr != MAP_FAILED);
    c = fork_into(CGR "/cgt_i/sub");
    if (c == 0) { for (;;) (*ctr)++; }
    CHECK(c > 0);
    usleep(300000);
    unsigned long n = *ctr;
    usleep(300000);
    CHECK(*ctr == n);
    CHECK(wr(CGR "/cgt_i/sub/cgroup.freeze", "0") == 0);
    usleep(300000);
    CHECK(*ctr > n);
    CHECK(wr(CGR "/cgt_i/cgroup.kill", "1") == 0 && killed(c));
    munmap((void *)ctr, 4096);
    CHECK(rmdir_retry(CGR "/cgt_i/sub") == 0 && rmdir_retry(CGR "/cgt_i") == 0);
    return 0;
}

/* freeze/kill follow directory ownership: EACCES for a non-owner, writable after chown */
static int t_cg_freeze_delegate(void)
{
    CHECK(mnt() == 0);
    char b[256];
    CHECK(rd("/sys/kernel/cgroup/delegate", b, sizeof b) > 0);
    CHECK(has_word(b, "cgroup.freeze") && has_word(b, "cgroup.kill") && has_word(b, "cgroup.procs"));
    CHECK(mkdir(CGR "/cgt_f", 0755) == 0);
    int up[2], dn[2];
    CHECK(pipe(up) == 0 && pipe(dn) == 0);
    pid_t c = fork();
    if (c == 0) {
        char z;
        if (setgid(1000) != 0 || setuid(1000) != 0) _exit(1);
        (void)write(up[1], "r", 1);
        (void)read(dn[0], &z, 1);
        if (wr(CGR "/cgt_f/cgroup.freeze", "1") != -EACCES) _exit(2);
        if (wr(CGR "/cgt_f/cgroup.kill", "1") != -EACCES) _exit(3);
        (void)write(up[1], "d", 1);
        (void)read(dn[0], &z, 1);            /* chowned */
        if (wr(CGR "/cgt_f/cgroup.freeze", "1") != 0) _exit(4);
        if (rd(CGR "/cgt_f/cgroup.freeze", b, sizeof b) < 1 || b[0] != '1') _exit(5);
        if (rd(CGR "/cgt_f/cgroup.events", b, sizeof b) < 1 || !strstr(b, "frozen 1")) _exit(6);
        if (wr(CGR "/cgt_f/cgroup.freeze", "0") != 0) _exit(7);
        if (rd(CGR "/cgt_f/cgroup.events", b, sizeof b) < 1 || !strstr(b, "frozen 0")) _exit(8);
        if (wr(CGR "/cgt_f/cgroup.freeze", "2") != -EINVAL) _exit(9);
        if (wr(CGR "/cgt_f/cgroup.kill", "1") != 0) _exit(10);
        _exit(0);
    }
    char z;
    CHECK(read(up[0], &z, 1) == 1);
    CHECK(write(dn[1], "x", 1) == 1);
    CHECK(read(up[0], &z, 1) == 1 && z == 'd');
    CHECK(chown(CGR "/cgt_f", 1000, 1000) == 0);
    CHECK(write(dn[1], "x", 1) == 1);
    CHECK(wait_ok(c));
    CHECK(rmdir_retry(CGR "/cgt_f") == 0);
    return 0;
}

/* ---- the cpu controller ------------------------------------------------- */

static char base[512] = CGR;            /* the cgroup the cpu tests work below */

/* path of `f` below the base; one of 8 rotating buffers */
static const char *bp(const char *f)
{
    static char b[8][640];
    static int i;
    i = (i + 1) & 7;
    snprintf(b[i], sizeof b[i], "%s/%s", base, f);
    return b[i];
}

static long long now_us(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000000LL + t.tv_nsec / 1000;
}

/* field `k` of a cpu.stat file, -1 if it is missing */
static long long stat_of(const char *file, const char *k)
{
    char b[1024];
    size_t n = strlen(k);
    if (rd(file, b, sizeof b) <= 0) return -1;
    for (char *l = b; l && *l; l = strchr(l, '\n') ? strchr(l, '\n') + 1 : NULL)
        if (!strncmp(l, k, n) && l[n] == ' ') return atoll(l + n + 1);
    return -1;
}

static long long rusage_us(const struct rusage *r)
{
    return (r->ru_utime.tv_sec + r->ru_stime.tv_sec) * 1000000LL + r->ru_utime.tv_usec + r->ru_stime.tv_usec;
}

/* the calling process computes until it has used `us` of CPU time, a part of it in system calls */
static void burn_us(long long us)
{
    struct rusage r;
    do {
        for (volatile int i = 0; i < 20000; i++) { }
        for (int i = 0; i < 20; i++) (void)syscall(SYS_getppid);
        getrusage(RUSAGE_SELF, &r);
    } while (rusage_us(&r) < us);
}

/* cpu.stat counts what the members used, keeps it when they are gone or have moved, and is hierarchical */
static int t_cpu_stat(void)
{
    mkdir(bp("cgt_s"), 0755);
    CHECK(mkdir(bp("cgt_s/in"), 0755) == 0);
    CHECK(mkdir(bp("cgt_s/other"), 0755) == 0);
    /* in every cgroup, with or without the controller, and all zero in a new one */
    CHECK(stat_of(bp("cpu.stat"), "usage_usec") > 0);
    CHECK(stat_of(bp("cgt_s/in/cpu.stat"), "usage_usec") == 0);
    CHECK(stat_of(bp("cgt_s/in/cpu.stat"), "user_usec") == 0);
    CHECK(stat_of(bp("cgt_s/in/cpu.stat"), "system_usec") == 0);
    CHECK(wr(bp("cgt_s/in/cpu.stat"), "0") == -EACCES || getuid() == 0);
    int dn[2], up[2];
    char z;
    long long b1 = 0, b2 = 0;           /* what the child had used after each burn: a pause of the host makes it run over */
    CHECK(pipe(dn) == 0 && pipe(up) == 0);
    pid_t c = fork();
    if (c == 0) {
        struct rusage r;
        (void)!read(dn[0], &z, 1);
        burn_us(400000);
        getrusage(RUSAGE_SELF, &r);
        b1 = rusage_us(&r);
        (void)!write(up[1], &b1, sizeof b1);
        (void)!read(dn[0], &z, 1);
        burn_us(600000);
        getrusage(RUSAGE_SELF, &r);
        b2 = rusage_us(&r);
        (void)!write(up[1], &b2, sizeof b2);
        _exit(0);
    }
    CHECK(wrpid(bp("cgt_s/in/cgroup.procs"), c) == 0);
    CHECK(write(dn[1], "x", 1) == 1);
    long long last = 0, v;
    for (int i = 0; i < 20; i++) {          /* never runs backwards */
        v = stat_of(bp("cgt_s/in/cpu.stat"), "usage_usec");
        CHECK(v >= last);
        last = v;
        usleep(10000);
    }
    CHECK(last > 0);
    CHECK(read(up[0], &b1, sizeof b1) == sizeof b1 && b1 >= 400000);
    CHECK(wrpid(bp("cgt_s/other/cgroup.procs"), c) == 0);      /* what it used stays behind */
    long long in = stat_of(bp("cgt_s/in/cpu.stat"), "usage_usec");
    CHECK(in >= b1 - 30000 && in < b1 + 80000);
    CHECK(write(dn[1], "x", 1) == 1);
    struct rusage ru;
    int st;
    CHECK(wait4(c, &st, 0, &ru) == c && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    CHECK(stat_of(bp("cgt_s/in/cpu.stat"), "usage_usec") == in);
    long long ot = stat_of(bp("cgt_s/other/cpu.stat"), "usage_usec");
    long long all = stat_of(bp("cgt_s/cpu.stat"), "usage_usec"), want = rusage_us(&ru);
    /* the second burn stops at 600 ms in all, so what the first one ran over is missing here: look at the sum */
    CHECK(read(up[0], &b2, sizeof b2) == sizeof b2 && b2 >= 600000);
    if (in + ot < b2 - 30000 || in + ot >= b2 + 100000) printf("    in %lld other %lld child %lld wait4 %lld us\n", in, ot, b2, want);
    CHECK(ot >= 0 && in + ot >= b2 - 30000 && in + ot < b2 + 100000);
    CHECK(all >= in + ot - 10 && all <= in + ot + 10);
    CHECK(all > want - want / 20 && all < want + want / 20);
    long long u = stat_of(bp("cgt_s/cpu.stat"), "user_usec"), s = stat_of(bp("cgt_s/cpu.stat"), "system_usec");
    CHECK(u > 0 && s > 0 && u + s >= all - 2 && u + s <= all + 2);
    /* a removed child leaves its time to the parent */
    CHECK(rmdir_retry(bp("cgt_s/in")) == 0 && rmdir_retry(bp("cgt_s/other")) == 0);
    v = stat_of(bp("cgt_s/cpu.stat"), "usage_usec");
    CHECK(v >= all - 10 && v <= all + 10);
    CHECK(rmdir_retry(bp("cgt_s")) == 0);
    return 0;
}

static int file_is(const char *file, const char *want)
{
    char b[128];
    if (rd(file, b, sizeof b) < 0 || strcmp(b, want)) { printf("  %s: \"%s\", not \"%s\"\n", file, b, want); return 0; }
    return 1;
}

/* what cpu.max and cpu.max.burst accept, and their defaults */
static int t_cpu_max_files(void)
{
    CHECK(mkdir(bp("cgt_l"), 0755) == 0);
    const char *m = "cgt_l/cpu.max", *b = "cgt_l/cpu.max.burst";
    CHECK(file_is(bp(m), "max 100000\n") && file_is(bp(b), "0\n"));
    CHECK(wr(bp(m), "50000") == 0 && file_is(bp(m), "50000 100000\n"));
    CHECK(wr(bp(m), "20000 50000\n") == 0 && file_is(bp(m), "20000 50000\n"));
    CHECK(wr(bp(m), "30000") == 0 && file_is(bp(m), "30000 50000\n"));     /* the period stays */
    static const char *const bad[] = { "500", "999 100000", "1000 999", "1000 1000001", "x", "-1", "17592186044416" };
    for (unsigned i = 0; i < sizeof bad / sizeof *bad; i++) {
        if (wr(bp(m), bad[i]) != -EINVAL) { printf("  \"%s\" is accepted\n", bad[i]); return 1; }
    }
    CHECK(file_is(bp(m), "30000 50000\n"));
    CHECK(wr(bp(b), "30001") == -EINVAL && wr(bp(b), "x") == -EINVAL);      /* not above the quota */
    CHECK(wr(bp(b), "30000") == 0 && file_is(bp(b), "30000\n"));
    CHECK(wr(bp(m), "20000 50000") == -EINVAL);
    CHECK(wr(bp(m), "max") == 0 && file_is(bp(m), "max 50000\n"));
    CHECK(wr(bp(b), "0") == 0);
    CHECK(stat_of(bp("cgt_l/cpu.stat"), "nr_periods") >= 0 && stat_of(bp("cgt_l/cpu.stat"), "nr_throttled") >= 0);
    CHECK(stat_of(bp("cgt_l/cpu.stat"), "throttled_usec") >= 0 && stat_of(bp("cgt_l/cpu.stat"), "nr_bursts") >= 0);
    CHECK(stat_of(bp("cgt_l/cpu.stat"), "burst_usec") >= 0);
    /* no controller, no file; and a limit does not outlive the controller */
    CHECK(mkdir(bp("cgt_l/c"), 0755) == 0);
    struct stat st;
    CHECK(stat(bp("cgt_l/c/cpu.max"), &st) == -1 && errno == ENOENT);
    CHECK(stat_of(bp("cgt_l/c/cpu.stat"), "nr_periods") == -1 && stat_of(bp("cgt_l/c/cpu.stat"), "usage_usec") == 0);
    CHECK(wr(bp("cgt_l/cgroup.subtree_control"), "+cpu") == 0);
    CHECK(wr(bp("cgt_l/c/cpu.max"), "10000 100000") == 0);
    CHECK(wr(bp("cgt_l/cgroup.subtree_control"), "-cpu") == 0);
    CHECK(wr(bp("cgt_l/cgroup.subtree_control"), "+cpu") == 0);
    CHECK(file_is(bp("cgt_l/c/cpu.max"), "max 100000\n"));
    /* a file opened before the controller went away sets nothing */
    int fd = open(bp("cgt_l/c/cpu.max"), O_WRONLY), fw = open(bp("cgt_l/c/cpu.weight"), O_WRONLY);
    CHECK(fd >= 0 && fw >= 0 && wr(bp("cgt_l/cgroup.subtree_control"), "-cpu") == 0);
    CHECK(write(fd, "10000", 5) == -1 && errno == ENODEV);
    CHECK(write(fw, "300", 3) == -1 && errno == ENODEV);
    close(fd);
    close(fw);
    CHECK(wr(bp("cgt_l/cgroup.subtree_control"), "+cpu") == 0);
    CHECK(file_is(bp("cgt_l/c/cpu.max"), "max 100000\n") && file_is(bp("cgt_l/c/cpu.weight"), "100\n"));
    CHECK(rmdir_retry(bp("cgt_l/c")) == 0 && rmdir_retry(bp("cgt_l")) == 0);
    /* nor a cgroup of the same name */
    CHECK(mkdir(bp("cgt_l"), 0755) == 0 && file_is(bp(m), "max 100000\n") && rmdir(bp("cgt_l")) == 0);
    return 0;
}

/* `n` processes that compute for ever, in the cgroup of `procs` from their first loop on */
/* Each says that it is there before it goes into the cgroup: fork() of the libc blocks every signal in the child until its
 * last system call. A child that a used-up cpu.max stopped before that took a SIGTERM only in the next period. */
static int loops_in(const char *procs, pid_t *p, int n)
{
    for (int i = 0; i < n; i++) {
        int go[2], up[2];
        if (pipe(go) != 0) return -1;
        if (pipe(up) != 0) { close(go[0]); close(go[1]); return -1; }
        p[i] = fork();
        if (p[i] == 0) {
            char z;
            prctl(PR_SET_PDEATHSIG, SIGKILL);       /* a failed test leaves no loop behind */
            close(go[1]);
            (void)!write(up[1], "x", 1);
            close(up[0]);
            close(up[1]);
            (void)!read(go[0], &z, 1);
            for (volatile unsigned long x = 0;; x = x + 1) { }
        }
        char z;
        close(up[1]);
        int r = p[i] < 0 || read(up[0], &z, 1) != 1 ? -1 : wrpid(procs, p[i]);
        close(up[0]);
        close(go[0]);
        close(go[1]);
        if (r != 0) return -1;
    }
    return 0;
}
static void end_all(pid_t *p, int n)
{
    for (int i = 0; i < n; i++) kill(p[i], SIGKILL);
    for (int i = 0; i < n; i++) waitpid(p[i], NULL, 0);
}

#define BUSY 77     /* result of a case: other work on the machine took CPU time, this start does not count */

/* for a failure: the CPUs that took a timer tick late (LeandrOS), at at_ms of the clock of now_us(). One that stood still
 * neither stops a loop in time nor ends a task */
static void late_ticks(void)
{
    char l[256];
    FILE *f = fopen("/proc/rqhold", "r");
    while (f && fgets(l, sizeof l, f)) if (strncmp(l, "# late_tick", 11) == 0) printf("    %s", l);
    if (f) fclose(f);
    fflush(stdout);
}

static char share_note[256];    /* what the last share_of() saw */

/* permille of one CPU the cgroup of `file` (a cpu.stat) uses during `ms` */
static int share_of(const char *file, int ms)
{
    char f[640];
    snprintf(f, sizeof f, "%s", file);
    static const char *const k[] = { "nr_periods", "nr_throttled", "throttled_usec" };
    long long s0[3], s1[3];
    for (int i = 0; i < 3; i++) s0[i] = stat_of(f, k[i]);
    long long t0 = now_us(), u0 = stat_of(f, "usage_usec");
    usleep(ms * 1000);
    long long t1 = now_us(), u1 = stat_of(f, "usage_usec"), t2 = now_us();
    for (int i = 0; i < 3; i++) s1[i] = stat_of(f, k[i]);
    snprintf(share_note, sizeof share_note, "used %lld us in %lld us up to at_ms %lld (usage read in %lld us), "
             "nr_periods +%lld nr_throttled +%lld throttled_usec +%lld",
             u1 - u0, t1 - t0, t1 / 1000, t2 - t1, s1[0] - s0[0], s1[1] - s0[1], s1[2] - s0[2]);
    return (int)((u1 - u0) * 1000 / (t1 - t0));
}
#define NEAR(v, want, tol) do { int v_ = (v); if (v_ < (want) - (tol) || v_ > (want) + (tol)) { \
    printf("  FAIL line %d: %s = %d permille, not %d +- %d\n", __LINE__, #v, v_, want, tol); \
    printf("    last share: %s\n", share_note); late_ticks(); return 1; } } while (0)

/* 20 ms in 100 ms are 20 % of a CPU, for one loop as for four; lifting the limit frees stopped tasks at once */
static int t_cpu_max_quota(void)
{
    CHECK(mkdir(bp("cgt_x"), 0755) == 0);
    pid_t p[4];
    CHECK(wr(bp("cgt_x/cpu.max"), "20000 100000") == 0);
    CHECK(loops_in(bp("cgt_x/cgroup.procs"), p, 1) == 0);
    usleep(200000);
    NEAR(share_of(bp("cgt_x/cpu.stat"), 3000), 200, 30);
    CHECK(loops_in(bp("cgt_x/cgroup.procs"), p + 1, 3) == 0);
    usleep(200000);
    NEAR(share_of(bp("cgt_x/cpu.stat"), 3000), 200, 30);
    long long n = stat_of(bp("cgt_x/cpu.stat"), "nr_periods"), t = stat_of(bp("cgt_x/cpu.stat"), "nr_throttled");
    CHECK(n >= 50 && n <= 80 && t >= 45 && t <= n && stat_of(bp("cgt_x/cpu.stat"), "throttled_usec") > 2000000);
    /* a long period: the tasks are stopped nearly all the time and must not wait for its end */
    CHECK(wr(bp("cgt_x/cpu.max"), "10000 1000000") == 0);
    usleep(400000);
    CHECK(wr(bp("cgt_x/cpu.max"), "max 100000") == 0);
    CHECK(share_of(bp("cgt_x/cpu.stat"), 400) > 500);
    end_all(p, 4);
    CHECK(rmdir_retry(bp("cgt_x")) == 0);
    return 0;
}

/* the limit of a parent holds for the sum of its children, whatever they allow themselves */
static int t_cpu_max_nested(void)
{
    CHECK(mkdir(bp("cgt_y"), 0755) == 0);
    CHECK(wr(bp("cgt_y/cgroup.subtree_control"), "+cpu") == 0);
    CHECK(mkdir(bp("cgt_y/a"), 0755) == 0 && mkdir(bp("cgt_y/b"), 0755) == 0);
    CHECK(wr(bp("cgt_y/cpu.max"), "50000 100000") == 0);
    CHECK(wr(bp("cgt_y/a/cpu.max"), "80000 100000") == 0);
    pid_t p[2];
    CHECK(loops_in(bp("cgt_y/a/cgroup.procs"), p, 1) == 0);
    usleep(200000);
    NEAR(share_of(bp("cgt_y/a/cpu.stat"), 2000), 500, 50);
    /* the other way round: the child's own limit is the smaller one */
    CHECK(wr(bp("cgt_y/a/cpu.max"), "10000 100000") == 0);
    CHECK(loops_in(bp("cgt_y/b/cgroup.procs"), p + 1, 1) == 0);
    usleep(200000);
    long long a0 = stat_of(bp("cgt_y/a/cpu.stat"), "usage_usec"), t0 = now_us();
    NEAR(share_of(bp("cgt_y/cpu.stat"), 2000), 500, 50);
    long long a1 = stat_of(bp("cgt_y/a/cpu.stat"), "usage_usec"), t1 = now_us();
    NEAR((int)((a1 - a0) * 1000 / (t1 - t0)), 100, 30);
    end_all(p, 2);
    CHECK(rmdir_retry(bp("cgt_y/a")) == 0 && rmdir_retry(bp("cgt_y/b")) == 0 && rmdir_retry(bp("cgt_y")) == 0);
    return 0;
}

/* a stopped task can be killed, frozen and moved away, and it holds no lock of the kernel */
static int t_cpu_max_stopped(void)
{
    CHECK(mkdir(bp("cgt_w"), 0755) == 0);
    CHECK(wr(bp("cgt_w/cpu.max"), "1000 1000000") == 0);
    CHECK(mkdir(bp("cgt_free"), 0755) == 0);
    pid_t p;
    /* a signal that ends it: on Linux in the next period, on LeandrOS (it has /proc/lockstat) at once */
    int bound = access("/proc/lockstat", F_OK) == 0 ? 300000 : 2500000;
    static const int sigs[] = { SIGKILL, SIGTERM, SIGKILL, SIGTERM };
    for (int i = 0; i < 4; i++) {
        int st;
        CHECK(loops_in(bp("cgt_w/cgroup.procs"), &p, 1) == 0);
        usleep(100000);
        long long t0 = now_us();
        CHECK(kill(p, sigs[i]) == 0 && waitpid(p, &st, 0) == p);
        long long t1 = now_us();
        if (!WIFSIGNALED(st) || WTERMSIG(st) != sigs[i] || t1 - t0 >= bound) {
            printf("  round %d, signal %d: status 0x%x after %lld us (limit %d) at at_ms %lld, nr_periods %lld nr_throttled %lld\n",
                   i, sigs[i], st, t1 - t0, bound, t1 / 1000, stat_of(bp("cgt_w/cpu.stat"), "nr_periods"),
                   stat_of(bp("cgt_w/cpu.stat"), "nr_throttled"));
            late_ticks();
        }
        CHECK(WIFSIGNALED(st) && WTERMSIG(st) == sigs[i] && t1 - t0 < bound);
    }
    /* a process that is stopped while it works in a directory does not keep others out of it */
    char d[] = "/tmp/cgtXXXXXX", f[64];
    CHECK(mkdtemp(d) != NULL);
    int go[2];
    char z;
    CHECK(pipe(go) == 0);
    p = fork();
    if (p == 0) {
        (void)!read(go[0], &z, 1);
        snprintf(f, sizeof f, "%s/a", d);
        for (;;) { int fd = open(f, O_CREAT | O_RDWR, 0600); (void)!write(fd, d, 8); close(fd); unlink(f); }
    }
    CHECK(wrpid(bp("cgt_w/cgroup.procs"), p) == 0 && write(go[1], "x", 1) == 1);
    usleep(100000);
    snprintf(f, sizeof f, "%s/b", d);
    long long worst = 0;
    for (int i = 0; i < 300; i++) {
        long long t0 = now_us();
        int fd = open(f, O_CREAT | O_RDWR, 0600);
        CHECK(fd >= 0);
        close(fd);
        CHECK(unlink(f) == 0);
        long long t = now_us() - t0;
        if (t > worst) worst = t;
        usleep(1000);
    }
    end_all(&p, 1);
    CHECK(worst < 400000);
    snprintf(f, sizeof f, "%s/a", d);
    unlink(f);
    CHECK(rmdir(d) == 0);
    /* freeze and thaw while it is stopped, then out into a cgroup without a limit: it runs on at once */
    CHECK(loops_in(bp("cgt_w/cgroup.procs"), &p, 1) == 0);
    usleep(100000);
    CHECK(wr(bp("cgt_w/cgroup.freeze"), "1") == 0);
    int ok = 0;
    char b[128];
    for (int i = 0; i < 60 && !ok; i++) {
        if (rd(bp("cgt_w/cgroup.events"), b, sizeof b) > 0 && strstr(b, "frozen 1")) ok = 1; else usleep(50000);
    }
    CHECK(ok && wr(bp("cgt_w/cgroup.freeze"), "0") == 0);
    usleep(50000);
    CHECK(wrpid(bp("cgt_free/cgroup.procs"), p) == 0);
    CHECK(share_of(bp("cgt_free/cpu.stat"), 400) > 500);
    end_all(&p, 1);
    CHECK(rmdir_retry(bp("cgt_w")) == 0 && rmdir_retry(bp("cgt_free")) == 0);
    return 0;
}

/* who got a cgroup cannot change the limits it was given: neither the user a directory was chowned to (as root only)
 * nor a cgroup namespace that starts there */
static int t_cpu_max_owner(void)
{
    static const char *const f[][2] = {
        { "cpu.max", "max" }, { "cpu.max.burst", "0" }, { "cpu.weight", "10000" }, { "cpu.weight.nice", "-20" },
    };
    CHECK(mkdir(bp("cgt_o"), 0755) == 0);
    CHECK(wr(bp("cgt_o/cpu.max"), "50000 100000") == 0 && wr(bp("cgt_o/cpu.weight"), "50") == 0);
    if (geteuid() == 0) {
        CHECK(chown(bp("cgt_o"), 1000, 1000) == 0 && chown(bp("cgt_o/cgroup.procs"), 1000, 1000) == 0);
        CHECK(chown(bp("cgt_o/cgroup.subtree_control"), 1000, 1000) == 0);
        pid_t c = fork();
        if (c == 0) {
            if (setgroups(0, NULL) || setgid(1000) || setuid(1000)) _exit(1);
            for (int i = 0; i < 4; i++) {
                char q[64];
                snprintf(q, sizeof q, "cgt_o/%s", f[i][0]);
                if (wr(bp(q), f[i][1]) != -EACCES) _exit(10 + i);
            }
            /* what it makes itself is its own */
            if (wr(bp("cgt_o/cgroup.subtree_control"), "+cpu") || mkdir(bp("cgt_o/own"), 0755)) _exit(2);
            if (wr(bp("cgt_o/own/cpu.max"), "20000") || wr(bp("cgt_o/own/cpu.weight"), "200")) _exit(3);
            if (rmdir(bp("cgt_o/own")) || wr(bp("cgt_o/cgroup.subtree_control"), "-cpu")) _exit(4);
            _exit(0);
        }
        int st;
        CHECK(waitpid(c, &st, 0) == c && WIFEXITED(st));
        if (WEXITSTATUS(st)) { printf("  user: step %d\n", WEXITSTATUS(st)); return 1; }
    }
    pid_t c = fork();
    if (c == 0) {
        if (wrpid(bp("cgt_o/cgroup.procs"), getpid()) != 0) _exit(1);
        if (unshare(CLONE_NEWCGROUP | (geteuid() ? CLONE_NEWUSER : 0)) != 0) _exit(errno == EPERM ? 77 : 2);
        for (int i = 0; i < 4; i++) {
            char q[64];
            snprintf(q, sizeof q, "cgt_o/%s", f[i][0]);
            int r = wr(bp(q), f[i][1]);
            /* LeandrOS shows the namespace's own tree at once, Linux after a new mount */
            if (r == -ENOENT) { snprintf(q, sizeof q, CGR "/%s", f[i][0]); r = wr(q, f[i][1]); }
            if (r != -EPERM) { printf("  namespace: %s: %d\n", f[i][0], r); fflush(stdout); _exit(10 + i); }
        }
        _exit(0);
    }
    int st;
    CHECK(waitpid(c, &st, 0) == c && WIFEXITED(st));
    if (WEXITSTATUS(st) == 77) printf("  no namespaces here, skipped\n");
    else CHECK(WEXITSTATUS(st) == 0);
    CHECK(file_is(bp("cgt_o/cpu.max"), "50000 100000\n") && file_is(bp("cgt_o/cpu.weight"), "50\n"));
    CHECK(rmdir_retry(bp("cgt_o")) == 0);
    return 0;
}

/* an open control file belongs to the cgroup and the cgroup namespace it was opened in */
static int t_cpu_open_file(void)
{
    /* in a namespace that starts at the cgroup; the writer has another one by then */
    CHECK(mkdir(bp("cgt_k"), 0755) == 0 && mkdir(bp("cgt_k/sub"), 0755) == 0);
    CHECK(wr(bp("cgt_k/cpu.max"), "50000 100000") == 0);
    pid_t c = fork();
    if (c == 0) {
        int out = open(bp("cgt_k/cpu.max"), O_WRONLY);
        if (out < 0 || wrpid(bp("cgt_k/cgroup.procs"), getpid()) != 0) _exit(1);
        if (unshare(CLONE_NEWCGROUP | (geteuid() ? CLONE_NEWUSER : 0)) != 0) _exit(errno == EPERM ? 77 : 2);
        /* LeandrOS shows the namespace's own tree at once, Linux after a new mount */
        int own = access(bp("cgt_k/cpu.max"), F_OK) != 0;
        int in = open(own ? CGR "/cpu.max" : bp("cgt_k/cpu.max"), O_WRONLY);
        if (in < 0) _exit(3);
        if (wr_fd(in, "max") != -EPERM) _exit(4);
        if (wr_fd(out, "40000 100000") != 0) _exit(5);
        if (wrpid(own ? CGR "/sub/cgroup.procs" : bp("cgt_k/sub/cgroup.procs"), getpid()) != 0) _exit(6);
        if (unshare(CLONE_NEWCGROUP) != 0) _exit(7);
        if (wr_fd(in, "max") != -EPERM) _exit(8);
        if (wr_fd(out, "30000 100000") != 0) _exit(9);
        _exit(0);
    }
    int st;
    CHECK(waitpid(c, &st, 0) == c && WIFEXITED(st));
    if (WEXITSTATUS(st) == 77) printf("  no namespaces here, skipped\n");
    else {
        if (WEXITSTATUS(st)) { printf("  namespace: step %d\n", WEXITSTATUS(st)); return 1; }
        CHECK(file_is(bp("cgt_k/cpu.max"), "30000 100000\n"));
    }
    CHECK(rmdir_retry(bp("cgt_k/sub")) == 0 && rmdir_retry(bp("cgt_k")) == 0);

    /* of a cgroup that is gone, also when there is a new one with its name */
    CHECK(mkdir(bp("cgt_k"), 0755) == 0);
    int m = open(bp("cgt_k/cpu.max"), O_WRONLY), w = open(bp("cgt_k/cpu.weight"), O_WRONLY);
    int p = open(bp("cgt_k/cgroup.procs"), O_WRONLY), z = open(bp("cgt_k/cgroup.freeze"), O_WRONLY);
    CHECK(m >= 0 && w >= 0 && p >= 0 && z >= 0);
    for (int i = 0; i < 2; i++) {
        CHECK(rmdir(bp("cgt_k")) == 0);
        CHECK(wr_fd(m, "10000") == -ENODEV && wr_fd(w, "7") == -ENODEV);
        CHECK(mkdir(bp("cgt_k"), 0755) == 0);
        CHECK(wr_fd(m, "10000") == -ENODEV && wr_fd(w, "7") == -ENODEV);
        CHECK(wr_fd(p, "0") == -ENODEV && wr_fd(z, "1") == -ENODEV);
        CHECK(file_is(bp("cgt_k/cpu.max"), "max 100000\n") && file_is(bp("cgt_k/cpu.weight"), "100\n"));
        CHECK(file_is(bp("cgt_k/cgroup.procs"), "") && file_is(bp("cgt_k/cgroup.freeze"), "0\n"));
    }
    close(m); close(w); close(p); close(z);
    CHECK(rmdir(bp("cgt_k")) == 0);
    return 0;
}

/* processes that come and go in a limited cgroup, and limited cgroups that come and go */
static int t_cpu_max_churn(void)
{
    for (int i = 0; i < 30; i++) {
        CHECK(mkdir(bp("cgt_v"), 0755) == 0);
        CHECK(wr(bp("cgt_v/cpu.max"), "5000 20000") == 0);
        pid_t c = fork();
        if (c == 0) {
            if (wrpid(bp("cgt_v/cgroup.procs"), getpid()) != 0) _exit(1);
            for (int k = 0; k < 10; k++) {
                pid_t g = fork();
                if (g == 0) { burn_us(500); _exit(0); }
                if (!wait_ok(g)) _exit(2);
            }
            _exit(0);
        }
        CHECK(wait_ok(c));
        CHECK(rmdir_retry(bp("cgt_v")) == 0);
    }
    return 0;
}

/* cpu.weight and cpu.weight.nice are two views of one value */
static int t_cpu_weight_files(void)
{
    CHECK(mkdir(bp("cgt_g"), 0755) == 0);
    const char *w = "cgt_g/cpu.weight", *n = "cgt_g/cpu.weight.nice";
    CHECK(file_is(bp(w), "100\n") && file_is(bp(n), "0\n"));
    CHECK(wr(bp(w), "0") == -ERANGE && wr(bp(w), "10001") == -ERANGE && wr(bp(w), "x") == -EINVAL);
    CHECK(wr(bp(n), "-21") == -ERANGE && wr(bp(n), "20") == -ERANGE && wr(bp(n), "x") == -EINVAL);
    static const struct { const char *f, *v, *weight, *nice; } c[] = {
        { "cgt_g/cpu.weight", "1", "1\n", "19\n" }, { "cgt_g/cpu.weight", "200", "200\n", "-3\n" },
        { "cgt_g/cpu.weight", "10000", "10000\n", "-20\n" }, { "cgt_g/cpu.weight.nice", "19", "1\n", "19\n" },
        { "cgt_g/cpu.weight.nice", "-20", "8668\n", "-20\n" }, { "cgt_g/cpu.weight.nice", "5", "33\n", "5\n" },
        { "cgt_g/cpu.weight.nice", "0", "100\n", "0\n" },
    };
    for (unsigned i = 0; i < sizeof c / sizeof *c; i++) {
        CHECK(wr(bp(c[i].f), c[i].v) == 0);
        CHECK(file_is(bp(w), c[i].weight) && file_is(bp(n), c[i].nice));
    }
    CHECK(wr(bp(w), "300") == 0 && rmdir(bp("cgt_g")) == 0);
    CHECK(mkdir(bp("cgt_g"), 0755) == 0 && file_is(bp(w), "100\n") && rmdir(bp("cgt_g")) == 0);
    return 0;
}

/* Permille of their common CPU time that `a` got, of two cgroups, during `ms`. `used`: the permille of
 * `cpus` CPUs which both used together. */
static int part_of(const char *a, const char *b, int ms, int cpus, int *used)
{
    char fa[640], fb[640];
    snprintf(fa, sizeof fa, "%s/cpu.stat", a);
    snprintf(fb, sizeof fb, "%s/cpu.stat", b);
    long long t0 = now_us(), a0 = stat_of(fa, "usage_usec"), b0 = stat_of(fb, "usage_usec");
    usleep(ms * 1000);
    long long da = stat_of(fa, "usage_usec") - a0, db = stat_of(fb, "usage_usec") - b0, t = now_us() - t0;
    *used = (int)((da + db) * 1000 / (t * cpus));
    return da + db > 0 ? (int)(da * 1000 / (da + db)) : -1;
}

/* `a` gets `want` permille, +- `tol`: 0 yes, 1 no. */
static int part_is(const char *a, const char *b, int want, int tol, int cpus, int *used)
{
    usleep(500000);
    int v = part_of(a, b, 3000, cpus, used);
    if (v >= want - tol && v <= want + tol) return 0;
    printf("  %d permille, not %d +- %d; both together used %d permille of %d CPUs\n", v, want, tol, *used, cpus);
    return 1;
}

/* the CPUs this process (and what it forks) may use: the first `n` of those it has now; the number it got */
static int use_cpus(int n)
{
    cpu_set_t all, s;
    int k = 0;
    if (sched_getaffinity(0, sizeof all, &all) != 0) return 0;
    CPU_ZERO(&s);
    for (int i = 0; i < CPU_SETSIZE && k < n; i++) if (CPU_ISSET(i, &all)) { CPU_SET(i, &s); k++; }
    return sched_setaffinity(0, sizeof s, &s) == 0 ? k : 0;
}

/* the `i`th CPU this process may use, for `p` alone */
static int pin(pid_t p, int i)
{
    cpu_set_t all, s;
    if (sched_getaffinity(0, sizeof all, &all) != 0) return -1;
    for (int c = 0; c < CPU_SETSIZE; c++) {
        if (!CPU_ISSET(c, &all) || i-- != 0) continue;
        CPU_ZERO(&s);
        CPU_SET(c, &s);
        return sched_setaffinity(p, sizeof s, &s);
    }
    return -1;
}

/* Two cgroups on the same CPUs share them by weight. `pinned`: both have two tasks on every CPU all the time, so other
 * work takes from both alike; else the tasks go where they like, and the result counts only without other work. */
static int weight_share(int cpus, int pinned)
{
    pid_t p[8];
    int n = use_cpus(cpus);
    CHECK(n > 0);
    CHECK(mkdir(bp("cgt_a"), 0755) == 0 && mkdir(bp("cgt_b"), 0755) == 0);
    char a[640], b[640];
    snprintf(a, sizeof a, "%s", bp("cgt_a"));
    snprintf(b, sizeof b, "%s", bp("cgt_b"));
    CHECK(loops_in(bp("cgt_a/cgroup.procs"), p, 2 * n) == 0 && loops_in(bp("cgt_b/cgroup.procs"), p + 2 * n, 2 * n) == 0);
    for (int i = 0; pinned && i < 4 * n; i++) CHECK(pin(p[i], i % n) == 0);
    /* the second is the first turned round while they run; the third is equal again, also with the default weight */
    static const struct { const char *a, *b; int want, tol; } w[] = {
        { "100", "300", 250, 40 }, { "900", "300", 750, 40 }, { "100", "100", 500, 50 },
    };
    for (int i = 0; i < 3; i++) {
        CHECK(wr(bp("cgt_a/cpu.weight"), w[i].a) == 0 && wr(bp("cgt_b/cpu.weight"), w[i].b) == 0);
        int used;
        if (part_is(a, b, w[i].want, w[i].tol, n, &used)) return !pinned && used < 970 ? BUSY : 1;
    }
    end_all(p, 4 * n);
    CHECK(rmdir_retry(a) == 0 && rmdir_retry(b) == 0);
    return 0;
}
static int t_cpu_weight_one(void) { return weight_share(1, 1); }
static int t_cpu_weight_two(void) { return weight_share(2, 1); }
static int t_cpu_weight_spread(void) { return weight_share(2, 0); }

/* What a cgroup gets is divided inside it by weight. Both sides have the same number of tasks: Linux 7.3 gave five
 * loops against one more than the weights say, older versions and LeandrOS do not. */
static int t_cpu_weight_nested(void)
{
    pid_t p[4];
    CHECK(use_cpus(1) == 1);
    CHECK(mkdir(bp("cgt_a"), 0755) == 0 && mkdir(bp("cgt_b"), 0755) == 0);
    CHECK(wr(bp("cgt_b/cgroup.subtree_control"), "+cpu") == 0);
    CHECK(mkdir(bp("cgt_b/x"), 0755) == 0 && mkdir(bp("cgt_b/y"), 0755) == 0);
    char a[640], b[640], x[640], y[640];
    snprintf(a, sizeof a, "%s", bp("cgt_a"));
    snprintf(b, sizeof b, "%s", bp("cgt_b"));
    snprintf(x, sizeof x, "%s", bp("cgt_b/x"));
    snprintf(y, sizeof y, "%s", bp("cgt_b/y"));
    CHECK(wr(bp("cgt_a/cpu.weight"), "200") == 0 && wr(bp("cgt_b/cpu.weight"), "200") == 0);
    CHECK(wr(bp("cgt_b/y/cpu.weight"), "400") == 0);
    CHECK(loops_in(bp("cgt_a/cgroup.procs"), p, 2) == 0);
    CHECK(loops_in(bp("cgt_b/x/cgroup.procs"), p + 2, 1) == 0 && loops_in(bp("cgt_b/y/cgroup.procs"), p + 3, 1) == 0);
    int used;
    if (part_is(a, b, 500, 50, 1, &used) || part_is(x, y, 200, 50, 1, &used)) return 1;
    end_all(p, 4);
    CHECK(rmdir_retry(x) == 0 && rmdir_retry(y) == 0 && rmdir_retry(a) == 0 && rmdir_retry(b) == 0);
    return 0;
}

/* `tries`: a case that measures shares gets this many starts, each with new cgroups and tasks (0: one) */
struct tcase { const char *n; int (*f)(void); int tries; };

static const struct tcase cpu_cases[] = {
    { "cpu_stat", t_cpu_stat }, { "cpu_max_files", t_cpu_max_files }, { "cpu_max_quota", t_cpu_max_quota },
    { "cpu_max_nested", t_cpu_max_nested }, { "cpu_max_stopped", t_cpu_max_stopped }, { "cpu_max_churn", t_cpu_max_churn }, { "cpu_max_owner", t_cpu_max_owner },
    { "cpu_open_file", t_cpu_open_file },
    { "cpu_weight_files", t_cpu_weight_files }, { "cpu_weight_one", t_cpu_weight_one, 3 }, { "cpu_weight_two", t_cpu_weight_two, 3 },
    { "cpu_weight_spread", t_cpu_weight_spread, 3 },
    { "cpu_weight_nested", t_cpu_weight_nested, 3 },
};

/* remove the cgroup `d` and what is below it; ends what still runs there */
static void rm_tree(const char *d)
{
    char q[1024];
    DIR *h = opendir(d);
    if (!h) return;
    snprintf(q, sizeof q, "%s/cgroup.kill", d);
    wr(q, "1");
    for (struct dirent *e; (e = readdir(h)) != NULL;) {
        if ((e->d_type != DT_DIR && e->d_type != DT_UNKNOWN) || !strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
        snprintf(q, sizeof q, "%s/%s", d, e->d_name);
        rm_tree(q);
    }
    closedir(h);
    rmdir_retry(d);
}

/* what a failed case before this one left behind (the cpu cases call theirs cgt_*; cgt_self is where this program is) */
static void sweep(void)
{
    char q[1024];
    DIR *h = opendir(base);
    if (!h) return;
    for (struct dirent *e; (e = readdir(h)) != NULL;) {
        if (strncmp(e->d_name, "cgt_", 4) || !strcmp(e->d_name, "cgt_self")) continue;
        snprintf(q, sizeof q, "%s/%s", base, e->d_name);
        rm_tree(q);
    }
    closedir(h);
}

static int run_cases(const struct tcase *cs, unsigned n)
{
    for (unsigned i = 0; i < n; i++) {
        int ok = 0, busy = 0, k = 0;
        do {
            sweep();
            pid_t c = fork();
            if (c == 0) { int r = cs[i].f(); fflush(stdout); _exit(r); }
            int st;
            ok = c > 0 && waitpid(c, &st, 0) == c && WIFEXITED(st) && WEXITSTATUS(st) == 0;
            if (!ok && c > 0 && WIFEXITED(st) && WEXITSTATUS(st) == BUSY) busy++;
        } while (!ok && ++k < cs[i].tries);
        int skip = !ok && busy && busy == k;
        if (skip) printf("SKIP %s: the machine is busy, not measured\n", cs[i].n);
        else printf("%s %s\n", ok ? "PASS" : "FAIL", cs[i].n);
        fflush(stdout);
        if (skip) nskip++; else if (ok) npass++; else nfail++;
    }
    printf("cgtest: %d passed, %d failed, %d skipped\n", npass, nfail, nskip);
    return nfail != 0;
}

/* cgtest cpu [cgroup]: the cpu controller below `cgroup` (default: the root cgroup) */
static int cpu_main(const char *dir)
{
    if (dir) snprintf(base, sizeof base, "%s", dir);
    else if (mnt() != 0) { printf("cgtest: no cgroup2 filesystem\n"); return 1; }
    if (dir) {      /* a cgroup with processes cannot have children with controllers: move into a leaf */
        mkdir(bp("cgt_self"), 0755);
        if (wrpid(bp("cgt_self/cgroup.procs"), getpid()) != 0) { printf("cgtest: cannot move below %s\n", base); return 1; }
    }
    if (wr(bp("cgroup.subtree_control"), "+cpu") != 0) {
        printf("cgtest: cannot enable the cpu controller below %s\n", base);
        return 1;
    }
    return run_cases(cpu_cases, sizeof cpu_cases / sizeof *cpu_cases);
}

int main(int argc, char **argv)
{
    if (argc > 1 && !strcmp(argv[1], "--print")) {
        char a[64];
        if (self_link(a, sizeof a)) return 1;
        printf("%s\n", a);
        return 0;
    }
    if (argc > 1 && !strcmp(argv[1], "cpu")) return cpu_main(argc > 2 ? argv[2] : NULL);
    if (getuid() != 0) { printf("cgtest: needs root\n"); return 1; }
    static const struct tcase cs[] = {
        { "ns_initial", t_initial }, { "ns_unshare_changes", t_unshare_changes },
        { "ns_fork_inherits", t_fork_inherits }, { "ns_thread_shares", t_thread_shares },
        { "ns_exec_keeps", t_exec_keeps }, { "ns_clone_new", t_clone_new },
        { "ns_eperm_nonroot", t_eperm_nonroot }, { "ns_userns_unshare", t_userns_unshare },
        { "membership_churn", t_churn }, { "ns_leak", t_ns_leak },
        { "cg_boot_mounted", t_cg_boot_mounted }, { "cg_magic", t_cg_magic }, { "cg_mkdir_rmdir", t_cg_mkdir_rmdir },
        { "cg_open_files_of_a_removed_one", t_cg_open_files_of_a_removed_one },
        { "cg_files", t_cg_files }, { "cg_busy_noproc", t_cg_busy_noproc },
        { "cg_migrate", t_cg_migrate }, { "cg_cgns_rel", t_cg_cgns_rel },
        { "cg_delegate", t_cg_delegate }, { "cg_open_rights", t_cg_open_rights }, { "cg_userns_rights", t_cg_userns_rights }, { "cg_pids_balance", t_cg_pids_balance },
        { "cg_pids_max", t_cg_pids_max }, { "cg_proc_files", t_cg_proc_files },
        { "cg_boot_controllers", t_cg_boot_controllers }, { "cg_child_ctrl_files", t_cg_child_ctrl_files },
        { "cg_child_pids_enforced", t_cg_child_pids_enforced }, { "cg_dirfd_open", t_cg_dirfd_open },
        { "cg_kill_tree", t_cg_kill_tree }, { "cg_freeze_delegate", t_cg_freeze_delegate }, { "cg_freeze_real", t_cg_freeze_real }, { "cg_freeze_join", t_cg_freeze_join },
        { "cg_clone_into", t_cg_clone_into },
        { "cpu_stat", t_cpu_stat }, { "cpu_max_files", t_cpu_max_files }, { "cpu_max_churn", t_cpu_max_churn }, { "cpu_max_owner", t_cpu_max_owner },
        { "cpu_open_file", t_cpu_open_file }, { "cpu_weight_files", t_cpu_weight_files },
    };
    return run_cases(cs, sizeof cs / sizeof *cs);
}
