/* wdtd: the /dev/watchdog feeder (lane piwdt), a tiny busybox-`watchdog` equivalent started and
 * supervised by init.
 *
 * On the Raspberry Pi 5 (the PM hardware watchdog behind /dev/watchdog) it sets a 60 s timeout and
 * pings every 10 s: a starved userspace stops the pings and the kernel stops feeding the hardware,
 * so the board resets itself (kernel/src/softdog.rs, drivers/src/rpi_misc.rs). On a softdog (QEMU)
 * it does nothing unless `wdt.user=1` is on the kernel command line: it closes the device with the
 * magic character and exits. `wdt.user=0` removes the device (the kernel keeps feeding); `wdt.timeout=N`
 * overrides the 60 s. SIGTERM stops the dog with the magic close (clean shutdown). Exit 0 = nothing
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
#include <unistd.h>

#define WDIOC_GETSUPPORT  0x80285700u
#define WDIOC_KEEPALIVE   0x80045705u
#define WDIOC_SETTIMEOUT  0xC0045706u

static volatile sig_atomic_t stop;
static void on_term(int s) { (void)s; stop = 1; }

static char cmdline[4096];

static const char *knob(const char *name)
{
    size_t n = strlen(name);
    for (char *p = cmdline; (p = strstr(p, name)); p++)
        if ((p == cmdline || p[-1] == ' ') && p[n] == '=') return p + n + 1;
    return NULL;
}

int main(void)
{
    struct { uint32_t options, fw; uint8_t id[32]; } info;
    int fd, v = 60, interval, fdc = open("/proc/cmdline", O_RDONLY);
    const char *k;
    struct sigaction sa;

    if (fdc >= 0) { ssize_t r = read(fdc, cmdline, sizeof cmdline - 1); if (r > 0) cmdline[r] = 0; close(fdc); }
    if ((k = knob("wdt.user")) && k[0] == '0') return 0;

    fd = open("/dev/watchdog", O_WRONLY);
    if (fd < 0) {
        if (errno == ENODEV || errno == ENOENT || errno == EACCES) return 0;
        perror("wdtd: open /dev/watchdog");
        return 1;
    }
    memset(&info, 0, sizeof info);
    {
        int forced = (k = knob("wdt.user")) && k[0] == '1';
        if (ioctl(fd, WDIOC_GETSUPPORT, &info) != 0 || (!forced && strncmp((char *)info.id, "BCM2712", 7) != 0)) {
            /* A softdog (QEMU): not wanted unless forced. Magic close stops it; exit 0 = init does not respawn. */
            if (write(fd, "V", 1) == 1) close(fd);
            return 0;
        }
    }
    if ((k = knob("wdt.timeout")) && atoi(k) > 0) v = atoi(k);
    if (ioctl(fd, WDIOC_SETTIMEOUT, &v) != 0) perror("wdtd: SETTIMEOUT");
    interval = v >= 60 ? 10 : (v / 6 > 0 ? v / 6 : 1);

    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_term;
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    printf("wdtd: feeding %.32s every %d s (timeout %d s)\n", (char *)info.id, interval, v);
    fflush(stdout);
    while (!stop) {
        ioctl(fd, WDIOC_KEEPALIVE, &v);
        sleep(interval); /* a signal interrupts the sleep */
    }
    if (write(fd, "V", 1) == 1) close(fd);
    return 0;
}
