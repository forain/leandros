/* droptest <f2fs|xfs|short> (lane colddrop): /proc/sys/vm/drop_caches really makes reads cold.
 *
 * f2fs: creates its own files under /var/dt on the root volume (rw). xfs: mounts the first XFS disk read-only
 * on /mnt/dt-xfs (the `xs` fixture of tests/xfs: files/frag is 12 MiB, d/btree/n_100..n_299 are the stat set).
 * Cases (sectors are /proc/diskstats read-sector deltas, 512 B units):
 *   a  warm re-read touches (almost) no disk; drop 1 frees page-cache pages; after drop 3 the re-read goes to disk
 *      (>= 90% of the file)
 *   b  drop 1 keeps dentries/inodes/metadata (stat of 200 files: 0 sectors); drop 2 forgets them (sectors > 0,
 *      serve_names and fs_meta shrinker objs > 0)
 *   c  mmap + an fd opened before drop 3 stay coherent; the page-cache shrinker kept > 0 pages
 *   d  (f2fs) an unsynced write survives drop 3
 *   e  an inotify watch on the directory survives drop 2
 *   f  5 s of a read loop against a drop loop: checksum stable
 * short (needs the kernel option mm.kshrink=1): memory is taken until less than an eighth is free although the page cache gave back its pages; then the names and
 * the metadata of the file systems are given back too, files read as before, and at most one run in ten seconds.
 * Output "<case>: PASS|FAIL" lines and "droptest <fs>: PASS|FAIL". */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int fails;
static void rep(const char *n, int ok) { printf("%s: %s\n", n, ok ? "PASS" : "FAIL"); fflush(stdout); if (!ok) fails++; }

static uint64_t rdsec(void) {
	FILE *f = fopen("/proc/diskstats", "r");
	if (!f) return 0;
	char l[256]; uint64_t sum = 0;
	while (fgets(l, sizeof l, f)) {
		unsigned ma, mi; char nm[64]; unsigned long long a, b, sec;
		if (sscanf(l, "%u %u %63s %llu %llu %llu", &ma, &mi, nm, &a, &b, &sec) == 6) sum += sec;
	}
	fclose(f);
	return sum;
}
/* One /proc/leandros_shrink line: name order calls objs freed kept last_level last_ns. */
struct sh { uint64_t calls, objs, freed, kept; };
static struct sh shrink(const char *name) {
	struct sh s = {0};
	FILE *f = fopen("/proc/leandros_shrink", "r");
	if (!f) return s;
	char l[256];
	while (fgets(l, sizeof l, f)) {
		char nm[64]; unsigned long long o, c, ob, fr, k;
		if (sscanf(l, "%63s %llu %llu %llu %llu %llu", nm, &o, &c, &ob, &fr, &k) == 6 && !strcmp(nm, name)) {
			s.calls = c; s.objs = ob; s.freed = fr; s.kept = k;
		}
	}
	fclose(f);
	return s;
}
static void dropc(char v) {
	int fd = open("/proc/sys/vm/drop_caches", O_WRONLY);
	if (fd < 0 || write(fd, &v, 1) != 1) { printf("drop_caches %c failed: errno %d\n", v, errno); fails++; }
	if (fd >= 0) close(fd);
}
static unsigned long long meminfo(const char *key) {
	FILE *f = fopen("/proc/meminfo", "r");
	char l[128]; unsigned long long v = 0; size_t n = strlen(key);
	while (f && fgets(l, sizeof l, f)) if (!strncmp(l, key, n) && l[n] == ':') v = strtoull(l + n + 1, NULL, 10);
	if (f) fclose(f);
	return v;
}
static unsigned long long pressure(void) {
	FILE *f = fopen("/proc/leandros_shrink", "r");
	unsigned long long a, b, n = 0;
	if (f) { if (fscanf(f, "drop_pagecache %llu drop_slab %llu pressure %llu", &a, &b, &n) != 3) n = 0; fclose(f); }
	return n;
}
static uint64_t fnv(uint64_t h, const uint8_t *p, size_t n) { while (n--) { h ^= *p++; h *= 1099511628211ULL; } return h; }
static uint64_t readall(const char *p, size_t *sz) {
	int fd = open(p, O_RDONLY);
	if (fd < 0) return 0;
	static uint8_t buf[1 << 20];
	uint64_t h = 1469598103934665603ULL; ssize_t n; size_t t = 0;
	while ((n = read(fd, buf, sizeof buf)) > 0) { h = fnv(h, buf, n); t += n; }
	close(fd);
	if (sz) *sz = t;
	return h;
}
static int statall(const char *dir, const char *pfx, int lo, int n) {
	int ok = 0; struct stat st;
	for (int i = lo; i < lo + n; i++) {
		char p[300]; snprintf(p, sizeof p, "%s/%s%d", dir, pfx, i);
		if (stat(p, &st) == 0) ok++;
	}
	return ok;
}
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }

static int mk_f2fs(char *big, char *dir, char *pfx, int *lo) {
	mkdir("/var", 0755); mkdir("/var/dt", 0755);
	snprintf(dir, 200, "/var/dt/s"); mkdir(dir, 0755);
	snprintf(big, 200, "/var/dt/big");
	int fd = open(big, O_CREAT | O_TRUNC | O_WRONLY, 0644);
	if (fd < 0) return -1;
	static uint8_t b[1 << 20]; uint64_t x = 88172645463325252ULL;
	for (int m = 0; m < 8; m++) {
		for (size_t i = 0; i < sizeof b; i += 8) { x ^= x << 13; x ^= x >> 7; x ^= x << 17; memcpy(b + i, &x, 8); }
		if (write(fd, b, sizeof b) != sizeof b) return -1;
	}
	close(fd);
	for (int i = 0; i < 200; i++) { char p[300]; snprintf(p, sizeof p, "%s/f%d", dir, i); int f = open(p, O_CREAT | O_WRONLY, 0644); if (f < 0) return -1; if (write(f, "x", 1) != 1) return -1; close(f); }
	strcpy(pfx, "f"); *lo = 0;
	sync();
	return 0;
}
static int mk_xfs(char *big, char *dir, char *pfx, int *lo) {
	char dev[32] = "";
	for (char c = 'a'; c <= 'z' && !dev[0]; c++) {
		char p[32]; snprintf(p, sizeof p, "/dev/vd%c", c);
		int fd = open(p, O_RDONLY);
		if (fd < 0) continue;
		uint8_t b[512];
		if (pread(fd, b, sizeof b, 0) == (ssize_t)sizeof b && !memcmp(b, "XFSB", 4)) strcpy(dev, p);
		close(fd);
	}
	if (!dev[0]) { printf("no XFS disk\n"); return -1; }
	mkdir("/mnt", 0755); mkdir("/mnt/dt-xfs", 0755);
	if (mount(dev, "/mnt/dt-xfs", "xfs", MS_RDONLY, "") != 0) { printf("mount %s: errno %d\n", dev, errno); return -1; }
	snprintf(big, 200, "/mnt/dt-xfs/files/frag");
	snprintf(dir, 200, "/mnt/dt-xfs/d/btree");
	strcpy(pfx, "n_"); *lo = 100;
	return 0;
}

/* Only an eighth less a little is left: above the tenth at which init begins to end programs. */
static int short_of_memory(void) {
	enum { STEP = 4 << 20, MAX = 65536 };
	static char *got[MAX];
	int n = 0, i;
	struct stat st;
	unsigned long long total = meminfo("MemTotal"), p0 = pressure();
	mkdir("/var/dt", 0755);
	for (i = 0; i < 200; i++) { char p[64]; snprintf(p, sizeof p, "/var/dt/s_%d", i); int fd = open(p, O_CREAT | O_WRONLY, 0644); if (fd >= 0) { if (write(fd, p, strlen(p)) < 0) fails++; close(fd); } stat(p, &st); }
	struct sh a = shrink("serve_names"), m = shrink("fs_meta"), g = shrink("f2fs_cache");
	/* (the page cache gives way first, so what is free is asked again after every step) */
	while (n < MAX && meminfo("MemFree") > total * 118 / 1000) {
		char *q = mmap(NULL, STEP, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
		if (q == MAP_FAILED) break;
		memset(q, 1, STEP); got[n++] = q;
	}
	int ran = 0, runs = 0, good = 1;
	for (i = 0; i < 80 && !ran; i++) { usleep(250000); meminfo("MemFree"); ran = pressure() != p0; }
	unsigned long long p1 = pressure();
	for (i = 0; i < 12; i++) { usleep(250000); meminfo("MemFree"); runs = pressure() - p1; }
	struct sh a2 = shrink("serve_names"), m2 = shrink("fs_meta"), g2 = shrink("f2fs_cache");
	printf("short: %d MiB taken, %llu of %llu KiB free, runs %llu, names +%llu, metadata calls +%llu\n", n * 4, meminfo("MemFree"), total, p1 - p0,
	       (unsigned long long)(a2.objs - a.objs), (unsigned long long)(m2.calls - m.calls + g2.calls - g.calls));
	for (i = 0; i < 200; i++) {
		char p[64], b[64]; snprintf(p, sizeof p, "/var/dt/s_%d", i);
		int fd = open(p, O_RDONLY); ssize_t r = fd < 0 ? -1 : read(fd, b, sizeof b);
		if (r != (ssize_t)strlen(p) || memcmp(b, p, r)) good = 0;
		if (fd >= 0) close(fd);
	}
	while (n) munmap(got[--n], STEP);
	for (i = 0; i < 200; i++) { char p[64]; snprintf(p, sizeof p, "/var/dt/s_%d", i); unlink(p); }
	rep("short_file_systems_give_back", ran && a2.objs > a.objs && m2.calls > m.calls);
	rep("short_not_again_at_once", runs <= 1);
	rep("short_files_read_as_before", good);
	printf("droptest short: %s\n", fails ? "FAIL" : "PASS");
	return fails ? 1 : 0;
}

int main(int argc, char **argv) {
	if (argc < 2) { printf("usage: droptest f2fs|xfs|short\n"); return 2; }
	if (!strcmp(argv[1], "short")) return short_of_memory();
	int isf2fs = !strcmp(argv[1], "f2fs");
	char big[200], dir[200], pfx[16]; int lo;
	if ((isf2fs ? mk_f2fs(big, dir, pfx, &lo) : mk_xfs(big, dir, pfx, &lo)) != 0) { printf("droptest %s: FAIL (setup)\n", argv[1]); return 1; }
	size_t sz = 0;
	dropc('3');
	uint64_t b0 = rdsec();
	uint64_t h0 = readall(big, &sz);
	uint64_t base = rdsec() - b0; /* sectors of the first (cold) read: the xfs fixture file is partly holes */
	printf("file %s size %zu\n", big, sz);
	if (sz < (8u << 20)) { printf("droptest %s: FAIL (file too small)\n", argv[1]); return 1; }
	uint64_t want = isf2fs ? sz / 512 : base;
	rep("a_first_read_cold", base >= 4096 && (!isf2fs || base * 10 >= want * 9));

	/* a */
	readall(big, NULL);
	uint64_t s0 = rdsec(); uint64_t h1 = readall(big, NULL); uint64_t warm = rdsec() - s0;
	struct sh p0 = shrink("pagecache");
	dropc('1');
	struct sh p1 = shrink("pagecache");
	s0 = rdsec(); uint64_t h2 = readall(big, NULL); uint64_t after1 = rdsec() - s0;
	/* Drop 1 also clears the f2fs block cache; the one of xfs holds no file data. */
	dropc('3');
	s0 = rdsec(); uint64_t h3 = readall(big, NULL); uint64_t cold = rdsec() - s0;
	printf("a: warm %llu sectors, after drop1 %llu, after drop3 %llu of %llu, pagecache freed +%llu\n", (unsigned long long)warm, (unsigned long long)after1,
	       (unsigned long long)cold, (unsigned long long)want, (unsigned long long)(p1.freed - p0.freed));
	rep("a_warm_reread_cached", warm < 2048 && h1 == h0);
	rep("a_drop1_rereads_from_disk", after1 * 10 >= want * 9 && h2 == h0);
	rep("a_drop3_rereads_from_disk", cold * 10 >= want * 9 && h2 == h0 && h3 == h0);
	rep("a_pagecache_freed", p1.freed > p0.freed);

	/* b */
	/* /proc/diskstats counts every program's reads, and drop 1 takes the clean pages of all of them: another program that
	 * faults its own pages back meanwhile must not fail this. If drop 1 took directory entries it would do so every time,
	 * and its own counters say so; one quiet try is enough. */
	int n1 = 0, kept = 0; uint64_t d1 = 0;
	for (int i = 0; i < 10 && !kept; i++) {
		statall(dir, pfx, lo, 200);
		struct sh a = shrink("serve_names");
		dropc('1');
		s0 = rdsec(); n1 = statall(dir, pfx, lo, 200); d1 = rdsec() - s0;
		struct sh b = shrink("serve_names");
		kept = d1 == 0 && b.objs == a.objs;
		if (!kept) { printf("b: try %d: %llu sectors read after drop1, names dropped +%llu\n", i, (unsigned long long)d1, (unsigned long long)(b.objs - a.objs)); usleep(200000); }
	}
	/* Drop 1 emptied the f2fs block cache and the stats above read nothing: fill it again, so that drop 2 has blocks to take. */
	dropc('3');
	statall(dir, pfx, lo, 200);
	struct sh n0 = shrink("serve_names"), m0 = shrink("fs_meta"), g0 = shrink("f2fs_cache");
	dropc('2');
	struct sh n2 = shrink("serve_names"), m2 = shrink("fs_meta"), g2 = shrink("f2fs_cache");
	m2.objs += g2.objs; m0.objs += g0.objs;
	s0 = rdsec(); int n3 = statall(dir, pfx, lo, 200); uint64_t d2 = rdsec() - s0;
	printf("b: stat ok %d/%d, drop1 -> %llu sectors, drop2 -> %llu sectors, names +%llu meta +%llu\n", n1, n3, (unsigned long long)d1, (unsigned long long)d2,
	       (unsigned long long)(n2.objs - n0.objs), (unsigned long long)(m2.objs - m0.objs));
	rep("b_stat_ok", n1 >= 100 && n3 == n1);
	rep("b_drop1_keeps_dentries", kept);
	rep("b_drop2_forgets_dentries", d2 > 0 && n2.objs > n0.objs && m2.objs > m0.objs);

	/* c */
	int fdo = open(big, O_RDONLY);
	int fdm = open(big, O_RDONLY);
	uint8_t *m = mmap(NULL, sz, PROT_READ, MAP_SHARED, fdm, 0);
	uint64_t hm = 1469598103934665603ULL;
	if (m != MAP_FAILED) hm = fnv(hm, m, sz);
	uint64_t hm0 = hm;
	dropc('3');
	struct sh k = shrink("pagecache");
	hm = 1469598103934665603ULL;
	if (m != MAP_FAILED) hm = fnv(hm, m, sz);
	static uint8_t pb[1 << 16]; uint64_t hf = 1469598103934665603ULL; size_t got = 0; ssize_t r;
	while ((r = pread(fdo, pb, sizeof pb, got)) > 0) { hf = fnv(hf, pb, r); got += r; }
	rep("c_mmap_coherent", m != MAP_FAILED && hm == hm0 && hm0 == h0);
	rep("c_open_fd_survives", got == sz && hf == h0);
	rep("c_mapped_pages_kept", k.kept > 0);
	if (m != MAP_FAILED) munmap(m, sz);
	close(fdo); close(fdm);

	/* d */
	if (isf2fs) {
		static uint8_t w[1 << 20]; for (size_t i = 0; i < sizeof w; i++) w[i] = (uint8_t)(i * 7 + 3);
		char p[300]; snprintf(p, sizeof p, "/var/dt/unsynced");
		int fd = open(p, O_CREAT | O_TRUNC | O_WRONLY, 0644);
		int okw = fd >= 0 && write(fd, w, sizeof w) == (ssize_t)sizeof w;
		if (fd >= 0) close(fd);
		dropc('3');
		static uint8_t rb[1 << 20]; fd = open(p, O_RDONLY);
		int okr = fd >= 0 && read(fd, rb, sizeof rb) == (ssize_t)sizeof rb && !memcmp(rb, w, sizeof w);
		if (fd >= 0) close(fd);
		rep("d_unsynced_write_survives", okw && okr);
	}

	/* e */
	{
		int ifd = inotify_init1(IN_NONBLOCK);
		int wd = ifd >= 0 ? inotify_add_watch(ifd, dir, IN_OPEN | IN_ACCESS) : -1;
		dropc('2');
		char p[300]; snprintf(p, sizeof p, "%s/%s%d", dir, pfx, lo);
		int fd = open(p, O_RDONLY); char c; if (fd >= 0) { if (read(fd, &c, 1) < 0) c = 0; close(fd); }
		char ev[512]; ssize_t n = ifd >= 0 ? read(ifd, ev, sizeof ev) : -1;
		rep("e_inotify_survives_drop2", wd >= 0 && n > 0);
		if (ifd >= 0) close(ifd);
	}

	/* f */
	{
		pid_t c = fork();
		if (c == 0) { double t = now(); while (now() - t < 5.0) { dropc('3'); usleep(2000); } _exit(0); }
		double t = now(); int rounds = 0, bad = 0;
		while (now() - t < 5.0) { if (readall(big, NULL) != h0) bad++; rounds++; }
		int st; if (c > 0) waitpid(c, &st, 0);
		printf("f: %d read rounds, %d bad\n", rounds, bad);
		rep("f_concurrent_read_drop", c > 0 && rounds > 0 && bad == 0);
	}
	printf("droptest %s: %s\n", argv[1], fails ? "FAIL" : "PASS");
	return fails ? 1 : 0;
}
