/*
 * nettest — IPv4 networking basics through the net server, with the results
 * Linux gives. Like privtest, the same file builds for the host
 * (cc nettest.c) and for LeandrOS (scripts/toolchain/<arch>-linux-musl-cc -static).
 *
 *   nettest [-g GATEWAY] [-d DNS_SERVER] [-n NAME] [-t IP:PORT]
 *
 *   -g  ICMP echo target (default: the default route's gateway from
 *       /proc/net/route, the way `route -n` finds it — 10.0.2.2 on QEMU
 *       user-net, 192.168.105.1 on a Mac running socket_vmnet; 10.0.2.2 if
 *       the file has no default route)
 *   -d  DNS server for the raw UDP and TCP queries (default: the first
 *       nameserver in /etc/resolv.conf)
 *   -n  name to resolve (default example.com)
 *   -t  optional HTTP server for a TCP GET (e.g. a host `python3 -m
 *       http.server`); the case is SKIPped without it
 *
 * Cases:
 *   icmp_raw / icmp_dgram   4 echo requests to the gateway over SOCK_RAW (root
 *                           only; EPERM for others) and over the unprivileged
 *                           SOCK_DGRAM ping socket, each reply awaited with
 *                           poll(); 4/4 replies required
 *   icmp_nonblock           MSG_DONTWAIT recvfrom on an idle ICMP socket is
 *                           EAGAIN at once
 *   icmp_poll_timeout       poll() for a reply that never comes (TEST-NET-1;
 *                           echo replies with another seq are strays, ignored)
 *                           returns 0 after its timeout, not early, not never
 *   icmp_recv_eintr         a blocking recvfrom with nothing to read is ended
 *                           by SIGALRM with EINTR (handler without SA_RESTART)
 *   icmp_peek               MSG_PEEK on a ping socket leaves the reply queued:
 *                           two peeks and the real read return the same bytes,
 *                           poll stays POLLIN and FIONREAD (if supported) is
 *                           the reply's length until the read, then 0
 *   icmp_recvmsg            recvmsg scatters ONE reply over two iovecs and
 *                           fills msg_name with the gateway's address
 *   udp_dns_raw             hand-built DNS A query over UDP, answer matched by
 *                           id with QR set and RCODE 0
 *   udp_getaddrinfo         libc resolver (musl: UDP via /etc/resolv.conf)
 *   tcp_dns                 the same query over TCP port 53 (2-byte length)
 *   tcp_http                GET / from -t, expects an "HTTP/1." status line
 *   tcp_shutdown            over 127.0.0.1: SHUT_WR on the client is EOF for
 *                           the server while the server's reply still reaches
 *                           the client; shutdown() of an unconnected socket is
 *                           ENOTCONN, of a listener it ends the listening
 *   icmp_sockopt            SO_TYPE/SO_PROTOCOL of a ping socket are
 *                           SOCK_DGRAM/IPPROTO_ICMP
 *   tcp_nodelay             TCP_NODELAY reads back what was set (int, optlen
 *                           4) before and after connect, an accepted socket
 *                           inherits it and SO_KEEPALIVE from the listener,
 *                           and the TCP level is ENOPROTOOPT on UDP and
 *                           EOPNOTSUPP on AF_UNIX, as on Linux
 *   tcp_nodelay_latency     informational (SKIP): write-write-read round time
 *                           over 127.0.0.1 and the packet count of a small-
 *                           write burst to the DNS server, Nagle vs NODELAY
 *   tcp_keepalive           SO_KEEPALIVE and TCP_KEEPIDLE/INTVL/CNT: Linux
 *                           defaults (0, 7200, 75, 9), set/get round trip,
 *                           EINVAL out of range, SO_KEEPALIVE on UDP and
 *                           AF_UNIX; then a 127.0.0.1 connection with
 *                           idle=1 intvl=1 cnt=2 (dead after 3 s without an
 *                           answer) sits idle 6 s and still carries data both
 *                           ways: the deadline does not kill a peer that
 *                           answers its probes
 *   tcp_keepalive_probes    an idle connection to the DNS server sends >= 3
 *                           more packets in 4 s with a 1 s keepalive than
 *                           without one
 *   ping_tool               /bin/ping -c 2 GATEWAY gets 2 replies and writes
 *                           nothing to stderr (its SOCK_RAW reads carry the
 *                           IPv4 header; the libc startup prints no debug)
 *   proc_net_route          /proc/net/route has an UP|GATEWAY default route
 *   proc_net_dev            the default route's interface is in /proc/net/dev
 *                           and its tx_packets grew across the ICMP cases
 *   proc_net_tcp            a 127.0.0.1 listener (st 0A) and both ends of a
 *                           connection to it (st 01) appear with our euid
 *   proc_net_udp            a bound UDP socket appears (st 07)
 *   proc_net_unix           a listening AF_UNIX path appears with __SO_ACCEPTCON
 *
 * Output: "<name>: PASS|FAIL ...|SKIP ..." per case and a summary
 * "nettest: N passed, M failed, K skipped". Exit status = failures (capped).
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <pthread.h>
#include <sys/epoll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int npass, nfail, nskip;

static void pass(const char *n) { printf("%s: PASS\n", n); npass++; fflush(stdout); }
static void skip(const char *n, const char *why) { printf("%s: SKIP %s\n", n, why); nskip++; fflush(stdout); }
static void fail(const char *n, const char *fmt, ...) __attribute__((format(printf, 2, 3)));
#include <stdarg.h>
static void fail(const char *n, const char *fmt, ...) {
    va_list ap;
    printf("%s: FAIL ", n);
    va_start(ap, fmt); vprintf(fmt, ap); va_end(ap);
    printf("\n"); nfail++; fflush(stdout);
}

static long long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static uint16_t csum(const uint8_t *d, size_t n) {
    uint32_t s = 0;
    for (size_t i = 0; i + 1 < n; i += 2) s += (uint32_t)(d[i] << 8 | d[i + 1]);
    if (n & 1) s += (uint32_t)d[n - 1] << 8;
    while (s >> 16) s = (s & 0xffff) + (s >> 16);
    return (uint16_t)~s;
}

static struct sockaddr_in sin4(const char *ip, uint16_t port) {
    struct sockaddr_in a;
    memset(&a, 0, sizeof a);
    a.sin_family = AF_INET;
    a.sin_port = htons(port);
    inet_pton(AF_INET, ip, &a.sin_addr);
    return a;
}

/* Echo request with ident/seq; returns bytes sent or -1. */
static ssize_t send_echo(int fd, const struct sockaddr_in *to, uint16_t ident, uint16_t seq) {
    uint8_t p[40];
    memset(p, 0xa5, sizeof p);
    p[0] = 8; p[1] = 0; p[2] = p[3] = 0;
    p[4] = ident >> 8; p[5] = ident; p[6] = seq >> 8; p[7] = seq;
    uint16_t c = csum(p, sizeof p);
    p[2] = c >> 8; p[3] = c;
    return sendto(fd, p, sizeof p, 0, (const struct sockaddr *)to, sizeof *to);
}

/* Wait (poll) up to ms for an echo reply with this seq. Linux's SOCK_RAW
 * hands back the IP header too; skip it when present (version nibble 4). */
static int last_reply_hdr; /* the last reply wait_reply took began with an IPv4 header */
static int wait_reply(int fd, uint16_t seq, int ms) {
    long long end = now_ms() + ms;
    for (;;) {
        long long left = end - now_ms();
        if (left <= 0) return 0;
        struct pollfd pfd = { fd, POLLIN, 0 };
        if (poll(&pfd, 1, (int)left) <= 0) continue;
        uint8_t b[256];
        ssize_t n = recvfrom(fd, b, sizeof b, MSG_DONTWAIT, NULL, NULL);
        if (n < 8) continue;
        uint8_t *ic = b;
        int hdr = (b[0] >> 4) == 4 && n >= 28 && b[9] == IPPROTO_ICMP;
        if (hdr) { ic = b + (b[0] & 15) * 4; n -= (b[0] & 15) * 4; }
        if (ic[0] == 0 && (uint16_t)(ic[6] << 8 | ic[7]) == seq) { last_reply_hdr = hdr; return 1; }
    }
}

static void icmp_echo_case(const char *name, int type, const char *gw) {
    int fd = socket(AF_INET, type, IPPROTO_ICMP);
    if (fd < 0) {
        if (type == SOCK_RAW && errno == EPERM && geteuid() != 0) { skip(name, "(not root: EPERM as on Linux)"); return; }
        fail(name, "socket: %s", strerror(errno)); return;
    }
    struct sockaddr_in to = sin4(gw, 0);
    uint16_t ident = (uint16_t)(getpid() ^ (type << 8));
    int got = 0;
    long long worst = 0;
    for (uint16_t seq = 0; seq < 4; seq++) {
        long long t0 = now_ms();
        if (send_echo(fd, &to, ident, seq) < 0) { fail(name, "sendto: %s", strerror(errno)); close(fd); return; }
        if (wait_reply(fd, seq, 2000)) { got++; if (now_ms() - t0 > worst) worst = now_ms() - t0; }
    }
    /* SOCK_RAW reads the IPv4 header too (raw(7)); a ping socket does not.
     * And /proc/net/raw lists the open raw socket (local port = protocol 1). */
    if (got == 4 && last_reply_hdr != (type == SOCK_RAW)) {
        fail(name, "reply %s an IPv4 header", last_reply_hdr ? "has" : "lacks"); close(fd); return;
    }
    if (type == SOCK_RAW) {
        FILE *f = fopen("/proc/net/raw", "r");
        char line[256]; int rows = 0;
        while (f && fgets(line, sizeof line, f)) if (strstr(line, ":0001 00000000:0000 07")) rows++;
        if (f) fclose(f);
        if (rows < 1) { fail(name, "/proc/net/raw has no ICMP row for an open raw socket"); close(fd); return; }
    }
    close(fd);
    if (got == 4) { printf("%s: 4/4 replies from %s, worst rtt %lld ms\n", name, gw, worst); pass(name); }
    else fail(name, "%d/4 replies from %s", got, gw);
}

static void on_alarm(int s) { (void)s; }

static void icmp_timeout_cases(void) {
    int fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    if (fd < 0) { fail("icmp_nonblock", "socket: %s", strerror(errno)); return; }
    /* TEST-NET-1 (RFC 5737): routed via the gateway, never answered. */
    struct sockaddr_in to = sin4("192.0.2.1", 0);
    if (send_echo(fd, &to, (uint16_t)getpid(), 7) < 0) { fail("icmp_nonblock", "sendto: %s", strerror(errno)); close(fd); return; }

    uint8_t b[128];
    long long t0 = now_ms();
    ssize_t n = recvfrom(fd, b, sizeof b, MSG_DONTWAIT, NULL, NULL);
    long long dt = now_ms() - t0;
    if (n < 0 && errno == EAGAIN && dt < 200) pass("icmp_nonblock");
    else fail("icmp_nonblock", "n=%zd errno=%s after %lld ms (want EAGAIN at once)", n, strerror(errno), dt);

    /* A reply with our id but another seq is not ours: QEMU's user-mode net on
     * a macOS host hands the guest every echo reply its host ICMP socket sees
     * (a host `ping` running alongside), rewritten to our id and to the
     * 192.0.2.1 source. Linux demuxes ping sockets by id only, so such a
     * reply is readable there too; drop it and keep waiting, as ping(8)
     * does. Only an answer to seq 7 itself means TEST-NET-1 replied. */
    struct pollfd pfd = { fd, POLLIN, 0 };
    int r, strays = 0, ours = 0;
    t0 = now_ms();
    for (;;) {
        long long left = 700 - (now_ms() - t0);
        pfd.revents = 0;
        r = poll(&pfd, 1, left > 0 ? (int)left : 0);
        if (r <= 0) break;
        ssize_t m = recvfrom(fd, b, sizeof b, MSG_DONTWAIT, NULL, NULL);
        if (m >= 8 && b[0] == 0 && (b[6] << 8 | b[7]) != 7) { strays++; continue; }
        ours = 1;
        break;
    }
    dt = now_ms() - t0;
    if (r == 0 && !ours && dt >= 650 && dt < 2000) {
        if (strays) printf("icmp_poll_timeout: ignored %d stray echo replies (not seq 7)\n", strays);
        pass("icmp_poll_timeout");
    } else fail("icmp_poll_timeout", "poll=%d revents=%#x after %lld ms (want 0 after ~700; %d strays)", r, pfd.revents, dt, strays);

    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_alarm; /* no SA_RESTART: the blocked call must fail EINTR */
    sigaction(SIGALRM, &sa, NULL);
    struct itimerval it = { {0, 0}, {0, 500000} };
    setitimer(ITIMER_REAL, &it, NULL);
    t0 = now_ms();
    int e = 0;
    strays = 0;
    for (;;) {
        n = recvfrom(fd, b, sizeof b, 0, NULL, NULL);
        e = errno;
        if (n >= 8 && b[0] == 0 && (b[6] << 8 | b[7]) != 7 && now_ms() - t0 < 3000) { strays++; continue; }
        break;
    }
    dt = now_ms() - t0;
    if (n < 0 && e == EINTR && dt >= 400 && dt < 3000) {
        if (strays) printf("icmp_recv_eintr: ignored %d stray echo replies (not seq 7)\n", strays);
        pass("icmp_recv_eintr");
    } else fail("icmp_recv_eintr", "n=%zd errno=%s after %lld ms (want EINTR after ~500; %d strays)", n, strerror(e), dt, strays);
    signal(SIGALRM, SIG_DFL);
    close(fd);
}

/* Skip a leading IPv4 header (Linux SOCK_RAW includes it); returns the ICMP
 * part's offset. */
static int icmp_off(const uint8_t *b, ssize_t n) {
    return ((b[0] >> 4) == 4 && n >= 28) ? (b[0] & 15) * 4 : 0;
}

/* MSG_PEEK, poll and FIONREAD on a ping socket with one reply queued, then
 * recvmsg scattering that reply over two iovecs. Before the fix a peek
 * dequeued the reply (smoltcp's icmp::Socket has no peek), and recvmsg read
 * each iovec as a separate datagram and never wrote msg_name. */
static void icmp_peek_cases(const char *gw) {
    const char *P = "icmp_peek", *R = "icmp_recvmsg";
    int fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    if (fd < 0) { fail(P, "socket: %s", strerror(errno)); fail(R, "(no socket)"); return; }
    struct sockaddr_in to = sin4(gw, 0);
    const uint16_t seq = 100;
    if (send_echo(fd, &to, (uint16_t)(getpid() ^ 0x5a00), seq) < 0) {
        fail(P, "sendto: %s", strerror(errno)); fail(R, "(no reply)"); close(fd); return;
    }
    struct pollfd pfd = { fd, POLLIN, 0 };
    if (poll(&pfd, 1, 3000) != 1) { fail(P, "no reply from %s in 3 s", gw); fail(R, "(no reply)"); close(fd); return; }

    uint8_t a[256], b[256], c[256];
    int q0 = -1, q1 = -1, q2 = -1;
    int qrc = ioctl(fd, FIONREAD, &q0);
    ssize_t p1 = recv(fd, a, sizeof a, MSG_PEEK | MSG_DONTWAIT);
    ssize_t p2 = recv(fd, b, sizeof b, MSG_PEEK | MSG_DONTWAIT);
    pfd.revents = 0;
    int pr = poll(&pfd, 1, 0);
    short rev = pfd.revents;
    if (qrc == 0) ioctl(fd, FIONREAD, &q1);

    ssize_t n = recv(fd, c, sizeof c, MSG_DONTWAIT);
    int e3 = errno;
    ssize_t after = recv(fd, b, sizeof b, MSG_DONTWAIT);
    int e4 = errno;
    pfd.revents = 0;
    int pr2 = poll(&pfd, 1, 0);
    if (qrc == 0) ioctl(fd, FIONREAD, &q2);

    /* A second reply for recvmsg: ONE datagram over two iovecs. */
    struct sockaddr_in from;
    memset(&from, 0, sizeof from);
    uint8_t m[256];
    struct iovec iov[2] = { { m, 8 }, { m + 8, sizeof m - 8 } };
    struct msghdr mh;
    memset(&mh, 0, sizeof mh);
    mh.msg_name = &from; mh.msg_namelen = sizeof from;
    mh.msg_iov = iov; mh.msg_iovlen = 2;
    ssize_t mn = -1;
    int me = 0;
    if (send_echo(fd, &to, (uint16_t)(getpid() ^ 0x5a00), seq + 1) < 0) me = errno;
    else {
        pfd.revents = 0;
        if (poll(&pfd, 1, 3000) != 1) me = ETIMEDOUT;
        else { mn = recvmsg(fd, &mh, MSG_DONTWAIT); me = errno; }
    }
    close(fd);

    int off = p1 >= 8 ? icmp_off(a, p1) : 0;
    if (p1 < 8 || a[off] != 0 || (uint16_t)(a[off + 6] << 8 | a[off + 7]) != seq)
        fail(P, "first peek: n=%zd (want an echo reply, seq %u)", p1, seq);
    else if (p2 != p1 || memcmp(a, b, (size_t)p1) != 0)
        fail(P, "second peek returned %zd bytes%s (first: %zd)", p2, p2 == p1 ? " that differ" : "", p1);
    else if (pr != 1 || !(rev & POLLIN))
        fail(P, "poll after the peeks = %d revents %#x (want POLLIN: the reply is still queued)", pr, rev);
    else if (n != p1 || memcmp(a, c, (size_t)p1) != 0)
        fail(P, "the read after the peeks got n=%zd errno=%s (want the peeked %zd bytes)", n, n < 0 ? strerror(e3) : "-", p1);
#ifdef __APPLE__
    /* BSD's FIONREAD counts the socket buffer, address records included. */
    else if (qrc == 0 && (q0 < p1 || q1 != q0 || q2 != 0))
#else
    else if (qrc == 0 && (q0 != p1 || q1 != p1 || q2 != 0))
#endif
        fail(P, "FIONREAD %d before / %d after the peeks / %d after the read (want %zd, %zd, 0)", q0, q1, q2, p1, p1);
    else if (after >= 0 || e4 != EAGAIN || pr2 != 0)
        fail(P, "after the read: recv=%zd errno=%s poll=%d (want EAGAIN, 0)", after, after < 0 ? strerror(e4) : "-", pr2);
    else {
        printf("%s: %zd-byte reply peeked twice, then read; FIONREAD %s\n", P, p1,
               qrc == 0 ? "matched" : "unsupported");
        pass(P);
    }

    char fs[INET_ADDRSTRLEN] = "?";
    inet_ntop(AF_INET, &from.sin_addr, fs, sizeof fs);
    int moff = mn >= 8 ? icmp_off(m, mn) : 0;
    if (mn < 0) fail(R, "second echo: %s", strerror(me));
    else if (mn != p1 || m[moff] != 0 || (uint16_t)(m[moff + 6] << 8 | m[moff + 7]) != seq + 1)
        fail(R, "recvmsg returned %zd bytes over [8, %zu] iovecs (want one whole %zd-byte reply, seq %u)", mn, sizeof m - 8, p1, seq + 1);
    else if (from.sin_family != AF_INET || from.sin_addr.s_addr != to.sin_addr.s_addr)
        fail(R, "msg_name family %d addr %s len %u (want AF_INET %s)", from.sin_family, fs, (unsigned)mh.msg_namelen, gw);
    else if (mh.msg_flags & MSG_TRUNC)
        fail(R, "MSG_TRUNC set on a reply that fit");
    else { printf("%s: %zd bytes over 2 iovecs from %s\n", R, mn, fs); pass(R); }
}

/* Build a DNS A query for name; returns its length. */
static int dns_query(uint8_t *q, uint16_t id, const char *name) {
    int n = 0;
    q[n++] = id >> 8; q[n++] = id; q[n++] = 0x01; q[n++] = 0x00; /* RD */
    q[n++] = 0; q[n++] = 1; memset(q + n, 0, 6); n += 6;           /* QD=1 */
    const char *p = name;
    while (*p) {
        const char *dot = strchr(p, '.');
        int l = dot ? (int)(dot - p) : (int)strlen(p);
        q[n++] = (uint8_t)l; memcpy(q + n, p, l); n += l;
        p += l; if (*p == '.') p++;
    }
    q[n++] = 0; q[n++] = 0; q[n++] = 1; q[n++] = 0; q[n++] = 1;    /* A, IN */
    return n;
}

static int dns_ok(const uint8_t *r, ssize_t n, uint16_t id, int *ancount) {
    if (n < 12 || (uint16_t)(r[0] << 8 | r[1]) != id || !(r[2] & 0x80)) return 0;
    *ancount = r[6] << 8 | r[7];
    return (r[3] & 0x0f) == 0;
}

static void udp_dns_raw(const char *dns, const char *name) {
    const char *N = "udp_dns_raw";
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) { fail(N, "socket: %s", strerror(errno)); return; }
    struct sockaddr_in to = sin4(dns, 53);
    uint8_t q[300], r[1500];
    uint16_t id = (uint16_t)(getpid() * 31 + 7);
    int ql = dns_query(q, id, name);
    for (int attempt = 0; attempt < 3; attempt++) {
        if (sendto(fd, q, ql, 0, (struct sockaddr *)&to, sizeof to) != ql) { fail(N, "sendto: %s", strerror(errno)); close(fd); return; }
        long long end = now_ms() + 2000;
        while (now_ms() < end) {
            struct pollfd pfd = { fd, POLLIN, 0 };
            if (poll(&pfd, 1, (int)(end - now_ms())) <= 0) continue;
            struct sockaddr_in from; socklen_t fl = sizeof from;
            ssize_t n = recvfrom(fd, r, sizeof r, MSG_DONTWAIT, (struct sockaddr *)&from, &fl);
            int an = 0;
            if (dns_ok(r, n, id, &an)) {
                printf("%s: %s via %s: %d answers, %zd bytes\n", N, name, dns, an, n);
                if (an > 0) pass(N); else fail(N, "no answers");
                close(fd); return;
            }
        }
    }
    fail(N, "no reply from %s:53 in 3 x 2 s", dns);
    close(fd);
}

static void udp_getaddrinfo(const char *name) {
    const char *N = "udp_getaddrinfo";
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof hints);
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    long long t0 = now_ms();
    int r = getaddrinfo(name, "80", &hints, &res);
    if (r != 0) { fail(N, "getaddrinfo(%s): %s", name, gai_strerror(r)); return; }
    char ip[INET_ADDRSTRLEN] = "?";
    inet_ntop(AF_INET, &((struct sockaddr_in *)res->ai_addr)->sin_addr, ip, sizeof ip);
    printf("%s: %s -> %s in %lld ms\n", N, name, ip, now_ms() - t0);
    freeaddrinfo(res);
    pass(N);
}

/* connect with a deadline: nonblocking connect + poll(POLLOUT) + SO_ERROR. */
static int tcp_connect(const char *ip, uint16_t port, int ms, char *err, size_t errn) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) { snprintf(err, errn, "socket: %s", strerror(errno)); return -1; }
    fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK);
    struct sockaddr_in to = sin4(ip, port);
    if (connect(fd, (struct sockaddr *)&to, sizeof to) < 0 && errno != EINPROGRESS) {
        snprintf(err, errn, "connect: %s", strerror(errno)); close(fd); return -1;
    }
    struct pollfd pfd = { fd, POLLOUT, 0 };
    if (poll(&pfd, 1, ms) <= 0) { snprintf(err, errn, "connect timed out after %d ms", ms); close(fd); return -1; }
    int so = 0; socklen_t sl = sizeof so;
    getsockopt(fd, SOL_SOCKET, SO_ERROR, &so, &sl);
    if (so) { snprintf(err, errn, "connect: %s", strerror(so)); close(fd); return -1; }
    return fd;
}

/* Read until `want` bytes or EOF or deadline. */
static ssize_t read_some(int fd, uint8_t *b, size_t want, int ms) {
    size_t got = 0;
    long long end = now_ms() + ms;
    while (got < want && now_ms() < end) {
        struct pollfd pfd = { fd, POLLIN, 0 };
        if (poll(&pfd, 1, (int)(end - now_ms())) <= 0) continue;
        ssize_t n = recv(fd, b + got, want - got, MSG_DONTWAIT);
        if (n == 0) break;
        if (n < 0) { if (errno == EAGAIN || errno == EINTR) continue; return got ? (ssize_t)got : -1; }
        got += n;
    }
    return got;
}

static void tcp_dns(const char *dns, const char *name) {
    const char *N = "tcp_dns";
    char err[128];
    int fd = tcp_connect(dns, 53, 5000, err, sizeof err);
    if (fd < 0) { fail(N, "%s:53 %s", dns, err); return; }
    uint8_t q[302], r[2048];
    uint16_t id = (uint16_t)(getpid() * 17 + 3);
    int ql = dns_query(q + 2, id, name);
    q[0] = ql >> 8; q[1] = ql;
    if (send(fd, q, ql + 2, 0) != ql + 2) { fail(N, "send: %s", strerror(errno)); close(fd); return; }
    ssize_t n = read_some(fd, r, 2, 5000);
    int an = 0;
    if (n == 2) {
        int len = r[0] << 8 | r[1];
        if (len > (int)sizeof r) len = sizeof r;
        n = read_some(fd, r, len, 5000);
        if (n == len && dns_ok(r, n, id, &an) && an > 0) {
            printf("%s: %s via %s:53/tcp: %d answers\n", N, name, dns, an);
            pass(N); close(fd); return;
        }
    }
    fail(N, "bad/no answer (n=%zd an=%d)", n, an);
    close(fd);
}

static void tcp_http(const char *hostport) {
    const char *N = "tcp_http";
    if (!hostport) { skip(N, "(no -t IP:PORT)"); return; }
    char ip[64]; int port = 80;
    snprintf(ip, sizeof ip, "%s", hostport);
    char *c = strchr(ip, ':');
    if (c) { *c = 0; port = atoi(c + 1); }
    char err[128];
    int fd = tcp_connect(ip, (uint16_t)port, 5000, err, sizeof err);
    if (fd < 0) { fail(N, "%s:%d %s", ip, port, err); return; }
    char req[160];
    int rl = snprintf(req, sizeof req, "GET / HTTP/1.0\r\nHost: %s\r\nConnection: close\r\n\r\n", ip);
    if (send(fd, req, rl, 0) != rl) { fail(N, "send: %s", strerror(errno)); close(fd); return; }
    /* Drain to EOF: proves FIN delivery as well as data. */
    static uint8_t body[1 << 20];
    long long t0 = now_ms();
    ssize_t total = read_some(fd, body, sizeof body, 10000);
    close(fd);
    if (total >= 12 && memcmp(body, "HTTP/1.", 7) == 0) {
        char line[64]; int i = 0;
        while (i < total && i < 63 && body[i] != '\r' && body[i] != '\n') { line[i] = body[i]; i++; }
        line[i] = 0;
        printf("%s: %s:%d \"%s\", %zd bytes in %lld ms\n", N, ip, port, line, total, now_ms() - t0);
        pass(N);
    } else fail(N, "no HTTP status line (%zd bytes)", total);
}


static uint16_t local_port(int fd);
#ifndef MSG_NOSIGNAL
#define MSG_NOSIGNAL 0
#endif

static void tcp_shutdown(void) {
    const char *N = "tcp_shutdown";
    int l = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = sin4("127.0.0.1", 0);
    if (l < 0 || bind(l, (struct sockaddr *)&a, sizeof a) < 0 || listen(l, 4) < 0) {
        fail(N, "listener: %s", strerror(errno)); if (l >= 0) close(l); return;
    }
    /* A listener stops listening (Linux tcp_disconnect); one of its own, l is still needed. */
    int l2 = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a2 = sin4("127.0.0.1", 0);
    if (l2 < 0 || bind(l2, (struct sockaddr *)&a2, sizeof a2) < 0 || listen(l2, 4) < 0) {
        fail(N, "second listener: %s", strerror(errno)); if (l2 >= 0) close(l2); close(l); return;
    }
    int rl = shutdown(l2, SHUT_RDWR);
    errno = 0;
    int al = accept(l2, NULL, NULL), el = errno;
    if (al >= 0) close(al);
    close(l2);
    int u = socket(AF_INET, SOCK_STREAM, 0);
    errno = 0;
    int ru = shutdown(u, SHUT_WR), eu = errno;
    close(u);
    char err[128];
    int c = tcp_connect("127.0.0.1", local_port(l), 3000, err, sizeof err);
    if (c < 0) { fail(N, "connect: %s", err); close(l); return; }
    struct pollfd p = { l, POLLIN, 0 };
    poll(&p, 1, 2000);
    int s = accept(l, NULL, NULL);
    if (s < 0) { fail(N, "accept: %s", strerror(errno)); close(c); close(l); return; }
    int ok = send(c, "ping", 4, 0) == 4 && shutdown(c, SHUT_WR) == 0;
    uint8_t b[16];
    ssize_t n1 = read_some(s, b, sizeof b, 3000);   /* "ping", then EOF */
    int srv_ok = n1 == 4 && memcmp(b, "ping", 4) == 0
                 && recv(s, b + 4, 1, MSG_DONTWAIT) == 0;   /* EOF, not EAGAIN */
    ssize_t w = send(s, "pong", 4, 0);
    close(s);
    ssize_t n2 = read_some(c, b, sizeof b, 3000);
    signal(SIGPIPE, SIG_IGN);
    errno = 0;
    ssize_t wc = send(c, "x", 1, MSG_NOSIGNAL), ew = errno;
    signal(SIGPIPE, SIG_DFL);
    close(c); close(l);
    if (!ok) fail(N, "send/shutdown(SHUT_WR) on the client: %s", strerror(errno));
    else if (!srv_ok) fail(N, "server read %zd bytes before EOF (want \"ping\" then EOF)", n1);
    else if (w != 4 || n2 != 4 || memcmp(b, "pong", 4) != 0) fail(N, "reply after SHUT_WR: sent %zd, client read %zd", w, n2);
    else if (wc >= 0 || ew != EPIPE) fail(N, "send after SHUT_WR = %zd errno %s (want EPIPE)", wc, strerror((int)ew));
    else if (rl != 0 || al >= 0 || el != EINVAL) fail(N, "shutdown(listener) = %d, accept then %d errno %s (want 0, EINVAL)", rl, al, strerror(el));
    else if (ru == 0 || eu != ENOTCONN) fail(N, "shutdown(unconnected) = %d errno %s (want ENOTCONN)", ru, strerror(eu));
    else { printf("%s: half-close both ways, a listener stops, ENOTCONN on unconnected\n", N); pass(N); }
}

/* A process killed while it holds the last copy of an accepted socket must
 * close it: the peer reads EOF.  threads=1 adds a sleeping second thread
 * (like the tokio workers of sshd -R). */
static void *kc_sleeper(void *a) { (void)a; for (;;) sleep(1000); return NULL; }
static void *kc_epoller(void *a) {
    int ep = *(int *)a;
    struct epoll_event ev[4];
    for (;;) epoll_wait(ep, ev, 4, -1);
    return NULL;
}

static void tcp_kill_closes_one(const char *N, int threads, int sig) {
    /* threads: 0 none, 1 sleeping thread, 2 thread blocked in epoll_wait on the socket */
    int l = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = sin4("127.0.0.1", 0);
    if (l < 0 || bind(l, (struct sockaddr *)&a, sizeof a) < 0 || listen(l, 4) < 0) {
        fail(N, "listener: %s", strerror(errno)); if (l >= 0) close(l); return;
    }
    char err[128];
    int c = tcp_connect("127.0.0.1", local_port(l), 3000, err, sizeof err);
    if (c < 0) { fail(N, "connect: %s", err); close(l); return; }
    struct pollfd p = { l, POLLIN, 0 };
    poll(&p, 1, 2000);
    int s = accept(l, NULL, NULL);
    if (s < 0) { fail(N, "accept: %s", strerror(errno)); close(c); close(l); return; }
    int rp[2];
    if (pipe(rp) < 0) { fail(N, "pipe"); return; }
    pid_t pid = fork();
    if (pid == 0) {
        close(c); close(l); close(rp[0]);
        if (threads == 2) {
            static int ep;
            ep = epoll_create1(0);
            struct epoll_event e = { .events = EPOLLIN | EPOLLOUT | EPOLLET, .data.fd = s };
            epoll_ctl(ep, EPOLL_CTL_ADD, s, &e);
            pthread_t t; pthread_create(&t, NULL, kc_epoller, &ep);
        } else if (threads) { pthread_t t; pthread_create(&t, NULL, kc_sleeper, NULL); }
        (void)!write(rp[1], "r", 1);
        for (;;) sleep(1000);
    }
    close(s); close(rp[1]);
    char b[4];
    (void)!read(rp[0], b, 1);
    close(rp[0]);
    usleep(200000);
    kill(pid, sig);
    waitpid(pid, NULL, 0);
    struct pollfd pc = { c, POLLIN, 0 };
    int pr = poll(&pc, 1, 5000);
    ssize_t n = pr > 0 ? recv(c, b, 1, MSG_DONTWAIT) : -2;
    close(c); close(l);
    if (n == 0) { printf("%s: peer read EOF after the holder was killed\n", N); pass(N); }
    else fail(N, "no EOF within 5 s of killing the process holding the accepted socket (poll=%d recv=%zd)", pr, n);
}

static void tcp_kill_closes(void) {
    tcp_kill_closes_one("tcp_kill_closes", 0, SIGKILL);
    tcp_kill_closes_one("tcp_kill_closes_mt", 1, SIGKILL);
    tcp_kill_closes_one("tcp_segv_closes_mt", 1, SIGSEGV);
    tcp_kill_closes_one("tcp_kill_closes_epoll", 2, SIGKILL);
    tcp_kill_closes_one("tcp_segv_closes_epoll", 2, SIGSEGV);
}

/* Linux owns all of 127.0.0.0/8 on lo: TCP and UDP to 127.0.0.3/.5 work. */
static void lo_slash8(void) {
    const char *N = "lo_slash8";
    int l = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = sin4("127.0.0.3", 0);
    if (l < 0 || bind(l, (struct sockaddr *)&a, sizeof a) < 0 || listen(l, 4) < 0) {
        fail(N, "tcp listener on 127.0.0.3: %s", strerror(errno)); if (l >= 0) close(l); return;
    }
    char err[128];
    int c = tcp_connect("127.0.0.3", local_port(l), 3000, err, sizeof err);
    if (c < 0) { fail(N, "tcp connect 127.0.0.3: %s", err); close(l); return; }
    struct pollfd p = { l, POLLIN, 0 };
    poll(&p, 1, 2000);
    int s = accept(l, NULL, NULL);
    int ok = s >= 0 && send(c, "hi", 2, 0) == 2;
    uint8_t b[8];
    ssize_t n = ok ? read_some(s, b, sizeof b, 3000) : -1;
    if (s >= 0) close(s);
    close(c); close(l);
    if (n != 2) { fail(N, "tcp 127.0.0.3: accept/echo n=%zd", n); return; }

    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in ua = sin4("127.0.0.5", 0);
    socklen_t ul = sizeof ua;
    if (u < 0 || bind(u, (struct sockaddr *)&ua, sizeof ua) < 0 || getsockname(u, (struct sockaddr *)&ua, &ul) < 0) {
        fail(N, "udp bind 127.0.0.5: %s", strerror(errno)); if (u >= 0) close(u); return;
    }
    int t = socket(AF_INET, SOCK_DGRAM, 0);
    if (t < 0 || sendto(t, "dg", 2, 0, (struct sockaddr *)&ua, sizeof ua) != 2) {
        fail(N, "udp sendto 127.0.0.5: %s", strerror(errno)); if (t >= 0) close(t); close(u); return;
    }
    struct pollfd pu = { u, POLLIN, 0 };
    poll(&pu, 1, 2000);
    ssize_t un = recv(u, b, sizeof b, MSG_DONTWAIT);
    close(t); close(u);
    if (un != 2) fail(N, "udp 127.0.0.5: recv %zd (%s)", un, strerror(errno));
    else { printf("%s: tcp 127.0.0.3 and udp 127.0.0.5 work\n", N); pass(N); }
}

/* A UDP server on INADDR_ANY with datagrams waiting on two interfaces: a burst over loopback that
 * fits Linux's default receive buffer arrives whole, the datagram from the network gets its turn
 * inside it, and recv() returns what MSG_PEEK showed. */
static void udp_any_two_links(const char *dns, const char *name) {
    const char *N = "udp_any_two_links";
    enum { BURST = 200 };
    if (!strncmp(dns, "127.", 4)) { skip(N, "(the name server is local)"); return; }
    int s = socket(AF_INET, SOCK_DGRAM, 0), c = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in any = sin4("0.0.0.0", 0), to = sin4("127.0.0.1", 0), ns = sin4(dns, 53);
    /* A chosen port, not port 0: only that is a server on every interface. */
    int bound = 0;
    for (int i = 0; i < 50 && s >= 0 && !bound; i++) {
        any.sin_port = to.sin_port = htons((uint16_t)(20000 + (getpid() + i * 37) % 10000));
        bound = bind(s, (struct sockaddr *)&any, sizeof any) == 0;
    }
    if (!bound || c < 0) { fail(N, "socket/bind: %s", strerror(errno)); close(s); close(c); return; }
    struct pollfd p = { s, POLLIN, 0 };
    uint8_t b[1500], k[1500], q[300];
    /* The server is busy on loopback. */
    for (int i = 0; i < 3; i++) {
        if (sendto(c, "warm", 4, 0, (struct sockaddr *)&to, sizeof to) != 4 || poll(&p, 1, 2000) != 1 || recv(s, b, sizeof b, 0) != 4) {
            fail(N, "loopback datagram %d: %s", i, strerror(errno)); close(s); close(c); return;
        }
    }
    uint16_t id = (uint16_t)(getpid() * 17 + 3);
    int ql = dns_query(q, id, name);
    if (sendto(s, q, ql, 0, (struct sockaddr *)&ns, sizeof ns) != ql || poll(&p, 1, 3000) != 1) {
        skip(N, "(no answer from the name server)"); close(s); close(c); return;
    }
    for (uint32_t i = 0; i < BURST; i++) {
        if (sendto(c, &i, 4, 0, (struct sockaddr *)&to, sizeof to) != 4) { fail(N, "send %u: %s", i, strerror(errno)); close(s); close(c); return; }
    }
    int got = 0, dnsat = -1, ordered = 1, peeked = 1;
    for (int i = 0; i < BURST + 8 && poll(&p, 1, 500) == 1; i++) {
        ssize_t kn = recv(s, k, sizeof k, MSG_PEEK | MSG_DONTWAIT), n = recv(s, b, sizeof b, MSG_DONTWAIT);
        if (n < 0) break;
        if (kn != n || memcmp(k, b, (size_t)n)) peeked = 0;
        if (n == 4) { uint32_t v; memcpy(&v, b, 4); if (v != (uint32_t)got) ordered = 0; got++; }
        else if (n >= 12 && (uint16_t)(b[0] << 8 | b[1]) == id && dnsat < 0) dnsat = i;
    }
    close(s); close(c);
    if (got != BURST) fail(N, "%d of %d loopback datagrams", got, BURST);
    else if (!ordered) fail(N, "loopback datagrams out of order");
    else if (!peeked) fail(N, "recv returned another datagram than MSG_PEEK");
    else if (dnsat < 0) fail(N, "the datagram from the network was not received");
    else if (dnsat >= BURST) fail(N, "the datagram from the network came after the whole burst");
    else { printf("%s: network datagram at %d of %d\n", N, dnsat, BURST); pass(N); }
}

/* close() right after sendto must still deliver the queued raw ICMP packet. */
static void raw_close_delivers(void) {
    const char *N = "raw_close_delivers";
    int r = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    if (r < 0) {
        if (errno == EPERM && geteuid() != 0) { skip(N, "(not root)"); return; }
        fail(N, "socket: %s", strerror(errno)); return;
    }
    int t = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    if (t < 0) { fail(N, "socket2: %s", strerror(errno)); close(r); return; }
    /* The raw socket is created by its first sendto and sees only the echo
     * replies of its ident, so an observer sends first with the same ident. */
    struct sockaddr_in to = sin4("127.0.0.1", 0);
    uint16_t ident = (uint16_t)(getpid() ^ 0x5a00), seq = 0x5a5a;
    if (send_echo(r, &to, ident, 1) < 0 || !wait_reply(r, 1, 2000)) {
        fail(N, "observer echo to 127.0.0.1: %s", strerror(errno)); close(t); close(r); return;
    }
    if (send_echo(t, &to, ident, seq) < 0) { fail(N, "sendto: %s", strerror(errno)); close(t); close(r); return; }
    close(t);
    int got = wait_reply(r, seq, 2000);
    close(r);
    if (got) pass(N); else fail(N, "echo sent, then close()d: reply never arrived");
}

#ifndef SO_PROTOCOL
#define SO_PROTOCOL 0x1022 /* macOS spelling */
#endif

static void icmp_sockopt(void) {
    const char *N = "icmp_sockopt";
    int fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    if (fd < 0) { fail(N, "socket: %s", strerror(errno)); return; }
    int ty = -1, pr = -1;
    socklen_t l1 = sizeof ty, l2 = sizeof pr;
    int r1 = getsockopt(fd, SOL_SOCKET, SO_TYPE, &ty, &l1);
    int r2 = getsockopt(fd, SOL_SOCKET, SO_PROTOCOL, &pr, &l2);
    close(fd);
    if (r1 || r2 || ty != SOCK_DGRAM || pr != IPPROTO_ICMP)
        fail(N, "SO_TYPE %d (rc %d), SO_PROTOCOL %d (rc %d); want %d, %d", ty, r1, pr, r2, SOCK_DGRAM, IPPROTO_ICMP);
    else pass(N);
}

/* ---- TCP options -------------------------------------------------------- */

#ifndef TCP_KEEPIDLE
#define TCP_KEEPIDLE TCP_KEEPALIVE /* macOS spelling */
#endif

/* getsockopt of an int; -2 if the kernel did not report optlen 4. */
static int geti(int fd, int lvl, int opt, int *v) {
    socklen_t l = sizeof *v;
    *v = -1;
    int r = getsockopt(fd, lvl, opt, v, &l);
    if (r == 0 && l != sizeof(int)) return -2;
    return r;
}

static int seti(int fd, int lvl, int opt, int v) { return setsockopt(fd, lvl, opt, &v, sizeof v); }

/* A boolean option reads back as 1 on Linux; BSD returns the flag bit. */
#ifdef __APPLE__
#define ON(v) ((v) > 0)
#else
#define ON(v) ((v) == 1)
#endif

/* A listener on 127.0.0.1 and an ephemeral port; `pre` runs before bind. */
static int lo_listen(void (*pre)(int)) {
    int l = socket(AF_INET, SOCK_STREAM, 0);
    if (l < 0) return -1;
    if (pre) pre(l);
    struct sockaddr_in a = sin4("127.0.0.1", 0);
    if (bind(l, (struct sockaddr *)&a, sizeof a) < 0 || listen(l, 4) < 0) { close(l); return -1; }
    return l;
}

/* Blocking connect of `c` to listener `l`, then accept. Returns the accepted
 * fd or -1. */
static int lo_connect_accept(int l, int c) {
    struct sockaddr_in to = sin4("127.0.0.1", local_port(l));
    if (connect(c, (struct sockaddr *)&to, sizeof to) < 0) return -1;
    struct pollfd p = { l, POLLIN, 0 };
    if (poll(&p, 1, 3000) <= 0) return -1;
    return accept(l, NULL, NULL);
}

static void set_nodelay_keepalive(int fd) {
    seti(fd, IPPROTO_TCP, TCP_NODELAY, 1);
    seti(fd, SOL_SOCKET, SO_KEEPALIVE, 1);
}

/* setsockopt AND getsockopt of `lvl/opt` on `fd` fail with `want`. */
static int both_fail(int fd, int lvl, int opt, int want, char *why, size_t n, const char *what) {
    int v;
    errno = 0;
    int rs = seti(fd, lvl, opt, 1), es = errno;
    errno = 0;
    int rg = geti(fd, lvl, opt, &v), eg = errno;
#ifdef __APPLE__
    (void)want;   /* BSD answers differently; any error will do */
    if (rs < 0 && rg < 0) return 1;
#else
    if (rs < 0 && es == want && rg < 0 && eg == want) return 1;
#endif
    snprintf(why, n, "%s: set %d (%s), get %d (%s); want -1 (%s)", what,
             rs, strerror(es), rg, strerror(eg), strerror(want));
    return 0;
}

static void tcp_nodelay(void) {
    const char *N = "tcp_nodelay";
    char why[200] = "";
    int v, ok = 1;
#define CHECK(cond, ...) do { if (ok && !(cond)) { snprintf(why, sizeof why, __VA_ARGS__); ok = 0; } } while (0)
    int l = lo_listen(set_nodelay_keepalive);
    if (l < 0) { fail(N, "listener: %s", strerror(errno)); return; }
    CHECK(geti(l, IPPROTO_TCP, TCP_NODELAY, &v) == 0 && ON(v), "listener NODELAY reads %d after set (want 1)", v);
    CHECK(geti(l, SOL_SOCKET, SO_KEEPALIVE, &v) == 0 && ON(v), "listener SO_KEEPALIVE reads %d after set (want 1)", v);

    int c = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(geti(c, IPPROTO_TCP, TCP_NODELAY, &v) == 0 && v == 0, "fresh socket NODELAY %d (want 0, Nagle on)", v);
    CHECK(seti(c, IPPROTO_TCP, TCP_NODELAY, 1) == 0, "set NODELAY before connect: %s", strerror(errno));
    CHECK(geti(c, IPPROTO_TCP, TCP_NODELAY, &v) == 0 && ON(v), "NODELAY before connect reads %d (want 1)", v);
    int s = lo_connect_accept(l, c);
    CHECK(s >= 0, "connect/accept: %s", strerror(errno));
    CHECK(geti(c, IPPROTO_TCP, TCP_NODELAY, &v) == 0 && ON(v), "NODELAY after connect reads %d (want 1)", v);
    CHECK(geti(c, SOL_SOCKET, SO_KEEPALIVE, &v) == 0 && v == 0, "client SO_KEEPALIVE %d (never set, want 0)", v);
    if (s >= 0) {
        CHECK(geti(s, IPPROTO_TCP, TCP_NODELAY, &v) == 0 && ON(v), "accepted socket NODELAY %d (want 1, inherited)", v);
        CHECK(geti(s, SOL_SOCKET, SO_KEEPALIVE, &v) == 0 && ON(v), "accepted socket SO_KEEPALIVE %d (want 1, inherited)", v);
        CHECK(seti(s, IPPROTO_TCP, TCP_NODELAY, 0) == 0 && geti(s, IPPROTO_TCP, TCP_NODELAY, &v) == 0 && v == 0,
              "connected socket NODELAY reads %d after clearing (want 0)", v);
        CHECK(seti(s, IPPROTO_TCP, TCP_NODELAY, 7) == 0 && geti(s, IPPROTO_TCP, TCP_NODELAY, &v) == 0 && ON(v),
              "NODELAY set to 7 reads %d (want 1)", v);
        uint8_t b[4];
        CHECK(send(c, "nd", 2, 0) == 2 && read_some(s, b, 2, 3000) == 2 && memcmp(b, "nd", 2) == 0,
              "data does not flow after the option changes");
        int sv = 1;
        errno = 0;
        CHECK(setsockopt(c, IPPROTO_TCP, TCP_NODELAY, &sv, 2) < 0 && errno == EINVAL,
              "NODELAY with optlen 2 is not EINVAL (%s)", strerror(errno));
        close(s);
    }
    close(c); close(l);

    int u = socket(AF_INET, SOCK_DGRAM, 0);
    if (ok && !both_fail(u, IPPROTO_TCP, TCP_NODELAY, ENOPROTOOPT, why, sizeof why, "UDP")) ok = 0;
    close(u);
    int x = socket(AF_UNIX, SOCK_STREAM, 0);
    if (ok && !both_fail(x, IPPROTO_TCP, TCP_NODELAY, EOPNOTSUPP, why, sizeof why, "AF_UNIX")) ok = 0;
    close(x);
    if (ok) { printf("%s: set/get before and after connect, inherited on accept, ENOPROTOOPT/EOPNOTSUPP off TCP\n", N); pass(N); }
    else fail(N, "%s", why);
}

static long long now_us(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (long long)t.tv_sec * 1000000 + t.tv_nsec / 1000;
}

/* Average microseconds of `rounds` write(1) write(1) / read-2-reply-1 / read(1)
 * exchanges with the client's TCP_NODELAY = `nodelay`; -1 on error. */
static long long pingpong_us(int nodelay, int rounds) {
    int l = lo_listen(NULL);
    if (l < 0) return -1;
    int c = socket(AF_INET, SOCK_STREAM, 0);
    seti(c, IPPROTO_TCP, TCP_NODELAY, nodelay);
    int s = lo_connect_accept(l, c);
    long long total = -1;
    if (s >= 0) {
        uint8_t b[4];
        long long t0 = now_us();
        int i;
        for (i = 0; i < rounds; i++) {
            if (send(c, "a", 1, 0) != 1 || send(c, "b", 1, 0) != 1) break;
            if (read_some(s, b, 2, 3000) != 2) break;
            if (send(s, "r", 1, 0) != 1 || read_some(c, b, 1, 3000) != 1) break;
        }
        if (i == rounds) total = (now_us() - t0) / rounds;
        close(s);
    }
    close(c); close(l);
    return total;
}

static long long dev_tx_packets(const char *ifname);

/* Packets the NIC sent while a TCP connection to dns:53 with TCP_NODELAY =
 * `nodelay` wrote a 2-byte DNS length prefix and then 40 single bytes 2 ms
 * apart (the server keeps waiting for the rest of the "message"). Nagle
 * keeps one small segment in flight; NODELAY sends whatever is buffered at
 * every transmit opportunity. -1 on error. */
static long long small_write_packets(const char *dns, const char *ifn, int nodelay) {
    char err[128];
    int fd = tcp_connect(dns, 53, 5000, err, sizeof err);
    if (fd < 0) return -1;
    seti(fd, IPPROTO_TCP, TCP_NODELAY, nodelay);
    usleep(100000);
    long long tx0 = dev_tx_packets(ifn);
    send(fd, "\x04\x00", 2, 0);
    for (int i = 0; i < 40; i++) { send(fd, "x", 1, 0); usleep(2000); }
    usleep(200000);
    long long d = dev_tx_packets(ifn) - tx0;
    close(fd);
    return tx0 < 0 ? -1 : d;
}

/* Informational: what TCP_NODELAY changes here. Over 127.0.0.1 every
 * exchange is quantised by the net daemon's 10 ms poll, so a write-write-read
 * round costs the same with and without Nagle; over the NIC the segment
 * count of a small-write burst shows the option reaching the wire. */
static void tcp_nodelay_latency(const char *dns, const char *ifn) {
    const char *N = "tcp_nodelay_latency";
    const int R = 20;
    pingpong_us(1, 4);                       /* warm up */
    long long nagle = pingpong_us(0, R), nd = pingpong_us(1, R);
    long long pn = small_write_packets(dns, ifn, 0), pd = small_write_packets(dns, ifn, 1);
    printf("%s: 127.0.0.1 write-write-read: Nagle %lld us/round, NODELAY %lld us/round; "
           "%s:53 2+40 small writes: Nagle %lld packets, NODELAY %lld packets\n", N, nagle, nd, dns, pn, pd);
    skip(N, "(informational)");
}

static void tcp_keepalive_probes(const char *dns, const char *ifn);

static void tcp_keepalive(void) {
    const char *N = "tcp_keepalive";
    char why[200] = "";
    int v, ok = 1;
    int t = socket(AF_INET, SOCK_STREAM, 0);
    int d[4];
    geti(t, SOL_SOCKET, SO_KEEPALIVE, &d[0]);
    geti(t, IPPROTO_TCP, TCP_KEEPIDLE, &d[1]);
    geti(t, IPPROTO_TCP, TCP_KEEPINTVL, &d[2]);
    geti(t, IPPROTO_TCP, TCP_KEEPCNT, &d[3]);
#ifndef __APPLE__
    CHECK(d[0] == 0 && d[1] == 7200 && d[2] == 75 && d[3] == 9,
          "defaults keepalive/idle/intvl/cnt = %d/%d/%d/%d (want 0/7200/75/9)", d[0], d[1], d[2], d[3]);
#endif
    CHECK(seti(t, SOL_SOCKET, SO_KEEPALIVE, 1) == 0 && seti(t, IPPROTO_TCP, TCP_KEEPIDLE, 30) == 0
          && seti(t, IPPROTO_TCP, TCP_KEEPINTVL, 10) == 0 && seti(t, IPPROTO_TCP, TCP_KEEPCNT, 4) == 0,
          "set keepalive options: %s", strerror(errno));
    geti(t, SOL_SOCKET, SO_KEEPALIVE, &d[0]);
    geti(t, IPPROTO_TCP, TCP_KEEPIDLE, &d[1]);
    geti(t, IPPROTO_TCP, TCP_KEEPINTVL, &d[2]);
    geti(t, IPPROTO_TCP, TCP_KEEPCNT, &d[3]);
    CHECK(ON(d[0]) && d[1] == 30 && d[2] == 10 && d[3] == 4,
          "read back keepalive/idle/intvl/cnt = %d/%d/%d/%d (want 1/30/10/4)", d[0], d[1], d[2], d[3]);
#ifndef __APPLE__ /* Darwin takes 0 and 128 */
    errno = 0;
    CHECK(seti(t, IPPROTO_TCP, TCP_KEEPIDLE, 0) < 0 && errno == EINVAL, "KEEPIDLE 0 not EINVAL (%s)", strerror(errno));
    errno = 0;
    CHECK(seti(t, IPPROTO_TCP, TCP_KEEPCNT, 128) < 0 && errno == EINVAL, "KEEPCNT 128 not EINVAL (%s)", strerror(errno));
    CHECK(geti(t, IPPROTO_TCP, TCP_KEEPIDLE, &v) == 0 && v == 30, "KEEPIDLE %d after a rejected set (want 30)", v);
#endif
    CHECK(seti(t, SOL_SOCKET, SO_KEEPALIVE, 0) == 0 && geti(t, SOL_SOCKET, SO_KEEPALIVE, &v) == 0 && v == 0,
          "SO_KEEPALIVE reads %d after clearing (want 0)", v);
    close(t);

    /* SO_KEEPALIVE is a SOL_SOCKET flag: any socket takes it. */
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(seti(u, SOL_SOCKET, SO_KEEPALIVE, 1) == 0 && geti(u, SOL_SOCKET, SO_KEEPALIVE, &v) == 0 && ON(v),
          "UDP SO_KEEPALIVE reads %d (want 1)", v);
    if (ok && !both_fail(u, IPPROTO_TCP, TCP_KEEPIDLE, ENOPROTOOPT, why, sizeof why, "UDP KEEPIDLE")) ok = 0;
    close(u);
    int x = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(seti(x, SOL_SOCKET, SO_KEEPALIVE, 1) == 0 && geti(x, SOL_SOCKET, SO_KEEPALIVE, &v) == 0 && ON(v),
          "AF_UNIX SO_KEEPALIVE reads %d (want 1)", v);
    close(x);

    /* An idle connection whose keepalive deadline (idle + intvl * cnt = 3 s)
     * passes twice over: the probes must be answered and must reset it. */
    if (ok) {
        int l = lo_listen(NULL);
        int c = socket(AF_INET, SOCK_STREAM, 0);
        seti(c, SOL_SOCKET, SO_KEEPALIVE, 1);
        seti(c, IPPROTO_TCP, TCP_KEEPIDLE, 1);
        seti(c, IPPROTO_TCP, TCP_KEEPINTVL, 1);
        seti(c, IPPROTO_TCP, TCP_KEEPCNT, 2);
        int s = l >= 0 ? lo_connect_accept(l, c) : -1;
        CHECK(s >= 0, "keepalive connection: %s", strerror(errno));
        if (s >= 0) {
            uint8_t b[4];
            CHECK(send(c, "hi", 2, 0) == 2 && read_some(s, b, 2, 3000) == 2, "first exchange failed");
            sleep(6);
            struct pollfd p = { c, POLLIN | POLLOUT, 0 };
            poll(&p, 1, 0);
            int so = 0; socklen_t sl = sizeof so;
            getsockopt(c, SOL_SOCKET, SO_ERROR, &so, &sl);
            CHECK(!(p.revents & (POLLHUP | POLLERR)) && so == 0,
                  "idle keepalive connection died (revents 0x%x, SO_ERROR %s)", p.revents, strerror(so));
            signal(SIGPIPE, SIG_IGN);
            CHECK(send(c, "a", 1, MSG_NOSIGNAL) == 1 && read_some(s, b, 1, 3000) == 1
                  && send(s, "b", 1, MSG_NOSIGNAL) == 1 && read_some(c, b, 1, 3000) == 1,
                  "no data both ways after 6 s idle with keepalive (connection timed out)");
            signal(SIGPIPE, SIG_DFL);
            close(s);
        }
        close(c);
        if (l >= 0) close(l);
    }
#undef CHECK
    if (ok) { printf("%s: defaults, round trip, EINVAL, UDP/AF_UNIX, idle 6 s with 3 s deadline alive\n", N); pass(N); }
    else fail(N, "%s", why);
}

/* Packets the NIC sent while a connection to dns:53 sat idle for 4 s, with
 * or without keepalive (idle=1 intvl=1 cnt=5). -1 on error. */
static long long idle_packets(const char *dns, const char *ifn, int ka) {
    char err[128];
    int fd = tcp_connect(dns, 53, 5000, err, sizeof err);
    if (fd < 0) return -1;
    send(fd, "\x00\x40", 2, 0);      /* half a DNS message: the server waits */
    usleep(300000);
    if (ka) {
        seti(fd, IPPROTO_TCP, TCP_KEEPIDLE, 1);
        seti(fd, IPPROTO_TCP, TCP_KEEPINTVL, 1);
        seti(fd, IPPROTO_TCP, TCP_KEEPCNT, 5);
        seti(fd, SOL_SOCKET, SO_KEEPALIVE, 1);
    }
    long long tx0 = dev_tx_packets(ifn);
    sleep(4);
    long long d = dev_tx_packets(ifn) - tx0;
    close(fd);
    return tx0 < 0 ? -1 : d;
}

/* SO_KEEPALIVE on a connected socket puts probes on the wire: an idle
 * connection to the DNS server with a 1 s keepalive sends several packets in
 * 4 s, one without keepalive sends (next to) none. */
static void tcp_keepalive_probes(const char *dns, const char *ifn) {
    const char *N = "tcp_keepalive_probes";
    long long ctl = idle_packets(dns, ifn, 0), ka = idle_packets(dns, ifn, 1);
    if (ctl < 0 || ka < 0) { fail(N, "%s:53 connection or /proc/net/dev %s failed (%lld, %lld)", dns, ifn, ctl, ka); return; }
    printf("%s: idle 4 s on %s:53: %lld packets without keepalive, %lld with a 1 s keepalive\n", N, dns, ctl, ka);
    if (ka >= 3 && ka >= ctl + 3) pass(N);
    else fail(N, "keepalive sent %lld packets in 4 s idle (control %lld); want >= 3 more", ka, ctl);
}

/* ---- /proc/net ---------------------------------------------------------- */

/* Run the shipped /bin/ping (musl-linked, SOCK_RAW as root) against the
 * gateway: it must parse the replies the kernel hands it, and the C runtime
 * must not write anything of its own to stderr. */
static void ping_tool(const char *gw) {
    const char *N = "ping_tool";
    if (access("/bin/ping", X_OK) != 0) { skip(N, "(no /bin/ping)"); return; }
    int out[2], err[2];
    if (pipe(out) || pipe(err)) { fail(N, "pipe: %s", strerror(errno)); return; }
    pid_t pid = fork();
    if (pid < 0) { fail(N, "fork: %s", strerror(errno)); return; }
    if (pid == 0) {
        dup2(out[1], 1); dup2(err[1], 2);
        close(out[0]); close(err[0]); close(out[1]); close(err[1]);
        execl("/bin/ping", "ping", "-c", "2", "-W", "2", gw, (char *)0);
        _exit(127);
    }
    close(out[1]); close(err[1]);
    char ob[2048], eb[512]; size_t on = 0, en = 0;
    struct pollfd p[2] = { { out[0], POLLIN, 0 }, { err[0], POLLIN, 0 } };
    int open_fds = 2;
    while (open_fds > 0 && poll(p, 2, 10000) > 0) {
        for (int i = 0; i < 2; i++) {
            if (p[i].fd < 0 || !(p[i].revents & (POLLIN | POLLHUP))) continue;
            char *b = i ? eb : ob; size_t *n = i ? &en : &on; size_t cap = i ? sizeof eb : sizeof ob;
            ssize_t r = read(p[i].fd, b + *n, cap - 1 - *n);
            if (r <= 0) { close(p[i].fd); p[i].fd = -1; open_fds--; } else *n += (size_t)r;
        }
    }
    ob[on] = 0; eb[en] = 0;
    for (int i = 0; i < 2; i++) if (p[i].fd >= 0) close(p[i].fd);
    int st = 0; waitpid(pid, &st, 0);
    if (en) { char *nl = strchr(eb, '\n'); if (nl) *nl = 0; fail(N, "stderr not empty: \"%.60s\"", eb); return; }
    if (!strstr(ob, " 2 received")) { char *s = strstr(ob, "packets transmitted"); fail(N, "%s", s ? s : "no statistics line"); return; }
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { fail(N, "exit status %d", st); return; }
    pass(N);
}

/* The default route as `route -n` reads it: Destination 0, flags UP|GATEWAY. */
static int default_route(char *gw, size_t gwn, char *ifname, size_t ifn) {
    FILE *f = fopen("/proc/net/route", "r");
    if (!f) return 0;
    char line[256];
    int ok = 0;
    if (!fgets(line, sizeof line, f)) { fclose(f); return 0; } /* header */
    while (fgets(line, sizeof line, f)) {
        char ifc[64];
        unsigned long dest, gate;
        unsigned flags;
        if (sscanf(line, "%63s %lx %lx %x", ifc, &dest, &gate, &flags) != 4) continue;
        if (dest != 0 || (flags & 3) != 3) continue;
        struct in_addr a;
        a.s_addr = (in_addr_t)gate; /* the file holds the network-order word */
        inet_ntop(AF_INET, &a, gw, gwn);
        snprintf(ifname, ifn, "%s", ifc);
        ok = 1;
        break;
    }
    fclose(f);
    return ok;
}

/* tx_packets of `ifname` from /proc/net/dev, -1 if absent. */
static long long dev_tx_packets(const char *ifname) {
    FILE *f = fopen("/proc/net/dev", "r");
    if (!f) return -1;
    char line[512];
    long long r = -1;
    while (fgets(line, sizeof line, f)) {
        char *c = strchr(line, ':');
        if (!c) continue;
        *c = 0;
        char *nm = line;
        while (*nm == ' ') nm++;
        if (strcmp(nm, ifname) != 0) continue;
        unsigned long long v[16];
        if (sscanf(c + 1, "%llu %llu %llu %llu %llu %llu %llu %llu %llu %llu",
                   &v[0], &v[1], &v[2], &v[3], &v[4], &v[5], &v[6], &v[7], &v[8], &v[9]) == 10)
            r = (long long)v[9];
        break;
    }
    fclose(f);
    return r;
}

/* Find a /proc/net/{tcp,udp} row: local 127.0.0.1:lport, remote port rport
 * (-1 = any), state st. Returns the row's uid or -1. */
static int find_inet_row(const char *file, unsigned lport, int rport, unsigned st) {
    FILE *f = fopen(file, "r");
    if (!f) return -1;
    char line[512];
    int uid = -1;
    if (fgets(line, sizeof line, f)) {
        while (fgets(line, sizeof line, f)) {
            unsigned sl, la, lp, ra, rp, s, u;
            unsigned long txq, rxq;
            unsigned tr; unsigned long when; unsigned retr;
            if (sscanf(line, " %u: %X:%X %X:%X %X %lX:%lX %X:%lX %X %u",
                       &sl, &la, &lp, &ra, &rp, &s, &txq, &rxq, &tr, &when, &retr, &u) != 12) continue;
            if (la == 0x0100007F && lp == lport && s == st && (rport < 0 || rp == (unsigned)rport)) {
                uid = (int)u;
                break;
            }
        }
    }
    fclose(f);
    return uid;
}

static uint16_t local_port(int fd) {
    struct sockaddr_in a;
    socklen_t l = sizeof a;
    if (getsockname(fd, (struct sockaddr *)&a, &l) < 0) return 0;
    return ntohs(a.sin_port);
}

static void proc_net_route(const char *gw, const char *ifname, int found) {
    const char *N = "proc_net_route";
    if (!found) { fail(N, "no UP|GATEWAY default route in /proc/net/route"); return; }
    printf("%s: default via %s dev %s\n", N, gw, ifname);
    pass(N);
}

static void proc_net_dev(const char *ifname, long long before) {
    const char *N = "proc_net_dev";
    if (!ifname[0]) { skip(N, "(no default route)"); return; }
    long long after = dev_tx_packets(ifname);
    if (before < 0 || after < 0) { fail(N, "%s not in /proc/net/dev", ifname); return; }
    if (after <= before) { fail(N, "%s tx_packets %lld -> %lld across the ICMP cases", ifname, before, after); return; }
    printf("%s: %s tx_packets %lld -> %lld\n", N, ifname, before, after);
    pass(N);
}

static void proc_net_tcp(void) {
    const char *N = "proc_net_tcp";
    int l = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = sin4("127.0.0.1", 0);
    if (l < 0 || bind(l, (struct sockaddr *)&a, sizeof a) < 0 || listen(l, 4) < 0) {
        fail(N, "listener: %s", strerror(errno)); if (l >= 0) close(l); return;
    }
    uint16_t port = local_port(l);
    int me = (int)geteuid();
    int u = find_inet_row("/proc/net/tcp", port, 0, 0x0A);
    if (u != me) { fail(N, "listener 127.0.0.1:%u st 0A: uid %d (want %d)", port, u, me); close(l); return; }
    int c = socket(AF_INET, SOCK_STREAM, 0);
    a = sin4("127.0.0.1", port);
    if (c < 0 || connect(c, (struct sockaddr *)&a, sizeof a) < 0) {
        fail(N, "connect: %s", strerror(errno)); if (c >= 0) close(c); close(l); return;
    }
    struct pollfd p = { l, POLLIN, 0 };
    poll(&p, 1, 2000);
    int s = accept(l, NULL, NULL);
    uint16_t cport = local_port(c);
    /* Established rows can lag the handshake by a stack poll: retry briefly. */
    int us = -1, uc = -1;
    for (int i = 0; i < 20 && (us != me || uc != me); i++) {
        us = find_inet_row("/proc/net/tcp", port, cport, 0x01);
        uc = find_inet_row("/proc/net/tcp", cport, port, 0x01);
        if (us != me || uc != me) usleep(50 * 1000);
    }
    if (s < 0) fail(N, "accept: %s", strerror(errno));
    else if (us != me || uc != me)
        fail(N, "established rows %u<->%u: server uid %d, client uid %d (want %d)", port, cport, us, uc, me);
    else { printf("%s: listen 127.0.0.1:%u, established %u<->%u\n", N, port, port, cport); pass(N); }
    if (s >= 0) close(s);
    close(c); close(l);
}

static void proc_net_udp(void) {
    const char *N = "proc_net_udp";
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a = sin4("127.0.0.1", 0);
    if (u < 0 || bind(u, (struct sockaddr *)&a, sizeof a) < 0) {
        fail(N, "bind: %s", strerror(errno)); if (u >= 0) close(u); return;
    }
    uint16_t port = local_port(u);
    int uid = find_inet_row("/proc/net/udp", port, 0, 0x07);
    if (uid != (int)geteuid()) fail(N, "127.0.0.1:%u st 07: uid %d (want %d)", port, uid, (int)geteuid());
    else { printf("%s: 127.0.0.1:%u\n", N, port); pass(N); }
    close(u);
}

static void proc_net_unix(void) {
    const char *N = "proc_net_unix";
    char path[96];
    snprintf(path, sizeof path, "/tmp/nettest-%d.sock", (int)getpid());
    unlink(path);
    int l = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un a;
    memset(&a, 0, sizeof a);
    a.sun_family = AF_UNIX;
    snprintf(a.sun_path, sizeof a.sun_path, "%s", path);
    if (l < 0 || bind(l, (struct sockaddr *)&a, sizeof a) < 0 || listen(l, 4) < 0) {
        fail(N, "listener: %s", strerror(errno)); if (l >= 0) close(l); unlink(path); return;
    }
    FILE *f = fopen("/proc/net/unix", "r");
    int found = 0;
    if (f) {
        char line[512];
        while (fgets(line, sizeof line, f)) {
            char num[32], pth[256] = "";
            unsigned ref, proto, flags, type, st;
            unsigned long ino;
            int n = sscanf(line, "%31s %X %X %X %X %X %lu %255s", num, &ref, &proto, &flags, &type, &st, &ino, pth);
            if (n == 8 && strcmp(pth, path) == 0 && (flags & 0x10000) && type == 1) { found = 1; break; }
        }
        fclose(f);
    }
    if (found) { printf("%s: %s listening\n", N, path); pass(N); }
    else fail(N, "%s not listed as a listening stream socket", path);
    close(l);
    unlink(path);
}

static int first_nameserver(char *out, size_t n) {
    FILE *f = fopen("/etc/resolv.conf", "r");
    if (!f) return 0;
    char line[256];
    int ok = 0;
    while (fgets(line, sizeof line, f)) {
        char ip[64];
        if (sscanf(line, " nameserver %63s", ip) == 1) { snprintf(out, n, "%s", ip); ok = 1; break; }
    }
    fclose(f);
    return ok;
}

/* connect(AF_UNSPEC) disconnects an inet socket (Linux): UDP forgets the peer and drops an auto-bound port, TCP stays inet. */
static void connect_unspec(void) {
    const char *N = "connect_unspec";
    struct sockaddr_in a = sin4("127.0.0.1", 0), p = sin4("127.0.0.1", 9);
    struct sockaddr un; memset(&un, 0, sizeof un); un.sa_family = AF_UNSPEC;
    struct sockaddr_in q; socklen_t ql = sizeof q;
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    if (u < 0 || bind(u, (struct sockaddr *)&a, sizeof a) < 0 || connect(u, (struct sockaddr *)&p, sizeof p) < 0) {
        fail(N, "udp setup: %s", strerror(errno)); if (u >= 0) close(u); return;
    }
    if (connect(u, &un, sizeof un) != 0) { fail(N, "udp connect(AF_UNSPEC): %s", strerror(errno)); close(u); return; }
    if (getpeername(u, (struct sockaddr *)&q, &ql) == 0 || errno != ENOTCONN) { fail(N, "udp still has a peer after AF_UNSPEC"); close(u); return; }
    if (local_port(u) != 0) { fail(N, "udp bind(0) port %u kept after AF_UNSPEC (Linux drops it)", local_port(u)); close(u); return; }
    close(u);
    int t = socket(AF_INET, SOCK_STREAM, 0);
    if (t < 0 || connect(t, &un, sizeof un) != 0) { fail(N, "tcp connect(AF_UNSPEC) on a fresh socket: %s", strerror(errno)); if (t >= 0) close(t); return; }
    close(t);
    pass(N);
}

/* NETTEST_ONLY=name,name: run just those groups (a bisection aid); unset runs all. */
static int want(const char *name) {
    const char *o = getenv("NETTEST_ONLY");
    return !o || strstr(o, name) != NULL;
}

int main(int argc, char **argv) {
    const char *gw = NULL, *name = "example.com", *http = NULL;
    char dns[64] = "";
    int o;
    while ((o = getopt(argc, argv, "g:d:n:t:")) != -1) {
        switch (o) {
        case 'g': gw = optarg; break;
        case 'd': snprintf(dns, sizeof dns, "%s", optarg); break;
        case 'n': name = optarg; break;
        case 't': http = optarg; break;
        default:
            fprintf(stderr, "usage: nettest [-g gateway] [-d dns] [-n name] [-t ip:port]\n");
            return 2;
        }
    }
    char rgw[64] = "", rif[64] = "";
    int have_route = default_route(rgw, sizeof rgw, rif, sizeof rif);
    if (!gw) gw = have_route ? rgw : "10.0.2.2";
    if (!dns[0] && !first_nameserver(dns, sizeof dns)) snprintf(dns, sizeof dns, "%s", gw);
    setvbuf(stdout, NULL, _IOLBF, 0);
    printf("nettest: uid %d, gateway %s, dns %s, name %s\n", (int)geteuid(), gw, dns, name);

    proc_net_route(rgw, rif, have_route);
    long long tx0 = have_route ? dev_tx_packets(rif) : -1;
    if (want("icmp_echo_case_icmp_raw")) icmp_echo_case("icmp_raw", SOCK_RAW, gw);
    if (want("icmp_echo_case_icmp_dgram")) icmp_echo_case("icmp_dgram", SOCK_DGRAM, gw);
    if (want("icmp_timeout_cases")) icmp_timeout_cases();
    if (want("icmp_peek_cases")) icmp_peek_cases(gw);
    if (want("ping_tool")) ping_tool(gw);
    if (want("udp_dns_raw")) udp_dns_raw(dns, name);
    if (want("udp_getaddrinfo")) udp_getaddrinfo(name);
    if (want("tcp_dns")) tcp_dns(dns, name);
    if (want("tcp_http")) tcp_http(http);
    if (want("tcp_shutdown")) tcp_shutdown();
    if (want("tcp_kill_closes")) tcp_kill_closes();
    if (want("lo_slash8")) lo_slash8();
    if (want("udp_any_two_links")) udp_any_two_links(dns, name);
    if (want("raw_close_delivers")) raw_close_delivers();
    if (want("icmp_sockopt")) icmp_sockopt();
    if (want("tcp_nodelay")) tcp_nodelay();
    if (want("tcp_nodelay_latency")) tcp_nodelay_latency(dns, rif);
    if (want("tcp_keepalive")) tcp_keepalive();
    if (want("tcp_keepalive_probes")) tcp_keepalive_probes(dns, rif);
    if (want("proc_net_dev")) proc_net_dev(rif, tx0);
    if (want("proc_net_tcp")) proc_net_tcp();
    if (want("proc_net_udp")) proc_net_udp();
    if (want("proc_net_unix")) proc_net_unix();
    if (want("connect_unspec")) connect_unspec();

    printf("nettest: %d passed, %d failed, %d skipped\n", npass, nfail, nskip);
    return nfail > 100 ? 100 : nfail;
}
