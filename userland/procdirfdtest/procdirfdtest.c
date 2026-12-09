/* procdirfdtest: what crun does as an unprivileged user (userns+mntns+pidns, new proc, dirfd-relative opens). */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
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
#define T(name, expr) do { errno = 0; check(name, (expr)); } while (0)

static int body(int newproc)
{
    char buf[64];
    mkdir("/tmp/pdf", 0755); mkdir("/tmp/pdf/root", 0755); mkdir("/tmp/pdf/root/proc", 0755);
    if (mount("tmpfs", "/tmp/pdf/root", "tmpfs", 0, "") < 0) { perror("mount tmpfs"); return 1; }
    mkdir("/tmp/pdf/root/proc", 0755); mkdir("/tmp/pdf/root/old", 0755);
    const char *pp = "/tmp/pdf/root/proc";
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
        fd = openat(pfd, "self/cgroup", O_RDONLY | O_CLOEXEC); T(n, fd >= 0 && read(fd, buf, sizeof buf) >= 0); if (fd >= 0) close(fd);
        snprintf(n, sizeof n, "%s_%s_sys", tag, on);
        fd = openat(pfd, "sys", O_PATH | O_DIRECTORY | O_CLOEXEC); T(n, fd >= 0); if (fd >= 0) close(fd);
        snprintf(n, sizeof n, "%s_%s_self_dir", tag, on);
        fd = openat(pfd, "self", O_PATH | O_DIRECTORY | O_CLOEXEC); T(n, fd >= 0); if (fd >= 0) close(fd);
        snprintf(n, sizeof n, "%s_%s_thread_self", tag, on);
        fd = openat(pfd, "thread-self/status", O_RDONLY | O_CLOEXEC); T(n, fd >= 0); if (fd >= 0) close(fd);
        snprintf(n, sizeof n, "%s_%s_self_ns", tag, on);
        fd = openat(pfd, "self/ns/pid", O_RDONLY | O_CLOEXEC); T(n, fd >= 0); if (fd >= 0) close(fd);
        close(pfd);
    }
    if (!newproc) return nfail != 0;
    /* root dirfd + pivot_root, then openat(rootfd, "proc/sys") */
    int rootfd = open("/tmp/pdf/root", O_PATH | O_DIRECTORY | O_CLOEXEC);
    T("rootfd_open", rootfd >= 0);
    int fd = openat(rootfd, "proc/sys", O_PATH | O_DIRECTORY | O_CLOEXEC);
    T("rootfd_proc_sys_before_pivot", fd >= 0); if (fd >= 0) close(fd);
    fd = openat(rootfd, "proc/self/cgroup", O_RDONLY);
    T("rootfd_proc_self_cgroup", fd >= 0); if (fd >= 0) close(fd);
    mount("", "/", "", MS_REC | MS_PRIVATE, NULL);
    mount("/tmp/pdf/root", "/tmp/pdf/root", "", MS_BIND | MS_REC, NULL);
    if (syscall(SYS_pivot_root, "/tmp/pdf/root", "/tmp/pdf/root/old") < 0) { perror("pivot_root"); nfail++; }
    else {
        chdir("/");
        umount2("/old", MNT_DETACH);
        T("after_pivot_open_proc_sys", (fd = open("/proc/sys", O_PATH | O_DIRECTORY)) >= 0); if (fd >= 0) close(fd);
        fd = openat(rootfd, "proc/sys", O_PATH | O_DIRECTORY | O_CLOEXEC);
        T("rootfd_proc_sys_after_pivot", fd >= 0); if (fd >= 0) close(fd);
        int r2 = open("/", O_PATH | O_DIRECTORY);
        fd = openat(r2, "proc/sys", O_PATH | O_DIRECTORY | O_CLOEXEC);
        T("newroot_fd_proc_sys", fd >= 0); if (fd >= 0) close(fd);
        fd = openat(r2, "proc/self/cgroup", O_RDONLY);
        T("newroot_fd_proc_self_cgroup", fd >= 0); if (fd >= 0) close(fd);
    }
    return nfail != 0;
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

int main(void)
{
    if (getenv("NSTEST_HOST")) { printf("procdirfdtest: SKIP (host)\n"); return 0; }
    mkdir("/tmp", 01777);
    for (int pidns = 0; pidns < 2; pidns++)
        for (int np = 0; np < 2; np++) {
            printf("-- pidns=%d newproc=%d\n", pidns, np);
            int rc = run_ns(np, pidns);
            check(pidns ? (np ? "run_pidns_newproc" : "run_pidns_hostproc") : (np ? "run_nopidns_newproc" : "run_nopidns_hostproc"), rc == 0);
        }
    printf("procdirfdtest: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}
