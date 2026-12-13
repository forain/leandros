/* elfbsstest: the ELF loader must give zeros for the part of the last file page of a writable
 * PT_LOAD that lies past p_filesz (.bss start), and for every later .bss page, even when the
 * file carries non-zero bytes there (design: orch/designs/elfbss.md, R1).
 *
 * The test copies its own executable, overwrites the file bytes from the end of the writable
 * segment's file data up to the next page boundary with 0xA5, and executes the copy with --check
 * from every directory (f2fs /root, tmpfs /tmp), cold, hot (file read first so its pages are
 * cached) and twice in a row (second exec from cached frames). The child scans its whole .bss
 * for a run of 0xA5 bytes, checks a 3-page array is zero, forks a grandchild that dirties only
 * the first .bss page, then re-checks in the parent (COW of one page must not resurrect file bytes).
 * Usage: elfbsstest [dir ...]   (default: /tmp /root)
 */
#define _GNU_SOURCE
#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#define PG 4096UL
#define FILL 0xA5

extern char __bss_start[], _end[];
static char zone[3 * PG];
static volatile char dpad[0x123] = {1};

static int scan_fill(const char *tag)
{
    const unsigned char *p = (const unsigned char *)__bss_start;
    size_t n = (size_t)(_end - __bss_start), run = 0;
    for (size_t i = 0; i < n; i++) {
        if (p[i] == FILL) {
            if (++run >= 16) {
                printf("elfbsstest: FAIL %s: file filler 0xA5 visible in .bss at +0x%zx\n", tag, i - 15);
                return 1;
            }
        } else run = 0;
    }
    return 0;
}

static int scan(const char *tag)
{
    if (scan_fill(tag)) return 1;
    for (size_t i = 0; i < sizeof zone; i++) {
        if (zone[i]) { printf("elfbsstest: FAIL %s: zone[%zu]=0x%x\n", tag, i, (unsigned char)zone[i]); return 1; }
    }
    return 0;
}

static int check_child(void)
{
    dpad[0] = 1;
    if (scan("exec")) return 1;
    pid_t c = fork();
    if (c == 0) {
        /* Dirty the first page of .bss region of the zone only. */
        zone[0] = 7;
        _exit(scan_fill("child") ? 1 : 0);
    }
    int st = 0;
    if (c < 0 || waitpid(c, &st, 0) != c || !WIFEXITED(st) || WEXITSTATUS(st)) {
        printf("elfbsstest: FAIL fork child\n");
        return 1;
    }
    return scan("after-fork");
}

/* Copy argv0 to dst with 0xA5 in the file bytes past the writable segment's data. */
static int craft(const char *src, const char *dst)
{
    int in = open(src, O_RDONLY);
    if (in < 0) { printf("elfbsstest: open %s: %s\n", src, strerror(errno)); return -1; }
    struct stat sb; fstat(in, &sb);
    unsigned char *buf = malloc(sb.st_size);
    size_t got = 0;
    while (buf && got < (size_t)sb.st_size) {
        ssize_t n = read(in, buf + got, sb.st_size - got);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) break;
        got += (size_t)n;
    }
    if (!buf || got != (size_t)sb.st_size) { printf("elfbsstest: read self failed\n"); return -1; }
    close(in);
    Elf64_Ehdr *eh = (Elf64_Ehdr *)buf;
    Elf64_Phdr *ph = (Elf64_Phdr *)(buf + eh->e_phoff);
    size_t cut = 0;
    for (int i = 0; i < eh->e_phnum; i++) {
        if (ph[i].p_type == PT_LOAD && (ph[i].p_flags & PF_W) && ph[i].p_memsz > ph[i].p_filesz)
            cut = ph[i].p_offset + ph[i].p_filesz;
    }
    if (!cut || cut % PG == 0) { printf("elfbsstest: SKIP: no mid-page writable segment end (cut=%zu)\n", cut); free(buf); return 1; }
    size_t end = (cut + PG - 1) & ~(PG - 1);
    unsigned char *img = malloc(end > (size_t)sb.st_size ? end : sb.st_size);
    memcpy(img, buf, sb.st_size);
    if (end > (size_t)sb.st_size) memset(img + sb.st_size, FILL, end - sb.st_size);
    memset(img + cut, FILL, end - cut);
    size_t len = end > (size_t)sb.st_size ? end : (size_t)sb.st_size;
    unlink(dst);
    int out = open(dst, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    if (out < 0 || write(out, img, len) != (ssize_t)len) { printf("elfbsstest: write %s: %s\n", dst, strerror(errno)); return -1; }
    fchmod(out, 0755);
    fsync(out);
    close(out);
    free(buf); free(img);
    return 0;
}

static int run(const char *path, const char *tag)
{
    pid_t c = fork();
    if (c == 0) { execl(path, path, "--check", (char *)0); _exit(127); }
    int st = 0;
    if (c < 0 || waitpid(c, &st, 0) != c) return 1;
    if (!WIFEXITED(st) || WEXITSTATUS(st)) {
        printf("elfbsstest: FAIL %s: child status 0x%x\n", tag, st);
        return 1;
    }
    return 0;
}

int main(int argc, char **argv)
{
    if (argc > 1 && !strcmp(argv[1], "--check")) return check_child();
    const char *def[] = {"/tmp", "/root"};
    const char **dirs = def; int nd = 2;
    if (argc > 1) { dirs = (const char **)(argv + 1); nd = argc - 1; }
    int fails = 0, skips = 0;
    for (int d = 0; d < nd; d++) {
        char dst[256], tag[300];
        snprintf(dst, sizeof dst, "%s/elfbsstest.%d", dirs[d], (int)getpid());
        int r = craft("/proc/self/exe", dst);
        if (r) { unlink(dst); if (r > 0) skips++; else fails++; continue; }
        snprintf(tag, sizeof tag, "%s cold", dirs[d]);
        fails += run(dst, tag);
        /* Hot: read the whole file so its pages sit in the page cache. */
        int fd = open(dst, O_RDONLY);
        if (fd >= 0) { char b[8192]; while (read(fd, b, sizeof b) > 0) {} close(fd); }
        snprintf(tag, sizeof tag, "%s hot", dirs[d]);
        fails += run(dst, tag);
        snprintf(tag, sizeof tag, "%s again", dirs[d]);
        fails += run(dst, tag);
        unlink(dst);
        printf("elfbsstest: %s done\n", dirs[d]);
    }
    if (fails) { printf("elfbsstest: %d FAILED\n", fails); return 1; }
    if (skips) { printf("elfbsstest: SKIP (%d): no mid-page writable segment end, nothing tested\n", skips); return 0; }
    printf("elfbsstest: PASS\n");
    return 0;
}
