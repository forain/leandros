/* klogpersist: append the kernel's RAM log (/proc/klog) to /var/log/klog.persist
 * every 10 s so a hard reset keeps the last minutes (Pi 5: no log partition).
 *
 * Gating: klog.persist=0 on the kernel command line disables it; klog.persist=1
 * forces it; otherwise it runs only when the kernel reports
 * /proc/klog_ram reads 1 (no log partition: the log is RAM only). When disabled it exits 0
 * (init does not restart a clean exit of this daemon).
 *
 * Wear: nothing is written unless new log lines appeared; each 10 s round is
 * one append plus one fdatasync. The file rotates at 1 MiB to klog.persist.1;
 * the previous boot's file is kept as klog.persist.prev. Files are 0600 (the
 * log holds the kernel command line). Only complete lines are taken (the ring
 * head races the reader); SIGTERM does a final flush.
 *
 * What came after the last round (a panic, the end of a shutdown) can only come
 * from the kernel: with klog.keep=1 it keeps the end of its log in RAM over a
 * reset and shows it to the next boot in /proc/klog_prev. That becomes
 * klog.persist.reset here, which stays until a reset leaves a newer one. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define LOG "/var/log/klog.persist"
#define LOG1 "/var/log/klog.persist.1"
#define LOGP "/var/log/klog.persist.prev"
#define LOGR "/var/log/klog.persist.reset"
#define ROTATE (1 << 20)
#define BUF (320 * 1024)
#define ANCHOR 256

static char buf[BUF];

static size_t slurp(const char *path)
{
    int fd = open(path, O_RDONLY);
    size_t n = 0;
    if (fd < 0) return 0;
    for (;;) {
        ssize_t r;
        if (n == BUF) break;
        r = read(fd, buf + n, BUF - n);
        if (r <= 0) break;
        n += (size_t)r;
    }
    close(fd);
    return n;
}

static int cmdline_has(const char *tok)
{
    char *p, *e;
    size_t n = slurp("/proc/cmdline"), tl = strlen(tok);
    if (n == BUF) n--;
    buf[n] = 0;
    for (p = buf; (p = strstr(p, tok)) != NULL; p += tl) {
        e = p + tl;
        if ((p == buf || p[-1] == ' ') && (*e == 0 || *e == ' ' || *e == '\n')) return 1;
    }
    return 0;
}

static volatile sig_atomic_t term;
static void on_term(int sig) { (void)sig; term = 1; }

static char anchor[ANCHOR];
static size_t alen, size;
static int fd = -1;

static int open_log(int trunc)
{
    int f = open(LOG, O_WRONLY | O_CREAT | O_APPEND | (trunc ? O_TRUNC : 0), 0600);
    if (f >= 0) fchmod(f, 0600);
    return f;
}

static void round_once(void)
{
    size_t n, off = 0;
    n = slurp("/proc/klog");
    /* complete lines only: the ring head may still be filling the last bytes */
    while (n > 0 && buf[n - 1] != '\n') n--;
    if (n == 0) return;
    if (alen) {
        size_t i;
        int found = 0;
        for (i = n >= alen ? n - alen + 1 : 0; i-- > 0 && n >= alen;) {
            if (memcmp(buf + i, anchor, alen) == 0) { off = i + alen; found = 1; break; }
        }
        if (!found) {
            static const char gap[] = "[klogpersist: gap, log lines lost]\n";
            if (fd >= 0 && write(fd, gap, sizeof gap - 1) > 0) size += sizeof gap - 1;
        }
    }
    if (off >= n) return;
    if (fd < 0) { fd = open_log(0); if (fd < 0) return; }
    if (size >= ROTATE) {
        close(fd);
        rename(LOG, LOG1);
        fd = open_log(1);
        size = 0;
        if (fd < 0) return;
    }
    if (write(fd, buf + off, n - off) > 0) {
        size += n - off;
        fdatasync(fd);
    }
    alen = n - off >= ANCHOR ? ANCHOR : n - off;
    if (alen) memcpy(anchor, buf + n - alen, alen);
}

/* Again after a restart of this daemon: the same text, so nothing is lost. */
static void save_reset(void)
{
    size_t n = slurp("/proc/klog_prev");
    int f, ok;
    if (n == 0) return;
    unlink(LOGR ".new");
    f = open(LOGR ".new", O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (f < 0) return;
    ok = write(f, buf, n) == (ssize_t)n && fdatasync(f) == 0;
    close(f);
    if (ok) rename(LOGR ".new", LOGR);
    else unlink(LOGR ".new");
}

int main(void)
{
    struct sigaction sa;
    if (cmdline_has("klog.persist=0")) return 0;
    if (!cmdline_has("klog.persist=1")) {
        size_t n = slurp("/proc/klog_ram");
        if (n == 0 || buf[0] != '1') return 0;
    }
    mkdir("/var", 0755);
    mkdir("/var/log", 0755);
    save_reset();
    rename(LOG, LOGP);
    fd = open_log(1);
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_term;
    sigaction(SIGTERM, &sa, NULL);
    while (!term) {
        sleep(10);
        round_once();
    }
    if (fd >= 0) { fdatasync(fd); close(fd); }
    return 0;
}
