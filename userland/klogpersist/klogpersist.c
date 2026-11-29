/* klogpersist: append the kernel's RAM log (/proc/klog) to /var/log/klog.persist
 * every 10 s so a hard reset keeps the last minutes (Pi 5: no log partition).
 *
 * Gating: klog.persist=0 on the kernel command line disables it; klog.persist=1
 * forces it; otherwise it runs only when the kernel reported
 * "[KLOG] no log partition" (the log is RAM only). When disabled it exits 0
 * (init does not restart a clean exit of this daemon).
 *
 * Wear: nothing is written unless new log lines appeared; each 10 s round is
 * one append plus one fdatasync. The file rotates at 1 MiB to klog.persist.1;
 * the previous boot's file is kept as klog.persist.prev. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define LOG "/var/log/klog.persist"
#define LOG1 "/var/log/klog.persist.1"
#define LOGP "/var/log/klog.persist.prev"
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

int main(void)
{
    static char anchor[ANCHOR];
    size_t alen = 0, size = 0;
    int fd;

    if (cmdline_has("klog.persist=0")) return 0;
    if (!cmdline_has("klog.persist=1")) {
        size_t n = slurp("/proc/klog");
        if (n == BUF) n--;
        buf[n] = 0;
        if (!strstr(buf, "[KLOG] no log partition")) return 0;
    }
    mkdir("/var", 0755);
    mkdir("/var/log", 0755);
    rename(LOG, LOGP);
    fd = open(LOG, O_WRONLY | O_CREAT | O_TRUNC | O_APPEND, 0644);
    for (;;) {
        size_t n, off = 0;
        sleep(10);
        n = slurp("/proc/klog");
        if (n == 0) continue;
        if (alen) {
            /* newest occurrence of the last appended bytes */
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
        if (off >= n) continue;
        if (fd < 0) { fd = open(LOG, O_WRONLY | O_CREAT | O_APPEND, 0644); if (fd < 0) continue; }
        if (size >= ROTATE) {
            close(fd);
            rename(LOG, LOG1);
            fd = open(LOG, O_WRONLY | O_CREAT | O_TRUNC | O_APPEND, 0644);
            size = 0;
            if (fd < 0) continue;
        }
        if (write(fd, buf + off, n - off) > 0) {
            size += n - off;
            fdatasync(fd);
        }
        alen = n - off >= ANCHOR ? ANCHOR : n - off;
        memcpy(anchor, buf + n - alen, alen);
    }
}
