/* wdtd: the /dev/watchdog feeder (lane piwdt), a tiny busybox-`watchdog` equivalent started and
 * supervised by init.
 *
 * With a hardware watchdog behind /dev/watchdog (the Raspberry Pi 5's PM block, the AMD FCH with
 * `wdt.fch=`) it sets a 60 s timeout and pings every 10 s: a starved userspace stops the pings and
 * the kernel stops feeding the hardware, so the machine resets itself (drivers/src/rpi_misc.rs,
 * drivers/src/fch_wdt.rs). On a softdog (QEMU, kernel/src/softdog.rs)
 * it does nothing unless `wdt.user=1` is on the kernel command line: it closes the device with the
 * magic character and exits. `wdt.user=0` removes the device (the kernel keeps feeding); `wdt.timeout=N`
 * overrides the 60 s. SIGTERM stops the dog with the magic close (clean shutdown). `wdtd.disk=0` disables the storage check (one 4 KiB write+fsync+stat of /var/lib/wdtd/alive every 30 s; an I/O error or a blocked check withholds the ping, a full or read-only disk that still answers does not, nor do up to 10 minutes without memory or free file descriptors). Exit 0 = nothing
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
#include <time.h>
#include <unistd.h>

#define WDIOC_GETSUPPORT  0x80285700u
#define WDIOC_KEEPALIVE   0x80045705u
#define WDIOC_SETTIMEOUT  0xC0045706u

static volatile sig_atomic_t stop;
static void on_term(int s) { (void)s; stop = 1; }

static char cmdline[4096];

/* Storage check (Linux watchdog's file / test-directory checks): one small write + fsync + stat
 * per period. A blocked fsync blocks the loop, so no ping is sent and the reset follows; an I/O
 * error skips the ping too. A full disk, a used-up quota or a read-only mount is no failure: the
 * file system answered, and a reset would only come back to the same disk. The device itself must
 * then still answer (`device_check`). Too little memory or too many open files says nothing about
 * the disk: that is fed through too, but only for SHORT_LIMIT_S. */
#define SHORT_LIMIT_S 600

static const char *alive_path = "/var/lib/wdtd/alive";
static const char *exe_path = "/proc/self/exe";
static long short_since = -1;

static int fs_answered(int e) { return e == ENOSPC || e == EDQUOT || e == EROFS; }
static int short_of(int e) { return e == ENOMEM || e == ENFILE || e == EMFILE; }

/* May the watchdog be fed after a check that ended with `e` at second `now`? */
static int may_ping(int e, long now)
{
    if (!e || fs_answered(e)) { short_since = -1; return 1; }
    if (!short_of(e)) return 0; /* the shortage may go on behind an I/O error: its time keeps running */
    if (short_since < 0) short_since = now;
    return now - short_since < SHORT_LIMIT_S;
}

/* Nothing could be written: does the disk itself still answer? A new timestamp on the directory and its
 * fsync are a write where the mount allows one (the fsync alone does no I/O when nothing is dirty). An
 * O_DIRECT read of the alive file and of this program is for a read-only mount; a file on another file
 * system proves nothing and is left out. No proof: f2fs may answer the read from its block cache (the
 * alive file's block above all, wdtd wrote it itself), an overlay from the page cache of its lower
 * layer, and sometimes no file qualifies. 0, or the errno that decides. */
static int device_check(unsigned long counter)
{
    static char buf[4096] __attribute__((aligned(4096)));
    const char *files[2] = { alive_path, exe_path };
    char dir[4096];
    struct stat ds, st;
    char *cut;
    int d, i, e = 0;
    snprintf(dir, sizeof dir, "%s", alive_path);
    do { /* the directory may be missing as well: take the nearest one that exists */
        cut = strrchr(dir, '/');
        if (!cut) return EIO;
        if (cut == dir) cut[1] = 0; else *cut = 0;
        d = open(dir, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    } while (d < 0 && errno == ENOENT && cut != dir);
    if (d < 0) return errno;
    futimens(d, NULL);
    if (fsync(d) != 0 && !fs_answered(errno) && errno != EINVAL) e = errno;
    if (!e && fstat(d, &ds) != 0) e = errno;
    close(d);
    for (i = 0; i < 2 && !e; i++) {
        int fd = open(files[i], O_RDONLY | O_DIRECT | O_CLOEXEC);
        if (fd < 0) {
            if (errno == EIO || short_of(errno)) e = errno;
            continue;
        }
        if (fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && st.st_dev == ds.st_dev && st.st_size >= (off_t)sizeof buf) {
            ssize_t r = pread(fd, buf, sizeof buf, (off_t)(counter % (unsigned long)(st.st_size / (off_t)sizeof buf)) * (off_t)sizeof buf);
            if (r < 0 && errno != EINVAL) e = errno; /* EINVAL: no direct I/O here */
        }
        close(fd);
    }
    return e;
}

static int file_check(unsigned long counter)
{
    char b[4096];
    struct stat st;
    int fd, e = 0, mkerr;
    size_t off = 0;
    memset(b, 0, sizeof b);
    snprintf(b, sizeof b, "%lu\n", counter);
    mkerr = mkdir("/var/lib/wdtd", 0700) == 0 || errno == EEXIST ? 0 : errno;
    /* No O_TRUNC: the file keeps its block when the disk fills up. */
    fd = open(alive_path, O_WRONLY | O_CREAT | O_CLOEXEC, 0600);
    if (fd < 0) return errno == ENOENT && mkerr ? mkerr : errno; /* the directory could not be made: that error counts */
    while (off < sizeof b && !e) {
        ssize_t r = pwrite(fd, b + off, sizeof b - off, (off_t)off);
        if (r > 0) off += (size_t)r;
        else e = r < 0 ? errno : ENOSPC; /* nothing placed and no error: no room; `device_check` then asks the disk itself */
    }
    if (!e && fsync(fd) != 0) e = errno;
    if (!e && (fstat(fd, &st) != 0 || st.st_size < (off_t)sizeof b)) e = EIO;
    close(fd);
    return e;
}

/* 0 = written, else the errno that decides (`may_ping`). */
static int disk_check(unsigned long counter)
{
    int e = file_check(counter), dev = fs_answered(e) ? device_check(counter) : 0;
    return dev ? dev : e;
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
        int bad = 0, last = 0;
        while (!stop) {
            int ok = 1;
            if (disk && since >= (unsigned long)dperiod) {
                since = 0;
                int e = disk_check(++n);
                struct timespec now;
                clock_gettime(CLOCK_MONOTONIC, &now);
                ok = may_ping(e, (long)now.tv_sec);
                if (e && (e != last || (!ok && !bad))) { printf("wdtd: storage check (%s): %s: %s\n", alive_path, strerror(e), ok ? "still pinging" : "not pinging"); fflush(stdout); }
                last = e;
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
