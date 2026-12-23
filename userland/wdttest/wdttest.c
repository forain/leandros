/* wdttest: /dev/watchdog uapi (lane piwdt), in the style of Linux's
 * tools/testing/selftests/watchdog/watchdog-test.c.
 *
 *   wdttest            the uapi checks (open/EBUSY, GETSUPPORT, SETTIMEOUT range, GETTIMEOUT,
 *                      GETTIMELEFT, KEEPALIVE, write ping, magic close, dup/close ordering).
 *                      Returns 0 iff every check passed. The machine must survive it.
 *   wdttest feed       open, timeout 3 s, feed every second for 9 s, magic close: still alive.
 *   wdttest starve     open, timeout 2 s, never feed: softdog must reset the machine (never returns).
 *   wdttest wdtd-ok    /bin/wdtd -f with a working alive file ([PATH]) for 12 s (timeout 6 s): no reset, SIGTERM stops it.
 *   wdttest wdtd-fail  /bin/wdtd -f whose alive file cannot be written (a stalled / failing fs):
 *                      no ping is sent, the softdog resets the machine (never returns).
 *   wdttest unclean    open, timeout 2 s, close WITHOUT the magic char: the dog keeps running and
 *                      resets the machine (never returns).
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>

#define WDIOC_GETSUPPORT   0x80285700u
#define WDIOC_GETSTATUS    0x80045701u
#define WDIOC_GETBOOTSTATUS 0x80045702u
#define WDIOC_SETOPTIONS   0x80045704u
#define WDIOC_KEEPALIVE    0x80045705u
#define WDIOC_SETTIMEOUT   0xC0045706u
#define WDIOC_GETTIMEOUT   0x80045707u
#define WDIOC_GETTIMELEFT  0x8004570Au
#define WDIOF_SETTIMEOUT   0x0080u
#define WDIOF_MAGICCLOSE   0x0100u
#define WDIOF_KEEPALIVEPING 0x8000u
#define WDIOS_DISABLECARD  1
#define WDIOS_ENABLECARD   2

struct wdinfo { uint32_t options, firmware_version; uint8_t identity[32]; };

static int fails;
#define CHECK(c) do { if (!(c)) { printf("wdttest: FAIL %s:%d: %s (errno %d)\n", __FILE__, __LINE__, #c, errno); fails++; } } while (0)

/* The boot-time feeder (/bin/wdtd) may still hold the device for a moment. */
static int open_wd(void)
{
    for (int i = 0; i < 100; i++) {
        int fd = open("/dev/watchdog", O_WRONLY);
        if (fd >= 0) return fd;
        if (errno != EBUSY) return -1;
        usleep(100 * 1000);
    }
    return -1;
}

static int ioc(int fd, unsigned long req, void *arg) { return ioctl(fd, req, arg); }

static int magic_close(int fd) { if (write(fd, "V", 1) != 1) return -1; return close(fd); }

static void uapi(void)
{
    struct stat st;
    int fd, fd2, v, r;
    struct wdinfo info;

    CHECK(stat("/dev/watchdog", &st) == 0);
    CHECK(S_ISCHR(st.st_mode));
    CHECK(major(st.st_rdev) == 10 && minor(st.st_rdev) == 130);

    fd = open_wd();
    CHECK(fd >= 0);
    if (fd < 0) return;

    /* One opener at a time. */
    fd2 = open("/dev/watchdog", O_WRONLY);
    CHECK(fd2 < 0 && errno == EBUSY);
    if (fd2 >= 0) close(fd2);

    memset(&info, 0, sizeof info);
    CHECK(ioc(fd, WDIOC_GETSUPPORT, &info) == 0);
    CHECK((info.options & WDIOF_SETTIMEOUT) && (info.options & WDIOF_MAGICCLOSE) && (info.options & WDIOF_KEEPALIVEPING));
    CHECK(info.identity[0] != 0);
    printf("wdttest: identity \"%.32s\" options %#x\n", (char *)info.identity, info.options);

    v = -1; CHECK(ioc(fd, WDIOC_GETSTATUS, &v) == 0 && v == 0);
    v = -1; CHECK(ioc(fd, WDIOC_GETBOOTSTATUS, &v) == 0 && v == 0);

    /* SETTIMEOUT range and echo, as Linux. */
    v = 0;     r = ioc(fd, WDIOC_SETTIMEOUT, &v); CHECK(r == -1 && errno == EINVAL);
    v = -3;    r = ioc(fd, WDIOC_SETTIMEOUT, &v); CHECK(r == -1 && errno == EINVAL);
    v = 100000; r = ioc(fd, WDIOC_SETTIMEOUT, &v); CHECK(r == -1 && errno == EINVAL);
    v = 30;    CHECK(ioc(fd, WDIOC_SETTIMEOUT, &v) == 0 && v == 30);
    v = 0;     CHECK(ioc(fd, WDIOC_GETTIMEOUT, &v) == 0 && v == 30);
    v = -1;    CHECK(ioc(fd, WDIOC_GETTIMELEFT, &v) == 0 && v > 0 && v <= 30);

    CHECK(ioc(fd, WDIOC_KEEPALIVE, &v) == 0);
    CHECK(write(fd, "x", 1) == 1);
    CHECK(write(fd, "ping", 4) == 4);
    v = 0; CHECK(ioc(fd, 0x80045799u, &v) == -1 && errno == ENOTTY);
    { char b[4]; CHECK(read(fd, b, sizeof b) == -1 && errno == EINVAL); }

    /* SETOPTIONS: disable then enable. */
    v = WDIOS_DISABLECARD; CHECK(ioc(fd, WDIOC_SETOPTIONS, &v) == 0);
    v = WDIOS_ENABLECARD;  CHECK(ioc(fd, WDIOC_SETOPTIONS, &v) == 0);
    v = 0x40;              r = ioc(fd, WDIOC_SETOPTIONS, &v); CHECK(r == -1 && errno == EINVAL);

    /* dup: the device is released only with the last descriptor. A 'V' then close of the
     * original leaves the dup holding it (EBUSY); closing the dup releases it. */
    {
        int d = dup(fd);
        CHECK(d >= 0);
        CHECK(write(fd, "V", 1) == 1);
        CHECK(close(fd) == 0);
        fd2 = open("/dev/watchdog", O_WRONLY);
        CHECK(fd2 < 0 && errno == EBUSY);
        if (fd2 >= 0) close(fd2);
        CHECK(write(d, "V", 1) == 1);
        CHECK(close(d) == 0);
    }

    /* Magic close with a 1 s timeout: nothing resets the machine afterwards (the kernel feeds again). */
    fd = open("/dev/watchdog", O_WRONLY);
    CHECK(fd >= 0);
    if (fd >= 0) {
        v = 1; CHECK(ioc(fd, WDIOC_SETTIMEOUT, &v) == 0);
        CHECK(magic_close(fd) == 0);
    }
    sleep(4);
    printf("wdttest: still alive 4 s after a magic close with a 1 s timeout\n");

    /* A write without the magic char after one with it cancels it: unclean, but reopen in time and
     * close properly; the timeout is long enough that nothing fires. */
    fd = open("/dev/watchdog", O_WRONLY);
    CHECK(fd >= 0);
    if (fd >= 0) {
        v = 20; CHECK(ioc(fd, WDIOC_SETTIMEOUT, &v) == 0);
        CHECK(write(fd, "V", 1) == 1);
        CHECK(write(fd, "x", 1) == 1);
        CHECK(close(fd) == 0); /* unclean: stays armed, 20 s from this close */
    }
    fd = open("/dev/watchdog", O_WRONLY);
    CHECK(fd >= 0);
    if (fd >= 0) {
        v = -1; CHECK(ioc(fd, WDIOC_GETTIMEOUT, &v) == 0 && v == 20);
        CHECK(magic_close(fd) == 0);
    }
}

static void feed(void)
{
    int fd = open_wd(), v = 3;
    CHECK(fd >= 0);
    if (fd < 0) return;
    CHECK(ioc(fd, WDIOC_SETTIMEOUT, &v) == 0);
    for (int i = 0; i < 9; i++) { CHECK(ioc(fd, WDIOC_KEEPALIVE, &v) == 0); sleep(1); }
    CHECK(magic_close(fd) == 0);
    printf("wdttest: fed a 3 s watchdog for 9 s: alive\n");
}

static void starve(int unclean)
{
    int fd = open_wd(), v = 2;
    if (fd < 0) { printf("wdttest: FAIL open\n"); fails++; return; }
    if (ioc(fd, WDIOC_SETTIMEOUT, &v) != 0) { printf("wdttest: FAIL settimeout\n"); fails++; return; }
    if (unclean) close(fd);
    printf("wdttest: %s: expecting a softdog reset within seconds\n", unclean ? "unclean close" : "not feeding");
    fflush(stdout);
    sleep(60);
    printf("wdttest: FAIL not reset after 60 s\n");
    fails++;
}

#include <signal.h>
#include <sys/wait.h>

static void wdtd_case(int fail, const char *path)
{
    pid_t p = fork();
    if (p == 0) {
        execl("/bin/wdtd", "wdtd", "-f", "-t", "6", "-i", "1", "-c", "2", "-p",
              path, (char *)NULL);
        _exit(127);
    }
    if (!fail) {
        int st;
        sleep(12);
        CHECK(waitpid(p, &st, WNOHANG) == 0); /* still running, not reset */
        kill(p, SIGTERM);
        CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0);
        printf("wdttest: wdtd with a working disk check kept a 6 s watchdog fed for 12 s: alive\n");
        return;
    }
    printf("wdttest: wdtd with a failing storage check: expecting a softdog reset\n");
    fflush(stdout);
    sleep(60);
    printf("wdttest: FAIL not reset after 60 s\n");
    fails++;
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IOLBF, 0);
    if (argc > 1 && !strcmp(argv[1], "feed")) feed();
    else if (argc > 1 && !strcmp(argv[1], "starve")) starve(0);
    else if (argc > 1 && !strcmp(argv[1], "unclean")) starve(1);
    else if (argc > 1 && !strcmp(argv[1], "wdtd-ok")) wdtd_case(0, argc > 2 ? argv[2] : "/var/lib/wdtd/alive-test");
    else if (argc > 1 && !strcmp(argv[1], "wdtd-fail")) wdtd_case(1, "/nonexistent-wdtd-dir/alive");
    else uapi();
    printf("wdttest: %s (%d failure%s)\n", fails ? "FAIL" : "PASS", fails, fails == 1 ? "" : "s");
    return fails ? 1 : 0;
}
