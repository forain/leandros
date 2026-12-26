/*
 * chroottest — what a toolchain running in a chroot needs from the kernel,
 * with the results Linux gives. Like syscalltest, the same file builds for
 * the host (cc chroottest.c) and for LeandrOS (scripts/toolchain/<arch>-linux-musl-cc -static).
 * Run as root (chroot/mount need it); as another
 * user the root-only cases SKIP.
 *
 *   chroottest [-d DIR]     work directory (default /var/tmp, a disk
 *                           filesystem; it must not be tmpfs: the long-path
 *                           cases need a filesystem with PATH_MAX paths)
 *
 * openat2:
 *   openat2_how          open_how size versioning (EINVAL / E2BIG), flags,
 *                        mode and resolve validation, and that the flags in
 *                        the struct are the ones honoured (O_CREAT|O_EXCL)
 *   openat2_beneath      RESOLVE_BENEATH: "..", absolute paths and symlinks
 *                        leaving the directory are EXDEV, inside ones work
 *   openat2_in_root      RESOLVE_IN_ROOT: "/", ".." and absolute symlinks
 *                        stay in the directory
 *   openat2_no_symlinks  RESOLVE_NO_SYMLINKS: ELOOP; O_PATH|O_NOFOLLOW opens
 *                        a final link itself
 *   openat2_no_magic     RESOLVE_NO_MAGICLINKS: /proc/self/exe is ELOOP
 *   openat2_no_xdev      RESOLVE_NO_XDEV: a directory bind-mounted on itself is
 *                        EXDEV, in the first mount namespace and in one of its
 *                        own; an absolute path starts at the root's mount
 * vfork / clone:
 *   vfork_shared         vfork(): the parent is suspended until the child
 *                        exits, and sees the child's stores (CLONE_VM)
 *   vfork_exec           vfork() + execve, exit status through wait
 *   clone_vfork_novm     clone(CLONE_VFORK|SIGCHLD) without CLONE_VM: the
 *                        parent still waits for the child's exit
 *   clone3_errors        clone3 size versioning and argument validation
 *   clone3_clear_sighand CLONE_CLEAR_SIGHAND: default handlers in the child
 *   clone3_fork          clone3 as fork: exit status, CLONE_PARENT_SETTID
 *                        and CLONE_PIDFD through their separate pointers
 *   clone3_vfork         clone3(CLONE_VM|CLONE_VFORK) shares memory
 *   clone_pidfd_emfile   clone(CLONE_PIDFD) with a full fd table: EMFILE and
 *                        no child left behind
 * paths:
 *   long_path            a path > 255 (and ~1000) bytes: mkdir, open, stat,
 *                        chdir, getcwd, /proc/self/fd, openat; PATH_MAX and
 *                        NAME_MAX limits are ENAMETOOLONG
 *   long_path_chroot     the same > 255 bytes below a chroot whose root is
 *                        itself > 255 bytes deep
 * chroot:
 *   chroot_proc          mount -t proc onto <root>/proc from outside;
 *                        inside: /proc/self/{exe,cwd,root,fd/N} read
 *                        chroot-relative, /proc/self/status opens
 *   chroot_dev_inside    mount -t devtmpfs /dev from inside the chroot;
 *                        /dev/null works; /proc/mounts lists both
 *   chroot_bind          mount --bind of a host directory into the chroot
 *   chroot_names         trailing slashes and `..` after a name, also below
 *                        a directory descriptor
 *   chroot_umount        umount of the chroot's /proc: /proc/self is gone
 *   chroot_unix_socket   AF_UNIX bind in the chroot (absolute, and relative
 *                        to the cwd) lands in the jail, under its bind-mounted
 *                        /tmp; the host connects to it there
 * ff_chroot_helper_{fs,vm}  Firefox's CLONE_FS helper chroots into
 *                      /proc/self/fdinfo; the parent's root is empty, nothing
 *                      (incl. /proc/self/status) opens, '..' stays, fds work
 * procfd_info          /proc/<pid>/fdinfo dir and fdinfo/N (pos, flags, mnt_id)
 * /proc/self/fd/N/ as a directory:
 *   procfd_walk          mkdir, create, lstat, rewrite, unlink and chdir
 *                        through /proc/self/fd/N/<name> of an O_PATH
 *                        directory fd; readlink shows each held directory;
 *                        /proc/<own pid>/fd/N reopens; ENOTDIR / ENOENT below
 *                        a file fd / a closed fd (disk filesystem)
 *   procfd_walk_tmpfs    the same on /tmp
 *   procfd_walk_chroot   the same in a chroot with a bind-mounted /tmp, as
 *                        uid 1000 (the Claude Code CLI's setup)
 *
 * mounts:
 *   f2fs_mount_child     an f2fs mount made by a process that then exits
 *                        still answers stat/getdents64 (root's device,
 *                        mounted again read-only)
 *
 * Output: "<name>: PASS|FAIL ...|SKIP ..." per case and a summary
 * "chroottest: N passed, M failed, K skipped". Exit status = failures.
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef SYS_openat2
#define SYS_openat2 437
#endif
#ifndef SYS_clone3
#define SYS_clone3 435
#endif
#ifndef CLONE_PIDFD
#define CLONE_PIDFD 0x1000
#endif
#ifndef RESOLVE_NO_XDEV
#define RESOLVE_NO_XDEV       0x01
#define RESOLVE_NO_MAGICLINKS 0x02
#define RESOLVE_NO_SYMLINKS   0x04
#define RESOLVE_BENEATH       0x08
#define RESOLVE_IN_ROOT       0x10
#endif

struct how { uint64_t flags, mode, resolve; };
struct cargs {
    uint64_t flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size, tls,
             set_tid, set_tid_size, cgroup;
};

static int npass, nfail, nskip;
static void pass(const char *n) { printf("%s: PASS\n", n); npass++; fflush(stdout); }
static void skip(const char *n, const char *why) { printf("%s: SKIP %s\n", n, why); nskip++; fflush(stdout); }
static void fail(const char *n, const char *fmt, ...) __attribute__((format(printf, 2, 3)));
static void fail(const char *n, const char *fmt, ...) {
    va_list ap;
    printf("%s: FAIL ", n);
    va_start(ap, fmt); vprintf(fmt, ap); va_end(ap);
    printf("\n"); nfail++; fflush(stdout);
}

static long ct_openat2(int dfd, const char *p, struct how *h, size_t sz) {
    return syscall(SYS_openat2, dfd, p, h, sz);
}
static long clone3(struct cargs *a, size_t sz) { return syscall(SYS_clone3, a, sz); }

/* Expect `r` to be -1 with errno `e`; record a failure message otherwise. */
#define EXPECT_ERR(name, r, e, what) do { long _r = (r); int _e = errno; \
    if (_r != -1 || _e != (e)) { fail(name, "%s: got %ld errno %d, want errno %d", what, _r, _r == -1 ? _e : 0, e); return; } \
    } while (0)
#define EXPECT_OK(name, r, what) do { long _r = (r); \
    if (_r < 0) { fail(name, "%s: errno %d", what, errno); return; } } while (0)

static char work[512];           /* per-run work directory */
static const char *self_path;    /* our own binary */

static void rm_rf(const char *p) {
    char cmd[8192];
    struct stat st;
    if (lstat(p, &st) < 0) return;
    if (S_ISDIR(st.st_mode)) {
        int fd = open(p, O_RDONLY | O_DIRECTORY);
        if (fd >= 0) {
            char buf[4096];
            for (;;) {
                long n = syscall(SYS_getdents64, fd, buf, sizeof buf);
                if (n <= 0) break;
                for (long off = 0; off < n;) {
                    unsigned short reclen = *(unsigned short *)(buf + off + 16);
                    const char *nm = buf + off + 19;
                    if (strcmp(nm, ".") && strcmp(nm, "..")) {
                        snprintf(cmd, sizeof cmd, "%s/%s", p, nm);
                        rm_rf(cmd);
                    }
                    off += reclen;
                }
            }
            close(fd);
        }
        rmdir(p);
    } else {
        unlink(p);
    }
}

static int write_file(const char *p, const char *s) {
    int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) return -1;
    ssize_t w = write(fd, s, strlen(s));
    close(fd);
    return w == (ssize_t)strlen(s) ? 0 : -1;
}

/* ── openat2 ──────────────────────────────────────────────────────────── */

static void openat2_how(void) {
    const char *N = "openat2_how";
    char p[600];
    snprintf(p, sizeof p, "%s/how", work);
    unlink(p);
    struct { struct how h; uint64_t ext[2]; } big;
    memset(&big, 0, sizeof big);
    big.h.flags = O_RDWR | O_CREAT | O_EXCL | O_CLOEXEC;
    big.h.mode = 0600;
    EXPECT_ERR(N, ct_openat2(AT_FDCWD, p, &big.h, 16), EINVAL, "size 16");
    EXPECT_ERR(N, ct_openat2(AT_FDCWD, p, &big.h, 8192), E2BIG, "size 8192");
    big.ext[1] = 1;
    EXPECT_ERR(N, ct_openat2(AT_FDCWD, p, &big.h, sizeof big), E2BIG, "nonzero tail");
    big.ext[1] = 0;
    /* The struct's flags are honoured: O_CREAT|O_EXCL creates, then EEXIST. */
    long fd = ct_openat2(AT_FDCWD, p, &big.h, sizeof big);
    EXPECT_OK(N, fd, "create (zero tail, size 40)");
    struct stat st;
    /* umask may only clear bits of the requested 0600 */
    if (fstat((int)fd, &st) < 0 || (st.st_mode & 07777 & ~0600) != 0) {
        fail(N, "mode %o", st.st_mode & 07777); close((int)fd); return;
    }
    if (!(fcntl((int)fd, F_GETFD) & FD_CLOEXEC)) { fail(N, "O_CLOEXEC not set"); close((int)fd); return; }
    close((int)fd);
    EXPECT_ERR(N, ct_openat2(AT_FDCWD, p, &big.h, sizeof(struct how)), EEXIST, "O_EXCL again");
    struct how h = { O_RDONLY, 0644, 0 };
    EXPECT_ERR(N, ct_openat2(AT_FDCWD, p, &h, sizeof h), EINVAL, "mode without O_CREAT");
    h = (struct how){ O_RDONLY, 0, 0x40 };
    EXPECT_ERR(N, ct_openat2(AT_FDCWD, p, &h, sizeof h), EINVAL, "unknown resolve bit");
    h = (struct how){ O_RDONLY, 0, RESOLVE_BENEATH | RESOLVE_IN_ROOT };
    EXPECT_ERR(N, ct_openat2(AT_FDCWD, p, &h, sizeof h), EINVAL, "BENEATH|IN_ROOT");
    h = (struct how){ (uint64_t)1 << 40, 0, 0 };
    EXPECT_ERR(N, ct_openat2(AT_FDCWD, p, &h, sizeof h), EINVAL, "flags above 32 bits");
    h = (struct how){ O_PATH | O_RDWR, 0, 0 };
    EXPECT_ERR(N, ct_openat2(AT_FDCWD, p, &h, sizeof h), EINVAL, "O_PATH|O_RDWR");
    h = (struct how){ O_RDONLY, 0, 0 };
    fd = ct_openat2(AT_FDCWD, p, &h, sizeof h);
    EXPECT_OK(N, fd, "plain O_RDONLY");
    if (write((int)fd, "x", 1) != -1) { fail(N, "O_RDONLY fd writable"); close((int)fd); return; }
    close((int)fd);
    unlink(p);
    pass(N);
}

/* d/ { f, sub/g, up -> ../outside, abs -> /etc, inl -> sub/g, absin -> /f } */
static int make_tree(char *d, size_t dl) {
    snprintf(d, dl, "%s/tree", work);
    rm_rf(d);
    char p[700];
    if (mkdir(d, 0755) < 0) return -1;
    snprintf(p, sizeof p, "%s/f", d);       if (write_file(p, "f") < 0) return -1;
    snprintf(p, sizeof p, "%s/sub", d);     if (mkdir(p, 0755) < 0) return -1;
    snprintf(p, sizeof p, "%s/sub/g", d);   if (write_file(p, "g") < 0) return -1;
    snprintf(p, sizeof p, "%s/outside", work); if (write_file(p, "o") < 0) return -1;
    snprintf(p, sizeof p, "%s/up", d);      if (symlink("../outside", p) < 0) return -1;
    snprintf(p, sizeof p, "%s/abs", d);     if (symlink("/etc", p) < 0) return -1;
    snprintf(p, sizeof p, "%s/inl", d);     if (symlink("sub/g", p) < 0) return -1;
    snprintf(p, sizeof p, "%s/absin", d);   if (symlink("/f", p) < 0) return -1;
    return 0;
}

static int read1(int fd) { char c = 0; return read(fd, &c, 1) == 1 ? c : -1; }

static void openat2_beneath(void) {
    const char *N = "openat2_beneath";
    char d[600];
    if (make_tree(d, sizeof d) < 0) { fail(N, "setup: errno %d", errno); return; }
    int dfd = open(d, O_RDONLY | O_DIRECTORY);
    EXPECT_OK(N, dfd, "open tree");
    struct how h = { O_RDONLY, 0, RESOLVE_BENEATH };
    long fd = ct_openat2(dfd, "f", &h, sizeof h);
    EXPECT_OK(N, fd, "f");
    if (read1((int)fd) != 'f') { fail(N, "f content"); return; }
    close((int)fd);
    fd = ct_openat2(dfd, "sub/../inl", &h, sizeof h);
    EXPECT_OK(N, fd, "sub/../inl");
    if (read1((int)fd) != 'g') { fail(N, "inl content"); return; }
    close((int)fd);
    EXPECT_ERR(N, ct_openat2(dfd, "../outside", &h, sizeof h), EXDEV, "../outside");
    EXPECT_ERR(N, ct_openat2(dfd, "sub/../../outside", &h, sizeof h), EXDEV, "sub/../../outside");
    EXPECT_ERR(N, ct_openat2(dfd, "/etc/passwd", &h, sizeof h), EXDEV, "absolute");
    EXPECT_ERR(N, ct_openat2(dfd, "up", &h, sizeof h), EXDEV, "symlink up");
    EXPECT_ERR(N, ct_openat2(dfd, "abs/passwd", &h, sizeof h), EXDEV, "absolute symlink");
    close(dfd);
    pass(N);
}

static void openat2_in_root(void) {
    const char *N = "openat2_in_root";
    char d[600];
    if (make_tree(d, sizeof d) < 0) { fail(N, "setup: errno %d", errno); return; }
    int dfd = open(d, O_RDONLY | O_DIRECTORY);
    EXPECT_OK(N, dfd, "open tree");
    struct how h = { O_RDONLY, 0, RESOLVE_IN_ROOT };
    const char *names[] = { "/f", "../../f", "absin", "sub/../../../f", "/sub/g" };
    const char want[] = { 'f', 'f', 'f', 'f', 'g' };
    for (int i = 0; i < 5; i++) {
        long fd = ct_openat2(dfd, names[i], &h, sizeof h);
        if (fd < 0) { fail(N, "%s: errno %d", names[i], errno); close(dfd); return; }
        int c = read1((int)fd);
        close((int)fd);
        if (c != want[i]) { fail(N, "%s read %c", names[i], c); close(dfd); return; }
    }
    /* "up" -> ../outside, clamped at the root: tree/outside does not exist. */
    EXPECT_ERR(N, ct_openat2(dfd, "up", &h, sizeof h), ENOENT, "up (clamped)");
    close(dfd);
    pass(N);
}

static void openat2_no_symlinks(void) {
    const char *N = "openat2_no_symlinks";
    char d[600];
    if (make_tree(d, sizeof d) < 0) { fail(N, "setup: errno %d", errno); return; }
    int dfd = open(d, O_RDONLY | O_DIRECTORY);
    EXPECT_OK(N, dfd, "open tree");
    struct how h = { O_RDONLY, 0, RESOLVE_NO_SYMLINKS };
    long fd = ct_openat2(dfd, "sub/g", &h, sizeof h);
    EXPECT_OK(N, fd, "sub/g");
    close((int)fd);
    EXPECT_ERR(N, ct_openat2(dfd, "inl", &h, sizeof h), ELOOP, "final symlink");
    EXPECT_ERR(N, ct_openat2(dfd, "abs/passwd", &h, sizeof h), ELOOP, "intermediate symlink");
    h.flags = O_PATH | O_NOFOLLOW;
    fd = ct_openat2(dfd, "inl", &h, sizeof h);
    EXPECT_OK(N, fd, "O_PATH|O_NOFOLLOW on the link");
    close((int)fd);
    close(dfd);
    pass(N);
}

static void openat2_no_magic(void) {
    const char *N = "openat2_no_magic";
    struct how h = { O_RDONLY, 0, RESOLVE_NO_MAGICLINKS };
    EXPECT_ERR(N, ct_openat2(AT_FDCWD, "/proc/self/exe", &h, sizeof h), ELOOP, "/proc/self/exe");
    h.resolve = 0;
    long fd = ct_openat2(AT_FDCWD, "/proc/self/exe", &h, sizeof h);
    EXPECT_OK(N, fd, "/proc/self/exe without the flag");
    close((int)fd);
    pass(N);
}

/* One round of openat2_no_xdev in the caller's mount namespace: 0, or what went wrong. */
static const char *no_xdev_round(const char *dir) {
    struct how h = { O_PATH | O_CLOEXEC, 0, RESOLVE_NO_XDEV };
    char bind[600];
    const char *bad = NULL;
    snprintf(bind, sizeof bind, "%s/b", dir);
    int d = open(dir, O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (d < 0) return "open the directory";
    if (ct_openat2(d, "b", &h, sizeof h) < 0) { close(d); return "EXDEV before the mount"; }
    if (mount(bind, bind, NULL, MS_BIND, NULL) < 0) { close(d); return "bind mount"; }
    int in = open(bind, O_PATH | O_DIRECTORY | O_CLOEXEC);
    long r;
    if (in < 0) bad = "open the mount";
    else if ((r = ct_openat2(d, "b", &h, sizeof h)) != -1 || errno != EXDEV) bad = "into the mount is not EXDEV";
    else if ((r = ct_openat2(d, "b/f", &h, sizeof h)) != -1 || errno != EXDEV) bad = "a file of the mount is not EXDEV";
    else if ((r = ct_openat2(in, "..", &h, sizeof h)) != -1 || errno != EXDEV) bad = "out of the mount is not EXDEV";
    else if ((r = ct_openat2(in, "root", &h, sizeof h)) != -1 || errno != EXDEV) bad = "an absolute link out of the mount is not EXDEV";
    else if (ct_openat2(in, "f", &h, sizeof h) < 0) bad = "a file inside the mount";
    else if (fchdir(in) < 0 || ct_openat2(AT_FDCWD, "/", &h, sizeof h) < 0) bad = "an absolute path is not measured from the root";
    if (chdir("/") < 0 && !bad) bad = "chdir";
    if (in >= 0) close(in);
    if (umount2(bind, MNT_DETACH) < 0 && !bad) bad = "umount";
    if (!bad && ct_openat2(d, "b", &h, sizeof h) < 0) bad = "EXDEV after the umount";
    close(d);
    return bad;
}

static void openat2_no_xdev(void) {
    const char *N = "openat2_no_xdev";
    char dir[560], p[600];
    snprintf(dir, sizeof dir, "%s/xdev", work);
    snprintf(p, sizeof p, "%s/b", dir);
    if (mkdir(dir, 0755) < 0 || mkdir(p, 0755) < 0) { fail(N, "mkdir: errno %d", errno); return; }
    snprintf(p, sizeof p, "%s/b/f", dir);
    if (write_file(p, "x") < 0) { fail(N, "write: errno %d", errno); return; }
    snprintf(p, sizeof p, "%s/b/root", dir);
    if (symlink("/", p) < 0) { fail(N, "symlink: errno %d", errno); return; }
    fflush(stdout);
    /* Children: the descriptors and the working directory go with them. */
    for (int own = 0; own < 2; own++) {
        pid_t pid = fork();
        if (pid == 0) {
            const char *bad = NULL;
            if (own && (unshare(CLONE_NEWNS) < 0 || mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) < 0)) bad = "unshare";
            if (!bad) bad = no_xdev_round(dir);
            if (bad) printf("%s: %s namespace: %s (errno %d)\n", N, own ? "own" : "first", bad, errno);
            fflush(stdout);
            _exit(bad ? 1 : 0);
        }
        int st = -1;
        if (pid < 0 || waitpid(pid, &st, 0) < 0 || st != 0) { fail(N, "%s mount namespace: status %#x", own ? "own" : "first", st); return; }
    }
    rm_rf(dir);
    pass(N);
}

/* ── vfork / clone ────────────────────────────────────────────────────── */

static volatile int shared_word;

static void vfork_shared(void) {
    const char *N = "vfork_shared";
    shared_word = 0;
    pid_t pid = vfork();
    if (pid == 0) {
        /* Parent must still be suspended: it would otherwise run ahead. */
        struct timespec ts = { 0, 100 * 1000 * 1000 };
        syscall(SYS_nanosleep, &ts, NULL);
        shared_word = 42;
        _exit(3);
    }
    if (pid < 0) { fail(N, "vfork: errno %d", errno); return; }
    int seen = shared_word; /* first thing after resuming */
    int st;
    if (waitpid(pid, &st, 0) != pid) { fail(N, "waitpid errno %d", errno); return; }
    if (seen != 42) { fail(N, "parent saw %d before the child's exit (not suspended / not shared)", seen); return; }
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 3) { fail(N, "status %#x", st); return; }
    pass(N);
}

static void vfork_exec(void) {
    const char *N = "vfork_exec";
    pid_t pid = vfork();
    if (pid == 0) {
        char *av[] = { (char *)self_path, "--exit", "9", NULL };
        execv(self_path, av);
        _exit(127);
    }
    if (pid < 0) { fail(N, "vfork: errno %d", errno); return; }
    int st;
    if (waitpid(pid, &st, 0) != pid) { fail(N, "waitpid errno %d", errno); return; }
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 9) { fail(N, "status %#x", st); return; }
    pass(N);
}

static void clone_vfork_novm(void) {
    const char *N = "clone_vfork_novm";
    int p[2];
    if (pipe2(p, O_NONBLOCK) < 0) { fail(N, "pipe"); return; }
#if defined(__x86_64__)
    long pid = syscall(SYS_clone, CLONE_VFORK | SIGCHLD, 0, NULL, NULL, 0);
#else
    long pid = syscall(SYS_clone, CLONE_VFORK | SIGCHLD, 0, NULL, 0, NULL);
#endif
    if (pid == 0) {
        struct timespec ts = { 0, 100 * 1000 * 1000 };
        syscall(SYS_nanosleep, &ts, NULL);
        (void)!write(p[1], "x", 1);
        syscall(SYS_exit_group, 5);
    }
    if (pid < 0) { fail(N, "clone: errno %d", errno); return; }
    char c;
    ssize_t r = read(p[0], &c, 1); /* nonblocking: data only if we waited */
    int st;
    waitpid((pid_t)pid, &st, 0);
    close(p[0]); close(p[1]);
    if (r != 1) { fail(N, "parent resumed before the child exited"); return; }
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 5) { fail(N, "status %#x", st); return; }
    pass(N);
}

static void clone3_errors(void) {
    const char *N = "clone3_errors";
    struct { struct cargs a; uint64_t ext[4]; } big;
    memset(&big, 0, sizeof big);
    big.a.exit_signal = SIGCHLD;
    EXPECT_ERR(N, clone3(&big.a, 56), EINVAL, "size 56");
    EXPECT_ERR(N, clone3(&big.a, 8192), E2BIG, "size 8192");
    big.ext[3] = 7;
    EXPECT_ERR(N, clone3(&big.a, sizeof big), E2BIG, "nonzero tail");
    big.ext[3] = 0;
    big.a.flags = SIGCHLD; /* CSIGNAL bits belong in exit_signal */
    EXPECT_ERR(N, clone3(&big.a, sizeof big.a), EINVAL, "CSIGNAL in flags");
    big.a.flags = 0;
    big.a.stack = 0x1000; big.a.stack_size = 0;
    EXPECT_ERR(N, clone3(&big.a, sizeof big.a), EINVAL, "stack without size");
    big.a.stack = 0; big.a.stack_size = 4096;
    EXPECT_ERR(N, clone3(&big.a, sizeof big.a), EINVAL, "size without stack");
    big.a.stack_size = 0;
    big.a.flags = CLONE_THREAD | CLONE_SIGHAND | CLONE_VM; /* + exit_signal */
    EXPECT_ERR(N, clone3(&big.a, sizeof big.a), EINVAL, "CLONE_THREAD with exit_signal");
    big.a.flags = 0;
    big.a.exit_signal = 65;
    EXPECT_ERR(N, clone3(&big.a, sizeof big.a), EINVAL, "exit_signal 65");
    big.a.exit_signal = SIGCHLD;
    pid_t tid = 0;
    big.a.set_tid = (uintptr_t)&tid; big.a.set_tid_size = 1;
    tid = 12345;
    long r = clone3(&big.a, sizeof big.a);
    if (r == 0) syscall(SYS_exit_group, 0);
    if (r > 0) waitpid((pid_t)r, NULL, 0);
    /* Linux needs CAP_SYS_ADMIN in the pid namespace and a free pid; any
     * error is acceptable, a child is not unless it got that pid. */
    if (r > 0 && r != 12345) { fail(N, "set_tid ignored"); return; }
    if (r < 0 && errno != EINVAL && errno != EPERM && errno != EEXIST) {
        fail(N, "set_tid: errno %d", errno); return;
    }
    pass(N);
}

static void clone3_fork(void) {
    const char *N = "clone3_fork";
    struct cargs a;
    memset(&a, 0, sizeof a);
    int pidfd = -1;
    pid_t ptid = 0;
    a.flags = CLONE_PIDFD | CLONE_PARENT_SETTID;
    a.pidfd = (uintptr_t)&pidfd;
    a.parent_tid = (uintptr_t)&ptid;
    a.exit_signal = SIGCHLD;
    long pid = clone3(&a, 64); /* VER0 size */
    if (pid == 0) {
        /* The child must not hold the pidfd. */
        int has = fcntl(pidfd, F_GETFD) != -1;
        syscall(SYS_exit_group, has ? 99 : 7);
    }
    if (pid < 0) { fail(N, "clone3: errno %d", errno); return; }
    if (ptid != pid) { fail(N, "parent_tid %d != %ld", ptid, pid); return; }
    if (pidfd < 0) { fail(N, "no pidfd"); return; }
    struct pollfd pf = { pidfd, POLLIN, 0 };
    int pr = poll(&pf, 1, 5000);
    int st;
    if (waitpid((pid_t)pid, &st, 0) != pid) { fail(N, "waitpid errno %d", errno); return; }
    close(pidfd);
    if (pr != 1) { fail(N, "pidfd not readable on exit"); return; }
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 7) { fail(N, "status %#x (99 = child held the pidfd)", st); return; }
    pass(N);
}

/* CLONE_CLEAR_SIGHAND: handlers are gone in the child, what is ignored stays ignored; the parent keeps its own */
static void c3_handler(int s) { (void)s; }
static void clone3_clear_sighand(void) {
    const char *N = "clone3_clear_sighand";
    struct cargs a;
    memset(&a, 0, sizeof a);
    a.flags = 0x100000000ULL; a.exit_signal = SIGCHLD;
    struct sigaction sa, old1, old2, now;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = c3_handler;
    sigaction(SIGUSR1, &sa, &old1);
    sa.sa_handler = SIG_IGN;
    sigaction(SIGUSR2, &sa, &old2);
    long pid = clone3(&a, sizeof a);
    if (pid == 0) {
        struct sigaction h, i;
        sigaction(SIGUSR1, NULL, &h);
        sigaction(SIGUSR2, NULL, &i);
        syscall(SYS_exit_group, h.sa_handler != SIG_DFL ? 1 : i.sa_handler != SIG_IGN ? 2 : 0);
    }
    int e = errno, st = -1;
    if (pid > 0) waitpid((pid_t)pid, &st, 0);
    sigaction(SIGUSR1, NULL, &now);
    sigaction(SIGUSR1, &old1, NULL);
    sigaction(SIGUSR2, &old2, NULL);
    if (pid < 0) { fail(N, "clone3: errno %d", e); return; }
    if (st != 0) { fail(N, "status %#x", st); return; }
    if (now.sa_handler != c3_handler) { fail(N, "the parent lost its handler"); return; }
    a.flags |= CLONE_SIGHAND | CLONE_VM;
    EXPECT_ERR(N, clone3(&a, sizeof a), EINVAL, "with CLONE_SIGHAND");
    pass(N);
}

/* clone3 whose child touches no stack at all: in raw assembly it stores 77
 * to *word and its stack pointer to *sp, then exit_group(0)s. A CLONE_VM
 * child must not return through C frames the suspended parent still owns. */
static long clone3_store_exit(struct cargs *a, size_t sz, volatile int *word, volatile uintptr_t *sp) {
#if defined(__x86_64__)
    long ret;
    register volatile int *r12 __asm__("r12") = word;
    register volatile uintptr_t *r13 __asm__("r13") = sp;
    __asm__ volatile(
        "mov $435, %%eax\n\t"
        "syscall\n\t"
        "test %%rax, %%rax\n\t"
        "jnz 1f\n\t"
        "movl $77, (%%r12)\n\t"
        "mov %%rsp, (%%r13)\n\t"
        "mov $231, %%eax\n\t"
        "xor %%edi, %%edi\n\t"
        "syscall\n\t"
        "1:\n\t"
        : "=a"(ret) : "D"(a), "S"(sz), "r"(r12), "r"(r13) : "rcx", "r11", "memory");
    return ret < 0 && ret > -4096 ? (errno = (int)-ret, -1) : ret;
#else
    register long x0 __asm__("x0") = (long)a;
    register long x1 __asm__("x1") = (long)sz;
    register volatile int *x9 __asm__("x9") = word;
    register volatile uintptr_t *x11 __asm__("x11") = sp;
    __asm__ volatile(
        "mov x8, #435\n\t"
        "svc #0\n\t"
        "cbnz x0, 1f\n\t"
        "mov w10, #77\n\t"
        "str w10, [x9]\n\t"
        "mov x10, sp\n\t"
        "str x10, [x11]\n\t"
        "mov x8, #94\n\t"
        "mov x0, #0\n\t"
        "svc #0\n\t"
        "1:\n\t"
        : "+r"(x0) : "r"(x1), "r"(x9), "r"(x11) : "x8", "x10", "memory");
    return x0 < 0 && x0 > -4096 ? (errno = (int)-x0, -1) : x0;
#endif
}

static void clone3_vfork(void) {
    const char *N = "clone3_vfork";
    struct cargs a;
    static volatile uintptr_t child_sp;
    static char stk[16384] __attribute__((aligned(16)));
    for (int with_stack = 0; with_stack < 2; with_stack++) {
        memset(&a, 0, sizeof a);
        a.flags = CLONE_VM | CLONE_VFORK;
        a.exit_signal = SIGCHLD;
        if (with_stack) { a.stack = (uintptr_t)stk; a.stack_size = sizeof stk; }
        shared_word = 0;
        child_sp = 0;
        long pid = clone3_store_exit(&a, sizeof a, &shared_word, &child_sp);
        if (pid < 0) { fail(N, "clone3 (stack %d): errno %d", with_stack, errno); return; }
        int seen = shared_word; /* the child has exited: we were suspended */
        int st;
        if (waitpid((pid_t)pid, &st, 0) != pid) { fail(N, "waitpid errno %d", errno); return; }
        if (seen != 77) { fail(N, "stack %d: parent saw %d", with_stack, seen); return; }
        if (with_stack && (child_sp <= (uintptr_t)stk || child_sp > (uintptr_t)stk + sizeof stk)) {
            fail(N, "child sp %#lx outside the given stack", (unsigned long)child_sp); return;
        }
    }
    pass(N);
}

static void clone_pidfd_emfile(void) {
    const char *N = "clone_pidfd_emfile";
    while (waitpid(-1, NULL, WNOHANG) > 0) {} /* reap anything earlier left */
    struct rlimit old, lim;
    getrlimit(RLIMIT_NOFILE, &old);
    lim = old;
    lim.rlim_cur = 64;
    if (setrlimit(RLIMIT_NOFILE, &lim) < 0) { skip(N, "setrlimit"); return; }
    int fds[128], n = 0;
    while (n < 128) {
        int fd = dup(0);
        if (fd < 0) break;
        fds[n++] = fd;
    }
    int full = errno == EMFILE;
    int pidfd = -1;
#if defined(__x86_64__)
    long pid = syscall(SYS_clone, CLONE_PIDFD | SIGCHLD, 0, &pidfd, NULL, 0);
#else
    long pid = syscall(SYS_clone, CLONE_PIDFD | SIGCHLD, 0, &pidfd, 0, NULL);
#endif
    int e = errno;
    if (pid == 0) syscall(SYS_exit_group, 0);
    for (int i = 0; i < n; i++) close(fds[i]);
    setrlimit(RLIMIT_NOFILE, &old);
    if (!full) { skip(N, "could not fill the fd table"); if (pid > 0) waitpid((pid_t)pid, NULL, 0); return; }
    if (pid > 0) { waitpid((pid_t)pid, NULL, 0); fail(N, "clone succeeded with a full table (pidfd %d)", pidfd); return; }
    if (e != EMFILE) { fail(N, "errno %d, want EMFILE", e); return; }
    /* No child may have been created. */
    pid_t w = waitpid(-1, NULL, WNOHANG);
    if (w != -1 || errno != ECHILD) { fail(N, "a child was left behind (waitpid %d errno %d)", (int)w, errno); return; }
    pass(N);
}

/* ── long paths ───────────────────────────────────────────────────────── */

/* Build `base` + n components of 50 bytes; returns the path's length. */
static size_t deep_path(char *out, size_t cap, const char *base, int n, int do_mkdir) {
    size_t l = (size_t)snprintf(out, cap, "%s", base);
    for (int i = 0; i < n; i++) {
        l += (size_t)snprintf(out + l, cap - l, "/d%02d_%046d", i, 0);
        if (do_mkdir && mkdir(out, 0755) < 0 && errno != EEXIST) return 0;
    }
    return l;
}

/* The long-path checks below `base` (the caller's view). */
static int long_path_checks(const char *N, const char *base, const char *expect_prefix) {
    static char p[4200], q[4400], buf[4400];
    size_t l = deep_path(p, sizeof p, base, 20, 1); /* ~1020+ bytes */
    if (l == 0) { fail(N, "mkdir chain: errno %d", errno); return -1; }
    if (l <= 255) { fail(N, "path too short"); return -1; }
    snprintf(q, sizeof q, "%s/file", p);
    int fd = open(q, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) { fail(N, "create %zu-byte path: errno %d", strlen(q), errno); return -1; }
    if (write(fd, "L", 1) != 1) { fail(N, "write"); close(fd); return -1; }
    struct stat st;
    if (stat(q, &st) < 0 || st.st_size != 1) { fail(N, "stat: errno %d", errno); close(fd); return -1; }
    /* /proc/self/fd/N names the file by its full path. */
    char link[64];
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t r = readlink(link, buf, sizeof buf - 1);
    if (r < 0) { fail(N, "readlink %s: errno %d", link, errno); close(fd); return -1; }
    buf[r] = 0;
    snprintf(p + l, sizeof p - l, "%s", ""); /* p unchanged */
    char want[4400];
    snprintf(want, sizeof want, "%s%s", expect_prefix, q + strlen(base));
    if (strcmp(buf, want)) { fail(N, "fd link %.60s... (%zd bytes) != %zu-byte want", buf, r, strlen(want)); close(fd); return -1; }
    close(fd);
    /* chdir + getcwd + relative open. */
    if (chdir(p) < 0) { fail(N, "chdir: errno %d", errno); return -1; }
    if (!getcwd(buf, sizeof buf)) { fail(N, "getcwd: errno %d", errno); return -1; }
    snprintf(want, sizeof want, "%s%s", expect_prefix, p + strlen(base));
    if (strcmp(buf, want)) { fail(N, "getcwd %zu bytes != %zu-byte want", strlen(buf), strlen(want)); return -1; }
    if (getcwd(buf, 100) != NULL || errno != ERANGE) { fail(N, "small getcwd: errno %d", errno); return -1; }
    fd = open("file", O_RDONLY);
    if (fd < 0) { fail(N, "relative open: errno %d", errno); return -1; }
    close(fd);
    /* openat relative to a deep directory fd. */
    int dfd = open(".", O_RDONLY | O_DIRECTORY);
    if (dfd < 0) { fail(N, "open .: errno %d", errno); return -1; }
    if (chdir("/") < 0) { fail(N, "chdir /"); return -1; }
    fd = openat(dfd, "file", O_RDONLY);
    if (fd < 0) { fail(N, "openat(deep dirfd): errno %d", errno); close(dfd); return -1; }
    close(fd);
    if (fchdir(dfd) < 0 || !getcwd(buf, sizeof buf) || strcmp(buf, want)) {
        fail(N, "fchdir/getcwd: errno %d", errno); close(dfd); return -1;
    }
    close(dfd);
    if (chdir("/") < 0) return -1;
    /* Limits: a component of 256 bytes, and a path of PATH_MAX bytes. */
    char name[300];
    memset(name, 'n', 256); name[256] = 0;
    snprintf(q, sizeof q, "%s/%s", base, name);
    if (open(q, O_RDONLY) != -1 || errno != ENAMETOOLONG) { fail(N, "256-byte component: errno %d", errno); return -1; }
    char *huge = malloc(PATH_MAX + 16);
    memset(huge, 'a', PATH_MAX + 15);
    huge[0] = '/';
    for (int i = 100; i < PATH_MAX + 15; i += 100) huge[i] = '/';
    huge[PATH_MAX] = 0;          /* strlen == PATH_MAX: too long */
    if (open(huge, O_RDONLY) != -1 || errno != ENAMETOOLONG) { fail(N, "PATH_MAX path: errno %d", errno); free(huge); return -1; }
    free(huge);
    return 0;
}

static void long_path(void) {
    const char *N = "long_path";
    char base[700];
    snprintf(base, sizeof base, "%s/long", work);
    rm_rf(base);
    if (mkdir(base, 0755) < 0) { fail(N, "mkdir base: errno %d", errno); return; }
    if (long_path_checks(N, base, base) == 0) pass(N);
}

static void long_path_chroot(void) {
    const char *N = "long_path_chroot";
    if (geteuid() != 0) { skip(N, "not root"); return; }
    static char jail[4200];
    char base[700];
    snprintf(base, sizeof base, "%s/ljail", work);
    rm_rf(base);
    if (mkdir(base, 0755) < 0) { fail(N, "mkdir: errno %d", errno); return; }
    size_t l = deep_path(jail, sizeof jail, base, 6, 1); /* root itself > 255 bytes */
    if (l <= 255) { fail(N, "jail path %zu bytes", l); return; }
    static char sub[4300];
    snprintf(sub, sizeof sub, "%s/in", jail);
    mkdir(sub, 0755);
    /* /proc/self/fd inside the jail needs a /proc there, as on Linux. */
    static char jproc[4300];
    snprintf(jproc, sizeof jproc, "%s/proc", jail);
    mkdir(jproc, 0755);
    if (mount("proc", jproc, "proc", 0, NULL) < 0) { fail(N, "mount proc: errno %d", errno); return; }
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        if (chroot(jail) < 0 || chdir("/") < 0) { printf("%s: FAIL chroot errno %d\n", N, errno); _exit(1); }
        int f = nfail;
        if (long_path_checks(N, "/in", "/in") < 0 || nfail != f) _exit(1);
        _exit(0);
    }
    int st;
    waitpid(pid, &st, 0);
    umount(jproc);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("%s: FAIL (child)\n", N); return; }
    pass(N);
}

/* ── chroot + /proc, /dev, bind ───────────────────────────────────────── */

static int copy_file(const char *from, const char *to) {
    int in = open(from, O_RDONLY);
    if (in < 0) return -1;
    int out = open(to, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    if (out < 0) { close(in); return -1; }
    char buf[65536];
    ssize_t n;
    while ((n = read(in, buf, sizeof buf)) > 0) {
        if (write(out, buf, (size_t)n) != n) { n = -1; break; }
    }
    close(in); close(out);
    return n < 0 ? -1 : 0;
}

/* Runs inside the jail (exec'd as /bin/ct --in-jail). */
static int in_jail(void) {
    int bad = 0;
#define CHK(c, ...) do { if (!(c)) { printf("  in-jail: "); printf(__VA_ARGS__); printf("\n"); bad++; } } while (0)
    char buf[4200];
    ssize_t r = readlink("/proc/self/exe", buf, sizeof buf - 1);
    CHK(r > 0 && (buf[r] = 0, !strcmp(buf, "/bin/ct")), "/proc/self/exe = %s (errno %d)", r > 0 ? buf : "-", errno);
    CHK(chdir("/sub") == 0, "chdir /sub errno %d", errno);
    r = readlink("/proc/self/cwd", buf, sizeof buf - 1);
    CHK(r > 0 && (buf[r] = 0, !strcmp(buf, "/sub")), "/proc/self/cwd = %s (errno %d)", r > 0 ? buf : "-", errno);
    r = readlink("/proc/self/root", buf, sizeof buf - 1);
    CHK(r > 0 && (buf[r] = 0, !strcmp(buf, "/")), "/proc/self/root = %s (errno %d)", r > 0 ? buf : "-", errno);
    int fd = open("/sub/file", O_RDONLY);
    CHK(fd >= 0, "open /sub/file errno %d", errno);
    if (fd >= 0) {
        char l[64];
        snprintf(l, sizeof l, "/proc/self/fd/%d", fd);
        r = readlink(l, buf, sizeof buf - 1);
        CHK(r > 0 && (buf[r] = 0, !strcmp(buf, "/sub/file")), "%s = %s (errno %d)", l, r > 0 ? buf : "-", errno);
        /* the magic link opens the same file */
        int fd2 = open(l, O_RDONLY);
        CHK(fd2 >= 0, "open %s errno %d", l, errno);
        if (fd2 >= 0) close(fd2);
        close(fd);
    }
    fd = open("/proc/self/status", O_RDONLY);
    CHK(fd >= 0, "open /proc/self/status errno %d", errno);
    if (fd >= 0) {
        r = read(fd, buf, sizeof buf - 1);
        CHK(r > 0 && (buf[r] = 0, strstr(buf, "Pid:") != NULL), "status content");
        close(fd);
    }
    fd = open("/proc/self/root/sub/file", O_RDONLY);
    CHK(fd >= 0, "open /proc/self/root/sub/file errno %d", errno);
    if (fd >= 0) close(fd);
    /* /dev from inside the jail. */
    CHK(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0, "mount devtmpfs /dev errno %d", errno);
    fd = open("/dev/null", O_WRONLY);
    CHK(fd >= 0 && write(fd, "x", 1) == 1, "/dev/null errno %d", errno);
    if (fd >= 0) close(fd);
    fd = open("/proc/mounts", O_RDONLY);
    CHK(fd >= 0, "open /proc/mounts errno %d", errno);
    if (fd >= 0) {
        r = read(fd, buf, sizeof buf - 1);
        if (r < 0) r = 0;
        buf[r] = 0;
        CHK(strstr(buf, " /proc proc ") != NULL, "/proc/mounts lacks /proc:\n%s", buf);
        CHK(strstr(buf, " /dev devtmpfs ") != NULL, "/proc/mounts lacks /dev");
        close(fd);
    }
    /* The bind mount set up from outside. */
    fd = open("/mnt/hostfile", O_RDONLY);
    CHK(fd >= 0 && read1(fd) == 'h', "/mnt/hostfile (bind) errno %d", errno);
    if (fd >= 0) close(fd);
    CHK(umount("/dev") == 0, "umount /dev errno %d", errno);
    CHK(open("/dev/null", O_RDONLY) < 0, "/dev/null still there after umount");
    CHK(umount("/proc") == 0, "umount /proc errno %d", errno);
    CHK(readlink("/proc/self/exe", buf, sizeof buf) < 0 && errno == ENOENT, "/proc/self/exe after umount");
    return bad;
}

/* Names with a trailing slash or a `..` after a name are walked one by one: the root must not get into the result twice. */
static int in_jail_names(void) {
    int bad = 0;
    struct stat a, b;
    CHK(stat("/sub/file", &a) == 0, "stat /sub/file errno %d", errno);
    const char *same[] = { "/sub/../sub/file", "/bin/../sub/./file", "/../sub/../sub/file" };
    for (int i = 0; i < 3; i++) CHK(stat(same[i], &b) == 0 && a.st_ino == b.st_ino && a.st_dev == b.st_dev, "stat %s errno %d", same[i], errno);
    CHK(stat("/sub/", &b) == 0 && S_ISDIR(b.st_mode), "stat /sub/ errno %d", errno);
    CHK(stat("/sub/file/", &b) < 0 && errno == ENOTDIR, "stat /sub/file/ errno %d", errno);
    CHK(stat("/none/../sub", &b) < 0 && errno == ENOENT, "stat /none/../sub errno %d", errno);
    CHK(mkdir("/made/", 0755) == 0 && stat("/made", &b) == 0 && S_ISDIR(b.st_mode), "mkdir /made/ errno %d", errno);
    CHK(rmdir("/made/") == 0, "rmdir /made/ errno %d", errno);
    int root = open("/", O_RDONLY | O_DIRECTORY), sub = open("/sub", O_RDONLY | O_DIRECTORY);
    CHK(fstatat(root, "sub/", &b, 0) == 0 && S_ISDIR(b.st_mode), "fstatat(/, sub/) errno %d", errno);
    CHK(fstatat(root, "bin/../sub/file", &b, 0) == 0 && a.st_ino == b.st_ino, "fstatat(/, bin/../sub/file) errno %d", errno);
    CHK(fstatat(sub, "../sub/file", &b, 0) == 0 && a.st_ino == b.st_ino, "fstatat(/sub, ../sub/file) errno %d", errno);
    /* `..` takes the right to search the directory it is looked for in, by its place below the root. */
    CHK(chmod("/sub", 0700) == 0, "chmod /sub errno %d", errno);
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        if (syscall(SYS_setresuid, 1000, 1000, 1000)) _exit(2);
        _exit(fstatat(sub, "../bin", &b, 0) < 0 && errno == EACCES ? 0 : 1);
    }
    int st = -1;
    CHK(pid > 0 && waitpid(pid, &st, 0) == pid && st == 0, "fstatat(/sub, ../bin) without the right to search /sub: status %#x", st);
    chmod("/sub", 0755);
    close(sub); close(root);
    return bad;
}

static void chroot_cases(void) {
    const char *names[] = { "chroot_proc", "chroot_dev_inside", "chroot_bind", "chroot_umount" };
    if (geteuid() != 0) { skip("chroot_names", "not root"); for (int i = 0; i < 4; i++) skip(names[i], "not root"); return; }
    char j[700], p[800], host[700];
    snprintf(j, sizeof j, "%s/jail", work);
    snprintf(host, sizeof host, "%s/hostdir", work);
    rm_rf(j); rm_rf(host);
    const char *dirs[] = { "", "/proc", "/dev", "/sys", "/bin", "/sub", "/mnt" };
    for (int i = 0; i < 7; i++) {
        snprintf(p, sizeof p, "%s%s", j, dirs[i]);
        if (mkdir(p, 0755) < 0) { fail(names[0], "mkdir %s: errno %d", p, errno); return; }
    }
    snprintf(p, sizeof p, "%s/sub/file", j);
    write_file(p, "s");
    mkdir(host, 0755);
    snprintf(p, sizeof p, "%s/hostfile", host);
    write_file(p, "h");
    snprintf(p, sizeof p, "%s/bin/ct", j);
    if (copy_file("/proc/self/exe", p) < 0) { fail(names[0], "copy binary: errno %d", errno); return; }
    snprintf(p, sizeof p, "%s/proc", j);
    if (mount("proc", p, "proc", 0, NULL) < 0) { fail(names[0], "mount proc on %s: errno %d", p, errno); return; }
    char mnt[800];
    snprintf(mnt, sizeof mnt, "%s/mnt", j);
    if (mount(host, mnt, NULL, MS_BIND, NULL) < 0) { fail(names[2], "bind mount: errno %d", errno); umount(p); return; }
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        if (chroot(j) < 0 || chdir("/") < 0) _exit(100);
        char *av[] = { "/bin/ct", "--in-jail", NULL };
        execv("/bin/ct", av);
        _exit(101);
    }
    int st;
    waitpid(pid, &st, 0);
    pid = fork();
    if (pid == 0) _exit(chroot(j) < 0 || chdir("/") < 0 ? 100 : in_jail_names());
    int names_st = -1;
    if (pid > 0) waitpid(pid, &names_st, 0);
    if (names_st == 0) pass("chroot_names"); else fail("chroot_names", "status %#x (checks above)", names_st);
    /* Whatever happened inside, leave no alias mounts behind. */
    umount(mnt);
    umount(p);
    snprintf(p, sizeof p, "%s/dev", j);
    umount(p);
    if (!WIFEXITED(st) || WEXITSTATUS(st) >= 100) {
        for (int i = 0; i < 4; i++) fail(names[i], "jail child status %#x", st);
        return;
    }
    if (WEXITSTATUS(st) != 0) {
        for (int i = 0; i < 4; i++) fail(names[i], "%d in-jail checks failed (above)", WEXITSTATUS(st));
        return;
    }
    for (int i = 0; i < 4; i++) pass(names[i]);
}

/* ── AF_UNIX pathnames in a chroot ────────────────────────────────────────
 * sun_path used to be taken as a host-absolute path: a chrooted tmux bound
 * /tmp/tmux-0/default in the host's /tmp (ENOENT there), and a relative name
 * never resolved against the cwd. Inside the jail (its /tmp a bind mount of a
 * host directory) bind "/tmp/abs" and, from cwd /tmp, "rel"; outside, both must
 * be sockets in the host directory that a host connect() reaches. */
static int in_jail_unix(int ready_fd) {
    int a = socket(AF_UNIX, SOCK_STREAM, 0), b = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un sa = { .sun_family = AF_UNIX };
    strcpy(sa.sun_path, "/tmp/abs");
    if (a < 0 || b < 0 || bind(a, (struct sockaddr *)&sa, sizeof sa) || listen(a, 4)) return 10;
    if (chdir("/tmp")) return 11;
    strcpy(sa.sun_path, "rel");
    if (bind(b, (struct sockaddr *)&sa, sizeof sa) || listen(b, 4)) return 12;
    /* Inside, both names reach their listeners too. */
    int c = socket(AF_UNIX, SOCK_STREAM, 0);
    strcpy(sa.sun_path, "/tmp/rel");
    if (c < 0 || connect(c, (struct sockaddr *)&sa, sizeof sa)) return 13;
    /* c stays open until it is accepted: LeandrOS drops a pending connection
     * whose connector closed before accept (Linux still hands it out). */
    socklen_t sl = sizeof sa;
    memset(&sa, 0, sizeof sa);
    /* getsockname reports the address as bound, not the host path. */
    if (getsockname(a, (struct sockaddr *)&sa, &sl) || strcmp(sa.sun_path, "/tmp/abs")) return 14;
    if (write(ready_fd, "r", 1) != 1) return 15;
    struct pollfd p[2] = { { a, POLLIN, 0 }, { b, POLLIN, 0 } };
    /* Stay up until the HOST's connection on each listener is accepted: abs
     * gets one (the host's), rel two (c above, then the host's). Counting a
     * listener done at its first accept let the child exit as soon as the
     * host's abs connect arrived (rel had already accepted c), so the host's
     * connect to rel raced a closing listener and lost with ECONNREFUSED
     * whenever the host was slower than the child (2026-10-15). */
    const int want[2] = { 1, 2 };
    int n[2] = { 0, 0 };
    long long end = 10000;
    while ((n[0] < want[0] || n[1] < want[1]) && end > 0) {
        if (poll(p, 2, 100) < 0 && errno != EINTR) return 16;
        for (int i = 0; i < 2; i++)
            if (p[i].revents & POLLIN) { int x = accept(p[i].fd, NULL, NULL); if (x >= 0) { close(x); n[i]++; } }
        end -= 100;
    }
    close(c);
    /* 20 + the listeners that missed a connection (bit 0 abs, bit 1 rel) */
    int miss = (n[0] < want[0]) | (n[1] < want[1]) << 1;
    return miss ? 20 + miss : 0;
}

static void chroot_unix(void) {
    const char *N = "chroot_unix_socket";
    if (geteuid() != 0) { skip(N, "not root"); return; }
    char j[700], p[800], host[700], hp[800];
    snprintf(j, sizeof j, "%s/ujail", work);
    /* The host side lives on /tmp: LeandrOS binds sockets on tmpfs only. */
    snprintf(host, sizeof host, "/tmp/chroottest-sock.%d", (int)getpid());
    rm_rf(j); rm_rf(host);
    const char *dirs[] = { "", "/tmp", "/bin" };
    for (int i = 0; i < 3; i++) {
        snprintf(p, sizeof p, "%s%s", j, dirs[i]);
        if (mkdir(p, 0755) < 0) { fail(N, "mkdir %s: errno %d", p, errno); return; }
    }
    if (mkdir(host, 0755) < 0) { fail(N, "mkdir %s: errno %d", host, errno); return; }
    snprintf(p, sizeof p, "%s/bin/ct", j);
    if (copy_file("/proc/self/exe", p) < 0) { fail(N, "copy binary: errno %d", errno); return; }
    char jt[800];
    snprintf(jt, sizeof jt, "%s/tmp", j);
    if (mount(host, jt, NULL, MS_BIND, NULL) < 0) { fail(N, "bind mount: errno %d", errno); rm_rf(host); return; }
    int pp[2];
    if (pipe(pp)) { fail(N, "pipe"); umount(jt); return; }
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        close(pp[0]);
        if (chroot(j) < 0 || chdir("/") < 0) _exit(100);
        char fdarg[16];
        snprintf(fdarg, sizeof fdarg, "%d", pp[1]);
        char *av[] = { "/bin/ct", "--in-jail-unix", fdarg, NULL };
        execv("/bin/ct", av);
        _exit(101);
    }
    close(pp[1]);
    const char *why = NULL;
    char c;
    int hs[2] = { -1, -1 };
    int err = 0; /* errno of the failing call: the cleanup below clobbers errno */
    struct pollfd rp = { pp[0], POLLIN, 0 };
    if (poll(&rp, 1, 10000) != 1 || read(pp[0], &c, 1) != 1) why = "jail child never became ready";
    for (int i = 0; !why && i < 2; i++) {
        snprintf(hp, sizeof hp, "%s/%s", host, i ? "rel" : "abs");
        struct stat st;
        if (stat(hp, &st) || !S_ISSOCK(st.st_mode)) { err = errno; why = i ? "no socket at host/rel" : "no socket at host/abs"; break; }
        struct sockaddr_un sa = { .sun_family = AF_UNIX };
        snprintf(sa.sun_path, sizeof sa.sun_path, "%s", hp);
        /* Kept open until the jail child has accepted (see in_jail_unix). */
        /* A host slower than the jail child must still be served: pause
         * before the second connect, which turns the old early-exit race
         * (see in_jail_unix) into a deterministic failure. */
        if (i) usleep(20000);
        hs[i] = socket(AF_UNIX, SOCK_STREAM, 0);
        if (hs[i] < 0) { err = errno; why = "host socket() failed"; }
        else if (connect(hs[i], (struct sockaddr *)&sa, sizeof sa)) {
            err = errno;
            why = i ? "host connect to the jail's socket host/rel failed" : "host connect to the jail's socket host/abs failed";
        }
    }
    if (why) kill(pid, SIGKILL);
    int st;
    waitpid(pid, &st, 0);
    for (int i = 0; i < 2; i++) if (hs[i] >= 0) close(hs[i]);
    close(pp[0]);
    umount(jt);
    rm_rf(host);
    if (!why && (!WIFEXITED(st) || WEXITSTATUS(st) != 0)) {
        printf("%s: FAIL jail child status %#x\n", N, st); nfail++; fflush(stdout); return;
    }
    if (why) fail(N, "%s (errno %d, jail child status %#x)", why, err, st);
    else pass(N);
}

/* ── Walking through /proc/self/fd/N/ ─────────────────────────────────────
 * The Claude Code CLI writes every file the way it pins a directory against
 * a swapped-in symlink: it opens the parent O_PATH|O_DIRECTORY, readlinks
 * /proc/self/fd/N to check where it landed, mkdirs missing components as
 * "/proc/self/fd/N/<name>", reopens each with O_NOFOLLOW, and finally creates
 * "/proc/self/fd/N/<leaf>". On Linux the magic link is followed as the
 * directory, so all of these act inside it. LeandrOS answered ENOENT for
 * everything below /proc/self/fd/N, so the CLI's task output ("task output
 * swap refused (tasks dir moved or linked)") and file writes ("ENOENT ...
 * open") failed. The sequence runs on a disk filesystem, on tmpfs, and in a
 * chroot whose /tmp is a bind mount, as uid 1000 (the CLI's setup). */
static int procfd_seq(const char *D, char *why, size_t wl) {
#define PF(...) do { snprintf(why, wl, __VA_ARGS__); goto out; } while (0)
    char p[1200], q[1200], l[64], buf[1200];
    int k = -1, fd = -1, ro = -1, rc = 1;
    struct stat a, b;
    ssize_t r;
    snprintf(p, sizeof p, "%s/a", D);
    errno = 0;
    if (open(p, O_PATH | O_DIRECTORY | O_CLOEXEC) >= 0 || errno != ENOENT) PF("open %s: errno %d, want ENOENT", p, errno);
    if ((k = open(D, O_PATH | O_DIRECTORY | O_CLOEXEC)) < 0) PF("open O_PATH %s: errno %d", D, errno);
    snprintf(l, sizeof l, "/proc/self/fd/%d", k);
    r = readlink(l, buf, sizeof buf - 1);
    if (r < 0 || (buf[r] = 0, strcmp(buf, D))) PF("readlink %s = %s, want %s (errno %d)", l, r < 0 ? "-" : buf, D, errno);
    snprintf(q, sizeof q, "%s", D);
    const char *comp[] = { "a", "b" };
    for (int i = 0; i < 2; i++) {
        snprintf(p, sizeof p, "/proc/self/fd/%d/%s", k, comp[i]);
        if (mkdir(p, 0700) < 0) PF("mkdir %s: errno %d", p, errno);
        int nk = open(p, O_PATH | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
        if (nk < 0) PF("open O_PATH|O_NOFOLLOW %s: errno %d", p, errno);
        close(k); k = nk;
        size_t ql = strlen(q);
        snprintf(q + ql, sizeof q - ql, "/%s", comp[i]);
        snprintf(l, sizeof l, "/proc/self/fd/%d", k);
        r = readlink(l, buf, sizeof buf - 1);
        if (r < 0 || (buf[r] = 0, strcmp(buf, q))) PF("readlink %s = %s, want %s (errno %d)", l, r < 0 ? "-" : buf, q, errno);
    }
    /* the held directory is the one at its path */
    if (fstat(k, &a) < 0) PF("fstat O_PATH dir: errno %d", errno);
    if (lstat(q, &b) < 0) PF("lstat %s: errno %d", q, errno);
    if (!S_ISDIR(a.st_mode) || a.st_dev != b.st_dev || a.st_ino != b.st_ino || a.st_nlink == 0)
        PF("fstat(held) %lx:%lx vs lstat %lx:%lx", (long)a.st_dev, (long)a.st_ino, (long)b.st_dev, (long)b.st_ino);
    snprintf(p, sizeof p, "/proc/self/fd/%d/f", k);
    errno = 0;
    if (lstat(p, &a) == 0 || errno != ENOENT) PF("lstat %s before create: errno %d, want ENOENT", p, errno);
    if ((fd = open(p, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600)) < 0) PF("create %s: errno %d", p, errno);
    if (write(fd, "hi", 2) != 2) PF("write: errno %d", errno);
    close(fd); fd = -1;
    if (lstat(p, &a) < 0 || !S_ISREG(a.st_mode) || a.st_size != 2) PF("lstat %s after create: errno %d", p, errno);
    snprintf(q + strlen(q), sizeof q - strlen(q), "/f");
    if (lstat(q, &b) < 0 || a.st_ino != b.st_ino || a.st_dev != b.st_dev || b.st_nlink != 1) PF("%s is not the created file (errno %d)", q, errno);
    /* rewrite in place through the magic path */
    if ((fd = open(p, O_WRONLY | O_TRUNC | O_NOFOLLOW | O_CLOEXEC)) < 0 || write(fd, "ok", 2) != 2) PF("rewrite %s: errno %d", p, errno);
    close(fd); fd = -1;
    /* reopen by /proc/<own pid>/fd/N (the CLI reads task output that way) */
    if ((ro = open(q, O_RDONLY | O_NOFOLLOW | O_CLOEXEC)) < 0) PF("open %s: errno %d", q, errno);
    if (fstat(ro, &a) < 0 || a.st_dev != b.st_dev || a.st_ino != b.st_ino)
        PF("fstat(file) %lx:%lx vs lstat %lx:%lx", (long)a.st_dev, (long)a.st_ino, (long)b.st_dev, (long)b.st_ino);
    snprintf(l, sizeof l, "/proc/%d/fd/%d", (int)getpid(), ro);
    if ((fd = open(l, O_RDONLY | O_CLOEXEC)) < 0) PF("open %s: errno %d", l, errno);
    memset(buf, 0, 4);
    if (read(fd, buf, 3) != 2 || memcmp(buf, "ok", 2)) PF("read %s: '%s' errno %d", l, buf, errno);
    close(fd); fd = -1;
    /* below a non-directory fd: ENOTDIR; below a closed fd: ENOENT */
    snprintf(p, sizeof p, "/proc/self/fd/%d/x", ro);
    errno = 0;
    if (open(p, O_RDONLY) >= 0 || errno != ENOTDIR) PF("open %s: errno %d, want ENOTDIR", p, errno);
    errno = 0;
    if (open("/proc/self/fd/999/x", O_RDONLY) >= 0 || errno != ENOENT) PF("open /proc/self/fd/999/x: errno %d, want ENOENT", errno);
    /* chdir to it and below it lands in the directory, not in /proc */
    q[strlen(q) - 2] = 0;
    snprintf(p, sizeof p, "/proc/self/fd/%d", k);
    if (chdir(p) < 0) PF("chdir %s: errno %d", p, errno);
    if (!getcwd(buf, sizeof buf) || strcmp(buf, q)) PF("getcwd after chdir %s = %s, want %s", p, buf, q);
    snprintf(p, sizeof p, "/proc/self/fd/%d/c", k);
    if (mkdir(p, 0700) < 0 || chdir(p) < 0) PF("mkdir+chdir %s: errno %d", p, errno);
    snprintf(q + strlen(q), sizeof q - strlen(q), "/c");
    if (!getcwd(buf, sizeof buf) || strcmp(buf, q)) PF("getcwd after chdir %s = %s, want %s", p, buf, q);
    if (chdir("/") < 0) PF("chdir /");
    if (rmdir(p) < 0) PF("rmdir %s: errno %d", p, errno);
    /* unlink and rmdir through it */
    snprintf(p, sizeof p, "/proc/self/fd/%d/f", k);
    if (unlink(p) < 0) PF("unlink %s: errno %d", p, errno);
    errno = 0;
    if (lstat(p, &a) == 0 || errno != ENOENT) PF("%s still there after unlink", p);
    rc = 0;
out:
    if (k >= 0) close(k);
    if (fd >= 0) close(fd);
    if (ro >= 0) close(ro);
    return rc;
#undef PF
}

static void procfd_case(const char *N, const char *base) {
    char d[700], why[1600] = "";
    snprintf(d, sizeof d, "%s/procfd.%d", base, (int)getpid());
    rm_rf(d);
    if (mkdir(d, 0755) < 0) { fail(N, "mkdir %s: errno %d", d, errno); return; }
    if (procfd_seq(d, why, sizeof why)) fail(N, "%s", why);
    else pass(N);
    rm_rf(d);
}

static void procfd_walk(void) {
    procfd_case("procfd_walk", work);
    procfd_case("procfd_walk_tmpfs", "/tmp");
}

/* The CLI's own setup: chroot, /proc mounted, /tmp a bind mount of the host
 * /tmp-like directory, ids dropped to 1000. */
static void procfd_walk_chroot(void) {
    const char *N = "procfd_walk_chroot";
    if (geteuid() != 0) { skip(N, "not root"); return; }
    char j[700], p[800], host[700], jt[800], jp[800];
    snprintf(j, sizeof j, "%s/pjail", work);
    snprintf(host, sizeof host, "/tmp/chroottest-pfd.%d", (int)getpid());
    rm_rf(j); rm_rf(host);
    const char *dirs[] = { "", "/tmp", "/proc" };
    for (int i = 0; i < 3; i++) {
        snprintf(p, sizeof p, "%s%s", j, dirs[i]);
        if (mkdir(p, 0755) < 0) { fail(N, "mkdir %s: errno %d", p, errno); return; }
    }
    if (mkdir(host, 0755) < 0 || chown(host, 1000, 1000) < 0) { fail(N, "mkdir/chown %s: errno %d", host, errno); return; }
    snprintf(jt, sizeof jt, "%s/tmp", j);
    snprintf(jp, sizeof jp, "%s/proc", j);
    if (mount(host, jt, NULL, MS_BIND, NULL) < 0) { fail(N, "bind mount: errno %d", errno); rm_rf(host); return; }
    if (mount("proc", jp, "proc", 0, NULL) < 0) { fail(N, "mount proc: errno %d", errno); umount(jt); rm_rf(host); return; }
    int pp[2];
    if (pipe(pp)) { fail(N, "pipe"); umount(jp); umount(jt); return; }
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) {
        close(pp[0]);
        char why[1600] = "";
        if (chroot(j) < 0 || chdir("/") < 0) _exit(100);
        if (setresgid(1000, 1000, 1000) < 0 || setresuid(1000, 1000, 1000) < 0) _exit(101);
        int rc = procfd_seq("/tmp", why, sizeof why);
        if (rc && write(pp[1], why, strlen(why)) < 0) _exit(102);
        _exit(rc);
    }
    close(pp[1]);
    char why[1600];
    ssize_t n = read(pp[0], why, sizeof why - 1);
    why[n > 0 ? n : 0] = 0;
    close(pp[0]);
    int st;
    waitpid(pid, &st, 0);
    umount(jp); umount(jt);
    rm_rf(host); rm_rf(j);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) fail(N, "jail child status %#x: %s", st, why);
    else pass(N);
}

/* ── a disk mount made by a process that exits ───────────────────────── */

/* f2fs_mount_child: `mount -r /dev/X DIR` is a process that exits right
 * after mount(2). The mount must outlive it: the volume's IPC port used to
 * belong to the caller and die with it, leaving a mount whose every stat,
 * open and getdents64 failed (reported as ENOMEM). Mounts the root's own
 * f2fs device a second time, so no extra disk is needed: like Linux, a second
 * mount of a mounted device shares the instance, and must have the root's
 * read-only state (the opposite one is EBUSY). */
static void f2fs_mount_child(void) {
    const char *N = "f2fs_mount_child";
    if (geteuid() != 0) { skip(N, "needs root"); return; }
    char dev[256] = "", line[1024];
    unsigned long mflags = 0;
    FILE *f = fopen("/proc/mounts", "r");
    if (!f) { skip(N, "no /proc/mounts"); return; }
    while (fgets(line, sizeof line, f)) {
        char d[256], m[256], t[64], o[256];
        if (sscanf(line, "%255s %255s %63s %255s", d, m, t, o) == 4 && !strcmp(m, "/") && !strcmp(t, "f2fs")) {
            snprintf(dev, sizeof dev, "%s", d);
            mflags = (!strncmp(o, "ro,", 3) || !strcmp(o, "ro")) ? MS_RDONLY : 0;
        }
    }
    fclose(f);
    if (!dev[0] || access(dev, F_OK) < 0) { skip(N, "root is not an f2fs block device"); return; }
    char mnt[600];
    snprintf(mnt, sizeof mnt, "%s/f2fsmnt", work);
    if (mkdir(mnt, 0755) < 0) { fail(N, "mkdir %s: errno %d", mnt, errno); return; }
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) _exit(mount(dev, mnt, "f2fs", mflags, NULL) < 0 ? errno : 0);
    int st;
    waitpid(pid, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        fail(N, "mount %s %s in a child: status %#x", dev, mnt, st);
        rmdir(mnt);
        return;
    }
    /* The mounting process is gone; the volume must still answer. */
    struct stat sb;
    char sub[700];
    int ok = 1;
    if (stat(mnt, &sb) < 0 || !S_ISDIR(sb.st_mode)) { fail(N, "stat %s after the child exited: errno %d", mnt, errno); ok = 0; }
    if (ok) {
        int fd = open(mnt, O_RDONLY | O_DIRECTORY);
        char buf[4096];
        long n = fd >= 0 ? syscall(SYS_getdents64, fd, buf, sizeof buf) : -1;
        if (n <= 0) { fail(N, "getdents64 %s: %ld errno %d", mnt, n, errno); ok = 0; }
        if (fd >= 0) close(fd);
    }
    snprintf(sub, sizeof sub, "%s/bin", mnt);
    if (ok && (stat(sub, &sb) < 0 || !S_ISDIR(sb.st_mode))) { fail(N, "stat %s: errno %d", sub, errno); ok = 0; }
    if (umount(mnt) < 0) { if (ok) fail(N, "umount %s: errno %d", mnt, errno); ok = 0; }
    else rmdir(mnt);
    if (ok) pass(N);
}

/* ── Firefox's chroot helper (StartChrootServer) ────────────────────────────
 * A CLONE_FS helper chroots into /proc/self/fdinfo, chdirs to "/" and exits;
 * the sandboxed parent is left with a root that holds nothing. The kernel
 * joins roots onto paths as text, so a procfs root must not stay a /proc
 * prefix: /proc/self/status would still open. */
static int ff_helper_fn(void *arg) {
    (void)arg;
    if (chroot("/proc/self/fdinfo") != 0) _exit(10 + (errno & 0x3f));
    if (chdir("/") != 0) _exit(9);
    _exit(0);
}

static int ff_sandboxed(int vm, char *why, size_t wl) {
    int pre = open("/etc/passwd", O_RDONLY);
    if (pre < 0) { snprintf(why, wl, "no /etc/passwd to pre-open"); return 1; }
    static char stack[64 * 1024] __attribute__((aligned(16)));
    int fl = CLONE_FS | SIGCHLD | (vm ? CLONE_VM : 0);
    pid_t h = clone(ff_helper_fn, stack + sizeof stack, fl, NULL);
    if (h < 0) { snprintf(why, wl, "clone: %d", errno); return 1; }
    int st = 0;
    if (waitpid(h, &st, 0) != h || !WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        snprintf(why, wl, "helper status 0x%x", st); return 1;
    }
    struct stat sb;
    if (stat("/", &sb) != 0 || !S_ISDIR(sb.st_mode)) { snprintf(why, wl, "stat(/) not a dir"); return 1; }
    int fd = open("/proc/self/status", O_RDONLY);
    if (fd >= 0) { snprintf(why, wl, "LEAK: /proc/self/status opens in the void root"); return 1; }
    if (open("/etc/passwd", O_RDONLY) >= 0) { snprintf(why, wl, "/etc/passwd visible"); return 1; }
    if (open("/proc/self/fdinfo", O_RDONLY) >= 0) { snprintf(why, wl, "/proc/self/fdinfo visible"); return 1; }
    DIR *d = opendir("/");
    if (!d) { snprintf(why, wl, "opendir(/): %d", errno); return 1; }
    struct dirent *de; int n = 0;
    while ((de = readdir(d))) if (strcmp(de->d_name, ".") && strcmp(de->d_name, "..")) n++;
    closedir(d);
    if (n) { snprintf(why, wl, "root not empty (%d entries)", n); return 1; }
    char cwd[64];
    if (chdir("..") != 0 || !getcwd(cwd, sizeof cwd) || strcmp(cwd, "/")) {
        snprintf(why, wl, "'..' escaped or getcwd=%s", getcwd(cwd, sizeof cwd) ? cwd : "?"); return 1;
    }
    char c;
    if (read(pre, &c, 1) != 1) { snprintf(why, wl, "pre-opened fd unreadable"); return 1; }
    return 0;
}

static void ff_chroot_helper(void) {
    const char *names[2] = { "ff_chroot_helper_fs", "ff_chroot_helper_vm" };
    if (geteuid() != 0) { skip("ff_chroot_helper", "needs root"); return; }
    for (int vm = 0; vm < 2; vm++) {
        int p[2];
        if (pipe(p) != 0) { fail(names[vm], "pipe"); continue; }
        pid_t c = fork();
        if (c == 0) {
            char why[160] = "";
            int r = ff_sandboxed(vm, why, sizeof why);
            if (r) { (void)!write(p[1], why, strlen(why)); }
            _exit(r);
        }
        close(p[1]);
        char why[160] = ""; ssize_t k = read(p[0], why, sizeof why - 1); if (k > 0) why[k] = 0;
        close(p[0]);
        int st = 0; waitpid(c, &st, 0);
        if (WIFEXITED(st) && WEXITSTATUS(st) == 0) pass(names[vm]);
        else fail(names[vm], "%s (status 0x%x)", why, st);
    }
}

/* /proc/<pid>/fdinfo: directory of fd numbers, pos/flags/mnt_id per fd. */
static void procfd_info(void) {
    const char *N = "procfd_info";
    char path[96], buf[256];
    char tf[64]; snprintf(tf, sizeof tf, "/tmp/fdinfo.%d", (int)getpid());
    int fd = open(tf, O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) { fail(N, "open"); return; }
    unlink(tf);
    if (write(fd, "abcdef", 6) != 6) { fail(N, "write"); return; }
    if (lseek(fd, 0, SEEK_SET) != 0) { fail(N, "lseek"); return; }
    char c3[3]; if (read(fd, c3, 3) != 3) { fail(N, "read"); return; }
    snprintf(path, sizeof path, "/proc/self/fdinfo/%d", fd);
    int f = open(path, O_RDONLY);
    if (f < 0) { fail(N, "open %s: %d", path, errno); return; }
    ssize_t n = read(f, buf, sizeof buf - 1); close(f);
    if (n <= 0) { fail(N, "empty fdinfo"); return; }
    buf[n] = 0;
    if (!strstr(buf, "pos:\t3\n") || !strstr(buf, "flags:\t01") || !strstr(buf, "mnt_id:")) {
        fail(N, "bad fdinfo: %.80s", buf); return;
    }
    struct stat sb;
    if (stat("/proc/self/fdinfo", &sb) != 0 || !S_ISDIR(sb.st_mode)) { fail(N, "stat dir"); return; }
    DIR *d = opendir("/proc/self/fdinfo");
    if (!d) { fail(N, "opendir"); return; }
    struct dirent *de; int seen = 0;
    while ((de = readdir(d))) if (atoi(de->d_name) == fd && de->d_name[0] != '.') seen = 1;
    closedir(d);
    close(fd);
    if (!seen) { fail(N, "fd %d not listed", fd); return; }
    snprintf(path, sizeof path, "/proc/%d/fdinfo", (int)getpid());
    if (stat(path, &sb) != 0 || !S_ISDIR(sb.st_mode)) { fail(N, "stat %s", path); return; }
    pass(N);
}

int main(int argc, char **argv) {
    if (argc > 2 && !strcmp(argv[1], "--exit")) return atoi(argv[2]);
    if (argc > 1 && !strcmp(argv[1], "--in-jail")) return in_jail();
    if (argc > 2 && !strcmp(argv[1], "--in-jail-unix")) return in_jail_unix(atoi(argv[2]));
    const char *dir = "/var/tmp";
    int o, unix_only = 0;
    while ((o = getopt(argc, argv, "d:u:")) != -1) {
        if (o == 'd') dir = optarg;
        else if (o == 'u') unix_only = atoi(optarg);
        else { fprintf(stderr, "usage: chroottest [-d dir] [-u N]\n"); return 2; }
    }
    setvbuf(stdout, NULL, _IOLBF, 0);
    static char selfbuf[4200];
    ssize_t r = readlink("/proc/self/exe", selfbuf, sizeof selfbuf - 1);
    self_path = r > 0 ? (selfbuf[r] = 0, selfbuf) : argv[0];
    mkdir(dir, 01777);
    snprintf(work, sizeof work, "%s/chroottest.%d", dir, (int)getpid());
    rm_rf(work);
    if (mkdir(work, 0755) < 0) { fprintf(stderr, "chroottest: mkdir %s: %s\n", work, strerror(errno)); return 2; }
    printf("chroottest: uid %d, work %s\n", (int)geteuid(), work);

    /* -u N: only chroot_unix_socket, N times (a stress loop for its races). */
    for (int i = 0; i < unix_only; i++) chroot_unix();
    if (unix_only) goto done;

    openat2_how();
    openat2_beneath();
    openat2_in_root();
    openat2_no_symlinks();
    openat2_no_magic();
    openat2_no_xdev();
    vfork_shared();
    vfork_exec();
    clone_vfork_novm();
    clone3_errors();
    clone3_fork();
    clone3_clear_sighand();
    clone3_vfork();
    clone_pidfd_emfile();
    long_path();
    long_path_chroot();
    chroot_cases();
    chroot_unix();
    procfd_walk();
    procfd_walk_chroot();
    f2fs_mount_child();
    procfd_info();
    ff_chroot_helper();

done:
    if (chdir("/") == 0) rm_rf(work);
    printf("chroottest: %d passed, %d failed, %d skipped\n", npass, nfail, nskip);
    return nfail;
}
