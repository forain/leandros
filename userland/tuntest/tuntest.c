/*
 * tuntest - /dev/net/tun in a new user+net namespace.
 *   tap_udp      create tap0 (TUNSETIFF "tap%d"), address + IFF_UP through
 *                ioctls on an AF_INET socket, UDP to a peer on the subnet:
 *                the tap fd yields an ARP request, then (after an ARP reply is
 *                written) the UDP frame
 *   tap_rx       a crafted UDP reply frame written to the fd arrives on the UDP socket
 *   tap_poll     poll() readiness and O_NONBLOCK EAGAIN
 *   tun_l3       IFF_TUN: raw IP packets, ARP answered by the kernel
 *   tun_getiff   TUNGETIFF / TUNSETIFF errors (VNET_HDR, MULTI_QUEUE: EINVAL)
 *   tun_eperm    an unprivileged task in the initial namespaces: EPERM
 *   tcp_out / tcp_in  TCP in a netns over a tap: connect (SYN frame, injected
 *                SYN-ACK, data, FIN) and listen/accept (injected SYN)
 *   selfconn_*   connect to the ns's own tap address reaches its own listener, nothing on the tap
 *   hostroute_*  initial namespace: a /32 route over a tun wins over the subnet of the NIC that holds the address
 *   route_*      own namespace: a gateway inside the link's subnet, IPv6 routes without one, many routes over one link
 *   route6_*     own namespace: a default route without a gateway, the metric of two equal prefixes, a route longer than a subnet
 *   route6_nic_* initial namespace: an IPv6 route without a gateway over the NIC, two metrics, default routes added and deleted
 *   route6_host_ns_* initial namespace: IPv6 routes over a tun beside those of the NIC
 * Run as root.
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <net/if.h>
#include <netinet/in.h>
#include <netpacket/packet.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/mman.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>
#include <stdint.h>

#ifndef TUNSETIFF
#define TUNSETIFF 0x400454ca
#define TUNGETIFF 0x800454d2
#define TUNSETPERSIST 0x400454cb
#define TUNSETOWNER 0x400454cc
#define TUNSETGROUP 0x400454ce
#endif
#define F_TUN 1
#define F_TAP 2
#define F_NO_PI 0x1000
#define F_VNET 0x4000
#define F_MQ 0x100

static int npass, nfail;
#define CHECK(name, cond) do { if (cond) { npass++; printf("%s: PASS\n", name); } \
    else { nfail++; printf("%s: FAIL (errno %d, line %d)\n", name, errno, __LINE__); } } while (0)

static int enter_ns(void)
{
    if (unshare(CLONE_NEWUSER | CLONE_NEWNET) != 0) return -1;
    return 0;
}

static int tun_open(const char *name, int flags, char *out)
{
    int fd = open("/dev/net/tun", O_RDWR);
    if (fd < 0) return -1;
    struct ifreq ifr;
    memset(&ifr, 0, sizeof ifr);
    strncpy(ifr.ifr_name, name, IFNAMSIZ - 1);
    ifr.ifr_flags = flags;
    if (ioctl(fd, TUNSETIFF, &ifr) < 0) { int e = errno; close(fd); errno = e; return -1; }
    if (out) strcpy(out, ifr.ifr_name);
    return fd;
}

static int set_addr(const char *ifn, const char *addr, const char *mask)
{
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    struct ifreq ifr;
    struct sockaddr_in *sin = (struct sockaddr_in *)&ifr.ifr_addr;
    int rc = 0;
    memset(&ifr, 0, sizeof ifr);
    strcpy(ifr.ifr_name, ifn);
    sin->sin_family = AF_INET;
    inet_pton(AF_INET, addr, &sin->sin_addr);
    rc |= ioctl(s, SIOCSIFADDR, &ifr);
    inet_pton(AF_INET, mask, &sin->sin_addr);
    rc |= ioctl(s, SIOCSIFNETMASK, &ifr);
    rc |= ioctl(s, SIOCGIFFLAGS, &ifr);
    ifr.ifr_flags |= IFF_UP;
    rc |= ioctl(s, SIOCSIFFLAGS, &ifr);
    close(s);
    return rc;
}

static int rd_timeout(int fd, unsigned char *b, int n, int ms)
{
    struct pollfd p = { fd, POLLIN, 0 };
    if (poll(&p, 1, ms) <= 0) return -1;
    return read(fd, b, n);
}

/* An up L2 link sends its IPv6 DAD NS (RFC 4862) the moment it has a link-local address:
 * let it out and discard what the IPv4 cases do not expect. */
static void tap_settle(int fd)
{
    unsigned char b[2048];
    int fl = fcntl(fd, F_GETFL);
    fcntl(fd, F_SETFL, fl | O_NONBLOCK);
    usleep(300 * 1000);
    while (read(fd, b, sizeof b) > 0) ;
    fcntl(fd, F_SETFL, fl);
}

/* Describe a frame for FAIL diagnostics: ethertype, IP proto, ICMPv6 type, first bytes. */
static void describe_frame(const char *what, const unsigned char *b, int n)
{
    printf("%s: %d bytes ethertype %02x%02x", what, n, n > 13 ? b[12] : 0, n > 13 ? b[13] : 0);
    if (n > 23 && b[12] == 0x08 && b[13] == 0x00) printf(" ip_proto %d", b[23]);
    if (n > 54 && b[12] == 0x86 && b[13] == 0xdd) {
        int nh = b[20], off = 54;
        if (nh == 0 && n > 62) { nh = b[54]; off = 62; }
        printf(" v6_nh %d", nh);
        if (nh == 58 && n > off) printf(" icmp6_type %d", b[off]);
    }
    printf(" first:");
    for (int i = 0; i < n && i < 24; i++) printf(" %02x", b[i]);
    printf("\n");
}

/* Frames Linux itself emits on an up Ethernet interface with IPv6 enabled: DAD NS,
 * router solicitation, MLD listener reports/queries. Anything else is not autoconf. */
static int is_v6_autoconf(const unsigned char *b, int n)
{
    if (n < 14 + 40 + 4 || b[12] != 0x86 || b[13] != 0xdd) return 0;
    int nh = b[20], off = 54;
    if (nh == 0 && n > 62) { nh = b[54]; off = 62; }
    if (nh != 58 || n <= off) return 0;
    int t = b[off];
    return t == 133 || t == 135 || t == 130 || t == 131 || t == 132 || t == 143;
}

/* Next frame within ms, skipping (only) the known IPv6 autoconf frames. */
static int rd_skip_autoconf(int fd, unsigned char *b, int n, int ms)
{
    for (int i = 0; i < 64; i++) {
        int r = rd_timeout(fd, b, n, ms);
        if (r < 0 || !is_v6_autoconf(b, r)) return r;
    }
    return -1;
}

static uint16_t csum16(const unsigned char *d, int n)
{
    uint32_t s = 0;
    for (int i = 0; i + 1 < n; i += 2) s += (d[i] << 8) | d[i + 1];
    if (n & 1) s += d[n - 1] << 8;
    while (s >> 16) s = (s & 0xffff) + (s >> 16);
    return ~s;
}

/* The ns child: runs all in-namespace cases. */
static int ns_cases(void)
{
    char name[IFNAMSIZ] = "";
    unsigned char buf[2048];
    int fd, n, r = 0;
    if (enter_ns() != 0) { printf("tap_udp: FAIL (unshare errno %d)\n", errno); return 1; }
    fd = tun_open("tap%d", F_TAP | F_NO_PI, name);
    CHECK("tap_create", fd >= 0 && strcmp(name, "tap0") == 0);
    if (fd < 0) return 1;
    CHECK("tap_addr_up", set_addr("tap0", "10.9.0.1", "255.255.255.0") == 0);
    tap_settle(fd);
    {
        int s = socket(AF_INET, SOCK_DGRAM, 0);
        struct ifreq ifr; memset(&ifr, 0, sizeof ifr); strcpy(ifr.ifr_name, "tap0");
        CHECK("sioc_ifindex", ioctl(s, SIOCGIFINDEX, &ifr) == 0 && ifr.ifr_ifindex > 0);
        memset(&ifr, 0, sizeof ifr); strcpy(ifr.ifr_name, "tap0");
        CHECK("sioc_flags", ioctl(s, SIOCGIFFLAGS, &ifr) == 0 && (ifr.ifr_flags & IFF_UP));
        close(s);
    }
    /* O_NONBLOCK read on an idle tap */
    fcntl(fd, F_SETFL, O_NONBLOCK);
    CHECK("tap_nonblock_eagain", read(fd, buf, sizeof buf) < 0 && errno == EAGAIN);

    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in me = { .sin_family = AF_INET, .sin_port = htons(4242) };
    struct sockaddr_in peer = { .sin_family = AF_INET, .sin_port = htons(9999) };
    inet_pton(AF_INET, "10.9.0.2", &peer.sin_addr);
    CHECK("udp_bind", bind(u, (struct sockaddr *)&me, sizeof me) == 0);
    CHECK("udp_sendto", sendto(u, "hello", 5, 0, (struct sockaddr *)&peer, sizeof peer) == 5);

    /* ARP request first */
    n = rd_timeout(fd, buf, sizeof buf, 3000);
    int arp = n >= 42 && buf[12] == 0x08 && buf[13] == 0x06 && buf[21] == 1 &&
              memcmp(buf + 38, "\x0a\x09\x00\x02", 4) == 0;
    CHECK("tap_arp_request", arp);
    if (!arp) return 1;
    unsigned char tapmac[6]; memcpy(tapmac, buf + 22, 6);
    unsigned char pmac[6] = { 0x02, 0x11, 0x22, 0x33, 0x44, 0x55 };
    {   /* ARP reply from the peer */
        unsigned char a[42];
        memcpy(a, tapmac, 6); memcpy(a + 6, pmac, 6);
        a[12] = 0x08; a[13] = 0x06;
        memcpy(a + 14, "\x00\x01\x08\x00\x06\x04\x00\x02", 8);
        memcpy(a + 22, pmac, 6); memcpy(a + 28, "\x0a\x09\x00\x02", 4);
        memcpy(a + 32, tapmac, 6); memcpy(a + 38, "\x0a\x09\x00\x01", 4);
        CHECK("tap_write_arp", write(fd, a, 42) == 42);
    }
    n = rd_timeout(fd, buf, sizeof buf, 3000);
    int udp = n >= 14 + 20 + 8 + 5 && buf[12] == 0x08 && buf[13] == 0x00 && buf[14 + 9] == 17 &&
              memcmp(buf, pmac, 6) == 0 && memcmp(buf + 30, "\x0a\x09\x00\x02", 4) == 0 &&
              ntohs(*(uint16_t *)(buf + 34 + 2)) == 9999 && memcmp(buf + 42, "hello", 5) == 0;
    CHECK("tap_udp_frame", udp);
    if (!udp) return 1;
    int sport = ntohs(*(uint16_t *)(buf + 34));
    CHECK("udp_source_port", sport == 4242);

    /* Craft a reply: peer 10.9.0.2:9999 -> 10.9.0.1:4242 "pong" */
    {
        unsigned char f[14 + 20 + 8 + 4];
        memset(f, 0, sizeof f);
        memcpy(f, tapmac, 6); memcpy(f + 6, pmac, 6); f[12] = 8; f[13] = 0;
        unsigned char *ip = f + 14;
        ip[0] = 0x45; ip[2] = 0; ip[3] = 20 + 8 + 4; ip[8] = 64; ip[9] = 17;
        memcpy(ip + 12, "\x0a\x09\x00\x02", 4); memcpy(ip + 16, "\x0a\x09\x00\x01", 4);
        uint16_t c = csum16(ip, 20); ip[10] = c >> 8; ip[11] = c & 0xff;
        unsigned char *ud = ip + 20;
        ud[0] = 9999 >> 8; ud[1] = 9999 & 0xff; ud[2] = 4242 >> 8; ud[3] = 4242 & 0xff;
        ud[5] = 8 + 4;
        memcpy(ud + 8, "pong", 4);   /* UDP checksum 0 = none (IPv4) */
        /* Sources the wire cannot have (this end's own address, loopback): "self" never arrives,
         * the reads below find only "pong". */
        for (int i = 0; i < 2; i++) {
            unsigned char g[sizeof f];
            memcpy(g, f, sizeof f);
            memcpy(g + 26, i ? "\x7f\x00\x00\x01" : "\x0a\x09\x00\x01", 4);
            memcpy(g + 42, "self", 4);
            g[24] = g[25] = 0;
            c = csum16(g + 14, 20); g[24] = c >> 8; g[25] = c & 0xff;
            CHECK("tap_write_self", write(fd, g, sizeof g) == (ssize_t)sizeof g);
        }
        CHECK("tap_write_udp", write(fd, f, sizeof f) == (ssize_t)sizeof f);
    }
    {
        struct pollfd p = { u, POLLIN, 0 };
        char rb[64];
        struct sockaddr_in from; socklen_t fl = sizeof from;
        int pr = poll(&p, 1, 3000);
        n = pr > 0 ? recvfrom(u, rb, sizeof rb, 0, (struct sockaddr *)&from, &fl) : -1;
        CHECK("udp_recv_reply", n == 4 && memcmp(rb, "pong", 4) == 0 && ntohs(from.sin_port) == 9999);
        CHECK("udp_own_source_refused", n == 4 && poll(&p, 1, 300) == 0);
    }
    /* poll: nothing pending -> no POLLIN; a send -> POLLIN */
    {
        struct pollfd p = { fd, POLLIN, 0 };
        while (read(fd, buf, sizeof buf) > 0) ;
        CHECK("tap_poll_idle", poll(&p, 1, 50) == 0);
        sendto(u, "x", 1, 0, (struct sockaddr *)&peer, sizeof peer);
        CHECK("tap_poll_ready", poll(&p, 1, 3000) == 1 && (p.revents & POLLIN));
    }
    {   /* TUNGETIFF and errors */
        struct ifreq ifr; memset(&ifr, 0, sizeof ifr);
        CHECK("tungetiff", ioctl(fd, TUNGETIFF, &ifr) == 0 && strcmp(ifr.ifr_name, "tap0") == 0 &&
                           (ifr.ifr_flags & F_TAP));
        int e1 = tun_open("tap%d", F_TAP | F_VNET, NULL) < 0 && errno == EINVAL;
        int e2 = tun_open("tap%d", F_TAP | F_MQ, NULL) < 0 && errno == EINVAL;
        CHECK("tun_einval_flags", e1 && e2);
        char n2[IFNAMSIZ];
        int fd2 = tun_open("tap%d", F_TAP | F_NO_PI, n2);
        CHECK("tap_second_name", fd2 >= 0 && strcmp(n2, "tap1") == 0);
        if (fd2 >= 0) close(fd2);
    }
    /* L3 tun: raw IP, kernel answers ARP */
    {
        char tn[IFNAMSIZ];
        int tf = tun_open("tun%d", F_TUN | F_NO_PI, tn);
        CHECK("tun_create", tf >= 0 && strcmp(tn, "tun0") == 0);
        if (tf >= 0) {
            CHECK("tun_addr_up", set_addr("tun0", "10.8.0.1", "255.255.255.0") == 0);
            int u2 = socket(AF_INET, SOCK_DGRAM, 0);
            struct sockaddr_in p2 = { .sin_family = AF_INET, .sin_port = htons(7777) };
            inet_pton(AF_INET, "10.8.0.2", &p2.sin_addr);
            sendto(u2, "l3", 2, 0, (struct sockaddr *)&p2, sizeof p2);
            n = rd_timeout(tf, buf, sizeof buf, 3000);
            CHECK("tun_ip_packet", n == 20 + 8 + 2 && buf[0] == 0x45 && buf[9] == 17 &&
                                   memcmp(buf + 16, "\x0a\x08\x00\x02", 4) == 0 && memcmp(buf + 28, "l3", 2) == 0);
            close(u2); close(tf);
        }
    }
    close(u);
    close(fd);
    printf("ns_cases: %d passed, %d failed\n", npass, nfail);
    return r | (nfail != 0);
}


/* ---- TCP in a netns ---------------------------------------------------- */
static unsigned char t_mac[6], p_mac[6] = { 0x02, 0x11, 0x22, 0x33, 0x44, 0x55 };
static const unsigned char T_IP[4] = { 10, 9, 0, 1 }, P_IP[4] = { 10, 9, 0, 2 };

static uint16_t tcp_csum(const unsigned char *src, const unsigned char *dst, const unsigned char *tcp, int len)
{
    uint32_t s = 0;
    for (int i = 0; i < 4; i += 2) { s += (src[i] << 8) | src[i + 1]; s += (dst[i] << 8) | dst[i + 1]; }
    s += 6; s += len;
    for (int i = 0; i + 1 < len; i += 2) s += (tcp[i] << 8) | tcp[i + 1];
    if (len & 1) s += tcp[len - 1] << 8;
    while (s >> 16) s = (s & 0xffff) + (s >> 16);
    return ~s;
}

/* Build an Ethernet+IPv4+TCP frame from the peer to the ns; returns length. */
static int tcp_frame(unsigned char *f, int sport, int dport, uint32_t seq, uint32_t ack,
                     int flags, const void *data, int dlen)
{
    memset(f, 0, 14 + 20 + 20 + dlen);
    memcpy(f, t_mac, 6); memcpy(f + 6, p_mac, 6); f[12] = 8;
    unsigned char *ip = f + 14, *t = ip + 20;
    int tl = 20 + dlen;
    ip[0] = 0x45; ip[2] = (20 + tl) >> 8; ip[3] = (20 + tl) & 0xff; ip[8] = 64; ip[9] = 6;
    memcpy(ip + 12, P_IP, 4); memcpy(ip + 16, T_IP, 4);
    uint16_t c = csum16(ip, 20); ip[10] = c >> 8; ip[11] = c & 0xff;
    t[0] = sport >> 8; t[1] = sport & 0xff; t[2] = dport >> 8; t[3] = dport & 0xff;
    t[4] = seq >> 24; t[5] = seq >> 16; t[6] = seq >> 8; t[7] = seq;
    t[8] = ack >> 24; t[9] = ack >> 16; t[10] = ack >> 8; t[11] = ack;
    t[12] = 5 << 4; t[13] = flags; t[14] = 0xff; t[15] = 0xff;
    if (dlen) memcpy(t + 20, data, dlen);
    c = tcp_csum(P_IP, T_IP, t, tl); t[16] = c >> 8; t[17] = c & 0xff;
    return 14 + 20 + tl;
}


/* pasta-style SYN-ACK: MSS 4096, NOP, WS 0 (data offset 7), no payload. */
static int tcp_synack_opts(unsigned char *f, int sport, int dport, uint32_t seq, uint32_t ack)
{
    int n = tcp_frame(f, sport, dport, seq, ack, 0x12, NULL, 0);
    unsigned char *ip = f + 14, *t = ip + 20;
    static const unsigned char opt[8] = { 2, 4, 0x10, 0x00, 1, 3, 3, 0 };
    memcpy(t + 20, opt, 8);
    t[12] = 7 << 4;
    int tl = 28;
    ip[2] = (20 + tl) >> 8; ip[3] = (20 + tl) & 0xff; ip[10] = ip[11] = 0;
    uint16_t c = csum16(ip, 20); ip[10] = c >> 8; ip[11] = c & 0xff;
    t[16] = t[17] = 0;
    c = tcp_csum(P_IP, T_IP, t, tl); t[16] = c >> 8; t[17] = c & 0xff;
    return n + 8;
}

static int set_mtu(const char *ifn, int mtu)
{
    struct ifreq r;
    int s = socket(AF_INET, SOCK_DGRAM, 0), rc;
    memset(&r, 0, sizeof r);
    strncpy(r.ifr_name, ifn, IFNAMSIZ - 1);
    r.ifr_mtu = mtu;
    rc = ioctl(s, SIOCSIFMTU, &r);
    close(s);
    return rc;
}

/* Next TCP frame the ns sends (ARP requests for the peer are answered on
 * the way). Returns the frame length or -1 on timeout. */
static int next_tcp(int fd, unsigned char *b, int ms)
{
    for (;;) {
        int n = rd_timeout(fd, b, 2048, ms);
        if (n < 0) return -1;
        if (n >= 42 && b[12] == 0x08 && b[13] == 0x06 && b[21] == 1) {
            memcpy(t_mac, b + 22, 6);
            unsigned char a[42];
            memcpy(a, t_mac, 6); memcpy(a + 6, p_mac, 6);
            a[12] = 0x08; a[13] = 0x06;
            memcpy(a + 14, "\x00\x01\x08\x00\x06\x04\x00\x02", 8);
            memcpy(a + 22, p_mac, 6); memcpy(a + 28, P_IP, 4);
            memcpy(a + 32, t_mac, 6); memcpy(a + 38, T_IP, 4);
            write(fd, a, 42);
            continue;
        }
        if (n >= 54 && b[12] == 8 && b[13] == 0 && b[14 + 9] == 6) return n;
    }
}
#define TSEQ(b) (((uint32_t)(b)[38] << 24) | ((b)[39] << 16) | ((b)[40] << 8) | (b)[41])
#define TACK(b) (((uint32_t)(b)[42] << 24) | ((b)[43] << 16) | ((b)[44] << 8) | (b)[45])
#define TFLAGS(b) ((b)[47])
#define TSPORT(b) (((b)[34] << 8) | (b)[35])

static int tcp_cases(void)
{
    unsigned char b[2048], f[2048];
    char name[IFNAMSIZ];
    int fd, n;
    if (enter_ns() != 0) { printf("tcp_out: FAIL (unshare errno %d)\n", errno); return 1; }
    fd = tun_open("tap%d", F_TAP | F_NO_PI, name);
    if (fd < 0 || set_addr(name, "10.9.0.1", "255.255.255.0") != 0) { printf("tcp_out: FAIL (tap setup fd %d name %s errno %d)\n", fd, name, errno); return 1; }
    tap_settle(fd);

    /* tcp_out: connect over the tap, SYN on the fd, inject SYN-ACK / data / FIN */
    int s = socket(AF_INET, SOCK_STREAM, 0);
    fcntl(s, F_SETFL, O_NONBLOCK);
    struct sockaddr_in peer = { .sin_family = AF_INET, .sin_port = htons(80) };
    memcpy(&peer.sin_addr, P_IP, 4);
    int rc = connect(s, (struct sockaddr *)&peer, sizeof peer);
    CHECK("tcp_connect_inprogress", rc < 0 && errno == EINPROGRESS);
    n = rc < 0 ? next_tcp(fd, b, 3000) : -1;
    int syn = n > 0 && TFLAGS(b) == 0x02 && memcmp(b + 30, P_IP, 4) == 0 && ((b[36] << 8) | b[37]) == 80;
    CHECK("tcp_out_syn_frame", syn);
    if (!syn) return 1;
    int cport = TSPORT(b);
    uint32_t iss = TSEQ(b), pseq = 5000;
    n = tcp_frame(f, 80, cport, pseq, iss + 1, 0x12, NULL, 0);
    write(fd, f, n);
    struct pollfd pw = { s, POLLOUT, 0 };
    int soerr = -1; socklen_t sl = sizeof soerr;
    CHECK("tcp_out_established", poll(&pw, 1, 3000) == 1 && (pw.revents & POLLOUT) &&
          getsockopt(s, SOL_SOCKET, SO_ERROR, &soerr, &sl) == 0 && soerr == 0);
    n = next_tcp(fd, b, 3000);
    CHECK("tcp_out_ack", n > 0 && (TFLAGS(b) & 0x10) && TACK(b) == pseq + 1);
    CHECK("tcp_out_send", write(s, "hello", 5) == 5);
    n = next_tcp(fd, b, 3000);
    CHECK("tcp_out_data_frame", n == 54 + 5 && memcmp(b + 54, "hello", 5) == 0 && TSEQ(b) == iss + 1);
    n = tcp_frame(f, 80, cport, pseq + 1, iss + 6, 0x18, "world", 5);
    write(fd, f, n);
    {
        char rb[16]; struct pollfd pr = { s, POLLIN, 0 };
        int g = poll(&pr, 1, 3000) == 1 ? read(s, rb, sizeof rb) : -1;
        CHECK("tcp_out_recv", g == 5 && memcmp(rb, "world", 5) == 0);
    }
    n = tcp_frame(f, 80, cport, pseq + 6, iss + 6, 0x11, NULL, 0);
    write(fd, f, n);
    {
        char rb[16]; struct pollfd pr = { s, POLLIN, 0 };
        int g = poll(&pr, 1, 3000) == 1 ? read(s, rb, sizeof rb) : -1;
        CHECK("tcp_out_fin_eof", g == 0);
    }
    close(s);

    /* tcp_in: a listener on the ns, injected SYN -> SYN-ACK, data -> recv */
    int l = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in me = { .sin_family = AF_INET, .sin_port = htons(8080) };
    CHECK("tcp_listen", bind(l, (struct sockaddr *)&me, sizeof me) == 0 && listen(l, 4) == 0);
    while (rd_timeout(fd, b, sizeof b, 50) > 0) ;
    n = tcp_frame(f, 33333, 8080, 9000, 0, 0x02, NULL, 0);
    write(fd, f, n);
    n = next_tcp(fd, b, 3000);
    int sa = n > 0 && TFLAGS(b) == 0x12 && TACK(b) == 9001 && TSPORT(b) == 8080;
    CHECK("tcp_in_synack", sa);
    if (!sa) return 1;
    uint32_t iss2 = TSEQ(b);
    n = tcp_frame(f, 33333, 8080, 9001, iss2 + 1, 0x10, NULL, 0);
    write(fd, f, n);
    struct pollfd pl = { l, POLLIN, 0 };
    CHECK("tcp_in_accept_ready", poll(&pl, 1, 3000) == 1 && (pl.revents & POLLIN));
    int a = accept(l, NULL, NULL);
    CHECK("tcp_in_accept", a >= 0);
    if (a < 0) return 1;
    n = tcp_frame(f, 33333, 8080, 9001, iss2 + 1, 0x18, "ping", 4);
    write(fd, f, n);
    {
        char rb[16]; struct pollfd pr = { a, POLLIN, 0 };
        int g = poll(&pr, 1, 3000) == 1 ? read(a, rb, sizeof rb) : -1;
        CHECK("tcp_in_recv", g == 4 && memcmp(rb, "ping", 4) == 0);
    }
    /* tcp_pasta: MTU 65520 as pasta sets it, SYN-ACK with MSS 4096 + WS 0 options */
    CHECK("tcp_pasta_mtu", set_mtu(name, 65520) == 0);
    {
        int s2 = socket(AF_INET, SOCK_STREAM, 0);
        fcntl(s2, F_SETFL, O_NONBLOCK);
        struct sockaddr_in p2 = { .sin_family = AF_INET, .sin_port = htons(8099) };
        memcpy(&p2.sin_addr, P_IP, 4);
        while (rd_timeout(fd, b, sizeof b, 50) > 0) ;
        connect(s2, (struct sockaddr *)&p2, sizeof p2);
        n = next_tcp(fd, b, 3000);
        int ok = n > 0 && TFLAGS(b) == 0x02;
        CHECK("tcp_pasta_syn_frame", ok);
        if (ok) {
            uint32_t i3 = TSEQ(b);
            n = tcp_synack_opts(f, 8099, TSPORT(b), 7000, i3 + 1);
            write(fd, f, n);
            struct pollfd p3 = { s2, POLLOUT, 0 };
            int e3 = -1; socklen_t l3 = sizeof e3;
            CHECK("tcp_pasta_established", poll(&p3, 1, 3000) == 1 && (p3.revents & POLLOUT) &&
                  getsockopt(s2, SOL_SOCKET, SO_ERROR, &e3, &l3) == 0 && e3 == 0);
        }
        close(s2);
    }
    close(a); close(l); close(fd);
    printf("tcp_cases: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}

/* writev/readv are ONE operation: a record fd sees one record, a pipe write of
 * at most PIPE_BUF is all-or-nothing. */
static int vec_cases(void)
{
    char name[IFNAMSIZ];
    if (enter_ns() != 0) { printf("vec: unshare failed\n"); return 1; }
    int fd = tun_open("tap%d", F_TAP | F_NO_PI, name);
    CHECK("vec_tap_create", fd >= 0);
    if (fd < 0) return 1;
    CHECK("vec_tap_addr_up", set_addr(name, "10.9.0.1", "255.255.255.0") == 0);
    tap_settle(fd);
    unsigned char tapmac[6] = { 0 };
    {
        int s = socket(AF_INET, SOCK_DGRAM, 0);
        struct ifreq ifr; memset(&ifr, 0, sizeof ifr); strcpy(ifr.ifr_name, name);
        if (ioctl(s, SIOCGIFHWADDR, &ifr) == 0) memcpy(tapmac, ifr.ifr_hwaddr.sa_data, 6);
        close(s);
    }
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in me = { .sin_family = AF_INET, .sin_port = htons(4242) };
    CHECK("vec_udp_bind", bind(u, (struct sockaddr *)&me, sizeof me) == 0);

    /* tap readv: one frame (the ARP request for 10.9.0.2) over two iovecs */
    {
        char peer_ok = 0;
        int cs = u;
        struct sockaddr_in peer = { .sin_family = AF_INET, .sin_port = htons(9999) };
        peer.sin_addr.s_addr = inet_addr("10.9.0.2");
        sendto(cs, "hello", 5, 0, (struct sockaddr *)&peer, sizeof peer);
        struct pollfd p = { fd, POLLIN, 0 };
        unsigned char h[14], r[100];
        struct iovec iov[2] = { { h, sizeof h }, { r, sizeof r } };
        ssize_t n = poll(&p, 1, 3000) == 1 ? readv(fd, iov, 2) : -1;
        if (n == 42) memcpy(tapmac, r + 8, 6);
        peer_ok = n == 42 && h[12] == 0x08 && h[13] == 0x06 && r[6] == 0 && r[7] == 1;
        CHECK("vec_tap_readv_one_frame", peer_ok);
    }
    {   /* ARP reply from the peer, so the stack knows it */
        unsigned char a[42];
        memcpy(a, tapmac, 6); memcpy(a + 6, p_mac, 6);
        a[12] = 0x08; a[13] = 0x06;
        memcpy(a + 14, "\x00\x01\x08\x00\x06\x04\x00\x02", 8);
        memcpy(a + 22, p_mac, 6); memcpy(a + 28, "\x0a\x09\x00\x02", 4);
        memcpy(a + 32, tapmac, 6); memcpy(a + 38, "\x0a\x09\x00\x01", 4);
        CHECK("vec_tap_write_arp", write(fd, a, 42) == 42);
        unsigned char hb[128];   /* the queued "hello" datagram, now resolved */
        int hn = rd_skip_autoconf(fd, hb, sizeof hb, 3000);
        CHECK("vec_tap_udp_frame", hn >= 14 + 20 + 8 + 5 && hb[12] == 0x08 && hb[13] == 0x00);
        if (!(hn >= 14 + 20 + 8 + 5 && hb[12] == 0x08 && hb[13] == 0x00)) describe_frame("vec_tap_udp_frame got", hb, hn < 0 ? 0 : hn);
    }
    /* tap writev of 3 iovecs (eth | ip | udp+payload) is ONE frame */
    {
        unsigned char f[14 + 20 + 8 + 4];
        memset(f, 0, sizeof f);
        memcpy(f, tapmac, 6); memcpy(f + 6, p_mac, 6); f[12] = 8; f[13] = 0;
        unsigned char *ip = f + 14;
        ip[0] = 0x45; ip[3] = 20 + 8 + 4; ip[8] = 64; ip[9] = 17;
        memcpy(ip + 12, "\x0a\x09\x00\x02", 4); memcpy(ip + 16, "\x0a\x09\x00\x01", 4);
        uint16_t c = csum16(ip, 20); ip[10] = c >> 8; ip[11] = c & 0xff;
        unsigned char *ud = ip + 20;
        ud[0] = 9999 >> 8; ud[1] = 9999 & 0xff; ud[2] = 4242 >> 8; ud[3] = 4242 & 0xff;
        ud[5] = 8 + 4;
        memcpy(ud + 8, "pong", 4);
        struct iovec iov[3] = { { f, 14 }, { f + 14, 20 }, { f + 34, 12 } };
        CHECK("vec_tap_writev_len", writev(fd, iov, 3) == (ssize_t)sizeof f);
        struct pollfd p = { u, POLLIN, 0 };
        char rb[16];
        int g = poll(&p, 1, 1500) == 1 ? (int)recv(u, rb, sizeof rb, 0) : -1;
        CHECK("vec_tap_writev_one_frame", g == 4 && memcmp(rb, "pong", 4) == 0);
        if (g != 4) {   /* control: the same frame in one write() */
            ssize_t cw = write(fd, f, sizeof f);
            struct pollfd p2 = { u, POLLIN, 0 };
            int pr = poll(&p2, 1, 1500);
            printf("vec_tap_control: write=%d poll=%d\n", (int)cw, pr);
        }
    }
    close(u); close(fd);

    /* DGRAM and SEQPACKET socketpairs: one message per writev */
    int types[2] = { SOCK_DGRAM, SOCK_SEQPACKET };
    const char *tn[2] = { "vec_dgram", "vec_seqpacket" };
    for (int k = 0; k < 2; k++) {
        int sv[2];
        char nm[40];
        if (socketpair(AF_UNIX, types[k], 0, sv) != 0) { snprintf(nm, sizeof nm, "%s_pair", tn[k]); CHECK(nm, 0); continue; }
        struct iovec iov[3] = { { "abc", 3 }, { "defg", 4 }, { "hi", 2 } };
        snprintf(nm, sizeof nm, "%s_writev_len", tn[k]);
        CHECK(nm, writev(sv[0], iov, 3) == 9);
        char rb[32];
        ssize_t g = recv(sv[1], rb, sizeof rb, MSG_DONTWAIT);
        snprintf(nm, sizeof nm, "%s_writev_one_msg", tn[k]);
        CHECK(nm, g == 9 && memcmp(rb, "abcdefghi", 9) == 0);
        snprintf(nm, sizeof nm, "%s_writev_no_extra", tn[k]);
        CHECK(nm, recv(sv[1], rb, sizeof rb, MSG_DONTWAIT) < 0 && errno == EAGAIN);
        /* readv: one record over two iovecs, the next record stays queued */
        send(sv[0], "abcdefgh", 8, 0); send(sv[0], "ij", 2, 0);
        char a[3], b[10];
        struct iovec rv[2] = { { a, sizeof a }, { b, sizeof b } };
        ssize_t n = readv(sv[1], rv, 2);
        snprintf(nm, sizeof nm, "%s_readv_one_record", tn[k]);
        CHECK(nm, n == 8 && memcmp(a, "abc", 3) == 0 && memcmp(b, "defgh", 5) == 0);
        g = recv(sv[1], rb, sizeof rb, MSG_DONTWAIT);
        snprintf(nm, sizeof nm, "%s_readv_next_kept", tn[k]);
        CHECK(nm, g == 2 && memcmp(rb, "ij", 2) == 0);
        close(sv[0]); close(sv[1]);
    }

    /* pipe: a writev of <= PIPE_BUF is all or nothing */
    {
        int pv[2];
        CHECK("vec_pipe_create", pipe(pv) == 0);
        fcntl(pv[1], F_SETFL, O_NONBLOCK);
        static char big[4096];
        memset(big, 'z', sizeof big);
        long filled = 0;
        for (;;) { ssize_t w = write(pv[1], big, sizeof big); if (w <= 0) break; filled += w; }
        for (;;) { ssize_t w = write(pv[1], big, 1); if (w <= 0) break; filled += w; }
        static char sink[3000];
        CHECK("vec_pipe_drain_some", read(pv[0], sink, sizeof sink) == (ssize_t)sizeof sink);
        static char x[2048], y[2048];
        memset(x, 'x', sizeof x); memset(y, 'y', sizeof y);
        struct iovec iov[2] = { { x, sizeof x }, { y, sizeof y } };
        errno = 0;
        ssize_t w = writev(pv[1], iov, 2);
        int queued = 0; ioctl(pv[0], FIONREAD, &queued);
        CHECK("vec_pipe_writev_atomic", w < 0 && errno == EAGAIN && queued == filled - 3000);
        /* with room it lands as one contiguous run */
        for (long left = filled - 3000; left > 0;) { ssize_t r = read(pv[0], big, left > 4096 ? 4096 : left); if (r <= 0) break; left -= r; }
        w = writev(pv[1], iov, 2);
        CHECK("vec_pipe_writev_whole", w == 4096);
        close(pv[0]); close(pv[1]);
    }
    printf("vec_cases: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}

/* Frames from and into memory that nobody has touched yet. pasta pads a short frame (a pure ACK) to 60 bytes with an
 * iovec of an array it never wrote to. */
static int untouched_cases(void)
{
    char name[IFNAMSIZ];
    if (enter_ns() != 0) { printf("untouched: FAIL (unshare errno %d)\n", errno); return 1; }
    int fd = tun_open("tap%d", F_TAP | F_NO_PI, name);
    if (fd < 0 || set_addr(name, "10.9.0.1", "255.255.255.0") != 0) { printf("untouched: FAIL (tap setup errno %d)\n", errno); return 1; }
    tap_settle(fd);
    size_t pg = sysconf(_SC_PAGESIZE);
    unsigned char *m = mmap(NULL, 6 * pg, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK("untouched_map", m != MAP_FAILED && mprotect(m + 5 * pg, pg, PROT_NONE) == 0);
    unsigned char a[42];
    memset(a, 0xff, 6); memcpy(a + 6, p_mac, 6);
    a[12] = 0x08; a[13] = 0x06;
    memcpy(a + 14, "\x00\x01\x08\x00\x06\x04\x00\x01", 8);
    memcpy(a + 22, p_mac, 6); memcpy(a + 28, P_IP, 4);
    memset(a + 32, 0, 6); memcpy(a + 38, T_IP, 4);
    struct iovec v[3] = { { a, 14 }, { a + 14, 28 }, { m, 18 } };
    ssize_t w = writev(fd, v, 3);
    CHECK("untouched_writev_pad", w == 60);
    if (w != 60) printf("  writev=%zd errno=%d\n", w, errno);
    /* The answer goes into a second such page, and the rest of it into a third. */
    struct pollfd p = { .fd = fd, .events = POLLIN };
    struct iovec r[2] = { { m + pg, 14 }, { m + 2 * pg, 1000 } };
    ssize_t n = -1;
    for (int i = 0; i < 8 && poll(&p, 1, 1000) == 1; i++) {
        n = readv(fd, r, 2);
        if (n < 42 || (m[pg + 12] == 0x08 && m[pg + 13] == 0x06 && m[2 * pg + 7] == 2)) break;
    }
    CHECK("untouched_readv", n >= 42 && m[2 * pg + 7] == 2 && !memcmp(m + 2 * pg + 14, T_IP, 4));
    CHECK("untouched_write", write(fd, m + 3 * pg, 60) == 60);
    write(fd, a, sizeof a);
    CHECK("untouched_read", poll(&p, 1, 1000) == 1 && read(fd, m + 4 * pg, 1500) >= 42);
    /* Memory without access is still an error. */
    v[2].iov_base = m + 5 * pg;
    errno = 0;
    CHECK("untouched_no_access", writev(fd, v, 3) == -1 && errno == EFAULT);
    printf("untouched_cases: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}

/* A namespace connecting to its OWN interface address reaches its own listener
 * (Linux's local routing table); nothing may leave over the tap. pasta -t
 * forwards into the container this way (connect to the guest address). */
static int selfconn_cases(void)
{
    char name[IFNAMSIZ];
    if (enter_ns() != 0) { printf("selfconn: unshare failed\n"); return 1; }
    int fd = tun_open("tap%d", F_TAP | F_NO_PI, name);
    CHECK("selfconn_tap", fd >= 0 && set_addr(name, "10.9.0.1", "255.255.255.0") == 0);
    if (fd >= 0) tap_settle(fd);
    if (fd < 0) return 1;
    int l = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in any = { .sin_family = AF_INET, .sin_port = htons(7777) };
    CHECK("selfconn_listen", bind(l, (struct sockaddr *)&any, sizeof any) == 0 && listen(l, 4) == 0);
    int c = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in me = { .sin_family = AF_INET, .sin_port = htons(7777) };
    me.sin_addr.s_addr = inet_addr("10.9.0.1");
    struct timeval tv = { 3, 0 };
    setsockopt(c, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
    CHECK("selfconn_connect", connect(c, (struct sockaddr *)&me, sizeof me) == 0);
    struct pollfd lp = { l, POLLIN, 0 };
    int a = poll(&lp, 1, 3000) == 1 ? accept(l, NULL, NULL) : -1;
    CHECK("selfconn_accept", a >= 0);
    CHECK("selfconn_data", a >= 0 && write(c, "self", 4) == 4);
    char rb[8] = { 0 };
    struct pollfd ap = { a, POLLIN, 0 };
    CHECK("selfconn_recv", a >= 0 && poll(&ap, 1, 3000) == 1 && read(a, rb, 8) == 4 && memcmp(rb, "self", 4) == 0);
    /* nothing was written to the tap fd */
    fcntl(fd, F_SETFL, O_NONBLOCK);
    unsigned char b[2048];
    {   /* IPv6 autoconf frames (DAD NS, RS, MLD) are what Linux sends too; nothing else may appear */
        int bad = 0, nb;
        for (int i = 0; i < 64; i++) {
            nb = read(fd, b, sizeof b);
            if (nb < 0) break;
            if (!is_v6_autoconf(b, nb)) { bad = 1; describe_frame("selfconn_tap_quiet got", b, nb); break; }
            usleep(10 * 1000);
        }
        CHECK("selfconn_tap_quiet", !bad && nb < 0 && errno == EAGAIN);
    }
    printf("selfconn_cases: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}

/* ── IPv6 on tun/tap: DAD (RFC 4862) and the L3 neighbour proxy ─────────── */
#include <linux/netlink.h>
#include <linux/rtnetlink.h>
#include <netinet/in.h>
#include <time.h>
struct nlb { char b[2048]; int len; };
static void nl_begin(struct nlb *m, int type, int flags, const void *body, int blen) {
    memset(m, 0, sizeof *m);
    struct nlmsghdr *h = (struct nlmsghdr *)m->b;
    h->nlmsg_type = type; h->nlmsg_flags = flags | NLM_F_REQUEST; h->nlmsg_seq = 77;
    memcpy(m->b + NLMSG_HDRLEN, body, blen);
    m->len = NLMSG_HDRLEN + NLMSG_ALIGN(blen);
}
static void nl_attr(struct nlb *m, int type, const void *d, int dl) {
    struct rtattr *a = (struct rtattr *)(m->b + m->len);
    a->rta_type = type; a->rta_len = RTA_LENGTH(dl);
    memcpy(RTA_DATA(a), d, dl);
    m->len += RTA_ALIGN(a->rta_len);
}
static int nl_do(int s, struct nlb *m) {
    ((struct nlmsghdr *)m->b)->nlmsg_len = m->len;
    ((struct nlmsghdr *)m->b)->nlmsg_flags |= NLM_F_ACK;
    if (send(s, m->b, m->len, 0) != m->len) return -1;
    char rb[2048];
    ssize_t n = recv(s, rb, sizeof rb, 0);
    struct nlmsghdr *h = (struct nlmsghdr *)rb;
    if (n < (ssize_t)NLMSG_HDRLEN || h->nlmsg_type != NLMSG_ERROR) return -1;
    return -((struct nlmsgerr *)NLMSG_DATA(h))->error;
}
static int addr6_add(int s, const char *ifn, const char *ip, int plen) {
    struct ifaddrmsg a; memset(&a, 0, sizeof a);
    a.ifa_family = AF_INET6; a.ifa_prefixlen = plen; a.ifa_index = if_nametoindex(ifn);
    struct in6_addr in; inet_pton(AF_INET6, ip, &in);
    struct nlb m; nl_begin(&m, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, &a, sizeof a);
    nl_attr(&m, IFA_LOCAL, &in, 16); nl_attr(&m, IFA_ADDRESS, &in, 16);
    return nl_do(s, &m);
}
/* IFA_FLAGS of `ip` in a GETADDR dump; -1 if the address is absent. */
static int addr6_flags(int s, const char *ip) {
    struct { struct nlmsghdr h; struct ifaddrmsg a; } r;
    memset(&r, 0, sizeof r);
    r.h.nlmsg_len = sizeof r; r.h.nlmsg_type = RTM_GETADDR; r.h.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP;
    r.h.nlmsg_seq = 78; r.a.ifa_family = AF_INET6;
    if (send(s, &r, sizeof r, 0) != sizeof r) return -2;
    struct in6_addr want; inet_pton(AF_INET6, ip, &want);
    int found = -1;
    for (;;) {
        char rb[8192];
        ssize_t n = recv(s, rb, sizeof rb, 0);
        if (n <= 0) return -2;
        for (struct nlmsghdr *h = (struct nlmsghdr *)rb; NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
            if (h->nlmsg_type == NLMSG_DONE) return found;
            if (h->nlmsg_type != RTM_NEWADDR) continue;
            struct ifaddrmsg *a = NLMSG_DATA(h);
            int len = IFA_PAYLOAD(h), fl = a->ifa_flags, hit = 0;
            for (struct rtattr *t = IFA_RTA(a); RTA_OK(t, len); t = RTA_NEXT(t, len)) {
                if (t->rta_type == IFA_ADDRESS && !memcmp(RTA_DATA(t), &want, 16)) hit = 1;
                if (t->rta_type == IFA_FLAGS) fl = *(unsigned *)RTA_DATA(t);
            }
            if (hit) found = fl;
        }
    }
}
/* ICMPv6 checksum over the pseudo header. */
static uint16_t icmp6_csum(const unsigned char *src, const unsigned char *dst, const unsigned char *p, int len)
{
    unsigned char ph[40 + 4096]; memset(ph, 0, 40);
    memcpy(ph, src, 16); memcpy(ph + 16, dst, 16);
    ph[34] = len >> 8; ph[35] = len; ph[39] = 58;
    memcpy(ph + 40, p, len);
    return csum16(ph, 40 + len);
}
/* Next ICMPv6 message of `type` with target `tgt` from an L2 tap (ethertype 86dd). Returns src ip in sip. */
static int next_icmp6(int fd, int type, const unsigned char *tgt, unsigned char *sip, int ms)
{
    unsigned char b[1600];
    for (int i = 0; i < 20; i++) {
        int n = rd_timeout(fd, b, sizeof b, ms);
        if (n < 14 + 40 + 24) { if (n < 0) return 0; continue; }
        if (b[12] != 0x86 || b[13] != 0xdd || b[14 + 6] != 58 || b[14 + 40] != type) continue;
        if (memcmp(b + 14 + 40 + 8, tgt, 16)) continue;
        if (sip) memcpy(sip, b + 14 + 8, 16);
        return 1;
    }
    return 0;
}
/* Flags (hex column 5) of the /proc/net/if_inet6 line of `addr32` (32 hex digits) on `ifn`; -1 if absent. */
static int proc_inet6_flags(const char *addr32, const char *ifn)
{
    FILE *f = fopen("/proc/net/if_inet6", "r");
    if (!f) return -1;
    char b[256]; int r = -1;
    while (fgets(b, sizeof b, f)) {
        unsigned ix, pl, sc, fl; char nm[32];
        if (strncmp(b, addr32, 32) || sscanf(b + 33, "%x %x %x %x %31s", &ix, &pl, &sc, &fl, nm) != 5) continue;
        if (!strcmp(nm, ifn)) { r = (int)fl; break; }
    }
    fclose(f);
    return r;
}

/* vif addresses of the initial namespace are listed in /proc/net/if_inet6 with their DAD flags. */
static void tun6_proc_cases(void)
{
    int nl = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    char tn[IFNAMSIZ];
    int tp = tun_open("tap%d", F_TAP | F_NO_PI, tn);
    if (tp < 0 || nl < 0) { CHECK("proc6_tap_create", 0); return; }
    set_addr(tn, "10.9.0.1", "255.255.255.0");
    struct in6_addr a2, allnodes;
    inet_pton(AF_INET6, "fd00:9::2", &a2);
    inet_pton(AF_INET6, "ff02::1", &allnodes);
    CHECK("proc6_addr_add", addr6_add(nl, tn, "fd00:9::1", 64) == 0 && addr6_add(nl, tn, "fd00:9::2", 64) == 0);
    char x1[40] = "fd00" "0009" "0000" "0000" "0000" "0000" "0000" "0001";
    char x2[40] = "fd00" "0009" "0000" "0000" "0000" "0000" "0000" "0002";
    int f1 = proc_inet6_flags(x1, tn);
    CHECK("proc6_vif_listed_tentative", f1 >= 0 && (f1 & 0x40) && !(f1 & 0x800));
    {   /* a defender answers for fd00:9::2 */
        unsigned char f[14 + 40 + 32]; memset(f, 0, sizeof f);
        memcpy(f, "\x33\x33\x00\x00\x00\x01", 6); memcpy(f + 6, p_mac, 6); f[12] = 0x86; f[13] = 0xdd;
        unsigned char *ip = f + 14; ip[0] = 0x60; ip[5] = 32; ip[6] = 58; ip[7] = 255;
        memcpy(ip + 8, &a2, 16); memcpy(ip + 24, &allnodes, 16);
        unsigned char *ic = ip + 40; ic[0] = 136; ic[4] = 0x20; memcpy(ic + 8, &a2, 16);
        ic[24] = 2; ic[25] = 1; memcpy(ic + 26, p_mac, 6);
        uint16_t c = icmp6_csum(ip + 8, ip + 24, ic, 32); ic[2] = c >> 8; ic[3] = c;
        write(tp, f, sizeof f);
    }
    usleep(1500 * 1000);
    int f2 = proc_inet6_flags(x2, tn), f1b = proc_inet6_flags(x1, tn);
    CHECK("proc6_vif_dadfailed", f2 >= 0 && (f2 & 0x800) && (f2 & 0x40));
    CHECK("proc6_vif_permanent", f1b >= 0 && (f1b & 0x80) && !(f1b & 0x40) && !(f1b & 0x800));
    close(tp);
}

static int tun6_cases(void)
{
    tun6_proc_cases();

    if (enter_ns() != 0) { printf("tun6: unshare failed\n"); return 1; }
    int nl = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    char tn[IFNAMSIZ];
    int tp = tun_open("tap%d", F_TAP | F_NO_PI, tn);
    CHECK("tun6_tap_create", tp >= 0 && nl >= 0);
    if (tp < 0 || nl < 0) return 1;
    CHECK("tun6_tap_up", set_addr(tn, "10.7.0.1", "255.255.255.0") == 0);
    struct in6_addr a1, a2, zero = IN6ADDR_ANY_INIT, allnodes;
    inet_pton(AF_INET6, "fd00:7::1", &a1);
    inet_pton(AF_INET6, "fd00:7::2", &a2);
    inet_pton(AF_INET6, "ff02::1", &allnodes);
    CHECK("tun6_addr_add", addr6_add(nl, tn, "fd00:7::1", 64) == 0 && addr6_add(nl, tn, "fd00:7::2", 64) == 0);
    /* RFC 4862: tentative while the NS from :: is out, nothing else uses it */
    int f1 = addr6_flags(nl, "fd00:7::1");
    CHECK("dad_tentative_flag", f1 >= 0 && (f1 & 0x40) && !(f1 & 0x800));
    unsigned char sip[16];
    CHECK("dad_ns_from_unspecified", next_icmp6(tp, 135, (unsigned char *)&a1, sip, 3000) && !memcmp(sip, &zero, 16));
    /* a defender answers for fd00:7::2: NA to ff02::1 */
    {
        unsigned char f[14 + 40 + 32]; memset(f, 0, sizeof f);
        memcpy(f, "\x33\x33\x00\x00\x00\x01", 6); memcpy(f + 6, p_mac, 6); f[12] = 0x86; f[13] = 0xdd;
        unsigned char *ip = f + 14; ip[0] = 0x60; ip[5] = 32; ip[6] = 58; ip[7] = 255;
        memcpy(ip + 8, &a2, 16); memcpy(ip + 24, &allnodes, 16);
        unsigned char *ic = ip + 40; ic[0] = 136; ic[4] = 0x20; memcpy(ic + 8, &a2, 16);
        ic[24] = 2; ic[25] = 1; memcpy(ic + 26, p_mac, 6);
        uint16_t c = icmp6_csum(ip + 8, ip + 24, ic, 32); ic[2] = c >> 8; ic[3] = c;
        CHECK("dad_defend_write", write(tp, f, sizeof f) == (ssize_t)sizeof f);
    }
    usleep(1500 * 1000);
    int f2 = addr6_flags(nl, "fd00:7::2"), f1b = addr6_flags(nl, "fd00:7::1");
    CHECK("dad_failed_flag", f2 >= 0 && (f2 & 0x800) && (f2 & 0x40));
    CHECK("dad_success_clears_tentative", f1b >= 0 && !(f1b & 0x40) && !(f1b & 0x800));
    /* a DADFAILED address is never bound */
    {
        int u = socket(AF_INET6, SOCK_DGRAM, 0);
        struct sockaddr_in6 b = { .sin6_family = AF_INET6, .sin6_addr = a2 };
        CHECK("dad_failed_not_bindable", bind(u, (struct sockaddr *)&b, sizeof b) != 0);
        close(u);
    }
    /* a peer's NS for the now-valid address is answered with an NA */
    {
        unsigned char f[14 + 40 + 32]; memset(f, 0, sizeof f);
        unsigned char sol[16]; memcpy(sol, "\xff\x02\0\0\0\0\0\0\0\0\0\x01\xff", 13); memcpy(sol + 13, ((unsigned char *)&a1) + 13, 3);
        memcpy(f, "\x33\x33", 2); memcpy(f + 2, sol + 12, 4); memcpy(f + 6, p_mac, 6); f[12] = 0x86; f[13] = 0xdd;
        struct in6_addr peer; inet_pton(AF_INET6, "fd00:7::99", &peer);
        unsigned char *ip = f + 14; ip[0] = 0x60; ip[5] = 32; ip[6] = 58; ip[7] = 255;
        memcpy(ip + 8, &peer, 16); memcpy(ip + 24, sol, 16);
        unsigned char *ic = ip + 40; ic[0] = 135; memcpy(ic + 8, &a1, 16);
        ic[24] = 1; ic[25] = 1; memcpy(ic + 26, p_mac, 6);
        uint16_t c = icmp6_csum(ip + 8, ip + 24, ic, 32); ic[2] = c >> 8; ic[3] = c;
        write(tp, f, sizeof f);
        CHECK("ns_answered_with_na", next_icmp6(tp, 136, (unsigned char *)&a1, NULL, 3000));
    }
    close(tp);
    close(nl);
    printf("tun6_cases: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}
static int tun6_l3_cases(void)
{
    if (enter_ns() != 0) { printf("tun6_l3: unshare failed\n"); return 1; }
    int nl = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    /* IFF_TUN (L3): packets carry ethertype 0x86dd in the PI header; v6 on tun answers no DAD (NOARP) */
    {
        char un[IFNAMSIZ];
        int tf = tun_open("tun%d", F_TUN, un);
        CHECK("tun6_create_pi", tf >= 0);
        CHECK("tun6_up", set_addr(un, "10.8.0.1", "255.255.255.0") == 0);
        CHECK("tun6_addr_add", addr6_add(nl, un, "fd00:8::1", 64) == 0);
        int fl = addr6_flags(nl, "fd00:8::1");
        CHECK("tun6_noarp_no_dad", fl >= 0 && !(fl & 0x40));
        int u = socket(AF_INET6, SOCK_DGRAM, 0);
        struct sockaddr_in6 d = { .sin6_family = AF_INET6, .sin6_port = htons(7777) };
        inet_pton(AF_INET6, "fd00:8::2", &d.sin6_addr);
        sendto(u, "v6", 2, 0, (struct sockaddr *)&d, sizeof d);
        unsigned char b[1600]; int got = 0, n;
        for (int i = 0; i < 10 && !got; i++) {
            n = rd_timeout(tf, b, sizeof b, 3000);
            if (n < 0) break;
            /* no NS may leak to a L3 reader (it cannot answer; the stack proxies it) */
            if (n >= 4 + 40 && b[2] == 0x86 && b[3] == 0xdd && b[4] >> 4 == 6 && b[4 + 6] == 17) got = 1;
            if (n >= 4 + 40 && b[4 + 6] == 58 && b[4 + 40] == 135) { CHECK("tun6_no_ns_leak", 0); }
        }
        CHECK("tun6_pi_ethertype_86dd", got && memcmp(b + 4 + 24, &d.sin6_addr, 16) == 0 && memcmp(b + 4 + 40 + 8, "v6", 2) == 0);
        /* write a v6 packet back: PI says 86dd, a UDP socket receives it */
        int r = socket(AF_INET6, SOCK_DGRAM, 0);
        struct sockaddr_in6 me = { .sin6_family = AF_INET6, .sin6_port = htons(7778) };
        inet_pton(AF_INET6, "fd00:8::1", &me.sin6_addr);
        {   /* a fresh netns has lo down: only the wildcard binds until it is up */
            int ls = socket(AF_INET, SOCK_DGRAM, 0); struct ifreq lr; memset(&lr, 0, sizeof lr); strcpy(lr.ifr_name, "lo");
            ioctl(ls, SIOCGIFFLAGS, &lr); lr.ifr_flags |= IFF_UP; ioctl(ls, SIOCSIFFLAGS, &lr); close(ls);
        }
        struct sockaddr_in6 any = me;
        CHECK("tun6_bind", bind(r, (struct sockaddr *)&any, sizeof any) == 0);
        unsigned char pk[4 + 40 + 8 + 2]; memset(pk, 0, sizeof pk);
        pk[2] = 0x86; pk[3] = 0xdd;
        unsigned char *ip = pk + 4; ip[0] = 0x60; ip[5] = 10; ip[6] = 17; ip[7] = 64;
        memcpy(ip + 8, &d.sin6_addr, 16); memcpy(ip + 24, &me.sin6_addr, 16);
        unsigned char *ud = ip + 40; ud[0] = 0x1e; ud[1] = 0x61; ud[2] = 0x1e; ud[3] = 0x62; ud[5] = 10;
        memcpy(ud + 8, "hi", 2);
        uint16_t c = icmp6_csum(ip + 8, ip + 24, ud, 10);
        /* UDP csum uses next header 17, not 58: recompute with the pseudo header */
        {
            unsigned char ph[40 + 10]; memset(ph, 0, 40); memcpy(ph, ip + 8, 32); ph[35] = 10; ph[39] = 17; memcpy(ph + 40, ud, 10);
            c = csum16(ph, 50); if (!c) c = 0xffff;
        }
        ud[6] = c >> 8; ud[7] = c;
        CHECK("tun6_write_v6", write(tf, pk, sizeof pk) == (ssize_t)sizeof pk);
        struct pollfd pf = { r, POLLIN, 0 };
        char rbuf[16]; int rn = poll(&pf, 1, 3000) > 0 ? (int)recv(r, rbuf, sizeof rbuf, 0) : -1;
        CHECK("tun6_udp_delivered", rn == 2 && !memcmp(rbuf, "hi", 2));
        close(r); close(u); close(tf);
    }
    printf("tun6_l3_cases: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}

/* ---- persistent interfaces attached from several threads ---------------- */
#define PERSIST_ROUNDS 400
struct pt { const char *name; int fd, ok, busy, other; };

static void *persist_round(void *v)
{
    struct pt *p = v;
    for (int i = 0; i < PERSIST_ROUNDS; i++) {
        int fd = tun_open(p->name, F_TAP | F_NO_PI, NULL);
        if (fd >= 0) { p->ok++; close(fd); }
        else if (errno == EBUSY) p->busy++;
        else p->other++;
    }
    return NULL;
}

static void *attach_same(void *v)
{
    struct pt *p = v;
    struct ifreq ifr;
    memset(&ifr, 0, sizeof ifr);
    strcpy(ifr.ifr_name, p->name);
    ifr.ifr_flags = F_TAP | F_NO_PI;
    if (ioctl(p->fd, TUNSETIFF, &ifr) == 0) p->ok++;
    else if (errno == EBUSY) p->busy++;
    else p->other++;
    return NULL;
}

static int if_there(const char *name)
{
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    struct ifreq ifr;
    memset(&ifr, 0, sizeof ifr);
    strcpy(ifr.ifr_name, name);
    int r = ioctl(s, SIOCGIFINDEX, &ifr) == 0;
    close(s);
    return r;
}

static int link_set(int s, const char *ifn, const char *to, int nsfd)
{
    struct ifinfomsg i;
    struct nlb m;
    memset(&i, 0, sizeof i);
    i.ifi_index = if_nametoindex(ifn);
    nl_begin(&m, RTM_NEWLINK, 0, &i, sizeof i);
    if (to) nl_attr(&m, IFLA_IFNAME, to, strlen(to) + 1);
    if (nsfd >= 0) nl_attr(&m, IFLA_NET_NS_FD, &nsfd, 4);
    return nl_do(s, &m);
}

/* Persistence belongs to the interface, not to its name or namespace. */
static void persist_follow(void)
{
    int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    int fd = tun_open("pr0", F_TAP | F_NO_PI, NULL);
    CHECK("persist_follow_create", fd >= 0 && ioctl(fd, TUNSETPERSIST, 1L) == 0);
    if (fd >= 0) close(fd);
    CHECK("persist_rename", link_set(s, "pr0", "pr1", -1) == 0 && if_there("pr1") && !if_there("pr0"));
    fd = tun_open("pr1", F_TAP | F_NO_PI, NULL);
    if (fd >= 0) close(fd);
    CHECK("persist_after_rename", fd >= 0 && if_there("pr1"));
    /* The old name is nobody's: a new interface, gone at close. */
    fd = tun_open("pr0", F_TAP | F_NO_PI, NULL);
    if (fd >= 0) close(fd);
    CHECK("persist_old_name_is_free", fd >= 0 && !if_there("pr0"));
    /* Into another namespace: there it is persistent, here the name is free. */
    int here = open("/proc/self/ns/net", O_RDONLY);
    int up = here >= 0 && unshare(CLONE_NEWNET) == 0;
    int there = open("/proc/self/ns/net", O_RDONLY);
    up = up && there >= 0 && setns(here, CLONE_NEWNET) == 0;
    CHECK("persist_move", up && link_set(s, "pr1", NULL, there) == 0 && !if_there("pr1"));
    fd = tun_open("pr1", F_TAP | F_NO_PI, NULL);
    if (fd >= 0) close(fd);
    CHECK("persist_moved_name_is_free", fd >= 0 && !if_there("pr1"));
    up = up && setns(there, CLONE_NEWNET) == 0;
    fd = tun_open("pr1", F_TAP | F_NO_PI, NULL);
    if (fd >= 0) close(fd);
    CHECK("persist_after_move", up && fd >= 0 && if_there("pr1"));
    close(s); close(here); close(there);
}

/* A child without capabilities attaches `name`: 0, or its errno. */
static int attach_as(const char *name, uid_t uid, gid_t gid, int ngroups, gid_t sup)
{
    pid_t c = fork();
    if (c == 0) {
        int fd = open("/dev/net/tun", O_RDWR);
        if (fd < 0 || setgroups(ngroups, &sup) != 0 || setresgid(gid, gid, gid) != 0 || setresuid(uid, uid, uid) != 0) _exit(250);
        struct ifreq r;
        memset(&r, 0, sizeof r);
        strcpy(r.ifr_name, name);
        r.ifr_flags = F_TAP | F_NO_PI;
        _exit(ioctl(fd, TUNSETIFF, &r) == 0 ? 0 : errno);
    }
    int st = 0;
    waitpid(c, &st, 0);
    return WIFEXITED(st) ? WEXITSTATUS(st) : -1;
}

/* The owner and the group of a persistent interface: what is set must fit.
 * In the initial user namespace: the children change to other ids. */
static int persist_group(void)
{
    if (unshare(CLONE_NEWNET) != 0) { printf("persist_group: FAIL (unshare errno %d)\n", errno); return 1; }
    int fd = tun_open("pg0", F_TAP | F_NO_PI, NULL);
    CHECK("persist_group_create", fd >= 0 && ioctl(fd, TUNSETPERSIST, 1L) == 0 && ioctl(fd, TUNSETGROUP, 77L) == 0);
    if (fd >= 0) close(fd);
    CHECK("persist_group_effective", attach_as("pg0", 1000, 77, 0, 0) == 0);
    CHECK("persist_group_supplementary", attach_as("pg0", 1000, 1000, 1, 77) == 0);
    CHECK("persist_group_other", attach_as("pg0", 1000, 1000, 0, 0) == EPERM);
    fd = tun_open("pg0", F_TAP | F_NO_PI, NULL);
    CHECK("persist_group_and_owner", fd >= 0 && ioctl(fd, TUNSETOWNER, 1000L) == 0);
    if (fd >= 0) close(fd);
    CHECK("persist_both_fit", attach_as("pg0", 1000, 77, 0, 0) == 0);
    CHECK("persist_owner_only", attach_as("pg0", 1000, 1000, 0, 0) == EPERM);
    CHECK("persist_group_only", attach_as("pg0", 1001, 77, 0, 0) == EPERM);
    fd = tun_open("pg0", F_TAP | F_NO_PI, NULL);
    CHECK("persist_group_off", fd >= 0 && ioctl(fd, TUNSETPERSIST, 0L) == 0);
    if (fd >= 0) close(fd);
    printf("persist_group: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}

/* The owner is a number of the caller's user namespace, like the ids of who attaches. */
static int persist_mapped_body(int go)
{
    char c;
    if (read(go, &c, 1) != 1 || setgid(0) != 0 || setuid(0) != 0) { printf("persist_mapped: FAIL (setup errno %d)\n", errno); return 1; }
    int fd = tun_open("pm0", F_TAP | F_NO_PI, NULL);
    CHECK("persist_mapped_create", fd >= 0 && ioctl(fd, TUNSETPERSIST, 1L) == 0);
    CHECK("persist_mapped_owner", ioctl(fd, TUNSETOWNER, 5L) == 0);
    CHECK("persist_mapped_beyond", ioctl(fd, TUNSETOWNER, 5000L) < 0 && errno == EINVAL && ioctl(fd, TUNSETGROUP, 5000L) < 0 && errno == EINVAL);
    CHECK("persist_mapped_none", ioctl(fd, TUNSETOWNER, -1L) < 0 && errno == EINVAL);
    if (fd >= 0) close(fd);
    CHECK("persist_mapped_attach", attach_as("pm0", 5, 5, 0, 0) == 0);
    CHECK("persist_mapped_other", attach_as("pm0", 6, 6, 0, 0) == EPERM);
    fd = tun_open("pm0", F_TAP | F_NO_PI, NULL);
    CHECK("persist_mapped_group", fd >= 0 && ioctl(fd, TUNSETGROUP, 7L) == 0);
    if (fd >= 0) close(fd);
    CHECK("persist_mapped_both", attach_as("pm0", 5, 7, 0, 0) == 0 && attach_as("pm0", 5, 5, 0, 0) == EPERM);
    fd = tun_open("pm0", F_TAP | F_NO_PI, NULL);
    CHECK("persist_mapped_off", fd >= 0 && ioctl(fd, TUNSETPERSIST, 0L) == 0);
    if (fd >= 0) close(fd);
    printf("persist_mapped: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}

static int persist_mapped(void)
{
    int up[2], go[2], ok = 1;
    char c = 0;
    if (pipe(up) || pipe(go)) return 1;
    pid_t p = fork();
    if (p == 0) {
        close(up[0]); close(go[1]);
        if (enter_ns() != 0 || write(up[1], &c, 1) != 1) _exit(1);
        _exit(persist_mapped_body(go[0]));
    }
    close(up[1]); close(go[0]);
    ok = read(up[0], &c, 1) == 1;
    for (int i = 0; ok && i < 2; i++) {
        char path[64];
        snprintf(path, sizeof path, "/proc/%d/%s", (int)p, i ? "gid_map" : "uid_map");
        int fd = open(path, O_WRONLY);
        ok = fd >= 0 && write(fd, "0 100000 1000\n", 14) == 14;
        if (fd >= 0) close(fd);
    }
    CHECK("persist_mapped_maps", ok);
    if (ok) ok = write(go[1], &c, 1) == 1;
    close(go[1]); close(up[0]);
    int st = 0;
    waitpid(p, &st, 0);
    return !(ok && WIFEXITED(st) && WEXITSTATUS(st) == 0);
}

static int persist_cases(void)
{
    static const char *names[2] = { "pa0", "pb0" };
    if (enter_ns() != 0) { printf("persist: FAIL (unshare errno %d)\n", errno); return 1; }
    for (int i = 0; i < 2; i++) {
        int fd = tun_open(names[i], F_TAP | F_NO_PI, NULL);
        CHECK("persist_create", fd >= 0 && ioctl(fd, TUNSETPERSIST, 1L) == 0);
        /* No id is mapped in this user namespace. */
        CHECK("persist_owner_unmapped", ioctl(fd, TUNSETOWNER, (long)i + 1) < 0 && errno == EINVAL);
        if (fd >= 0) close(fd);
    }
    /* One thread per interface: nobody else uses it, so every attach succeeds. */
    struct pt p[4] = { { names[0] }, { names[1] }, { names[0] }, { names[1] } };
    pthread_t t[4];
    for (int i = 0; i < 2; i++) pthread_create(&t[i], NULL, persist_round, &p[i]);
    for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
    CHECK("persist_two_threads", p[0].ok == PERSIST_ROUNDS && p[1].ok == PERSIST_ROUNDS);
    /* Two threads per interface: attached or busy, nothing else. */
    for (int i = 0; i < 4; i++) { p[i].ok = p[i].busy = p[i].other = 0; pthread_create(&t[i], NULL, persist_round, &p[i]); }
    for (int i = 0; i < 4; i++) pthread_join(t[i], NULL);
    CHECK("persist_four_threads", p[0].other + p[1].other + p[2].other + p[3].other == 0);
    CHECK("persist_both_there", if_there(names[0]) && if_there(names[1]));
    /* A persistent tap is not a tun, and stays listed after the refusal. */
    CHECK("persist_wrong_kind", tun_open(names[0], F_TUN | F_NO_PI, NULL) < 0 && errno == EINVAL);
    /* Without persistence the next close removes each. */
    for (int i = 0; i < 2; i++) {
        int fd = tun_open(names[i], F_TAP | F_NO_PI, NULL);
        CHECK("persist_off", fd >= 0 && ioctl(fd, TUNSETPERSIST, 0L) == 0);
        if (fd >= 0) close(fd);
        CHECK("persist_off_gone", !if_there(names[i]));
    }
    /* Two threads attach one open file: one interface, and none after close. */
    int good = 1;
    for (int r = 0; r < 100; r++) {
        int fd = open("/dev/net/tun", O_RDWR);
        struct pt q[2] = { { "qa0", fd }, { "qb0", fd } };
        for (int i = 0; i < 2; i++) pthread_create(&t[i], NULL, attach_same, &q[i]);
        for (int i = 0; i < 2; i++) pthread_join(t[i], NULL);
        good &= fd >= 0 && q[0].ok + q[1].ok == 1 && q[0].busy + q[1].busy == 1;
        close(fd);
        good &= !if_there("qa0") && !if_there("qb0");
    }
    CHECK("attach_one_open_once", good);
    persist_follow();
    printf("persist_cases: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}

/* Namespaces with a persistent interface come and go: its number is given back. */
static int persist_ns_cases(void)
{
    int good = 1;
    for (int r = 0; r < 40 && good; r++) {
        pid_t c = fork();
        if (c == 0) {
            if (enter_ns() != 0) _exit(2);
            int fresh = !if_there("pn0");
            int fd = tun_open("pn0", F_TAP | F_NO_PI, NULL);
            _exit(fresh && fd >= 0 && ioctl(fd, TUNSETPERSIST, 1L) == 0 ? 0 : 1);
        }
        int st = 0;
        waitpid(c, &st, 0);
        good = WIFEXITED(st) && WEXITSTATUS(st) == 0;
        /* The network daemon frees a dead namespace's interfaces shortly after. */
        usleep(100000);
    }
    CHECK("persist_goes_with_namespace", good);
    return nfail != 0;
}

/* The first interface with an IPv4 subnet of /8../28 that is no loopback and no tun: its address and mask. */
static int nic_subnet(uint32_t *addr, uint32_t *mask)
{
    int s = socket(AF_INET, SOCK_DGRAM, 0), found = 0;
    struct if_nameindex *ni = if_nameindex();
    for (struct if_nameindex *i = ni; i && i->if_index && !found; i++) {
        struct ifreq r;
        if (strncmp(i->if_name, "eth", 3) && strncmp(i->if_name, "en", 2) && strncmp(i->if_name, "wl", 2)) continue;
        memset(&r, 0, sizeof r);
        strncpy(r.ifr_name, i->if_name, IFNAMSIZ - 1);
        if (ioctl(s, SIOCGIFADDR, &r) < 0) continue;
        *addr = ntohl(((struct sockaddr_in *)&r.ifr_addr)->sin_addr.s_addr);
        if (ioctl(s, SIOCGIFNETMASK, &r) < 0) continue;
        *mask = ntohl(((struct sockaddr_in *)&r.ifr_netmask)->sin_addr.s_addr);
        found = *addr && *mask >= 0xff000000u && *mask <= 0xfffffff0u;
    }
    if (ni) if_freenameindex(ni);
    close(s);
    return found;
}

static int host_route(int s, int type, uint32_t dst, int oif)
{
    struct rtmsg r = { .rtm_family = AF_INET, .rtm_dst_len = 32, .rtm_table = RT_TABLE_MAIN,
                       .rtm_protocol = RTPROT_BOOT, .rtm_scope = RT_SCOPE_LINK, .rtm_type = RTN_UNICAST };
    struct nlb m;
    uint32_t d = htonl(dst);
    nl_begin(&m, type, type == RTM_NEWROUTE ? NLM_F_CREATE | NLM_F_EXCL : 0, &r, sizeof r);
    nl_attr(&m, RTA_DST, &d, 4);
    nl_attr(&m, RTA_OIF, &oif, 4);
    return nl_do(s, &m);
}

/* The interface RTM_GETROUTE names for `dst`, 0 without one. */
static int route_oif(int s, uint32_t dst)
{
    struct rtmsg r = { .rtm_family = AF_INET, .rtm_dst_len = 32 };
    struct nlb m;
    uint32_t d = htonl(dst);
    char b[2048];
    nl_begin(&m, RTM_GETROUTE, 0, &r, sizeof r);
    nl_attr(&m, RTA_DST, &d, 4);
    ((struct nlmsghdr *)m.b)->nlmsg_len = m.len;
    if (send(s, m.b, m.len, 0) != m.len) return 0;
    ssize_t n = recv(s, b, sizeof b, 0);
    struct nlmsghdr *h = (struct nlmsghdr *)b;
    if (n < (ssize_t)NLMSG_HDRLEN || h->nlmsg_type != RTM_NEWROUTE) return 0;
    int al = RTM_PAYLOAD(h);
    for (struct rtattr *a = RTM_RTA(NLMSG_DATA(h)); RTA_OK(a, al); a = RTA_NEXT(a, al))
        if (a->rta_type == RTA_OIF) return *(int *)RTA_DATA(a);
    return 0;
}

/* Does a datagram to `dst` come out of the tun `fd`? */
static int out_of_tun(int fd, uint32_t dst)
{
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(9), .sin_addr.s_addr = htonl(dst) };
    int u = socket(AF_INET, SOCK_DGRAM, 0), got = 0;
    unsigned char b[2048];
    sendto(u, "hr", 2, 0, (struct sockaddr *)&to, sizeof to);
    for (int i = 0, n; i < 8 && !got && (n = rd_timeout(fd, b, sizeof b, 500)) > 0; i++)
        got = n >= 20 && b[0] >> 4 == 4 && !memcmp(b + 16, &to.sin_addr, 4);
    close(u);
    return got;
}

static int host_route_cases(void)
{
    uint32_t addr, mask;
    if (!nic_subnet(&addr, &mask)) { printf("hostroute: SKIP (no NIC with an IPv4 subnet)\n"); return 0; }
    /* Two neighbours near the end of the subnet, neither this host nor the broadcast address. */
    uint32_t far = (addr | ~mask) - 3, near = far - 1;
    if (far == addr) far--, near--;
    if (near == addr) near--;
    int fd = tun_open("hrt0", F_TUN | F_NO_PI, NULL), s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    CHECK("hostroute_setup", fd >= 0 && s >= 0 && set_addr("hrt0", "10.231.7.1", "255.255.255.0") == 0);
    int tun = if_nametoindex("hrt0"), nic = route_oif(s, far);
    CHECK("hostroute_nic_before", nic && nic != tun);
    CHECK("hostroute_add", host_route(s, RTM_NEWROUTE, far, tun) == 0);
    CHECK("hostroute_lookup", route_oif(s, far) == tun);
    CHECK("hostroute_traffic", out_of_tun(fd, far));
    CHECK("hostroute_neighbour_stays", route_oif(s, near) == nic && !out_of_tun(fd, near));
    CHECK("hostroute_del", host_route(s, RTM_DELROUTE, far, tun) == 0);
    CHECK("hostroute_nic_after", route_oif(s, far) == nic && !out_of_tun(fd, far));
    /* The address of the NIC stays its own. */
    CHECK("hostroute_own_add", host_route(s, RTM_NEWROUTE, addr, tun) == 0);
    CHECK("hostroute_own_address", !out_of_tun(fd, addr));
    host_route(s, RTM_DELROUTE, addr, tun);
    close(s); close(fd);
    printf("host_route_cases: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}

/* An IPv4 route of the main table over `oif`; `gw` 0 for none. 0 or the errno. */
static int route4(int s, int type, uint32_t dst, int plen, uint32_t gw, int oif)
{
    struct rtmsg r = { .rtm_family = AF_INET, .rtm_dst_len = plen, .rtm_table = RT_TABLE_MAIN, .rtm_protocol = RTPROT_BOOT,
                       .rtm_scope = gw ? RT_SCOPE_UNIVERSE : RT_SCOPE_LINK, .rtm_type = RTN_UNICAST };
    struct nlb m;
    uint32_t d = htonl(dst), g = htonl(gw);
    nl_begin(&m, type, type == RTM_NEWROUTE ? NLM_F_CREATE | NLM_F_EXCL : 0, &r, sizeof r);
    nl_attr(&m, RTA_DST, &d, 4);
    if (gw) nl_attr(&m, RTA_GATEWAY, &g, 4);
    nl_attr(&m, RTA_OIF, &oif, 4);
    return nl_do(s, &m);
}

/* An IPv6 route over `oif`; `gw` NULL for none, `metric` 0 for the kernel's choice. 0 or the errno. */
static int route6_gw(int s, int type, const char *dst, int plen, const char *gw, int oif, uint32_t metric)
{
    struct rtmsg r = { .rtm_family = AF_INET6, .rtm_dst_len = plen, .rtm_table = RT_TABLE_MAIN, .rtm_protocol = RTPROT_BOOT,
                       .rtm_scope = RT_SCOPE_UNIVERSE, .rtm_type = RTN_UNICAST };
    struct nlb m;
    struct in6_addr d, g;
    inet_pton(AF_INET6, dst, &d);
    nl_begin(&m, type, type == RTM_NEWROUTE ? NLM_F_CREATE | NLM_F_EXCL : 0, &r, sizeof r);
    if (plen) nl_attr(&m, RTA_DST, &d, 16);
    if (gw) { inet_pton(AF_INET6, gw, &g); nl_attr(&m, RTA_GATEWAY, &g, 16); }
    if (oif) nl_attr(&m, RTA_OIF, &oif, 4);
    if (metric) nl_attr(&m, RTA_PRIORITY, &metric, 4);
    return nl_do(s, &m);
}

/* The same without a gateway. */
static int route6(int s, int type, const char *dst, int plen, int oif) { return route6_gw(s, type, dst, plen, NULL, oif, 0); }

/* The interface RTM_GETROUTE names for the IPv6 address `dst`, 0 without one. */
static int route6_oif(int s, const char *dst)
{
    struct rtmsg r = { .rtm_family = AF_INET6, .rtm_dst_len = 128 };
    struct nlb m;
    struct in6_addr d;
    char b[2048];
    inet_pton(AF_INET6, dst, &d);
    nl_begin(&m, RTM_GETROUTE, 0, &r, sizeof r);
    nl_attr(&m, RTA_DST, &d, 16);
    ((struct nlmsghdr *)m.b)->nlmsg_len = m.len;
    if (send(s, m.b, m.len, 0) != m.len) return 0;
    ssize_t n = recv(s, b, sizeof b, 0);
    struct nlmsghdr *h = (struct nlmsghdr *)b;
    if (n < (ssize_t)NLMSG_HDRLEN || h->nlmsg_type != RTM_NEWROUTE) return 0;
    int al = RTM_PAYLOAD(h);
    for (struct rtattr *a = RTM_RTA(NLMSG_DATA(h)); RTA_OK(a, al); a = RTA_NEXT(a, al))
        if (a->rta_type == RTA_OIF) return *(int *)RTA_DATA(a);
    return 0;
}

/* Which neighbour does the link behind `fd` (Ethernet frames) ask for when datagrams go to `dst`? 1: `want`, -1: `other`, 0: neither
 * within `tries` half seconds. */
static int nd_asks(int fd, const char *dst, const char *want, const char *other, int tries)
{
    struct sockaddr_in6 to = { .sin6_family = AF_INET6, .sin6_port = htons(9) };
    struct in6_addr w, o;
    unsigned char b[2048];
    inet_pton(AF_INET6, dst, &to.sin6_addr);
    inet_pton(AF_INET6, want, &w);
    inet_pton(AF_INET6, other, &o);
    int u = socket(AF_INET6, SOCK_DGRAM, 0), got = 0;
    while (rd_timeout(fd, b, sizeof b, 0) > 0) ;
    for (int k = 0; k < tries && !got; k++) {
        sendto(u, "nd", 2, 0, (struct sockaddr *)&to, sizeof to);
        for (int i = 0, n; i < 32 && !got && (n = rd_timeout(fd, b, sizeof b, 500)) > 0; i++) {
            if (n < 14 + 40 + 24 || b[12] != 0x86 || b[13] != 0xdd || b[14 + 6] != 58 || b[14 + 40] != 135) continue;
            if (!memcmp(b + 14 + 48, &w, 16)) got = 1;
            else if (!memcmp(b + 14 + 48, &o, 16)) got = -1;
        }
    }
    close(u);
    return got;
}

/* Does the stack behind tap `fd` ask for the address `want` when a datagram goes to `dst`? Not if it asks for `dst` first. */
static int arp_asks(int fd, uint32_t dst, uint32_t want)
{
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(9), .sin_addr.s_addr = htonl(dst) };
    int u = socket(AF_INET, SOCK_DGRAM, 0), got = 0;
    unsigned char b[2048];
    sendto(u, "gw", 2, 0, (struct sockaddr *)&to, sizeof to);
    for (int i = 0, n; i < 32 && !got && (n = rd_timeout(fd, b, sizeof b, 3000)) > 0; i++) {
        if (n < 42 || b[12] != 8 || b[13] != 6 || b[21] != 1) continue;
        uint32_t t = (uint32_t)b[38] << 24 | b[39] << 16 | b[40] << 8 | b[41];
        if (t == want) got = 1;
        else if (t == dst) got = -1;
    }
    close(u);
    return got == 1;
}

/* Does a datagram to `dst` come out of the tun `fd` (IFF_NO_PI)? */
static int out_of_tun6(int fd, const char *dst)
{
    struct sockaddr_in6 to = { .sin6_family = AF_INET6, .sin6_port = htons(9) };
    inet_pton(AF_INET6, dst, &to.sin6_addr);
    int u = socket(AF_INET6, SOCK_DGRAM, 0), got = 0;
    unsigned char b[2048];
    sendto(u, "r6", 2, 0, (struct sockaddr *)&to, sizeof to);
    for (int i = 0, n; i < 16 && !got && (n = rd_timeout(fd, b, sizeof b, 500)) > 0; i++)
        got = n >= 40 && b[0] >> 4 == 6 && !memcmp(b + 24, &to.sin6_addr, 16);
    close(u);
    return got;
}

static int link_up(const char *ifn, int up)
{
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    struct ifreq ifr;
    memset(&ifr, 0, sizeof ifr);
    strcpy(ifr.ifr_name, ifn);
    int rc = ioctl(s, SIOCGIFFLAGS, &ifr);
    ifr.ifr_flags = up ? ifr.ifr_flags | IFF_UP : ifr.ifr_flags & ~IFF_UP;
    rc |= ioctl(s, SIOCSIFFLAGS, &ifr);
    close(s);
    return rc;
}

/* Routes over the tun `fd`, interface `ui`, are deleted by their prefix alone, and by their gateway `gw` while the link is down. */
static void route6_del_cases(int s, int fd, const char *ifn, int ui, const char *gw)
{
    CHECK("route6_del_prefix_add", route6(s, RTM_NEWROUTE, "fd00:d::", 64, ui) == 0 && out_of_tun6(fd, "fd00:d::5"));
    CHECK("route6_del_prefix", route6(s, RTM_DELROUTE, "fd00:d::", 64, 0) == 0);
    CHECK("route6_del_prefix_gone", !out_of_tun6(fd, "fd00:d::5"));
    CHECK("route6_del_prefix_again", route6(s, RTM_DELROUTE, "fd00:d::", 64, 0) == ESRCH);
    CHECK("route6_del_gateway_add", route6_gw(s, RTM_NEWROUTE, "fd00:26::", 64, gw, 0, 0) == 0 && out_of_tun6(fd, "fd00:26::5"));
    CHECK("route6_del_gateway_other", route6_gw(s, RTM_DELROUTE, "fd00:26::", 64, "fd00:27::1", 0, 0) == ESRCH);
    CHECK("route6_del_gateway_down", link_up(ifn, 0) == 0 && route6_gw(s, RTM_DELROUTE, "fd00:26::", 64, gw, 0, 0) == 0);
    CHECK("route6_del_gateway_gone", link_up(ifn, 1) == 0 && !out_of_tun6(fd, "fd00:26::5")
          && route6_gw(s, RTM_DELROUTE, "fd00:26::", 64, gw, ui, 0) == ESRCH);
}

/* Do a datagram and a TCP connection to the host's own address `ip` arrive here, with nothing for it on the tun `fd`? */
static int stays_local6(int fd, const char *ip)
{
    struct sockaddr_in6 a = { .sin6_family = AF_INET6 };
    socklen_t al = sizeof a;
    unsigned char b[2048];
    int ok = 1, one = 0;
    inet_pton(AF_INET6, ip, &a.sin6_addr);
    while (rd_timeout(fd, b, sizeof b, 0) > 0) ;

    int r = socket(AF_INET6, SOCK_DGRAM, 0), u = socket(AF_INET6, SOCK_DGRAM, 0);
    ok &= bind(r, (struct sockaddr *)&a, sizeof a) == 0 && getsockname(r, (struct sockaddr *)&a, &al) == 0;
    ok &= sendto(u, "own", 3, 0, (struct sockaddr *)&a, sizeof a) == 3 && rd_timeout(r, b, sizeof b, 3000) == 3;
    if (!ok) printf("stays_local6: no datagram\n");
    close(u); close(r);

    a.sin6_port = 0;
    int l = socket(AF_INET6, SOCK_STREAM, 0), c = socket(AF_INET6, SOCK_STREAM | SOCK_NONBLOCK, 0);
    int tcp = bind(l, (struct sockaddr *)&a, sizeof a) == 0 && listen(l, 1) == 0 && getsockname(l, (struct sockaddr *)&a, &al) == 0;
    struct pollfd p = { c, POLLOUT, 0 };
    socklen_t ol = sizeof one;
    tcp = tcp && (connect(c, (struct sockaddr *)&a, sizeof a) == 0 || errno == EINPROGRESS) && poll(&p, 1, 5000) == 1
          && getsockopt(c, SOL_SOCKET, SO_ERROR, &one, &ol) == 0 && one == 0;
    if (!tcp) printf("stays_local6: no connection\n");
    close(c); close(l);

    for (int n; (n = rd_timeout(fd, b, sizeof b, 500)) > 0; )
        if (n >= 40 && b[0] >> 4 == 6 && !memcmp(b + 24, &a.sin6_addr, 16)) { ok = 0; printf("stays_local6: packet on the tun\n"); }
    return ok && tcp;
}

/* In a namespace of its own: the next hop of an exact route inside a link's subnet, IPv6 routes without a gateway, and how
 * many routes a link's stack takes. */
static int route_cases(void)
{
    if (enter_ns() != 0) { printf("route: unshare failed\n"); return 1; }
    int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);

    int tap = tun_open("rtap0", F_TAP | F_NO_PI, NULL);
    CHECK("route_tap", s >= 0 && tap >= 0 && set_addr("rtap0", "10.232.0.1", "255.255.255.0") == 0);
    int ti = if_nametoindex("rtap0");
    uint32_t net = 0x0ae80000u, gw = net + 2, far = net + 50, near = net + 60;
    CHECK("route_gateway_add", route4(s, RTM_NEWROUTE, far, 32, gw, ti) == 0);
    CHECK("route_gateway_next_hop", arp_asks(tap, far, gw));
    CHECK("route_gateway_neighbour_stays", arp_asks(tap, near, near));
    CHECK("route_gateway_del", route4(s, RTM_DELROUTE, far, 32, gw, ti) == 0);
    CHECK("route_gateway_direct_after", arp_asks(tap, far, far));
    close(tap);

    int tun = tun_open("rtun0", F_TUN | F_NO_PI, NULL);
    CHECK("route_tun", tun >= 0 && set_addr("rtun0", "10.233.0.1", "255.255.255.0") == 0 && addr6_add(s, "rtun0", "fd00:9::1", 64) == 0);
    int ui = if_nametoindex("rtun0");
    CHECK("route6_none", !out_of_tun6(tun, "fd00:a::5"));
    CHECK("route6_add", route6(s, RTM_NEWROUTE, "fd00:a::", 64, ui) == 0);
    CHECK("route6_traffic", out_of_tun6(tun, "fd00:a::5"));
    CHECK("route6_host_add", route6(s, RTM_NEWROUTE, "fd00:b::7", 128, ui) == 0);
    CHECK("route6_host_traffic", out_of_tun6(tun, "fd00:b::7") && !out_of_tun6(tun, "fd00:b::8"));
    CHECK("route6_del", route6(s, RTM_DELROUTE, "fd00:a::", 64, ui) == 0 && route6(s, RTM_DELROUTE, "fd00:b::7", 128, ui) == 0);
    CHECK("route6_gone", !out_of_tun6(tun, "fd00:a::5"));

    /* A default route without a gateway. */
    CHECK("route6_default_add", route6(s, RTM_NEWROUTE, "::", 0, ui) == 0);
    CHECK("route6_default_traffic", out_of_tun6(tun, "2001:db8:5::5"));
    CHECK("route6_default_del", route6(s, RTM_DELROUTE, "::", 0, ui) == 0 && !out_of_tun6(tun, "2001:db8:5::5"));
    route6_del_cases(s, tun, "rtun0", ui, "fd00:9::9");

    /* A second link: a host route over it is longer than the subnet of the first, and of two equal prefixes the lower metric counts,
     * whichever link and order. */
    int tun2 = tun_open("rtun1", F_TUN | F_NO_PI, NULL);
    CHECK("route6_second_link", tun2 >= 0 && set_addr("rtun1", "10.235.0.1", "255.255.255.0") == 0 && addr6_add(s, "rtun1", "fd00:e::1", 64) == 0);
    int u2 = if_nametoindex("rtun1");
    CHECK("route6_longer_add", route6(s, RTM_NEWROUTE, "fd00:9::50", 128, u2) == 0);
    CHECK("route6_longer_than_subnet", out_of_tun6(tun2, "fd00:9::50"));
    CHECK("route6_subnet_stays", out_of_tun6(tun, "fd00:9::51"));
    CHECK("route6_metric_links_add", route6_gw(s, RTM_NEWROUTE, "fd00:21::", 64, NULL, ui, 20) == 0 && route6_gw(s, RTM_NEWROUTE, "fd00:21::", 64, NULL, u2, 10) == 0
          && route6_gw(s, RTM_NEWROUTE, "fd00:22::", 64, NULL, ui, 10) == 0 && route6_gw(s, RTM_NEWROUTE, "fd00:22::", 64, NULL, u2, 20) == 0);
    CHECK("route6_metric_second_link", out_of_tun6(tun2, "fd00:21::5"));
    CHECK("route6_metric_first_link", out_of_tun6(tun, "fd00:22::5"));
    CHECK("route6_metric_links_del", route6_gw(s, RTM_DELROUTE, "fd00:21::", 64, NULL, ui, 20) == 0 && route6_gw(s, RTM_DELROUTE, "fd00:22::", 64, NULL, ui, 10) == 0
          && out_of_tun6(tun2, "fd00:22::5"));
    close(tun2);

    /* Two gateways of one link. */
    tap = tun_open("rtap1", F_TAP | F_NO_PI, NULL);
    CHECK("route6_tap", tap >= 0 && set_addr("rtap1", "10.236.0.1", "255.255.255.0") == 0 && addr6_add(s, "rtap1", "fd00:23::1", 64) == 0);
    ti = if_nametoindex("rtap1");
    CHECK("route6_metric_add", route6_gw(s, RTM_NEWROUTE, "fd00:24::", 64, "fd00:23::2", ti, 10) == 0
          && route6_gw(s, RTM_NEWROUTE, "fd00:24::", 64, "fd00:23::3", ti, 20) == 0);
    CHECK("route6_metric_lower", nd_asks(tap, "fd00:24::5", "fd00:23::2", "fd00:23::3", 10) == 1);
    CHECK("route6_metric_del", route6_gw(s, RTM_DELROUTE, "fd00:24::", 64, "fd00:23::2", ti, 10) == 0);
    CHECK("route6_metric_other_after", nd_asks(tap, "fd00:24::6", "fd00:23::3", "fd00:23::2", 10) == 1);
    close(tap);

    /* 10.234.i.0/24 over the tun, until one is refused. */
    uint32_t many = 0x0aea0000u;
    int n = 0, err = 0;
    while (n < 200 && (err = route4(s, RTM_NEWROUTE, many + (n << 8), 24, 0, ui)) == 0) n++;
    printf("route_many: %d routes taken, then errno %d\n", n, err);
    CHECK("route_many_taken", n >= 32);
    CHECK("route_many_refused", err == ENOBUFS);
    CHECK("route_many_20th", out_of_tun(tun, many + (19 << 8) + 1));
    CHECK("route_many_last", n > 0 && out_of_tun(tun, many + ((n - 1) << 8) + 1));
    CHECK("route_full_v6", route6(s, RTM_NEWROUTE, "fd00:c::", 64, ui) == ENOBUFS);
    CHECK("route_full_refused_is_absent", !out_of_tun(tun, many + (n << 8) + 1));
    CHECK("route_full_del_add", route4(s, RTM_DELROUTE, many, 24, 0, ui) == 0
          && route4(s, RTM_NEWROUTE, many + (n << 8), 24, 0, ui) == 0 && out_of_tun(tun, many + (n << 8) + 1));
    close(tun);
    close(s);
    printf("route_cases: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}

/* The initial namespace: an IPv6 route without a gateway over the NIC makes its destinations neighbours on that link. */
static int route6_nic_cases(void)
{
    uint32_t a4, mask;
    if (!nic_subnet(&a4, &mask)) { printf("route6_nic: SKIP (no NIC with an IPv4 subnet)\n"); return 0; }
    int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE), ifi = 0;
    char name[IFNAMSIZ] = "";
    struct if_nameindex *ni = if_nameindex();
    for (struct if_nameindex *i = ni; i && i->if_index && !ifi; i++) {
        if (strncmp(i->if_name, "eth", 3) && strncmp(i->if_name, "en", 2)) continue;
        ifi = i->if_index;
        strncpy(name, i->if_name, IFNAMSIZ - 1);
    }
    if (ni) if_freenameindex(ni);
    if (!ifi) { printf("route6_nic: SKIP (no wired NIC)\n"); return 0; }
    /* Only a socket for every protocol gets the frames that go out. */
    int raw = socket(AF_PACKET, SOCK_RAW, htons(0x0003));
    struct sockaddr_ll l = { .sll_family = AF_PACKET, .sll_ifindex = ifi, .sll_protocol = htons(0x0003) };
    CHECK("route6_nic_setup", raw >= 0 && bind(raw, (struct sockaddr *)&l, sizeof l) == 0 && addr6_add(s, name, "fd00:1a::1", 64) == 0);
    CHECK("route6_nic_add", route6(s, RTM_NEWROUTE, "fd00:1b::", 64, ifi) == 0);
    struct sockaddr_in6 to = { .sin6_family = AF_INET6, .sin6_port = htons(9) };
    inet_pton(AF_INET6, "fd00:1b::5", &to.sin6_addr);
    int u = socket(AF_INET6, SOCK_DGRAM, 0), got = 0;
    unsigned char b[2048];
    /* Until the address has passed duplicate detection. */
    for (int k = 0; k < 10 && !got; k++) {
        sendto(u, "r6", 2, 0, (struct sockaddr *)&to, sizeof to);
        for (int i = 0, n; i < 32 && !got && (n = rd_timeout(raw, b, sizeof b, 500)) > 0; i++)
            got = n >= 14 + 40 + 24 && b[12] == 0x86 && b[13] == 0xdd && b[14 + 6] == 58 && b[14 + 40] == 135 && !memcmp(b + 14 + 48, &to.sin6_addr, 16);
    }
    CHECK("route6_nic_solicits", got);
    CHECK("route6_nic_del", route6(s, RTM_DELROUTE, "fd00:1b::", 64, ifi) == 0);

    /* Two gateways for one prefix. */
    CHECK("route6_nic_metric_add", route6_gw(s, RTM_NEWROUTE, "fd00:1c::", 64, "fd00:1a::2", ifi, 10) == 0
          && route6_gw(s, RTM_NEWROUTE, "fd00:1c::", 64, "fd00:1a::3", ifi, 20) == 0);
    CHECK("route6_nic_metric_lower", nd_asks(raw, "fd00:1c::5", "fd00:1a::2", "fd00:1a::3", 10) == 1);
    CHECK("route6_nic_metric_del", route6_gw(s, RTM_DELROUTE, "fd00:1c::", 64, "fd00:1a::2", ifi, 10) == 0);
    CHECK("route6_nic_metric_other_after", nd_asks(raw, "fd00:1c::6", "fd00:1a::3", "fd00:1a::2", 10) == 1);
    route6_gw(s, RTM_DELROUTE, "fd00:1c::", 64, "fd00:1a::3", ifi, 20);

    /* Default routes: they win over an advertised one by their metric, and are gone when deleted. */
    int routed = route6_oif(s, "2001:db8:6::5");
    printf("route6_nic: default route before: interface %d\n", routed);
    CHECK("route6_nic_default_add", route6_gw(s, RTM_NEWROUTE, "::", 0, "fd00:1a::4", ifi, 10) == 0);
    CHECK("route6_nic_default_used", nd_asks(raw, "2001:db8:6::5", "fd00:1a::4", "2001:db8:6::5", 10) == 1);
    CHECK("route6_nic_default_del", route6_gw(s, RTM_DELROUTE, "::", 0, "fd00:1a::4", ifi, 10) == 0);
    CHECK("route6_nic_default_gone", nd_asks(raw, "2001:db8:6::6", "2001:db8:6::6", "fd00:1a::4", 5) == 0 && route6_oif(s, "2001:db8:6::6") == routed);
    CHECK("route6_nic_default_direct_add", route6_gw(s, RTM_NEWROUTE, "::", 0, NULL, ifi, 10) == 0);
    CHECK("route6_nic_default_direct", nd_asks(raw, "2001:db8:6::7", "2001:db8:6::7", "fd00:1a::4", 10) == 1);
    route6_gw(s, RTM_DELROUTE, "::", 0, NULL, ifi, 10);
    /* Each change of the routes leaves the stack with one copy of the default route: its table does not fill up. */
    int bad = route6_gw(s, RTM_NEWROUTE, "::", 0, "fd00:1a::4", ifi, 10);
    for (int i = 0; i < 70; i++)
        bad |= route6(s, RTM_NEWROUTE, "fd00:1d::", 64, ifi) | route6(s, RTM_DELROUTE, "fd00:1d::", 64, ifi);
    CHECK("route6_nic_default_repeat", bad == 0 && route6(s, RTM_NEWROUTE, "fd00:1e::", 64, ifi) == 0);
    CHECK("route6_nic_default_no_copies", nd_asks(raw, "fd00:1e::5", "fd00:1e::5", "fd00:1a::4", 10) == 1);
    route6(s, RTM_DELROUTE, "fd00:1e::", 64, ifi);
    route6_gw(s, RTM_DELROUTE, "::", 0, "fd00:1a::4", ifi, 10);

    /* A tun of the initial namespace beside the NIC: the longer prefix counts, then the lower metric. */
    int tun = tun_open("r6host0", F_TUN | F_NO_PI, NULL);
    CHECK("route6_host_ns_tun", tun >= 0 && set_addr("r6host0", "10.237.0.1", "255.255.255.0") == 0 && addr6_add(s, "r6host0", "fd00:2a::1", 64) == 0);
    int ui = if_nametoindex("r6host0");
    CHECK("route6_host_ns_add", route6(s, RTM_NEWROUTE, "fd00:2b::", 64, ui) == 0);
    CHECK("route6_host_ns_traffic", out_of_tun6(tun, "fd00:2b::5"));
    CHECK("route6_host_ns_lookup", route6_oif(s, "fd00:2b::5") == ui);
    CHECK("route6_host_ns_longer_add", route6(s, RTM_NEWROUTE, "fd00:1a::77", 128, ui) == 0);
    CHECK("route6_host_ns_longer", route6_oif(s, "fd00:1a::77") == ui && out_of_tun6(tun, "fd00:1a::77"));
    CHECK("route6_host_ns_shorter_add", route6(s, RTM_NEWROUTE, "fd00::", 16, ui) == 0);
    CHECK("route6_host_ns_shorter", route6_oif(s, "fd00:1a::78") == ifi && nd_asks(raw, "fd00:1a::78", "fd00:1a::78", "fd00:1a::4", 10) == 1);
    CHECK("route6_host_ns_gateway", route6_gw(s, RTM_NEWROUTE, "fd00:2c::", 64, "fd00:2a::9", 0, 0) == 0 && out_of_tun6(tun, "fd00:2c::5"));
    CHECK("route6_host_ns_del", route6(s, RTM_DELROUTE, "fd00:2b::", 64, ui) == 0 && route6(s, RTM_DELROUTE, "fd00::", 16, ui) == 0
          && !out_of_tun6(tun, "fd00:2b::5"));
    route6_del_cases(s, tun, "r6host0", ui, "fd00:2a::9");
    /* The NIC's own address stays local, whatever routes the tun has. */
    CHECK("route6_host_ns_own_add", route6(s, RTM_NEWROUTE, "fd00:1a::1", 128, ui) == 0);
    CHECK("route6_host_ns_own_lookup", route6_oif(s, "fd00:1a::1") == ifi);
    CHECK("route6_host_ns_own_local", stays_local6(tun, "fd00:1a::1"));
    CHECK("route6_host_ns_own_del", route6(s, RTM_DELROUTE, "fd00:1a::1", 128, 0) == 0);
    CHECK("route6_host_ns_default", route6_gw(s, RTM_NEWROUTE, "::", 0, NULL, ui, 10) == 0 && route6_oif(s, "2001:db8:6::8") == ui
          && out_of_tun6(tun, "2001:db8:6::8"));
    close(tun);
    CHECK("route6_host_ns_link_gone", route6_oif(s, "2001:db8:6::8") == routed);
    struct ifaddrmsg a = { .ifa_family = AF_INET6, .ifa_prefixlen = 64, .ifa_index = ifi };
    struct in6_addr in;
    inet_pton(AF_INET6, "fd00:1a::1", &in);
    struct nlb m;
    nl_begin(&m, RTM_DELADDR, 0, &a, sizeof a);
    nl_attr(&m, IFA_LOCAL, &in, 16);
    nl_do(s, &m);
    close(u); close(raw); close(s);
    printf("route6_nic_cases: %d passed, %d failed\n", npass, nfail);
    return nfail != 0;
}

int main(void)
{
    pid_t c = fork();
    if (c == 0) { npass = nfail = 0; _exit(ns_cases()); }
    int st = 0;
    waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("ns_cases: FAIL (status %d)\n", st); }
    c = fork();
    if (c == 0) { npass = nfail = 0; _exit(tcp_cases()); }
    waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("tcp_cases: FAIL (status %d)\n", st); }

    c = fork();
    if (c == 0) { npass = nfail = 0; _exit(vec_cases()); }
    waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("vec_cases: FAIL (status %d)\n", st); }

    c = fork();
    if (c == 0) { npass = nfail = 0; _exit(untouched_cases()); }
    waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("untouched_cases: FAIL (status %d)\n", st); }

    c = fork();
    if (c == 0) { npass = nfail = 0; _exit(selfconn_cases()); }
    waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("selfconn_cases: FAIL (status %d)\n", st); }

    c = fork();
    if (c == 0) { npass = nfail = 0; _exit(tun6_cases()); }
    waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("tun6_cases: FAIL (status %d)\n", st); }

    c = fork();
    if (c == 0) { npass = nfail = 0; _exit(tun6_l3_cases()); }
    waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("tun6_l3_cases: FAIL (status %d)\n", st); }

    c = fork();
    if (c == 0) { npass = nfail = 0; _exit(persist_cases()); }
    waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("persist_cases: FAIL (status %d)\n", st); }

    c = fork();
    if (c == 0) { npass = nfail = 0; _exit(persist_ns_cases()); }
    waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("persist_ns_cases: FAIL (status %d)\n", st); }

    c = fork();
    if (c == 0) { npass = nfail = 0; _exit(persist_group()); }
    waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("persist_group: FAIL (status %d)\n", st); }

    c = fork();
    if (c == 0) { npass = nfail = 0; _exit(persist_mapped()); }
    waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("persist_mapped: FAIL (status %d)\n", st); }

    c = fork();
    if (c == 0) { npass = nfail = 0; _exit(host_route_cases()); }
    waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("host_route_cases: FAIL (status %d)\n", st); }

    c = fork();
    if (c == 0) { npass = nfail = 0; _exit(route_cases()); }
    waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("route_cases: FAIL (status %d)\n", st); }

    c = fork();
    if (c == 0) { npass = nfail = 0; _exit(route6_nic_cases()); }
    waitpid(c, &st, 0);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) { nfail++; printf("route6_nic_cases: FAIL (status %d)\n", st); }

    /* unprivileged, initial namespaces */
    c = fork();
    if (c == 0) {
        if (setgid(1000) != 0 || setuid(1000) != 0) _exit(2);
        int fd = tun_open("tap%d", F_TAP | F_NO_PI, NULL);
        _exit(fd < 0 && errno == EPERM ? 0 : 1);
    }
    waitpid(c, &st, 0);
    CHECK("tun_eperm", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    printf("tuntest: %d passed, %d failed, %d skipped\n", npass, nfail, 0);
    return nfail != 0;
}
