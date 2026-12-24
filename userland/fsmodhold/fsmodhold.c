/* fsmodhold fd|mmap <file>: hold a file open (fd) or mapped (mmap, descriptor closed) until killed.
 * Prints "READY" once held; on SIGUSR1 it touches the file again (fd: pread 64 bytes at 1 MiB; mmap: read a
 * page it has not touched yet) and prints "READ n=<n> errno=<e>" / "TOUCH ok" / "SIGBUS".
 * fsmodhold fdclose <file>: like fd, but SIGUSR1 close(2)s the descriptor (printing "CLOSED", then "REAPED" once delete_module(xfs) succeeds within 2 s, else "NOT_REAPED") and the process stays alive.
 * fsmodhold umountl <dir>: lazy umount (MNT_DETACH), then exit.
 * fsmodhold wait <file>: until the holder whose output goes to <file> has said something (READY or an error), 60 s at most:
 * a disk that stalls keeps the holder from starting for longer than any fixed sleep.
 * fsmodhold free <device>: until no file system is mounted on the device any more, 120 s at most: after the last holder of a lazily
 * detached volume the unmount still writes, for as long as the disk needs. Asked with an O_EXCL open, which is EBUSY until then.
 * Used by fsmodtest (lane xfsmod): a file system module must survive an unmount under live holders. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t got;
static void on_usr1(int s) { (void)s; got = 1; }
static void on_bus(int s) { (void)s; static const char m[] = "SIGBUS\n"; write(1, m, sizeof m - 1); _exit(0); }

int main(int argc, char **argv)
{
	if (argc < 3) { fprintf(stderr, "usage: fsmodhold fd|mmap|fdclose|umountl|wait|free <file|dir|device>\n"); return 2; }
	if (!strcmp(argv[1], "umountl")) { if (umount2(argv[2], MNT_DETACH)) { perror("umount2"); return 1; } return 0; }
	if (!strcmp(argv[1], "wait")) {
		struct stat st;
		for (int i = 0; i < 1200; i++) { if (!stat(argv[2], &st) && st.st_size) return 0; usleep(50000); }
		fprintf(stderr, "fsmodhold wait: nothing in %s after 60 s\n", argv[2]);
		return 1;
	}
	if (!strcmp(argv[1], "free")) {
		struct timespec a, b;
		clock_gettime(CLOCK_MONOTONIC, &a);
		for (;;) {
			int fd = open(argv[2], O_RDONLY | O_EXCL | O_CLOEXEC), e = errno;
			clock_gettime(CLOCK_MONOTONIC, &b);
			long ms = (b.tv_sec - a.tv_sec) * 1000 + (b.tv_nsec - a.tv_nsec) / 1000000;
			if (fd >= 0) { printf("FREE after %ld ms\n", ms); return 0; }
			if (e != EBUSY) { printf("NOT FREE: open: %s\n", strerror(e)); return 1; }
			if (ms >= 120000) { printf("NOT FREE: %s still in use after %ld ms (the limit)\n", argv[2], ms); return 1; }
			usleep(50000);
		}
	}
	int map = !strcmp(argv[1], "mmap"), fdclose = !strcmp(argv[1], "fdclose");
	int fd = open(argv[2], O_RDONLY);
	if (fd < 0) { perror("open"); return 1; }
	volatile char *p = NULL;
	if (map) {
		struct stat st;
		if (fstat(fd, &st) || st.st_size < 65536) { perror("fstat"); return 1; }
		p = mmap(NULL, 65536, PROT_READ, MAP_SHARED, fd, 0);
		if (p == MAP_FAILED) { perror("mmap"); return 1; }
		char c = p[0]; (void)c;
		close(fd);
	}
	signal(SIGUSR1, on_usr1); signal(SIGBUS, on_bus);
	printf("READY\n"); fflush(stdout);
	for (;;) {
		pause();
		if (!got) continue;
		got = 0;
		if (fdclose) {
			int r = close(fd); printf("CLOSED rc=%d\n", r);
			/* No exec, mmap or exit in between: this process itself retries delete_module(xfs) for 2 s. With the release hook the
			 * reaper tears the detached mount down at once and the module goes; without it nothing reaps it (EBUSY forever). */
			int reaped = 0;
			for (int i = 0; i < 40 && !reaped; i++) {
				if (syscall(SYS_delete_module, "xfs", 0) == 0 || errno == ENOENT) reaped = 1; else usleep(50000);
			}
			printf(reaped ? "REAPED\n" : "NOT_REAPED\n");
		}
		else if (map) { char c = p[32768]; (void)c; printf("TOUCH ok\n"); }
		else { char b[64]; ssize_t n = pread(fd, b, sizeof b, 1 << 20); printf("READ n=%zd errno=%d\n", n, n < 0 ? errno : 0); }
		fflush(stdout);
	}
}
