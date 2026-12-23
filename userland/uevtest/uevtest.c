// uevtest: NETLINK_KOBJECT_UEVENT receiver, libusb-style (SOCK_RAW|NONBLOCK|CLOEXEC, SO_PASSCRED, bind group 1).
// uevtest init           : open+bind like libusb's hotplug init; exit 0 when that works.
// uevtest ctrunc [secs] : one event with a too-short control buffer must set MSG_CTRUNC.
// uevtest overflow [secs]: queue overflow reports ENOBUFS once (the host floods hotplug events, then touches /tmp/uevgo).
// uevtest log [secs]     : print every event as one line "UEV KEY=VAL|KEY=VAL|...".
// uevtest wait [secs]    : print kernel uevents until `secs` (default 60) pass or both a USB "add" and a
//                          "remove" arrived from the kernel (pid 0, group 1, uid-0 credentials); exit 0 then.
#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/socket.h>
#include <linux/netlink.h>

static int open_uevent(void) {
    int fd = socket(PF_NETLINK, SOCK_RAW | SOCK_CLOEXEC | SOCK_NONBLOCK, NETLINK_KOBJECT_UEVENT);
    if (fd < 0) { perror("socket(NETLINK_KOBJECT_UEVENT)"); return -1; }
    struct sockaddr_nl sa = { .nl_family = AF_NETLINK, .nl_groups = 1 };
    if (bind(fd, (struct sockaddr *)&sa, sizeof sa) < 0) { perror("bind"); return -1; }
    int one = 1;
    if (setsockopt(fd, SOL_SOCKET, SO_PASSCRED, &one, sizeof one) < 0) { perror("SO_PASSCRED"); return -1; }
    return fd;
}

// ctrunc [secs]: wait for one uevent, receiving with a control buffer shorter than the credentials cmsg;
// the datagram must arrive with MSG_CTRUNC set (Linux: the cmsg does not fit).
static int do_ctrunc(int secs) {
    int fd = open_uevent();
    if (fd < 0) return 1;
    printf("uevtest: listening\n"); fflush(stdout);
    for (time_t end = time(NULL) + secs; time(NULL) < end;) {
        struct pollfd p = { fd, POLLIN, 0 };
        if (poll(&p, 1, 1000) <= 0) continue;
        char buf[4096], ctl[8];
        struct iovec iov = { buf, sizeof buf };
        struct msghdr mh = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = ctl, .msg_controllen = sizeof ctl };
        ssize_t n = recvmsg(fd, &mh, 0);
        if (n <= 0) continue;
        int ok = (mh.msg_flags & MSG_CTRUNC) != 0;
        printf("uevtest ctrunc: n=%zd flags=%#x: %s\n", n, mh.msg_flags, ok ? "PASS" : "FAIL");
        return ok ? 0 : 1;
    }
    puts("uevtest ctrunc: FAIL (no event)");
    return 1;
}

static int do_log(int secs) {
    int fd = open_uevent();
    if (fd < 0) return 1;
    printf("uevtest: listening\n"); fflush(stdout);
    for (time_t end = time(NULL) + secs; time(NULL) < end;) {
        struct pollfd p = { fd, POLLIN, 0 };
        if (poll(&p, 1, 1000) <= 0) continue;
        char buf[4097];
        ssize_t n = recv(fd, buf, sizeof buf - 1, 0);
        if (n <= 0) continue;
        size_t head = strnlen(buf, n) + 1; // "action@devpath"
        for (ssize_t i = head; i < n; i++) if (!buf[i]) buf[i] = '|';
        buf[n] = 0;
        printf("UEV %s\n", (ssize_t)head < n ? buf + head : "");
        fflush(stdout);
    }
    return 0;
}

// overflow [secs]: do not read until /tmp/uevgo exists (the host floods the queue meanwhile), then the first
// recv must fail with ENOBUFS exactly once, after which queued events (and then EAGAIN) follow.
static int do_overflow(int secs) {
    int fd = open_uevent();
    if (fd < 0) return 1;
    printf("uevtest: listening\n"); fflush(stdout);
    for (time_t end = time(NULL) + secs; time(NULL) < end && access("/tmp/uevgo", F_OK) != 0;) usleep(200000);
    char buf[4096];
    ssize_t n = recv(fd, buf, sizeof buf, 0);
    int e1 = n < 0 ? errno : 0;
    int got = 0, again = 0, nobufs2 = 0;
    for (;;) {
        n = recv(fd, buf, sizeof buf, 0);
        if (n > 0) got++;
        else if (n < 0 && errno == ENOBUFS) { nobufs2++; break; }
        else { again = n < 0 && errno == EAGAIN; break; }
    }
    int ok = e1 == ENOBUFS && got > 0 && again && !nobufs2;
    printf("uevtest overflow: first_errno=%d queued=%d eagain=%d extra_enobufs=%d: %s\n", e1, got, again, nobufs2, ok ? "PASS" : "FAIL");
    return ok ? 0 : 1;
}

static const char *val(const char *m, size_t n, const char *key) {
    size_t kl = strlen(key);
    for (size_t i = 0; i < n; i += strlen(m + i) + 1)
        if (!strncmp(m + i, key, kl) && m[i + kl] == '=') return m + i + kl + 1;
    return NULL;
}

int main(int argc, char **argv) {
    if (argc >= 2 && !strcmp(argv[1], "init")) {
        int fd = open_uevent();
        if (fd < 0) { puts("uevtest init: FAIL"); return 1; }
        puts("uevtest init: PASS");
        return 0;
    }
    if (argc >= 2 && !strcmp(argv[1], "ctrunc")) return do_ctrunc(argc >= 3 ? atoi(argv[2]) : 60);
    if (argc >= 2 && !strcmp(argv[1], "log")) return do_log(argc >= 3 ? atoi(argv[2]) : 60);
    if (argc >= 2 && !strcmp(argv[1], "overflow")) return do_overflow(argc >= 3 ? atoi(argv[2]) : 300);
    int secs = argc >= 3 ? atoi(argv[2]) : 60;
    int fd = open_uevent();
    if (fd < 0) return 1;
    int add = 0, rem = 0, bad = 0;
    time_t end = time(NULL) + secs;
    printf("uevtest: listening\n"); fflush(stdout);
    while (time(NULL) < end && !(add && rem)) {
        struct pollfd p = { fd, POLLIN, 0 };
        if (poll(&p, 1, 1000) <= 0) continue;
        char buf[4096], ctl[64];
        struct iovec iov = { buf, sizeof buf - 1 };
        struct sockaddr_nl from;
        struct msghdr mh = { .msg_name = &from, .msg_namelen = sizeof from, .msg_iov = &iov, .msg_iovlen = 1,
                             .msg_control = ctl, .msg_controllen = sizeof ctl };
        ssize_t n = recvmsg(fd, &mh, 0);
        if (n <= 0) continue;
        buf[n] = 0;
        struct cmsghdr *c = CMSG_FIRSTHDR(&mh);
        int cred_ok = c && c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_CREDENTIALS;
        if (cred_ok) { struct ucred *u = (struct ucred *)CMSG_DATA(c); cred_ok = u->uid == 0 && u->pid == 0; }
        int src_ok = from.nl_pid == 0 && from.nl_groups == 1;
        const char *act = val(buf, n, "ACTION"), *sub = val(buf, n, "SUBSYSTEM");
        printf("uevent: %s | SUBSYSTEM=%s DEVNAME=%s PRODUCT=%s BUSNUM=%s DEVNUM=%s SEQNUM=%s src_ok=%d cred_ok=%d\n",
               buf, sub ? sub : "-", val(buf, n, "DEVNAME") ? val(buf, n, "DEVNAME") : "-",
               val(buf, n, "PRODUCT") ? val(buf, n, "PRODUCT") : "-", val(buf, n, "BUSNUM") ? val(buf, n, "BUSNUM") : "-",
               val(buf, n, "DEVNUM") ? val(buf, n, "DEVNUM") : "-", val(buf, n, "SEQNUM") ? val(buf, n, "SEQNUM") : "-",
               src_ok, cred_ok);
        fflush(stdout);
        if (!src_ok || !cred_ok) bad++;
        if (act && sub && !strcmp(sub, "usb")) { if (!strcmp(act, "add")) add++; else if (!strcmp(act, "remove")) rem++; }
    }
    printf("uevtest: add=%d remove=%d bad=%d: %s\n", add, rem, bad, add && rem && !bad ? "PASS" : "FAIL");
    return add && rem && !bad ? 0 : 1;
}
