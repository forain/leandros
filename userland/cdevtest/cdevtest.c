/* cdevtest: device open by (type, major, minor) through the cdev table (lane cdevtab, step S1).
 *   mknod_any_fs  char/block nodes made by mknod on tmpfs (/tmp) and f2fs (/home) reach the same
 *                 driver as their /dev name (same open result, same behaviour for null/zero/full)
 *   unknown       a char node with no driver is ENXIO
 *   cdev_many     with `cdev.selftest=1`: 64 registered port devices (the old table held 32) all
 *                 stat as S_IFCHR with their number and all list in /dev
 * The device-cgroup-by-number case is bpftest's `enforce` (a tmpfs node c 1:5 denied by number). */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <sys/sysmacros.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>

static int fails;
#define CHECK(c) do { if (!(c)) { printf("cdevtest: FAIL %s:%d: %s (errno %d)\n", __FILE__, __LINE__, #c, errno); fails++; } } while (0)
/* The same for a call that gives 0 or -errno. */
#define GIVES(c, want) do { int got_ = (c); if (got_ != (want)) { printf("cdevtest: FAIL %s:%d: %s is %d, want %d\n", __FILE__, __LINE__, #c, got_, (want)); fails++; } } while (0)

struct dev { mode_t type; unsigned maj, min; const char *name; };
static const struct dev devs[] = {
    { S_IFCHR, 1, 3, "/dev/null" }, { S_IFCHR, 1, 5, "/dev/zero" }, { S_IFCHR, 1, 7, "/dev/full" },
    { S_IFCHR, 1, 8, "/dev/random" }, { S_IFCHR, 1, 9, "/dev/urandom" }, { S_IFCHR, 5, 0, "/dev/tty" },
    { S_IFCHR, 5, 1, "/dev/console" }, { S_IFCHR, 4, 2, "/dev/tty2" }, { S_IFCHR, 29, 0, "/dev/fb0" },
    { S_IFCHR, 13, 64, "/dev/input/event0" }, { S_IFCHR, 226, 0, "/dev/dri/card0" },
    { S_IFCHR, 10, 229, "/dev/fuse" }, { S_IFCHR, 10, 232, "/dev/kvm" }, { S_IFCHR, 10, 237, "/dev/loop-control" },
    { S_IFBLK, 7, 0, "/dev/loop0" },
};

/* open result: fd >= 0 -> 0, else -errno */
static int try_open(const char *p, int fl) { int f = open(p, fl); if (f < 0) return -errno; close(f); return 0; }

static void mknod_any_fs(const char *dir, const char *label) {
    char node[128];
    for (unsigned i = 0; i < sizeof devs / sizeof devs[0]; i++) {
        const struct dev *d = &devs[i];
        if (access(d->name, F_OK) != 0) continue;           /* driver absent on this build */
        snprintf(node, sizeof node, "%s/cdt_%u", dir, i);
        unlink(node);
        if (mknod(node, d->type | 0600, makedev(d->maj, d->min)) != 0) {
            printf("cdevtest: %s mknod %s: errno %d\n", label, d->name, errno); fails++; continue;
        }
        int a = try_open(d->name, O_RDWR), b = try_open(node, O_RDWR);
        if (a != b) { printf("cdevtest: FAIL %s %s: /dev open %d, node open %d\n", label, d->name, a, b); fails++; }
        a = try_open(d->name, O_RDONLY); b = try_open(node, O_RDONLY);
        if (a != b) { printf("cdevtest: FAIL %s %s ro: /dev open %d, node open %d\n", label, d->name, a, b); fails++; }
        unlink(node);
    }
    /* behaviour, not just the open result */
    snprintf(node, sizeof node, "%s/cdt_null", dir); unlink(node);
    CHECK(mknod(node, S_IFCHR | 0666, makedev(1, 3)) == 0);
    int f = open(node, O_RDWR); CHECK(f >= 0);
    char c = 'x'; CHECK(write(f, &c, 1) == 1); CHECK(read(f, &c, 1) == 0); close(f); unlink(node);
    snprintf(node, sizeof node, "%s/cdt_zero", dir); unlink(node);
    CHECK(mknod(node, S_IFCHR | 0666, makedev(1, 5)) == 0);
    f = open(node, O_RDONLY); CHECK(f >= 0);
    char z[16]; memset(z, 0xff, sizeof z); CHECK(read(f, z, sizeof z) == (ssize_t)sizeof z);
    for (unsigned i = 0; i < sizeof z; i++) CHECK(z[i] == 0);
    close(f); unlink(node);
    snprintf(node, sizeof node, "%s/cdt_full", dir); unlink(node);
    CHECK(mknod(node, S_IFCHR | 0666, makedev(1, 7)) == 0);
    f = open(node, O_WRONLY); CHECK(f >= 0);
    errno = 0; CHECK(write(f, &c, 1) < 0 && errno == ENOSPC); close(f); unlink(node);
    /* a number nobody serves */
    snprintf(node, sizeof node, "%s/cdt_none", dir); unlink(node);
    CHECK(mknod(node, S_IFCHR | 0666, makedev(99, 77)) == 0);
    errno = 0; CHECK(open(node, O_RDONLY) < 0 && errno == ENXIO);
    unlink(node);
    snprintf(node, sizeof node, "%s/cdt_noblk", dir); unlink(node);
    CHECK(mknod(node, S_IFBLK | 0666, makedev(99, 77)) == 0);
    errno = 0; CHECK(open(node, O_RDONLY) < 0 && errno == ENXIO);
    unlink(node);
    printf("cdevtest: mknod_any_fs %s done\n", label);
}

static int has_selftest(void) {
    char b[1024]; int f = open("/proc/cmdline", O_RDONLY); if (f < 0) return 0;
    ssize_t n = read(f, b, sizeof b - 1); close(f); if (n <= 0) return 0; b[n] = 0;
    return strstr(b, "cdev.selftest=1") != NULL;
}

static void cdev_many(void) {
    if (!has_selftest()) { printf("cdevtest: cdev_many skipped (no cdev.selftest=1)\n"); return; }
    char p[64]; int listed = 0;
    for (int i = 0; i < 64; i++) {
        snprintf(p, sizeof p, "/dev/cdevself%d", i);
        struct stat st;
        if (stat(p, &st) != 0) { printf("cdevtest: FAIL stat %s errno %d\n", p, errno); fails++; continue; }
        CHECK(S_ISCHR(st.st_mode));
        if (major(st.st_rdev) != 240 || minor(st.st_rdev) != (unsigned)i) {
            printf("cdevtest: FAIL %s rdev %u:%u\n", p, major(st.st_rdev), minor(st.st_rdev)); fails++;
        }
    }
    DIR *d = opendir("/dev"); CHECK(d != NULL);
    struct dirent *e;
    while (d && (e = readdir(d))) if (!strncmp(e->d_name, "cdevself", 8)) listed++;
    if (d) closedir(d);
    if (listed != 64) { printf("cdevtest: FAIL /dev lists %d of 64 cdevself nodes\n", listed); fails++; }
    printf("cdevtest: cdev_many done (%d listed)\n", listed);
}

/* /dev is a memfs instance, nodes are ordinary inodes. */
static void devtmpfs_memfs(void) {
    struct stat st, a, b; char buf[64];
    /* dev_mounts_line */
    FILE *m = fopen("/proc/mounts", "r"); int seen = 0;
    while (m && fgets(buf, sizeof buf, m)) if (!strncmp(buf, "devtmpfs /dev devtmpfs ", 23)) seen = 1;
    if (m) fclose(m);
    CHECK(seen);
    /* dev_chmod_persists: the mode lives on the inode (root: 0666 -> 0600 -> 0666) */
    CHECK(chmod("/dev/null", 0600) == 0);
    CHECK(stat("/dev/null", &st) == 0 && (st.st_mode & 07777) == 0600);
    CHECK(access("/dev/null", W_OK) == 0);
    CHECK(chmod("/dev/null", 0666) == 0);
    /* dev_user_node: a user mknod / mkdir under /dev is an ordinary entry, it opens and unlinks */
    CHECK(mknod("/dev/cdevtest-null", S_IFCHR | 0666, makedev(1, 3)) == 0);
    CHECK(try_open("/dev/cdevtest-null", O_RDWR) == 0);
    CHECK(unlink("/dev/cdevtest-null") == 0);
    CHECK(stat("/dev/cdevtest-null", &st) != 0 && errno == ENOENT);
    CHECK(mkdir("/dev/cdevtest-dir", 0755) == 0 && rmdir("/dev/cdevtest-dir") == 0);
    /* ttyname_console / ttyname_vt: fstat(fd) agrees with stat(path) (what ttyname() compares) */
    const char *ids[] = { "/dev/console", "/dev/tty1" };
    for (int i = 0; i < 2; i++) {
        int f = open(ids[i], O_RDWR | O_NOCTTY);
        if (f < 0) { printf("cdevtest: %s open errno %d (skipped identity)\n", ids[i], errno); continue; }
        CHECK(fstat(f, &a) == 0 && stat(ids[i], &b) == 0);
        if (a.st_ino != b.st_ino || a.st_dev != b.st_dev) { printf("cdevtest: FAIL %s fstat/stat identity %lu/%lu vs %lu/%lu\n", ids[i], (unsigned long)a.st_dev, (unsigned long)a.st_ino, (unsigned long)b.st_dev, (unsigned long)b.st_ino); fails++; }
        close(f);
    }
    /* stdin_pipe_symlink: /dev/stdin is a symlink and reopens the pipe on fd 0 */
    ssize_t n = readlink("/dev/stdin", buf, sizeof buf - 1);
    CHECK(n > 0 && !strncmp(buf, "/proc/self/fd/0", 15));
    int p[2]; CHECK(pipe(p) == 0);
    CHECK(write(p[1], "hello", 5) == 5);
    int sv = dup(0); dup2(p[0], 0);
    int f = open("/dev/stdin", O_RDONLY); char r[8] = {0};
    CHECK(f >= 0 && read(f, r, 5) == 5 && !memcmp(r, "hello", 5));
    if (f >= 0) close(f);
    dup2(sv, 0); close(sv); close(p[0]); close(p[1]);
    /* the pts / shm / mqueue mount points still answer through the VFS intercepts */
    CHECK(stat("/dev/pts", &st) == 0 && S_ISDIR(st.st_mode));
    CHECK(stat("/dev/shm", &st) == 0 && S_ISDIR(st.st_mode));
    printf("cdevtest: devtmpfs_memfs done\n");
}

/* Selftest-driven registration (cdev.selftest=1): /proc/sys/kernel/cdev_selftest takes "+<path> <minor>" / "-<minor>". */
static int selfctl(const char *cmd) {
    int f = open("/proc/sys/kernel/cdev_selftest", O_WRONLY); if (f < 0) return -errno;
    ssize_t n = write(f, cmd, strlen(cmd)); int e = errno; close(f);
    return n == (ssize_t)strlen(cmd) ? 0 : -e;
}

/* /proc/self/fd/<f> into `out` (empty on error). */
static void fd_name(int f, char *out, size_t cap) {
    char lp[40];
    snprintf(lp, sizeof lp, "/proc/self/fd/%d", f);
    ssize_t n = readlink(lp, out, cap - 1);
    out[n > 0 ? n : 0] = 0;
}

/* The descriptor of a device is the node it was opened through: fstat gives that node's identity, mode, owner and times, and
 * /proc/self/fd names it. */
static void dev_fd_identity(void) {
    static const char *const nodes[] = { "/dev/null", "/dev/zero", "/dev/full", "/dev/random", "/dev/urandom", "/dev/console", "/dev/fuse", "/dev/loop-control" };
    for (unsigned i = 0; i < sizeof nodes / sizeof *nodes; i++) {
        struct stat a, b; char l[128];
        int f = open(nodes[i], O_RDONLY | O_NOCTTY | O_NONBLOCK);
        if (f < 0) { printf("cdevtest: dev_fd_identity %s: errno %d (skipped)\n", nodes[i], errno); continue; }
        int g = dup(f);
        fd_name(g, l, sizeof l);
        if (fstat(g, &a) || stat(nodes[i], &b) || a.st_ino != b.st_ino || a.st_dev != b.st_dev || a.st_mode != b.st_mode || a.st_uid != b.st_uid
            || a.st_gid != b.st_gid || a.st_rdev != b.st_rdev || a.st_ctime != b.st_ctime || strcmp(l, nodes[i])) {
            printf("cdevtest: FAIL %s: fstat ino %lu mode %o rdev %lx, stat ino %lu mode %o rdev %lx, name '%s'\n", nodes[i], (unsigned long)a.st_ino, a.st_mode,
                   (unsigned long)a.st_rdev, (unsigned long)b.st_ino, b.st_mode, (unsigned long)b.st_rdev, l);
            fails++;
        }
        close(f); close(g);
    }
}

/* /dev/tty is the node 5:0 in a pty session too, and its descriptor is not the one of the terminal it leads to. */
static void dev_tty_identity(void) {
    int m = posix_openpt(O_RDWR | O_NOCTTY);
    char *s;
    if (m < 0 || grantpt(m) || unlockpt(m) || !(s = ptsname(m))) { printf("cdevtest: dev_tty_identity: no pty, errno %d (skipped)\n", errno); return; }
    fflush(stdout);
    pid_t c = fork();
    if (c == 0) {
        struct stat a, b, t; char l[128];
        setsid();
        int p = open(s, O_RDWR), f;
        if (p < 0 || ioctl(p, TIOCSCTTY, 0)) _exit(1);
        if ((f = open("/dev/tty", O_RDWR)) < 0) _exit(2);
        if (fstat(f, &a) || stat("/dev/tty", &b) || fstat(p, &t)) _exit(3);
        if (a.st_rdev != makedev(5, 0) || b.st_rdev != makedev(5, 0)) _exit(4);
        if (a.st_ino != b.st_ino || a.st_dev != b.st_dev || a.st_mode != b.st_mode) _exit(5);
        if (a.st_ino == t.st_ino && a.st_dev == t.st_dev) _exit(6);
        fd_name(f, l, sizeof l);
        if (strcmp(l, "/dev/tty")) _exit(7);
        fd_name(p, l, sizeof l);
        if (strcmp(l, s)) _exit(8);
        if (!isatty(f) || write(f, "x", 1) != 1) _exit(9);
        _exit(0);
    }
    int st = -1; char x = 0;
    if (c > 0) waitpid(c, &st, 0);
    if (st) { printf("cdevtest: FAIL dev_tty_identity status %x\n", st); fails++; }
    else if (read(m, &x, 1) != 1 || x != 'x') { printf("cdevtest: FAIL dev_tty_identity: got %d from the terminal\n", x); fails++; }
    close(m);
}

/* The same for a copy made by mknod on a disk or in /dev: it is not /dev/null, although it opens the same driver. */
static void dev_fd_copy(const char *dir) {
    char p[96], l[160], want[128]; struct stat a, b;
    snprintf(p, sizeof p, "%s/cdt_copy.%d", dir, (int)getpid());
    unlink(p);
    if (mknod(p, S_IFCHR | 0600, makedev(1, 3))) { printf("cdevtest: FAIL dev_fd_copy mknod %s errno %d\n", p, errno); fails++; return; }
    int f = open(p, O_RDWR), n = open("/dev/null", O_RDWR);
    CHECK(f >= 0 && n >= 0);
    CHECK(fstat(f, &a) == 0 && stat(p, &b) == 0 && a.st_ino == b.st_ino && a.st_dev == b.st_dev && a.st_rdev == makedev(1, 3));
    CHECK(fstat(n, &b) == 0 && (a.st_ino != b.st_ino || a.st_dev != b.st_dev));
    CHECK((a.st_mode & 07777) == 0600 && chmod(p, 0640) == 0 && fstat(f, &a) == 0 && (a.st_mode & 07777) == 0640);
    fd_name(f, l, sizeof l);
    if (strcmp(l, p)) { printf("cdevtest: FAIL name '%s' want '%s'\n", l, p); fails++; }
    CHECK(unlink(p) == 0);
    fd_name(f, l, sizeof l);
    snprintf(want, sizeof want, "%s (deleted)", p);
    if (strcmp(l, want)) { printf("cdevtest: FAIL name '%s' want '%s'\n", l, want); fails++; }
    CHECK(fstat(f, &a) == 0 && S_ISCHR(a.st_mode) && a.st_rdev == makedev(1, 3));
    CHECK(write(f, "x", 1) == 1);
    close(f); close(n);
}

/* An open answered from what the last one left must see a chmod and a node made anew under the same name. */
static void dev_open_warm(void) {
    const char *p = "/dev/cdt_warm"; struct stat st;
    unlink(p);
    if (mknod(p, S_IFCHR | 0600, makedev(1, 3))) { printf("cdevtest: FAIL dev_open_warm mknod errno %d\n", errno); fails++; return; }
    CHECK(chmod(p, 0666) == 0);
    for (int round = 0; round < 3; round++) {
        for (int i = 0; i < 20; i++) { int f = open(p, O_RDWR); CHECK(f >= 0 && fstat(f, &st) == 0 && st.st_rdev == makedev(1, 3)); close(f); }
        CHECK(chmod(p, 0644) == 0);
        fflush(stdout);
        pid_t c = fork();
        if (c == 0) {
            if (setgid(65534) || setuid(65534)) _exit(9);
            int w = open(p, O_RDWR), we = errno, r = open(p, O_RDONLY);
            _exit(w >= 0 ? 1 : we != EACCES ? 2 : r < 0 ? 3 : 0);
        }
        int s = -1;
        CHECK(c > 0 && waitpid(c, &s, 0) == c);
        if (s) { printf("cdevtest: FAIL dev_open_warm child status %x\n", s); fails++; }
        CHECK(chmod(p, 0666) == 0);
        int f = open(p, O_RDWR); CHECK(f >= 0); close(f);
        /* the name is /dev/zero for a moment, then gone, then /dev/null again */
        CHECK(unlink(p) == 0 && open(p, O_RDWR) < 0 && errno == ENOENT);
        CHECK(mknod(p, S_IFCHR | 0666, makedev(1, 5)) == 0 && chmod(p, 0666) == 0);
        for (int i = 0; i < 3; i++) {
            char b = 1;
            f = open(p, O_RDWR);
            CHECK(f >= 0 && read(f, &b, 1) == 1 && b == 0 && fstat(f, &st) == 0 && st.st_rdev == makedev(1, 5));
            close(f);
        }
        CHECK(unlink(p) == 0 && mknod(p, S_IFCHR | 0666, makedev(1, 3)) == 0 && chmod(p, 0666) == 0);
    }
    CHECK(unlink(p) == 0);
}

/* The name follows a rename of the node, of a directory above it and an exchange; other open nodes keep theirs. */
static void dev_fd_rename(const char *dir) {
    char d[96], d2[96], a[128], b[128], l[160], want[160];
    snprintf(d, sizeof d, "%s/cdt_ren.%d", dir, (int)getpid());
    snprintf(d2, sizeof d2, "%s_2", d);
    CHECK(mkdir(d, 0700) == 0);
    snprintf(a, sizeof a, "%s/a", d); snprintf(b, sizeof b, "%s/b", d);
    CHECK(mknod(a, S_IFCHR | 0600, makedev(1, 3)) == 0 && mknod(b, S_IFCHR | 0600, makedev(1, 5)) == 0);
    int fa = open(a, O_RDWR), fb = open(b, O_RDWR);
    CHECK(fa >= 0 && fb >= 0);
    snprintf(want, sizeof want, "%s/c", d);
    CHECK(rename(a, want) == 0);
    fd_name(fa, l, sizeof l);
    if (strcmp(l, want)) { printf("cdevtest: FAIL renamed '%s' want '%s'\n", l, want); fails++; }
    fd_name(fb, l, sizeof l);
    if (strcmp(l, b)) { printf("cdevtest: FAIL not renamed '%s' want '%s'\n", l, b); fails++; }
    if (syscall(SYS_renameat2, AT_FDCWD, want, AT_FDCWD, b, 2 /* RENAME_EXCHANGE */) == 0) {
        fd_name(fa, l, sizeof l); CHECK(strcmp(l, b) == 0);
        fd_name(fb, l, sizeof l); CHECK(strcmp(l, want) == 0);
        CHECK(syscall(SYS_renameat2, AT_FDCWD, want, AT_FDCWD, b, 2) == 0);
    } else printf("cdevtest: %s: no RENAME_EXCHANGE (errno %d)\n", dir, errno);
    CHECK(rename(d, d2) == 0);
    snprintf(want, sizeof want, "%s/c", d2);
    fd_name(fa, l, sizeof l);
    if (strcmp(l, want)) { printf("cdevtest: FAIL directory renamed '%s' want '%s'\n", l, want); fails++; }
    CHECK(unlink(want) == 0);
    strcat(want, " (deleted)");
    fd_name(fa, l, sizeof l); CHECK(strcmp(l, want) == 0);
    snprintf(want, sizeof want, "%s/b", d2);
    fd_name(fb, l, sizeof l); CHECK(strcmp(l, want) == 0 && unlink(want) == 0 && rmdir(d2) == 0);
    close(fa); close(fb);
}

/* A descriptor opened as /dev/full, whose name is not stored, follows too. */
static void dev_fd_rename_kind(void) {
    char l[64];
    int f = open("/dev/full", O_RDONLY);
    CHECK(f >= 0 && rename("/dev/full", "/dev/cdt_full") == 0);
    fd_name(f, l, sizeof l); CHECK(strcmp(l, "/dev/cdt_full") == 0);
    CHECK(rename("/dev/cdt_full", "/dev/full") == 0);
    fd_name(f, l, sizeof l); CHECK(strcmp(l, "/dev/full") == 0);
    close(f);
}

/* Default owner/mode (udev/Linux): console root 0600, ttyN root:tty 0620, media nodes root:video 0660;
 * fstat on an open dynamic-device fd follows chmod (it used to report the by-number default). */
static void dev_default_modes(void) {
    struct stat st;
    CHECK(stat("/dev/console", &st) == 0 && (st.st_mode & 07777) == 0600 && st.st_uid == 0 && st.st_gid == 0);
    for (int i = 0; i <= 6; i++) {
        char p[24]; snprintf(p, sizeof p, "/dev/tty%d", i);
        CHECK(stat(p, &st) == 0 && (st.st_mode & 07777) == 0620 && st.st_uid == 0 && st.st_gid == 5);
    }
    const char *media[] = { "/dev/media0", "/dev/media1", "/dev/media2" };
    for (int i = 0; i < 3; i++)
        if (stat(media[i], &st) == 0) CHECK((st.st_mode & 07777) == 0660 && st.st_uid == 0 && st.st_gid == 44);
    /* the request node stays 0666: access is granted by the /dev/mediaN fd, the ioctl opens it with the caller's creds */
    if (stat("/dev/media-request", &st) == 0) CHECK((st.st_mode & 07777) == 0666 && st.st_uid == 0 && st.st_gid == 0);
    const char *dyn[] = { "/dev/pipewire", "/dev/netctl", "/dev/input/hotplug" };
    for (int i = 0; i < 3; i++) {
        int f = open(dyn[i], O_RDONLY);
        if (f < 0) continue;
        struct stat a, b;
        CHECK(fstat(f, &a) == 0 && stat(dyn[i], &b) == 0 && a.st_mode == b.st_mode && a.st_gid == b.st_gid);
        mode_t old = b.st_mode & 07777;
        mode_t nm = old == 0600 ? 0640 : 0600;
        CHECK(chmod(dyn[i], nm) == 0);
        CHECK(fstat(f, &a) == 0 && (a.st_mode & 07777) == nm);
        CHECK(chmod(dyn[i], old) == 0);
        CHECK(fstat(f, &a) == 0 && (a.st_mode & 07777) == old);
        close(f);
        printf("cdevtest: fstat_after_chmod checked on %s\n", dyn[i]);
        return;
    }
    /* pipewire legacy-port denial after chmod 0600 /dev/pipewire needs a pipewire client harness: not covered here */
    printf("cdevtest: fstat_after_chmod skipped (no openable dynamic device)\n");
}

static void devtmpfs_dynamic(void) {
    if (!has_selftest()) { printf("cdevtest: devtmpfs_dynamic skipped (needs cdev.selftest=1)\n"); return; }
    struct stat st;
    /* dev_hotplug_settle: the node is there the moment the registration returns (not ENOENT on open) */
    CHECK(selfctl("+/dev/cdevdyn0 200") == 0);
    CHECK(stat("/dev/cdevdyn0", &st) == 0 && S_ISCHR(st.st_mode) && major(st.st_rdev) == 241 && minor(st.st_rdev) == 200);
    int f = open("/dev/cdevdyn0", O_RDONLY); int e = errno; if (f >= 0) close(f);
    if (f < 0 && e == ENOENT) { printf("cdevtest: FAIL hotplug open ENOENT\n"); fails++; }
    CHECK(selfctl("-200") == 0);
    CHECK(stat("/dev/cdevdyn0", &st) != 0 && errno == ENOENT);
    /* dev_kmade_removed_after_chmod: a kernel-made node is removed on unregister even after chmod/chown (Linux rule) */
    CHECK(selfctl("+/dev/cdevdyn1 201") == 0);
    CHECK(chmod("/dev/cdevdyn1", 0600) == 0);
    CHECK(selfctl("-201") == 0);
    CHECK(stat("/dev/cdevdyn1", &st) != 0 && errno == ENOENT);
    /* dev_user_mknod_kept: a user node under a name the driver later registers survives the unregister */
    CHECK(mknod("/dev/cdevdyn2", S_IFCHR | 0666, makedev(1, 3)) == 0);
    CHECK(selfctl("+/dev/cdevdyn2 202") == 0);
    CHECK(selfctl("-202") == 0);
    CHECK(stat("/dev/cdevdyn2", &st) == 0 && S_ISCHR(st.st_mode) && major(st.st_rdev) == 1 && minor(st.st_rdev) == 3);
    CHECK(unlink("/dev/cdevdyn2") == 0);
    /* dev_subdir_gc: a kernel-made subdirectory goes with its last node; a user-made one stays */
    CHECK(selfctl("+/dev/cdevsub/a 203") == 0);
    CHECK(stat("/dev/cdevsub", &st) == 0 && S_ISDIR(st.st_mode));
    CHECK(selfctl("-203") == 0);
    CHECK(stat("/dev/cdevsub", &st) != 0 && errno == ENOENT);
    CHECK(mkdir("/dev/cdevusub", 0755) == 0);
    CHECK(selfctl("+/dev/cdevusub/a 204") == 0);
    CHECK(selfctl("-204") == 0);
    CHECK(stat("/dev/cdevusub", &st) == 0 && S_ISDIR(st.st_mode));
    CHECK(rmdir("/dev/cdevusub") == 0);
    printf("cdevtest: devtmpfs_dynamic done\n");
}

/* `cdevtest bench`: ns per open+close and per stat of device nodes (the S3 perf gate, knob on vs off). */
static long bench_ns(struct timespec a, struct timespec b, int n) {
    return ((b.tv_sec - a.tv_sec) * 1000000000L + (b.tv_nsec - a.tv_nsec)) / n;
}
static void bench_open(const char *p) {
    struct timespec a, b; const int N = 20000; int f = open(p, O_RDWR);
    if (f < 0) { printf("cdevtest bench: open+close %s skipped\n", p); return; }
    close(f);
    clock_gettime(CLOCK_MONOTONIC, &a);
    for (int i = 0; i < N; i++) { f = open(p, O_RDWR); if (f >= 0) close(f); }
    clock_gettime(CLOCK_MONOTONIC, &b);
    printf("cdevtest bench: open+close %s %ld ns\n", p, bench_ns(a, b, N));
}
static void bench_stat(const char *p) {
    struct timespec a, b; struct stat st; const int N = 20000;
    if (stat(p, &st) < 0) { printf("cdevtest bench: stat %s skipped\n", p); return; }
    clock_gettime(CLOCK_MONOTONIC, &a);
    for (int i = 0; i < N; i++) stat(p, &st);
    clock_gettime(CLOCK_MONOTONIC, &b);
    printf("cdevtest bench: stat %s %ld ns\n", p, bench_ns(a, b, N));
}
static void bench(void) {
    bench_open("/dev/null"); bench_stat("/dev/null");
    bench_stat("/dev/dri/card0"); bench_open("/dev/tty");
    { int f = open("/tmp/cdt_bench", O_CREAT | O_WRONLY, 0644); if (f >= 0) close(f); }
    bench_open("/tmp/cdt_bench"); bench_stat("/tmp/cdt_bench"); unlink("/tmp/cdt_bench");
}


/* ---- openfast: open fast path invalidation cases (direct open entry, lazy cred, path cache) ---- */
#include <grp.h>
#include <sched.h>
#include <sys/mount.h>
#include <sys/xattr.h>

/* open `p` as uid/gid with supplementary `groups`, in a child; returns 0 or -errno. `again`: after the first
 * open, drop every supplementary group and try again (second result in *r2). */
static const char *login_as; /* what the child writes to its loginuid first; NULL: it stays in the login session of this test */
static int user_open(const char *p, int fl, unsigned uid, unsigned gid, const gid_t *groups, int ng, int *r2) {
    int pp[2]; if (pipe(pp) != 0) return -errno;
    pid_t c = fork();
    if (c == 0) {
        int r[2] = { 0, 0 };
        int bad = 0;
        if (login_as) { int l = open("/proc/self/loginuid", O_WRONLY); if (l < 0 || write(l, login_as, strlen(login_as)) < 0) bad = 4; if (l >= 0) close(l); }
        if (bad) ; else if (setgroups(ng, groups) != 0) bad = 1; else if (setresgid(gid, gid, gid) != 0) bad = 2; else if (setresuid(uid, uid, uid) != 0) bad = 3;
        if (bad) { r[0] = r[1] = -1000 * bad - errno; if (write(pp[1], r, sizeof r) != sizeof r) _exit(102); _exit(0); }
        int f = open(p, fl); r[0] = f < 0 ? -errno : 0; if (f >= 0) close(f);
        if (r2) { if (setgroups(0, NULL) != 0) _exit(101); f = open(p, fl); r[1] = f < 0 ? -errno : 0; if (f >= 0) close(f); }
        if (write(pp[1], r, sizeof r) != sizeof r) _exit(102);
        _exit(0);
    }
    int r[2] = { -1, -1 }; close(pp[1]);
    if (read(pp[0], r, sizeof r) != sizeof r) { r[0] = -EIO; }
    close(pp[0]); int st; waitpid(c, &st, 0);
    if (r2) *r2 = r[1];
    return r[0];
}

/* A graphical session with a login id begins and ends on VT 4. Until the first one since boot, a process without a login id may open
 * a keyboard by the mode of its node alone (servers/evdev open_node), and this test can be the first program of a boot. */
static void graphical_session(void) {
    pid_t c = fork();
    if (c == 0) {
        int l = open("/proc/self/loginuid", O_RDWR), t = open("/dev/tty4", O_RDWR | O_NOCTTY);
        int ok = l >= 0 && write(l, "1000", 4) == 4 && t >= 0 && ioctl(t, 0x4B3A /* KDSETMODE */, 1L /* KD_GRAPHICS */) == 0
            && ioctl(t, 0x4B3A, 0L /* KD_TEXT */) == 0;
        _exit(ok ? 0 : 1);
    }
    int st = -1;
    waitpid(c, &st, 0);
    CHECK(st == 0);
}

static void open_cache_cases(void) {
    struct stat st;
    /* dev_chmod_next_open: a chmod is seen by the very next open, no sleep in between */
    {
        GIVES(user_open("/dev/null", O_RDWR, 65534, 65534, NULL, 0, NULL), 0);
        CHECK(chmod("/dev/null", 0600) == 0);
        GIVES(user_open("/dev/null", O_RDWR, 65534, 65534, NULL, 0, NULL), -EACCES);
        CHECK(chmod("/dev/null", 0666) == 0);
        GIVES(user_open("/dev/null", O_RDWR, 65534, 65534, NULL, 0, NULL), 0);
        /* dev_node_owner: the node's own mode/uid/gid decide the open (chmod/chown on /dev take effect) */
        CHECK(mknod("/dev/cdevtest-own", S_IFCHR | 0600, makedev(1, 3)) == 0);
        CHECK(chmod("/dev/cdevtest-own", 0600) == 0);
        GIVES(user_open("/dev/cdevtest-own", O_RDWR, 65534, 65534, NULL, 0, NULL), -EACCES);
        CHECK(chown("/dev/cdevtest-own", 65534, 65534) == 0);
        GIVES(user_open("/dev/cdevtest-own", O_RDWR, 65534, 65534, NULL, 0, NULL), 0);
        CHECK(chown("/dev/cdevtest-own", 0, 0) == 0);
        GIVES(user_open("/dev/cdevtest-own", O_RDWR, 65534, 65534, NULL, 0, NULL), -EACCES);
        unlink("/dev/cdevtest-own");
        /* dev_dyn_chmod: a registered device follows chmod/chown of its node */
        struct stat ds;
        if (stat("/dev/input/hotplug", &ds) == 0) {
            mode_t om = ds.st_mode & 07777; uid_t ou = ds.st_uid; gid_t og = ds.st_gid;
            CHECK(chmod("/dev/input/hotplug", 0600) == 0);
            GIVES(user_open("/dev/input/hotplug", O_RDONLY, 65534, 65534, NULL, 0, NULL), -EACCES);
            CHECK(chmod("/dev/input/hotplug", 0666) == 0);
            GIVES(user_open("/dev/input/hotplug", O_RDONLY, 65534, 65534, NULL, 0, NULL), 0);
            CHECK(chown("/dev/input/hotplug", ou, og) == 0 && chmod("/dev/input/hotplug", om) == 0);
        }
        /* ... and a keyboard needs the login session on screen on top of the mode */
        graphical_session();
        if (stat("/dev/input/event0", &ds) == 0) {
            mode_t om = ds.st_mode & 07777; uid_t ou = ds.st_uid; gid_t og = ds.st_gid;
            CHECK(chmod("/dev/input/event0", 0600) == 0);
            GIVES(user_open("/dev/input/event0", O_RDONLY, 65534, 65534, NULL, 0, NULL), -EACCES);
            CHECK(chmod("/dev/input/event0", 0666) == 0);
            /* This test runs in the login session of the console, which is the one on screen when nobody has switched: a child of it
             * may open the keyboard, whatever its uid. One without a login and one of a login without a VT (ssh) may not. */
            printf("cdevtest: keyboard, a child in this test's own login session: %d\n", user_open("/dev/input/event0", O_RDONLY, 65534, 65534, NULL, 0, NULL));
            login_as = "4294967295";
            GIVES(user_open("/dev/input/event0", O_RDONLY, 65534, 65534, NULL, 0, NULL), -EACCES);
            login_as = "1000";
            GIVES(user_open("/dev/input/event0", O_RDONLY, 65534, 65534, NULL, 0, NULL), -EACCES);
            login_as = NULL;
            { int kfd = open("/dev/input/event0", O_RDONLY | O_NONBLOCK); CHECK(kfd >= 0); if (kfd >= 0) close(kfd); }
            CHECK(chown("/dev/input/event0", ou, og) == 0 && chmod("/dev/input/event0", om) == 0);
        }
        /* dev_cred_change: setgroups drops the group that grants the open (cred is never cached) */
        unlink("/dev/cdt_g");
        CHECK(mknod("/dev/cdt_g", S_IFCHR | 0660, makedev(1, 3)) == 0);
        CHECK(chmod("/dev/cdt_g", 0660) == 0);
        CHECK(chown("/dev/cdt_g", 0, 4242) == 0);
        gid_t g[1] = { 4242 };
        /* the same path opened by callers with and without the group (a cached grant would leak across them) */
        GIVES(user_open("/dev/cdt_g", O_RDWR, 65534, 65534, g, 1, NULL), 0);
        GIVES(user_open("/dev/cdt_g", O_RDWR, 65534, 65534, NULL, 0, NULL), -EACCES);
        GIVES(user_open("/dev/cdt_g", O_RDWR, 65534, 65534, g, 1, NULL), 0);
        GIVES(user_open("/dev/cdt_g", O_RDWR, 65534, 65534, NULL, 0, NULL), -EACCES);
        /* dev_rdev_swap: unlink + mknod of the same name with another rdev reaches the new driver */
        CHECK(try_open("/dev/cdt_g", O_RDWR) == 0);
        CHECK(unlink("/dev/cdt_g") == 0);
        CHECK(mknod("/dev/cdt_g", S_IFCHR | 0666, makedev(1, 5)) == 0);
        int f = open("/dev/cdt_g", O_RDONLY); CHECK(f >= 0);
        char c = 'x'; if (f >= 0) { CHECK(read(f, &c, 1) == 1 && c == 0); close(f); }
        CHECK(unlink("/dev/cdt_g") == 0);
        /* dev_chroot_open: a chrooted caller resolves under its root */
        pid_t p = fork();
        if (p == 0) { if (chroot("/dev") != 0 || chdir("/") != 0) _exit(1); int ff = open("/null", O_RDWR); _exit(ff >= 0 ? 0 : 2); }
        int stt = 0; waitpid(p, &stt, 0); CHECK(WIFEXITED(stt) && WEXITSTATUS(stt) == 0);
        CHECK(try_open("/dev/null", O_RDWR) == 0);
        /* dev_bind_nodev: /dev/null bound into a nodev tmpfs is not openable there */
        mkdir("/tmp/cdt_nd", 0755);
        if (mount("tmpfs", "/tmp/cdt_nd", "tmpfs", MS_NODEV, "") == 0) {
            int ff = open("/tmp/cdt_nd/n", O_CREAT | O_WRONLY, 0666); if (ff >= 0) close(ff);
            if (mount("/dev/null", "/tmp/cdt_nd/n", NULL, MS_BIND, NULL) == 0) {
                CHECK(try_open("/tmp/cdt_nd/n", O_RDWR) == 0);
                if (mount(NULL, "/tmp/cdt_nd/n", NULL, MS_REMOUNT | MS_BIND | MS_NODEV, NULL) == 0)
                    CHECK(try_open("/tmp/cdt_nd/n", O_RDWR) == -EACCES);
                else printf("cdevtest: dev_bind_nodev remount skipped (errno %d)\n", errno);
                umount("/tmp/cdt_nd/n");
            } else printf("cdevtest: dev_bind_nodev bind skipped (errno %d)\n", errno);
            umount("/tmp/cdt_nd");
        } else printf("cdevtest: dev_bind_nodev skipped (errno %d)\n", errno);
        rmdir("/tmp/cdt_nd");
    }
    /* tmpfs: chmod_dir_search, rename_parent_then_open, acl_then_open */
    mkdir("/tmp/cdt_p", 0755); mkdir("/tmp/cdt_p/sub", 0755);
    int f = open("/tmp/cdt_p/sub/f", O_CREAT | O_WRONLY, 0644); if (f >= 0) close(f);
    GIVES(user_open("/tmp/cdt_p/sub/f", O_RDONLY, 65534, 65534, NULL, 0, NULL), 0);
    CHECK(chmod("/tmp/cdt_p/sub", 0700) == 0);
    GIVES(user_open("/tmp/cdt_p/sub/f", O_RDONLY, 65534, 65534, NULL, 0, NULL), -EACCES);
    CHECK(chmod("/tmp/cdt_p/sub", 0755) == 0);
    GIVES(user_open("/tmp/cdt_p/sub/f", O_RDONLY, 65534, 65534, NULL, 0, NULL), 0);
    CHECK(try_open("/tmp/cdt_p/sub/f", O_RDONLY) == 0);
    CHECK(rename("/tmp/cdt_p/sub", "/tmp/cdt_p/sub2") == 0);
    CHECK(try_open("/tmp/cdt_p/sub/f", O_RDONLY) == -ENOENT);
    CHECK(try_open("/tmp/cdt_p/sub2/f", O_RDONLY) == 0);
    CHECK(chmod("/tmp/cdt_p/sub2/f", 0600) == 0);
    GIVES(user_open("/tmp/cdt_p/sub2/f", O_RDONLY, 65534, 65534, NULL, 0, NULL), -EACCES);
    {   /* acl_then_open: an access ACL granting the user read is honoured by the next open */
        unsigned char acl[4 + 5 * 8] = { 2, 0, 0, 0 };
        unsigned char *e = acl + 4;
        unsigned short tag[5] = { 1, 2, 4, 0x10, 0x20 }, perm[5] = { 6, 4, 0, 4, 0 };
        unsigned id[5] = { 0xffffffffu, 65534, 0xffffffffu, 0xffffffffu, 0xffffffffu };
        for (int i = 0; i < 5; i++) { memcpy(e, &tag[i], 2); memcpy(e + 2, &perm[i], 2); memcpy(e + 4, &id[i], 4); e += 8; }
        if (setxattr("/tmp/cdt_p/sub2/f", "system.posix_acl_access", acl, sizeof acl, 0) == 0) {
            GIVES(user_open("/tmp/cdt_p/sub2/f", O_RDONLY, 65534, 65534, NULL, 0, NULL), 0);
            CHECK(removexattr("/tmp/cdt_p/sub2/f", "system.posix_acl_access") == 0);
            GIVES(user_open("/tmp/cdt_p/sub2/f", O_RDONLY, 65534, 65534, NULL, 0, NULL), -EACCES);
        } else printf("cdevtest: acl_then_open skipped (setxattr errno %d)\n", errno);
    }
    unlink("/tmp/cdt_p/sub2/f"); rmdir("/tmp/cdt_p/sub2"); rmdir("/tmp/cdt_p");
    (void)st;
    printf("cdevtest: open_cache done\n");
}

int main(int argc, char **argv) {
    if (argc > 1 && !strcmp(argv[1], "bench")) { bench(); return 0; }
    mknod_any_fs("/tmp", "tmpfs");
    mknod_any_fs("/home", "f2fs");
    cdev_many();
    devtmpfs_memfs();
    dev_default_modes();
    devtmpfs_dynamic();
    dev_fd_identity();
    dev_tty_identity();
    dev_fd_copy("/home");
    dev_fd_copy("/dev");
    dev_fd_rename("/home");
    dev_fd_rename("/dev");
    dev_fd_rename_kind();
    dev_open_warm();
    open_cache_cases();
    printf("cdevtest: %s\n", fails ? "FAIL" : "PASS");
    return fails ? 1 : 0;
}
