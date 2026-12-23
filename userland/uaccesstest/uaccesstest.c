/*
 * uaccesstest — the kernel copies into (and out of) user pages the program
 * has never touched. A demand-zero .bss/anonymous page is a valid buffer:
 * read(2) must fault it in, not answer EFAULT (lane ttyefault: the console
 * read path returned -14 for `static char b[4096]; read(0, b, 4096)`).
 *
 * Every case uses its own page-aligned static buffer that nothing touches
 * before the syscall under test.
 *
 *   console_read   write a CPR query (ESC[6n) to the console, read the
 *                  kernel's reply from fd 0 (skipped when fd 0/1 is not a tty)
 *   pipe_read      read(2) from a pipe
 *   pipe_readv     readv(2) from a pipe, two iovecs on untouched pages
 *   pipe_write     write(2) FROM an untouched page (must read zeros)
 *   file_read      read(2) from a regular file in /tmp
 *   sock_read      read(2) from an AF_UNIX socketpair
 *   pty_read       read(2) from a pty slave
 *   anon_read      read(2) into a fresh MAP_ANONYMOUS page
 *   copy_edge      memfd pread/pwrite at every alignment/length, buffer ending at an unmapped page
 *   gfx_arg        graphics ioctls without their argument, or with one that is not mapped: EFAULT
 *                  (skipped without a graphics device)
 *
 * Builds for the host too: cc uaccesstest.c
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <sys/ioctl.h>
#include <sys/utsname.h>
#include <sys/syscall.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <unistd.h>

#define PG 4096
#define BUF(n) static char n[2 * PG] __attribute__((aligned(PG)))
BUF(b_console); BUF(b_pipe); BUF(b_readv1); BUF(b_readv2); BUF(b_write);
BUF(b_file); BUF(b_sock); BUF(b_pty);
/* .data twins: file-backed private pages of the exec image, absent until the
 * first touch — the shape that made the console read answer EFAULT. */
#define DBUF(n) static char n[2 * PG] __attribute__((aligned(PG))) = { 1 }
DBUF(d_console); DBUF(d_pipe); DBUF(d_file); DBUF(d_sock);

static int fails;
static void result(const char *name, int ok, const char *why) {
    printf("%s: %s%s%s\n", name, ok ? "PASS" : "FAIL", why ? " - " : "", why ? why : "");
    if (!ok) fails++;
}
static void check_n(const char *name, ssize_t r, ssize_t want, const char *got, const char *exp) {
    char why[96];
    if (r < 0) { snprintf(why, sizeof why, "returned -1 errno %d (%s)", errno, strerror(errno)); result(name, 0, why); return; }
    if (r != want) { snprintf(why, sizeof why, "returned %zd, want %zd", r, want); result(name, 0, why); return; }
    if (exp && memcmp(got, exp, want) != 0) { result(name, 0, "wrong bytes"); return; }
    result(name, 1, NULL);
}

static void console_read(const char *name, char *b) {
    if (!isatty(0) || !isatty(1)) { printf("%s: SKIP - stdio is not a tty\n", name); return; }
    if (write(1, "\x1b[6n", 4) != 4) { result(name, 0, "CPR write failed"); return; }
    ssize_t r = read(0, b, PG);
    char why[96];
    if (r < 0) { snprintf(why, sizeof why, "returned -1 errno %d (%s)", errno, strerror(errno)); result(name, 0, why); return; }
    result(name, r >= 6 && b[0] == 0x1b && b[r - 1] == 'R', r >= 6 ? NULL : "short reply");
}

static void pipe_cases(void) {
    int p[2];
    if (pipe(p) < 0) { result("pipe_read", 0, "pipe"); return; }
    write(p[1], "hello", 5);
    check_n("pipe_read", read(p[0], b_pipe, PG), 5, b_pipe, "hello");

    write(p[1], "abcdefgh", 8);
    struct iovec iov[2] = { { b_readv1, 3 }, { b_readv2, PG } };
    ssize_t r = readv(p[0], iov, 2);
    if (r == 8 && (memcmp(b_readv1, "abc", 3) != 0 || memcmp(b_readv2, "defgh", 5) != 0)) r = -2;
    if (r == -2) result("pipe_readv", 0, "wrong bytes"); else check_n("pipe_readv", r, 8, NULL, NULL);

    write(p[1], "datapipe", 8);
    check_n("pipe_read_data", read(p[0], d_pipe, PG), 8, d_pipe, "datapipe");

    r = write(p[1], b_write, PG);
    static char back[PG];
    if (r == PG) {
        ssize_t got = 0;
        while (got < PG) { ssize_t k = read(p[0], back + got, PG - got); if (k <= 0) break; got += k; }
        static const char zero[PG];
        check_n("pipe_write", got, PG, back, zero);
    } else check_n("pipe_write", r, PG, NULL, NULL);
    close(p[0]); close(p[1]);
}

static void file_read(void) {
    const char *path = "/tmp/uaccesstest.dat";
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) { result("file_read", 0, "open"); return; }
    write(fd, "filedata", 8);
    lseek(fd, 0, SEEK_SET);
    check_n("file_read", read(fd, b_file, PG), 8, b_file, "filedata");
    lseek(fd, 0, SEEK_SET);
    check_n("file_read_data", read(fd, d_file, PG), 8, d_file, "filedata");
    close(fd); unlink(path);
}

static void sock_read(void) {
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) < 0) { result("sock_read", 0, "socketpair"); return; }
    write(sv[1], "sockdata", 8);
    check_n("sock_read", read(sv[0], b_sock, PG), 8, b_sock, "sockdata");
    write(sv[1], "sockdat2", 8);
    check_n("sock_read_data", read(sv[0], d_sock, PG), 8, d_sock, "sockdat2");
    close(sv[0]); close(sv[1]);
}

static void pty_read(void) {
    int m = posix_openpt(O_RDWR | O_NOCTTY);
    if (m < 0 || grantpt(m) < 0 || unlockpt(m) < 0) { printf("pty_read: SKIP - no ptmx\n"); return; }
    int s = open(ptsname(m), O_RDWR | O_NOCTTY);
    if (s < 0) { result("pty_read", 0, "open slave"); close(m); return; }
    write(m, "ptyline\n", 8);
    ssize_t r = read(s, b_pty, PG);
    check_n("pty_read", r, 8, b_pty, "ptyline\n");
    close(s); close(m);
}

static void anon_read(void) {
    char *a = mmap(NULL, 2 * PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (a == MAP_FAILED) { result("anon_read", 0, "mmap"); return; }
    int p[2];
    pipe(p);
    write(p[1], "anon", 4);
    check_n("anon_read", read(p[0], a + PG - 2, PG), 4, a + PG - 2, "anon");
    close(p[0]); close(p[1]); munmap(a, 2 * PG);
}

/* copy_edge: kernel<->user copies at every alignment and length with the user
 * buffer ending at an unmapped page. pread/pwrite on a memfd must report
 * exactly the bytes up to the boundary (EFAULT when none), move the right
 * bytes, and leave the bytes past the count untouched. */
static unsigned char pat[512];
static int ce_bad;
static char ce_why[400];
static void ce_fail(const char *what, int off, int len, int inside, long r) {
    size_t n = strlen(ce_why);
    if (ce_bad++ < 6 && n < sizeof ce_why - 80)
        snprintf(ce_why + n, sizeof ce_why - n, "%s[o%d l%d i%d r%ld e%d] ", what, off, len, inside, r, errno);
}
static void copy_edge(void) {
    for (int i = 0; i < (int)sizeof pat; i++) pat[i] = (unsigned char)(i * 7 + 3);
    unsigned char *a = mmap(NULL, 3 * PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (a == MAP_FAILED) { result("copy_edge", 0, "mmap"); return; }
    memset(a, 0, 3 * PG);
    if (mprotect(a + 2 * PG, PG, PROT_NONE) < 0) { result("copy_edge", 0, "mprotect"); return; }
    unsigned char *edge = a + 2 * PG;   /* first unmapped byte */
    int fd = memfd_create("copyedge", 0);
    if (fd < 0) { result("copy_edge", 0, "memfd_create"); return; }
    unsigned char tmp[512];
    /* 1: fully mapped, every start alignment 0..15 x length 0..300; guards intact. */
    for (int off = 0; off < 16; off++) for (int len = 0; len <= 300; len++) {
        unsigned char *d = a + PG + off + 5;
        memset(a + PG, 0xA5, 400);
        if (len && pwrite(fd, pat, len, 0) != len) { ce_fail("seed", off, len, len, -1); continue; }
        ssize_t r = len ? pread(fd, d, len, 0) : 0;
        if (r != len) { ce_fail("rd", off, len, len, r); continue; }
        if (memcmp(d, pat, len) || d[-1] != 0xA5 || d[len] != 0xA5) ce_fail("rdbytes", off, len, len, r);
        memcpy(d, pat, len);
        r = len ? pwrite(fd, d, len, 0) : 0;
        if (r != len) { ce_fail("wr", off, len, len, r); continue; }
        if (len && (pread(fd, tmp, len, 0) != len || memcmp(tmp, pat, len))) ce_fail("wrbytes", off, len, len, r);
    }
    /* 2: buffer crosses into the unmapped page after `inside` bytes. */
    for (int len = 1; len <= 300; len++) for (int inside = 0; inside < len; inside++) {
        unsigned char *d = edge - inside;
        ssize_t r;
        if (inside) memset(d, 0xA5, inside);
        if (pwrite(fd, pat, len, 0) != len) { ce_fail("seed2", 0, len, inside, -1); continue; }
        errno = 0;
        r = pread(fd, d, len, 0);
        if (inside == 0) { if (r != -1 || errno != EFAULT) ce_fail("rd0", 0, len, inside, r); }
        else if (r == -1 && errno == EFAULT) { /* read(2) pre-checks the whole buffer (user_buf_writable) */ }
        else if (r != inside) ce_fail("rdshort", 0, len, inside, r);
        else if (memcmp(d, pat, inside)) ce_fail("rdbytes2", 0, len, inside, r);
        if (inside) memcpy(d, pat, inside);
        errno = 0;
        r = pwrite(fd, d, len, 0);
        if (inside == 0) { if (r != -1 || errno != EFAULT) ce_fail("wr0", 0, len, inside, r); }
        else if (r == -1 && errno == EFAULT) { /* syscall entry rejects a partly unmapped buffer as a whole */ }
        else if (r != inside) ce_fail("wrshort", 0, len, inside, r);
        else if (r == inside) {
            ssize_t g = pread(fd, tmp, inside, 0);
            if (g != inside || memcmp(tmp, pat, inside)) ce_fail("wrbytes2", 0, len, inside, g);
        }
    }
    /* 3: a kernel->user copy of a fixed-size struct that faults at every offset inside the
     * fast 64-byte blocks / 16-byte / byte tails: EFAULT, no crash, prefix intact semantics. */
    for (int inside = 0; inside < (int)sizeof(struct utsname); inside++) {
        errno = 0;
        long r = uname((struct utsname *)(edge - inside));
        if (r != -1 || errno != EFAULT) ce_fail("uname", 0, 0, inside, r);
    }
    for (int len = 1; len <= 200; len++) {
        char *q = (char *)(edge - len);
        long r = syscall(SYS_getcwd, q, (size_t)len + 64);
        if (r < 0 && errno != EFAULT) ce_fail("getcwd", 0, len, 0, r);
    }
    result("copy_edge", ce_bad == 0, ce_bad ? ce_why : NULL);
    close(fd); munmap(a, 3 * PG);
}

/* gfx_arg: a graphics ioctl that takes a struct answers EFAULT when there is none to read. The
 * 0x10xx commands are LeandrOS's own, Linux does not know them. */
static void gfx_arg(void) {
    static const unsigned long cmds[] = {
        0xc0406400, 0xc010640c, 0xc04064a0, 0xc06864a1, 0xc01864b0, 0xc02064b2, 0xc01064b3, 0xc06864b8,
        0x1001, 0x1002, 0x1003, 0x1004, 0x1005, 0x1006, 0x1008, 0x1009, 0x100A,
    };
    int fd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    if (fd < 0) fd = open("/dev/dri/card1", O_RDWR | O_CLOEXEC);
    if (fd < 0) { printf("gfx_arg: SKIP - no graphics device\n"); return; }
    char *gone = mmap(NULL, PG, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (gone == MAP_FAILED) { result("gfx_arg", 0, "mmap"); close(fd); return; }
    munmap(gone, PG);
    char why[96] = "";
    for (unsigned i = 0; i < sizeof cmds / sizeof cmds[0]; i++) {
        errno = 0;
        int r = ioctl(fd, cmds[i], NULL);
        if (r != -1 || (errno != EFAULT && !(cmds[i] < 0x2000 && errno == ENOTTY)))
            snprintf(why, sizeof why, "0x%lx without an argument: %d errno %d", cmds[i], r, errno);
        r = ioctl(fd, cmds[i], gone);
        if (r != -1) snprintf(why, sizeof why, "0x%lx with an unmapped argument: %d", cmds[i], r);
    }
    result("gfx_arg", !why[0], why[0] ? why : NULL);
    close(fd);
}

int main(int argc, char **argv) {
    int only_console = argc > 1 && strcmp(argv[1], "console") == 0;
    console_read("console_read", b_console);
    console_read("console_read_data", d_console);
    if (!only_console) { pipe_cases(); file_read(); sock_read(); pty_read(); anon_read(); copy_edge(); gfx_arg(); }
    printf("uaccesstest: %s (%d failed)\n", fails ? "FAIL" : "PASS", fails);
    return fails ? 1 : 0;
}
