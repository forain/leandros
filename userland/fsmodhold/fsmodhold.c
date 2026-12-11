/* fsmodhold fd|mmap <file>: hold a file open (fd) or mapped (mmap, descriptor closed) until killed.
 * Prints "READY" once held; on SIGUSR1 it touches the file again (fd: pread 64 bytes at 1 MiB; mmap: read a
 * page it has not touched yet) and prints "READ n=<n> errno=<e>" / "TOUCH ok" / "SIGBUS".
 * fsmodhold umountl <dir>: lazy umount (MNT_DETACH), then exit.
 * Used by fsmodtest (lane xfsmod): a file system module must survive an unmount under live holders. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

static volatile sig_atomic_t got;
static void on_usr1(int s) { (void)s; got = 1; }
static void on_bus(int s) { (void)s; static const char m[] = "SIGBUS\n"; write(1, m, sizeof m - 1); _exit(0); }

int main(int argc, char **argv)
{
	if (argc < 3) { fprintf(stderr, "usage: fsmodhold fd|mmap|umountl <file|dir>\n"); return 2; }
	if (!strcmp(argv[1], "umountl")) { if (umount2(argv[2], MNT_DETACH)) { perror("umount2"); return 1; } return 0; }
	int map = !strcmp(argv[1], "mmap");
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
		if (map) { char c = p[32768]; (void)c; printf("TOUCH ok\n"); }
		else { char b[64]; ssize_t n = pread(fd, b, sizeof b, 1 << 20); printf("READ n=%zd errno=%d\n", n, n < 0 ? errno : 0); }
		fflush(stdout);
	}
}
