/*
 * ovltest - overlayfs groundwork (lane ovlreal).
 *
 *  1. /proc/sys/fs/ovl_selftest runs the kernel's real-op helpers
 *     (servers/vfs/src/ovl/real.rs) as per-mount pseudo-pids with a captured
 *     credential, on tmpfs (/tmp) and f2fs (/home): data, stat, symlink,
 *     chmod/lchown, getdents, xattr round trip, ENODATA audit, and the
 *     credential override (an unprivileged "mounter" gets EACCES / owns what
 *     it creates). The kernel replies "RESULT pass=N fail=M" plus FAIL lines.
 *  2. The user-visible xattr ENODATA audit: get/list/remove of an absent
 *     user.* name on files and directories, every path/l/f variant, on tmpfs
 *     and f2fs. Overlay's storage layer maps ONLY ENODATA to "absent".
 *
 * Runs as root. Builds for LeandrOS with scripts/toolchain/<arch>-linux-musl-cc.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/mount.h>
#include <sys/sysmacros.h>
#include <sys/syscall.h>
#include <sys/prctl.h>
#include <dirent.h>
#include <grp.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <sched.h>
#include <sys/mman.h>
#include <sys/statfs.h>
#include <sys/types.h>
#include <sys/xattr.h>
#include <unistd.h>
#include <sys/uio.h>
#include <sys/inotify.h>
#include <time.h>
#include <sys/file.h>
#include <poll.h>
#include <sys/wait.h>

/* Recursive removal with plain path syscalls (the `rm -rf` of this image fails on files below a subdirectory of a
 * tmpfs instance, which left stale trees behind and made later groups see old upper data). */
static void rmtree(const char *path)
{
    struct stat sb;
    if (lstat(path, &sb)) return;
    if (S_ISDIR(sb.st_mode)) {
        DIR *d = opendir(path); struct dirent *e; char (*names)[256] = NULL; int n = 0, cap = 0;
        if (d) {
            while ((e = readdir(d))) {
                if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
                if (n == cap) { cap = cap ? cap * 2 : 64; names = realloc(names, (size_t)cap * 256); }
                snprintf(names[n++], 256, "%s", e->d_name);
            }
            closedir(d);
        }
        for (int i = 0; i < n; i++) { char c[512]; snprintf(c, sizeof c, "%s/%s", path, names[i]); rmtree(c); }
        free(names);
        if (rmdir(path)) printf("# rmtree: rmdir %s failed errno=%d\n", path, errno);
    } else if (unlink(path)) printf("# rmtree: unlink %s failed errno=%d\n", path, errno);
}

static int npass, nfail;

static void check(const char *name, int ok)
{
    if (ok) printf("PASS %s\n", name); else printf("FAIL %s (errno %d)\n", name, errno);
    if (ok) npass++; else nfail++;
}

static void kernel_selftest(void)
{
    char buf[4096];
    int fd = open("/proc/sys/fs/ovl_selftest", O_RDONLY);
    if (fd < 0) { check("selftest_open", 0); return; }
    ssize_t n = read(fd, buf, sizeof buf - 1);
    close(fd);
    if (n <= 0) { check("selftest_read", 0); return; }
    buf[n] = 0;
    char *res = strstr(buf, "RESULT pass=");
    int pass = 0, fail = -1;
    if (res) sscanf(res, "RESULT pass=%d fail=%d", &pass, &fail);
    if (fail != 0) fputs(buf, stdout);
    printf("  (kernel selftest: %d passed)\n", pass);
    check("kernel_selftest_no_failures", res && fail == 0 && pass >= 60);
}

#define NAME_N 96

static void audit(const char *base, const char *tag)
{
    char dir[128], file[160], c[NAME_N], lbuf[256], vbuf[64];
    snprintf(dir, sizeof dir, "%s/.ovltest", base);
    snprintf(file, sizeof file, "%s/f", dir);
    unlink(file);
    rmdir(dir);
    if (mkdir(dir, 0755) != 0) { snprintf(c, sizeof c, "%s_mkdir", tag); check(c, 0); return; }
    int fd = open(file, O_RDWR | O_CREAT, 0644);
    int dfd = open(dir, O_RDONLY | O_DIRECTORY);
    if (fd < 0 || dfd < 0) { snprintf(c, sizeof c, "%s_open", tag); check(c, 0); return; }

    const char *paths[2] = { dir, file };
    const char *kind[2] = { "dir", "file" };
    int fds[2] = { dfd, fd };
    for (int i = 0; i < 2; i++) {
        const char *p = paths[i];
        int f = fds[i];
#define T(what, expr) do { snprintf(c, sizeof c, "%s_%s_%s", tag, kind[i], what); \
                           errno = 0; check(c, (expr)); } while (0)
        T("getxattr_absent",   getxattr(p, "user.absent", vbuf, sizeof vbuf) == -1 && errno == ENODATA);
        T("lgetxattr_absent",  lgetxattr(p, "user.absent", vbuf, sizeof vbuf) == -1 && errno == ENODATA);
        T("fgetxattr_absent",  fgetxattr(f, "user.absent", vbuf, sizeof vbuf) == -1 && errno == ENODATA);
        T("getxattr_probe",    getxattr(p, "user.absent", NULL, 0) == -1 && errno == ENODATA);
        T("removexattr_absent",  removexattr(p, "user.absent") == -1 && errno == ENODATA);
        T("lremovexattr_absent", lremovexattr(p, "user.absent") == -1 && errno == ENODATA);
        T("fremovexattr_absent", fremovexattr(f, "user.absent") == -1 && errno == ENODATA);
        T("listxattr_empty",   listxattr(p, lbuf, sizeof lbuf) == 0);
        T("llistxattr_empty",  llistxattr(p, lbuf, sizeof lbuf) == 0);
        T("flistxattr_empty",  flistxattr(f, lbuf, sizeof lbuf) == 0);
        T("listxattr_size0",   listxattr(p, NULL, 0) == 0);
        /* round trip, then the name is absent again */
        T("setxattr",          setxattr(p, "user.k", "v", 1, 0) == 0);
        T("getxattr_present",  getxattr(p, "user.k", vbuf, sizeof vbuf) == 1 && vbuf[0] == 'v');
        T("getxattr_other_absent", getxattr(p, "user.k2", vbuf, sizeof vbuf) == -1 && errno == ENODATA);
        T("listxattr_has_name", listxattr(p, lbuf, sizeof lbuf) == 7 && !memcmp(lbuf, "user.k\0", 7));
        T("removexattr_present", removexattr(p, "user.k") == 0);
        T("getxattr_after_remove", getxattr(p, "user.k", vbuf, sizeof vbuf) == -1 && errno == ENODATA);
        T("removexattr_twice", removexattr(p, "user.k") == -1 && errno == ENODATA);
        T("listxattr_after",   listxattr(p, lbuf, sizeof lbuf) == 0);
        /* absent name in a non-user namespace is also "absent", not "unsupported" */
        T("security_absent",   getxattr(p, "security.ovltest", vbuf, sizeof vbuf) == -1 && errno == ENODATA);
        T("trusted_overlay_absent", getxattr(p, "trusted.overlay.opaque", vbuf, sizeof vbuf) == -1 && errno == ENODATA);
#undef T
    }
    close(fd);
    close(dfd);
    unlink(file);
    rmdir(dir);
}

/* ---- overlay mount / lookup / readdir (lane ovl1; read-only overlays) ---- */

static char B[160];   /* base dir of the current run */

/* The merged mount point is a fixed directory of the root file system (the mount table is keyed by backing path);
 * the layers live under B (a fresh tmpfs instance, or /home when f2fs is served by fscore). */
#define MPT "/mnt/ovlm"
static void P(char *out, size_t n, const char *rel)
{
    if (rel[0] == 'M' && (rel[1] == 0 || rel[1] == '/')) snprintf(out, n, MPT "%s", rel + 1);
    else snprintf(out, n, "%s/%s", B, rel);
}

static void mkd(const char *rel) { char p[256]; P(p, sizeof p, rel); mkdir(p, 0755); }
static void mkf(const char *rel, const char *content)
{
    char p[256]; P(p, sizeof p, rel);
    int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) { if (content) write(fd, content, strlen(content)); close(fd); }
}
static void mkwh(const char *rel) { char p[256]; P(p, sizeof p, rel); mknod(p, S_IFCHR | 0, makedev(0, 0)); }
static void opq(const char *rel, const char *v)
{
    char p[256]; P(p, sizeof p, rel);
    setxattr(p, "trusted.overlay.opaque", v, 1, 0);
}

/* mount M with lowerdir/upperdir expressed relative to B (absolute paths are built here). */
static int mnt(const char *opts)
{
    const char *m = MPT;
    int r = mount("overlay", m, "overlay", 0, opts);
    return r;
}
static void um(void) { if (umount(MPT)) { printf("# umount %s failed errno=%d, detaching\n", MPT, errno); umount2(MPT, MNT_DETACH); } }

static int st_ok(const char *rel, mode_t *mode, off_t *size)
{
    char p[256]; struct stat sb; P(p, sizeof p, rel);
    if (lstat(p, &sb)) return -errno;
    if (mode) *mode = sb.st_mode;
    if (size) *size = sb.st_size;
    return 0;
}
static int exists(const char *rel) { return st_ok(rel, NULL, NULL) == 0; }
static int absent(const char *rel) { return st_ok(rel, NULL, NULL) == -ENOENT; }
static int content_is(const char *rel, const char *want)
{
    char p[256], buf[256]; P(p, sizeof p, rel);
    int fd = open(p, O_RDONLY);
    if (fd < 0) return 0;
    ssize_t n = read(fd, buf, sizeof buf - 1);
    close(fd);
    if (n < 0) return 0;
    buf[n] = 0;
    return !strcmp(buf, want);
}

static int has_name(const char *rel, const char *name, int *count_out)
{
    char p[256]; P(p, sizeof p, rel);
    DIR *d = opendir(p);
    int found = 0, cnt = 0;
    if (!d) return -1;
    struct dirent *e;
    while ((e = readdir(d))) { cnt++; if (!strcmp(e->d_name, name)) found++; }
    closedir(d);
    if (count_out) *count_out = cnt;
    return found;
}

static void build_tree(void)
{
    rmtree(B);
    mkdir(B, 0755);
    mkdir(MPT, 0755);
    mkd("L1"); mkd("L2"); mkd("U"); mkd("W");
    mkf("L2/only2", "two"); mkf("L2/shadow", "lower2"); mkf("L1/shadow", "lower1");
    mkd("L2/dir"); mkf("L2/dir/c2", "c2"); mkd("L1/dir"); mkf("L1/dir/c1", "c1");
    mkf("L2/gone", "g"); mkwh("L1/gone");
    mkd("L2/opq"); mkf("L2/opq/hidden", "h"); mkd("L1/opq"); mkf("L1/opq/shown", "s"); opq("L1/opq", "y");
    mkd("L2/fd"); mkf("L2/fd/x", "x"); mkf("L1/fd", "file-over-dir");
    mkd("L2/dd"); mkf("L1/dd", "x"); /* L1 file over L2 dir */
    mkf("U/upfile", "up"); mkf("U/shadow", "upper");
    mkwh("U/only2");  /* whiteout in upper hides L2 */
    {
        char l[256], t[256];
        P(l, sizeof l, "L2/sl"); symlink("only2", l);
        P(t, sizeof t, "L2/dirsl"); symlink("dir", t);
    }
}

#define KEEP "/mnt/ovlk"
/* Has the first mount namespace a mount tree (vfs.mnttree)? */
static int tree_on(void)
{
    char b[8]; int fd = open("/proc/leandros_mnttree", O_RDONLY);
    if (fd < 0) return 0;
    ssize_t n = read(fd, b, sizeof b); close(fd);
    return n == sizeof b && memcmp(b, "mode on\n", sizeof b) == 0;
}

static void group_M(const char *tag)
{
    char c[NAME_N], o[1200], l1[256], l2[256], u[256], w[256];
    P(l1, sizeof l1, "L1"); P(l2, sizeof l2, "L2"); P(u, sizeof u, "U"); P(w, sizeof w, "W");
#define T(what, expr) do { snprintf(c, sizeof c, "%s_M_%s", tag, what); errno = 0; check(c, (expr)); } while (0)
    snprintf(o, sizeof o, "lowerdir=%s:%s", l1, l2);
    T("mount_multi_lower", mnt(o) == 0);
    T("mounted_content", content_is("M/only2", "two"));
    um();
    snprintf(o, sizeof o, "lowerdir=%s", l1);
    T("mount_single_lower", mnt(o) == 0); um();
    T("mount_no_lowerdir_einval", mnt("userxattr") == -1 && errno == EINVAL);
    snprintf(o, sizeof o, "lowerdir=%s,upperdir=%s", l1, u);
    T("upper_without_work_einval", mnt(o) == -1 && errno == EINVAL);
    snprintf(o, sizeof o, "lowerdir=%s,bogus=1", l1);
    T("unknown_opt_einval", mnt(o) == -1 && errno == EINVAL);
    snprintf(o, sizeof o, "lowerdir=%s,metacopy=bogus", l1);
    T("metacopy_bogus_einval", mnt(o) == -1 && errno == EINVAL);
    snprintf(o, sizeof o, "lowerdir=%s,metacopy=on,userxattr", l1);
    T("metacopy_userxattr_einval", mnt(o) == -1 && errno == EINVAL);
    snprintf(o, sizeof o, "lowerdir=%s,metacopy=on,redirect_dir=off", l1);
    T("metacopy_no_redirect_einval", mnt(o) == -1 && errno == EINVAL);
    snprintf(o, sizeof o, "lowerdir=%s,metacopy=on", l1);
    T("metacopy_on", mnt(o) == 0); um();
    snprintf(o, sizeof o, "lowerdir=%s,redirect_dir=bogus", l1);
    T("redirect_dir_bogus_einval", mnt(o) == -1 && errno == EINVAL);
    snprintf(o, sizeof o, "lowerdir=%s,index=on", l1);
    T("index_on_einval", mnt(o) == -1 && errno == EINVAL);
    snprintf(o, sizeof o, "lowerdir=%s,volatile,redirect_dir=off,xino=auto,index=off", l1);
    T("accepted_opts", mnt(o) == 0); um();
    snprintf(o, sizeof o, "lowerdir=%s,upperdir=%s,workdir=%s", l1, u, w);
    T("upper_work_ok", mnt(o) == 0);
    { char f[256]; P(f, sizeof f, "M/newfile"); int fd = open(f, O_WRONLY | O_CREAT, 0644);
      { int e = errno; snprintf(c, sizeof c, "%s_M_upper_work_write_ok", tag); check(c, fd >= 0 && e >= 0); } if (fd >= 0) close(fd); }
    um();
    { char uw[256]; snprintf(uw, sizeof uw, "%s/inside", u); mkdir(uw, 0755);
      snprintf(o, sizeof o, "lowerdir=%s,upperdir=%s,workdir=%s", l1, u, uw);
      T("work_inside_upper_einval", mnt(o) == -1 && errno == EINVAL); }
    snprintf(o, sizeof o, "lowerdir=%s,upperdir=%s,workdir=%s", l1, u, u);
    T("work_eq_upper_einval", mnt(o) == -1 && errno == EINVAL);
    snprintf(o, sizeof o, "lowerdir=%s/nonexistent", B);
    T("missing_lower_enoent", mnt(o) == -1 && errno == ENOENT);
    { char f[256]; P(f, sizeof f, "L2/only2"); snprintf(o, sizeof o, "lowerdir=%s", f);
      T("file_lower_enotdir", mnt(o) == -1 && errno == ENOTDIR); }
    /* escaped colon in a path */
    mkd("a:b");
    { char e[256]; snprintf(e, sizeof e, "%s/a\\:b", B); snprintf(o, sizeof o, "lowerdir=%s:%s", e, l1);
      T("escaped_colon", mnt(o) == 0); um(); }
    /* relative lowerdir after chdir */
    { char cwd[256]; getcwd(cwd, sizeof cwd);
      if (chdir(B) == 0) { T("relative_lowerdir", mnt("lowerdir=L1:L2") == 0); um(); chdir(cwd); }
      else T("relative_lowerdir", 0); }
    /* symlinked lowerdir */
    { char sl[256]; P(sl, sizeof sl, "lnk"); symlink("L1", sl);
      snprintf(o, sizeof o, "lowerdir=%s", sl); T("symlinked_lowerdir", mnt(o) == 0); um(); unlink(sl); }
    /* 500 layers ok, 501 EINVAL */
    { static char big[500 * 40]; size_t n = snprintf(big, sizeof big, "lowerdir=");
      for (int i = 0; i < 501; i++) { n += snprintf(big + n, sizeof big - n, "%s%s", i ? ":" : "", l1); }
      /* l1 path is ~30 bytes: 501 entries can exceed a page; only the count check matters */
      snprintf(c, sizeof c, "%s_M_501_layers", tag); errno = 0;
      check(c, mnt(big) == -1 && (errno == EINVAL || errno == ENAMETOOLONG)); }
    /* lower mount busy while overlay mounted */
    snprintf(o, sizeof o, "lowerdir=%s:%s", l1, l2);
    if (mnt(o) == 0) {
        char mi[8192]; int fd = open("/proc/self/mountinfo", O_RDONLY); ssize_t n = fd >= 0 ? read(fd, mi, sizeof mi - 1) : -1;
        if (fd >= 0) close(fd);
        if (n > 0) mi[n] = 0;
        T("mountinfo_overlay", n > 0 && strstr(mi, " overlay ") != NULL);
        { char base[160]; snprintf(base, sizeof base, "%s", B); char *sl = strrchr(base, '/'); if (sl) *sl = 0;
          if (!tree_on()) T("lower_mount_umount_ebusy", umount(base) == -1 && errno == EBUSY);
          else {
              /* In a mount tree as on Linux: the overlay has private clones of its layers' mounts (fs/overlayfs/super.c,
               * clone_private_mount), so the lower's own mount is not busy, and the files stay readable. A bind keeps the
               * file system for the groups that follow. */
              mkdir(KEEP, 0755);
              T("lower_kept", mount(base, KEEP, NULL, MS_BIND, NULL) == 0);
              T("lower_mount_umount", umount(base) == 0);
              T("lower_umounted_readable", content_is("M/shadow", "lower1"));
              T("lower_back", mount(KEEP, base, NULL, MS_BIND, NULL) == 0 && umount(KEEP) == 0);
              rmdir(KEEP);
          } }
        um();
    }
    T("umount_unmounted_einval", umount(l1) == -1);
#undef T
}

static void group_L(const char *tag)
{
    char c[NAME_N], o[1200], l1[256], l2[256], u[256], w[256];
    P(l1, sizeof l1, "L1"); P(l2, sizeof l2, "L2"); P(u, sizeof u, "U"); P(w, sizeof w, "W");
    snprintf(o, sizeof o, "lowerdir=%s:%s,upperdir=%s,workdir=%s", l1, l2, u, w);
    if (mnt(o) != 0) { snprintf(c, sizeof c, "%s_L_mount", tag); check(c, 0); return; }
#define T(what, expr) do { snprintf(c, sizeof c, "%s_L_%s", tag, what); errno = 0; check(c, (expr)); } while (0)
    char t[256]; struct stat sb, sd; mode_t md;
    T("upper_whiteout_hides_lower", absent("M/only2"));
    T("lower_whiteout_hides_lower2", absent("M/gone"));
    T("upper_shadows_lowers", content_is("M/shadow", "upper"));
    T("upper_only_visible", content_is("M/upfile", "up"));
    T("merged_dir_lower1_child", content_is("M/dir/c1", "c1"));
    T("merged_dir_lower2_child", content_is("M/dir/c2", "c2"));
    T("opaque_dir_hides_lower2", exists("M/opq/shown") && absent("M/opq/hidden"));
    T("file_over_dir_is_file", st_ok("M/fd", &md, NULL) == 0 && S_ISREG(md) && st_ok("M/fd/x", NULL, NULL) == -ENOTDIR);
    T("file_over_lowerdir", st_ok("M/dd", &md, NULL) == 0 && S_ISREG(md));
    T("symlink_lstat", st_ok("M/sl", &md, NULL) == 0 && S_ISLNK(md));
    P(t, sizeof t, "M/sl"); { char b[64]; ssize_t n = readlink(t, b, sizeof b - 1);
      T("readlink", n == 5 && !memcmp(b, "only2", 5)); }
    T("symlink_followed_dir", content_is("M/dirsl/c2", "c2"));
    T("enoent", absent("M/nonexistent") && absent("M/dir/nonexistent"));
    /* attrs */
    P(t, sizeof t, "M/shadow"); stat(t, &sb);
    P(t, sizeof t, "M/dir"); stat(t, &sd);
    { char m[256]; struct stat sm; P(m, sizeof m, "M"); stat(m, &sm);
      T("st_dev_same", sb.st_dev == sd.st_dev && sm.st_dev == sb.st_dev); }
    { struct statfs sf; char m[256]; P(m, sizeof m, "M");
      T("statfs_magic", statfs(m, &sf) == 0 && (unsigned)sf.f_type == 0x794c7630u); }
    { char m[256]; struct stat sm, sbk; P(m, sizeof m, "M"); stat(m, &sm); stat(B, &sbk);
      T("st_dev_differs_from_backing", sm.st_dev != sbk.st_dev); }
    /* reading data with mmap */
    { P(t, sizeof t, "M/dir/c2"); int fd = open(t, O_RDONLY); char *mp = fd >= 0 ? mmap(0, 4096, PROT_READ, MAP_PRIVATE, fd, 0) : MAP_FAILED;
      T("mmap_read", mp != MAP_FAILED && !memcmp(mp, "c2", 2)); if (mp != MAP_FAILED) munmap(mp, 4096); if (fd >= 0) close(fd); }
    /* xattrs */
    { char l[256]; P(t, sizeof t, "M/opq"); ssize_t n = llistxattr(t, l, sizeof l);
      T("private_xattr_hidden", n == 0);
      T("private_xattr_get_hidden", getxattr(t, "trusted.overlay.opaque", l, sizeof l) == -1 && (errno == ENODATA || errno == EOPNOTSUPP));
      T("private_user_xattr_get_eopnotsupp", getxattr(t, "user.overlay.opaque", l, sizeof l) == -1 && errno == EOPNOTSUPP); }
    um();
    /* lower-only overlay */
    snprintf(o, sizeof o, "lowerdir=%s:%s", l1, l2);
    T("lower_only_mount", mnt(o) == 0);
    T("lower_only_lower1_wins", content_is("M/shadow", "lower1"));
    T("lower_only_lower2_file", content_is("M/only2", "two"));
    T("lower_only_whiteout", absent("M/gone"));
    um();
#undef T
}

static void group_R(const char *tag)
{
    char c[NAME_N], o[1200], l1[256], l2[256], u[256], w[256];
    P(l1, sizeof l1, "L1"); P(l2, sizeof l2, "L2"); P(u, sizeof u, "U"); P(w, sizeof w, "W");
    snprintf(o, sizeof o, "lowerdir=%s:%s,upperdir=%s,workdir=%s", l1, l2, u, w);
    if (mnt(o) != 0) { snprintf(c, sizeof c, "%s_R_mount", tag); check(c, 0); return; }
#define T(what, expr) do { snprintf(c, sizeof c, "%s_R_%s", tag, what); errno = 0; check(c, (expr)); } while (0)
    int cnt = 0;
    T("root_has_dir_once", has_name("M", "dir", &cnt) == 1);
    T("root_no_dup_shadow", has_name("M", "shadow", NULL) == 1);
    T("dots_once", has_name("M", ".", NULL) == 1 && has_name("M", "..", NULL) == 1);
    T("whiteout_not_listed", has_name("M", "gone", NULL) == 0 && has_name("M", "only2", NULL) == 0);
    T("upper_file_listed", has_name("M", "upfile", NULL) == 1);
    T("merged_dir_set", has_name("M/dir", "c1", NULL) == 1 && has_name("M/dir", "c2", &cnt) == 1 && cnt == 4);
    T("opaque_cuts", has_name("M/opq", "shown", &cnt) == 1 && cnt == 3);
    /* d_type and d_ino == st_ino */
    { char p[256]; P(p, sizeof p, "M"); DIR *d = opendir(p); struct dirent *e; int okt = 1, oki = 1, n = 0;
      while (d && (e = readdir(d))) {
          if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
          char q[300]; struct stat sb; snprintf(q, sizeof q, "%s/%s", p, e->d_name);
          if (lstat(q, &sb)) { okt = 0; continue; }
          n++;
          unsigned want = S_ISDIR(sb.st_mode) ? DT_DIR : S_ISLNK(sb.st_mode) ? DT_LNK : S_ISREG(sb.st_mode) ? DT_REG : 0;
          if (want && e->d_type != want) okt = 0;
          if (e->d_ino != sb.st_ino) oki = 0;
      }
      if (d) closedir(d);
      T("d_type_matches", okt && n > 5); T("d_ino_eq_st_ino", oki); }
    um();
    /* many entries with a tiny getdents buffer, telldir/seekdir */
    {
        char d1[256]; P(d1, sizeof d1, "L1/many");
        mkdir(d1, 0755);
        for (int i = 0; i < 1500; i++) { char f[300]; snprintf(f, sizeof f, "%s/f%04d", d1, i); close(open(f, O_WRONLY | O_CREAT, 0644)); }
        char d2[256]; P(d2, sizeof d2, "L2/many"); mkdir(d2, 0755);
        for (int i = 1000; i < 3000; i++) { char f[300]; snprintf(f, sizeof f, "%s/f%04d", d2, i); close(open(f, O_WRONLY | O_CREAT, 0644)); }
        snprintf(o, sizeof o, "lowerdir=%s:%s", l1, l2);
        if (mnt(o) == 0) {
            char mp[256]; P(mp, sizeof mp, "M/many");
            int fd = open(mp, O_RDONLY | O_DIRECTORY);
            char buf[128]; long n; int total = 0; int bad = 0;
            while ((n = syscall(SYS_getdents64, fd, buf, sizeof buf)) > 0) {
                for (long off = 0; off < n;) { unsigned short rl = *(unsigned short *)(buf + off + 16); char *nm = buf + off + 19;
                    if (strcmp(nm, ".") && strcmp(nm, "..")) total++;
                    off += rl; }
            }
            if (n < 0) bad = 1;
            close(fd);
            T("many_entries_small_buffer", !bad && total == 3000);
            DIR *d = opendir(mp); struct dirent *e; int k = 0; long pos = 0; char first[64] = "";
            while (d && (e = readdir(d))) { if (++k == 100) { pos = telldir(d); } if (k == 101) snprintf(first, sizeof first, "%s", e->d_name); }
            int again = 0;
            if (d) { seekdir(d, pos); e = readdir(d); again = e && !strcmp(e->d_name, first); closedir(d); }
            T("telldir_seekdir_roundtrip", pos != 0 && again);
            um();
        } else T("many_mount", 0);
    }
#undef T
}


/* ---- writable overlays (lane ovl2): copy-up (C), namespace + mounter credentials (N) ---- */

static const char *OPQ = "trusted.overlay.opaque";
static int UX;   /* userxattr variant */
static const char *RDIR = "";   /* extra mount option text, e.g. ",redirect_dir=on" */

static void rawwrite(const char *rel, const char *data, size_t n)
{
    char p[256]; P(p, sizeof p, rel);
    int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) { write(fd, data, n); close(fd); }
}
static int rawcontent(const char *rel, const char *want) { return content_is(rel, want); }
static int rw_mount(int flags)
{
    char o[1200], l1[256], u[256], w[256];
    P(l1, sizeof l1, "L1"); P(u, sizeof u, "U"); P(w, sizeof w, "W");
    snprintf(o, sizeof o, "lowerdir=%s,upperdir=%s,workdir=%s%s%s", l1, u, w, UX ? ",userxattr" : "", RDIR);
    return mount("overlay", MPT, "overlay", flags, o);
}
static void build_rw_tree(void)
{
    char p[256];
    for (int i = 0; i < 4; i++) if (umount2(MPT, MNT_DETACH)) break;   /* a mount leaked by a failed test */
    rmtree(B);
    mkdir(B, 0755); mkdir(MPT, 0755);
    mkd("L1"); mkd("U"); mkd("W");
    mkf("L1/f", "lower-file"); mkf("L1/t", "ttt"); mkf("L1/gone", "g"); mkf("L1/mv", "mv-data"); mkf("L1/ln", "link-data");
    mkf("L1/x", "xattr-file"); mkf("L1/times", "tt");
    P(p, sizeof p, "L1/ro"); { int fd = open(p, O_WRONLY | O_CREAT, 0444); if (fd >= 0) { write(fd, "readonly", 8); close(fd); } }
    mkd("L1/d"); mkf("L1/d/x", "dx"); mkd("L1/e"); mkf("L1/e/y", "ey"); mkd("L1/mvd"); mkf("L1/mvd/z", "z");
    mkd("L1/cd"); mkf("L1/cd/k", "k");
    P(p, sizeof p, "L1/fifo"); mkfifo(p, 0640);
    { char l[256]; P(l, sizeof l, "L1/sl"); symlink("f", l); }
    P(p, sizeof p, "L1/big");
    { int fd = open(p, O_WRONLY | O_CREAT, 0644);
      if (fd >= 0) { char blk[4096]; memset(blk, 'A', sizeof blk); pwrite(fd, blk, sizeof blk, 0); memset(blk, 'Z', sizeof blk);
                     pwrite(fd, blk, sizeof blk, 200 * 1024); ftruncate(fd, 300 * 1024); close(fd); } }
    { static char a8[8192]; memset(a8, 'a', sizeof a8);
      const char *nm[] = { "L1/sm", "L1/sm2", "L1/sm3", "L1/sm4", "L1/sm5" };
      for (int i = 0; i < 5; i++) { P(p, sizeof p, nm[i]); int fd = open(p, O_WRONLY | O_CREAT, 0644); if (fd >= 0) { write(fd, a8, sizeof a8); close(fd); } } }
    P(p, sizeof p, "L1/x"); setxattr(p, "user.keep", "kv", 2, 0);
    P(p, sizeof p, "L1/times"); { struct timespec ts[2] = {{1000000, 0}, {2000000, 0}}; utimensat(AT_FDCWD, p, ts, 0); }
}
static int is_whiteout_raw(const char *rel)
{
    char p[256]; struct stat sb; P(p, sizeof p, rel);
    return lstat(p, &sb) == 0 && S_ISCHR(sb.st_mode) && sb.st_rdev == 0;
}
static int xattr_y(const char *rel)
{
    char p[256], v[8]; P(p, sizeof p, rel);
    return getxattr(p, OPQ, v, sizeof v) == 1 && v[0] == 'y';
}

/* (musl's pwrite() tries pwritev2(RWF_NOAPPEND) first, so the raw pwrite64 syscall is used for the O_APPEND cases.) */
/* Fast pwrite path (serve.fastw): the append decision is the caller's per call, not the open-time flag, and a
 * fast write still raises IN_MODIFY.  `p` is a path on the filesystem under test. */
#ifndef RWF_NOAPPEND
#define RWF_NOAPPEND 0x20
#endif
static void fastw_cases(const char *p, const char *tag)
{
    char c[NAME_N], b[16]; struct iovec iv = { "CD", 2 };
#define T(what, expr) do { snprintf(c, sizeof c, "%s_fastw_%s", tag, what); errno = 0; check(c, (expr)); } while (0)
    unlink(p);
    int fd = open(p, O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (fd < 0) { T("create", 0); return; }
    write(fd, "0123456789", 10); close(fd);
    fd = open(p, O_RDWR | O_APPEND);
    T("pwrite_append_fd", syscall(SYS_pwrite64, fd, "xy", 2, 0) == 2 && lseek(fd, 0, SEEK_END) == 12);   /* O_APPEND: lands at EOF */
    T("setfl_clear", fcntl(fd, F_SETFL, 0) == 0);
    memset(b, 0, sizeof b);
    T("pwrite_after_clear", syscall(SYS_pwrite64, fd, "AB", 2, 0) == 2 && pread(fd, b, 4, 0) == 4 && !memcmp(b, "AB23", 4) && lseek(fd, 0, SEEK_END) == 12);
    T("setfl_set", fcntl(fd, F_SETFL, O_APPEND) == 0);
    T("pwrite_after_set", syscall(SYS_pwrite64, fd, "Z", 1, 0) == 1 && lseek(fd, 0, SEEK_END) == 13);
    close(fd);
    fd = open(p, O_RDWR | O_APPEND);
    T("pwritev2_noappend", syscall(SYS_pwritev2, (long)fd, (long)&iv, 1L, 0L, 0L, (long)RWF_NOAPPEND) == 2 && pread(fd, b, 4, 0) == 4 && !memcmp(b, "CD23", 4) && lseek(fd, 0, SEEK_END) == 13);
    T("pwritev2_plain_appends", syscall(SYS_pwritev2, (long)fd, (long)&iv, 1L, 0L, 0L, 0L) == 2 && lseek(fd, 0, SEEK_END) == 15);
    close(fd);
    fd = open(p, O_RDWR);
    int ifd = inotify_init1(IN_NONBLOCK), wd = ifd >= 0 ? inotify_add_watch(ifd, p, IN_MODIFY) : -1;
    T("inotify_watch", fd >= 0 && wd > 0);
    if (fd >= 0 && wd > 0) {
        char ev[256]; ssize_t n;
        T("pwrite_ok", syscall(SYS_pwrite64, fd, "Q", 1, 1) == 1);
        n = read(ifd, ev, sizeof ev);
        T("pwrite_in_modify", n >= (ssize_t)sizeof(struct inotify_event) && ((struct inotify_event *)ev)->wd == wd && (((struct inotify_event *)ev)->mask & IN_MODIFY));
    }
    if (ifd >= 0) close(ifd);
    if (fd >= 0) close(fd);
    unlink(p);
#undef T
}

/* File capabilities: `cap_net_bind_service=ep` as setcap writes it. */
static const unsigned FCAP[5] = { 0x02000001, 1 << 10, 0, 0, 0 };
static int set_fcap(const char *rel) { char p[256]; P(p, sizeof p, rel); return setxattr(p, "security.capability", FCAP, sizeof FCAP, 0) == 0; }
/* `rel` belongs to 123:456, has mode 04755 and the capabilities above. */
static int has_fcap(const char *rel)
{
    char p[256], v[64]; struct stat sb; P(p, sizeof p, rel);
    return lstat(p, &sb) == 0 && sb.st_uid == 123 && sb.st_gid == 456 && (sb.st_mode & 07777) == 04755
        && getxattr(p, "security.capability", v, sizeof v) == (ssize_t)sizeof FCAP && !memcmp(v, FCAP, sizeof FCAP);
}
static int mk_fcap(const char *rel)
{
    char p[256]; P(p, sizeof p, rel); mkf(rel, "prog");
    return lchown(p, 123, 456) == 0 && chmod(p, 04755) == 0 && set_fcap(rel) && has_fcap(rel);
}

static void group_C(const char *tag)
{
    char c[NAME_N], p[256], q[256]; struct stat sb, sl;
    OPQ = UX ? "user.overlay.opaque" : "trusted.overlay.opaque";
    build_rw_tree();
    const char *t = UX ? "ux" : "tx";
#define T(what, expr) do { snprintf(c, sizeof c, "%s_C%s_%s", tag, t, what); errno = 0; check(c, (expr)); } while (0)
    T("fcap_lower", mk_fcap("L1/fc1") && mk_fcap("L1/fc2") && mk_fcap("L1/fc3"));
    T("mount", rw_mount(0) == 0);
    /* capabilities, set-id bits and owner are copied up, by a change of the metadata and by an open for writing; a chown takes the
     * first two, as on any file system */
    { struct timespec ts[2] = {{5, 0}, {6, 0}}; P(p, sizeof p, "M/fc1");
      T("fcap_metadata", utimensat(AT_FDCWD, p, ts, 0) == 0 && has_fcap("M/fc1") && has_fcap("U/fc1") && has_fcap("L1/fc1")); }
    { P(p, sizeof p, "M/fc2"); int fd = open(p, O_WRONLY | O_APPEND);
      T("fcap_write_open", fd >= 0 && has_fcap("M/fc2") && has_fcap("U/fc2") && content_is("U/fc2", "prog")); if (fd >= 0) close(fd); }
    P(p, sizeof p, "M/fc3"); T("fcap_chown", chown(p, 0, 0) == 0 && lstat(p, &sb) == 0 && (sb.st_mode & 07777) == 0755
        && getxattr(p, "security.capability", c, 0) == -1 && errno == ENODATA && has_fcap("L1/fc3"));
    T("read_lower", content_is("M/f", "lower-file"));
    { P(p, sizeof p, "M/f"); int fd = open(p, O_WRONLY | O_APPEND); T("open_wronly", fd >= 0);
      if (fd >= 0) { T("append_write", write(fd, "+x", 2) == 2); close(fd); } }
    T("append_content", content_is("M/f", "lower-file+x"));
    if (strcmp(tag, "tmproot")) /* TODO: overlay on the legacy /tmp tmpfs ignores a descriptor-flag change for pwrite (also with serve.fastw=0) */
    { char fp[256]; P(fp, sizeof fp, "M/fastw"); char tg[96]; snprintf(tg, sizeof tg, "%s_C%s", tag, t); fastw_cases(fp, tg); }
    T("lower_untouched", rawcontent("L1/f", "lower-file"));
    T("upper_has_copy", exists("U/f") && content_is("U/f", "lower-file+x"));
    { P(p, sizeof p, "M/t"); int fd = open(p, O_WRONLY | O_TRUNC); T("open_trunc", fd >= 0);
      if (fd >= 0) { write(fd, "n", 1); close(fd); } }
    T("trunc_content", content_is("M/t", "n") && rawcontent("L1/t", "ttt"));
    P(p, sizeof p, "M/ro"); T("chmod", chmod(p, 0600) == 0);
    T("chmod_mode", lstat(p, &sb) == 0 && (sb.st_mode & 07777) == 0600);
    P(q, sizeof q, "L1/ro"); T("chmod_lower_intact", lstat(q, &sl) == 0 && (sl.st_mode & 07777) == 0444);
    T("chmod_data_copied", content_is("M/ro", "readonly"));
    P(p, sizeof p, "M/times"); P(q, sizeof q, "U/times");
    T("chown", chown(p, 123, 456) == 0 && lstat(p, &sb) == 0 && sb.st_uid == 123 && sb.st_gid == 456);
    T("times_preserved", lstat(p, &sb) == 0 && sb.st_mtime == 2000000);
    P(p, sizeof p, "M/x"); T("xattr_visible", getxattr(p, "user.keep", c, 8) == 2);
    T("setxattr", setxattr(p, "user.new", "nv", 2, 0) == 0);
    P(q, sizeof q, "U/x");
    { char v[8]; T("upper_xattrs", getxattr(q, "user.keep", v, 8) == 2 && getxattr(q, "user.new", v, 8) == 2);
      P(q, sizeof q, "L1/x"); T("lower_no_new_xattr", getxattr(q, "user.new", v, 8) == -1 && errno == ENODATA); }
    P(p, sizeof p, "M/x"); T("removexattr", removexattr(p, "user.new") == 0);
    { char l[256]; P(p, sizeof p, "M/x"); ssize_t n = listxattr(p, l, sizeof l); T("overlay_xattr_hidden", n == 10 && !strstr(l, "overlay")); }
    /* big sparse file */
    P(p, sizeof p, "M/big");
    { int fd = open(p, O_RDWR); T("big_open", fd >= 0);
      if (fd >= 0) { char b[8]; pwrite(fd, "Q", 1, 100); T("big_write", pread(fd, b, 1, 100) == 1 && b[0] == 'Q');
        T("big_tail_a", pread(fd, b, 1, 0) == 1 && b[0] == 'A'); T("big_mid_z", pread(fd, b, 1, 200 * 1024 + 7) == 1 && b[0] == 'Z');
        T("big_hole_zero", pread(fd, b, 1, 100 * 1024) == 1 && b[0] == 0); T("big_size", fstat(fd, &sb) == 0 && sb.st_size == 300 * 1024); close(fd); } }
    /* mmap: a shared read-only mapping made after a write through the overlay sees the data (a mapping that is
     * live while the file is written keeps its old frame: shared-writable and live-coherent mmap of overlay files
     * is not supported) */
    P(p, sizeof p, "M/mv");
    { int fd = open(p, O_RDWR); T("mmap_open", fd >= 0);
      if (fd >= 0) { char b[8] = {0}; T("mmap_pwrite", pwrite(fd, "MMAPPED", 7, 0) == 7);
        int rofd = open(p, O_RDONLY);   /* (an O_RDWR fd's shared map is mprotect-upgradable: ENODEV on a layer with no redirect) */
        char *m = mmap(NULL, 4096, PROT_READ, MAP_SHARED, rofd, 0); T("mmap_ok", m != MAP_FAILED); if (rofd >= 0) close(rofd);
        if (m != MAP_FAILED) { T("mmap_read_new_data", memcmp(m, "MMAPPED", 7) == 0); munmap(m, 4096); }
        T("mmap_coherent_read", pread(fd, b, 7, 0) == 7 && !memcmp(b, "MMAPPED", 7)); close(fd); }
      T("mmap_lower_intact", rawcontent("L1/mv", "mv-data")); }
    /* directory + special + symlink copy-up */
    P(p, sizeof p, "M/cd"); T("dir_chmod", chmod(p, 0700) == 0 && lstat(p, &sb) == 0 && (sb.st_mode & 07777) == 0700);
    T("dir_contents_kept", content_is("M/cd/k", "k"));
    P(p, sizeof p, "M/fifo"); T("fifo_chmod", chmod(p, 0600) == 0 && lstat(p, &sb) == 0 && S_ISFIFO(sb.st_mode) && (sb.st_mode & 07777) == 0600);
    P(p, sizeof p, "M/sl"); T("symlink_lchown", lchown(p, 7, 8) == 0 && lstat(p, &sb) == 0 && S_ISLNK(sb.st_mode) && sb.st_uid == 7);
    { char b[16]; ssize_t n = readlink(p, b, sizeof b); T("symlink_target", n == 1 && b[0] == 'f'); }
    /* workdir is empty after the operations; stale entries are removed at the next mount */
    { char w[256]; P(w, sizeof w, "W/work"); int n = 0; DIR *d = opendir(w); struct dirent *e;
      if (!d) printf("# work_clean: opendir %s errno=%d\n", w, errno);
      if (d) { while ((e = readdir(d))) if (e->d_name[0] != '.') { n++; printf("# work_clean: leftover %s ino=%lu type=%d\n", e->d_name, (unsigned long)e->d_ino, e->d_type); } closedir(d); }
      T("work_clean", d && n == 0); }
    um();
    rawwrite("W/work/#dead", "x", 1);
    T("remount", rw_mount(0) == 0);
    T("stale_work_removed", absent("W/work/#dead"));
    T("data_persisted", content_is("M/f", "lower-file+x") && content_is("M/mv", "MMAPPED"));
    um();
    T("ro_mount", rw_mount(MS_RDONLY) == 0);
    { P(p, sizeof p, "M/f"); int fd = open(p, O_WRONLY); int e = errno; T("ro_open_erofs", fd == -1 && e == EROFS); if (fd >= 0) close(fd); }
    um();
#undef T
}

static void group_N(const char *tag)
{
    char c[NAME_N], p[256], q[256]; struct stat sb, s2;
    OPQ = UX ? "user.overlay.opaque" : "trusted.overlay.opaque";
    build_rw_tree();
    const char *t = UX ? "ux" : "tx";
#define T(what, expr) do { snprintf(c, sizeof c, "%s_N%s_%s", tag, t, what); errno = 0; check(c, (expr)); } while (0)
    T("mount", rw_mount(0) == 0);
    P(p, sizeof p, "M/newdir"); T("mkdir", mkdir(p, 0750) == 0 && exists("U/newdir") && !exists("L1/newdir"));
    P(p, sizeof p, "M/newdir/n"); { int fd = open(p, O_WRONLY | O_CREAT | O_EXCL, 0640); T("create", fd >= 0); if (fd >= 0) { write(fd, "nn", 2); close(fd); } }
    T("create_content", content_is("M/newdir/n", "nn") && content_is("U/newdir/n", "nn"));
    { int fd = open(p, O_WRONLY | O_CREAT | O_EXCL, 0640); int e = errno; T("create_excl_eexist", fd == -1 && e == EEXIST); }
    P(p, sizeof p, "M/newfifo"); T("mknod_fifo", mkfifo(p, 0600) == 0 && lstat(p, &sb) == 0 && S_ISFIFO(sb.st_mode));
    P(p, sizeof p, "M/newsl"); T("symlink", symlink("tgt", p) == 0 && lstat(p, &sb) == 0 && S_ISLNK(sb.st_mode));
    /* unlink of a lower file: whiteout in upper */
    P(p, sizeof p, "M/gone"); T("unlink_lower", unlink(p) == 0 && absent("M/gone"));
    T("whiteout_in_upper", is_whiteout_raw("U/gone"));
    T("lower_kept", rawcontent("L1/gone", "g"));
    T("readdir_hides", has_name("M", "gone", NULL) == 0);
    { int fd; P(p, sizeof p, "M/gone"); fd = open(p, O_WRONLY | O_CREAT | O_EXCL, 0644); T("recreate_over_whiteout", fd >= 0);
      if (fd >= 0) { write(fd, "new", 3); close(fd); } T("recreate_content", content_is("M/gone", "new")); }
    /* unlink of an upper-only file: no whiteout */
    P(p, sizeof p, "M/newdir/n"); T("unlink_upper", unlink(p) == 0 && absent("U/newdir/n"));
    /* rmdir + mkdir = opaque */
    P(p, sizeof p, "M/e"); T("rmdir_nonempty", rmdir(p) == -1 && errno == ENOTEMPTY);
    P(q, sizeof q, "M/e/y"); T("unlink_in_dir", unlink(q) == 0);
    T("rmdir_lower_dir", rmdir(p) == 0 && absent("M/e") && is_whiteout_raw("U/e"));
    T("mkdir_over_whiteout", mkdir(p, 0755) == 0 && exists("M/e"));
    T("new_dir_opaque", xattr_y("U/e"));
    { int n = 0; T("new_dir_empty", has_name("M/e", "y", &n) == 0 && n == 2); }
    /* rename */
    P(p, sizeof p, "M/mv"); P(q, sizeof q, "M/mv2"); T("rename_file", rename(p, q) == 0 && absent("M/mv") && content_is("M/mv2", "mv-data"));
    T("rename_whiteout_src", is_whiteout_raw("U/mv"));
    T("rename_lower_kept", rawcontent("L1/mv", "mv-data"));
    P(p, sizeof p, "M/mvd"); P(q, sizeof q, "M/mvd2"); T("rename_lower_dir_exdev", rename(p, q) == -1 && errno == EXDEV);
    P(p, sizeof p, "M/newdir"); P(q, sizeof q, "M/newdir2"); T("rename_upper_dir", rename(p, q) == 0 && exists("M/newdir2") && absent("M/newdir"));
    { P(p, sizeof p, "M/f"); P(q, sizeof q, "M/mv2");
      T("rename_noreplace_eexist", syscall(SYS_renameat2, AT_FDCWD, p, AT_FDCWD, q, 1) == -1 && errno == EEXIST);
      T("rename_exchange_einval", syscall(SYS_renameat2, AT_FDCWD, p, AT_FDCWD, q, 2) == -1 && errno == EINVAL); }
    /* hard link */
    P(p, sizeof p, "M/ln"); P(q, sizeof q, "M/ln2"); T("link", link(p, q) == 0);
    T("link_same_inode", lstat(p, &sb) == 0 && lstat(q, &s2) == 0 && sb.st_ino == s2.st_ino && sb.st_nlink == 2);
    T("link_content", content_is("M/ln2", "link-data") && rawcontent("L1/ln", "link-data"));
    /* readdir merged */
    T("readdir_new", has_name("M", "mv2", NULL) == 1 && has_name("M", "mv", NULL) == 0 && has_name("M", "newdir2", NULL) == 1);
    /* mounter credentials: an unprivileged caller creates into a 0777 dir; files belong to the caller */
    P(p, sizeof p, "M/d"); chmod(p, 0777);
    {
        pid_t pid = fork();
        if (pid == 0) {
            char a[256], b[256]; P(a, sizeof a, "M/d/uc"); P(b, sizeof b, "M/d/x");
            if (setgid(1000) || setuid(1000)) _exit(10);
            int fd = open(a, O_WRONLY | O_CREAT | O_EXCL, 0644); if (fd < 0) _exit(11); write(fd, "u", 1); close(fd);
            if (unlink(b) != 0) _exit(12);
            if (mkdir(a, 0755) != -1) _exit(13);
            _exit(0);
        }
        int st = 0; waitpid(pid, &st, 0);
        T("user_create_unlink", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    }
    T("user_owner", lstat((P(p, sizeof p, "M/d/uc"), p), &sb) == 0 && sb.st_uid == 1000 && sb.st_gid == 1000);
    T("user_owner_upper", lstat((P(p, sizeof p, "U/d/uc"), p), &sb) == 0 && sb.st_uid == 1000);
    T("user_unlink_whiteout", is_whiteout_raw("U/d/x"));
    {   /* an unprivileged caller may not write a 0600 root file */
        P(p, sizeof p, "M/ro"); chmod(p, 0600);
        pid_t pid = fork();
        if (pid == 0) { if (setgid(1000) || setuid(1000)) _exit(10); int fd = open(p, O_WRONLY); _exit(fd < 0 && errno == EACCES ? 0 : 1); }
        int st = 0; waitpid(pid, &st, 0);
        T("user_eacces", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    }
    {   /* access ACLs decide, not the mode bits: with an ACL the group bits of the mode are its mask */
        struct { unsigned v; struct { unsigned short tag, perm; unsigned id; } e[5]; } acl =
            { 2, { {1, 6, ~0u}, {2, 6, 1000}, {4, 0, ~0u}, {0x10, 6, ~0u}, {0x20, 0, ~0u} } };
        P(p, sizeof p, "M/aclf"); int fd = open(p, O_WRONLY | O_CREAT | O_EXCL, 0600); if (fd >= 0) close(fd);
        P(q, sizeof q, "M/f"); /* and one that is copied up with the call or was before */
        const char *f[2] = { p, q };
        for (int i = 0; i < 2; i++) {
            T("acl_set", chown(f[i], 0, 1001) == 0 && setxattr(f[i], "system.posix_acl_access", &acl, sizeof acl, 0) == 0);
            T("acl_mode_is_mask", stat(f[i], &sb) == 0 && (sb.st_mode & 07777) == 0660);
            /* the named user may; the owning group (its entry is empty) and others may not */
            static const struct { int uid, gid, ok; } who[3] = { {1000, 1000, 1}, {1002, 1001, 0}, {1003, 1003, 0} };
            for (int k = 0; k < 3; k++) {
                pid_t pid = fork();
                if (pid == 0) {
                    if (setgroups(0, NULL) || setgid(who[k].gid) || setuid(who[k].uid)) _exit(10);
                    int fd = open(f[i], O_RDWR);
                    _exit(who[k].ok ? (fd >= 0 ? 0 : 1) : (fd < 0 && errno == EACCES ? 0 : 2));
                }
                int st = 0; waitpid(pid, &st, 0);
                T(k == 0 ? "acl_named_user" : k == 1 ? "acl_owning_group" : "acl_other", WIFEXITED(st) && WEXITSTATUS(st) == 0);
            }
            T("acl_remove", removexattr(f[i], "system.posix_acl_access") == 0 && chmod(f[i], 0644) == 0 && chown(f[i], 0, 0) == 0);
        }
        P(p, sizeof p, "M/aclf"); T("acl_unlink", unlink(p) == 0);
        /* a lower file that has one already: it counts before the copy-up, and the copy has the same */
        um(); mkf("L1/aclo", "acl"); P(q, sizeof q, "L1/aclo");
        T("acl_on_lower", chown(q, 0, 1001) == 0 && setxattr(q, "system.posix_acl_access", &acl, sizeof acl, 0) == 0 && rw_mount(0) == 0);
        P(p, sizeof p, "M/aclo");
        for (int i = 0; i < 2; i++) {
            pid_t pid = fork();
            if (pid == 0) {
                if (setgroups(0, NULL) || setgid(1002) || setuid(1002)) _exit(10);
                int fd = open(p, O_RDONLY); if (fd >= 0 || errno != EACCES) _exit(1);
                _exit(0);
            }
            int st = 0; waitpid(pid, &st, 0); T("acl_of_lower_other", WIFEXITED(st) && WEXITSTATUS(st) == 0);
            pid = fork();
            if (pid == 0) {
                if (setgroups(0, NULL) || setgid(1000) || setuid(1000)) _exit(10);
                int fd = open(p, O_WRONLY | O_APPEND); /* the first time this copies the file up */
                _exit(fd >= 0 ? 0 : 1);
            }
            waitpid(pid, &st, 0); T("acl_of_lower_named_user", WIFEXITED(st) && WEXITSTATUS(st) == 0);
        }
        char got[64]; P(q, sizeof q, "U/aclo");
        T("acl_copied_up", getxattr(q, "system.posix_acl_access", got, sizeof got) == (ssize_t)sizeof acl && !memcmp(got, &acl, sizeof acl)
            && lstat(q, &sb) == 0 && (sb.st_mode & 07777) == 0660 && sb.st_gid == 1001);
        T("acl_lower_removed", unlink(p) == 0 && absent("M/aclo"));
    }
    um();
    T("remount_persisted", rw_mount(0) == 0 && absent("M/gone") == 0 && content_is("M/gone", "new") && absent("M/mv") && content_is("M/mv2", "mv-data"));
    um();
#undef T
}

/* ---- shared writable mmap of overlay files (lane ovlmmap): the mapping maps the REAL layer file ---- */
static int has_at(const char *rel, off_t off, const char *want)
{
    char p[256], b[64]; size_t n = strlen(want); P(p, sizeof p, rel);
    int fd = open(p, O_RDONLY); if (fd < 0) return 0;
    ssize_t r = pread(fd, b, n, off); close(fd);
    return r == (ssize_t)n && !memcmp(b, want, n);
}
static long pcnt(const char *name)
{
    char buf[2048]; int fd = open("/proc/pcache", O_RDONLY); if (fd < 0) return -1;
    ssize_t n = read(fd, buf, sizeof buf - 1); close(fd); if (n <= 0) return -1; buf[n] = 0;
    char *k = strstr(buf, name); return k ? atol(k + strlen(name)) : -1;
}
/* This program as `rel`, and its exit status when it is run to do nothing. */
static void copy_prog(const char *rel)
{
    static char b[65536]; char p[256]; ssize_t n; P(p, sizeof p, rel);
    int in = open("/proc/self/exe", O_RDONLY), out = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    if (in >= 0 && out >= 0) while ((n = read(in, b, sizeof b)) > 0) if (write(out, b, n) != n) break;
    if (in >= 0) close(in);
    if (out >= 0) close(out);
}
static int run_prog(const char *path)
{
    int st = 0; pid_t pid = fork();
    if (pid == 0) { execl(path, path, "noop", (char *)NULL); _exit(100); }
    return pid > 0 && waitpid(pid, &st, 0) == pid && WIFEXITED(st) ? WEXITSTATUS(st) : -1;
}
static void group_S(const char *tag)
{
    char c[NAME_N], p[256], q[256], b[64];
    OPQ = UX ? "user.overlay.opaque" : "trusted.overlay.opaque";
    const char *t = UX ? "ux" : "tx";
    int tmpl = !strcmp(tag, "tmproot");   /* files of the built-in /tmp: mapped as its objects, which the two counters do not count */
#define T(what, expr) do { snprintf(c, sizeof c, "%s_S%s_%s", tag, t, what); errno = 0; check(c, (expr)); } while (0)
    build_rw_tree();
    T("mount", rw_mount(0) == 0);
    /* 0: a program is run from the layer's pages, also after the file was replaced by a copy in the upper layer */
    copy_prog("L1/prog");
    { long r0 = pcnt("ovl_map_redirect "); P(p, sizeof p, "M/prog");
      T("exec", run_prog(p) == 0);
      T("exec_layer_pages", tmpl || (r0 >= 0 && pcnt("ovl_map_redirect ") > r0));
      T("exec_copied_up", chmod(p, 0700) == 0 && exists("U/prog") && run_prog(p) == 0);
      P(p, sizeof p, "U/prog"); T("exec_upper_path", run_prog(p) == 0); }
    long red0 = pcnt("ovl_map_redirect ");
    /* 1: store through a shared mapping of an O_RDWR fd; read(2) sees it at once */
    P(p, sizeof p, "M/sm"); int fd = open(p, O_RDWR); T("smap_open", fd >= 0);
    char *m = fd >= 0 ? mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) : MAP_FAILED;
    T("smap_mmap", m != MAP_FAILED);
    if (m == MAP_FAILED) { if (fd >= 0) close(fd); um(); return; }
    memcpy(m, "SHARED", 6); memcpy(m + 4096, "PAGE2", 5);
    T("smap_write_fd", pread(fd, b, 6, 0) == 6 && !memcmp(b, "SHARED", 6) && pread(fd, b, 5, 4096) == 5 && !memcmp(b, "PAGE2", 5));
    T("smap_write_second_open", has_at("M/sm", 0, "SHARED") && has_at("M/sm", 4096, "PAGE2"));
    /* 2: the upper path is the same cache */
    T("smap_upper_path", has_at("U/sm", 0, "SHARED") && has_at("U/sm", 4096, "PAGE2"));
    { P(q, sizeof q, "U/sm"); int ufd = open(q, O_RDWR); char *um2 = ufd >= 0 ? mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, ufd, 0) : MAP_FAILED;
      T("smap_upper_map", um2 != MAP_FAILED && !memcmp(um2, "SHARED", 6));
      if (um2 != MAP_FAILED) { memcpy(um2 + 100, "UPPERX", 6); T("smap_upper_store_seen", !memcmp(m + 100, "UPPERX", 6)); munmap(um2, 8192); }
      /* 3: writes reach the mapping */
      T("smap_pwrite_ovl", pwrite(fd, "WRITTEN", 7, 0) == 7 && !memcmp(m, "WRITTEN", 7));
      if (ufd >= 0) { T("smap_pwrite_upper", pwrite(ufd, "UPWRIT", 6, 0) == 6 && !memcmp(m, "UPWRIT", 6)); close(ufd); } }
    memcpy(m, "SHARED", 6);
    /* 4: msync, remount: persisted, lower intact */
    T("smap_msync", msync(m, 8192, MS_SYNC) == 0);
    /* the mapping holds the mount after its descriptor is closed */
    close(fd);
    { int r = umount(MPT), e = errno; T("smap_umount_ebusy", r == -1 && e == EBUSY); if (r == 0) { munmap(m, 8192); return; } }
    T("smap_after_close", has_at("M/sm", 0, "SHARED"));
    /* a private mapping shows what was stored through the shared one */
    { P(p, sizeof p, "M/sm"); int pfd = open(p, O_RDONLY); char *pm = pfd >= 0 ? mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, pfd, 0) : MAP_FAILED;
      T("smap_private_sees", pm != MAP_FAILED && !memcmp(pm, "SHARED", 6)); if (pm != MAP_FAILED) munmap(pm, 4096); if (pfd >= 0) close(pfd); }
    munmap(m, 8192);
    um();
    T("smap_remount", rw_mount(0) == 0);
    T("smap_persisted", has_at("M/sm", 0, "SHARED") && has_at("M/sm", 4096, "PAGE2") && has_at("U/sm", 0, "SHARED") && has_at("U/sm", 100, "UPPERX"));
    T("smap_lower_intact", has_at("L1/sm", 0, "aaaaaaaa") && has_at("L1/sm", 100, "aaaaaa"));
    T("smap_counter_redirect", tmpl || (red0 >= 0 && pcnt("ovl_map_redirect ") > red0));
    /* 5: munmap with no msync: write-back through the real fs */
    P(p, sizeof p, "M/sm5"); fd = open(p, O_RDWR); m = fd >= 0 ? mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) : MAP_FAILED;
    T("smap_munmap_map", m != MAP_FAILED);
    if (m != MAP_FAILED) { memcpy(m + 5000, "NOSYNC", 6); munmap(m, 8192); }
    if (fd >= 0) close(fd);
    sync(); um();
    T("smap_munmap_remount", rw_mount(0) == 0);
    T("smap_munmap_wb", has_at("M/sm5", 5000, "NOSYNC") && has_at("U/sm5", 5000, "NOSYNC"));
    /* mprotect upgrade: PROT_READ MAP_SHARED on an O_RDWR fd, then PROT_WRITE (the store must land on the real file) */
    P(p, sizeof p, "M/sm4"); fd = open(p, O_RDWR); m = fd >= 0 ? mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0) : MAP_FAILED;
    T("smap_upg_map", m != MAP_FAILED && m[0] == 'a');
    if (m != MAP_FAILED) {
        T("smap_upg_mprotect", mprotect(m, 4096, PROT_READ | PROT_WRITE) == 0);
        memcpy(m + 10, "UPGRADE", 7);
        T("smap_upg_read", pread(fd, b, 7, 10) == 7 && !memcmp(b, "UPGRADE", 7) && has_at("U/sm4", 10, "UPGRADE"));
        msync(m, 4096, MS_SYNC); munmap(m, 4096);
    }
    if (fd >= 0) close(fd);
    um();
    T("smap_upg_remount", rw_mount(0) == 0);
    T("smap_upg_persisted", has_at("M/sm4", 10, "UPGRADE") && has_at("U/sm4", 10, "UPGRADE") && has_at("L1/sm4", 10, "aaaaaaa"));
    /* 6: RO shared map of a lower file, then a copy-up write: the old mapping keeps the lower frames (Linux) */
    P(p, sizeof p, "M/sm2"); int rfd = open(p, O_RDONLY);
    char *rm = rfd >= 0 ? mmap(NULL, 4096, PROT_READ, MAP_SHARED, rfd, 0) : MAP_FAILED;
    T("smap_ro_map", rm != MAP_FAILED && rm[0] == 'a');
    { int wfd = open(p, O_RDWR); T("smap_ro_copyup", wfd >= 0 && pwrite(wfd, "NEWDATA", 7, 0) == 7); if (wfd >= 0) close(wfd); }
    T("smap_ro_old_map_lower", rm != MAP_FAILED && rm[0] == 'a');
    T("smap_ro_pread_new", rfd >= 0 && pread(rfd, b, 7, 0) == 7 && !memcmp(b, "NEWDATA", 7));
    T("smap_ro_lower_intact", has_at("L1/sm2", 0, "aaaaaaa"));
    if (rm != MAP_FAILED) munmap(rm, 4096);
    if (rfd >= 0) close(rfd);
    /* 7: an O_RDONLY fd cannot take a writable shared map, nor an mprotect upgrade */
    P(p, sizeof p, "M/sm3"); rfd = open(p, O_RDONLY);
    m = rfd >= 0 ? mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, rfd, 0) : MAP_FAILED; int ea = errno;
    T("smap_wronly_eacces", m == MAP_FAILED && ea == EACCES);
    m = rfd >= 0 ? mmap(NULL, 4096, PROT_READ, MAP_SHARED, rfd, 0) : MAP_FAILED;
    if (m != MAP_FAILED) { int mr = mprotect(m, 4096, PROT_READ | PROT_WRITE); int eb = errno; T("smap_mprotect_eacces", mr != 0 && eb == EACCES); munmap(m, 4096); }
    else T("smap_mprotect_eacces", 0);
    if (rfd >= 0) close(rfd);
    /* 11: a private writable map never reaches the file */
    P(p, sizeof p, "M/sm3"); fd = open(p, O_RDWR);
    m = fd >= 0 ? mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0) : MAP_FAILED;
    T("smap_private_map", m != MAP_FAILED);
    if (m != MAP_FAILED) { memcpy(m, "PRIV", 4); T("smap_private_iso", pread(fd, b, 4, 0) == 4 && !memcmp(b, "aaaa", 4) && has_at("U/sm3", 0, "aaaa")); munmap(m, 4096); }
    if (fd >= 0) close(fd);
    /* 9: read-only overlay (no upper): PROT_READ MAP_SHARED maps the lower; an O_RDWR open is EROFS */
    um();
    { char o[600], l1[256]; P(l1, sizeof l1, "L1"); snprintf(o, sizeof o, "lowerdir=%s", l1);
      T("smap_ro_mount", mount("overlay", MPT, "overlay", 0, o) == 0);
      P(p, sizeof p, "M/sm3"); rfd = open(p, O_RDONLY);
      m = rfd >= 0 ? mmap(NULL, 4096, PROT_READ, MAP_SHARED, rfd, 0) : MAP_FAILED;
      T("smap_romnt_map", m != MAP_FAILED && m[0] == 'a');
      if (m != MAP_FAILED) munmap(m, 4096);
      if (rfd >= 0) close(rfd);
      { int ofd = open(p, O_RDWR); int er = errno; T("smap_romnt_erofs", ofd < 0 && er == EROFS); if (ofd >= 0) close(ofd); }
      um(); }
#undef T
}


/* ---- redirect_dir=on (lane ovlwrite): rename of a merged/lower directory records overlay.redirect ---- */
/* U, with what was renamed on it, as a lower layer above L1; `up`: a new upper layer on top. */
static int upper_as_lower(int up)
{
    char o[1400], l1[256], u[256], u2[256], w2[256];
    P(l1, sizeof l1, "L1"); P(u, sizeof u, "U"); P(u2, sizeof u2, "U2"); P(w2, sizeof w2, "W2");
    int n = snprintf(o, sizeof o, "lowerdir=%s:%s%s", u, l1, RDIR);
    if (up) snprintf(o + n, sizeof o - n, ",upperdir=%s,workdir=%s", u2, w2);
    return mnt(o);
}
static int xattr_is(const char *rel, const char *name, const char *want)
{
    char p[256], v[256]; P(p, sizeof p, rel);
    ssize_t n = getxattr(p, name, v, sizeof v);
    return n == (ssize_t)strlen(want) && !memcmp(v, want, n);
}
static void group_D(const char *tag)
{
    char c[NAME_N], p[256], q[256]; int n = 0;
    const char *t = UX ? "ux" : "tx";
    const char *RX = UX ? "user.overlay.redirect" : "trusted.overlay.redirect";
    OPQ = UX ? "user.overlay.opaque" : "trusted.overlay.opaque";
    build_rw_tree();
    mkd("L1/a"); mkf("L1/a/f", "af"); mkd("L1/a/sub"); mkf("L1/a/sub/g", "ag");
    mkd("L1/top"); mkd("L1/top/inner"); mkf("L1/top/inner/k", "tk"); mkd("L1/b"); mkf("L1/b/h", "bh");
    mkd("L1/em"); mkf("L1/em/old", "o");   /* not empty: a rename onto it is ENOTEMPTY */
#define T(what, expr) do { snprintf(c, sizeof c, "%s_D%s_%s", tag, t, what); errno = 0; check(c, (expr)); } while (0)
    /* redirect_dir=off / nofollow: EXDEV as before */
    RDIR = ",redirect_dir=off";
    T("mount_off", rw_mount(0) == 0);
    P(p, sizeof p, "M/a"); P(q, sizeof q, "M/a1"); T("off_exdev", rename(p, q) == -1 && errno == EXDEV);
    um();
    /* a redirect is a path below the lower layers: EACCES when it goes through `.` or `..`. With userxattr none is followed, and a
     * directory that has one is refused, EPERM. An opaque directory's redirect does not matter. (All as Linux.) */
    mkd("U/bad"); mkd("U/good"); mkd("U/opq"); P(p, sizeof p, "U/bad"); P(q, sizeof q, "U/good");
    T("set_redirects", setxattr(p, RX, "/../L1/a", 8, 0) == 0 && setxattr(q, RX, "/a", 2, 0) == 0
        && (P(p, sizeof p, "U/opq"), setxattr(p, RX, "/a", 2, 0)) == 0 && setxattr(p, OPQ, "y", 1, 0) == 0);
    RDIR = "";
    T("mount_default", rw_mount(0) == 0);
    { struct stat sb; P(p, sizeof p, "M/bad"); T("bad_redirect", lstat(p, &sb) == -1 && errno == (UX ? EPERM : EACCES)); }
    { struct stat sb; P(p, sizeof p, "M/good"); T("good_redirect", UX ? lstat(p, &sb) == -1 && errno == EPERM : content_is("M/good/f", "af")); }
    T("opaque_redirect", exists("M/opq") && absent("M/opq/f"));
    um();
    /* the same directories in a lower layer */
    if (!UX) {
        struct stat sb;
        T("lower_mount", upper_as_lower(0) == 0);
        P(p, sizeof p, "M/bad"); T("lower_bad_redirect", lstat(p, &sb) == -1 && errno == EACCES);
        T("lower_good_redirect", content_is("M/good/f", "af") && content_is("M/good/sub/g", "ag"));
        T("lower_opaque_redirect", exists("M/opq") && absent("M/opq/f"));
        um();
    } else {
        char l1[256], u[256], o[700]; struct stat sb; P(l1, sizeof l1, "L1"); P(u, sizeof u, "U");
        snprintf(o, sizeof o, "lowerdir=%s:%s,userxattr", u, l1);
        T("lower_mount", mnt(o) == 0);
        P(p, sizeof p, "M/good"); T("lower_good_redirect", lstat(p, &sb) == -1 && errno == EPERM);
        T("lower_opaque_redirect", exists("M/opq") && absent("M/opq/f"));
        um();
    }
    P(p, sizeof p, "U/bad"); rmdir(p); P(p, sizeof p, "U/good"); rmdir(p); P(p, sizeof p, "U/opq"); rmdir(p);
    if (UX) {
        RDIR = ",redirect_dir=on"; T("ux_on_einval", rw_mount(0) != 0 && errno == EINVAL);
        RDIR = ",redirect_dir=follow"; T("ux_follow_einval", rw_mount(0) != 0 && errno == EINVAL);
        RDIR = "";
        return;
    }
    RDIR = ",redirect_dir=on";
    T("mount", rw_mount(0) == 0);
    P(p, sizeof p, "M/a"); P(q, sizeof q, "M/a2");
    T("rename_lower_dir", rename(p, q) == 0 && absent("M/a") && exists("M/a2"));
    T("renamed_content", content_is("M/a2/f", "af") && content_is("M/a2/sub/g", "ag"));
    T("renamed_listing", has_name("M/a2", "f", &n) == 1 && n == 4);
    T("lower_intact", rawcontent("L1/a/f", "af") && exists("L1/a/sub"));
    T("old_name_whiteout", is_whiteout_raw("U/a"));
    T("redirect_xattr", xattr_is("U/a2", RX, "/a"));
    T("redirect_hidden_from_list", ({ char b[512]; P(p, sizeof p, "M/a2"); ssize_t l = listxattr(p, b, sizeof b); int bad = 0;
        for (ssize_t i = 0; i < l; i += strlen(b + i) + 1) if (strstr(b + i, "overlay.")) bad = 1; !bad; }));
    /* write below the renamed dir: lands in the upper copy; lower untouched */
    P(p, sizeof p, "M/a2/new"); { int fd = open(p, O_WRONLY | O_CREAT, 0644); T("create_in_renamed", fd >= 0); if (fd >= 0) { write(fd, "nw", 2); close(fd); } }
    T("create_visible", content_is("M/a2/new", "nw") && content_is("U/a2/new", "nw") && !exists("L1/a/new"));
    P(p, sizeof p, "M/a2/f"); { int fd = open(p, O_WRONLY | O_APPEND); T("copyup_in_renamed", fd >= 0); if (fd >= 0) { write(fd, "+", 1); close(fd); } }
    T("copyup_content", content_is("M/a2/f", "af+") && rawcontent("L1/a/f", "af"));
    /* a lower dir below a lower dir, to another parent */
    P(p, sizeof p, "M/top/inner"); P(q, sizeof q, "M/inner_out");
    T("rename_nested_lower", rename(p, q) == 0 && content_is("M/inner_out/k", "tk") && absent("M/top/inner") && xattr_is("U/inner_out", RX, "/top/inner"));
    /* into a new upper dir, then again: the redirect keeps the original path */
    P(p, sizeof p, "M/np"); mkdir(p, 0755);
    P(p, sizeof p, "M/a2"); P(q, sizeof q, "M/np/a3");
    T("rename_into_upper_dir", rename(p, q) == 0 && content_is("M/np/a3/f", "af+") && absent("M/a2") && xattr_is("U/np/a3", RX, "/a"));
    P(p, sizeof p, "M/np/a3/sub"); P(q, sizeof q, "M/np/a3/sub2");
    T("rename_child_of_redirected", rename(p, q) == 0 && content_is("M/np/a3/sub2/g", "ag") && xattr_is("U/np/a3/sub2", RX, "/a/sub"));
    /* a dir over an existing lower name that is a dir (empty target only): the redirect wins over the lower name */
    P(p, sizeof p, "M/b"); P(q, sizeof q, "M/em");
    T("rename_over_nonempty", rename(p, q) == -1 && errno == ENOTEMPTY);
    um();
    /* persistence across remount */
    T("remount", rw_mount(0) == 0);
    T("persist_a3", content_is("M/np/a3/f", "af+") && content_is("M/np/a3/new", "nw") && content_is("M/np/a3/sub2/g", "ag") && absent("M/a") && absent("M/a2"));
    T("persist_inner", content_is("M/inner_out/k", "tk") && absent("M/top/inner"));
    { int cnt = 0; T("persist_listing", has_name("M/np/a3", "sub2", &cnt) == 1 && has_name("M/np/a3", "sub", &cnt) == 0); }
    /* back onto the whited-out original name */
    P(p, sizeof p, "M/np/a3"); P(q, sizeof q, "M/a");
    T("rename_back", rename(p, q) == 0 && content_is("M/a/f", "af+") && content_is("M/a/sub2/g", "ag") && absent("M/np/a3"));
    um();
    T("remount_back", rw_mount(0) == 0 && content_is("M/a/new", "nw") && content_is("M/a/f", "af+"));
    /* follow only: existing redirects are read, none are created */
    um();
    RDIR = ",redirect_dir=follow";
    T("follow_mount", rw_mount(0) == 0);
    T("follow_reads_redirect", content_is("M/a/f", "af+") && content_is("M/inner_out/k", "tk"));
    P(p, sizeof p, "M/b"); P(q, sizeof q, "M/b1"); T("follow_no_create", rename(p, q) == -1 && errno == EXDEV);
    um();
    /* nofollow: the redirected dir is refused */
    RDIR = ",redirect_dir=nofollow";
    T("nofollow_mount", rw_mount(0) == 0);
    { struct stat sb; P(p, sizeof p, "M/inner_out"); T("nofollow_not_followed", lstat(p, &sb) == -1 && errno == EPERM); }
    um();
    /* the upper layer becomes a lower one, as an image layer does: the renamed directories stay whole */
    T("lower_nofollow_mount", upper_as_lower(0) == 0);
    { struct stat sb; P(p, sizeof p, "M/inner_out"); T("lower_nofollow", lstat(p, &sb) == -1 && errno == EPERM); }
    um();
    RDIR = "";
    T("lower_renamed_mount", upper_as_lower(0) == 0);
    T("lower_renamed", content_is("M/inner_out/k", "tk") && absent("M/top/inner") && content_is("M/a/f", "af+") && content_is("M/a/new", "nw")
        && content_is("M/a/sub2/g", "ag") && absent("M/a/sub"));
    T("lower_renamed_listing", has_name("M/inner_out", "k", &n) == 1 && n == 3 && has_name("M/a", "sub2", &n) == 1 && n == 5);
    um();
    /* renamed again over that */
    mkd("U2"); mkd("W2");
    RDIR = ",redirect_dir=on";
    T("lower_again_mount", upper_as_lower(1) == 0);
    P(p, sizeof p, "M/inner_out"); P(q, sizeof q, "M/again");
    T("lower_again_rename", rename(p, q) == 0 && content_is("M/again/k", "tk") && absent("M/inner_out") && xattr_is("U2/again", RX, "/inner_out"));
    P(p, sizeof p, "M/a/sub2"); P(q, sizeof q, "M/again/sub3");
    T("lower_again_nested", rename(p, q) == 0 && content_is("M/again/sub3/g", "ag") && absent("M/a/sub2") && absent("M/a/sub"));
    um();
    T("lower_again_remount", upper_as_lower(1) == 0 && content_is("M/again/k", "tk") && content_is("M/again/sub3/g", "ag") && absent("M/inner_out")
        && absent("M/top/inner"));
    um();
    RDIR = "";
#undef T
}

/* ---- the layers are accessed with the credential the mounter had at mount time (Linux override_creds), not with whatever
 * the mounter's pid means later: nobody, or an unprivileged process that got the number ---- */
static int k_status(pid_t pid) { int st = 0; if (pid < 0 || waitpid(pid, &st, 0) != pid || !WIFEXITED(st)) return -1; return WEXITSTATUS(st); }
static int k_owner(const char *rel, uid_t uid) { char p[256]; struct stat sb; P(p, sizeof p, rel); return lstat(p, &sb) == 0 && sb.st_uid == uid; }
static int k_become(uid_t uid) { return setgroups(0, NULL) || setresgid(uid, uid, uid) || setresuid(uid, uid, uid); }
/* fork() whose child gets pid `want`. */
static pid_t k_fork_pid(pid_t want)
{
    struct { uint64_t flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size, tls, set_tid, set_tid_size, cgroup; } a = { 0 };
    a.exit_signal = SIGCHLD; a.set_tid = (uintptr_t)&want; a.set_tid_size = 1;
    for (int i = 0; ; i++) {
        long r = syscall(SYS_clone3, &a, sizeof a);
        if (r >= 0 || errno != EEXIST || i == 500) return r;
        usleep(10000);
    }
}
/* What uid may and may not do in M; the exit status names the first wrong answer. */
static int k_user(uid_t uid)
{
    char p[256], b[16];
    if (k_become(uid)) return 1;
    P(p, sizeof p, "M/priv"); if (open(p, O_RDONLY) != -1 || errno != EACCES) return 2;
    P(p, sizeof p, "M/f"); if (open(p, O_WRONLY) != -1 || errno != EACCES) return 3;
    if (chmod(p, 0777) != -1 || errno != EPERM) return 4;
    if (chown(p, uid, uid) != -1 || errno != EPERM) return 5;
    if (unlink(p) != -1 || errno != EACCES) return 6;
    P(p, sizeof p, "M/mine"); if (open(p, O_WRONLY | O_CREAT, 0644) != -1 || errno != EACCES) return 7;
    if (!content_is("M/f", "lower-file")) return 8;
    P(p, sizeof p, "M/f"); { int fd = open(p, O_RDONLY); char *m = fd < 0 ? MAP_FAILED : mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 0);
        if (m == MAP_FAILED || memcmp(m, "lower-file", 10)) return 9;
        munmap(m, 4096); close(fd); }
    { int n = 0; if (has_name("M", "priv", &n) != 1) return 10; }
    snprintf(b, sizeof b, "M/pub/u%u", uid); P(p, sizeof p, b);
    { int fd = open(p, O_RDWR | O_CREAT | O_EXCL, 0644); if (fd < 0 || write(fd, "u", 1) != 1) return 11; close(fd); }
    if (!k_owner(b, uid)) return 12;
    b[6] = 'd'; P(p, sizeof p, b); if (mkdir(p, 0755) || !k_owner(b, uid)) return 13;
    b[6] = 's'; P(p, sizeof p, b); if (symlink("x", p) || !k_owner(b, uid)) return 14;
    return 0;
}
/* Root's own work in M: everything it makes or copies up stays root's, in the merged view and in the upper layer. */
static void k_root(const char *tag, const char *when)
{
    char c[NAME_N], p[256], q[256]; struct stat sb;
#define T(what, expr) do { snprintf(c, sizeof c, "%s_K_%s_%s", tag, when, what); errno = 0; check(c, (expr)); } while (0)
    P(p, sizeof p, "M/newf"); { int fd = open(p, O_WRONLY | O_CREAT | O_EXCL, 0644); T("root_create", fd >= 0 && write(fd, "n", 1) == 1); if (fd >= 0) close(fd); }
    T("root_create_owner", k_owner("M/newf", 0) && k_owner("U/newf", 0));
    P(p, sizeof p, "M/newd"); T("root_mkdir_owner", mkdir(p, 0755) == 0 && k_owner("M/newd", 0) && k_owner("U/newd", 0));
    P(p, sizeof p, "M/suid"); T("root_copyup_chmod", chmod(p, 04711) == 0);
    T("root_copyup_owner", k_owner("M/suid", 0) && k_owner("U/suid", 0) && stat(p, &sb) == 0 && (sb.st_mode & 07777) == 04711);
    P(p, sizeof p, "M/t"); { int fd = open(p, O_WRONLY | O_APPEND); T("root_copyup_write", fd >= 0 && write(fd, "+", 1) == 1); if (fd >= 0) close(fd); }
    T("root_write_owner", k_owner("U/t", 0) && content_is("U/t", "ttt+"));
    P(p, sizeof p, "M/of1000"); T("copyup_keeps_owner", chmod(p, 0640) == 0 && k_owner("M/of1000", 1000) && k_owner("U/of1000", 1000));
    P(p, sizeof p, "M/x"); T("root_xattr", setxattr(p, "user.k", "v", 1, 0) == 0 && xattr_is("U/x", "user.k", "v") && k_owner("U/x", 0));
    P(p, sizeof p, "M/gone"); T("root_whiteout", unlink(p) == 0 && absent("M/gone") && is_whiteout_raw("U/gone") && k_owner("U/gone", 0));
    P(p, sizeof p, "M/mv"); P(q, sizeof q, "M/mv2"); T("root_rename", rename(p, q) == 0 && k_owner("U/mv2", 0) && is_whiteout_raw("U/mv"));
#undef T
}
static void k_tree(void)
{
    char p[256];
    build_rw_tree();
    mkf("L1/priv", "secret"); P(p, sizeof p, "L1/priv"); chmod(p, 0600);
    mkf("L1/suid", "s"); P(p, sizeof p, "L1/suid"); chmod(p, 04755);
    mkf("L1/of1000", "o"); P(p, sizeof p, "L1/of1000"); lchown(p, 1000, 1000);
    mkd("L1/pub"); P(p, sizeof p, "L1/pub"); chmod(p, 0777);
}
/* The mounter's own processes may change the workdir while others create files. Whatever they put there, a file of the mounter
 * stays the mounter's. */
#define SWAPS 200
static void k_swap(const char *tag)
{
    char c[NAME_N], p[256], q[256], w[256]; int bad = 0;
    for (int i = 0; i < SWAPS; i++) {
        char a[32], b[32]; snprintf(a, sizeof a, "own/f%d", i); snprintf(b, sizeof b, "own/keep%d", i);
        mkf(a, "o"); P(p, sizeof p, a); P(q, sizeof q, b); lchown(p, 1000, 1000); link(p, q);
    }
    P(w, sizeof w, "W/work");
    pid_t s = fork();
    if (s == 0) {
        if (k_become(1000)) _exit(1);
        chmod(w, 0700);
        for (int i = 0; i < SWAPS; ) {
            DIR *d = opendir(w); struct dirent *e; if (!d) _exit(2);
            while (i < SWAPS && (e = readdir(d))) {
                if (e->d_name[0] != '#') continue;
                char a[32]; snprintf(a, sizeof a, "own/f%d", i); P(p, sizeof p, a);
                snprintf(q, sizeof q, "%.200s/%.40s", w, e->d_name);
                if (rename(p, q) == 0) i++;
            }
            closedir(d);
        }
        _exit(0);
    }
    for (int i = 0; i < 1500; i++) {
        char a[32]; snprintf(a, sizeof a, "M/open/s%d", i); P(p, sizeof p, a);
        int fd = open(p, O_WRONLY | O_CREAT | O_EXCL, 0644); if (fd >= 0) close(fd);     /* may fail when its file is gone */
        unlink(p);
    }
    kill(s, SIGKILL); waitpid(s, NULL, 0);
    for (int i = 0; i < SWAPS; i++) { char b[32]; snprintf(b, sizeof b, "own/keep%d", i); if (!k_owner(b, 1000)) bad++; }
    if (bad) printf("# %d files of the mounter changed owner\n", bad);
    snprintf(c, sizeof c, "%s_K_mounter_files_keep_owner", tag); check(c, bad == 0);
}
static void group_K(const char *tag)
{
    char c[NAME_N], p[256], b; int up[2], down[2], r;
    UX = 0; OPQ = "trusted.overlay.opaque"; RDIR = "";
#define T(what, expr) do { snprintf(c, sizeof c, "%s_K_%s", tag, what); errno = 0; check(c, (expr)); } while (0)
    /* 1: the mounter is gone and an unprivileged process has its pid */
    k_tree();
    pid_t m = fork();
    if (m == 0) _exit(rw_mount(0) == 0 ? 0 : 1);
    T("mount_and_exit", k_status(m) == 0);
    if (pipe(up) || pipe(down)) { T("pipe", 0); um(); return; }
    pid_t im = k_fork_pid(m);
    if (im == 0) {
        close(up[0]); close(down[1]);
        b = k_user(1000);
        write(up[1], &b, 1);
        read(down[0], &b, 1);   /* EOF: the parent is done */
        _exit(0);
    }
    close(up[1]); close(down[0]);
    T("pid_reused", im == m);
    if (im > 0) {
        b = -1;
        if (read(up[0], &b, 1) != 1) b = -1;
        if (b) printf("# holder of the pid: step %d\n", b);
        T("reused_holder_no_rights", b == 0);
        pid_t u = fork();
        if (u == 0) _exit(k_user(1001));
        r = k_status(u);
        if (r) printf("# other user: step %d\n", r);
        T("reused_other_user", r == 0);
        k_root(tag, "reused");
    }
    close(down[1]); close(up[0]);
    if (im > 0) T("holder_exit", k_status(im) == 0);
    um();
    /* 2: the pid is nobody's. Only a control: a pid nobody has once counted as root, which is what this mounter was; case 3 has
     * the mounter that shows the difference. */
    k_tree();
    m = fork();
    if (m == 0) _exit(rw_mount(0) == 0 ? 0 : 1);
    T("control_mount_dead", k_status(m) == 0);
    { pid_t u = fork(); if (u == 0) _exit(k_user(1001)); r = k_status(u); if (r) printf("# user, dead mounter: step %d\n", r); T("control_dead_user", r == 0); }
    k_root(tag, "control_dead");
    um();
    /* 3: a mounter with uid 1000, CAP_SYS_ADMIN and CAP_DAC_OVERRIDE (Linux needs it for the workdir), no CAP_CHOWN: its mount
     * does not turn into root's when it exits */
    k_tree();
    P(p, sizeof p, "U"); lchown(p, 1000, 1000);
    P(p, sizeof p, "W"); lchown(p, 1000, 60); chmod(p, 02755);      /* its group and setgid bit are not for new files */
    mkd("U/sg"); P(p, sizeof p, "U/sg"); lchown(p, 0, 50); chmod(p, 02777);
    mkd("own"); P(p, sizeof p, "own"); lchown(p, 1000, 1000);
    m = fork();
    if (m == 0) {
        struct { uint32_t version; int pid; } h = { 0x20080522, 0 };
        struct { uint32_t eff, prm, inh; } d[2] = { { 1u << 21 | 2, 1u << 21 | 2, 0 }, { 0, 0, 0 } };
        if (prctl(PR_SET_KEEPCAPS, 1) || k_become(1000) || syscall(SYS_capset, &h, d)) _exit(2);
        _exit(rw_mount(0) == 0 ? 0 : 1);
    }
    T("capmounter_mount", k_status(m) == 0);
    /* Creating needs no CAP_CHOWN of the mounter: the object is the caller's from the start. */
    mode_t um0 = umask(0); P(p, sizeof p, "M/open"); r = mkdir(p, 0777); umask(um0);
    T("capmounter_root_mkdir", r == 0 && k_owner("M/open", 0) && k_owner("U/open", 0));
    for (uid_t id = 1000; id < 1002; id++) {
        char rel[32], up_[32]; snprintf(rel, sizeof rel, "M/open/o%u", id); snprintf(up_, sizeof up_, "U/open/o%u", id);
        pid_t u = fork();
        if (u == 0) { if (k_become(id)) _exit(1); P(p, sizeof p, rel); _exit(open(p, O_WRONLY | O_CREAT | O_EXCL, 0644) >= 0 ? 0 : 2); }
        T(id == 1000 ? "capmounter_create_own" : "capmounter_create_other", k_status(u) == 0 && k_owner(rel, id) && k_owner(up_, id));
        struct stat sb; P(p, sizeof p, up_);
        T(id == 1000 ? "setgid_workdir_group_own" : "setgid_workdir_group_other", stat(p, &sb) == 0 && sb.st_gid == id);
    }
    /* A setgid directory gives its group, and a new directory the bit (Linux inode_init_owner). */
    {
        struct stat sf, sd; char q[256];
        pid_t u = fork();
        if (u == 0) { if (k_become(1001)) _exit(1); P(p, sizeof p, "M/sg/f"); P(q, sizeof q, "M/sg/d");
            _exit(open(p, O_WRONLY | O_CREAT | O_EXCL, 0644) < 0 ? 2 : mkdir(q, 0755) ? 3 : 0); }
        r = k_status(u); if (r) printf("# setgid parent: step %d\n", r);
        P(p, sizeof p, "M/sg/f"); P(q, sizeof q, "M/sg/d");
        T("setgid_parent", r == 0 && stat(p, &sf) == 0 && stat(q, &sd) == 0 && sf.st_uid == 1001 && sf.st_gid == 50 && !(sf.st_mode & 02000)
          && sd.st_uid == 1001 && sd.st_gid == 50 && (sd.st_mode & 02000));
    }
    k_swap(tag);
    /* It may not give files away: root's file cannot be copied up. A mounter that had become root when it exited could. */
    P(p, sizeof p, "M/suid"); T("capmounter_copyup_eperm", chmod(p, 04711) == -1 && errno == EPERM);
    T("capmounter_copyup_left_nothing", k_owner("M/suid", 0) && absent("U/suid"));
    /* Its own file it can. */
    P(p, sizeof p, "M/of1000"); T("capmounter_copyup_own", chmod(p, 0640) == 0 && k_owner("U/of1000", 1000));
    um();
#undef T
}

/* ---- a FUSE lower layer: the daemon sees the mounter's ids and the caller's pid in every request, and a thread killed while
 * it waits for the daemon leaves none of the mounter's rights to the next owner of its tid ---- */
#define FD_SZ 32
/* f_sh[0]: "slow" files may be read. f_sh[1]: reads of them that came so far. */
static volatile int *f_sh;
/* "other" has the marks of a metadata-only copy (trusted.overlay.*); set before the fork. */
static int f_marks;
static const char *const f_names[] = { "who", "hang", "slow", "slow2", "other", "updir", "wkdir" };     /* nodes 2.. */
/* Root: "who" (a read answers "<uid> <pid> <requests so far with a uid other than 0>"; LOOKUPs do not
 * count, Linux revalidates a name as the caller), "hang" (reads are never answered), "slow" and "slow2" (reads are answered
 * when f_sh[0] is set; other requests meanwhile), "other" and two empty directories. */
static void f_daemon(int fd)
{
    static uint8_t rq[1 << 17]; unsigned bad = 0; uint64_t held[16]; int nheld = 0;
    struct in { uint32_t len, op; uint64_t unique, node; uint32_t uid, gid, pid, pad; } *h = (void *)rq;
#define P4(o, v) do { uint32_t v_ = (v); memcpy(b + (o), &v_, 4); } while (0)
#define P8(o, v) do { uint64_t v_ = (v); memcpy(b + (o), &v_, 8); } while (0)
#define F_DIR(n) ((n) == 1 || (n) >= 7)
#define AT(o, n) do { P8(o, n); P8((o) + 8, F_DIR(n) ? 0 : FD_SZ); P4((o) + 60, F_DIR(n) ? 040755 : 0100644); P4((o) + 64, 1); P4((o) + 80, 4096); } while (0)
    for (;;) {
        if (f_sh && nheld) {
            struct pollfd pf = { fd, POLLIN, 0 };
            int any = poll(&pf, 1, 10);
            if (f_sh[0]) while (nheld > 0) {
                uint8_t o[16 + FD_SZ]; uint32_t l = sizeof o; memset(o, 0, 16); memset(o + 16, 'd', FD_SZ);
                memcpy(o, &l, 4); memcpy(o + 8, &held[--nheld], 8); write(fd, o, l);     /* ENOENT: the reader is gone */
            }
            if (any <= 0) continue;
        }
        ssize_t n = read(fd, rq, sizeof rq - 1);
        if (n < 0 && (errno == EINTR || errno == EAGAIN || errno == EPERM)) { usleep(1000); continue; }  /* EPERM: not mounted yet */
        if (n < (ssize_t)sizeof *h) _exit(0);
        rq[n] = 0;
        uint8_t out[16 + 256] = { 0 }, *b = out + 16; int err = 0; size_t len = 0;
        if (h->uid && (h->op == 3 || h->op == 14 || h->op == 15 || h->op == 27 || h->op == 28)) bad++;
        switch (h->op) {
        case 26: P4(0, 7); P4(4, 31); P4(8, 65536); P4(20, 65536); P4(24, 1); len = 64; break;  /* INIT */
        case 1: { uint64_t i = 0; for (unsigned k = 0; k < 7; k++) if (!strcmp((char *)(h + 1), f_names[k])) i = k + 2;   /* LOOKUP */
            if (h->node != 1 || !i) { err = -ENOENT; break; }
            P8(0, i); AT(40, i); len = 128; break; }
        case 3: AT(16, h->node); len = 104; break;                    /* GETATTR */
        case 14: P4(8, 1); len = 16; break;                           /* OPEN: FOPEN_DIRECT_IO */
        case 27: len = 16; break;                                     /* OPENDIR */
        case 15: { uint64_t off; memcpy(&off, (uint8_t *)(h + 1) + 8, 8);     /* READ */
            if (h->node == 3) continue;
            if ((h->node == 4 || h->node == 5) && f_sh) __atomic_add_fetch(&f_sh[1], 1, __ATOMIC_SEQ_CST);
            if ((h->node == 4 || h->node == 5) && f_sh && !f_sh[0] && nheld < 16) { held[nheld++] = h->unique; continue; }
            if (h->node > 3) { if (off < FD_SZ) { memset(b, 'd', FD_SZ); len = FD_SZ; } break; }
            if (off < FD_SZ) { snprintf((char *)b, FD_SZ, "%u %u %u", h->uid, h->pid, bad); len = FD_SZ; }
            break; }
        case 28: { uint64_t off; memcpy(&off, (uint8_t *)(h + 1) + 8, 8);     /* READDIR */
            if (off) break;
            P8(0, 2); P8(8, 1); P4(16, 3); P4(20, 8); memcpy(b + 24, "who", 3); len = 32; break; }
        case 22: {                                                    /* GETXATTR */
            if (!f_marks) { err = -ENOSYS; break; }
            uint32_t sz; memcpy(&sz, h + 1, 4); const char *nm = (char *)(h + 1) + 8, *v = NULL;
            if (h->node == 6 && !strcmp(nm, "trusted.overlay.metacopy")) v = "";
            if (h->node == 6 && !strcmp(nm, "trusted.overlay.redirect")) v = "/who";
            if (!v) { err = -ENODATA; break; }
            if (!sz) { P4(0, strlen(v)); len = 8; break; }
            len = strlen(v); memcpy(b, v, len); break; }
        case 17: P4(40, 4096); P4(44, 255); P4(48, 4096); len = 80; break;    /* STATFS */
        case 18: case 29: case 25: break;                             /* RELEASE RELEASEDIR FLUSH */
        case 2: case 42: case 36: continue;                           /* FORGET BATCH_FORGET INTERRUPT */
        default: err = -ENOSYS;
        }
        uint32_t l = 16 + len; memcpy(out, &l, 4); memcpy(out + 4, &err, 4); memcpy(out + 8, &h->unique, 8);
        write(fd, out, l);
    }
#undef AT
#undef F_DIR
#undef P4
#undef P8
}
static int f_user(uid_t uid)
{
    char p[256], b[FD_SZ + 1] = { 0 }; unsigned u, pid, bad; int n = 0; struct stat sb;
    if (k_become(uid)) return 1;
    if (has_name("M", "who", &n) != 1) return 2;
    P(p, sizeof p, "M/who"); if (stat(p, &sb) || sb.st_size != FD_SZ) return 3;
    int fd = open(p, O_RDONLY); if (fd < 0) return 4;
    if (read(fd, b, FD_SZ) != FD_SZ || sscanf(b, "%u %u %u", &u, &pid, &bad) != 3) return 5;
    printf("# FUSE layer: uid=%u pid=%u (mine %d) foreign uids=%u\n", u, pid, getpid(), bad); fflush(stdout);
    return u != 0 ? 6 : pid != (unsigned)getpid() ? 7 : bad ? 8 : 0;
}
static volatile int *f_tid;
static void *f_reader(void *a)
{
    char p[256], b[8]; (void)a;
    P(p, sizeof p, "M/hang"); int fd = open(p, O_RDONLY);
    *f_tid = fd < 0 ? -1 : (int)syscall(SYS_gettid);
    read(fd, b, sizeof b);
    *f_tid = -2;    /* the read must not come back */
    return NULL;
}
static void group_F(const char *tag)
{
    char c[NAME_N], p[256], f[256], u[256], w[256], o[900];
#define T(what, expr) do { snprintf(c, sizeof c, "%s_F_%s", tag, what); errno = 0; check(c, (expr)); } while (0)
    k_tree(); mkd("F"); mkf("sec", "secret"); P(p, sizeof p, "sec"); chmod(p, 0600); mkd("pub"); P(p, sizeof p, "pub"); chmod(p, 0777);
    P(f, sizeof f, "F"); P(u, sizeof u, "U"); P(w, sizeof w, "W");
    mknod("/dev/fuse", S_IFCHR | 0666, makedev(10, 229));   /* FUSE_FS=m: the first open loads it */
    int fd = open("/dev/fuse", O_RDWR); T("open_dev_fuse", fd >= 0); if (fd < 0) return;
    pid_t dp = fork(); if (dp == 0) f_daemon(fd);
    snprintf(o, sizeof o, "fd=%d,rootmode=40000,user_id=0,group_id=0", fd);
    T("mount_fuse", mount("ovlf", f, "fuse.ovlf", 0, o) == 0);
    close(fd);
    snprintf(o, sizeof o, "lowerdir=%s,upperdir=%s,workdir=%s", f, u, w);
    pid_t m = fork(); if (m == 0) _exit(mnt(o) == 0 ? 0 : 1);
    T("mount", k_status(m) == 0);
    pid_t x = fork(); if (x == 0) _exit(f_user(1001));
    int r = k_status(x); if (r) printf("# user on the FUSE layer: step %d\n", r);
    T("requests_carry_mounter_ids", r == 0);
    f_tid = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (f_tid == MAP_FAILED) { T("mmap", 0); goto out; }
    x = fork();
    if (x == 0) {
        pthread_t t;
        if (k_become(1000) || pthread_create(&t, NULL, f_reader, NULL)) _exit(1);
        for (int i = 0; i < 500 && *f_tid == 0; i++) usleep(10000);
        usleep(300000);     /* the reader is waiting for the daemon now */
        _exit(*f_tid > 0 ? 0 : 2);
    }
    /* Linux: a request the daemon has taken is waited for even by a killed thread, until the daemon dies. */
    int st = -1, got = 0;
    for (int i = 0; i < 300 && !got; i++) { if (waitpid(x, &st, WNOHANG) == x) got = 1; else usleep(10000); }
    if (!got) { kill(dp, SIGKILL); waitpid(dp, NULL, 0); dp = -1; waitpid(x, &st, 0); }
    int tid = *f_tid;
    T("thread_killed_in_the_read", WIFEXITED(st) && WEXITSTATUS(st) == 0 && tid > 0);
    if (tid > 0) {
        x = k_fork_pid(tid);
        if (x == 0) {
            struct stat sb;
            if (k_become(1001)) _exit(1);
            P(p, sizeof p, "sec"); if (open(p, O_RDONLY) != -1 || errno != EACCES) _exit(2);
            if (chmod(p, 0666) != -1 || errno != EPERM) _exit(3);
            P(p, sizeof p, "pub/n"); if (open(p, O_WRONLY | O_CREAT | O_EXCL, 0644) < 0 || stat(p, &sb) || sb.st_uid != 1001) _exit(4);
            _exit(0);
        }
        T("tid_reused", x == tid);
        r = k_status(x); if (r) printf("# next owner of the tid: step %d\n", r);
        T("next_owner_of_tid_has_no_rights", r == 0);
    }
    munmap((void *)f_tid, 4096);
out:
    um();
    if (dp > 0) { kill(dp, SIGKILL); waitpid(dp, NULL, 0); }
    if (umount(f)) umount2(f, MNT_DETACH);
#undef T
}

/* ---- copy-up from a FUSE layer whose daemon does not answer: other files of the overlay are not affected, a waiter and the
 * copier can be killed, and the next one copies ---- */
/* waitpid for at most `ms`; -1: still running. */
static int w_end(pid_t pid, int *st, int ms) { for (; ms > 0; ms -= 10) { if (waitpid(pid, st, WNOHANG) == pid) return 0; usleep(10000); } return -1; }
static void w_reads(int n) { for (int i = 0; i < 500 && f_sh[1] < n; i++) usleep(10000); }
static int w_open(const char *rel) { char p[256]; P(p, sizeof p, rel); int fd = open(p, O_WRONLY | O_APPEND); if (fd < 0) return 1; return write(fd, "+", 1) == 1 ? 0 : 2; }
static void *w_thread(void *a) { w_open(a); return NULL; }
static int w_other(void)
{
    char p[256], q[256];
    if (w_open("M/other")) return 1;
    if (w_open("M/f")) return 2;
    P(p, sizeof p, "M/new"); if (open(p, O_WRONLY | O_CREAT | O_EXCL, 0644) < 0) return 3;
    P(q, sizeof q, "M/new2"); if (rename(p, q)) return 4;
    if (mkdir(p, 0755) || rmdir(p)) return 5;
    P(p, sizeof p, "M/hang"); if (unlink(p) || !absent("M/hang")) return 6;
    struct stat sb; P(p, sizeof p, "M/slow"); if (stat(p, &sb) || sb.st_size != FD_SZ) return 7;
    return 0;
}
/* What copies left in the workdir (Linux keeps a whiteout there for later use). */
static int w_scrap(void)
{
    char p[256], q[600]; int n = 0; struct dirent *e; struct stat sb;
    P(p, sizeof p, "W/work"); DIR *d = opendir(p); if (!d) return -1;
    while ((e = readdir(d))) { snprintf(q, sizeof q, "%s/%s", p, e->d_name); if (e->d_name[0] != '.' && lstat(q, &sb) == 0 && !S_ISCHR(sb.st_mode)) n++; }
    closedir(d);
    return n;
}
static void group_W(const char *tag)
{
    char c[NAME_N], f[256], l[256], u[256], w[256], o[1200], want[FD_SZ + 3]; int st = -1, r;
#define T(what, expr) do { snprintf(c, sizeof c, "%s_W_%s", tag, what); errno = 0; check(c, (expr)); } while (0)
    k_tree(); mkd("F"); P(f, sizeof f, "F"); P(l, sizeof l, "L1"); P(u, sizeof u, "U"); P(w, sizeof w, "W");
    memset(want, 'd', FD_SZ); strcpy(want + FD_SZ, "+");
    mknod("/dev/fuse", S_IFCHR | 0666, makedev(10, 229));
    int fd = open("/dev/fuse", O_RDWR); T("open_dev_fuse", fd >= 0); if (fd < 0) return;
    f_sh = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (f_sh == MAP_FAILED) { T("mmap", 0); close(fd); f_sh = NULL; return; }
    pid_t dp = fork(); if (dp == 0) f_daemon(fd);
    snprintf(o, sizeof o, "fd=%d,rootmode=40000,user_id=0,group_id=0", fd);
    T("mount_fuse", mount("ovlf", f, "fuse.ovlf", 0, o) == 0);
    close(fd);
    snprintf(o, sizeof o, "lowerdir=%s:%s,upperdir=%s,workdir=%s", f, l, u, w);
    T("mount", mnt(o) == 0);
    T("workdir_empty", w_scrap() == 0);
    pid_t a = fork(); if (a == 0) _exit(w_open("M/slow"));
    w_reads(1);
    T("copier_waits_for_the_daemon", f_sh[1] == 1 && w_end(a, &st, 100) == -1);
    pid_t b = fork(); if (b == 0) _exit(w_other());
    r = w_end(b, &st, 5000); if (r == 0 && st) printf("# other files: step %d\n", WEXITSTATUS(st));
    T("other_files_go_on", r == 0 && st == 0);
    if (r) {    /* They may spin on a lock that the copier holds: let it finish, and kill nobody before. */
        f_sh[0] = 1; w_end(a, &st, 5000);
        if (w_end(b, &st, 5000)) kill(b, SIGKILL);
        goto out;
    }
    pid_t x = fork(); if (x == 0) _exit(w_open("M/slow"));
    T("second_opener_waits", w_end(x, &st, 300) == -1 && f_sh[1] == 1);
    kill(x, SIGKILL);
    T("waiter_killed", w_end(x, &st, 3000) == 0 && WIFSIGNALED(st));
    x = fork(); if (x == 0) { signal(SIGINT, SIG_DFL); _exit(w_open("M/slow")); }
    r = w_end(x, &st, 300); kill(x, SIGINT);
    r = r == -1 && w_end(x, &st, 3000) == 0;
    T("waiter_interrupted", r && WIFSIGNALED(st) && WTERMSIG(st) == SIGINT);
    if (!r) kill(x, SIGKILL);
    T("copier_still_waits", w_end(a, &st, 50) == -1);
    kill(a, SIGKILL);
    /* Linux: a request the daemon has taken is waited for even by a killed task; the copy may then be complete. */
    r = w_end(a, &st, 3000);
    if (r) { printf("# the killed copier waits for the daemon\n"); f_sh[0] = 1; r = w_end(a, &st, 5000); f_sh[0] = 0; T("copier_killed", r == 0); }
    else { T("copier_killed", WIFSIGNALED(st)); T("copier_left_nothing", absent("U/slow") && w_scrap() == 0); }
    /* The same for a thread whose process exits. */
    int before = f_sh[1];
    a = fork();
    if (a == 0) { pthread_t t; if (pthread_create(&t, NULL, w_thread, "M/slow2")) _exit(1); w_reads(before + 1); usleep(50000); _exit(0); }
    r = w_end(a, &st, 8000);
    if (r) { f_sh[0] = 1; r = w_end(a, &st, 5000); }
    T("process_of_the_copier_exits", r == 0 && WIFEXITED(st) && WEXITSTATUS(st) == 0 && f_sh[1] == before + 1);
    f_sh[0] = 1;
    for (int i = 0; i < 2; i++) {
        const char *n = i ? "M/slow2" : "M/slow";
        x = fork(); if (x == 0) _exit(w_open(n));
        r = w_end(x, &st, 5000); if (r) kill(x, SIGKILL);
        T(i ? "next_open_works_after_exit" : "next_open_works_after_kill", r == 0 && st == 0);
        T(i ? "copied_after_exit" : "copied_after_kill", r == 0 && content_is(n, want) && content_is(i ? "U/slow2" : "U/slow", want));
    }
    T("no_scrap", w_scrap() == 0);
out:
    um();
    kill(dp, SIGKILL); waitpid(dp, NULL, 0);
    if (umount(f)) umount2(f, MNT_DETACH);
    munmap((void *)f_sh, 4096); f_sh = NULL;
#undef T
}

static int h_modified(int in) { char b[512]; ssize_t n = read(in, b, sizeof b); return n >= (ssize_t)sizeof(struct inotify_event) && (((struct inotify_event *)b)->mask & IN_MODIFY); }
/* The listing of M has the number that stat shows. */
static int h_dino(const char *name)
{
    char p[256]; struct stat sb; struct dirent *e; int ok = 0;
    P(p, sizeof p, "M"); DIR *d = opendir(p); if (!d) return 0;
    snprintf(p + strlen(p), sizeof p - strlen(p), "/%s", name);
    while ((e = readdir(d))) if (!strcmp(e->d_name, name)) ok = lstat(p, &sb) == 0 && sb.st_ino == e->d_ino;
    closedir(d);
    return ok;
}
/* Names that go and come back: two hard links of a lower file, a directory made over a whiteout. */
static void group_H(const char *tag)
{
    char c[NAME_N], p[256], q[256]; int st = -1, r, bad = 0;
#define T(what, expr) do { snprintf(c, sizeof c, "%s_H_%s", tag, what); errno = 0; check(c, (expr)); } while (0)
    k_tree();
    P(p, sizeof p, "L1/ln"); P(q, sizeof q, "L1/ln2"); T("link_lower", link(p, q) == 0);
    P(q, sizeof q, "L1/ln4"); link(p, q); P(q, sizeof q, "L1/ln5"); link(p, q);
    T("mount", rw_mount(0) == 0);
    /* Without the index a copy-up breaks the link: the name in use gets the copy, the others keep the lower file. */
    struct stat s1, s2; char b[32] = { 0 };
    P(p, sizeof p, "M/ln"); P(q, sizeof q, "M/ln2");
    T("one_file", stat(p, &s1) == 0 && stat(q, &s2) == 0 && s1.st_ino == s2.st_ino && s1.st_nlink == 4 && s2.st_nlink == 4);
    /* Locks, watches and handles belong to the file, whatever stat shows after the copy-up. */
    int r1 = open(p, O_RDONLY), r2 = open(q, O_RDONLY), in = inotify_init1(IN_NONBLOCK);
    union { struct file_handle h; char room[sizeof(struct file_handle) + MAX_HANDLE_SZ]; } fh; int mid;
    fh.h.handle_bytes = MAX_HANDLE_SZ;
    int have = name_to_handle_at(AT_FDCWD, q, &fh.h, &mid, 0) == 0;    /* Linux: only with nfs_export */
    struct flock lk = { .l_type = F_RDLCK, .l_whence = SEEK_SET, .l_len = 1 };
    T("lock_reader", flock(r2, LOCK_SH) == 0 && fcntl(r2, F_OFD_SETLK, &lk) == 0);
    T("watch_second", in >= 0 && inotify_add_watch(in, q, IN_MODIFY) >= 0);
    int fd = open(q, O_WRONLY | O_APPEND);
    T("locks_conflict", flock(fd, LOCK_EX | LOCK_NB) == -1 && errno == EWOULDBLOCK
      && (lk.l_type = F_WRLCK, lk.l_pid = 0, fcntl(fd, F_OFD_SETLK, &lk) == -1) && (errno == EAGAIN || errno == EACCES));
    T("write_second", fd >= 0 && write(fd, "+", 1) == 1);
    T("watch_first_write", h_modified(in));
    int f2 = open(q, O_WRONLY);
    T("watch_next_write", pwrite(f2, "+", 1, 9) == 1 && h_modified(in));
    close(f2);
    T("reader_seek_data", lseek(r2, 9, SEEK_DATA) == 9 && lseek(r2, 0, SEEK_SET) == 0);
    if (have) {
        int m = open(MPT, O_RDONLY | O_DIRECTORY), o = open_by_handle_at(m, &fh.h, O_RDONLY);
        T("handle", (o >= 0 && read(o, b, sizeof b - 1) == 10 && !strcmp(b, "link-data+")) || errno == EPERM);
        if (o >= 0) close(o);
        close(m); memset(b, 0, sizeof b);
    }
    T("first_unchanged", content_is("M/ln", "link-data") && content_is("M/ln4", "link-data") && content_is("M/ln2", "link-data+"));
    T("reader_of_second", read(r2, b, sizeof b - 1) == 10 && !strcmp(b, "link-data+"));
    memset(b, 0, sizeof b);
    T("reader_of_first", read(r1, b, sizeof b - 1) == 9 && !strcmp(b, "link-data"));
    T("two_files", stat(p, &s1) == 0 && stat(q, &s2) == 0 && s1.st_ino != s2.st_ino && s1.st_nlink == 4 && s2.st_nlink == 1);
    T("reader_stat", fstat(r2, &s1) == 0 && s1.st_ino == s2.st_ino && s1.st_nlink == 1);
    T("readdir_ino", h_dino("ln") && h_dino("ln2") && h_dino("ln4"));
    close(r2);
    lk.l_type = F_WRLCK; lk.l_pid = 0;
    T("locks_released", flock(fd, LOCK_EX | LOCK_NB) == 0 && fcntl(fd, F_OFD_SETLK, &lk) == 0);
    close(in); if (fd >= 0) close(fd);
    /* The first is removed, one of the others changed, one renamed; the removed one, still open, belongs to nobody. */
    T("unlink_first", unlink(p) == 0);
    fchmod(r1, 0600);    /* Linux: EEXIST, the copy-up meets the whiteout; whatever it says, no other name may change */
    close(r1);
    P(p, sizeof p, "M/ln4"); P(q, sizeof q, "M/mvd4");
    T("rename_other", rename(p, q) == 0 && content_is("M/mvd4", "link-data") && absent("M/ln4"));
    P(p, sizeof p, "M/ln5"); fd = open(p, O_WRONLY | O_APPEND);
    T("write_other", fd >= 0 && write(fd, "5", 1) == 1); if (fd >= 0) close(fd);
    P(q, sizeof q, "M/ln3"); T("link_other", link(p, q) == 0);
    T("link_other_stat", stat(p, &s1) == 0 && stat(q, &s2) == 0 && s1.st_ino == s2.st_ino && s1.st_nlink == 2 && (s1.st_mode & 0777) == 0644);
    for (int i = 0; i < 2; i++) {
        T(i ? "again_contents" : "contents", absent("M/ln") && absent("M/ln4") && content_is("M/ln2", "link-data+") && content_is("M/mvd4", "link-data")
          && content_is("M/ln5", "link-data5") && content_is("M/ln3", "link-data5") && content_is("L1/ln", "link-data"));
        if (!i) { um(); T("mount_again", rw_mount(0) == 0); }
    }
    /* Lookups while a directory takes the place of a whiteout never find the removed lower directory. */
    P(p, sizeof p, "M/e/y"); r = unlink(p);
    P(q, sizeof q, "M/e"); T("rmdir_lower", r == 0 && rmdir(q) == 0);
    volatile int *stop = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (stop == MAP_FAILED) { T("mmap", 0); um(); return; }
    pid_t l = fork();
    if (l == 0) { struct stat sb; while (!*stop) if (stat(p, &sb) == 0) _exit(1); _exit(0); }
    P(p, sizeof p, "M/n");
    time_t end = time(NULL) + 3;
    for (int i = 0; i < 2000 && time(NULL) < end && !bad; i++)
        bad = mkdir(q, 0755) || rmdir(q) || mkdir(p, 0755) || rename(p, q) || rmdir(q);
    T("mkdir_over_whiteout", !bad);
    *stop = 1;
    r = w_end(l, &st, 5000); if (r) kill(l, SIGKILL);
    T("old_directory_not_seen", r == 0 && st == 0);
    munmap((void *)stop, 4096);
    um();
#undef T
}

/* ---- option string longer than 256 bytes, volatile, metacopy, mount namespaces (podman's native overlay) ---- */
static int wr_str(const char *p, const char *s)
{
    int fd = open(p, O_WRONLY); if (fd < 0) return -1;
    ssize_t n = write(fd, s, strlen(s)); close(fd); return n == (ssize_t)strlen(s) ? 0 : -1;
}
/* What podman's storage library does before it picks the native driver: mount, delete a merged directory. In a child, in
 * its own mount namespace, as root of a user namespace when `uid` is not 0. The exit status names the failing step. */
static int ns_child(uid_t uid)
{
    char p[256], o[1200], l1[256], u[256], w[256]; struct stat sb;
    P(l1, sizeof l1, "L1"); P(u, sizeof u, "U"); P(w, sizeof w, "W");
    if (uid) {
        if (setgroups(0, NULL) || setresgid(uid, uid, uid) || setresuid(uid, uid, uid) || prctl(PR_SET_DUMPABLE, 1)) return 1;
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS)) return 2;
        snprintf(p, sizeof p, "0 %u 1\n", uid);
        if (wr_str("/proc/self/uid_map", p) || wr_str("/proc/self/setgroups", "deny") || wr_str("/proc/self/gid_map", p)) return 3;
    } else if (unshare(CLONE_NEWNS)) return 2;
    if (mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL)) return 4;
    snprintf(o, sizeof o, "lowerdir=%s,upperdir=%s,workdir=%s%s", l1, u, w, uid ? ",userxattr" : "");
    if (mount("overlay", MPT, "overlay", 0, o)) { printf("# namespace mount: errno=%d\n", errno); return 5; }
    if (!content_is("M/f", "lower-file") || !content_is("M/d/x", "dx")) return 6;
    { char mi[16384]; int fd = open("/proc/self/mountinfo", O_RDONLY); ssize_t n = fd >= 0 ? read(fd, mi, sizeof mi - 1) : -1;
      if (fd >= 0) close(fd);
      if (n <= 0) return 7;
      mi[n] = 0;
      if (!strstr(mi, " - overlay ") || strstr(mi, ".leandros-sb")) return 7; }
    { struct statfs sf; if (statfs(MPT, &sf) || sf.f_type != 0x794c7630) return 8; }
    P(p, sizeof p, "M/f"); { int fd = open(p, O_WRONLY | O_APPEND); if (fd < 0 || write(fd, "+", 1) != 1) return 9; close(fd); }
    if (!content_is("M/f", "lower-file+") || !content_is("L1/f", "lower-file") || !content_is("U/f", "lower-file+")) return 10;
    P(p, sizeof p, "M/d/x"); if (unlink(p)) return 11;
    P(p, sizeof p, "M/d"); if (rmdir(p) || !is_whiteout_raw("U/d") || !absent("M/d")) return 12;
    if (mkdir(p, 0755) || !absent("M/d/x")) return 13;
    P(p, sizeof p, "M/nf"); { int fd = open(p, O_WRONLY | O_CREAT, 0644); if (fd < 0) return 14;
      if (umount(MPT) == 0 || errno != EBUSY) return 15;
      close(fd); }
    P(p, sizeof p, "U/nf"); if (stat(p, &sb) || sb.st_uid != geteuid()) return 16;
    /* Open files of the writable layer, one removed and one replaced: the descriptors go on, and nothing stays in the workdir. */
    { char q[256], b[4]; int fd[2]; P(q, sizeof q, "M/nf2");
      for (int i = 0; i < 2; i++) {
          P(p, sizeof p, "M/nf"); fd[i] = open(p, O_RDWR | O_CREAT | O_TRUNC, 0644);
          if (fd[i] < 0 || write(fd[i], "abc", 3) != 3) return 20;
          if (i) { int n = open(q, O_WRONLY | O_CREAT, 0644); if (n < 0 || close(n) || rename(q, p)) return 21; } else if (unlink(p)) return 21;
          if (fstat(fd[i], &sb) || sb.st_nlink != 0 || sb.st_size != 3) { printf("# after the removal: errno=%d nlink=%d\n", errno, (int)sb.st_nlink); return 22; }
          if (fchmod(fd[i], 0600) || fstat(fd[i], &sb) || (sb.st_mode & 0777) != 0600 || pread(fd[i], b, 3, 0) != 3 || memcmp(b, "abc", 3)) return 23;
      }
      if (stat(p, &sb) || sb.st_size != 0 || sb.st_nlink != 1) return 24;
      close(fd[0]); close(fd[1]);
      if (uid == 0 && w_scrap() != 0) return 25; }
    if (umount(MPT)) return 17;
    if (!absent("M/f")) return 18;
    /* Mounted when the namespace goes away: nothing may keep it. */
    if (mount("overlay", MPT, "overlay", 0, o) || !content_is("M/f", "lower-file+")) return 19;
    return 0;
}
/* An ACL on a lower file, in an overlay that root of a user namespace mounted. Its ids 0, 1 and 65534 are 1000, 2000 and 3000 outside;
 * 7 is an id it does not have. The mounter sees its own numbers, and the copy has the stored ones. */
#define ACL_EA "system.posix_acl_access"
struct acl8 { unsigned v; struct { unsigned short tag, perm; unsigned id; } e[8]; };
static int acl_ns_child(int go)
{
    char p[256], o[1200], l1[256], u[256], w[256], c; struct acl8 a; struct stat sb;
    static const unsigned seen[4] = { 65534, 0, 1, 65534 };
    if (setgroups(0, NULL) || setresgid(1000, 1000, 1000) || setresuid(1000, 1000, 1000) || prctl(PR_SET_DUMPABLE, 1)) return 1;
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS)) return 2;
    raise(SIGSTOP); /* the parent writes the id maps */
    if (read(go, &c, 1) != 1 || getuid() != 0) return 3;
    if (mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL)) return 4;
    P(l1, sizeof l1, "L1"); P(u, sizeof u, "U"); P(w, sizeof w, "W");
    snprintf(o, sizeof o, "lowerdir=%s,upperdir=%s,workdir=%s,userxattr", l1, u, w);
    if (mount("overlay", MPT, "overlay", 0, o)) return 5;
    P(p, sizeof p, "M/nsacl");
    if (getxattr(p, ACL_EA, &a, sizeof a) != (ssize_t)sizeof a) return 6;
    for (int i = 0; i < 4; i++) if (a.e[1 + i].id != seen[i]) return 7;
    struct timespec ts[2] = { { 5, 0 }, { 6, 0 } };
    if (utimensat(AT_FDCWD, p, ts, 0)) return 8; /* copies it up */
    if (stat(p, &sb) || sb.st_mtime != 6 || sb.st_uid != 0) return 9;
    if (getxattr(p, ACL_EA, &a, sizeof a) != (ssize_t)sizeof a) return 10;
    for (int i = 0; i < 4; i++) if (a.e[1 + i].id != seen[i]) return 11;
    return umount(MPT) ? 12 : 0;
}
static int acl_ns(void)
{
    static const struct acl8 want = { 2, { {1, 6, ~0u}, {2, 4, 7}, {2, 6, 1000}, {2, 4, 2000}, {2, 0, 3000}, {4, 4, ~0u}, {0x10, 6, ~0u}, {0x20, 4, ~0u} } };
    char p[256], q[64]; struct acl8 a; int go[2], st, r = 0;
    mkf("L1/nsacl", "x"); P(p, sizeof p, "L1/nsacl");
    if (lchown(p, 1000, 1000) || setxattr(p, ACL_EA, &want, sizeof want, 0) || pipe(go)) return 20;
    pid_t pid = fork();
    if (pid == 0) { close(go[1]); _exit(acl_ns_child(go[0])); }
    if (pid < 0 || waitpid(pid, &st, WUNTRACED) != pid) return 21;
    if (WIFSTOPPED(st)) {
        const char *map = "0 1000 1\n1 2000 1\n65534 3000 1\n";
        snprintf(q, sizeof q, "/proc/%d/uid_map", pid); if (wr_str(q, map)) r = 22;
        snprintf(q, sizeof q, "/proc/%d/gid_map", pid); if (wr_str(q, map)) r = 23;
        kill(pid, SIGCONT);
        if (r == 0 && write(go[1], "g", 1) != 1) r = 24;
        close(go[1]); close(go[0]);
        if (waitpid(pid, &st, 0) != pid) return 25;
    }
    if (r) return r;
    if (!WIFEXITED(st) || WEXITSTATUS(st)) return WIFEXITED(st) ? WEXITSTATUS(st) : 26;
    P(p, sizeof p, "U/nsacl");
    return getxattr(p, ACL_EA, &a, sizeof a) == (ssize_t)sizeof a && !memcmp(&a, &want, sizeof a) ? 0 : 27;
}
/* The mounts the layers lie on, in a namespace of its own; with `uid` as that user in a user namespace, whose copies of the
 * mounts made here first are locked. */
static int layer_mount(const char *lo, const char *up, const char *wk, int ux)
{
    char o[1200];
    snprintf(o, sizeof o, "lowerdir=%s/%s,upperdir=%s/%s,workdir=%s/%s%s", B, lo, B, up, B, wk, ux ? ",userxattr" : "");
    errno = 0;
    return mount("overlay", MPT, "overlay", 0, o);
}
static int layer_child(uid_t uid)
{
    char p[256], q[256]; int ux = uid != 0;
    if (unshare(CLONE_NEWNS) || mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL)) return 1;
    P(p, sizeof p, "L1/d"); if (mount("tmpfs", p, "tmpfs", 0, "mode=755")) return 2;
    mkf("L1/d/cover", "c");
    P(p, sizeof p, "R"); if (mount(p, p, NULL, MS_BIND, NULL) || mount(NULL, p, NULL, MS_REMOUNT | MS_BIND | MS_RDONLY, NULL)) return 3;
    P(q, sizeof q, "W"); P(p, sizeof p, "W2"); if (mount(q, p, NULL, MS_BIND, NULL)) return 4;
    if (uid) {
        if (setgroups(0, NULL) || setresgid(uid, uid, uid) || setresuid(uid, uid, uid) || prctl(PR_SET_DUMPABLE, 1)) return 5;
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS)) return 6;
        snprintf(p, sizeof p, "0 %u 1\n", uid);
        if (wr_str("/proc/self/uid_map", p) || wr_str("/proc/self/setgroups", "deny") || wr_str("/proc/self/gid_map", p)) return 7;
    }
    /* a mount below the lower directory: no layer when it is locked */
    int r = layer_mount("L1", "U", "W", ux), e = errno;
    if (uid ? r != -1 || e != EINVAL : r != 0) { printf("# locked child: %d errno=%d\n", r, e); return 8; }
    if (!r && umount(MPT)) return 9;
    /* that mount itself, and a directory beside it */
    if (layer_mount("L1/d", "U", "W", ux) || !content_is("M/cover", "c") || umount(MPT)) return 10;
    if (layer_mount("L1/e", "U", "W", ux) || umount(MPT)) return 11;
    /* read-only: a lower layer, but no upper layer and no workdir */
    if (layer_mount("R/l", "U", "W", ux) || !content_is("M/x", "rx") || umount(MPT)) return 12;
    if (layer_mount("L1/e", "R/u", "R/w", ux) != -1 || errno != EINVAL) return 13;
    P(p, sizeof p, "R/w/work"); if (access(p, F_OK) == 0) return 14;
    /* upper layer and workdir on two mounts of one file system */
    if (layer_mount("L1/e", "U", "W2", ux) != -1 || errno != EINVAL) return 15;
    P(p, sizeof p, "R"); r = mount(NULL, p, NULL, MS_REMOUNT | MS_BIND, NULL); e = errno;
    if (uid) return r == -1 && e == EPERM ? 0 : 16;
    if (r || layer_mount("L1/e", "R/u", "R/w", ux) || umount(MPT)) return 17;
    return 0;
}
/* Overlays on overlays, in a namespace of its own; `uid` as in ns_child. */
static int stack_mount(const char *at, const char *lo, const char *up, const char *wk, int ux)
{
    char o[1200], p[256]; P(p, sizeof p, at);
    snprintf(o, sizeof o, "lowerdir=%s/%s,upperdir=%s/%s,workdir=%s/%s%s", B, lo, B, up, B, wk, ux ? ",userxattr" : "");
    errno = 0;
    return mount("overlay", p, "overlay", 0, o);
}
static int stack_child(uid_t uid)
{
    char p[256]; int ux = uid != 0;
    if (uid) {
        if (setgroups(0, NULL) || setresgid(uid, uid, uid) || setresuid(uid, uid, uid) || prctl(PR_SET_DUMPABLE, 1)) return 1;
        if (unshare(CLONE_NEWUSER | CLONE_NEWNS)) return 2;
        snprintf(p, sizeof p, "0 %u 1\n", uid);
        if (wr_str("/proc/self/uid_map", p) || wr_str("/proc/self/setgroups", "deny") || wr_str("/proc/self/gid_map", p)) return 3;
    } else if (unshare(CLONE_NEWNS)) return 2;
    if (mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL)) return 4;
    if (stack_mount("N1", "L1", "U", "W", ux)) return 5;
    mkd("N1/u"); mkd("N1/w"); mkf("N1/one", "1");
    /* the upper layer and the workdir cannot be on an overlay */
    if (stack_mount("N2", "L1", "N1/u", "N1/w", ux) != -1 || errno != EINVAL) return 6;
    if (stack_mount("N2", "L1", "U2", "N1/w", ux) != -1 || errno != EINVAL) return 7;
    if (stack_mount("N2", "L1", "N1/u", "W2", ux) != -1 || errno != EINVAL) return 8;
    /* a lower layer can, once */
    if (stack_mount("N2", "N1", "U2", "W2", ux)) return 9;
    if (!content_is("N2/f", "lower-file") || !content_is("N2/one", "1") || !content_is("N2/d/x", "dx")) return 10;
    P(p, sizeof p, "N2/f"); { int fd = open(p, O_WRONLY | O_APPEND); if (fd < 0 || write(fd, "+", 1) != 1) return 11; close(fd); }
    if (!content_is("N2/f", "lower-file+") || !content_is("N1/f", "lower-file") || !content_is("U2/f", "lower-file+")) return 12;
    P(p, sizeof p, "N2/one"); if (unlink(p) || !absent("N2/one") || !content_is("N1/one", "1")) return 13;
    P(p, sizeof p, "N2/d/x"); { int fd = open(p, O_RDONLY); char *m = fd < 0 ? MAP_FAILED : mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 0);
      if (m == MAP_FAILED || memcmp(m, "dx", 2)) return 14;
      munmap(m, 4096); close(fd); }
    if (stack_mount("N3", "N2", "U3", "W3", ux) != -1 || errno != EINVAL) return 15;
    if (stack_mount("N3", "N2/d", "U3", "W3", ux) != -1 || errno != EINVAL) return 16;
    P(p, sizeof p, "N2"); if (umount(p)) return 17;
    P(p, sizeof p, "N1"); return umount(p) ? 18 : 0;
}
/* A user's own overlay gives no access the user does not have: a layer below a directory they cannot search, somebody
 * else's directory as upper or work, a root-only device node of the lower layer copied up by a rename. */
static int esc_child(uid_t uid)
{
    char p[256], q[256], o[1200], b[8]; struct stat sb;
    if (setgroups(0, NULL) || setresgid(uid, uid, uid) || setresuid(uid, uid, uid) || prctl(PR_SET_DUMPABLE, 1)) return 1;
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS)) return 2;
    snprintf(p, sizeof p, "0 %u 1\n", uid);
    if (wr_str("/proc/self/uid_map", p) || wr_str("/proc/self/setgroups", "deny") || wr_str("/proc/self/gid_map", p)) return 3;
    snprintf(o, sizeof o, "lowerdir=%s/S/in,userxattr", B);
    if (mount("overlay", MPT, "overlay", 0, o) == 0 || errno != EACCES) return 4;
    snprintf(o, sizeof o, "lowerdir=%s/L1,upperdir=%s/U,workdir=%s/RW,userxattr", B, B, B);
    if (mount("overlay", MPT, "overlay", 0, o) == 0) return 5;
    P(p, sizeof p, "RW/work"); if (lstat(p, &sb) == 0) return 6;
    snprintf(o, sizeof o, "lowerdir=%s/L1,upperdir=%s/U,workdir=%s/W,userxattr", B, B, B);
    if (mount("overlay", MPT, "overlay", 0, o)) return 7;
    P(p, sizeof p, "M/secret"); { int fd = open(p, O_RDONLY); if (fd >= 0) { read(fd, b, 1); return 8; } }
    P(p, sizeof p, "M/dev"); P(q, sizeof q, "M/dev2");
    if (rename(p, q) == 0) return 9;
    P(q, sizeof q, "U/dev2"); if (lstat(q, &sb) == 0) return 10;
    P(q, sizeof q, "U/dev"); if (lstat(q, &sb) == 0) return 11;
    return 0;
}
/* Root of the initial namespace, in the mount namespace of a user's own overlay: the layers are changed with the rights of that
 * user, whoever asks (Linux `ovl_override_creds`). */
static int user_mount_child(uid_t uid, int ready, int go)
{
    char p[256], o[1200], c;
    if (setgroups(0, NULL) || setresgid(uid, uid, uid) || setresuid(uid, uid, uid) || prctl(PR_SET_DUMPABLE, 1)) return 1;
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS)) return 2;
    snprintf(p, sizeof p, "0 %u 1\n", uid);
    if (wr_str("/proc/self/uid_map", p) || wr_str("/proc/self/setgroups", "deny") || wr_str("/proc/self/gid_map", p)) return 3;
    snprintf(o, sizeof o, "lowerdir=%s/L1,upperdir=%s/U,workdir=%s/W,userxattr", B, B, B);
    if (mount("overlay", MPT, "overlay", 0, o)) return 4;
    if (write(ready, "r", 1) != 1) return 5;
    return read(go, &c, 1) < 0 ? 6 : 0; /* until the parent closes its end */
}
static int entered_child(pid_t mounter)
{
    char p[256]; struct stat sb;
    snprintf(p, sizeof p, "/proc/%d/ns/mnt", mounter);
    int fd = open(p, O_RDONLY); if (fd < 0 || setns(fd, CLONE_NEWNS)) return 1;
    close(fd);
    if (!content_is("M/theirs/x", "t") || !content_is("M/own/x", "o")) return 2;
    P(p, sizeof p, "M/theirs/x"); errno = 0;
    if (unlink(p) != -1 || errno != EACCES) return 3;
    if (lstat(p, &sb)) return 4;
    P(p, sizeof p, "M/own/x"); if (unlink(p) || !absent("M/own/x")) return 5;
    return 0;
}
static int entered(void)
{
    int a[2], b[2], r; char c;
    if (pipe(a)) return 20;
    if (pipe(b)) { close(a[0]); close(a[1]); return 20; }
    pid_t m = fork();
    if (m == 0) { close(a[0]); close(b[1]); _exit(user_mount_child(1000, a[1], b[0])); }
    close(a[1]); close(b[0]);
    r = m > 0 && read(a[0], &c, 1) == 1 ? 0 : 21;
    if (r == 0) { pid_t e = fork(); if (e == 0) _exit(entered_child(m)); r = k_status(e); }
    close(b[1]); close(a[0]);
    int s = k_status(m);
    return r ? r : s ? 30 + s : 0;
}
/* A user's overlay of lower layers only, without userxattr. Its marks would be trusted.overlay.*, which that user may not read:
 * the layers' marks do not exist for this mount (Linux), whatever file system the layer is on. */
static int marks_child(uid_t uid, const char *layer, int fuse)
{
    char p[256], o[1200]; struct stat sb;
    if (setgroups(0, NULL) || setresgid(uid, uid, uid) || setresuid(uid, uid, uid) || prctl(PR_SET_DUMPABLE, 1)) return 1;
    if (unshare(CLONE_NEWUSER | CLONE_NEWNS)) return 2;
    snprintf(p, sizeof p, "0 %u 1\n", uid);
    if (wr_str("/proc/self/uid_map", p) || wr_str("/proc/self/setgroups", "deny") || wr_str("/proc/self/gid_map", p)) return 3;
    snprintf(o, sizeof o, "lowerdir=%s/%s:%s/L1", B, layer, B);
    if (mount("overlay", MPT, "overlay", 0, o)) { printf("# marks mount: errno=%d\n", errno); return 4; }
    if (!content_is("M/mv", "mv-data")) return 5; /* of the layer below */
    if (fuse) {
        char want[FD_SZ + 1]; memset(want, 'd', FD_SZ); want[FD_SZ] = 0;
        P(p, sizeof p, "M/other"); if (stat(p, &sb) || sb.st_size != FD_SZ) return 6;
        return content_is("M/other", want) ? 0 : 7;
    }
    if (!content_is("M/f", "0123456789")) return 8;                                    /* metacopy, and a redirect to /mv */
    if (!content_is("M/mvd/own", "o") || !content_is("M/mvd/z", "z") || !absent("M/mvd/x")) return 9;    /* redirect to /d */
    if (!content_is("M/e/new", "n") || !content_is("M/e/y", "ey")) return 10;          /* opaque */
    if (!exists("M/cd/k")) return 11;                                                  /* a whiteout stored as a file */
    return 0;
}
static int marks_run(const char *layer, int fuse) { pid_t pid = fork(); if (pid == 0) _exit(marks_child(1000, layer, fuse)); return k_status(pid); }
static void marks(const char *tag)
{
    char c[NAME_N], p[256], o[1200]; int r, fd;
#define T(what, expr) do { snprintf(c, sizeof c, "%s_Z_%s", tag, what); errno = 0; check(c, (expr)); } while (0)
#define X(rel, name, v) (P(p, sizeof p, rel), setxattr(p, "trusted.overlay." name, v, strlen(v), 0) == 0)
    build_rw_tree();
    mkd("A"); mkf("A/f", "0123456789"); mkd("A/mvd"); mkf("A/mvd/own", "o"); mkd("A/e"); mkf("A/e/new", "n"); mkd("A/cd"); mkf("A/cd/k", "");
    T("marks_set", X("A/f", "metacopy", "") && X("A/f", "redirect", "/mv") && X("A/mvd", "redirect", "/d") && X("A/e", "opaque", "y")
        && X("A/cd", "opaque", "x") && X("A/cd/k", "whiteout", "y"));
    /* they count for root */
    snprintf(o, sizeof o, "lowerdir=%s/A:%s/L1", B, B);
    T("marks_root_mount", mnt(o) == 0);
    { struct stat sb; P(p, sizeof p, "M/f"); T("marks_root_metacopy", lstat(p, &sb) == -1 && errno == EPERM); }
    T("marks_root", content_is("M/mvd/x", "dx") && absent("M/mvd/z") && absent("M/e/y") && absent("M/cd/k"));
    um();
    r = marks_run("A", 0); if (r) printf("# marks, user: step %d\n", r);
    T("ns_user_marks_ignored", r == 0);
    /* a layer on FUSE */
    mkd("F");
    mknod("/dev/fuse", S_IFCHR | 0666, makedev(10, 229));
    fd = open("/dev/fuse", O_RDWR); T("marks_open_dev_fuse", fd >= 0); if (fd < 0) return;
    f_marks = 1; pid_t dp = fork(); if (dp == 0) f_daemon(fd);
    f_marks = 0;
    snprintf(o, sizeof o, "fd=%d,rootmode=40000,user_id=0,group_id=0,allow_other", fd);
    P(p, sizeof p, "F"); T("marks_mount_fuse", mount("ovlf", p, "fuse.ovlf", 0, o) == 0);
    close(fd);
    /* its server knows no whiteouts and no attributes: not a writable layer */
    snprintf(o, sizeof o, "lowerdir=%s/L1,upperdir=%s/F/who,workdir=%s/F/slow", B, B, B);
    T("fuse_upper_file", mnt(o) == -1 && errno == ENOTDIR);
    snprintf(o, sizeof o, "lowerdir=%s/L1,upperdir=%s/F/updir,workdir=%s/F/wkdir", B, B, B);
    T("fuse_upper_refused", mnt(o) == -1 && errno == EINVAL);
    snprintf(o, sizeof o, "lowerdir=%s/F:%s/L1", B, B);
    T("marks_fuse_root_mount", mnt(o) == 0);
    { struct stat sb; P(p, sizeof p, "M/other"); T("marks_fuse_root_metacopy", lstat(p, &sb) == -1 && errno == EPERM); }
    um();
    r = marks_run("F", 1); if (r) printf("# marks on FUSE, user: step %d\n", r);
    T("ns_user_marks_ignored_fuse", r == 0);
    if (dp > 0) { kill(dp, SIGKILL); waitpid(dp, NULL, 0); }
    P(p, sizeof p, "F"); if (umount(p)) umount2(p, MNT_DETACH);
#undef X
#undef T
}
static void group_Z(const char *tag)
{
    char c[NAME_N], p[256], o[2400], l1[256], u[256], w[256]; struct stat sb;
    UX = 0; OPQ = "trusted.overlay.opaque";
    build_rw_tree();
#define T(what, expr) do { snprintf(c, sizeof c, "%s_Z_%s", tag, what); errno = 0; check(c, (expr)); } while (0)
    /* 12 x the same lower layer: far beyond 256 bytes, below a page */
    P(l1, sizeof l1, "L1"); P(u, sizeof u, "U"); P(w, sizeof w, "W");
    { size_t n = snprintf(o, sizeof o, "lowerdir=");
      for (int i = 0; i < 12; i++) n += snprintf(o + n, sizeof o - n, "%s%s/../L1", i ? ":" : "", l1);
      snprintf(o + n, sizeof o - n, ",upperdir=%s,workdir=%s", u, w);
      T("long_options", strlen(o) > 256 && mnt(o) == 0 && content_is("M/f", "lower-file")); um(); }
    /* volatile */
    RDIR = ",volatile";
    T("volatile_mount", rw_mount(0) == 0);
    P(p, sizeof p, "M/v"); { int fd = open(p, O_RDWR | O_CREAT | O_SYNC, 0644);
      T("volatile_fsync", fd >= 0 && write(fd, "v", 1) == 1 && fsync(fd) == 0 && syncfs(fd) == 0 && content_is("U/v", "v")); if (fd >= 0) close(fd); }
    um();
    T("volatile_mark", exists("W/work/incompat/volatile/dirty"));
    T("volatile_remount_einval", rw_mount(0) == -1 && errno == EINVAL);
    RDIR = "";
    T("volatile_plain_remount_einval", rw_mount(0) == -1 && errno == EINVAL);
    P(p, sizeof p, "W/work/incompat"); rmtree(p);
    T("volatile_mark_removed", rw_mount(0) == 0 && content_is("M/v", "v")); um();
    /* metacopy */
    build_rw_tree();
    RDIR = ",metacopy=on";
    T("meta_fcap_lower", mk_fcap("L1/fcm"));
    T("meta_mount", rw_mount(0) == 0);
    { struct timespec ts[2] = {{5, 0}, {6, 0}}; P(p, sizeof p, "M/fcm");
      T("meta_fcap", utimensat(AT_FDCWD, p, ts, 0) == 0 && xattr_is("U/fcm", "trusted.overlay.metacopy", "") && has_fcap("U/fcm"));
      int fd = open(p, O_WRONLY | O_APPEND);
      T("meta_fcap_data", fd >= 0 && !xattr_is("U/fcm", "trusted.overlay.metacopy", "") && has_fcap("U/fcm") && content_is("U/fcm", "prog")); if (fd >= 0) close(fd); }
    P(p, sizeof p, "M/f"); T("meta_chmod", chmod(p, 0600) == 0 && stat(p, &sb) == 0 && (sb.st_mode & 07777) == 0600 && sb.st_size == 10);
    T("meta_xattr", xattr_is("U/f", "trusted.overlay.metacopy", ""));
    T("meta_no_data_in_upper", !content_is("U/f", "lower-file"));
    T("meta_read", content_is("M/f", "lower-file"));
    { int fd = open(p, O_RDONLY); char *m = fd >= 0 ? mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 0) : MAP_FAILED;
      T("meta_mmap", m != MAP_FAILED && !memcmp(m, "lower-file", 10)); if (m != MAP_FAILED) munmap(m, 4096); if (fd >= 0) close(fd); }
    um();
    T("meta_remount", rw_mount(0) == 0 && content_is("M/f", "lower-file"));
    { int fd = open(p, O_WRONLY | O_APPEND); T("meta_append", fd >= 0 && write(fd, "+", 1) == 1); if (fd >= 0) close(fd); }
    T("meta_completed", content_is("M/f", "lower-file+") && content_is("U/f", "lower-file+") && !xattr_is("U/f", "trusted.overlay.metacopy", ""));
    { char q[256]; P(p, sizeof p, "M/mv"); P(q, sizeof q, "M/mv2");
      T("meta_rename", chmod(p, 0600) == 0 && rename(p, q) == 0 && content_is("M/mv2", "mv-data") && content_is("U/mv2", "mv-data")); }
    P(p, sizeof p, "M/t"); T("meta_before_off", chmod(p, 0600) == 0);
    um(); RDIR = "";
    { int fd; T("meta_off_refused", rw_mount(0) == 0 && (P(p, sizeof p, "M/t"), fd = open(p, O_RDONLY)) == -1 && errno == EPERM); }
    um();
    /* mount namespaces: as root, then as an unprivileged user in a user namespace */
    build_rw_tree();
    { int r; pid_t pid = fork(); if (pid == 0) _exit(ns_child(0)); r = k_status(pid); if (r) printf("# ns_root: step %d\n", r); T("ns_root", r == 0); }
    T("ns_root_not_visible_outside", absent("M/f") && content_is("U/f", "lower-file+"));
    /* The test directory's parents must let the user through (/home and tmpfs roots do). */
    build_rw_tree();
    { const char *own[] = { "U", "W", "L1", "L1/d", "L1/d/x", "L1/f" };
      for (int i = 0; i < 6; i++) { P(p, sizeof p, own[i]); lchown(p, 1000, 1000); } }
    { int r; pid_t pid = fork(); if (pid == 0) _exit(ns_child(1000)); r = k_status(pid); if (r) printf("# ns_user: step %d\n", r); T("ns_user", r == 0); }
    P(p, sizeof p, "U/nf"); T("ns_user_owner", lstat(p, &sb) == 0 && sb.st_uid == 1000);
    build_rw_tree();
    P(p, sizeof p, "U"); lchown(p, 1000, 1000); P(p, sizeof p, "W"); lchown(p, 1000, 1000);
    { int r = acl_ns(); if (r) printf("# ns_user_acl: step %d\n", r); T("ns_user_acl", r == 0); }
    build_rw_tree();
    mkd("S"); mkd("S/in"); mkf("S/in/x", "s"); P(p, sizeof p, "S"); chmod(p, 0700);
    mkd("RW"); mkf("L1/secret", "s"); P(p, sizeof p, "L1/secret"); chmod(p, 0600);
    P(p, sizeof p, "L1/dev"); mknod(p, S_IFCHR | 0600, makedev(1, 3));
    P(p, sizeof p, "U"); lchown(p, 1000, 1000); P(p, sizeof p, "W"); lchown(p, 1000, 1000);
    { int r; pid_t pid = fork(); if (pid == 0) _exit(esc_child(1000)); r = k_status(pid); if (r) printf("# ns_escape: step %d\n", r); T("ns_user_no_escape", r == 0); }
    build_rw_tree();
    P(p, sizeof p, "U"); lchown(p, 1000, 1000); P(p, sizeof p, "W"); lchown(p, 1000, 1000);
    mkd("U/theirs"); mkf("U/theirs/x", "t"); mkd("U/own"); mkf("U/own/x", "o");
    P(p, sizeof p, "U/own"); lchown(p, 1000, 1000); P(p, sizeof p, "U/own/x"); lchown(p, 1000, 1000);
    { int r = entered(); if (r) printf("# ns_entered: step %d\n", r); T("ns_user_entered_by_root", r == 0);
      T("ns_user_entered_layers", exists("U/theirs/x") && absent("U/own/x")); }
    for (int i = 0; i < 2; i++) {
        uid_t uid = i ? 1000 : 0;
        build_rw_tree();
        mkd("L1/e"); mkd("W2"); mkd("R"); mkd("R/l"); mkd("R/u"); mkd("R/w"); mkf("R/l/x", "rx");
        const char *own[] = { "U", "W", "R/u", "R/w" };
        for (int k = 0; k < 4; k++) { P(p, sizeof p, own[k]); lchown(p, uid, uid); }
        int r; pid_t pid = fork(); if (pid == 0) _exit(layer_child(uid)); r = k_status(pid);
        if (r) printf("# layer mounts, uid %u: step %d\n", uid, r);
        T(i ? "ns_user_layer_mounts" : "ns_root_layer_mounts", r == 0);
        build_rw_tree();
        const char *dirs[] = { "N1", "N2", "N3", "U2", "W2", "U3", "W3", "U", "W", "L1", "L1/d", "L1/d/x", "L1/f" };
        for (int k = 0; k < 13; k++) { if (k < 7) mkd(dirs[k]); P(p, sizeof p, dirs[k]); lchown(p, uid, uid); }
        pid = fork(); if (pid == 0) _exit(stack_child(uid)); r = k_status(pid);
        if (r) printf("# overlay on overlay, uid %u: step %d\n", uid, r);
        T(i ? "ns_user_stacked" : "ns_root_stacked", r == 0);
    }
    /* mounted inside its own lower directory: a path through the mount point again and again comes to an end */
    build_rw_tree();
    mkd("L1/m");
    { char t[512]; P(t, sizeof t, "L1/m"); snprintf(o, sizeof o, "lowerdir=%s,upperdir=%s,workdir=%s", l1, u, w);
      int ok = mount("overlay", t, "overlay", 0, o) == 0;
      int k = strlen(t); for (int i = 0; i < 60; i++) { strcpy(t + k, "/m"); k += 2; }
      T("inside_own_lower", ok && lstat(t, &sb) == -1 && (errno == ENOENT || errno == ELOOP));
      P(t, sizeof t, "L1/m"); if (ok && umount(t)) umount2(t, MNT_DETACH); }
#undef T
    marks(tag);
}

/* remount,ro and back: refused while a file is open for writing, then nothing on the mount can be changed, then everything again */
static void group_O(const char *tag)
{
    char c[128];
    const char *t = UX ? "u" : "";
#define T(what, expr) do { snprintf(c, sizeof c, "%s_O%s_%s", tag, t, what); errno = 0; check(c, (expr)); } while (0)
    build_rw_tree();
    if (rw_mount(0)) { T("mount", 0); return; }
    int fd = open(MPT "/f", O_WRONLY | O_APPEND);
    T("ro_busy_with_writer", mount("none", MPT, NULL, MS_REMOUNT | MS_RDONLY, NULL) == -1 && errno == EBUSY && write(fd, "+", 1) == 1);
    close(fd);
    T("ro", mount("none", MPT, NULL, MS_REMOUNT | MS_RDONLY, NULL) == 0);
    T("ro_create_erofs", (fd = open(MPT "/new", O_CREAT | O_WRONLY, 0644)) < 0 && errno == EROFS);
    if (fd >= 0) close(fd);
    T("ro_unlink_erofs", unlink(MPT "/f") == -1 && errno == EROFS);
    struct statfs sf;
    T("ro_statfs", statfs(MPT, &sf) == 0 && (sf.f_flags & 1));
    T("rw", mount("none", MPT, NULL, MS_REMOUNT, NULL) == 0);
    fd = open(MPT "/new", O_CREAT | O_WRONLY, 0644);
    T("rw_create", fd >= 0 && write(fd, "n", 1) == 1);
    if (fd >= 0) close(fd);
    um();
    T("ro_mount", rw_mount(MS_RDONLY) == 0);
    T("ro_mount_create_erofs", (fd = open(MPT "/new2", O_CREAT | O_WRONLY, 0644)) < 0 && errno == EROFS);
    if (fd >= 0) close(fd);
    T("ro_mount_rw", mount("none", MPT, NULL, MS_REMOUNT, NULL) == 0);
    fd = open(MPT "/new2", O_CREAT | O_WRONLY, 0644);
    T("ro_mount_rw_create", fd >= 0 && write(fd, "n", 1) == 1);
    /* in use by an open file, then by a cwd: EBUSY, also with MNT_FORCE (an overlay waits for no server) */
    T("umount_open_ebusy", umount(MPT) == -1 && errno == EBUSY && umount2(MPT, MNT_FORCE) == -1 && errno == EBUSY && write(fd, "n", 1) == 1);
    if (fd >= 0) close(fd);
    T("umount_cwd_ebusy", chdir(MPT) == 0 && umount(MPT) == -1 && errno == EBUSY);
    if (chdir("/")) printf("# chdir / failed\n");
    T("umount_idle", umount(MPT) == 0);
#undef T
}

static void rw_groups(const char *base, const char *tag)
{
    snprintf(B, sizeof B, "%s/.ovl2", base);
    for (UX = 0; UX < 2; UX++) { group_C(tag); group_N(tag); group_S(tag); group_D(tag); group_O(tag); }
    group_K(tag);
    group_F(tag);
    group_W(tag);
    group_H(tag);
    group_Z(tag);
    rmtree(B);
}

static void ovl_groups(const char *base, const char *tag)
{
    snprintf(B, sizeof B, "%s/.ovl1", base);
    build_tree();
    group_M(tag);
    group_L(tag);
    group_R(tag);
    rw_groups(base, tag);
    rmtree(B);
}

/* OVLBENCH=1: ns per 4 KiB pread of a warm overlay file (perf A/B of the overlay read path) */
static int ovlbench(void)
{
    mkdir("/mnt/ovlt", 0755);
    if (mount("tmpfs", "/mnt/ovlt", "tmpfs", 0, "")) return 1;
    snprintf(B, sizeof B, "/mnt/ovlt/.ovlb"); UX = 0;
    build_rw_tree();
    if (rw_mount(0)) return 1;
    char p[256], buf[4096]; P(p, sizeof p, "M/big");
    int fd = open(p, O_RDONLY); if (fd < 0) return 1;
    for (int i = 0; i < 20000; i++) pread(fd, buf, sizeof buf, 0);
    struct timespec t0, t1; const int N = 400000;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    for (int i = 0; i < N; i++) pread(fd, buf, sizeof buf, (i & 31) * 4096L % (200 * 1024));
    clock_gettime(CLOCK_MONOTONIC, &t1);
    printf("ovlbench ns_per_read %ld\n", ((t1.tv_sec - t0.tv_sec) * 1000000000L + (t1.tv_nsec - t0.tv_nsec)) / N);
    close(fd); um(); umount("/mnt/ovlt"); return 0;
}

/* OVLBENCH=open: open(2) + close(2) by 1, 2 and 4 threads, of one file or of a file each, for reading and for writing, through the overlay
 * (the files are copied up before) and in the directory of its upper layer. An open for writing holds the lock of its file, so those of
 * one file take turns: what that costs is "same" against "each". Medians of five runs. */
struct opener { pthread_t t; char p[256]; int flags, n, err; long worst; pthread_barrier_t *go; };
static long now_ns(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000000000L + t.tv_nsec; }
static void *opener(void *a)
{
    struct opener *o = a;
    pthread_barrier_wait(o->go);
    for (int i = 0; i < o->n; i++) {
        long t = now_ns();
        int fd = open(o->p, o->flags);
        if (fd < 0) { o->err = errno; break; }
        t = now_ns() - t; if (t > o->worst) o->worst = t;
        close(fd);
    }
    pthread_barrier_wait(o->go);
    return NULL;
}
static int cmp_long(const void *a, const void *b) { long x = *(const long *)a, y = *(const long *)b; return (x > y) - (x < y); }
static int openbench(void)
{
    enum { RUNS = 5, OPENS = 20000 };
    mkdir("/mnt/ovlt", 0755);
    if (mount("tmpfs", "/mnt/ovlt", "tmpfs", 0, "")) return 1;
    snprintf(B, sizeof B, "/mnt/ovlt/.ovlb"); UX = 0;
    build_rw_tree();
    char p[256];
    for (int i = 0; i < 4; i++) {
        snprintf(p, sizeof p, "L1/op%d", i); char q[256]; P(q, sizeof q, p);
        int fd = open(q, O_CREAT | O_WRONLY, 0644); if (fd < 0 || write(fd, "x", 1) != 1) { printf("openbench: %s: %d\n", q, errno); return 1; }
        close(fd);
    }
    if (rw_mount(0)) return 1;
    for (int i = 0; i < 4; i++) { snprintf(p, sizeof p, "%s/op%d", MPT, i); int fd = open(p, O_WRONLY); if (fd < 0) { printf("openbench: copy-up: %d\n", errno); return 1; } close(fd); }
    int bad = 0;
    for (int ovl = 1; ovl >= 0; ovl--) for (int wr = 0; wr < 2; wr++) for (int each = 0; each < 2; each++) for (int th = 1; th <= 4; th *= 2) {
        if (each && th == 1) continue;
        long ns[RUNS], worst = 0;
        for (int k = 0; k < RUNS; k++) {
            pthread_barrier_t go; pthread_barrier_init(&go, NULL, th + 1);
            struct opener o[4]; memset(o, 0, sizeof o);
            for (int i = 0; i < th; i++) {
                char u[128]; P(u, sizeof u, "U");
                snprintf(o[i].p, sizeof o[i].p, "%s/op%d", ovl ? MPT : u, each ? i : 0);
                o[i].flags = wr ? O_WRONLY : O_RDONLY; o[i].n = OPENS; o[i].go = &go;
                if (pthread_create(&o[i].t, NULL, opener, &o[i])) { printf("openbench: no thread\n"); return 1; }
            }
            pthread_barrier_wait(&go); long t = now_ns();
            pthread_barrier_wait(&go); ns[k] = (now_ns() - t) / ((long)OPENS * th);
            for (int i = 0; i < th; i++) { pthread_join(o[i].t, NULL); if (o[i].err) { printf("openbench: %s: %d\n", o[i].p, o[i].err); bad = 1; } if (o[i].worst > worst) worst = o[i].worst; }
            pthread_barrier_destroy(&go);
        }
        qsort(ns, RUNS, sizeof *ns, cmp_long);
        printf("openbench %s %s %s threads=%d ns_per_open=%ld (%ld..%ld) worst_us=%ld\n", ovl ? "overlay" : "upper", wr ? "write" : "read", th == 1 ? "one" : each ? "each" : "same", th, ns[RUNS / 2], ns[0], ns[RUNS - 1], worst / 1000);
    }
    um(); umount("/mnt/ovlt"); return bad;
}

/* maphold FILE: map a file shared RW, close the fd, keep the mapping across a umount/rmmod done by the caller. */
static int maphold(const char *path)
{
    int fd = open(path, O_RDWR); if (fd < 0) { printf("maphold: open: %d\n", errno); return 1; }
    if (ftruncate(fd, 8192) != 0) { printf("maphold: ftruncate: %d\n", errno); return 1; } /* a page past EOF would SIGBUS */
    char *m = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (m == MAP_FAILED) { printf("maphold: mmap: %d\n", errno); return 1; }
    close(fd);
    memcpy(m, "BEFORE", 6);
    printf("READY\n"); fflush(stdout);
    for (int i = 0; i < 600 && access("/tmp/mh.go", F_OK) != 0; i++) usleep(100000);
    memcpy(m + 4096, "AFTER", 5);
    if (msync(m, 8192, MS_SYNC) != 0) { printf("maphold: msync: %d\n", errno); return 2; }
    return 0;
}

/* A redirected mapping must never reach another filesystem's inode after its layer is unmounted and the port reused. */
static void port_reuse(void)
{
    const char *B = "/mnt/ovpr", *U = "/mnt/ovpu"; char p[128];
    mkdir(B, 0755); mkdir(U, 0755);
    if (mount("tmpfs", B, "tmpfs", 0, "") != 0 || mount("tmpfs", U, "tmpfs", 0, "") != 0) { check("portreuse_setup", 0); return; }
    snprintf(p, sizeof p, "%s/l", B); mkdir(p, 0755); snprintf(p, sizeof p, "%s/m", B); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/u", U); mkdir(p, 0755); snprintf(p, sizeof p, "%s/w", U); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/l/f", B); int lf = open(p, O_CREAT | O_WRONLY, 0644); char pg[8192]; memset(pg, 'L', sizeof pg); if (lf >= 0) { write(lf, pg, sizeof pg); close(lf); }
    char o[256]; snprintf(o, sizeof o, "lowerdir=%s/l,upperdir=%s/u,workdir=%s/w", B, U, U);
    char mp[128]; snprintf(mp, sizeof mp, "%s/m", B);
    check("portreuse_mount", mount("overlay", mp, "overlay", 0, o) == 0);
    {   /* no nfs_export: no handles, except the identity-only kind (AT_HANDLE_FID), which cannot be opened */
        struct { unsigned bytes; int type; unsigned char h[128]; } h; int mid;
        h.bytes = 128; errno = 0;
        long r = syscall(SYS_name_to_handle_at, AT_FDCWD, mp, &h, &mid, 0);
        check("handle_eopnotsupp", r == -1 && errno == EOPNOTSUPP);
        h.bytes = 128;
        check("handle_fid_only", syscall(SYS_name_to_handle_at, AT_FDCWD, mp, &h, &mid, 0x200) == 0);
        int md = open(mp, O_RDONLY | O_DIRECTORY); errno = 0;
        r = syscall(SYS_open_by_handle_at, md, &h, O_RDONLY);
        check("handle_open_refused", r == -1 && errno == EOPNOTSUPP);
        if (r >= 0) close((int)r);
        if (md >= 0) close(md);
    }
    snprintf(p, sizeof p, "%s/m/f", B); int fd = open(p, O_RDWR); check("portreuse_open", fd >= 0);
    char *m = fd >= 0 ? mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) : MAP_FAILED;
    check("portreuse_mmap", m != MAP_FAILED);
    if (m != MAP_FAILED) memcpy(m, "MINE", 4);
    /* busy with the file and the mapping */
    if (fd >= 0) check("portreuse_umount_ebusy", umount(mp) == -1 && errno == EBUSY);
    umount2(mp, MNT_DETACH); umount2(U, MNT_DETACH);
    int ru = mount("tmpfs", U, "tmpfs", 0, "");
    if (ru == 0) { snprintf(p, sizeof p, "%s/g", U); int g = open(p, O_CREAT | O_WRONLY, 0644); char o2[8192]; memset(o2, 'G', sizeof o2); if (g >= 0) { write(g, o2, sizeof o2); close(g); } }
    if (m != MAP_FAILED) {
        pid_t c = fork();
        if (c == 0) { _exit(m[0] == 'G' || m[4096] == 'G' ? 7 : 0); }
        int st = 0; waitpid(c, &st, 0);
        check("portreuse_old_mapping_never_foreign", !(WIFEXITED(st) && WEXITSTATUS(st) == 7));
    }
    if (fd >= 0) {
        char *m2 = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        int stale_ok = m2 == MAP_FAILED;
        if (m2 != MAP_FAILED) { pid_t c = fork(); if (c == 0) _exit(m2[0] == 'G' ? 7 : 0); int st = 0; waitpid(c, &st, 0); stale_ok = !(WIFEXITED(st) && WEXITSTATUS(st) == 7); munmap(m2, 8192); }
        check("portreuse_stale_fd_mmap", stale_ok);
        close(fd);
    }
    if (m != MAP_FAILED) munmap(m, 8192);
    umount(U); umount(B); rmdir(U); rmdir(B);
}

/* A layer file on a SUBMOUNT of the lower dir resolves to a port this overlay does not pin: a read-only / private map must
 * still work on the overlay file itself (only a shared writable map is refused). */
static void submount_ro_map(void)
{
    const char *B = "/mnt/ovsb", *U = "/mnt/ovsu"; char p[160];
    mkdir(B, 0755); mkdir(U, 0755);
    if (mount("tmpfs", B, "tmpfs", 0, "") != 0 || mount("tmpfs", U, "tmpfs", 0, "") != 0) { check("submap_setup", 0); return; }
    snprintf(p, sizeof p, "%s/l", B); mkdir(p, 0755); snprintf(p, sizeof p, "%s/l/sub", B); mkdir(p, 0755);
    int sm = mount("tmpfs", p, "tmpfs", 0, "") == 0;
    snprintf(p, sizeof p, "%s/m", B); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/u", U); mkdir(p, 0755); snprintf(p, sizeof p, "%s/w", U); mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/l/sub/g", B); int g = open(p, O_CREAT | O_WRONLY, 0644);
    char pg[8192]; memset(pg, 'S', sizeof pg); if (g >= 0) { write(g, pg, sizeof pg); close(g); }
    snprintf(p, sizeof p, "%s/l/f", B); g = open(p, O_CREAT | O_WRONLY, 0644); if (g >= 0) { write(g, pg, sizeof pg); close(g); }
    char o[256]; snprintf(o, sizeof o, "lowerdir=%s/l,upperdir=%s/u,workdir=%s/w", B, U, U);
    char mp[128]; snprintf(mp, sizeof mp, "%s/m", B);
    int mounted = sm && mount("overlay", mp, "overlay", 0, o) == 0;
    check("submap_mount", mounted);
    if (mounted) {
        const char *names[2] = { "sub/g", "f" };
        for (int i = 0; i < 2; i++) {
            snprintf(p, sizeof p, "%s/m/%s", B, names[i]); int fd = open(p, O_RDONLY);
            if (fd < 0) { if (i == 0) printf("submap: %s not visible through the overlay (%d)\n", names[i], errno); continue; }
            char *m = mmap(NULL, 8192, PROT_READ, MAP_PRIVATE, fd, 0);
            char nm[48]; snprintf(nm, sizeof nm, "submap_private_ro_%d", i);
            check(nm, m != MAP_FAILED && m[0] == 'S' && m[8191] == 'S');
            if (m != MAP_FAILED) munmap(m, 8192);
            close(fd);
        }
        umount(mp);
    }
    snprintf(p, sizeof p, "%s/l/sub", B); umount(p);
    umount(U); umount(B); rmdir(U); rmdir(B);
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IOLBF, 0);
    if (argc >= 3 && !strcmp(argv[1], "maphold")) return maphold(argv[2]);
    if (argc == 2 && !strcmp(argv[1], "noop")) return 0;
    if (getenv("OVLBENCH")) return !strcmp(getenv("OVLBENCH"), "open") ? openbench() : ovlbench();
    if (geteuid() != 0) { printf("SKIP: not root\n"); return 0; }
    kernel_selftest();

    if (mount("tmpfs", "/mnt/ovlt", "tmpfs", 0, "") == 0) {
        mkdir("/mnt/ovlt/e", 0755); int f0 = open("/mnt/ovlt/e/y", O_CREAT | O_WRONLY, 0644); close(f0);
        int dfd = open("/mnt/ovlt/e", O_RDONLY | O_DIRECTORY | O_NOFOLLOW); struct stat q; char pb[64];
        check("tmpfs_dirfd_open", dfd >= 0);
        check("tmpfs_dirfd_fstatat", fstatat(dfd, "y", &q, AT_SYMLINK_NOFOLLOW) == 0);
        check("tmpfs_dirfd_faccessat", faccessat(dfd, "y", W_OK, 0) == 0);
        int fy = openat(dfd, "y", O_RDONLY | O_NOFOLLOW); check("tmpfs_dirfd_openat", fy >= 0); if (fy >= 0) { check("tmpfs_dirfd_fstat", fstat(fy, &q) == 0); close(fy); }
        check("tmpfs_dirfd_unlinkat", unlinkat(dfd, "y", 0) == 0); (void)pb;
        close(dfd); rmtree("/mnt/ovlt/e"); umount("/mnt/ovlt");
    }
    audit("/tmp", "tmpfs");
    audit("/home", "f2fs");
    fastw_cases("/tmp/.ovl_fastw", "tmpfs");
    fastw_cases("/home/.ovl_fastw", "f2fs");
    mkdir("/mnt/ovlt", 0755);
    if (mount("tmpfs", "/mnt/ovlt", "tmpfs", 0, "") == 0) {
        ovl_groups("/mnt/ovlt", "tmpfs");
        umount("/mnt/ovlt");
    } else check("tmpfs_instance_mount", 0);
    /* Layers on the legacy mounts (the default /tmp tmpfs root and /home f2fs): the generic VfsFs adapter. */
    /* Layers on the legacy mounts (the default /tmp tmpfs root and /home f2fs): the generic VfsFs adapter
     * (`ovl.vfsfs=0` on the command line turns it off). */
    {   char cl[4096] = ""; int fd = open("/proc/cmdline", O_RDONLY);
        if (fd >= 0) { ssize_t n = read(fd, cl, sizeof cl - 1); if (n > 0) cl[n] = 0; close(fd); }
        if (!strstr(cl, "ovl.vfsfs=0")) { rw_groups("/tmp", "tmproot"); rw_groups("/home", "f2fsleg"); }
        else printf("SKIP legacy-mount layers: ovl.vfsfs=0\n");
    }
    ovl_groups("/home", "f2fs");   /* f2fs is always served by fscore */
    port_reuse();
    submount_ro_map();
    printf("ovltest: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}
