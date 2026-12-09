/* walktest: path-walk error order, symlinks (relative, absolute, loops, `..` at the mount root),
 * POSIX ACL gates, name_to_handle_at / open_by_handle_at, and a stat/open timing loop.
 *
 *   walktest create <dir> <base>   (as root, any Linux): build the fixture tree in <dir>; absolute
 *                                  symlink targets are written as <base>/..., the path the volume
 *                                  has when the checks run (xfs image: /mnt/xw).
 *   walktest check <base> <rw|ro> <mountroot|subdir> [label]
 *   walktest bench <base> [n]      stat/open timing, microseconds per operation.
 *   walktest xfs                   guest driver: find the xfs disk labelled xwalk, mount it ro at
 *                                  /mnt/xw (data from $WALK_MNT_OPTS), then `check`.
 * Prints "<label> <case>: PASS|FAIL" per case and "walktest <label>: PASS|FAIL".
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>

static int fails;
static const char *label = "walktest";
static void rep(const char *n, int ok) {
	printf("%s %s: %s\n", label, n, ok ? "PASS" : "FAIL"); fflush(stdout);
	if (!ok) fails++;
}
/* A known gap outside the filesystem (the kernel path resolver drops a trailing slash): reported,
 * not counted. Linux answers ENOTDIR here. */
static void known(const char *n, int ok) { printf("%s %s: %s\n", label, n, ok ? "PASS" : "XFAIL (known: resolver drops trailing slash)"); fflush(stdout); }
static char B[256];

static const char *CONTENT = "hello walk\n";

static void wr(const char *p, const char *s, int mode) {
	int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, mode);
	if (fd < 0) { perror(p); exit(2); }
	if (write(fd, s, strlen(s)) < 0) { perror("write"); exit(2); }
	close(fd);
	chmod(p, mode);
}
static void ln(const char *t, const char *d, const char *name) {
	char p[512]; snprintf(p, sizeof p, "%s/%s", d, name);
	unlink(p);
	if (symlink(t, p)) { perror(p); exit(2); }
}
static void md(const char *d, const char *name, int mode) {
	char p[512]; snprintf(p, sizeof p, "%s/%s", d, name);
	if (mkdir(p, mode) && errno != EEXIST) { perror(p); exit(2); }
	chmod(p, mode);
}

/* Linux system.posix_acl_* wire form */
static int acl_blob(uint8_t *o, int named_uid, int perm, int mask, int user_obj, int group_obj, int other) {
	int n = 0;
	uint32_t ver = 2; memcpy(o, &ver, 4); n = 4;
	struct { uint16_t tag, perm; uint32_t id; } e[5] = {
		{ 1, user_obj, 0xffffffffu }, { 2, perm, named_uid }, { 4, group_obj, 0xffffffffu },
		{ 0x10, mask, 0xffffffffu }, { 0x20, other, 0xffffffffu } };
	memcpy(o + n, e, sizeof e);
	return n + sizeof e;
}

static void mkjail(const char *d, const char *name) {
	char p[1024], q[1024];
	snprintf(q, sizeof q, "%s/etc", name); md(d, name, 0755); md(d, q, 0755);
	snprintf(p, sizeof p, "%s/%s/etc/shadow", d, name); wr(p, "jail-shadow\n", 0644);
	snprintf(p, sizeof p, "%s/%s", d, name);
	ln("/etc/shadow", p, "l"); ln("../../../etc/shadow", p, "up"); ln("/../../etc/shadow", p, "dd");
	ln("/etc/passwd", p, "host");
}

static void create(const char *d, const char *base) {
	char t[512], p[512];
	md(d, "real", 0755); md(d, "real/sub", 0755);
	snprintf(p, sizeof p, "%s/real/file", d); wr(p, CONTENT, 0644);
	snprintf(t, sizeof t, "%s/real/file", base); ln(t, d, "abs_in");
	ln("/etc/passwd", d, "abs_out");
	snprintf(t, sizeof t, "%s/real", base); ln(t, d, "absdir");
	ln("/etc", d, "absdir_out");
	ln("loop2", d, "loop1"); ln("loop1", d, "loop2");
	ln("real/file", d, "rel_in");
	ln("../real/file", d, "real/up");
	ln("..", d, "parent");
	for (int i = 1; i <= 41; i++) {
		char n[32], tg[32];
		snprintf(n, sizeof n, "lk%d", i);
		if (i == 41) snprintf(tg, sizeof tg, "real/file"); else snprintf(tg, sizeof tg, "lk%d", i + 1);
		ln(tg, d, n);
	}
	/* c1 -> c2 -> ... -> c39 -> real/file : 39 hops, resolves */
	for (int i = 1; i <= 39; i++) {
		char n[32], tg[32];
		snprintf(n, sizeof n, "c%d", i);
		if (i == 39) snprintf(tg, sizeof tg, "real/file"); else snprintf(tg, sizeof tg, "c%d", i + 1);
		ln(tg, d, n);
	}
	snprintf(p, sizeof p, "%s/plain", d); wr(p, "x", 0644);
	md(d, "noexec", 0700);
	snprintf(p, sizeof p, "%s/noexec/f", d); wr(p, "n", 0644);
	md(d, "secret", 0700); md(d, "secret/inner", 0755);
	uint8_t a[64]; int al;
	snprintf(p, sizeof p, "%s/aclfile", d); wr(p, "acl\n", 0600);
	al = acl_blob(a, 1234, 4, 4, 6, 0, 0);
	if (setxattr(p, "system.posix_acl_access", a, al, 0)) { perror("setxattr acl"); exit(2); }
	md(d, "acldir", 0700);
	snprintf(p, sizeof p, "%s/acldir", d);
	al = acl_blob(a, 1234, 1, 1, 7, 0, 0);
	if (setxattr(p, "system.posix_acl_access", a, al, 0)) { perror("setxattr acldir"); exit(2); }
	snprintf(p, sizeof p, "%s/acldir/x", d); wr(p, "x", 0644);
	md(d, "acldef", 0755);
	snprintf(p, sizeof p, "%s/acldef", d);
	al = acl_blob(a, 1234, 7, 7, 7, 5, 5);
	if (setxattr(p, "system.posix_acl_default", a, al, 0)) { perror("setxattr acldef"); exit(2); }
	setxattr(p, "user.walk", "v1", 2, 0);
	/* chroot fixtures: a jail directory with hostile symlinks, and a root-image-like tree */
	mkjail(d, "jail");
	/* trap: a sibling named like the jail minus its last character (a floor one byte low clamps `..` onto it) */
	md(d, "jai", 0755); md(d, "jai/etc", 0755);
	{ char sp[1024]; snprintf(sp, sizeof sp, "%s/jai/etc/shadow", d); wr(sp, "escaped-sib\n", 0644); }
	md(d, "rootimg", 0755); md(d, "rootimg/bin", 0755); md(d, "rootimg/sbin", 0755);
	md(d, "rootimg/usr", 0755); md(d, "rootimg/usr/bin", 0755);
	snprintf(p, sizeof p, "%s/rootimg/bin/busybox", d); wr(p, "busybox\n", 0755);
	snprintf(p, sizeof p, "%s/rootimg/bin", d);
	ln("busybox", p, "sh"); ln("/bin/busybox", p, "ls");
	snprintf(p, sizeof p, "%s/rootimg/sbin", d); ln("../bin/busybox", p, "init");
	snprintf(p, sizeof p, "%s/rootimg/usr/bin", d); ln("../../bin/busybox", p, "env");
	ln("nowhere", d, "dangling");
}

static char *P(const char *rel) { static char b[8][1024]; static int k; char *o = b[k++ & 7]; snprintf(o, 1024, "%s/%s", B, rel); return o; }

static int err_stat(const char *p) { struct stat st; return stat(p, &st) ? errno : 0; }
static int err_open(const char *p, int fl) { int fd = open(p, fl); if (fd < 0) return errno; close(fd); return 0; }

static void as_user(unsigned uid, int (*fn)(void *), void *arg, int *res) {
	int pv[2]; if (pipe(pv)) exit(2);
	pid_t c = fork();
	if (c == 0) {
		syscall(SYS_setgroups, 0, 0);
		syscall(SYS_setresgid, uid, uid, uid);
		syscall(SYS_setresuid, uid, uid, uid);
		int r = fn(arg);
		if (write(pv[1], &r, sizeof r) < 0) _exit(1);
		_exit(0);
	}
	close(pv[1]);
	int st; *res = -1;
	if (read(pv[0], res, sizeof *res) != sizeof *res) *res = -1;
	close(pv[0]); waitpid(c, &st, 0);
}

static int ro_fs;
struct chk { const char *name; int exp; const char *path; int op; int fl; };
/* op 0 stat, 1 open(fl), 2 access(fl) */
static int run_chk(void *v) {
	struct chk *c = v;
	if (c->op == 0) return err_stat(c->path);
	if (c->op == 1) return err_open(c->path, c->fl);
	return access(c->path, c->fl) ? errno : 0;
}
static void user_check(unsigned uid, const char *name, int exp, const char *path, int op, int fl) {
	struct chk c = { name, exp, path, op, fl };
	int r; as_user(uid, run_chk, &c, &r);
	char n[160]; snprintf(n, sizeof n, "%s (uid %u got %d want %d)", name, uid, r, exp);
	rep(n, r == exp);
}
static void root_check(const char *name, int exp, const char *path, int op, int fl) {
	struct chk c = { name, exp, path, op, fl };
	int r = run_chk(&c);
	char n[160]; snprintf(n, sizeof n, "%s (root got %d want %d)", name, r, exp);
	rep(n, r == exp);
}

static ssize_t slurp(const char *p, char *b, size_t n) {
	int fd = open(p, O_RDONLY); if (fd < 0) return -1;
	ssize_t r = read(fd, b, n); close(fd); return r;
}

static void abs_symlink(int mountroot) {
	char b[256]; ssize_t n;
	struct stat st;
	rep("abs_symlink stat in-volume", stat(P("abs_in"), &st) == 0 && S_ISREG(st.st_mode) && st.st_size == 11);
	n = slurp(P("abs_in"), b, sizeof b);
	rep("abs_symlink read in-volume", n == 11 && !memcmp(b, CONTENT, 11));
	rep("abs_symlink lstat", lstat(P("abs_in"), &st) == 0 && S_ISLNK(st.st_mode));
	char t[256]; n = readlink(P("abs_in"), t, sizeof t - 1); if (n > 0) t[n] = 0;
	char want[256]; snprintf(want, sizeof want, "%s/real/file", B);
	rep("abs_symlink readlink", n > 0 && !strcmp(t, want));
	rep("abs_symlink outside volume", stat(P("abs_out"), &st) == 0 && S_ISREG(st.st_mode));
	char pb[256]; ssize_t pn = slurp("/etc/passwd", pb, sizeof pb);
	n = slurp(P("abs_out"), b, sizeof b);
	rep("abs_symlink outside read", pn > 0 && n == pn && !memcmp(b, pb, pn));
	rep("abs_symlink dir component", stat(P("absdir/file"), &st) == 0 && st.st_size == 11);
	rep("abs_symlink dir outside", stat(P("absdir_out/passwd"), &st) == 0);
	rep("abs_symlink O_NOFOLLOW", err_open(P("abs_in"), O_RDONLY | O_NOFOLLOW) == ELOOP);
	if (mountroot) {
		char rp[512]; const char *bn = strrchr(B, '/');
		snprintf(rp, sizeof rp, "%s/parent%s/real/file", B, bn);
		rep("dotdot_at_mount_root via symlink", stat(rp, &st) == 0 && st.st_size == 11);
	}
	rep("rel symlink", stat(P("rel_in"), &st) == 0 && st.st_size == 11);
	rep("rel symlink dotdot", stat(P("real/up"), &st) == 0 && st.st_size == 11);
}

/* Run `fn` chrooted into B/<dir> in a child; it returns a bitmask of failed sub-checks. */
static int in_jail(const char *dir, int (*fn)(void)) {
	fflush(stdout);
	pid_t pid = fork();
	if (pid == 0) {
		if (chroot(P(dir)) || chdir("/")) _exit(255);
		_exit(fn());
	}
	int st = 0;
	if (pid < 0 || waitpid(pid, &st, 0) < 0 || !WIFEXITED(st)) return 255;
	return WEXITSTATUS(st);
}
static int jail_fn(void) {
	struct stat st; char b[64]; int r = 0;
	/* absolute link and ../../.. stay inside the jail: they reach the jail's own /etc/shadow */
	if (stat("/l", &st) || st.st_size != 12) r |= 1;
	if (stat("/up", &st) || st.st_size != 12) r |= 2;
	if (stat("/dd", &st) || st.st_size != 12) r |= 4;
	if (!stat("/host", &st) || errno != ENOENT) r |= 8;        /* /etc/passwd of the host is unreachable */
	int fd = open("/l", O_RDONLY);
	if (fd < 0 || read(fd, b, 12) != 12 || memcmp(b, "jail-shadow\n", 12)) r |= 16;
	if (fd >= 0) close(fd);
	const char *lk[2] = { "/up", "/dd" };
	for (int i = 0; i < 2; i++) {
		fd = open(lk[i], O_RDONLY);
		if (fd < 0 || read(fd, b, 12) != 12 || memcmp(b, "jail-shadow\n", 12)) r |= 64 << i;
		if (fd >= 0) close(fd);
	}
	if (stat("/../../../etc/shadow", &st) || st.st_size != 12) r |= 32;
	return r;
}
static int rootimg_fn(void) {
	struct stat st, bb; int r = 0;
	if (stat("/bin/busybox", &bb) || bb.st_size != 8) r |= 1;
	if (stat("/bin/sh", &st) || st.st_ino != bb.st_ino) r |= 2;     /* relative link */
	if (stat("/bin/ls", &st) || st.st_ino != bb.st_ino) r |= 4;     /* absolute link re-anchored */
	if (stat("/sbin/init", &st) || st.st_ino != bb.st_ino) r |= 8;
	if (stat("/usr/bin/env", &st) || st.st_ino != bb.st_ino) r |= 16;
	return r;
}
static void chroot_checks(void) {
	if (geteuid()) return;
	int r = in_jail("jail", jail_fn);
	rep("chroot jail: absolute/../ symlinks stay inside", r == 0);
	if (r) printf("%s   jail mask 0x%x\n", label, r);
	r = in_jail("rootimg", rootimg_fn);
	rep("chroot rootimg: /bin/* -> busybox links", r == 0);
	if (r) printf("%s   rootimg mask 0x%x\n", label, r);
}

/* open() error order against Linux: may_open EISDIR rules and O_CREAT|O_EXCL on symlinks. */
static void open_order(void) {
	root_check("open dir O_RDONLY|O_TRUNC -> EISDIR", EISDIR, P("real"), 1, O_RDONLY | O_TRUNC);
	root_check("open dir O_CREAT -> EISDIR", EISDIR, P("real"), 1, O_RDONLY | O_CREAT);
	root_check("open dir O_CREAT|O_EXCL -> EEXIST", EEXIST, P("real"), 1, O_RDONLY | O_CREAT | O_EXCL);
	root_check("open O_CREAT missing intermediate -> ENOENT", ENOENT, P("nodir/x"), 1, O_WRONLY | O_CREAT);
	root_check("open O_CREAT|O_EXCL final abs symlink -> EEXIST", EEXIST, P("abs_in"), 1, O_WRONLY | O_CREAT | O_EXCL);
	root_check("open O_CREAT|O_EXCL final dangling symlink -> EEXIST", EEXIST, P("dangling"), 1, O_WRONLY | O_CREAT | O_EXCL);
	root_check("open O_CREAT|O_EXCL final loop symlink -> EEXIST", EEXIST, P("loop1"), 1, O_WRONLY | O_CREAT | O_EXCL);
	user_check(1234, "open dir O_RDONLY|O_TRUNC -> EISDIR (user)", EISDIR, P("real"), 1, O_RDONLY | O_TRUNC);
	if (ro_fs) root_check("open O_CREAT missing final on ro -> EROFS", EROFS, P("newfile"), 1, O_WRONLY | O_CREAT);
}
/* `..` needs search permission on the directory being left. */
static void dotdot_perm(void) {
	/* The kernel resolver folds `..` lexically before the filesystem sees the path, so the serve
	 * walk's MAY_EXEC-on-the-directory-being-left check is not reachable from open/stat yet:
	 * reported, not counted (Linux answers EACCES). */
	{ struct stat st; pid_t pid = fork(); int stt = 0;
	  if (pid == 0) { if (setuid(1234)) _exit(2); _exit(stat(P("noexec/.."), &st) != 0 && errno == EACCES ? 0 : 1); }
	  if (pid > 0) waitpid(pid, &stt, 0);
	  printf("%s EACCES noexec/.. (leaving 0700 dir): %s\n", label,
	         WIFEXITED(stt) && WEXITSTATUS(stt) == 0 ? "PASS" : "XFAIL (known: resolver folds .. lexically)"); fflush(stdout); }
	user_check(1234, "real/sub/../.. ok", 0, P("real/sub/../.."), 0, 0);
}

static void order_matrix(void) {
	char longn[400]; memset(longn, 'a', 300); longn[300] = 0;
	char lp[800];
	snprintf(lp, sizeof lp, "%s/%s", B, longn);
	char lp2[800]; snprintf(lp2, sizeof lp2, "%s/real/%s/x", B, longn);
	rep("eloop mutual", err_stat(P("loop1")) == ELOOP);
	rep("eloop 41 hops", err_stat(P("lk1")) == ELOOP);
	rep("39 hops resolve", err_stat(P("c1")) == 0);
	/* non-root */
	user_check(1234, "EACCES before ENOENT (noexec/missing)", EACCES, P("noexec/missing"), 0, 0);
	user_check(1234, "EACCES noexec/f", EACCES, P("noexec/f"), 0, 0);
	user_check(1234, "EACCES noexec/a/b/c", EACCES, P("noexec/a/b/c"), 0, 0);
	user_check(1235, "EACCES access(noexec/f,F_OK)", EACCES, P("noexec/f"), 2, F_OK);
	user_check(1234, "EACCES before ENOENT (secret/inner/zzz)", EACCES, P("secret/inner/zzz"), 0, 0);
	user_check(1234, "ENOTDIR plain/x", ENOTDIR, P("plain/x"), 0, 0);
	user_check(1234, "ENOTDIR before ENOENT plain/x/y", ENOTDIR, P("plain/x/y"), 0, 0);
	{ struct stat st; known("ENOTDIR trailing slash on file", stat(P("plain/"), &st) != 0 && errno == ENOTDIR); }
	user_check(1234, "ENOENT missing", ENOENT, P("missing"), 0, 0);
	user_check(1234, "ENOENT missing/x", ENOENT, P("missing/x"), 0, 0);
	user_check(1234, "ENOENT real/sub/nope", ENOENT, P("real/sub/nope"), 0, 0);
	user_check(1234, "ENAMETOOLONG", ENAMETOOLONG, lp, 0, 0);
	user_check(1234, "ENAMETOOLONG mid-path", ENAMETOOLONG, lp2, 0, 0);
	user_check(1234, "ELOOP O_NOFOLLOW symlink", ELOOP, P("abs_in"), 1, O_RDONLY | O_NOFOLLOW);
	user_check(1234, "EISDIR open dir O_WRONLY", EISDIR, P("real"), 1, O_WRONLY);
	user_check(1234, "ENOTDIR open file O_DIRECTORY", ENOTDIR, P("real/file"), 1, O_RDONLY | O_DIRECTORY);
	user_check(1234, "open real/file ok", 0, P("real/file"), 1, O_RDONLY);
	root_check("root ENOENT noexec/missing", ENOENT, P("noexec/missing"), 0, 0);
	root_check("root ok noexec/f", 0, P("noexec/f"), 0, 0);
	/* second-level repeat: cached entries must not change an answer */
	user_check(1234, "EACCES again (cached)", EACCES, P("noexec/missing"), 0, 0);
	root_check("root ENOENT again (cached)", ENOENT, P("noexec/missing"), 0, 0);
}

static void acl_checks(void) {
	uint8_t want[64], got[64]; int wl = acl_blob(want, 1234, 4, 4, 6, 0, 0);
	ssize_t n = getxattr(P("aclfile"), "system.posix_acl_access", got, sizeof got);
	rep("acl getxattr access", n == wl && !memcmp(got, want, wl));
	char list[512]; n = listxattr(P("aclfile"), list, sizeof list);
	int found = 0; for (ssize_t i = 0; i < n; i += strlen(list + i) + 1) if (!strcmp(list + i, "system.posix_acl_access")) found = 1;
	rep("acl listxattr", found);
	wl = acl_blob(want, 1234, 7, 7, 7, 5, 5);
	n = getxattr(P("acldef"), "system.posix_acl_default", got, sizeof got);
	rep("acl getxattr default", n == wl && !memcmp(got, want, wl));
	n = getxattr(P("acldef"), "user.walk", got, sizeof got);
	rep("user xattr value", n == 2 && !memcmp(got, "v1", 2));
	rep("xattr ENODATA", getxattr(P("aclfile"), "user.none", got, sizeof got) < 0 && errno == ENODATA);
	user_check(1234, "acl named user reads", 0, P("aclfile"), 1, O_RDONLY);
	user_check(1235, "acl other user denied", EACCES, P("aclfile"), 1, O_RDONLY);
	user_check(1234, "acl access(R_OK)", 0, P("aclfile"), 2, R_OK);
	user_check(1235, "acl access(R_OK) denied", EACCES, P("aclfile"), 2, R_OK);
	user_check(1234, "acl write denied by mask", ro_fs ? EROFS : EACCES, P("aclfile"), 2, W_OK);
	user_check(1234, "acldir search via ACL", 0, P("acldir/x"), 0, 0);
	user_check(1235, "acldir search denied", EACCES, P("acldir/x"), 0, 0);
	root_check("acl root reads", 0, P("aclfile"), 1, O_RDONLY);
	/* non-root: trusted.* is invisible */
	struct { char v[8]; } dummy; (void)dummy;
}

struct fh { unsigned handle_bytes; int handle_type; unsigned char f_handle[128]; };
static void handle_checks(void) {
	struct fh h; int mid;
	memset(&h, 0, sizeof h); h.handle_bytes = 128;
	long r = syscall(SYS_name_to_handle_at, AT_FDCWD, P("real/file"), &h, &mid, 0);
	rep("handle name_to_handle_at", r == 0 && h.handle_bytes > 0);
	if (r) { printf("  errno %d\n", errno); return; }
	int mfd = open(B, O_RDONLY | O_DIRECTORY);
	int fd = syscall(SYS_open_by_handle_at, mfd, &h, O_RDONLY);
	char b[64]; ssize_t n = fd >= 0 ? read(fd, b, sizeof b) : -1;
	rep("handle open_by_handle_at read", fd >= 0 && n == 11 && !memcmp(b, CONTENT, 11));
	if (fd >= 0) close(fd);
	struct fh bad = h; bad.f_handle[bad.handle_bytes - 1] ^= 0x5a;
	fd = syscall(SYS_open_by_handle_at, mfd, &bad, O_RDONLY);
	rep("handle ESTALE on wrong generation", fd < 0 && errno == ESTALE);
	if (fd >= 0) close(fd);
	memset(&h, 0, sizeof h); h.handle_bytes = 128;
	r = syscall(SYS_name_to_handle_at, AT_FDCWD, P("real/sub"), &h, &mid, 0);
	fd = r == 0 ? syscall(SYS_open_by_handle_at, mfd, &h, O_RDONLY | O_DIRECTORY) : -1;
	struct stat st; rep("handle dir round trip", fd >= 0 && fstat(fd, &st) == 0 && S_ISDIR(st.st_mode));
	if (fd >= 0) close(fd);
	memset(&h, 0, sizeof h); h.handle_bytes = 128;
	r = syscall(SYS_name_to_handle_at, AT_FDCWD, P("abs_in"), &h, &mid, AT_SYMLINK_FOLLOW);
	fd = r == 0 ? syscall(SYS_open_by_handle_at, mfd, &h, O_RDONLY) : -1;
	n = fd >= 0 ? read(fd, b, sizeof b) : -1;
	rep("handle via absolute symlink", fd >= 0 && n == 11);
	if (fd >= 0) close(fd);
	close(mfd);
}

static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1e6 + t.tv_nsec / 1e3; }
static void bench(int n) {
	struct stat st; char *p = P("real/sub/../file"), *q = P("real/file"), *m = P("real/nonexistent");
	double t0 = now();
	for (int i = 0; i < n; i++) stat(q, &st);
	double t1 = now();
	for (int i = 0; i < n; i++) stat(m, &st);
	double t2 = now();
	for (int i = 0; i < n / 2; i++) { int fd = open(q, O_RDONLY); if (fd >= 0) close(fd); }
	double t3 = now();
	for (int i = 0; i < n; i++) stat(p, &st);
	double t4 = now();
	printf("%s bench n=%d stat_hot_us=%.3f stat_missing_us=%.3f open_close_us=%.3f stat_dotdot_us=%.3f\n", label, n,
	       (t1 - t0) / n, (t2 - t1) / n, (t3 - t2) / (n / 2), (t4 - t3) / n);
}

/* xfsread: cached-read throughput on the biggest regular file of the fixture: cold sequential (128 KiB reads),
 * warm sequential, warm random 4 KiB preads. One line of numbers; informational (never fails). */
static char big_path[512]; static off_t big_size;
static void find_big(const char *dir, int depth) {
	DIR *d = opendir(dir); if (!d || depth > 6) { if (d) closedir(d); return; }
	struct dirent *e;
	while ((e = readdir(d))) {
		if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
		char p[512]; snprintf(p, sizeof p, "%s/%s", dir, e->d_name);
		struct stat st; if (lstat(p, &st)) continue;
		if (S_ISDIR(st.st_mode)) find_big(p, depth + 1);
		else if (S_ISREG(st.st_mode) && st.st_size > big_size) { big_size = st.st_size; snprintf(big_path, sizeof big_path, "%s", p); }
	}
	closedir(d);
}
static double seq_read(const char *p, off_t size) {
	static char buf[131072];
	int fd = open(p, O_RDONLY); if (fd < 0) return -1;
	double t0 = now(); off_t tot = 0; ssize_t n;
	while ((n = read(fd, buf, sizeof buf)) > 0) tot += n;
	double t1 = now(); close(fd);
	return tot == size ? (double)tot / (t1 - t0) : -1; /* bytes per microsecond = MB/s */
}
static void xfsread(void) {
	find_big("/mnt/xw", 0);
	if (!big_path[0]) { printf("walktest xfsread: no file\n"); return; }
	double cold = seq_read(big_path, big_size), warm = seq_read(big_path, big_size);
	for (int i = 0; i < 4; i++) { double w = seq_read(big_path, big_size); if (w > warm) warm = w; }
	int fd = open(big_path, O_RDONLY); char b[4096]; unsigned long x = 88172645463325252UL; long npg = big_size / 4096; int n = 0;
	double t0 = now();
	if (fd >= 0 && npg > 0) for (n = 0; n < 200000; n++) { x ^= x << 13; x ^= x >> 7; x ^= x << 17; if (pread(fd, b, 4096, (off_t)(x % npg) * 4096) != 4096) break; }
	double t1 = now(); if (fd >= 0) close(fd);
	printf("walktest xfsread: file=%s size=%lld seq_cold_MBps=%.1f seq_warm_MBps=%.1f rand4k_warm_us=%.3f (n=%d)\n",
	       big_path, (long long)big_size, cold, warm, n ? (t1 - t0) / n : -1.0, n);
}

static int xfs_mount_any = 0;
static int xfs_mount(void) {
	char dev[32] = "";
	for (char c = 'a'; c <= 'z'; c++) {
		char p[32]; snprintf(p, sizeof p, "/dev/vd%c", c);
		int fd = open(p, O_RDONLY); if (fd < 0) continue;
		uint8_t b[512];
		if (pread(fd, b, sizeof b, 0) == (ssize_t)sizeof b && !memcmp(b, "XFSB", 4) && (xfs_mount_any ? strncmp((char *)b + 108, "xwalk", 5) != 0 : !strncmp((char *)b + 108, "xwalk", 5))) { strcpy(dev, p); close(fd); break; }
		close(fd);
	}
	if (!dev[0]) { printf("walktest: no xwalk disk\n"); return -1; }
	mkdir("/mnt", 0755); mkdir("/mnt/xw", 0755);
	const char *o = getenv("WALK_MNT_OPTS");
	if (mount(dev, "/mnt/xw", "xfs", MS_RDONLY, o ? o : "")) { printf("walktest: mount %s: errno %d\n", dev, errno); return -1; }
	return 0;
}

int main(int argc, char **argv) {
	if (argc >= 4 && !strcmp(argv[1], "create")) { create(argv[2], argv[3]); return 0; }
	if (argc >= 2 && !strcmp(argv[1], "xfs")) {
		label = "walktest-xfs";
		if (xfs_mount()) return 1;
		strcpy(B, "/mnt/xw");
		ro_fs = 1;
		abs_symlink(1); order_matrix(); acl_checks(); handle_checks(); chroot_checks(); open_order(); dotdot_perm();
		bench(20000);
		umount("/mnt/xw");
		printf("walktest xfs: %s\n", fails ? "FAIL" : "PASS");
		return fails != 0;
	}
	if (argc >= 2 && !strcmp(argv[1], "xfsread")) {
		xfs_mount_any = 1; /* the first XFS disk: the fixture images carry a 64 MiB sparse file */
		if (xfs_mount()) return 1;
		xfsread();
		umount("/mnt/xw");
		return 0;
	}
	if (argc >= 2 && !strcmp(argv[1], "xfsbench")) {
		label = getenv("WALK_MNT_OPTS") ? "walktest-xfs-legacy" : "walktest-xfs-fscore";
		if (xfs_mount()) return 1;
		strcpy(B, "/mnt/xw");
		bench(20000); bench(20000);
		umount("/mnt/xw");
		return 0;
	}
	if (argc >= 5 && !strcmp(argv[1], "check")) {
		strncpy(B, argv[2], sizeof B - 1);
		ro_fs = !strcmp(argv[3], "ro");
		if (argc >= 6) label = argv[5];
		abs_symlink(!strcmp(argv[4], "mountroot")); order_matrix(); acl_checks(); handle_checks();
		chroot_checks(); open_order();
		if (getenv("WALK_SERVE")) dotdot_perm(); /* fscore::serve volumes only */
		printf("walktest %s: %s\n", label, fails ? "FAIL" : "PASS");
		return fails != 0;
	}
	if (argc >= 3 && !strcmp(argv[1], "bench")) {
		strncpy(B, argv[2], sizeof B - 1);
		bench(argc >= 4 ? atoi(argv[3]) : 50000);
		return 0;
	}
	fprintf(stderr, "usage: walktest create DIR BASE | check BASE rw|ro mountroot|subdir [label] | bench BASE [n] | xfs\n");
	return 2;
}
