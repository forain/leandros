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

int main(void) {
    mknod_any_fs("/tmp", "tmpfs");
    mknod_any_fs("/home", "f2fs");
    cdev_many();
    printf("cdevtest: %s\n", fails ? "FAIL" : "PASS");
    return fails ? 1 : 0;
}
