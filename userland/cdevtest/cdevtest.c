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
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>

static int fails;
#define CHECK(c) do { if (!(c)) { printf("cdevtest: FAIL %s:%d: %s (errno %d)\n", __FILE__, __LINE__, #c, errno); fails++; } } while (0)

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

static int knob_on(void) {
    char b[4096] = {0}; int f = open("/proc/cmdline", O_RDONLY);
    if (f < 0) return 0;
    int n = read(f, b, sizeof b - 1); close(f);
    return n > 0 && !strstr(b, "devtmpfs.memfs=0") && !strstr(b, "devtmpfs.memfs=off");
}

/* S2 (devtmpfs.memfs=1): /dev is a memfs instance, nodes are ordinary inodes. */
static void devtmpfs_memfs(void) {
    if (!knob_on()) { printf("cdevtest: devtmpfs_memfs skipped (devtmpfs.memfs=0)\n"); return; }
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

static void devtmpfs_dynamic(void) {
    if (!knob_on() || !has_selftest()) { printf("cdevtest: devtmpfs_dynamic skipped (needs devtmpfs.memfs=1 + cdev.selftest=1)\n"); return; }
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
}

int main(int argc, char **argv) {
    if (argc > 1 && !strcmp(argv[1], "bench")) { bench(); return 0; }
    mknod_any_fs("/tmp", "tmpfs");
    mknod_any_fs("/home", "f2fs");
    cdev_many();
    devtmpfs_memfs();
    devtmpfs_dynamic();
    printf("cdevtest: %s\n", fails ? "FAIL" : "PASS");
    return fails ? 1 : 0;
}
