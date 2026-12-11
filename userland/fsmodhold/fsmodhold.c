/* fsmodhold umountl <dir>: lazy umount (MNT_DETACH), then exit.
 * fsmodhold fd|mmap <file>: hold a file open (fd) or mapped (mmap, descriptor closed) until killed.
 * Prints "READY" once held. Used by fsmodtest (lane xfsmod) to pin a file-system module. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

int main(int argc, char **argv)
{
	if (argc < 3) { fprintf(stderr, "usage: fsmodhold fd|mmap <file>\n"); return 2; }
	if (!strcmp(argv[1], "umountl")) { if (umount2(argv[2], MNT_DETACH)) { perror("umount2"); return 1; } return 0; }
	int fd = open(argv[2], O_RDONLY);
	if (fd < 0) { perror("open"); return 1; }
	if (!strcmp(argv[1], "mmap")) {
		struct stat st;
		if (fstat(fd, &st) || st.st_size <= 0) { perror("fstat"); return 1; }
		volatile char *p = mmap(NULL, st.st_size < 65536 ? st.st_size : 65536, PROT_READ, MAP_SHARED, fd, 0);
		if (p == MAP_FAILED) { perror("mmap"); return 1; }
		char c = p[0]; (void)c;
		close(fd);
	}
	printf("READY\n"); fflush(stdout);
	for (;;) pause();
}
