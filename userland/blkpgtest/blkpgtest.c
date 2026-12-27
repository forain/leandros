/* blkpgtest <disk> (lane blkpgreg): partitions created at runtime must be
 * mountable. On a blank spare virtio disk: write a GPT, BLKRRPART, mkfs f2fs
 * on the new partition (leandros-install mkhome), mount it, write and read a
 * file, EBUSY while mounted/open, unmount; delete the partition from the table,
 * BLKRRPART, the mount now fails; BLKPG add/del likewise, also after a lazy unmount.
 * /dev is right when BLKPG returns, also while other threads look nodes up.
 * Output: "case: PASS|FAIL", final "blkpgtest: PASS|FAIL". */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#define BLKRRPART_ 0x125F
#define BLKPG_ 0x1269
#define SS 512u
#define P1_START 2048ull
#define P1_LEN 32768ull
#define P2_START 40960ull
#define P2_LEN 131072ull

struct blkpg_partition { long long start, length; int pno; char devname[64], volname[64]; };
struct blkpg_ioctl_arg { int op, flags, datalen; void *data; };

static int fails;
static void rep(const char *n, int ok) { printf("%s: %s\n", n, ok ? "PASS" : "FAIL"); fflush(stdout); if (!ok) fails++; }

static uint32_t crc32(const uint8_t *d, size_t n) {
	uint32_t c = 0xFFFFFFFFu;
	for (size_t i = 0; i < n; i++) { c ^= d[i]; for (int k = 0; k < 8; k++) c = (c >> 1) ^ (0xEDB88320u & -(c & 1)); }
	return ~c;
}
static void le32(uint8_t *p, uint32_t v) { for (int i = 0; i < 4; i++) p[i] = v >> (8 * i); }
static void le64(uint8_t *p, uint64_t v) { for (int i = 0; i < 8; i++) p[i] = v >> (8 * i); }

static const uint8_t TYPE_LINUX[16] = {0xAF,0x3D,0xC6,0x0F,0x83,0x84,0x72,0x47,0x8E,0x79,0x3D,0x69,0xD8,0x47,0x7D,0xE4};
static const uint8_t DISK_GUID[16] = {1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16};

/* Write a GPT with the first `n` of the two partitions (n = 0..2) to `fd`. */
static int write_gpt(int fd, uint64_t total, int n) {
	static uint8_t ents[128 * 128];
	memset(ents, 0, sizeof ents);
	uint64_t st[2] = {P1_START, P2_START}, ln[2] = {P1_LEN, P2_LEN};
	for (int i = 0; i < n; i++) {
		uint8_t *e = ents + i * 128;
		memcpy(e, TYPE_LINUX, 16);
		for (int k = 0; k < 16; k++) e[16 + k] = 0xA0 + i * 16 + k;
		le64(e + 32, st[i]); le64(e + 40, st[i] + ln[i] - 1);
	}
	uint32_t ecrc = crc32(ents, sizeof ents);
	uint8_t mbr[SS] = {0}, hdr[SS];
	mbr[446 + 4] = 0xEE; le32(mbr + 446 + 8, 1); le32(mbr + 446 + 12, total > 0xFFFFFFFFull ? 0xFFFFFFFFu : (uint32_t)(total - 1));
	mbr[510] = 0x55; mbr[511] = 0xAA;
	for (int bk = 0; bk < 2; bk++) {
		memset(hdr, 0, SS);
		memcpy(hdr, "EFI PART", 8); le32(hdr + 8, 0x10000); le32(hdr + 12, 92);
		le64(hdr + 24, bk ? total - 1 : 1); le64(hdr + 32, bk ? 1 : total - 1);
		le64(hdr + 40, 34); le64(hdr + 48, total - 34);
		memcpy(hdr + 56, DISK_GUID, 16);
		le64(hdr + 72, bk ? total - 33 : 2); le32(hdr + 80, 128); le32(hdr + 84, 128); le32(hdr + 88, ecrc);
		le32(hdr + 16, 0); le32(hdr + 16, crc32(hdr, 92));
		if (pwrite(fd, ents, sizeof ents, (bk ? total - 33 : 2) * SS) != (ssize_t)sizeof ents) return -1;
		if (pwrite(fd, hdr, SS, (bk ? total - 1 : 1) * SS) != SS) return -1;
	}
	if (pwrite(fd, mbr, SS, 0) != SS) return -1;
	fsync(fd);
	return 0;
}

static int blkpg(int fd, int op, int pno, uint64_t start_b, uint64_t len_b) {
	struct blkpg_partition p; memset(&p, 0, sizeof p);
	p.start = start_b; p.length = len_b; p.pno = pno;
	struct blkpg_ioctl_arg a = { op, 0, sizeof p, &p };
	return ioctl(fd, BLKPG_, &a);
}

/* udevd opens every new or written partition for a moment (blkid), and an open partition cannot be deleted. Let it finish before
 * the mount, so that a delete right after the umount shows whether the file system still has the device. */
static void settle(void) { if (system("udevadm settle --timeout=10 >/dev/null 2>&1") != 0) printf("udevadm settle: failed\n"); }

/* A failed step: its errno and who has the partition open. */
static void why(const char *n, int e, const char *part) {
	printf("%s: errno %d (%s)\n", n, e, strerror(e));
	DIR *p = opendir("/proc");
	for (struct dirent *d; p && (d = readdir(p)); ) {
		if (d->d_name[0] < '0' || d->d_name[0] > '9') continue;
		char dir[300], link[600], to[128], comm[32] = "?";
		snprintf(dir, sizeof dir, "/proc/%s/fd", d->d_name);
		DIR *q = opendir(dir);
		for (struct dirent *f; q && (f = readdir(q)); ) {
			snprintf(link, sizeof link, "%s/%s", dir, f->d_name);
			ssize_t l = readlink(link, to, sizeof to - 1);
			if (l < 0) continue;
			to[l] = 0;
			if (strcmp(to, part)) continue;
			snprintf(link, sizeof link, "/proc/%s/comm", d->d_name);
			int c = open(link, O_RDONLY);
			if (c >= 0) { l = read(c, comm, sizeof comm - 1); comm[l > 0 ? l - 1 : 0] = 0; close(c); }
			printf("%s: open in %s (%s)\n", part, d->d_name, comm);
		}
		if (q) closedir(q);
	}
	if (p) closedir(p);
	fflush(stdout);
}

static int try_mount(const char *src, const char *tgt) { return mount(src, tgt, "f2fs", 0, NULL); }

/* Look nodes up all the time: a lookup brings /dev in line with a change too, and may be doing so when BLKPG returns. */
static atomic_int stop;
static void *looker(void *part) {
	struct stat st;
	while (!atomic_load(&stop)) { stat(part, &st); stat("/dev/null", &st); }
	return NULL;
}

/* After each BLKPG add the node is there, after each del it is gone. */
static void node_rounds(int fd, const char *part) {
	enum { ROUNDS = 300, LOOKERS = 3 };
	pthread_t t[LOOKERS];
	int n = 0, missing = 0, left = 0, err = 0, done = 0;
	time_t over = time(NULL) + 20;
	while (n < LOOKERS && pthread_create(&t[n], NULL, looker, (void *)part) == 0) n++;
	rep("node_lookers", n == LOOKERS);
	for (int i = 0; i < ROUNDS && !err && time(NULL) < over; i++, done++) {
		if (blkpg(fd, 1, 2, P2_START * SS, P2_LEN * SS) != 0) { err = errno; why("node_add", err, part); break; }
		missing += access(part, F_OK) != 0;
		/* udevd may have the new partition open for a moment */
		time_t end = time(NULL) + 10;
		while (blkpg(fd, 2, 2, 0, 0) != 0) {
			if (errno != EBUSY || time(NULL) > end) { err = errno; why("node_del", err, part); break; }
			usleep(1000);
		}
		if (!err) left += access(part, F_OK) == 0;
	}
	atomic_store(&stop, 1);
	while (n > 0) pthread_join(t[--n], NULL);
	printf("nodes: %d rounds, %d missing after add, %d left after del\n", done, missing, left);
	rep("node_rounds", !err && done > 0);
	rep("node_there_after_add", missing == 0);
	rep("node_gone_after_del", left == 0);
}

int main(int argc, char **argv) {
	if (argc < 2) { fprintf(stderr, "usage: blkpgtest <diskname e.g. vdd>\n"); return 2; }
	char disk[64], p2[96], cmd[256];
	snprintf(disk, sizeof disk, "/dev/%s", argv[1]);
	snprintf(p2, sizeof p2, "/dev/%s2", argv[1]);
	const char *mp = "/mnt/blkpg";
	mkdir("/mnt", 0755); mkdir(mp, 0755);
	int fd = open(disk, O_RDWR);
	if (fd < 0) { perror(disk); return 1; }
	off_t sz = lseek(fd, 0, SEEK_END);
	uint64_t total = sz / SS;
	rep("disk_size", sz >= (off_t)((P2_START + P2_LEN + 40) * SS));

	/* 1: the partition does not exist yet */
	errno = 0; rep("mount_before_table", try_mount(p2, mp) != 0);

	/* 2: GPT + BLKRRPART makes /dev/<disk>2 resolvable */
	rep("write_gpt", write_gpt(fd, total, 2) == 0);
	rep("rrpart_add", ioctl(fd, BLKRRPART_, 0) == 0);
	rep("node_exists", access(p2, F_OK) == 0);
	snprintf(cmd, sizeof cmd, "/usr/sbin/leandros-install mkhome --out %s --size 64M --full >/tmp/mkhome.log 2>&1", p2);
	int mk = system(cmd);
	if (mk != 0) { printf("mkhome rc=%d access=%d\n", mk, access("/usr/sbin/leandros-install", X_OK)); system("head -c 400 /tmp/mkhome.log"); }
	rep("mkfs_f2fs", mk == 0);
	settle();
	errno = 0;
	int r = try_mount(p2, mp);
	rep("mount_after_rrpart", r == 0);
	if (r == 0) {
		char f[128]; snprintf(f, sizeof f, "%s/hello.txt", mp);
		int w = open(f, O_CREAT | O_WRONLY | O_TRUNC, 0644);
		rep("write_file", w >= 0 && write(w, "blkpg-ok", 8) == 8);
		if (w >= 0) close(w);
		char buf[16] = {0}; int rd = open(f, O_RDONLY);
		rep("read_file", rd >= 0 && read(rd, buf, 8) == 8 && !memcmp(buf, "blkpg-ok", 8));
		if (rd >= 0) close(rd);
		errno = 0; rep("rrpart_ebusy_mounted", ioctl(fd, BLKRRPART_, 0) == -1 && errno == EBUSY);
		errno = 0; rep("blkpg_del_ebusy_mounted", blkpg(fd, 2, 2, 0, 0) == -1 && errno == EBUSY);
		rep("umount", umount(mp) == 0);
	}
	/* EBUSY while a partition node is open */
	int pf = open(p2, O_RDONLY);
	errno = 0; rep("rrpart_ebusy_open", pf >= 0 && ioctl(fd, BLKRRPART_, 0) == -1 && errno == EBUSY);
	if (pf >= 0) close(pf);

	/* 3: delete the partition from the table, BLKRRPART: mount now fails */
	rep("write_gpt_p1_only", write_gpt(fd, total, 1) == 0);
	r = ioctl(fd, BLKRRPART_, 0);
	if (r != 0) why("rrpart_del", errno, p2);
	rep("rrpart_del", r == 0);
	errno = 0; rep("mount_after_rrpart_del", try_mount(p2, mp) != 0 && errno == ENXIO);
	rep("node_gone", access(p2, F_OK) != 0);

	/* 4: BLKPG add makes it mountable again (the f2fs bytes are still there) */
	rep("blkpg_add", blkpg(fd, 1, 2, P2_START * SS, P2_LEN * SS) == 0);
	settle();
	r = try_mount(p2, mp);
	rep("mount_after_blkpg_add", r == 0);
	if (r == 0) {
		char f[128]; snprintf(f, sizeof f, "%s/hello.txt", mp);
		char buf[16] = {0}; int rd = open(f, O_RDONLY);
		rep("persisted_file", rd >= 0 && read(rd, buf, 8) == 8 && !memcmp(buf, "blkpg-ok", 8));
		if (rd >= 0) close(rd);
		errno = 0; rep("blkpg_del_ebusy_mounted2", blkpg(fd, 2, 2, 0, 0) == -1 && errno == EBUSY);
		rep("umount2", umount(mp) == 0);
	}
	r = blkpg(fd, 2, 2, 0, 0);
	if (r != 0) why("blkpg_del", errno, p2);
	rep("blkpg_del", r == 0);
	errno = 0; rep("mount_after_blkpg_del", try_mount(p2, mp) != 0 && errno == ENXIO);

	/* 5: a lazy unmount: the device is held as long as a file is open and free as soon as its close returns */
	rep("blkpg_add_lazy", blkpg(fd, 1, 2, P2_START * SS, P2_LEN * SS) == 0);
	settle();
	r = try_mount(p2, mp);
	rep("mount_lazy", r == 0);
	if (r == 0) {
		char f[128]; snprintf(f, sizeof f, "%s/hello.txt", mp);
		int rd = open(f, O_RDONLY);
		rep("umount_lazy", rd >= 0 && umount2(mp, MNT_DETACH) == 0);
		errno = 0; rep("blkpg_del_ebusy_lazy", blkpg(fd, 2, 2, 0, 0) == -1 && errno == EBUSY);
		if (rd >= 0) close(rd);
		r = blkpg(fd, 2, 2, 0, 0);
		if (r != 0) why("blkpg_del_lazy", errno, p2);
		rep("blkpg_del_lazy", r == 0);
	}

	/* 6: the node comes and goes with the partition */
	node_rounds(fd, p2);
	close(fd);
	printf("blkpgtest: %s\n", fails ? "FAIL" : "PASS");
	return fails ? 1 : 0;
}
