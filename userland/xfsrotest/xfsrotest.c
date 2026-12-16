/* xfsrotest <image> <xfs-blockdev> <manifest-blockdev> (lane xfsrosrv, gate G1).
 *
 * Mounts the XFS volume read-only, walks the whole tree and compares it with the Linux oracle
 * manifest (names, types, modes, owners, sizes, link counts, mtimes, sha256 of every file,
 * symlink targets, xattrs), then proves the write fence from inside the guest: a read-write mount
 * is refused, nothing on the volume can be created or opened for writing, and a raw write to the
 * block device (the whole device, offset 0, where the superblock is) fails. The host script
 * checks the image hash afterwards.
 *
 * The manifest is a raw disk of sections "@@<image>.<kind> <nbytes>\n<bytes>" (kinds: tree,
 * hashes, symlinks, xattrs), the oracle files as tests/xfs/oracle.sh writes them.
 * Output: "<case>: PASS|FAIL" lines and a final "xfsrotest <image>: PASS|FAIL". */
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
#include <sys/types.h>
#include <sys/xattr.h>
#include <unistd.h>
#include <sys/syscall.h>

static int fails;
static void rep(const char *n, int ok) { printf("%s: %s\n", n, ok ? "PASS" : "FAIL"); fflush(stdout); if (!ok) fails++; }

/* ---- sha256 ---- */
static const uint32_t K[64] = {
0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,
0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,
0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,
0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2};
#define ROR(x,n) (((x) >> (n)) | ((x) << (32 - (n))))
struct sha { uint32_t h[8]; uint8_t buf[64]; uint64_t len; size_t n; };
static void sha_blk(struct sha *s, const uint8_t *p) {
	uint32_t w[64], a, b, c, d, e, f, g, h;
	for (int i = 0; i < 16; i++) w[i] = (uint32_t)p[4*i] << 24 | p[4*i+1] << 16 | p[4*i+2] << 8 | p[4*i+3];
	for (int i = 16; i < 64; i++) {
		uint32_t s0 = ROR(w[i-15], 7) ^ ROR(w[i-15], 18) ^ (w[i-15] >> 3), s1 = ROR(w[i-2], 17) ^ ROR(w[i-2], 19) ^ (w[i-2] >> 10);
		w[i] = w[i-16] + s0 + w[i-7] + s1;
	}
	a = s->h[0]; b = s->h[1]; c = s->h[2]; d = s->h[3]; e = s->h[4]; f = s->h[5]; g = s->h[6]; h = s->h[7];
	for (int i = 0; i < 64; i++) {
		uint32_t t1 = h + (ROR(e, 6) ^ ROR(e, 11) ^ ROR(e, 25)) + ((e & f) ^ (~e & g)) + K[i] + w[i];
		uint32_t t2 = (ROR(a, 2) ^ ROR(a, 13) ^ ROR(a, 22)) + ((a & b) ^ (a & c) ^ (b & c));
		h = g; g = f; f = e; e = d + t1; d = c; c = b; b = a; a = t1 + t2;
	}
	s->h[0] += a; s->h[1] += b; s->h[2] += c; s->h[3] += d; s->h[4] += e; s->h[5] += f; s->h[6] += g; s->h[7] += h;
}
static void sha_init(struct sha *s) {
	static const uint32_t iv[8] = {0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19};
	memcpy(s->h, iv, sizeof iv); s->len = 0; s->n = 0;
}
static void sha_upd(struct sha *s, const uint8_t *p, size_t n) {
	s->len += n;
	while (n) {
		if (s->n == 0 && n >= 64) { sha_blk(s, p); p += 64; n -= 64; continue; }
		size_t k = 64 - s->n; if (k > n) k = n;
		memcpy(s->buf + s->n, p, k); s->n += k; p += k; n -= k;
		if (s->n == 64) { sha_blk(s, s->buf); s->n = 0; }
	}
}
static void sha_hex(struct sha *s, char *out) {
	uint64_t bits = s->len * 8; uint8_t pad = 0x80, z = 0, l[8];
	sha_upd(s, &pad, 1);
	while (s->n != 56) sha_upd(s, &z, 1);
	for (int i = 0; i < 8; i++) l[i] = bits >> (56 - 8 * i);
	sha_upd(s, l, 8);
	for (int i = 0; i < 8; i++) sprintf(out + 8 * i, "%08x", s->h[i]);
}

/* ---- sorted line sets ---- */
struct lines { char **v; size_t n, cap; };
static void add(struct lines *l, char *s) {
	if (l->n == l->cap) { l->cap = l->cap ? l->cap * 2 : 1024; l->v = realloc(l->v, l->cap * sizeof(char *)); if (!l->v) exit(2); }
	l->v[l->n++] = s;
}
static int cmp(const void *a, const void *b) { return strcmp(*(char *const *)a, *(char *const *)b); }
static char *fmt(const char *f, ...) __attribute__((format(printf, 1, 2)));
#include <stdarg.h>
static char *fmt(const char *f, ...) {
	va_list ap; va_start(ap, f);
	char *s = NULL;
	if (vasprintf(&s, f, ap) < 0) exit(2);
	va_end(ap);
	return s;
}

/* The oracle section `name` as lines (the file's own trailing newline ends the last line). */
static void load_lines(struct lines *l, const char *buf, size_t n) {
	size_t i = 0;
	while (i < n) {
		size_t j = i; while (j < n && buf[j] != '\n') j++;
		char *s = malloc(j - i + 1); memcpy(s, buf + i, j - i); s[j - i] = 0; add(l, s);
		i = j + 1;
	}
}

/* ---- the walk: the oracle's lines, built from the mounted tree ---- */
static struct lines g_tree, g_hash, g_link, g_xattr;
static char g_root[256];
static unsigned long g_files, g_dirs, g_walk_err;

static void hexs(char *o, const uint8_t *p, size_t n) { o[0] = 0; for (size_t i = 0; i < n; i++) sprintf(o + 2 * i, "%02x", p[i]); }

static void do_xattrs(const char *path, const char *shown) {
	ssize_t n = llistxattr(path, NULL, 0);
	if (n <= 0) return;
	char *names = malloc(n);
	n = llistxattr(path, names, n);
	if (n <= 0) { free(names); g_walk_err++; return; }
	add(&g_xattr, fmt("# file: %s", shown));
	add(&g_xattr, fmt("%s", ""));
	for (char *p = names; p < names + n; p += strlen(p) + 1) {
		ssize_t vn = lgetxattr(path, p, NULL, 0);
		if (vn < 0) { g_walk_err++; continue; }
		uint8_t *v = malloc(vn + 1);
		vn = lgetxattr(path, p, v, vn);
		if (vn < 0) { g_walk_err++; free(v); continue; }
		char *hx = malloc(2 * vn + 3);
		hexs(hx, v, vn);
		add(&g_xattr, fmt("%s=0x%s", p, hx));
		free(hx); free(v);
	}
	free(names);
}

static void walk(const char *abs, const char *rel) {
	struct stat st;
	if (lstat(abs, &st) != 0) { g_walk_err++; printf("lstat %s: errno %d\n", abs, errno); return; }
	char t = S_ISREG(st.st_mode) ? 'f' : S_ISDIR(st.st_mode) ? 'd' : S_ISLNK(st.st_mode) ? 'l' : S_ISFIFO(st.st_mode) ? 'p'
	       : S_ISSOCK(st.st_mode) ? 's' : S_ISCHR(st.st_mode) ? 'c' : 'b';
	if (strcmp(rel, ".")) {
		add(&g_tree, fmt("%s\t%c\t%o\t%u:%u\t%lld\t%lu\t%lld.%09ld0", rel, t, (unsigned)(st.st_mode & 07777), st.st_uid, st.st_gid,
		                 (long long)st.st_size, (unsigned long)st.st_nlink, (long long)st.st_mtim.tv_sec, (long)st.st_mtim.tv_nsec));
	}
	do_xattrs(abs, strcmp(rel, ".") ? rel + 2 : ".");
	if (t == 'l') {
		char tg[4200]; ssize_t n = readlink(abs, tg, sizeof tg - 1);
		if (n < 0) { g_walk_err++; return; }
		tg[n] = 0;
		add(&g_link, fmt("%s -> %s", rel, tg));
	} else if (t == 'f') {
		g_files++;
		int fd = open(abs, O_RDONLY);
		if (fd < 0) { g_walk_err++; printf("open %s: errno %d\n", abs, errno); return; }
		struct sha s; sha_init(&s);
		static uint8_t buf[1 << 17];
		off_t total = 0;
		for (;;) {
			ssize_t n = read(fd, buf, sizeof buf);
			if (n < 0) { g_walk_err++; printf("read %s: errno %d\n", abs, errno); break; }
			if (n == 0) break;
			sha_upd(&s, buf, n); total += n;
		}
		close(fd);
		if (total != st.st_size) { g_walk_err++; printf("short read %s: %lld of %lld\n", abs, (long long)total, (long long)st.st_size); }
		char hx[65]; sha_hex(&s, hx);
		add(&g_hash, fmt("%s  %s", hx, rel));
	} else if (t == 'd') {
		g_dirs++;
		DIR *d = opendir(abs);
		if (!d) { g_walk_err++; printf("opendir %s: errno %d\n", abs, errno); return; }
		struct dirent *de;
		while ((de = readdir(d))) {
			if (!strcmp(de->d_name, ".") || !strcmp(de->d_name, "..")) continue;
			char *a2 = fmt("%s/%s", abs, de->d_name), *r2 = fmt("%s/%s", rel, de->d_name);
			walk(a2, r2);
			free(a2); free(r2);
		}
		closedir(d);
	}
}

static int diff_sets(const char *name, struct lines *got, struct lines *want) {
	qsort(got->v, got->n, sizeof(char *), cmp);
	qsort(want->v, want->n, sizeof(char *), cmp);
	size_t i = 0, j = 0, bad = 0;
	while (i < got->n || j < want->n) {
		int c = i >= got->n ? 1 : j >= want->n ? -1 : strcmp(got->v[i], want->v[j]);
		if (c == 0) { i++; j++; continue; }
		if (bad < 6) printf("  %s %s: %.200s\n", name, c < 0 ? "extra in guest" : "missing in guest", c < 0 ? got->v[i] : want->v[j]);
		bad++;
		if (c < 0) i++; else j++;
	}
	printf("%s: guest %zu lines, oracle %zu lines, %zu differ\n", name, got->n, want->n, bad);
	return bad == 0;
}

/* The manifest section "@@<image>.<kind> <n>\n..." from the raw disk. */
static char *find_section(const char *mdev, const char *image, const char *kind, size_t *len) {
	FILE *f = fopen(mdev, "rb");
	if (!f) { printf("open %s: errno %d\n", mdev, errno); return NULL; }
	char want[96]; snprintf(want, sizeof want, "@@%s.%s ", image, kind);
	char hdr[128];
	for (;;) {
		if (!fgets(hdr, sizeof hdr, f) || hdr[0] != '@') break;
		size_t n = strtoull(strrchr(hdr, ' ') + 1, NULL, 10);
		if (!strncmp(hdr, want, strlen(want))) {
			char *b = malloc(n + 1);
			if (fread(b, 1, n, f) != n) { free(b); break; }
			b[n] = 0; fclose(f); *len = n; return b;
		}
		if (fseek(f, n, SEEK_CUR) != 0) break;
	}
	fclose(f);
	return NULL;
}

static int mismatch_sets(const char *mdev, const char *image, const char *kind, struct lines *got) {
	size_t n; char *b = find_section(mdev, image, kind, &n);
	if (!b) { printf("manifest section %s.%s not found\n", image, kind); return 0; }
	struct lines want = {0};
	load_lines(&want, b, n);
	return diff_sets(kind, got, &want);
}

/* Find the manifest disk (starts with "@@") and the XFS disk whose superblock uuid is the manifest's
 * "<image>.uuid" section: the virtio disk names depend on the arch and on probe order. */
static int autodetect(const char *image, char *dev, char *mdev) {
	mdev[0] = 0; dev[0] = 0;
	for (char c = 'a'; c <= 'z'; c++) {
		char p[32]; snprintf(p, sizeof p, "/dev/vd%c", c);
		int fd = open(p, O_RDONLY);
		if (fd < 0) continue;
		uint8_t b[512];
		if (pread(fd, b, sizeof b, 0) == (ssize_t)sizeof b && b[0] == '@' && b[1] == '@') { strcpy(mdev, p); close(fd); break; }
		close(fd);
	}
	if (!mdev[0]) return 0;
	size_t n; char *u = find_section(mdev, image, "uuid", &n);
	if (!u) return 0;
	/* XFSRO_NTH=k: images made from one base share a uuid; take the k-th XFS disk in device order
	 * (the host script attaches them in the same order) instead of matching the uuid. */
	const char *nth = getenv("XFSRO_NTH");
	if (nth) {
		int want = atoi(nth), seen = 0;
		for (char c = 'a'; c <= 'z'; c++) {
			char p[32]; snprintf(p, sizeof p, "/dev/vd%c", c);
			int fd = open(p, O_RDONLY);
			if (fd < 0) continue;
			uint8_t b[512];
			if (pread(fd, b, sizeof b, 0) == (ssize_t)sizeof b && !memcmp(b, "XFSB", 4)) {
				if (seen++ == want) { strcpy(dev, p); close(fd); return 1; }
			}
			close(fd);
		}
		return 0;
	}
	for (char c = 'a'; c <= 'z'; c++) {
		char p[32]; snprintf(p, sizeof p, "/dev/vd%c", c);
		int fd = open(p, O_RDONLY);
		if (fd < 0) continue;
		uint8_t b[512];
		if (pread(fd, b, sizeof b, 0) == (ssize_t)sizeof b && !memcmp(b, "XFSB", 4)) {
			char hx[33]; hexs(hx, b + 32, 16);
			if (!strncmp(hx, u, 32)) { strcpy(dev, p); close(fd); return 1; }
		}
		close(fd);
	}
	return 0;
}

/* XFSRO_EXPECT_REFUSE=1 XFSRO_NTH=k: the k-th XFS disk carries a hostile dirty log; a read-only mount
 * must be refused (EUCLEAN) and the guest must survive it. No manifest is involved. */
static int expect_refuse(const char *image) {
	int want = atoi(getenv("XFSRO_NTH") ? getenv("XFSRO_NTH") : "0"), seen = 0;
	char dev[32] = "";
	for (char c = 'a'; c <= 'z' && !dev[0]; c++) {
		char p[32]; snprintf(p, sizeof p, "/dev/vd%c", c);
		int fd = open(p, O_RDONLY);
		if (fd < 0) continue;
		uint8_t b[512];
		if (pread(fd, b, sizeof b, 0) == (ssize_t)sizeof b && !memcmp(b, "XFSB", 4) && seen++ == want) strcpy(dev, p);
		close(fd);
	}
	if (!dev[0]) { printf("no XFS disk number %d\n", want); printf("xfsrotest %s: FAIL\n", image); return 1; }
	snprintf(g_root, sizeof g_root, "/mnt/xfs-%s", image);
	mkdir("/mnt", 0755); mkdir(g_root, 0755);
	errno = 0;
	int r = mount(dev, g_root, "xfs", MS_RDONLY, "");
	int e = errno;
	if (r == 0) umount(g_root);
	printf("hostile log on %s: mount ro -> %d errno %d\n", dev, r, e);
	rep("hostile_log_refused", r != 0 && e == 117 /* EUCLEAN */);
	/* the guest is alive and the server still answers: a second attempt gives the same answer */
	errno = 0;
	rep("refused_again_not_crashed", mount(dev, g_root, "xfs", MS_RDONLY, "") != 0 && errno == 117);
	printf("xfsrotest %s: %s\n", image, fails ? "FAIL" : "PASS");
	return fails ? 1 : 0;
}

#include <sys/mman.h>
#include <sys/wait.h>

/* Run `path` 50 times (fork+exec, wait), expecting exit 0 each time. Returns the number that failed. */
static int exec_many(const char *path, char *const argv[]) {
	int bad = 0;
	for (int i = 0; i < 50; i++) {
		pid_t c = fork();
		if (c == 0) { execv(path, argv); _exit(127); }
		int st = 0;
		if (c < 0 || waitpid(c, &st, 0) != c || !WIFEXITED(st) || WEXITSTATUS(st) != 0) bad++;
	}
	return bad;
}

/* mmap tests on the first regular files of the tree: MAP_SHARED PROT_READ content equals the oracle hash,
 * a MAP_PRIVATE write is a COW that does not change what the file reads back. */
static void mmap_tests(void) {
	int tried = 0, shared_ok = 0, priv_ok = 0;
	for (size_t i = 0; i < g_hash.n && tried < 8; i++) {
		const char *rel = g_hash.v[i] + 66;
		char fp[600]; snprintf(fp, sizeof fp, "%s/%s", g_root, rel);
		struct stat st;
		if (stat(fp, &st) != 0 || !S_ISREG(st.st_mode) || st.st_size < 1 || st.st_size > (4 << 20)) continue;
		int fd = open(fp, O_RDONLY);
		if (fd < 0) continue;
		tried++;
		size_t n = (size_t)st.st_size;
		uint8_t *m = mmap(NULL, n, PROT_READ, MAP_SHARED, fd, 0);
		if (m != MAP_FAILED) {
			struct sha sh; sha_init(&sh); sha_upd(&sh, m, n);
			char hx[80]; sha_hex(&sh, hx);
			if (strncmp(hx, g_hash.v[i], 64) == 0) shared_ok++;
			munmap(m, n);
		} else printf("mmap shared %s: errno %d\n", rel, errno);
		uint8_t *w = mmap(NULL, n, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
		if (w != MAP_FAILED) {
			uint8_t first; if (pread(fd, &first, 1, 0) != 1) first = 0;
			w[0] = (uint8_t)(first ^ 0xff);
			uint8_t again = 0; ssize_t r = pread(fd, &again, 1, 0);
			if (w[0] == (uint8_t)(first ^ 0xff) && r == 1 && again == first) priv_ok++;
			munmap(w, n);
		} else printf("mmap private %s: errno %d\n", rel, errno);
		close(fd);
	}
	rep("mmap_shared_ro", tried > 0 && shared_ok == tried);
	rep("mmap_private_cow", tried > 0 && priv_ok == tried);
}

/* O_DIRECT (lane odirect): aligned direct reads hash like the buffered ones, misalignment is EINVAL, reads stop at EOF. */
#ifndef O_DIRECT
#define O_DIRECT 040000
#endif
static long meminfo_cached(void) {
	char b[2048]; int fd = open("/proc/meminfo", O_RDONLY);
	if (fd < 0) return -1;
	ssize_t n = read(fd, b, sizeof b - 1); close(fd);
	if (n <= 0) return -1;
	b[n] = 0;
	char *c = strstr(b, "Cached:");
	return c ? atol(c + 7) : -1;
}
static void odirect_tests(void) {
	int tried = 0, ok = 0, einval = 0, tried_e = 0, tail_ok = 0, tried_t = 0;
	static uint8_t raw[(1 << 16) + 4096];
	uint8_t *buf = (uint8_t *)(((uintptr_t)raw + 4095) & ~(uintptr_t)4095);
	for (size_t i = 0; i < g_hash.n && tried < 12; i++) {
		const char *rel = g_hash.v[i] + 66;
		char fp[600]; snprintf(fp, sizeof fp, "%s/%s", g_root, rel);
		struct stat st;
		if (stat(fp, &st) != 0 || !S_ISREG(st.st_mode) || st.st_size < 1) continue;
		int fd = open(fp, O_RDONLY | O_DIRECT);
		if (fd < 0) continue;
		tried++;
		struct sha sh; sha_init(&sh);
		off_t off = 0; int bad = 0;
		for (;;) {
			ssize_t n = pread(fd, buf, 1 << 16, off);
			if (n < 0) { bad = 1; printf("odirect read %s: errno %d\n", rel, errno); break; }
			if (n == 0) break;
			sha_upd(&sh, buf, n); off += n;
			if (n < (1 << 16)) break;
		}
		char hx[80]; sha_hex(&sh, hx);
		if (!bad && off == st.st_size && strncmp(hx, g_hash.v[i], 64) == 0) ok++;
		else if (!bad) printf("odirect %s: %lld of %lld bytes hash %s\n", rel, (long long)off, (long long)st.st_size, hx);
		tried_e++;
		if (pread(fd, buf, 4096, 1) < 0 && errno == EINVAL && pread(fd, buf + 1, 4096, 0) < 0 && errno == EINVAL
		    && pread(fd, buf, 100, 0) < 0 && errno == EINVAL) einval++;
		/* short read at EOF: the last block of a file whose size is not 4096-aligned returns size % 4096 */
		if (st.st_size % 4096 != 0) {
			tried_t++;
			off_t last = st.st_size & ~(off_t)4095;
			if (pread(fd, buf, 4096, last) == st.st_size - last) tail_ok++;
		}
		close(fd);
	}
	rep("odirect_read_hash", tried > 0 && ok == tried);
	rep("odirect_misaligned_einval", tried_e > 0 && einval == tried_e);
	rep("odirect_short_read_eof", tail_ok == tried_t);

	/* statx STATX_DIOALIGN: max(512, device logical block size), a power of two. */
	{
		struct { uint32_t mask; uint32_t pad[63]; } sx;
		memset(&sx, 0, sizeof sx);
		char sp[600] = ""; int rc = -1;
		for (size_t i = 0; i < g_hash.n; i++) {
			struct stat st; snprintf(sp, sizeof sp, "%s/%s", g_root, g_hash.v[i] + 66);
			if (stat(sp, &st) == 0 && S_ISREG(st.st_mode)) break;
			sp[0] = 0;
		}
		if (sp[0]) rc = syscall(SYS_statx, AT_FDCWD, sp, 0, 0x2000, &sx);
		uint32_t ma = sx.pad[37], oa = sx.pad[38]; /* stx_dio_mem_align@152, stx_dio_offset_align@156 */
		rep("statx_dioalign", rc == 0 && (sx.mask & 0x2000) && ma >= 512 && oa >= 512 && ma <= 4096 && oa <= 4096
		    && !(ma & (ma - 1)) && !(oa & (oa - 1)));
	}
	/* A direct read of a large file leaves /proc/meminfo Cached alone (buffered would add its size). */
	{
		long best = -1; char bp[600] = "";
		for (size_t i = 0; i < g_hash.n; i++) {
			char fp[600]; snprintf(fp, sizeof fp, "%s/%s", g_root, g_hash.v[i] + 66);
			struct stat st;
			if (stat(fp, &st) == 0 && S_ISREG(st.st_mode) && st.st_size > best) { best = st.st_size; strcpy(bp, fp); }
		}
		if (best >= 4 << 20) {
			long c0 = meminfo_cached(), c1 = -1;
			int fd = open(bp, O_RDONLY | O_DIRECT);
			long tot = 0;
			if (fd >= 0) {
				ssize_t n; off_t off = 0;
				while (tot < (4 << 20) && (n = pread(fd, buf, 1 << 16, off)) > 0) { tot += n; off += n; }
				c1 = meminfo_cached();
				close(fd);
			}
			rep("odirect_bypasses_pagecache", c0 >= 0 && c1 >= 0 && tot >= (4 << 20) && c1 - c0 < 2048);
		} else {
			printf("odirect_bypasses_pagecache: SKIP (no file >= 4 MiB)\n");
		}
	}
}

/* exec: run an ELF executable stored on the xfs image (when the image has one), then 50 exec's of it. */
static void exec_tests(void) {
	char found[600] = "";
	for (size_t i = 0; i < g_hash.n && !found[0]; i++) {
		const char *rel = g_hash.v[i] + 66;
		char fp[600]; snprintf(fp, sizeof fp, "%s/%s", g_root, rel);
		struct stat st;
		if (stat(fp, &st) != 0 || !S_ISREG(st.st_mode) || !(st.st_mode & 0111) || st.st_size < 64) continue;
		int fd = open(fp, O_RDONLY); uint8_t h[20] = {0};
		if (fd >= 0) { if (read(fd, h, 20) != 20) h[0] = 0; close(fd); }
		/* an ELF of this guest's architecture (e_machine at offset 18) */
#if defined(__x86_64__)
		const int mach = 62;
#else
		const int mach = 183;
#endif
		if (h[0] == 0x7f && h[1] == 'E' && h[2] == 'L' && h[3] == 'F' && (h[18] | h[19] << 8) == mach) snprintf(found, sizeof found, "%s", fp);
	}
	if (!found[0]) { printf("exec: no ELF executable on this image, skipped\n"); return; }
	char *av[] = {found, (char *)"--version", NULL};
	pid_t c = fork();
	if (c == 0) { freopen("/dev/null", "w", stdout); freopen("/dev/null", "w", stderr); execv(found, av); _exit(errno == ENOEXEC ? 126 : 127); }
	int st = 0; waitpid(c, &st, 0);
	/* ran at all: any exit status but the exec-failed ones */
	rep("exec", WIFEXITED(st) && WEXITSTATUS(st) != 126 && WEXITSTATUS(st) != 127);
	int bad = 0;
	for (int i = 0; i < 50; i++) {
		pid_t k = fork();
		if (k == 0) { freopen("/dev/null", "w", stdout); freopen("/dev/null", "w", stderr); execv(found, av); _exit(127); }
		int ks = 0;
		if (k < 0 || waitpid(k, &ks, 0) != k || !WIFEXITED(ks) || WEXITSTATUS(ks) == 126 || WEXITSTATUS(ks) == 127) bad++;
	}
	rep("exec50_xfs", bad == 0);
}

int main(int argc, char **argv) {
	if (getenv("XFSRO_EXEC_CHILD")) return 0;
	if (argc >= 2 && getenv("XFSRO_EXPECT_REFUSE")) return expect_refuse(argv[1]);
	if (argc < 2) { fprintf(stderr, "usage: xfsrotest <image> [<xfs-blockdev> <manifest-blockdev>]\n"); return 2; }
	char devb[32], mdevb[32];
	const char *image = argv[1], *dev, *mdev;
	if (argc >= 4) { dev = argv[2]; mdev = argv[3]; }
	else {
		if (!autodetect(image, devb, mdevb)) { printf("no manifest or no XFS disk for %s\n", image); printf("xfsrotest %s: FAIL\n", image); return 1; }
		dev = devb; mdev = mdevb;
	}
	printf("xfsrotest %s: xfs=%s manifest=%s\n", image, dev, mdev);
	snprintf(g_root, sizeof g_root, "/mnt/xfs-%s", image);
	/* host check of the comparison itself: XFSRO_WALKONLY=<already mounted dir> skips mount and fence */
	if (getenv("XFSRO_WALKONLY")) {
		snprintf(g_root, sizeof g_root, "%s", getenv("XFSRO_WALKONLY"));
		walk(g_root, ".");
		printf("walked %lu files, %lu dirs, %lu errors\n", g_files, g_dirs, g_walk_err);
		rep("tree", mismatch_sets(mdev, image, "tree", &g_tree));
		rep("hashes", mismatch_sets(mdev, image, "hashes", &g_hash));
		rep("symlinks", mismatch_sets(mdev, image, "symlinks", &g_link));
		rep("xattrs", mismatch_sets(mdev, image, "xattrs", &g_xattr));
		return fails ? 1 : 0;
	}
	mkdir("/mnt", 0755); mkdir(g_root, 0755);

	/* a read-write mount of an XFS volume is refused (the server has no write path) */
	errno = 0;
	int rw = mount(dev, g_root, "xfs", 0, "");
	rep("rw_mount_refused", rw != 0 && errno == EROFS);
	if (rw == 0) { umount(g_root); }

	/* XFSRO_DATA: mount data string of the read-only mount (the negative control of xfsrecov uses
	 * "norecovery": a dirty log must then NOT show the recovered tree) */
	const char *mdata = getenv("XFSRO_DATA") ? getenv("XFSRO_DATA") : "";
	if (mount(dev, g_root, "xfs", MS_RDONLY, mdata) != 0) { printf("mount ro: errno %d\n", errno); rep("mount_ro", 0); printf("xfsrotest %s: FAIL\n", image); return 1; }
	rep("mount_ro", 1);
	errno = 0;
	rep("second_mount_refused", mount(dev, g_root, "xfs", MS_RDONLY, "") != 0);

	walk(g_root, ".");
	printf("walked %lu files, %lu dirs, %lu errors\n", g_files, g_dirs, g_walk_err);
	/* g_root-relative names carry the leading "./" of find: rebuild them from "." */
	rep("walk_errors", g_walk_err == 0);
	rep("tree", mismatch_sets(mdev, image, "tree", &g_tree));
	rep("hashes", mismatch_sets(mdev, image, "hashes", &g_hash));
	rep("symlinks", mismatch_sets(mdev, image, "symlinks", &g_link));
	rep("xattrs", mismatch_sets(mdev, image, "xattrs", &g_xattr));

	mmap_tests();
	odirect_tests();
	exec_tests();
	/* 50 exec's of this very binary from the root filesystem (f2fs) */
	{ setenv("XFSRO_EXEC_CHILD", "1", 1); char *av[] = {(char *)"/bin/xfsrotest", NULL}; rep("exec50_f2fs", exec_many("/bin/xfsrotest", av) == 0); unsetenv("XFSRO_EXEC_CHILD"); }

	/* ---- write fence ---- */
	char p[320];
	snprintf(p, sizeof p, "%s/xfsrotest-new", g_root);
	errno = 0; int fd = open(p, O_CREAT | O_WRONLY, 0644);
	rep("create_refused", fd < 0 && errno == EROFS);
	if (fd >= 0) close(fd);
	errno = 0; rep("mkdir_refused", mkdir(p, 0755) != 0 && errno == EROFS);
	/* specials: FIFO, UNIX socket node and device node creation are EROFS like any create (lane fsspecial) */
	errno = 0; rep("fifo_xfs", mkfifo(p, 0644) != 0 && errno == EROFS);
	errno = 0; rep("fifo_xfs_mknod_sock", mknod(p, S_IFSOCK | 0644, 0) != 0 && errno == EROFS);
	/* the first regular file of the tree, opened for writing and truncated */
	snprintf(p, sizeof p, "%s", g_hash.n ? g_hash.v[0] + 66 : "");
	char fp[600]; snprintf(fp, sizeof fp, "%s/%s", g_root, p);
	errno = 0; fd = open(fp, O_WRONLY | O_TRUNC);
	rep("open_for_write_refused", fd < 0 && errno == EROFS);
	if (fd >= 0) close(fd);
	errno = 0; rep("unlink_refused", unlink(fp) != 0 && errno == EROFS);
	errno = 0; rep("chmod_refused", chmod(fp, 0777) != 0 && errno == EROFS);
	/* a raw write to the block device under the live mount: the superblock sector, then deep in the volume */
	static uint8_t z[4096];
	int bad = 0;
	off_t offs[3] = {0, 4096, 1 << 20};
	for (int i = 0; i < 3; i++) {
		fd = open(dev, O_WRONLY);
		if (fd >= 0) {
			ssize_t w = pwrite(fd, z, sizeof z, offs[i]);
			if (w > 0) { printf("raw write at %lld succeeded (%zd)\n", (long long)offs[i], w); bad++; }
			close(fd);
		}
	}
	rep("raw_device_write_refused", bad == 0);
	/* the volume still reads the same */
	struct stat st; rep("still_mounted", stat(g_root, &st) == 0 && S_ISDIR(st.st_mode));

	rep("umount", umount(g_root) == 0);
	printf("xfsrotest %s: %s\n", image, fails ? "FAIL" : "PASS");
	return fails ? 1 : 0;
}
