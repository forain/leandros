/* wdtd: the /dev/watchdog feeder (lane piwdt), a tiny busybox-`watchdog` equivalent started and
 * supervised by init.
 *
 * With a hardware watchdog behind /dev/watchdog (the Raspberry Pi 5's PM block, the AMD FCH with
 * `wdt.fch=`) it sets a 60 s timeout and pings every 10 s: a starved userspace stops the pings and
 * the kernel stops feeding the hardware, so the machine resets itself (drivers/src/rpi_misc.rs,
 * drivers/src/fch_wdt.rs). On a softdog (QEMU, kernel/src/softdog.rs)
 * it does nothing unless `wdt.user=1` is on the kernel command line: it closes the device with the
 * magic character and exits. `wdt.user=0` removes the device (the kernel keeps feeding); `wdt.timeout=N`
 * overrides the 60 s. SIGTERM stops the dog with the magic close (clean shutdown). `wdtd.disk=0` disables the storage check (one 4 KiB write+fsync+stat of /var/lib/wdtd/alive every 30 s; a failing or blocked check withholds the ping). Exit 0 = nothing
 * to do (init does not respawn it). */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>

#define WDIOC_GETSUPPORT  0x80285700u
#define WDIOC_KEEPALIVE   0x80045705u
#define WDIOC_SETTIMEOUT  0xC0045706u

static volatile sig_atomic_t stop;
static void on_term(int s) { (void)s; stop = 1; }

static char cmdline[4096];

/* Storage check (Linux watchdog's file / test-directory checks): one small write + fsync + stat
 * per period. A blocked fsync blocks the loop, so no ping is sent and the reset follows; a failure
 * skips the ping too. */
static const char *alive_path = "/var/lib/wdtd/alive";

static int disk_ok(unsigned long counter)
{
    char b[4096];
    struct stat st;
    int fd, ok;
    memset(b, 0, sizeof b);
    snprintf(b, sizeof b, "%lu\n", counter);
    mkdir("/var/lib/wdtd", 0700);
    fd = open(alive_path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) return 0;
    ok = write(fd, b, sizeof b) == (ssize_t)sizeof b && fsync(fd) == 0;
    close(fd);
    return ok && stat(alive_path, &st) == 0 && st.st_size == (off_t)sizeof b;
}

static const char *knob(const char *name)
{
    size_t n = strlen(name);
    for (char *p = cmdline; (p = strstr(p, name)); p++)
        if ((p == cmdline || p[-1] == ' ') && p[n] == '=') return p + n + 1;
    return NULL;
}

int main(int argc, char **argv)
{
    struct { uint32_t options, fw; uint8_t id[32]; } info;
    int fd, v = 60, interval, dperiod = 30, opt, force_arg = 0, disk = 1, fdc = open("/proc/cmdline", O_RDONLY);
    const char *k;
    struct sigaction sa;

    if (fdc >= 0) { ssize_t r = read(fdc, cmdline, sizeof cmdline - 1); if (r > 0) cmdline[r] = 0; close(fdc); }
    if ((k = knob("wdt.user")) && k[0] == '0') return 0;
    if ((k = knob("wdtd.disk")) && k[0] == '0') disk = 0;
    interval = 0;
    /* Test/diagnostic options: -f force (ignore the softdog gate), -t timeout, -i ping interval,
     * -c disk-check period, -p alive file path. */
    while ((opt = getopt(argc, argv, "ft:i:c:p:")) != -1) {
        if (opt == 'f') force_arg = 1;
        else if (opt == 't') v = atoi(optarg);
        else if (opt == 'i') interval = atoi(optarg);
        else if (opt == 'c') dperiod = atoi(optarg);
        else if (opt == 'p') alive_path = optarg;
    }

    fd = open("/dev/watchdog", O_WRONLY);
    if (fd < 0) {
        if (errno == ENODEV || errno == ENOENT || errno == EACCES) return 0;
        perror("wdtd: open /dev/watchdog");
        return 1;
    }
    memset(&info, 0, sizeof info);
    {
        int forced = force_arg || ((k = knob("wdt.user")) && k[0] == '1');
        if (ioctl(fd, WDIOC_GETSUPPORT, &info) != 0 || (!forced && strcmp((char *)info.id, "Software Watchdog") == 0)) {
            /* A softdog (QEMU): not wanted unless forced. Magic close stops it; exit 0 = init does not respawn. */
            if (write(fd, "V", 1) == 1) close(fd);
            return 0;
        }
    }
    if (!force_arg && (k = knob("wdt.timeout")) && atoi(k) > 0) v = atoi(k);
    if (ioctl(fd, WDIOC_SETTIMEOUT, &v) != 0) perror("wdtd: SETTIMEOUT");
    if (interval <= 0) interval = v >= 60 ? 10 : (v / 6 > 0 ? v / 6 : 1);
    if (dperiod < interval) dperiod = interval;

    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_term;
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    printf("wdtd: feeding %.32s every %d s (timeout %d s)\n", (char *)info.id, interval, v);
    fflush(stdout);
    {
        unsigned long n = 0, since = dperiod; /* first cycle checks at once */
        int bad = 0;
        while (!stop) {
            int ok = 1;
            if (disk && since >= (unsigned long)dperiod) {
                since = 0;
                ok = disk_ok(++n);
                if (!ok && !bad) { printf("wdtd: storage check failed (%s): not pinging\n", alive_path); fflush(stdout); }
                bad = !ok;
            } else if (disk && bad) ok = 0;
            if (ok) ioctl(fd, WDIOC_KEEPALIVE, &v);
            sleep(interval); /* a signal interrupts the sleep */
            since += interval;
        }
    }
    if (write(fd, "V", 1) == 1) close(fd);
    return 0;
}
