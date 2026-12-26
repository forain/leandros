// uevtest: NETLINK_KOBJECT_UEVENT receiver, libusb-style (SOCK_RAW|NONBLOCK|CLOEXEC, SO_PASSCRED, bind group 1).
// uevtest init           : open+bind like libusb's hotplug init; exit 0 when that works.
// uevtest ctrunc [secs] : one event with a too-short control buffer must set MSG_CTRUNC.
// uevtest overflow [secs]: queue overflow reports ENOBUFS once (the host floods hotplug events, then touches /tmp/uevgo).
// uevtest user           : messages between programs, as udevd and libudev use them (root; no device needed).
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
#include <sys/wait.h>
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

static int user_fails;
static void check(const char *what, int ok) {
    int e = errno;
    printf("uevtest user: %s: %s%s%s\n", ok ? "ok" : "FAIL", what, ok ? "" : ", last errno ", ok ? "" : strerror(e));
    user_fails += !ok;
}

// A uevent socket that listens to `groups`, and its port id.
static int open_port(unsigned groups, unsigned *port) {
    int fd = socket(PF_NETLINK, SOCK_RAW | SOCK_CLOEXEC | SOCK_NONBLOCK, NETLINK_KOBJECT_UEVENT);
    struct sockaddr_nl sa = { .nl_family = AF_NETLINK, .nl_groups = groups };
    socklen_t len = sizeof sa;
    int one = 1;
    if (fd < 0 || bind(fd, (struct sockaddr *)&sa, sizeof sa) || getsockname(fd, (struct sockaddr *)&sa, &len)
        || setsockopt(fd, SOL_SOCKET, SO_PASSCRED, &one, sizeof one)) { perror("uevtest user: socket"); exit(1); }
    *port = sa.nl_pid;
    return fd;
}

static ssize_t send_to(int fd, unsigned port, unsigned groups, const char *msg) {
    struct sockaddr_nl to = { .nl_family = AF_NETLINK, .nl_pid = port, .nl_groups = groups };
    struct iovec iov = { (void *)msg, strlen(msg) };
    struct msghdr mh = { .msg_name = &to, .msg_namelen = sizeof to, .msg_iov = &iov, .msg_iovlen = 1 };
    return sendmsg(fd, &mh, 0);
}

// The next message is `msg` from `port`, addressed to `groups`, with this process's credentials.
static int got(int fd, const char *msg, unsigned port, unsigned groups) {
    char buf[256], ctl[64];
    struct iovec iov = { buf, sizeof buf };
    struct sockaddr_nl from;
    struct msghdr mh = { .msg_name = &from, .msg_namelen = sizeof from, .msg_iov = &iov, .msg_iovlen = 1, .msg_control = ctl, .msg_controllen = sizeof ctl };
    ssize_t n = recvmsg(fd, &mh, 0);
    if (n != (ssize_t)strlen(msg) || memcmp(buf, msg, n)) return 0;
    struct cmsghdr *c = CMSG_FIRSTHDR(&mh);
    if (!c || c->cmsg_type != SCM_CREDENTIALS) return 0;
    struct ucred *u = (struct ucred *)CMSG_DATA(c);
    return from.nl_pid == port && from.nl_groups == groups && u->pid == getpid() && u->uid == 0 && u->gid == 0;
}

// Groups that nothing else sends to: the kernel uses 1, and udevd sends each event it has handled to 2 (libudev).
#define GRP (1u << 8)
#define GRP_OTHER (1u << 9)

static int do_user(void) {
    unsigned pa, pb, pc, pd;
    char c;
    int a = open_port(0, &pa), b = open_port(GRP, &pb), other = open_port(GRP_OTHER, &pc);
    check("every socket has its own port id", pa && pb && pc && pa != pb && pb != pc && pa != pc);
    struct sockaddr_nl sa = { .nl_family = AF_NETLINK, .nl_pid = pa };
    int d = socket(PF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_KOBJECT_UEVENT);
    check("a port in use is refused", bind(d, (struct sockaddr *)&sa, sizeof sa) < 0 && errno == EADDRINUSE);
    close(d);
    check("send to a group", send_to(a, 0, GRP, "one") == 3);
    check("the listener has it", got(b, "one", pa, GRP));
    check("another group does not", recv(other, &c, 1, 0) < 0 && errno == EAGAIN);
    check("send to one port", send_to(a, pc, 0, "two") == 3);
    check("its socket has it", got(other, "two", pa, 0));
    check("the group listener does not", recv(b, &c, 1, 0) < 0 && errno == EAGAIN);
    check("a group without a listener is no error", send_to(a, 0, 1 << 10, "none") == 4);
    d = open_port(0, &pd);
    close(d);
    check("a port nobody has is refused", send_to(a, pd, 0, "none") < 0 && errno == ECONNREFUSED);
    fflush(stdout);
    pid_t p = fork();
    if (!p) {
        if (setgid(1000) || setuid(1000)) _exit(2);
        _exit(send_to(a, 0, GRP, "bad") < 0 && errno == EPERM ? 0 : 1);
    }
    int st = -1;
    waitpid(p, &st, 0);
    check("a program without CAP_NET_ADMIN cannot send", st == 0 && recv(b, &c, 1, 0) < 0 && errno == EAGAIN);
    printf("uevtest user: %s\n", user_fails ? "FAILED" : "PASS");
    return user_fails != 0;
}

int main(int argc, char **argv) {
    if (argc >= 2 && !strcmp(argv[1], "user")) return do_user();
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
