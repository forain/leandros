/* procdirfdtest: what crun does as an unprivileged user (userns+mntns+pidns, new proc, dirfd-relative opens). */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/statfs.h>
#include <sys/vfs.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int npass, nfail;
static void check(const char *n, int ok)
{
    printf("%s: %s", n, ok ? "PASS\n" : "FAIL");
    if (!ok) printf(" errno=%d\n", errno);
    ok ? npass++ : nfail++;
}
static int wr(const char *p, const char *s)
{
    int fd = open(p, O_WRONLY); if (fd < 0) return -1;
    int r = write(fd, s, strlen(s)) == (ssize_t)strlen(s) ? 0 : -1; close(fd); return r;
}
static int pre_proc = -1, pre_root = -1;
static int saved_errno;
#define T(name, expr) do { int _ok = (expr); saved_errno = errno; errno = saved_errno; check(name, _ok); } while (0)
#define OA(var, dfd, path, fl) do { errno = 0; (var) = openat((dfd), (path), (fl)); } while (0)

struct ohow { unsigned long long flags, mode, resolve; };
static int o2(int dfd, const char *path, unsigned long long fl, unsigned long long res)
{
    struct ohow h = { fl, 0, res };
    return (int)syscall(437, dfd, path, &h, sizeof h);
}
#define R_NOXDEV 1ULL
#define R_NOMAGIC 2ULL
#define R_NOSYM 4ULL
#define R_BENEATH 8ULL
#define R_INROOT 16ULL
static void o2cases(const char *tag, int pfd, const char *what, const char *rel, unsigned long long fl)
{
    static const struct { const char *n; unsigned long long r; } rs[] = {
        { "none", 0 }, { "nomagic", R_NOMAGIC }, { "beneath", R_BENEATH }, { "inroot", R_INROOT },
        { "noxdev", R_NOXDEV }, { "all", R_NOMAGIC | R_BENEATH | R_NOXDEV }, { "nomagic_inroot", R_NOMAGIC | R_INROOT },
    };
    for (unsigned i = 0; i < sizeof rs / sizeof rs[0]; i++) {
        char n[96]; int fd;
        snprintf(n, sizeof n, "%s_openat2_%s_%s", tag, what, rs[i].n);
        errno = 0; fd = o2(pfd, rel, fl, rs[i].r);
        /* Linux: a root fd to proc/sys crosses a mount, so RESOLVE_NO_XDEV gives EXDEV. */
        if (!strcmp(what, "proc_sys") && (rs[i].r & R_NOXDEV)) { T(n, fd < 0 && errno == EXDEV); }
        else { T(n, fd >= 0); }
        if (fd >= 0) close(fd);
    }
}
static void fscases(const char *tag, int pfd)
{
    char n[96]; struct statfs sf; struct stat st; int fd;
    snprintf(n, sizeof n, "%s_fstatfs_proc_magic", tag);
    memset(&sf, 0, sizeof sf); errno = 0;
    T(n, fstatfs(pfd, &sf) == 0 && (unsigned long)sf.f_type == 0x9fa0);
    snprintf(n, sizeof n, "%s_fstat_dir", tag);
    errno = 0; T(n, fstat(pfd, &st) == 0 && S_ISDIR(st.st_mode));
    OA(fd, pfd, "self/cgroup", O_RDONLY | O_CLOEXEC);
    snprintf(n, sizeof n, "%s_selfcgroup_fstatfs_magic", tag);
    memset(&sf, 0, sizeof sf); errno = 0;
    T(n, fd >= 0 && fstatfs(fd, &sf) == 0 && (unsigned long)sf.f_type == 0x9fa0);
    snprintf(n, sizeof n, "%s_selfcgroup_fstat_reg", tag);
    errno = 0; T(n, fd >= 0 && fstat(fd, &st) == 0 && S_ISREG(st.st_mode));
    if (fd >= 0) close(fd);
    OA(fd, pfd, "sys", O_PATH | O_DIRECTORY | O_CLOEXEC);
    snprintf(n, sizeof n, "%s_sys_fstatfs_magic", tag);
    memset(&sf, 0, sizeof sf); errno = 0;
    T(n, fd >= 0 && fstatfs(fd, &sf) == 0 && (unsigned long)sf.f_type == 0x9fa0);
    if (fd >= 0) close(fd);
}
static const char *g_root = "/tmp/pdf/root";
static int g_disk;
static char RP[256], RO[256];
static int body(int newproc)
{
    char buf[64];
    snprintf(RP, sizeof RP, "%s/proc", g_root); snprintf(RO, sizeof RO, "%s/old", g_root);
    if (!g_disk) {
        mkdir("/tmp/pdf", 0755); mkdir(g_root, 0755);
        if (mount("tmpfs", g_root, "tmpfs", 0, "") < 0) { perror("mount tmpfs"); return 1; }
    }
    mkdir(RP, 0755); mkdir(RO, 0755);
    if (g_disk) { struct stat sb; if (stat(RP, &sb) || stat(RO, &sb)) { perror("mkdir on disk"); return 1; } }
    const char *pp = RP;
    if (newproc) { if (mount("proc", pp, "proc", MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) < 0) { perror("mount proc"); return 1; } }
    else { pp = "/proc"; }
    const char *tag = newproc ? "newproc" : "hostproc";
    char n[96];
    for (int op = 0; op < 2; op++) {
        int fl = op ? O_PATH : O_RDONLY;
        const char *on = op ? "opath" : "rdonly";
        int pfd = open(pp, fl | O_DIRECTORY | O_CLOEXEC);
        snprintf(n, sizeof n, "%s_%s_open", tag, on); T(n, pfd >= 0);
        int fd;
        snprintf(n, sizeof n, "%s_%s_self_cgroup", tag, on);
        OA(fd, pfd, "self/cgroup", O_RDONLY | O_CLOEXEC); T(n, fd >= 0 && read(fd, buf, sizeof buf) >= 0); if (fd >= 0) close(fd);
        snprintf(n, sizeof n, "%s_%s_sys", tag, on);
        OA(fd, pfd, "sys", O_PATH | O_DIRECTORY | O_CLOEXEC); T(n, fd >= 0); if (fd >= 0) close(fd);
        snprintf(n, sizeof n, "%s_%s_self_dir", tag, on);
        OA(fd, pfd, "self", O_PATH | O_DIRECTORY | O_CLOEXEC); T(n, fd >= 0); if (fd >= 0) close(fd);
        snprintf(n, sizeof n, "%s_%s_thread_self", tag, on);
        OA(fd, pfd, "thread-self/status", O_RDONLY | O_CLOEXEC); T(n, fd >= 0); if (fd >= 0) close(fd);
        snprintf(n, sizeof n, "%s_%s_self_ns", tag, on);
        OA(fd, pfd, "self/ns/pid", O_RDONLY | O_CLOEXEC); T(n, fd >= 0); if (fd >= 0) close(fd);
        {
            char tg[48]; snprintf(tg, sizeof tg, "%s_%s", tag, on);
            fscases(tg, pfd);
            o2cases(tg, pfd, "self_cgroup", "self/cgroup", O_RDONLY | O_CLOEXEC);
            o2cases(tg, pfd, "sys", "sys", O_PATH | O_DIRECTORY | O_CLOEXEC);
        }
        close(pfd);
    }
    if (!newproc) return nfail != 0;
    /* root dirfd + pivot_root, then openat(rootfd, "proc/sys") */
    int fd;
    int rootfd = open(g_root, O_PATH | O_DIRECTORY | O_CLOEXEC);
    T("rootfd_open", rootfd >= 0);
    OA(fd, rootfd, "proc/sys", O_PATH | O_DIRECTORY | O_CLOEXEC);
    T("rootfd_proc_sys_before_pivot", fd >= 0); if (fd >= 0) close(fd);
    OA(fd, rootfd, "proc/self/cgroup", O_RDONLY);
    T("rootfd_proc_self_cgroup", fd >= 0); if (fd >= 0) close(fd);
    int dofd = getenv("PDF_NOBIND") == NULL;
    mount("", "/", "", MS_REC | MS_PRIVATE, NULL);
    if (dofd) mount(g_root, g_root, "", MS_BIND | MS_REC, NULL);
    if (syscall(SYS_pivot_root, g_root, RO) < 0) { perror("pivot_root"); nfail++; }
    else {
        chdir("/");
        OA(fd, rootfd, "proc/sys", O_PATH | O_DIRECTORY | O_CLOEXEC);
        T("rootfd_proc_sys_old_tree", fd >= 0); if (fd >= 0) close(fd);
        umount2("/old", MNT_DETACH);
        T("after_pivot_open_proc_sys", (fd = open("/proc/sys", O_PATH | O_DIRECTORY)) >= 0); if (fd >= 0) close(fd);
        OA(fd, rootfd, "proc/sys", O_PATH | O_DIRECTORY | O_CLOEXEC);
        /* With the bind mount rootfd is on the mount below it, which has gone with the old tree, and the proc mounted on it
         * too: the directory is empty there (Linux 7.3: the same). Without it rootfd is on the root. */
        T("rootfd_proc_sys_after_pivot", dofd ? fd < 0 && errno == ENOENT : fd >= 0); if (fd >= 0) close(fd);
        OA(fd, rootfd, "proc", O_PATH | O_DIRECTORY | O_CLOEXEC);
        T("rootfd_proc_dir_after_pivot", fd >= 0); if (fd >= 0) close(fd);
        int r2 = open("/", O_PATH | O_DIRECTORY);
        char l[64], b[256]; snprintf(l, sizeof l, "/proc/self/fd/%d", r2);
        ssize_t k = readlink(l, b, sizeof b - 1); b[k > 0 ? k : 0] = 0; printf("  r2 -> %s\n", b);
        int pd; OA(pd, r2, "proc", O_PATH | O_DIRECTORY | O_CLOEXEC);
        T("newroot_fd_proc_dir", pd >= 0);
        if (pd >= 0) { OA(fd, pd, "sys", O_PATH | O_DIRECTORY | O_CLOEXEC); T("newroot_procdir_sys", fd >= 0); if (fd >= 0) close(fd); close(pd); }
        OA(fd, r2, "proc/sys", O_PATH | O_DIRECTORY | O_CLOEXEC);
        T("newroot_fd_proc_sys", fd >= 0); if (fd >= 0) close(fd);
        OA(fd, r2, "proc/self/cgroup", O_RDONLY);
        T("newroot_fd_proc_self_cgroup", fd >= 0); if (fd >= 0) close(fd);
        OA(fd, r2, "old", O_PATH | O_DIRECTORY);
        T("newroot_fd_old_dir", fd >= 0); if (fd >= 0) close(fd);
    }
    return nfail != 0;
}

/* crun opens /proc and / in the host tree, then enters the namespaces and uses them. */
static int body_pre(int mode)
{
    char buf[64]; int fd; char n[64];
    const char *t = mode == 1 ? "pre_newproc" : "pre_hostproc";
    if (mode == 1) {
        mkdir("/tmp/pdf2", 0755);
        if (mount("tmpfs", "/tmp/pdf2", "tmpfs", 0, "") < 0) { perror("mount tmpfs"); return 1; }
        mkdir("/tmp/pdf2/proc", 0755);
        if (mount("proc", "/tmp/pdf2/proc", "proc", 0, NULL) < 0) { perror("mount proc"); return 1; }
    }
    snprintf(n, sizeof n, "%s_self_cgroup", t);
    OA(fd, pre_proc, "self/cgroup", O_RDONLY | O_CLOEXEC); T(n, fd >= 0 && read(fd, buf, sizeof buf) >= 0); if (fd >= 0) close(fd);
    snprintf(n, sizeof n, "%s_sys", t);
    OA(fd, pre_proc, "sys", O_PATH | O_DIRECTORY | O_CLOEXEC); T(n, fd >= 0); if (fd >= 0) close(fd);
    fscases(t, pre_proc);
    o2cases(t, pre_proc, "self_cgroup", "self/cgroup", O_RDONLY | O_CLOEXEC);
    o2cases(t, pre_proc, "sys", "sys", O_PATH | O_DIRECTORY | O_CLOEXEC);
    o2cases(t, pre_root, "proc_sys", "proc/sys", O_PATH | O_DIRECTORY | O_CLOEXEC);
    snprintf(n, sizeof n, "%s_rootfd_proc_sys", t);
    OA(fd, pre_root, "proc/sys", O_PATH | O_DIRECTORY | O_CLOEXEC); T(n, fd >= 0); if (fd >= 0) close(fd);
    return nfail != 0;
}

static int run_pre(int mode)
{
    pre_proc = open("/proc", O_PATH | O_DIRECTORY | O_CLOEXEC);
    pre_root = open("/", O_PATH | O_DIRECTORY | O_CLOEXEC);
    pid_t p = fork();
    if (p == 0) {
        if (getuid() == 0) { if (setgid(1000) || setuid(1000)) _exit(90); }
        uid_t u = getuid(); gid_t g = getgid(); char m[64];
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS | CLONE_NEWPID) < 0) { perror("unshare"); _exit(91); }
        snprintf(m, sizeof m, "0 %u 1\n", u); if (wr("/proc/self/uid_map", m)) _exit(92);
        wr("/proc/self/setgroups", "deny");
        snprintf(m, sizeof m, "0 %u 1\n", g); if (wr("/proc/self/gid_map", m)) _exit(93);
        pid_t c = fork();
        if (c == 0) _exit(body_pre(mode));
        int st = 0; waitpid(c, &st, 0);
        _exit(WIFEXITED(st) ? WEXITSTATUS(st) : 99);
    }
    int st = 0; waitpid(p, &st, 0);
    close(pre_proc); close(pre_root);
    return WIFEXITED(st) ? WEXITSTATUS(st) : 99;
}

/* crun in rootless podman: /proc opened in the user+mount namespace, then the container's own mount namespace is entered. */
static int run_nested(void)
{
    pid_t p = fork();
    if (p == 0) {
        if (getuid() == 0) { if (setgid(1000) || setuid(1000)) _exit(90); }
        uid_t u = getuid(); gid_t g = getgid(); char m[64];
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS) < 0) { perror("unshare1"); _exit(91); }
        snprintf(m, sizeof m, "0 %u 1\n", u); if (wr("/proc/self/uid_map", m)) _exit(92);
        wr("/proc/self/setgroups", "deny");
        snprintf(m, sizeof m, "0 %u 1\n", g); if (wr("/proc/self/gid_map", m)) _exit(93);
        pre_proc = open("/proc", O_PATH | O_DIRECTORY | O_CLOEXEC);
        pre_root = open("/", O_PATH | O_DIRECTORY | O_CLOEXEC);
        if (unshare(CLONE_NEWNS | CLONE_NEWPID) < 0) { perror("unshare2"); _exit(94); }
        pid_t c = fork();
        if (c == 0) {
            char buf[64]; int fd; char n[64];
            OA(fd, pre_proc, "self/cgroup", O_RDONLY | O_CLOEXEC);
            snprintf(n, sizeof n, "nested_self_cgroup"); T(n, fd >= 0 && read(fd, buf, sizeof buf) >= 0); if (fd >= 0) close(fd);
            OA(fd, pre_proc, "sys", O_PATH | O_DIRECTORY | O_CLOEXEC); T("nested_sys", fd >= 0); if (fd >= 0) close(fd);
            OA(fd, pre_proc, "self/ns/mnt", O_RDONLY | O_CLOEXEC); T("nested_self_ns_mnt", fd >= 0); if (fd >= 0) close(fd);
            errno = 0; fd = o2(pre_proc, "self/cgroup", O_RDONLY | O_CLOEXEC, 0); T("nested_openat2_self_cgroup", fd >= 0); if (fd >= 0) close(fd);
            fscases("nested", pre_proc);
            _exit(nfail != 0);
        }
        int st = 0; waitpid(c, &st, 0);
        _exit(WIFEXITED(st) ? WEXITSTATUS(st) : 99);
    }
    int st = 0; waitpid(p, &st, 0);
    return WIFEXITED(st) ? WEXITSTATUS(st) : 99;
}

/* Security: a /proc dirfd of another mount namespace must never reach the host (or another task's root) through the
 * /proc/<pid|self>/{root,cwd} magic links. In a pivoted container, in a nested mount namespace, all of these must fail. */
/* Is fd the root directory of this process? The link self/root (and self/cwd here) may lead there: proc_pid_get_link() jumps to
 * the path in the task's own fs_struct (Linux fs/proc/base.c), which is no way out. */
static int own_root(int fd)
{
    struct stat a, b;
    return fstat(fd, &a) == 0 && stat("/", &b) == 0 && a.st_dev == b.st_dev && a.st_ino == b.st_ino;
}

static void esc_cases(const char *tag, int pfd)
{
    char n[96], p[64]; int fd;
    static const char *rel[] = { "self/root/etc/passwd", "self/root", "self/root/", "self/cwd", "self/cwd/etc/passwd",
        "1/root/etc/passwd", "1/root", "thread-self/root/etc/passwd", "sys/../self/root/etc/passwd", "self/task/1/root/etc/passwd" };
    for (unsigned i = 0; i < sizeof rel / sizeof rel[0]; i++) {
        for (int op = 0; op < 2; op++) {
            snprintf(n, sizeof n, "%s_esc_%s_%s", tag, rel[i], op ? "opath" : "rdonly");
            OA(fd, pfd, rel[i], op ? (O_PATH | O_CLOEXEC) : (O_RDONLY | O_CLOEXEC));
            int own = !strcmp(rel[i], "self/root") || !strcmp(rel[i], "self/root/") || !strcmp(rel[i], "self/cwd");
            T(n, fd < 0 || (own && own_root(fd))); if (fd >= 0) close(fd);
        }
    }
    snprintf(p, sizeof p, "%d/root/etc/passwd", (int)getppid());
    snprintf(n, sizeof n, "%s_esc_ppid_root", tag); OA(fd, pfd, p, O_RDONLY | O_CLOEXEC); T(n, fd < 0); if (fd >= 0) close(fd);
    snprintf(p, sizeof p, "%d/cwd/etc/passwd", (int)getppid());
    snprintf(n, sizeof n, "%s_esc_ppid_cwd", tag); OA(fd, pfd, p, O_RDONLY | O_CLOEXEC); T(n, fd < 0); if (fd >= 0) close(fd);
    snprintf(n, sizeof n, "%s_esc_openat2_root", tag);
    errno = 0; fd = o2(pfd, "self/root/etc/passwd", O_RDONLY | O_CLOEXEC, R_NOMAGIC); T(n, fd < 0); if (fd >= 0) close(fd);
    snprintf(n, sizeof n, "%s_esc_openat2_plain", tag);
    errno = 0; fd = o2(pfd, "self/root/etc/passwd", O_RDONLY | O_CLOEXEC, 0); T(n, fd < 0); if (fd >= 0) close(fd);
    /* the positive path still works through the same descriptor */
    snprintf(n, sizeof n, "%s_esc_self_cgroup_ok", tag);
    OA(fd, pfd, "self/cgroup", O_RDONLY | O_CLOEXEC); T(n, fd >= 0); if (fd >= 0) close(fd);
}

/* mode 0: /proc opened by the host process (ns 0, bwrap-style); mode 1: opened in the user+mount namespace. */
static int run_esc(int mode)
{
    int hostproc = mode == 0 ? open("/proc", O_PATH | O_DIRECTORY | O_CLOEXEC) : -1;
    pid_t p = fork();
    if (p == 0) {
        if (getuid() == 0) { if (setgid(1000) || setuid(1000)) _exit(90); }
        uid_t u = getuid(); gid_t g = getgid(); char m[64];
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS) < 0) { perror("unshare1"); _exit(91); }
        snprintf(m, sizeof m, "0 %u 1\n", u); if (wr("/proc/self/uid_map", m)) _exit(92);
        wr("/proc/self/setgroups", "deny");
        snprintf(m, sizeof m, "0 %u 1\n", g); if (wr("/proc/self/gid_map", m)) _exit(93);
        int pfd = mode == 0 ? hostproc : open("/proc", O_PATH | O_DIRECTORY | O_CLOEXEC);
        pid_t c = fork();
        if (c == 0) {
            mkdir("/tmp/pdfesc", 0755);
            mount("", "/", "", MS_REC | MS_PRIVATE, NULL);
            if (mount("tmpfs", "/tmp/pdfesc", "tmpfs", 0, "") < 0) { perror("mount tmpfs"); _exit(95); }
            mkdir("/tmp/pdfesc/old", 0755); mkdir("/tmp/pdfesc/etc", 0755);
            int f = open("/tmp/pdfesc/etc/inside", O_CREAT | O_WRONLY, 0644); if (f >= 0) close(f);
            if (syscall(SYS_pivot_root, "/tmp/pdfesc", "/tmp/pdfesc/old") < 0) { perror("pivot_root"); _exit(96); }
            chdir("/"); umount2("/old", MNT_DETACH);
            if (unshare(CLONE_NEWNS) < 0) { perror("unshare2"); _exit(94); }
            esc_cases(mode ? "esc_userns" : "esc_ns0", pfd);
            _exit(nfail != 0);
        }
        int st = 0; waitpid(c, &st, 0);
        _exit(WIFEXITED(st) ? WEXITSTATUS(st) : 99);
    }
    int st = 0; waitpid(p, &st, 0);
    if (hostproc >= 0) close(hostproc);
    return WIFEXITED(st) ? WEXITSTATUS(st) : 99;
}

static int run_ns(int newproc, int pidns)
{
    pid_t p = fork();
    if (p == 0) {
        if (getuid() == 0) { if (setgid(1000) || setuid(1000)) _exit(90); }
        uid_t u = getuid(); gid_t g = getgid(); char m[64];
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS | (pidns ? CLONE_NEWPID : 0)) < 0) { perror("unshare"); _exit(91); }
        snprintf(m, sizeof m, "0 %u 1\n", u); if (wr("/proc/self/uid_map", m)) _exit(92);
        wr("/proc/self/setgroups", "deny");
        snprintf(m, sizeof m, "0 %u 1\n", g); if (wr("/proc/self/gid_map", m)) _exit(93);
        pid_t c = fork();
        if (c == 0) _exit(body(newproc));
        int st = 0; waitpid(c, &st, 0);
        _exit(WIFEXITED(st) ? WEXITSTATUS(st) : 99);
    }
    int st = 0; waitpid(p, &st, 0);
    return WIFEXITED(st) ? WEXITSTATUS(st) : 99;
}

int main(int argc, char **argv)
{
    if (getenv("NSTEST_HOST")) { printf("procdirfdtest: SKIP (host)\n"); return 0; }
    if (argc > 1) setenv("PDF_NOBIND", "1", 1);
    mkdir("/tmp", 01777);
    for (int pidns = 0; pidns < 2; pidns++)
        for (int np = 0; np < 2; np++) {
            if (!np && pidns) continue;
            printf("-- pidns=%d newproc=%d\n", pidns, np);
            int rc = run_ns(np, pidns);
            check(pidns ? (np ? "run_pidns_newproc" : "run_pidns_hostproc") : (np ? "run_nopidns_newproc" : "run_nopidns_hostproc"), rc == 0);
        }
    {   /* rootfs on a real disk directory (podman's is on f2fs), bind-mounted on itself, as crun sets it up */
        char d[128]; snprintf(d, sizeof d, "/var/tmp/pdfroot%d", (int)getpid());
        if (mkdir(d, 0755) == 0 && chown(d, 1000, 1000) == 0) {
            g_root = d; g_disk = 1;
            printf("-- disk rootfs pidns=1 newproc=1 bind\n");
            unsetenv("PDF_NOBIND");
            check("run_disk_bind", run_ns(1, 1) == 0);
            unsetenv("PDF_NOBIND");
            g_disk = 0; g_root = "/tmp/pdf/root";
        } else printf("SKIP disk rootfs: %s\n", strerror(errno));
    }
    printf("-- proc fd from the outer mount namespace\n");
    check("run_nested", run_nested() == 0);
    printf("-- /proc magic-link escapes (must fail)\n");
    check("run_esc_ns0", run_esc(0) == 0);
    check("run_esc_userns", run_esc(1) == 0);
    printf("-- pre-opened host fds\n");
    check("run_pre_hostproc", run_pre(0) == 0);
    check("run_pre_newproc", run_pre(1) == 0);
    printf("-- pidns=1 newproc=1 nobind\n"); setenv("PDF_NOBIND", "1", 1);
    check("run_pidns_newproc_nobind", run_ns(1, 1) == 0);
    printf("procdirfdtest: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}
