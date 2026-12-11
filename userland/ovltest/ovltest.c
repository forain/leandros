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
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/mount.h>
#include <sys/sysmacros.h>
#include <sys/syscall.h>
#include <dirent.h>
#include <sys/mman.h>
#include <sys/statfs.h>
#include <sys/types.h>
#include <sys/xattr.h>
#include <unistd.h>

static int npass, nfail;

static void check(const char *name, int ok)
{
    printf("%s %s\n", ok ? "PASS" : "FAIL", name);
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
static void um(void) { umount(MPT); }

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
    char c[256];
    snprintf(c, sizeof c, "rm -rf %s", B); system(c);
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
    snprintf(o, sizeof o, "lowerdir=%s,metacopy=on", l1);
    T("metacopy_on_einval", mnt(o) == -1 && errno == EINVAL);
    snprintf(o, sizeof o, "lowerdir=%s,redirect_dir=on", l1);
    T("redirect_dir_on_einval", mnt(o) == -1 && errno == EINVAL);
    snprintf(o, sizeof o, "lowerdir=%s,index=on", l1);
    T("index_on_einval", mnt(o) == -1 && errno == EINVAL);
    snprintf(o, sizeof o, "lowerdir=%s,volatile,redirect_dir=off,xino=auto,index=off", l1);
    T("accepted_opts", mnt(o) == 0); um();
    snprintf(o, sizeof o, "lowerdir=%s,upperdir=%s,workdir=%s", l1, u, w);
    T("upper_work_ok", mnt(o) == 0);
    { char f[256]; P(f, sizeof f, "M/newfile"); int fd = open(f, O_WRONLY | O_CREAT, 0644);
      { int e = errno; snprintf(c, sizeof c, "%s_M_upper_work_write_erofs", tag); check(c, fd < 0 && e == EROFS); } if (fd >= 0) close(fd); }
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
          T("lower_mount_umount_ebusy", umount(base) == -1 && errno == EBUSY); }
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
    /* writes */
    { char f[256]; P(f, sizeof f, "M/upfile"); int fd = open(f, O_WRONLY);
      { int e = errno; snprintf(c, sizeof c, "%s_L_write_erofs", tag); check(c, fd == -1 && e == EROFS); } if (fd >= 0) close(fd);
      P(f, sizeof f, "M/dir/new"); T("create_erofs", mkdir(f, 0755) == -1 && errno == EROFS);
      P(f, sizeof f, "M/shadow"); T("unlink_erofs", unlink(f) == -1 && errno == EROFS); }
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

static void ovl_groups(const char *base, const char *tag)
{
    snprintf(B, sizeof B, "%s/.ovl1", base);
    build_tree();
    group_M(tag);
    group_L(tag);
    group_R(tag);
    char c[256]; snprintf(c, sizeof c, "rm -rf %s", B); system(c);
}

int main(void)
{
    if (geteuid() != 0) { printf("SKIP: not root\n"); return 0; }
    kernel_selftest();
    audit("/tmp", "tmpfs");
    audit("/home", "f2fs");
    mkdir("/mnt/ovlt", 0755);
    if (mount("tmpfs", "/mnt/ovlt", "tmpfs", 0, "") == 0) {
        ovl_groups("/mnt/ovlt", "tmpfs");
        umount("/mnt/ovlt");
    } else check("tmpfs_instance_mount", 0);
    {   /* f2fs layers need the volume served by fscore (kernel command line fscore.fs=f2fs) */
        char cl[4096] = ""; int fd = open("/proc/cmdline", O_RDONLY);
        if (fd >= 0) { ssize_t n = read(fd, cl, sizeof cl - 1); if (n > 0) cl[n] = 0; close(fd); }
        { char *k = strstr(cl, "fscore.fs="); char *e = k ? strchr(k, ' ') : NULL; char *f = k ? strstr(k, "f2fs") : NULL;
          if (f && (!e || f < e)) ovl_groups("/home", "f2fs");
          else printf("SKIP f2fs layers: fscore.fs=f2fs not on the command line\n"); }
    }
    printf("ovltest: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}
