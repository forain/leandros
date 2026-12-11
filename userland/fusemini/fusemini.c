/* fusemini: the smallest real FUSE daemon, for the fusemod suite (lane fusemod6b).
 *   fusemini <dir>   open /dev/fuse, mount it on <dir> (fuse.mini), serve until DESTROY / the connection dies.
 * Tree: /hello (read-only file "hello from fusemini\n"), root listing "." ".." "hello". */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

static const char body[] = "hello from fusemini\n";
#define BODY body
#define BUFSZ ((1 << 20) + 8192)

struct in_hdr { uint32_t len, opcode; uint64_t unique, nodeid; uint32_t uid, gid, pid, pad; };
struct out_hdr { uint32_t len; int32_t error; uint64_t unique; };

static void put64(uint8_t *b, int o, uint64_t v) { memcpy(b + o, &v, 8); }
static void put32(uint8_t *b, int o, uint32_t v) { memcpy(b + o, &v, 4); }

/* fuse_attr (88 bytes) */
static void attr(uint8_t *b, uint64_t ino, uint32_t mode, uint64_t size)
{
	memset(b, 0, 88);
	put64(b, 0, ino); put64(b, 8, size); put64(b, 16, (size + 511) / 512);
	put32(b, 60, mode); put32(b, 64, mode & S_IFDIR ? 2 : 1); put32(b, 80, 4096);
}

static void reply(int fd, uint64_t unique, int err, const void *body, size_t n)
{
	uint8_t *m = malloc(sizeof(struct out_hdr) + n);
	struct out_hdr h = { (uint32_t)(sizeof h + n), err, unique };
	memcpy(m, &h, sizeof h);
	if (n) memcpy(m + sizeof h, body, n);
	if (write(fd, m, sizeof h + n) < 0 && errno != ENOENT) { /* connection gone */ }
	free(m);
}

int main(int argc, char **argv)
{
	if (argc < 2) { fprintf(stderr, "usage: fusemini <dir>\n"); return 2; }
	/* FUSE_FS=m: no node before the first load; opening a 10:229 node autoloads fuse.ko */
	mknod("/dev/fuse", S_IFCHR | 0666, (10 << 8) | 229);
	int fd = open("/dev/fuse", O_RDWR);
	if (fd < 0) { perror("open /dev/fuse"); return 1; }
	char opt[128];
	snprintf(opt, sizeof opt, "fd=%d,rootmode=40000,user_id=%d,group_id=%d", fd, getuid(), getgid());
	if (mount("fusemini", argv[1], "fuse.mini", 0, opt)) { perror("mount"); return 1; }
	uint8_t *buf = malloc(BUFSZ);
	for (;;) {
		ssize_t n = read(fd, buf, BUFSZ);
		if (n < 0) { if (errno == EINTR || errno == EAGAIN) { usleep(1000); continue; } break; }
		if (n < (ssize_t)sizeof(struct in_hdr)) continue;
		struct in_hdr *h = (struct in_hdr *)buf;
		uint8_t *a = buf + sizeof *h;
		uint8_t out[256];
		memset(out, 0, sizeof out);
		switch (h->opcode) {
		case 26: /* INIT */
			put32(out, 0, 7); put32(out, 4, 31); put32(out, 8, 131072); put32(out, 12, 0);
			put32(out, 20, 131072); put32(out, 24, 1);
			reply(fd, h->unique, 0, out, 64); break;
		case 1: /* LOOKUP */
			if (h->nodeid == 1 && !strcmp((char *)a, "hello")) {
				put64(out, 0, 2); put64(out, 16, 1); put64(out, 24, 1);
				attr(out + 40, 2, S_IFREG | 0444, sizeof BODY - 1);
				reply(fd, h->unique, 0, out, 128);
			} else reply(fd, h->unique, -ENOENT, NULL, 0);
			break;
		case 3: /* GETATTR */
			put64(out, 0, 1);
			if (h->nodeid == 1) attr(out + 16, 1, S_IFDIR | 0555, 0); else attr(out + 16, 2, S_IFREG | 0444, sizeof BODY - 1);
			reply(fd, h->unique, 0, out, 104); break;
		case 14: case 27: /* OPEN, OPENDIR */
			put64(out, 0, h->nodeid); reply(fd, h->unique, 0, out, 16); break;
		case 15: { /* READ */
			uint64_t off; uint32_t sz;
			memcpy(&off, a + 8, 8); memcpy(&sz, a + 16, 4);
			size_t len = sizeof BODY - 1;
			if (off >= len) reply(fd, h->unique, 0, NULL, 0);
			else { size_t r = len - off < sz ? len - off : sz; reply(fd, h->unique, 0, body + off, r); }
			break; }
		case 28: case 44: { /* READDIR (READDIRPLUS is refused below) */
			uint64_t off; memcpy(&off, a + 8, 8);
			uint8_t d[64]; memset(d, 0, sizeof d);
			if (off >= 1) { reply(fd, h->unique, 0, NULL, 0); break; }
			put64(d, 0, 2); put64(d, 8, 1); put32(d, 16, 5); put32(d, 20, 8); memcpy(d + 24, "hello", 5);
			reply(fd, h->unique, 0, d, 32); break; }
		case 17: /* STATFS */
			put32(out, 8, 4096); put32(out, 52, 255); put32(out, 56, 4096);
			reply(fd, h->unique, 0, out, 80); break;
		case 18: case 29: case 25: /* RELEASE RELEASEDIR FLUSH */
			reply(fd, h->unique, 0, NULL, 0); break;
		case 2: case 42: case 36: break; /* FORGET BATCH_FORGET INTERRUPT: no reply */
		case 38: /* DESTROY */
			reply(fd, h->unique, 0, NULL, 0); close(fd); return 0;
		default:
			reply(fd, h->unique, -ENOSYS, NULL, 0);
		}
	}
	return 0;
}
