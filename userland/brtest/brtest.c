// brtest: veth pairs, bridges and forwarding in LeandrOS (design-podnet3).
// Lane veth: veth_pair, veth_dellink, veth_nsgone, veth_naming.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/netlink.h>
#include <linux/rtnetlink.h>
#include <linux/if_link.h>
#include <net/if.h>
#include <netinet/in.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef IFLA_NET_NS_FD
#define IFLA_NET_NS_FD 28
#endif
#ifndef VETH_INFO_PEER
#define VETH_INFO_PEER 1
#endif

static int npass, nfail;
#define CHECK(name, cond) do { if (cond) { npass++; printf("PASS %s\n", name); } \
    else { nfail++; printf("FAIL %s (errno %d)\n", name, errno); } fflush(stdout); } while (0)

struct nlb { char b[2048]; int len; };
static void nl_begin(struct nlb *m, int type, int flags, const void *body, int blen) {
    memset(m, 0, sizeof *m);
    struct nlmsghdr *h = (struct nlmsghdr *)m->b;
    h->nlmsg_type = type; h->nlmsg_flags = flags | NLM_F_REQUEST; h->nlmsg_seq = 91;
    memcpy(m->b + NLMSG_HDRLEN, body, blen);
    m->len = NLMSG_HDRLEN + NLMSG_ALIGN(blen);
}
static int nl_attr_at(struct nlb *m, int type, const void *d, int dl) {
    int off = m->len;
    struct rtattr *a = (struct rtattr *)(m->b + m->len);
    a->rta_type = type; a->rta_len = RTA_LENGTH(dl);
    if (dl) memcpy(RTA_DATA(a), d, dl);
    m->len += RTA_ALIGN(a->rta_len);
    return off;
}
static void nl_attr(struct nlb *m, int type, const void *d, int dl) { nl_attr_at(m, type, d, dl); }
static int nl_nest(struct nlb *m, int type) { return nl_attr_at(m, type | NLA_F_NESTED, NULL, 0); }
static void nl_end(struct nlb *m, int off) { ((struct rtattr *)(m->b + off))->rta_len = m->len - off; }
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
static int nl_sock(void) { return socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE); }

/* RTM_NEWLINK kind=veth: host end `a` (NULL = veth%d), peer `b` in the netns of `nsfd` (-1 = same). */
static int veth_new(int s, const char *a, const char *b, int nsfd) {
    struct ifinfomsg i; memset(&i, 0, sizeof i);
    struct nlb m; nl_begin(&m, RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL, &i, sizeof i);
    if (a) nl_attr(&m, IFLA_IFNAME, a, strlen(a) + 1);
    int li = nl_nest(&m, IFLA_LINKINFO);
    nl_attr(&m, IFLA_INFO_KIND, "veth", 5);
    int di = nl_nest(&m, IFLA_INFO_DATA);
    int pi = nl_nest(&m, VETH_INFO_PEER);
    m.len += sizeof i;                      /* the peer's ifinfomsg (zeroed) */
    if (b) nl_attr(&m, IFLA_IFNAME, b, strlen(b) + 1);
    if (nsfd >= 0) nl_attr(&m, IFLA_NET_NS_FD, &nsfd, 4);
    nl_end(&m, pi); nl_end(&m, di); nl_end(&m, li);
    return nl_do(s, &m);
}
static int link_set_up(int s, int idx) {
    struct ifinfomsg i; memset(&i, 0, sizeof i);
    i.ifi_index = idx; i.ifi_flags = IFF_UP; i.ifi_change = IFF_UP;
    struct nlb m; nl_begin(&m, RTM_NEWLINK, 0, &i, sizeof i);
    return nl_do(s, &m);
}
static int link_del(int s, int idx) {
    struct ifinfomsg i; memset(&i, 0, sizeof i); i.ifi_index = idx;
    struct nlb m; nl_begin(&m, RTM_DELLINK, 0, &i, sizeof i);
    return nl_do(s, &m);
}
static int addr_add(int s, int idx, const char *ip, int plen) {
    struct ifaddrmsg a; memset(&a, 0, sizeof a);
    a.ifa_family = AF_INET; a.ifa_prefixlen = plen; a.ifa_index = idx;
    struct in_addr in; inet_pton(AF_INET, ip, &in);
    struct nlb m; nl_begin(&m, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, &a, sizeof a);
    nl_attr(&m, IFA_LOCAL, &in, 4); nl_attr(&m, IFA_ADDRESS, &in, 4);
    return nl_do(s, &m);
}

/* ifindex of link `name` via a RTM_GETLINK by name; 0 if absent. *peer = IFLA_LINK, *kindveth = kind "veth". */
static int link_get(int s, const char *name, int *peer, int *kindveth) {
    struct ifinfomsg i; memset(&i, 0, sizeof i);
    struct nlb m; nl_begin(&m, RTM_GETLINK, 0, &i, sizeof i);
    nl_attr(&m, IFLA_IFNAME, name, strlen(name) + 1);
    ((struct nlmsghdr *)m.b)->nlmsg_len = m.len;
    if (send(s, m.b, m.len, 0) != m.len) return 0;
    char rb[4096];
    ssize_t n = recv(s, rb, sizeof rb, 0);
    struct nlmsghdr *h = (struct nlmsghdr *)rb;
    if (n < (ssize_t)NLMSG_HDRLEN || h->nlmsg_type != RTM_NEWLINK) return 0;
    struct ifinfomsg *ifi = NLMSG_DATA(h);
    int len = IFLA_PAYLOAD(h);
    if (peer) *peer = 0;
    if (kindveth) *kindveth = 0;
    for (struct rtattr *a = IFLA_RTA(ifi); RTA_OK(a, len); a = RTA_NEXT(a, len)) {
        if (a->rta_type == IFLA_LINK && peer) memcpy(peer, RTA_DATA(a), 4);
        if ((a->rta_type & 0x3fff) == IFLA_LINKINFO && kindveth) {
            int l2 = RTA_PAYLOAD(a);
            for (struct rtattr *b = RTA_DATA(a); RTA_OK(b, l2); b = RTA_NEXT(b, l2))
                if ((b->rta_type & 0x3fff) == IFLA_INFO_KIND && !strcmp(RTA_DATA(b), "veth")) *kindveth = 1;
        }
    }
    return ifi->ifi_index;
}
/* Count links named veth* in a full dump. */
static int count_veth(int s) {
    struct { struct nlmsghdr h; struct rtgenmsg g; } r;
    memset(&r, 0, sizeof r);
    r.h.nlmsg_len = sizeof r; r.h.nlmsg_type = RTM_GETLINK; r.h.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP; r.h.nlmsg_seq = 5;
    if (send(s, &r, sizeof r, 0) != sizeof r) return -1;
    int cnt = 0;
    for (;;) {
        char buf[8192];
        ssize_t n = recv(s, buf, sizeof buf, 0);
        if (n <= 0) return -1;
        int done = 0;
        for (struct nlmsghdr *h = (struct nlmsghdr *)buf; NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
            if (h->nlmsg_type == NLMSG_DONE) { done = 1; break; }
            if (h->nlmsg_type != RTM_NEWLINK) continue;
            struct ifinfomsg *ifi = NLMSG_DATA(h);
            int len = IFLA_PAYLOAD(h);
            for (struct rtattr *a = IFLA_RTA(ifi); RTA_OK(a, len); a = RTA_NEXT(a, len))
                if (a->rta_type == IFLA_IFNAME && !strncmp(RTA_DATA(a), "veth", 4)) cnt++;
        }
        if (done) return cnt;
    }
}

static int netns_fd_of(pid_t p) {
    char path[64]; snprintf(path, sizeof path, "/proc/%d/ns/net", p);
    return open(path, O_RDONLY | O_CLOEXEC);
}

/* A child in a new netns that waits for a byte on `gofd`, runs `body(child_sock)` and exits with its result. */
static int ctl[2], done_[2];
/* read one byte, giving up after 15 s (a wedged child must not hang the suite) */
static int rd_to(int fd, char *ch) {
    struct pollfd p = { fd, POLLIN, 0 };
    if (poll(&p, 1, 15000) <= 0) return -1;
    return read(fd, ch, 1);
}
static pid_t spawn_ns(int (*body)(void)) {
    if (pipe(ctl) || pipe(done_)) return -1;
    fflush(stdout);
    pid_t c = fork();
    if (c == 0) {
        close(ctl[1]); close(done_[0]);
        if (unshare(CLONE_NEWNET) != 0) _exit(90);
        char ch = 'r'; write(done_[1], &ch, 1);      /* netns exists */
        if (read(ctl[0], &ch, 1) != 1) _exit(91);   /* veth arrived */
        _exit(body());
    }
    close(ctl[0]); close(done_[1]);
    char ch;
    if (rd_to(done_[0], &ch) != 1) return -1;
    return c;
}
static int wait_child(pid_t c) { int st = 0; waitpid(c, &st, 0); return WIFEXITED(st) ? WEXITSTATUS(st) : 100 + WTERMSIG(st); }


/* ---- bridge helpers (lane bridge) ----------------------------------------- */
#ifndef IFLA_BR_FORWARD_DELAY
#define IFLA_BR_FORWARD_DELAY 1
#define IFLA_BR_AGEING_TIME 4
#define IFLA_BR_STP_STATE 5
#define IFLA_BR_VLAN_FILTERING 7
#endif
static int br_new(int s, const char *name, const unsigned char *mac) {
    struct ifinfomsg i; memset(&i, 0, sizeof i);
    struct nlb m; nl_begin(&m, RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL, &i, sizeof i);
    nl_attr(&m, IFLA_IFNAME, name, strlen(name) + 1);
    if (mac) nl_attr(&m, IFLA_ADDRESS, mac, 6);
    int li = nl_nest(&m, IFLA_LINKINFO);
    nl_attr(&m, IFLA_INFO_KIND, "bridge", 7);
    nl_end(&m, li);
    return nl_do(s, &m);
}
/* veth with the host end `a` enslaved to `master` at create time (IFLA_MASTER on the main message). */
static int veth_new_m(int s, const char *a, const char *b, int nsfd, int master) {
    struct ifinfomsg i; memset(&i, 0, sizeof i);
    struct nlb m; nl_begin(&m, RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL, &i, sizeof i);
    nl_attr(&m, IFLA_IFNAME, a, strlen(a) + 1);
    if (master) nl_attr(&m, IFLA_MASTER, &master, 4);
    int li = nl_nest(&m, IFLA_LINKINFO);
    nl_attr(&m, IFLA_INFO_KIND, "veth", 5);
    int di = nl_nest(&m, IFLA_INFO_DATA);
    int pi = nl_nest(&m, VETH_INFO_PEER);
    m.len += sizeof i;
    nl_attr(&m, IFLA_IFNAME, b, strlen(b) + 1);
    if (nsfd >= 0) nl_attr(&m, IFLA_NET_NS_FD, &nsfd, 4);
    nl_end(&m, pi); nl_end(&m, di); nl_end(&m, li);
    return nl_do(s, &m);
}
static int link_set_master(int s, int idx, int master) {
    struct ifinfomsg i; memset(&i, 0, sizeof i); i.ifi_index = idx;
    struct nlb m; nl_begin(&m, RTM_SETLINK, 0, &i, sizeof i);
    nl_attr(&m, IFLA_MASTER, &master, 4);
    return nl_do(s, &m);
}
static int link_set_mac(int s, int idx, const unsigned char *mac) {
    struct ifinfomsg i; memset(&i, 0, sizeof i); i.ifi_index = idx;
    struct nlb m; nl_begin(&m, RTM_NEWLINK, 0, &i, sizeof i);
    nl_attr(&m, IFLA_ADDRESS, mac, 6);
    return nl_do(s, &m);
}
struct brinfo { int idx, master, isbr; unsigned char mac[6]; int have_mac;
                int ageing_sz, stp_sz, vlan_sz, fwd_sz; unsigned ageing, fwd, stp; unsigned char vlan; };
static int link_info(int s, const char *name, struct brinfo *o) {
    struct ifinfomsg i; memset(&i, 0, sizeof i);
    struct nlb m; nl_begin(&m, RTM_GETLINK, 0, &i, sizeof i);
    nl_attr(&m, IFLA_IFNAME, name, strlen(name) + 1);
    ((struct nlmsghdr *)m.b)->nlmsg_len = m.len;
    memset(o, 0, sizeof *o);
    if (send(s, m.b, m.len, 0) != m.len) return 0;
    char rb[4096];
    ssize_t n = recv(s, rb, sizeof rb, 0);
    struct nlmsghdr *h = (struct nlmsghdr *)rb;
    if (n < (ssize_t)NLMSG_HDRLEN || h->nlmsg_type != RTM_NEWLINK) return 0;
    struct ifinfomsg *ifi = NLMSG_DATA(h);
    o->idx = ifi->ifi_index;
    int len = IFLA_PAYLOAD(h);
    for (struct rtattr *a = IFLA_RTA(ifi); RTA_OK(a, len); a = RTA_NEXT(a, len)) {
        int t = a->rta_type & 0x3fff;
        if (t == IFLA_MASTER && RTA_PAYLOAD(a) == 4) memcpy(&o->master, RTA_DATA(a), 4);
        if (t == IFLA_ADDRESS && RTA_PAYLOAD(a) == 6) { memcpy(o->mac, RTA_DATA(a), 6); o->have_mac = 1; }
        if (t == IFLA_LINKINFO) {
            int l2 = RTA_PAYLOAD(a);
            for (struct rtattr *b = RTA_DATA(a); RTA_OK(b, l2); b = RTA_NEXT(b, l2)) {
                int bt = b->rta_type & 0x3fff;
                if (bt == IFLA_INFO_KIND && !strcmp(RTA_DATA(b), "bridge")) o->isbr = 1;
                if (bt == IFLA_INFO_DATA) {
                    int l3 = RTA_PAYLOAD(b);
                    for (struct rtattr *c = RTA_DATA(b); RTA_OK(c, l3); c = RTA_NEXT(c, l3)) {
                        int ct = c->rta_type & 0x3fff, pl = RTA_PAYLOAD(c);
                        if (ct == IFLA_BR_AGEING_TIME) { o->ageing_sz = pl; if (pl == 4) memcpy(&o->ageing, RTA_DATA(c), 4); }
                        if (ct == IFLA_BR_FORWARD_DELAY) { o->fwd_sz = pl; if (pl == 4) memcpy(&o->fwd, RTA_DATA(c), 4); }
                        if (ct == IFLA_BR_STP_STATE) { o->stp_sz = pl; if (pl == 4) memcpy(&o->stp, RTA_DATA(c), 4); }
                        if (ct == IFLA_BR_VLAN_FILTERING) { o->vlan_sz = pl; if (pl == 1) o->vlan = *(unsigned char *)RTA_DATA(c); }
                    }
                }
            }
        }
    }
    return o->idx;
}
/* Count links in a dump whose IFLA_MASTER == master. */
static int count_master(int s, int master) {
    struct { struct nlmsghdr h; struct ifinfomsg g; char pad[16]; } r;
    memset(&r, 0, sizeof r);
    r.h.nlmsg_type = RTM_GETLINK; r.h.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP; r.h.nlmsg_seq = 6;
    struct rtattr *a = (struct rtattr *)r.pad;
    a->rta_type = IFLA_MASTER; a->rta_len = RTA_LENGTH(4); memcpy(RTA_DATA(a), &master, 4);
    r.h.nlmsg_len = NLMSG_HDRLEN + sizeof r.g + RTA_ALIGN(a->rta_len);
    if (send(s, &r, r.h.nlmsg_len, 0) != (ssize_t)r.h.nlmsg_len) return -1;
    int cnt = 0;
    for (;;) {
        char buf[8192];
        ssize_t n = recv(s, buf, sizeof buf, 0);
        if (n <= 0) return -1;
        for (struct nlmsghdr *h = (struct nlmsghdr *)buf; NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
            if (h->nlmsg_type == NLMSG_DONE) return cnt;
            if (h->nlmsg_type == RTM_NEWLINK) cnt++;
        }
    }
}

/* ---- child bodies --------------------------------------------------------- */

static int echo_server_body(void) {
    int s = nl_sock();
    int idx = link_get(s, "eth0", NULL, NULL);
    if (!idx) { printf("brtest child fail %d errno %d\n", 1, errno); fflush(stdout); return 1; }
    if (addr_add(s, idx, "10.99.0.2", 24)) { printf("brtest child fail %d errno %d\n", 2, errno); fflush(stdout); return 2; }
    if (link_set_up(s, idx)) { printf("brtest child fail %d errno %d\n", 3, errno); fflush(stdout); return 3; }
    int lo = link_get(s, "lo", NULL, NULL);
    link_set_up(s, lo);
    int u = socket(AF_INET, SOCK_DGRAM, 0), t = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(7777) };
    if (bind(u, (struct sockaddr *)&a, sizeof a)) { printf("brtest child fail %d errno %d\n", 4, errno); fflush(stdout); return 4; }
    if (bind(t, (struct sockaddr *)&a, sizeof a) || listen(t, 4)) { printf("brtest child fail %d errno %d\n", 5, errno); fflush(stdout); return 5; }
    char ch = 'r'; write(done_[1], &ch, 1);          /* listening */
    int served = 0;
    while (served < 2) {
        struct pollfd p[2] = { { u, POLLIN, 0 }, { t, POLLIN, 0 } };
        if (poll(p, 2, 15000) <= 0) { printf("brtest child fail %d errno %d\n", 6, errno); fflush(stdout); return 6; }
        if (p[0].revents & POLLIN) {
            char b[256]; struct sockaddr_in f; socklen_t fl = sizeof f;
            ssize_t n = recvfrom(u, b, sizeof b, 0, (struct sockaddr *)&f, &fl);
            if (n > 0) sendto(u, b, n, 0, (struct sockaddr *)&f, fl);
            served++;
        }
        if (p[1].revents & POLLIN) {
            int c = accept(t, NULL, NULL);
            char b[256]; ssize_t n = read(c, b, sizeof b);
            if (n > 0) write(c, b, n);
            close(c);
            served++;
        }
    }
    { printf("brtest child fail %d errno %d\n", 0, errno); fflush(stdout); return 0; }
}

/* TCP-only child: configure eth0 (10.99.N.2), listen on 7777, serve `tcp_accepts` connections, then
 * exit (0) or, with tcp_accepts == 0, signal and pause with the listener left open. */
static int tcp_accepts;
static int tcp_net;
static int tcp_bulk;   /* serve a BULK_BYTES stream instead of an echo */
#define BULK_BYTES (192 * 1024)
static int tcp_body(void) {
    char ip[32]; snprintf(ip, sizeof ip, "10.99.%d.2", tcp_net);
    int s = nl_sock();
    int idx = link_get(s, "eth0", NULL, NULL);
    if (!idx || addr_add(s, idx, ip, 24) || link_set_up(s, idx)) return 1;
    int t = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(7777) };
    if (bind(t, (struct sockaddr *)&a, sizeof a) || listen(t, 4)) return 2;
    char ch = 'r'; write(done_[1], &ch, 1);
    for (int i = 0; i < tcp_accepts; i++) {
        struct pollfd p = { t, POLLIN, 0 };
        if (poll(&p, 1, 15000) <= 0) return 3;
        int c = accept(t, NULL, NULL);
        if (tcp_bulk) {
            static char blk[4096];
            memset(blk, 'z', sizeof blk);
            char go; if (read(c, &go, 1) != 1) return 4;
            for (int sent = 0; sent < BULK_BYTES; ) {
                ssize_t w = write(c, blk, sizeof blk);
                if (w <= 0) return 5;
                sent += (int)w;
            }
            close(c);
            continue;
        }
        char b[64]; ssize_t n = read(c, b, sizeof b);
        if (n > 0) write(c, b, n);
        close(c);
    }
    if (!tcp_accepts) pause();
    return 0;
}

static int noop_body(void) { return 0; }
static int idle_body(void) { pause(); return 0; }

static int dellink_body(void) {
    /* wait for the parent's go, then delete our end */
    int s = nl_sock();
    int idx = link_get(s, "eth0", NULL, NULL);
    if (!idx) return 1;
    int e = link_del(s, idx);
    if (e) return 2;
    if (link_get(s, "eth0", NULL, NULL)) return 3;
    return 0;
}

/* ---- veth_setlink_move: RTM_SETLINK + IFLA_NET_NS_FD moves an existing link --------------- */
static int setlink_move_body(void) {
    int s = nl_sock();
    return link_get(s, "vsmB", NULL, NULL) ? 0 : 1;   /* arrived in our netns */
}
static void veth_setlink_move(void) {
    int s = nl_sock();
    CHECK("veth_setlink_move: veth pair created in the host netns", veth_new(s, "vsmA", "vsmB", -1) == 0);
    pid_t c = spawn_ns(setlink_move_body);
    CHECK("veth_setlink_move: netns spawned", c > 0);
    if (c <= 0) { link_del(s, link_get(s, "vsmA", NULL, NULL)); close(s); return; }
    int fc = netns_fd_of(c);
    int idx = link_get(s, "vsmB", NULL, NULL);
    struct ifinfomsg i; memset(&i, 0, sizeof i); i.ifi_index = idx;
    struct nlb m; nl_begin(&m, RTM_SETLINK, 0, &i, sizeof i);
    nl_attr(&m, IFLA_NET_NS_FD, &fc, 4);
    CHECK("veth_setlink_move: SETLINK with IFLA_NET_NS_FD accepted", nl_do(s, &m) == 0);
    close(fc);
    CHECK("veth_setlink_move: link left the host netns", link_get(s, "vsmB", NULL, NULL) == 0);
    char ch = 'g'; write(ctl[1], &ch, 1);
    CHECK("veth_setlink_move: link present in the target netns", wait_child(c) == 0);
    int a = link_get(s, "vsmA", NULL, NULL);
    if (a) link_del(s, a);
    close(s);
}

/* ---- cases ----------------------------------------------------------------- */

/* True when link `name` disappears from the host within `ms` (each request also drives the reaper). */
static int gone_within(int s, const char *name, int ms) {
    for (int w = 0; w <= ms / 20; w++) {
        if (!link_get(s, name, NULL, NULL)) return 1;
        usleep(20000);
    }
    return 0;
}

/* Child netns with a pair; returns the child pid (or -1) after the host end is configured. */
static pid_t tcp_ns_start(int s, const char *host_if, int net, int accepts) {
    tcp_net = net; tcp_accepts = accepts;
    pid_t c = spawn_ns(tcp_body);
    if (c <= 0) return -1;
    int nsfd = netns_fd_of(c);
    int e = nsfd < 0 ? -1 : veth_new(s, host_if, "eth0", nsfd);
    if (nsfd >= 0) close(nsfd);
    char ip[32]; snprintf(ip, sizeof ip, "10.99.%d.1", net);
    int ia = e ? 0 : link_get(s, host_if, NULL, NULL);
    if (!ia || addr_add(s, ia, ip, 24) || link_set_up(s, ia)) { kill(c, SIGKILL); wait_child(c); return -1; }
    char ch = 'g'; write(ctl[1], &ch, 1);
    if (rd_to(done_[0], &ch) != 1) { kill(c, SIGKILL); wait_child(c); return -1; }
    return c;
}

/* The netns child writes BULK_BYTES, closes and exits at once; the unsent/unread tail must survive the
 * reaping of its netns (the dead stacks are kept until their TCP data drains). Repeated: loss was racy. */
static void veth_tcp_bulk_exit(void) {
    int s = nl_sock();
    int bad = 0, rounds = 6;
    for (int r = 0; r < rounds; r++) {
        tcp_bulk = 1;
        pid_t c = tcp_ns_start(s, "vethK", 97, 1);
        tcp_bulk = 0;
        if (c <= 0) { bad++; break; }
        int t = socket(AF_INET, SOCK_STREAM, 0);
        struct timeval tv = { 5, 0 };
        setsockopt(t, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
        struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(7777) };
        inet_pton(AF_INET, "10.99.97.2", &to.sin_addr);
        long got = 0;
        if (connect(t, (struct sockaddr *)&to, sizeof to) == 0 && write(t, "x", 1) == 1) {
            static char rb[8192];
            ssize_t n;
            while ((n = read(t, rb, sizeof rb)) > 0) got += n;
        }
        close(t);
        if (got != BULK_BYTES) { printf("  round %d: got %ld of %d\n", r, got, BULK_BYTES); bad++; }
        wait_child(c);
        if (!gone_within(s, "vethK", 5000)) bad++;
    }
    CHECK("veth_tcp_bulk_exit: every round delivered all bytes after the writer exited", bad == 0);
    close(s);
}

static void veth_tcp_reap(void) {
    int s = nl_sock();
    pid_t c = tcp_ns_start(s, "vethT", 98, 1);
    CHECK("veth_tcp_reap: child netns listens", c > 0);
    if (c <= 0) { close(s); return; }
    int t = socket(AF_INET, SOCK_STREAM, 0);
    struct timeval tv = { 5, 0 };
    setsockopt(t, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(7777) };
    inet_pton(AF_INET, "10.99.98.2", &to.sin_addr);
    char b[16] = {0};
    int ok = connect(t, (struct sockaddr *)&to, sizeof to) == 0 && write(t, "x", 1) == 1 && read(t, b, sizeof b) == 1;
    CHECK("veth_tcp_reap: TCP connect + echo + close", ok);
    close(t);
    CHECK("veth_tcp_reap: child exited 0", wait_child(c) == 0);
    CHECK("veth_tcp_reap: veth end gone within 5 s of the child exiting", gone_within(s, "vethT", 5000));
    close(s);
}

static void veth_listen_reap(void) {
    int s = nl_sock();
    pid_t c = tcp_ns_start(s, "vethL", 97, 0);
    CHECK("veth_listen_reap: child netns listens", c > 0);
    if (c <= 0) { close(s); return; }
    kill(c, SIGKILL);
    wait_child(c);
    CHECK("veth_listen_reap: veth end gone within 5 s with a never-closed listener", gone_within(s, "vethL", 5000));
    close(s);
}

static void veth_pair(void) {
    int s = nl_sock();
    pid_t c = spawn_ns(echo_server_body);
    CHECK("veth_pair: child netns spawned", c > 0);
    if (c <= 0) return;
    int nsfd = netns_fd_of(c);
    CHECK("veth_pair: open child netns fd", nsfd >= 0);
    int e = veth_new(s, "vethA", "eth0", nsfd);
    CHECK("veth_pair: RTM_NEWLINK kind=veth with VETH_INFO_PEER + NET_NS_FD", e == 0);
    close(nsfd);
    int peer = 0, isv = 0;
    int ia = link_get(s, "vethA", &peer, &isv);
    CHECK("veth_pair: vethA exists, kind veth, IFLA_LINK set", ia > 0 && isv && peer > 0);
    CHECK("veth_pair: addr 10.99.0.1/24 on vethA", ia > 0 && addr_add(s, ia, "10.99.0.1", 24) == 0);
    CHECK("veth_pair: vethA up", ia > 0 && link_set_up(s, ia) == 0);
    char ch = 'g'; write(ctl[1], &ch, 1);
    /* child configures eth0 and starts listening */
    int rd = rd_to(done_[0], &ch);
    CHECK("veth_pair: child configured eth0 and listens", rd == 1);
    if (rd != 1) { kill(c, SIGKILL); wait_child(c); return; }
    /* UDP echo (host -> child, via ARP over the pair) */
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct timeval tv = { 5, 0 };
    setsockopt(u, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(7777) };
    inet_pton(AF_INET, "10.99.0.2", &to.sin_addr);
    ssize_t n = sendto(u, "udp-ping", 8, 0, (struct sockaddr *)&to, sizeof to);
    char b[64] = {0};
    ssize_t r = n == 8 ? recv(u, b, sizeof b, 0) : -1;
    CHECK("veth_pair: UDP echo over the pair", r == 8 && !memcmp(b, "udp-ping", 8));
    close(u);
    /* TCP echo */
    int t = socket(AF_INET, SOCK_STREAM, 0);
    setsockopt(t, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    int ce = connect(t, (struct sockaddr *)&to, sizeof to);
    CHECK("veth_pair: TCP connect over the pair", ce == 0);
    memset(b, 0, sizeof b);
    r = -1;
    if (ce == 0 && write(t, "tcp-ping", 8) == 8) r = read(t, b, sizeof b);
    CHECK("veth_pair: TCP echo over the pair", r == 8 && !memcmp(b, "tcp-ping", 8));
    close(t);
    CHECK("veth_pair: child served both and exited 0", wait_child(c) == 0);
    CHECK("veth_pair: pair reaped after the TCP netns died", gone_within(s, "vethA", 5000));
    close(s);
}


static int addr6_add(int s, int idx, const char *ip, int plen) {
    struct ifaddrmsg a; memset(&a, 0, sizeof a);
    a.ifa_family = AF_INET6; a.ifa_prefixlen = plen; a.ifa_index = idx;
    struct in6_addr in; inet_pton(AF_INET6, ip, &in);
    struct nlb m; nl_begin(&m, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, &a, sizeof a);
    nl_attr(&m, IFA_LOCAL, &in, 16); nl_attr(&m, IFA_ADDRESS, &in, 16);
    unsigned nodad = 0x02; /* IFA_F_NODAD: these cases test forwarding, not RFC 4862 (tuntest dad_*) */
    nl_attr(&m, 8 /* IFA_FLAGS */, &nodad, 4);
    return nl_do(s, &m);
}
/* ICMPv6 echo through an unprivileged ping socket; 0 on a reply. */
static int ping6_once(const char *dst, int ifidx) {
    int ic = socket(AF_INET6, SOCK_DGRAM, IPPROTO_ICMPV6);
    if (ic < 0) return 1;
    struct timeval tv = { 5, 0 };
    setsockopt(ic, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_in6 to; memset(&to, 0, sizeof to); to.sin6_family = AF_INET6;
    inet_pton(AF_INET6, dst, &to.sin6_addr); to.sin6_scope_id = ifidx;
    unsigned char pk[8] = { 128, 0, 0, 0, 0x12, 0x34, 0, 1 };
    if (sendto(ic, pk, 8, 0, (struct sockaddr *)&to, sizeof to) != 8) { close(ic); return 2; }
    unsigned char rb[64];
    ssize_t n = recv(ic, rb, sizeof rb, 0);
    close(ic);
    return n >= 8 && rb[0] == 129 ? 0 : 3;
}
static int tcp6_echo_srv(const char *bindip, int port, int notify) {
    int l = socket(AF_INET6, SOCK_STREAM, 0);
    struct sockaddr_in6 a; memset(&a, 0, sizeof a); a.sin6_family = AF_INET6; a.sin6_port = htons(port);
    inet_pton(AF_INET6, bindip, &a.sin6_addr);
    struct timeval tv = { 8, 0 };
    setsockopt(l, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    if (bind(l, (struct sockaddr *)&a, sizeof a) || listen(l, 2)) return 1;
    if (notify >= 0) { char ch = 'x'; write(notify, &ch, 1); }
    int c = accept(l, NULL, NULL);
    if (c < 0) return 2;
    char b[8]; ssize_t n = read(c, b, 8);
    if (n != 4) return 3;
    return write(c, b, 4) == 4 ? 0 : 4;
}
static int v6_child_body(void) {
    int cs = nl_sock();
    int idx = link_get(cs, "eth0", NULL, NULL);
    if (!idx || addr6_add(cs, idx, "fd00:6::2", 64) || link_set_up(cs, idx)) return 2;
    link_set_up(cs, link_get(cs, "lo", NULL, NULL));
    int r = tcp6_echo_srv("fd00:6::2", 27661, done_[1]);
    if (r) return 10 + r;
    return ping6_once("fd00:6::1", 0) ? 20 : 0;
}

static void veth6(void) {
    int s = nl_sock();
    pid_t c = spawn_ns(v6_child_body);
    int nsfd = netns_fd_of(c);
    int e = veth_new(s, "veth6A", "eth0", nsfd);
    close(nsfd);
    CHECK("veth6: pair created", e == 0);
    int ia = link_get(s, "veth6A", NULL, NULL);
    int ar = ia > 0 ? addr6_add(s, ia, "fd00:6::1", 64) : -1;
    errno = ar;
    CHECK("veth6: host end gets fd00:6::1/64", ar == 0);
    link_set_up(s, ia);
    write(ctl[1], "g", 1);
    char ch;
    CHECK("veth6: child configured", rd_to(done_[0], &ch) == 1);
    CHECK("veth6: host pings child fd00:6::2", ping6_once("fd00:6::2", 0) == 0);
    int t = socket(AF_INET6, SOCK_STREAM, 0);
    struct timeval tv = { 5, 0 };
    setsockopt(t, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_in6 d; memset(&d, 0, sizeof d); d.sin6_family = AF_INET6; d.sin6_port = htons(27661);
    inet_pton(AF_INET6, "fd00:6::2", &d.sin6_addr);
    int ce = connect(t, (struct sockaddr *)&d, sizeof d);
    CHECK("veth6: TCP connect to the child over v6", ce == 0);
    char b[8] = "ping";
    int ok = ce == 0 && write(t, b, 4) == 4 && read(t, b, 4) == 4 && !memcmp(b, "ping", 4);
    CHECK("veth6: TCP echo over v6", ok);
    close(t);
    CHECK("veth6: child served and pinged the host back", wait_child(c) == 0);
    close(s);
}

/* ---- bridge6 / veth6gw: IPv6 over a bridge (33:33 multicast flooding) and netns gateway routes ---- */
static const char *g_ip6;
static int v6_conf_eth0(void) {
    int cs = nl_sock();
    int idx = link_get(cs, "eth0", NULL, NULL);
    if (!idx || addr6_add(cs, idx, g_ip6, 64) || link_set_up(cs, idx)) return 2;
    link_set_up(cs, link_get(cs, "lo", NULL, NULL));
    close(cs);
    return 0;
}
static int br6_server_body(void) {
    int e = v6_conf_eth0(); if (e) return e;
    int r = tcp6_echo_srv(g_ip6, 27662, done_[1]);
    if (r) return 10 + r;
    return ping6_once("fd00:66::1", 0) ? 20 : 0;
}
static int br6_client_body(void) {
    int e = v6_conf_eth0(); if (e) return e;
    char ch = 'r'; write(done_[1], &ch, 1);
    if (read(ctl[0], &ch, 1) != 1) return 3;
    if (ping6_once("fd00:66::2", 0)) return 4;
    if (ping6_once("fd00:66::1", 0)) return 5;
    int t = socket(AF_INET6, SOCK_STREAM, 0);
    struct timeval tv = { 5, 0 };
    setsockopt(t, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_in6 d; memset(&d, 0, sizeof d); d.sin6_family = AF_INET6; d.sin6_port = htons(27662);
    inet_pton(AF_INET6, "fd00:66::2", &d.sin6_addr);
    if (connect(t, (struct sockaddr *)&d, sizeof d)) return 6;
    char b[8] = "ping";
    return write(t, b, 4) == 4 && read(t, b, 4) == 4 && !memcmp(b, "ping", 4) ? 0 : 7;
}
static void bridge6(void) {
    int s = nl_sock();
    unsigned char brmac[6] = { 0x02, 0x00, 0x5e, 0x98, 0x06, 0x01 };
    CHECK("bridge6: br6 created", br_new(s, "br6", brmac) == 0);
    int bidx = link_get(s, "br6", NULL, NULL);
    CHECK("bridge6: br6 fd00:66::1/64 + up", bidx > 0 && addr6_add(s, bidx, "fd00:66::1", 64) == 0 && link_set_up(s, bidx) == 0);
    g_ip6 = "fd00:66::2";
    pid_t ca = spawn_ns(br6_server_body);
    int cA[2] = { ctl[0], ctl[1] }, dA[2] = { done_[0], done_[1] };
    g_ip6 = "fd00:66::3";
    pid_t cb = spawn_ns(br6_client_body);
    int cB[2] = { ctl[0], ctl[1] }, dB[2] = { done_[0], done_[1] };
    CHECK("bridge6: netns A and B spawned", ca > 0 && cb > 0);
    if (ca <= 0 || cb <= 0) return;
    int fa = netns_fd_of(ca), fb = netns_fd_of(cb);
    CHECK("bridge6: veth ports created", veth_new_m(s, "v6brA", "eth0", fa, bidx) == 0 && veth_new_m(s, "v6brB", "eth0", fb, bidx) == 0);
    close(fa); close(fb);
    link_set_up(s, link_get(s, "v6brA", NULL, NULL)); link_set_up(s, link_get(s, "v6brB", NULL, NULL));
    char ch = 'g';
    write(cA[1], &ch, 1); write(cB[1], &ch, 1);
    CHECK("bridge6: A listening", rd_to(dA[0], &ch) == 1);
    CHECK("bridge6: B configured", rd_to(dB[0], &ch) == 1);
    CHECK("bridge6: host pings A over the bridge", ping6_once("fd00:66::2", 0) == 0);
    write(cB[1], &ch, 1);
    int rb = wait_child(cb);
    printf("B exit %d\n", rb);
    CHECK("bridge6: B: ping A, ping bridge addr, TCP echo with A", rb == 0);
    CHECK("bridge6: A served B and pinged the host back", wait_child(ca) == 0);
    int ia = link_get(s, "v6brA", NULL, NULL), ib = link_get(s, "v6brB", NULL, NULL);
    if (ia) link_del(s, ia);
    if (ib) link_del(s, ib);
    if (bidx) link_del(s, bidx);
    close(s);
}

static int route6_default(int s, int oif, const char *gw) {
    struct rtmsg r; memset(&r, 0, sizeof r);
    r.rtm_family = AF_INET6; r.rtm_table = RT_TABLE_MAIN; r.rtm_protocol = RTPROT_BOOT;
    r.rtm_scope = RT_SCOPE_UNIVERSE; r.rtm_type = RTN_UNICAST;
    struct in6_addr g; inet_pton(AF_INET6, gw, &g);
    struct nlb m; nl_begin(&m, RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, &r, sizeof r);
    nl_attr(&m, RTA_GATEWAY, &g, 16); nl_attr(&m, RTA_OIF, &oif, 4);
    return nl_do(s, &m);
}
static int gw6_child_body(void) {
    g_ip6 = "fd00:7::2";
    int e = v6_conf_eth0(); if (e) return e;
    int cs = nl_sock();
    if (ping6_once("fd00:9::1", 0) == 0) return 3;            /* no route yet: must fail */
    int idx = link_get(cs, "eth0", NULL, NULL);
    errno = route6_default(cs, idx, "fd00:7::1");
    if (errno) return 4;
    if (ping6_once("fd00:9::1", 0)) return 5;                 /* off-link host address through the gateway */
    close(cs);
    return 0;
}
static void veth6gw(void) {
    int s = nl_sock();
    pid_t c = spawn_ns(gw6_child_body);
    int nsfd = netns_fd_of(c);
    CHECK("veth6gw: pair created", veth_new(s, "v6gwA", "eth0", nsfd) == 0);
    close(nsfd);
    int ia = link_get(s, "v6gwA", NULL, NULL);
    CHECK("veth6gw: host end fd00:7::1/64 + fd00:9::1/128", ia > 0 && addr6_add(s, ia, "fd00:7::1", 64) == 0 && addr6_add(s, ia, "fd00:9::1", 128) == 0);
    link_set_up(s, ia);
    write(ctl[1], "g", 1);
    CHECK("veth6gw: child: no route fails, default via gw works", wait_child(c) == 0);
    if (ia) link_del(s, ia);
    close(s);
}

static void veth_ping(void) {
    /* ICMP echo both ways: child pings the host end, host pings the child. */
    int s = nl_sock();
    pid_t c = spawn_ns(idle_body);
    int nsfd = netns_fd_of(c);
    int e = veth_new(s, "vethP", "eth0", nsfd);
    close(nsfd);
    CHECK("veth_ping: pair created", e == 0);
    int ia = link_get(s, "vethP", NULL, NULL);
    addr_add(s, ia, "10.99.1.1", 24); link_set_up(s, ia);
    char cmd[256];
    /* the child's side is configured through a helper child that joins its netns */
    int ns = netns_fd_of(c);
    pid_t h = fork();
    if (h == 0) {
        if (setns(ns, CLONE_NEWNET)) _exit(1);
        int cs = nl_sock();
        int idx = link_get(cs, "eth0", NULL, NULL);
        if (!idx || addr_add(cs, idx, "10.99.1.2", 24) || link_set_up(cs, idx)) _exit(2);
        int lo = link_get(cs, "lo", NULL, NULL); link_set_up(cs, lo);
        int ic = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
        if (ic < 0) _exit(3);
        struct timeval tv = { 5, 0 };
        setsockopt(ic, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
        struct sockaddr_in to = { .sin_family = AF_INET };
        inet_pton(AF_INET, "10.99.1.1", &to.sin_addr);
        unsigned char pk[8] = { 8, 0, 0, 0, 0x12, 0x34, 0, 1 };
        if (sendto(ic, pk, 8, 0, (struct sockaddr *)&to, sizeof to) != 8) _exit(4);
        unsigned char rb[64];
        ssize_t n = recv(ic, rb, sizeof rb, 0);
        _exit(n >= 8 && rb[0] == 0 ? 0 : 5);
    }
    CHECK("veth_ping: child pings the host end", wait_child(h) == 0);
    /* host -> child */
    int ic = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    struct timeval tv = { 5, 0 };
    setsockopt(ic, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_in to = { .sin_family = AF_INET };
    inet_pton(AF_INET, "10.99.1.2", &to.sin_addr);
    unsigned char pk[8] = { 8, 0, 0, 0, 0x43, 0x21, 0, 1 };
    unsigned char rb[64];
    ssize_t n = ic >= 0 && sendto(ic, pk, 8, 0, (struct sockaddr *)&to, sizeof to) == 8 ? recv(ic, rb, sizeof rb, 0) : -1;
    CHECK("veth_ping: host pings the child end", n >= 8 && rb[0] == 0);
    (void)cmd;
    close(ns); close(ic);
    kill(c, SIGKILL); wait_child(c);
    close(s);
}

static void veth_dellink(void) {
    int s = nl_sock();
    pid_t c = spawn_ns(dellink_body);
    int nsfd = netns_fd_of(c);
    int e = veth_new(s, "vethD", "eth0", nsfd);
    close(nsfd);
    CHECK("veth_dellink: pair created", e == 0);
    CHECK("veth_dellink: vethD exists", link_get(s, "vethD", NULL, NULL) > 0);
    char ch = 'g'; write(ctl[1], &ch, 1);
    CHECK("veth_dellink: DELLINK eth0 in the child succeeded", wait_child(c) == 0);
    CHECK("veth_dellink: vethD gone from the host", link_get(s, "vethD", NULL, NULL) == 0);
    /* and from the host side, with the peer in a live netns */
    c = spawn_ns(idle_body);
    nsfd = netns_fd_of(c);
    e = veth_new(s, "vethE", "eth0", nsfd);
    close(nsfd);
    int ie = link_get(s, "vethE", NULL, NULL);
    CHECK("veth_dellink: host-side DELLINK", e == 0 && ie > 0 && link_del(s, ie) == 0 && link_get(s, "vethE", NULL, NULL) == 0);
    kill(c, SIGKILL); wait_child(c);
    CHECK("veth_dellink: DELLINK of a missing index is ENODEV", link_del(s, 9999) == ENODEV);
    close(s);
}

static void veth_naming(void) {
    int s = nl_sock();
    int e1 = veth_new(s, NULL, NULL, -1);
    int e2 = veth_new(s, NULL, NULL, -1);
    CHECK("veth_naming: unnamed pairs created", e1 == 0 && e2 == 0);
    int i0 = link_get(s, "veth0", NULL, NULL), i1 = link_get(s, "veth1", NULL, NULL);
    int i2 = link_get(s, "veth2", NULL, NULL), i3 = link_get(s, "veth3", NULL, NULL);
    CHECK("veth_naming: veth%d expands to veth0..veth3 (both ends, same netns)", i0 && i1 && i2 && i3);
    CHECK("veth_naming: EEXIST on a repeated name", veth_new(s, "vethN", "vethM", -1) == 0 && veth_new(s, "vethN", "vethX", -1) == EEXIST);
    if (i0) link_del(s, i0);
    if (i2) link_del(s, i2);
    int vn = link_get(s, "vethN", NULL, NULL);
    if (vn) link_del(s, vn);
    CHECK("veth_naming: DELLINK removes both ends", link_get(s, "veth1", NULL, NULL) == 0 && link_get(s, "veth3", NULL, NULL) == 0
          && link_get(s, "vethM", NULL, NULL) == 0 && count_veth(s) == 0);
    close(s);
}

static void veth_nsgone(void) {
    int s = nl_sock();
    int base = count_veth(s);
    int bad = 0;
    for (int i = 0; i < 200; i++) {
        pid_t c = spawn_ns(noop_body);
        if (c <= 0) { bad = 1; break; }
        int nsfd = netns_fd_of(c);
        int e = veth_new(s, "vethZ", "eth0", nsfd);
        close(nsfd);
        if (e) { printf("iteration %d: NEWLINK errno %d\n", i, e); bad = 1; kill(c, SIGKILL); wait_child(c); break; }
        char ch = 'g'; write(ctl[1], &ch, 1);
        wait_child(c);
        close(ctl[0]); close(ctl[1]); close(done_[0]); close(done_[1]);
        /* the netns died with the child: the pair must be reaped by the next request */
        int w = 0;
        while (link_get(s, "vethZ", NULL, NULL) && w++ < 50) usleep(20000);
        if (w >= 50) { printf("iteration %d: vethZ still present\n", i); bad = 1; break; }
    }
    CHECK("veth_nsgone: 200 pairs created and reaped when the netns died", !bad);
    CHECK("veth_nsgone: link count back to baseline", count_veth(s) == base);
    close(s);
}

/* Accepts one connection, hands the accepted fd to the parent over `fdpass` (SCM_RIGHTS) and exits,
 * leaving the accepted socket as the only thing that can still reference this netns. */
static int fdpass[2];
static int acceptpass_body(void) {
    char ip[32] = "10.99.96.2";
    int s = nl_sock();
    int idx = link_get(s, "eth0", NULL, NULL);
    if (!idx || addr_add(s, idx, ip, 24) || link_set_up(s, idx)) return 1;
    int t = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(7777) };
    if (bind(t, (struct sockaddr *)&a, sizeof a) || listen(t, 4)) return 2;
    char ch = 'r'; write(done_[1], &ch, 1);
    struct pollfd p = { t, POLLIN, 0 };
    if (poll(&p, 1, 15000) <= 0) return 3;
    int c = accept(t, NULL, NULL);
    if (c < 0) return 4;
    char cb[CMSG_SPACE(sizeof(int))]; memset(cb, 0, sizeof cb);
    char d = 'a'; struct iovec io = { &d, 1 };
    struct msghdr m = { .msg_iov = &io, .msg_iovlen = 1, .msg_control = cb, .msg_controllen = sizeof cb };
    struct cmsghdr *h = CMSG_FIRSTHDR(&m);
    h->cmsg_level = SOL_SOCKET; h->cmsg_type = SCM_RIGHTS; h->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(h), &c, sizeof c);
    if (sendmsg(fdpass[1], &m, 0) != 1) return 5;
    return 0;
}

/* An accepted socket belongs to the listener's netns (Linux sk_clone): while the parent holds it the netns
 * and its veth stay alive after every process in the netns exited, and are reaped once it is closed. */
static void accept_ns(void) {
    int s = nl_sock();
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, fdpass)) { CHECK("accept_ns: socketpair", 0); return; }
    pid_t c = spawn_ns(acceptpass_body);
    int nsfd = c > 0 ? netns_fd_of(c) : -1;
    int e = nsfd < 0 ? -1 : veth_new(s, "vethC", "eth0", nsfd);
    if (nsfd >= 0) close(nsfd);
    int ia = e ? 0 : link_get(s, "vethC", NULL, NULL);
    CHECK("accept_ns: pair created", ia > 0 && addr_add(s, ia, "10.99.96.1", 24) == 0 && link_set_up(s, ia) == 0);
    if (ia <= 0) { if (c > 0) { kill(c, SIGKILL); wait_child(c); } close(s); return; }
    char ch = 'g'; write(ctl[1], &ch, 1);
    CHECK("accept_ns: child netns listens", rd_to(done_[0], &ch) == 1);
    int t = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(7777) };
    inet_pton(AF_INET, "10.99.96.2", &to.sin_addr);
    CHECK("accept_ns: connect", connect(t, (struct sockaddr *)&to, sizeof to) == 0);
    char cb[CMSG_SPACE(sizeof(int))]; memset(cb, 0, sizeof cb);
    char d; struct iovec io = { &d, 1 };
    struct msghdr m = { .msg_iov = &io, .msg_iovlen = 1, .msg_control = cb, .msg_controllen = sizeof cb };
    int got = -1;
    struct pollfd p = { fdpass[0], POLLIN, 0 };
    if (poll(&p, 1, 15000) > 0 && recvmsg(fdpass[0], &m, 0) == 1) {
        struct cmsghdr *h = CMSG_FIRSTHDR(&m);
        if (h && h->cmsg_type == SCM_RIGHTS) memcpy(&got, CMSG_DATA(h), sizeof got);
    }
    CHECK("accept_ns: accepted fd received", got >= 0);
    CHECK("accept_ns: child exited 0", wait_child(c) == 0);
    /* the reaper runs with every request; give it ample time to (wrongly) reap */
    int alive = 1;
    for (int w = 0; w < 100; w++) { if (!link_get(s, "vethC", NULL, NULL)) { alive = 0; break; } usleep(20000); }
    CHECK("accept_ns: netns pinned by the accepted socket (veth survives 2 s)", alive);
    if (got >= 0) {
        struct timeval tv = { 5, 0 };
        setsockopt(t, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
        char b[4] = {0};
        int ok = write(t, "x", 1) == 1 && read(got, b, 1) == 1 && b[0] == 'x';
        CHECK("accept_ns: accepted socket still carries data", ok);
        close(got);
    }
    close(t);
    CHECK("accept_ns: veth reaped within 5 s of closing the accepted socket", gone_within(s, "vethC", 5000));
    close(fdpass[0]); close(fdpass[1]);
    close(s);
}

/* ---- bridge_l2: two netns behind br0 ------------------------------------- */
static const char *g_ip;
static int br_conf_eth0(void) {
    int s = nl_sock();
    int idx = link_get(s, "eth0", NULL, NULL);
    if (!idx) return 1;
    if (addr_add(s, idx, g_ip, 24)) return 2;
    if (link_set_up(s, idx)) return 3;
    int lo = link_get(s, "lo", NULL, NULL); link_set_up(s, lo);
    close(s);
    return 0;
}
/* netns A: eth0 10.98.0.2, serves one UDP echo and one TCP echo on 7777 */
static int br_server_body(void) {
    int e = br_conf_eth0(); if (e) return e;
    int u = socket(AF_INET, SOCK_DGRAM, 0), t = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(7777) };
    if (bind(u, (struct sockaddr *)&a, sizeof a)) return 4;
    if (bind(t, (struct sockaddr *)&a, sizeof a) || listen(t, 4)) return 5;
    char ch = 'r'; write(done_[1], &ch, 1);
    int served = 0;
    while (served < 2) {
        struct pollfd p[2] = { { u, POLLIN, 0 }, { t, POLLIN, 0 } };
        if (poll(p, 2, 20000) <= 0) return 6;
        if (p[0].revents & POLLIN) {
            char b[256]; struct sockaddr_in f; socklen_t fl = sizeof f;
            ssize_t n = recvfrom(u, b, sizeof b, 0, (struct sockaddr *)&f, &fl);
            if (n > 0) sendto(u, b, n, 0, (struct sockaddr *)&f, fl);
            served++;
        }
        if (p[1].revents & POLLIN) {
            int c = accept(t, NULL, NULL);
            char b[256]; ssize_t n = read(c, b, sizeof b);
            if (n > 0) write(c, b, n);
            close(c);
            served++;
        }
    }
    return 0;
}
static int icmp_ping(const char *ip) {
    int ic = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    if (ic < 0) return 0;
    struct timeval tv = { 5, 0 };
    setsockopt(ic, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_in to = { .sin_family = AF_INET };
    inet_pton(AF_INET, ip, &to.sin_addr);
    unsigned char pk[8] = { 8, 0, 0, 0, 0x55, 0x66, 0, 1 }, rb[64];
    ssize_t n = sendto(ic, pk, 8, 0, (struct sockaddr *)&to, sizeof to) == 8 ? recv(ic, rb, sizeof rb, 0) : -1;
    close(ic);
    return n >= 8 && rb[0] == 0;
}
/* netns B: eth0 10.98.0.3; talks to A (UDP+TCP), pings the bridge address, TCP to the host listener at 10.98.0.1:7778 */
static int br_client_body(void) {
    int e = br_conf_eth0(); if (e) return e;
    struct timeval tv = { 5, 0 };
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(7777) };
    inet_pton(AF_INET, "10.98.0.2", &to.sin_addr);
    char b[64] = {0};
    if (!icmp_ping("10.98.0.1")) return 14;
    if (!icmp_ping("10.98.0.2")) return 15;
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    setsockopt(u, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    if (sendto(u, "b-udp", 5, 0, (struct sockaddr *)&to, sizeof to) != 5) return 10;
    if (recv(u, b, sizeof b, 0) != 5 || memcmp(b, "b-udp", 5)) return 11;
    int t = socket(AF_INET, SOCK_STREAM, 0);
    setsockopt(t, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    if (connect(t, (struct sockaddr *)&to, sizeof to)) return 12;
    memset(b, 0, sizeof b);
    if (write(t, "b-tcp", 5) != 5 || read(t, b, sizeof b) != 5 || memcmp(b, "b-tcp", 5)) return 13;
    close(t);
    int h = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in hh = { .sin_family = AF_INET, .sin_port = htons(7778) };
    inet_pton(AF_INET, "10.98.0.1", &hh.sin_addr);
    setsockopt(h, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    if (connect(h, (struct sockaddr *)&hh, sizeof hh)) return 16;
    if (write(h, "to-host", 7) != 7) return 17;
    memset(b, 0, sizeof b);
    if (read(h, b, sizeof b) != 2 || memcmp(b, "ok", 2)) return 18;
    /* UDP to a server bound to the bridge address itself (aardvark-dns on 10.89.0.1:53) */
    int hu = socket(AF_INET, SOCK_DGRAM, 0);
    hh.sin_port = htons(7779);
    setsockopt(hu, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    if (sendto(hu, "q-udp", 5, 0, (struct sockaddr *)&hh, sizeof hh) != 5) return 19;
    memset(b, 0, sizeof b);
    if (recv(hu, b, sizeof b, 0) != 5 || memcmp(b, "a-udp", 5)) return 20;
    return 0;
}

static void bridge_l2(void) {
    int s = nl_sock();
    unsigned char brmac[6] = { 0x02, 0x00, 0x5e, 0x98, 0x00, 0x01 };
    CHECK("bridge_l2: RTM_NEWLINK kind=bridge br0", br_new(s, "br0", brmac) == 0);
    struct brinfo bi;
    int bidx = link_info(s, "br0", &bi);
    CHECK("bridge_l2: br0 exists, kind bridge", bidx > 0 && bi.isbr);
    CHECK("bridge_l2: br0 IFLA_ADDRESS is the requested MAC", bi.have_mac && !memcmp(bi.mac, brmac, 6));
    CHECK("bridge_l2: br0 10.98.0.1/24 + up", bidx > 0 && addr_add(s, bidx, "10.98.0.1", 24) == 0 && link_set_up(s, bidx) == 0);
    CHECK("bridge_l2: duplicate br0 is EEXIST", br_new(s, "br0", NULL) == EEXIST);
    /* host listener on 0.0.0.0:7778, reached through the bridge address */
    int hl = socket(AF_INET, SOCK_STREAM, 0);
    { int one = 1; setsockopt(hl, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one); }
    struct sockaddr_in ha = { .sin_family = AF_INET, .sin_port = htons(7778) };
    CHECK("bridge_l2: host wildcard listener", !bind(hl, (struct sockaddr *)&ha, sizeof ha) && !listen(hl, 4));
    /* host UDP server bound to the bridge address (not the wildcard) */
    int hu = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in hua = { .sin_family = AF_INET, .sin_port = htons(7779) };
    inet_pton(AF_INET, "10.98.0.1", &hua.sin_addr);
    CHECK("bridge_l2: host UDP bound to the bridge address", !bind(hu, (struct sockaddr *)&hua, sizeof hua));
    /* netns A and B, host ends enslaved at create time */
    g_ip = "10.98.0.2";
    pid_t ca = spawn_ns(br_server_body);
    int cA[2] = { ctl[0], ctl[1] }, dA[2] = { done_[0], done_[1] };
    g_ip = "10.98.0.3";
    pid_t cb = spawn_ns(br_client_body);
    int cB[2] = { ctl[0], ctl[1] };
    CHECK("bridge_l2: netns A and B spawned", ca > 0 && cb > 0);
    if (ca <= 0 || cb <= 0) return;
    int fa = netns_fd_of(ca), fb = netns_fd_of(cb);
    CHECK("bridge_l2: veth A created enslaved to br0 (IFLA_MASTER at create)", veth_new_m(s, "vethA", "eth0", fa, bidx) == 0);
    CHECK("bridge_l2: veth B created enslaved to br0", veth_new_m(s, "vethB", "eth0", fb, bidx) == 0);
    close(fa); close(fb);
    struct brinfo pa, pb;
    int ia = link_info(s, "vethA", &pa), ib = link_info(s, "vethB", &pb);
    CHECK("bridge_l2: ports report IFLA_MASTER = br0", ia > 0 && ib > 0 && pa.master == bidx && pb.master == bidx);
    CHECK("bridge_l2: dump with IFLA_MASTER=br0 lists exactly the two ports", count_master(s, bidx) == 2);
    CHECK("bridge_l2: ports up", link_set_up(s, ia) == 0 && link_set_up(s, ib) == 0);
    char ch = 'g';
    write(cA[1], &ch, 1);
    int rd = rd_to(dA[0], &ch);
    CHECK("bridge_l2: A configured eth0 and listens", rd == 1);
    if (rd != 1) { kill(ca, SIGKILL); kill(cb, SIGKILL); wait_child(ca); wait_child(cb); return; }
    CHECK("bridge_l2: host pings A across the bridge", icmp_ping("10.98.0.2"));
    /* B runs its script; the host accepts B's connection on 7778 */
    write(cB[1], &ch, 1);
    struct pollfd pl = { hl, POLLIN, 0 };
    int got = 0;
    if (poll(&pl, 1, 20000) > 0) {
        int c = accept(hl, NULL, NULL);
        char b[32] = {0};
        struct pollfd pc = { c, POLLIN, 0 };
        if (c >= 0 && poll(&pc, 1, 10000) > 0 && read(c, b, sizeof b) == 7 && !memcmp(b, "to-host", 7)) { write(c, "ok", 2); got = 1; }
        if (c >= 0) close(c);
    }
    CHECK("bridge_l2: B reached the host listener at 10.98.0.1", got);
    {
        struct pollfd pu = { hu, POLLIN, 0 };
        char ub[32] = {0};
        struct sockaddr_in from; socklen_t fl = sizeof from;
        int ug = 0;
        if (poll(&pu, 1, 10000) > 0 && recvfrom(hu, ub, sizeof ub, 0, (struct sockaddr *)&from, &fl) == 5
            && !memcmp(ub, "q-udp", 5)) { sendto(hu, "a-udp", 5, 0, (struct sockaddr *)&from, fl); ug = 1; }
        CHECK("bridge_l2: B's UDP reached the server bound to 10.98.0.1", ug);
    }
    close(hu);
    int rb = wait_child(cb);
    printf("B exit %d\n", rb);
    CHECK("bridge_l2: B: UDP+TCP to A, ping bridge addr, ping A, TCP to host", rb == 0);
    CHECK("bridge_l2: A served B and exited 0", wait_child(ca) == 0);
    close(hl);
    /* a netns that ran TCP may be reaped late (veth lane note): compare against what is left now */
    int base_m = count_master(s, bidx), base_v = count_veth(s);
    /* the ports and vifs of an ended netns go away one by one: wait until the counts are the same on 10 reads in a row (20 s at most) */
    for (int same = 0, w = 0; same < 10 && w < 1000; w++) {
        int m = count_master(s, bidx), v = count_veth(s);
        same = (m == base_m && v == base_v) ? same + 1 : 0;
        base_m = m; base_v = v;
        usleep(20000);
    }
    /* bridge_getlink (ports whose peer stays in the host netns, so they outlive the children) */
    CHECK("bridge_getlink: persistent ports vethQ/vethR enslaved at create",
          veth_new_m(s, "vethQ", "vethX", -1, bidx) == 0 && veth_new_m(s, "vethR", "vethY", -1, bidx) == 0);
    int qa = link_get(s, "vethQ", NULL, NULL), qb = link_get(s, "vethR", NULL, NULL);
    CHECK("bridge_getlink: br0 INFO_DATA has exact-size AGEING_TIME/FORWARD_DELAY/STP_STATE/VLAN_FILTERING",
          link_info(s, "br0", &bi) > 0 && bi.ageing_sz == 4 && bi.fwd_sz == 4 && bi.stp_sz == 4 && bi.vlan_sz == 1);
    CHECK("bridge_getlink: defaults ageing 30000, fwd_delay 1500, stp 0, vlan_filtering 0",
          bi.ageing == 30000 && bi.fwd == 1500 && bi.stp == 0 && bi.vlan == 0);
    CHECK("bridge_getlink: a non-bridge has no bridge INFO_DATA", link_info(s, "vethQ", &pa) > 0 && !pa.isbr && pa.master == bidx);
    CHECK("bridge_getlink: dump filter lists the two new ports", count_master(s, bidx) == base_m + 2);
    CHECK("bridge_getlink: SETLINK IFLA_MASTER=0 releases vethQ", link_set_master(s, qa, 0) == 0 && link_info(s, "vethQ", &pa) > 0 && pa.master == 0);
    CHECK("bridge_getlink: dump filter now lists one new port", count_master(s, bidx) == base_m + 1);
    CHECK("bridge_getlink: SETLINK IFLA_MASTER=br0 re-enslaves vethQ", link_set_master(s, qa, bidx) == 0 && link_info(s, "vethQ", &pa) > 0 && pa.master == bidx);
    CHECK("bridge_getlink: IFLA_MASTER to a non-bridge is rejected", link_set_master(s, qa, qb) != 0);
    unsigned char m2[6] = { 0x02, 0x00, 0x5e, 0x98, 0x00, 0x09 };
    CHECK("bridge_getlink: SETLINK changes the bridge MAC", link_set_mac(s, bidx, m2) == 0 && link_info(s, "br0", &bi) > 0 && !memcmp(bi.mac, m2, 6));
    /* bridge_teardown */
    CHECK("bridge_teardown: DELLINK vethQ", link_del(s, qa) == 0 && !link_get(s, "vethQ", NULL, NULL));
    CHECK("bridge_teardown: DELLINK vethR", link_del(s, qb) == 0 && !link_get(s, "vethR", NULL, NULL));
    CHECK("bridge_teardown: DELLINK br0", link_del(s, bidx) == 0 && !link_get(s, "br0", NULL, NULL));
    CHECK("bridge_teardown: no vifs left of ours", count_veth(s) <= base_v && !link_get(s, "vethX", NULL, NULL) && !link_get(s, "vethY", NULL, NULL));
    /* a bridge deleted with a port still attached releases the port */
    base_v = count_veth(s);
    CHECK("bridge_teardown: br1 with a port", br_new(s, "br1", NULL) == 0 && veth_new_m(s, "vethC", "vethD", -1, link_get(s, "br1", NULL, NULL)) == 0);
    int i1 = link_get(s, "br1", NULL, NULL);
    CHECK("bridge_teardown: DELLINK br1 with a live port releases it", link_del(s, i1) == 0 && !link_get(s, "br1", NULL, NULL)
          && link_info(s, "vethC", &pa) > 0 && pa.master == 0);
    int ic = link_get(s, "vethC", NULL, NULL);
    if (ic) link_del(s, ic);
    CHECK("bridge_teardown: nothing left over", count_veth(s) == base_v);
    close(s);
}

/* ---- fwd_udp / fwd_ping / fwd_off: a netns behind br0 reaching the outside via NAT ------------------ */
static int route_default(int s, int oif, const char *gw) {
    struct rtmsg r; memset(&r, 0, sizeof r);
    r.rtm_family = AF_INET; r.rtm_table = RT_TABLE_MAIN; r.rtm_protocol = RTPROT_BOOT;
    r.rtm_scope = RT_SCOPE_UNIVERSE; r.rtm_type = RTN_UNICAST;
    struct in_addr g; inet_pton(AF_INET, gw, &g);
    struct nlb m; nl_begin(&m, RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, &r, sizeof r);
    nl_attr(&m, RTA_GATEWAY, &g, 4); nl_attr(&m, RTA_OIF, &oif, 4);
    return nl_do(s, &m);
}
/* Count identity (nat == cport) and NATed IPv4 conntrack lines in /proc/net/nic, adding to the counters. */
static void ct_ident_scan(int *ident, int *nated) {
    FILE *tf = fopen("/proc/net/nic", "r");
    char l[1024];
    while (tf && fgets(l, sizeof l, tf)) {
        int pr, nt, cp, rp, a[8];
        if (sscanf(l, "fwd_ct: proto %d nat %d %d.%d.%d.%d:%d->%d.%d.%d.%d:%d", &pr, &nt, &a[0], &a[1], &a[2], &a[3], &cp, &a[4], &a[5], &a[6], &a[7], &rp) != 12) continue;
        if (nt == cp) (*ident)++; else (*nated)++;
    }
    if (tf) fclose(tf);
}
static const unsigned char VICTIM_MAC[6] = { 0x02, 0x00, 0x5e, 0x97, 0x00, 0xaa };
static int g_fwd_mode; /* 0 = UDP DNS query, 1 = ping the QEMU gateway; expect success */
static int g_fwd_expect = 1;
static int g_fwd_ident;         /* nftnat_nonat_ident: the routed-unchanged flow must be tracked by an identity conntrack entry (nat == cport) */
static int g_fwd_nonat;         /* nftnat_nonat_route: expect the route-without-NAT counter to move */
static const char *g_fwd_nft;   /* nft ruleset loaded before the container starts (nftnat_*) */
static int g_fwd_expect_ovr = -1;
static void fwd_resolver(char *out) {
    strcpy(out, "10.0.2.3");
    FILE *f = fopen("/etc/resolv.conf", "r");
    if (!f) return;
    char l[128];
    while (fgets(l, sizeof l, f)) {
        char ip[64];
        if (sscanf(l, "nameserver %63s", ip) == 1) { strcpy(out, ip); break; }
    }
    fclose(f);
}
/* the host's default gateway, from /proc/net/route (10.0.2.2 on QEMU user-net, other on vmnet) */
static void fwd_gateway(char *out) {
    strcpy(out, "10.0.2.2");
    FILE *f = fopen("/proc/net/route", "r");
    if (!f) return;
    char l[256];
    while (fgets(l, sizeof l, f)) {
        char ifn[32]; unsigned dst, gw, fl;
        if (sscanf(l, "%31s %x %x %x", ifn, &dst, &gw, &fl) == 4 && dst == 0 && (fl & 2)) {
            struct in_addr a = { .s_addr = gw };
            inet_ntop(AF_INET, &a, out, 16);
            break;
        }
    }
    fclose(f);
}
static long mono_ms(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000L + t.tv_nsec / 1000000L; }
static int dns_query(const char *srv) {
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct timeval tv = { 4, 0 };
    setsockopt(u, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(53) };
    inet_pton(AF_INET, srv, &to.sin_addr);
    unsigned char q[] = { 0x4c, 0x45, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0,
                          7, 'e','x','a','m','p','l','e', 3, 'c','o','m', 0, 0, 1, 0, 1 };
    unsigned char rb[512];
    int ok = 0;
    long t0 = mono_ms();
    for (int tries = 0; tries < 3 && !ok; tries++) {
        long ts = mono_ms();
        if (sendto(u, q, sizeof q, 0, (struct sockaddr *)&to, sizeof to) != (ssize_t)sizeof q) { printf("DETAIL dns try %d sendto errno %d\n", tries, errno); break; }
        ssize_t n = recv(u, rb, sizeof rb, 0);
        int e = errno;
        ok = n >= 12 && rb[0] == 0x4c && rb[1] == 0x45 && (rb[2] & 0x80);
        if (!ok) printf("DETAIL dns %s try %d: recv=%zd errno=%d after %ld ms (rcode/flags %02x%02x)\n", srv, tries, n, n < 0 ? e : 0, mono_ms() - ts, n >= 4 ? rb[2] : 0, n >= 4 ? rb[3] : 0);
    }
    if (ok) printf("DETAIL dns %s answered after %ld ms\n", srv, mono_ms() - t0);
    close(u);
    return ok;
}
/* TCP helpers: DNS over TCP/53 (2-byte length prefix) and an HTTP GET (-h IP[:PORT]). */
static const char *g_http; /* host:port for the HTTP GET, NULL = skip */
static int tcp_conn(const char *ip, int port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    struct timeval tv = { 8, 0 };
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(port) };
    inet_pton(AF_INET, ip, &to.sin_addr);
    if (connect(fd, (struct sockaddr *)&to, sizeof to)) { close(fd); return -1; }
    return fd;
}
static int tcp_dns_fd(int fd) {
    unsigned char q[] = { 0, 29, 0x4c, 0x45, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0,
                          7, 'e','x','a','m','p','l','e', 3, 'c','o','m', 0, 0, 1, 0, 1 };
    int ok = 0;
    if (send(fd, q, sizeof q, 0) == (ssize_t)sizeof q) {
        unsigned char rb[600]; int got = 0, want = 2;
        while (got < want) {
            ssize_t n = recv(fd, rb + got, sizeof rb - got, 0);
            if (n <= 0) break;
            got += n;
            if (got >= 2) want = 2 + (rb[0] << 8 | rb[1]);
        }
        ok = got >= 14 && got >= want && rb[2] == 0x4c && rb[3] == 0x45 && (rb[4] & 0x80);
    }
    return ok;
}
static int tcp_dns_c(const char *srv) {
    int fd = tcp_conn(srv, 53);
    if (fd < 0) return 0;
    int ok = tcp_dns_fd(fd);
    close(fd);
    return ok;
}
static int http_get(const char *hp) {
    char ip[64]; int port = 80;
    snprintf(ip, sizeof ip, "%s", hp);
    char *c = strchr(ip, ':');
    if (c) { *c = 0; port = atoi(c + 1); }
    int fd = tcp_conn(ip, port);
    if (fd < 0) return 0;
    char req[160];
    int rl = snprintf(req, sizeof req, "GET / HTTP/1.0\r\nHost: %s\r\nConnection: close\r\n\r\n", ip);
    char buf[2048]; int got = 0, ok = 0;
    if (send(fd, req, rl, 0) == rl) {
        ssize_t n;
        while ((n = recv(fd, buf + got, sizeof buf - 1 - got, 0)) > 0 && got < (int)sizeof buf - 1) got += n;
        buf[got] = 0;
        ok = got >= 12 && !strncmp(buf, "HTTP/", 5);
    }
    close(fd);
    return ok;
}
/* First live TCP NAT port the kernel reports (/proc/net/nic "fwd_nat_tcp:"); 0 if none.
 * Asked of the kernel, not probed with bind(): TIME_WAIT ports from earlier cases or
 * suites are not NAT-held and must not count. */
static int nat_scan(void) {
    FILE *f = fopen("/proc/net/nic", "r");
    if (!f) return 0;
    char line[1024]; int port = 0;
    while (fgets(line, sizeof line, f)) {
        if (strncmp(line, "fwd_nat_tcp:", 12)) continue;
        port = atoi(line + 12);
        break;
    }
    fclose(f);
    return port;
}
/* One counter of the fwd_stats line of /proc/net/nic (-1 if absent). */
static long stat_get(const char *key) {
    FILE *f = fopen("/proc/net/nic", "r");
    long v = -1;
    if (!f) return v;
    char line[1024], k[40];
    snprintf(k, sizeof k, " %s=", key);
    while (fgets(line, sizeof line, f)) {
        if (strncmp(line, "fwd_stats:", 10)) continue;
        char *p = strstr(line, k);
        if (p) v = atol(p + strlen(k));
        break;
    }
    fclose(f);
    return v;
}
/* Sum of the forwarder's per-flow / per-neighbour state counters (the "fwd_state:" line of /proc/net/nic:
 * conntrack, learn, park, replay, probe entries). After a bridge/veth teardown it must be back at its baseline. */
static int fwd_state_sum(char *detail, size_t n) {
    FILE *f = fopen("/proc/net/nic", "r");
    int sum = 0;
    if (!f) return -1;
    char line[512];
    while (fgets(line, sizeof line, f)) {
        if (strncmp(line, "fwd_state:", 10)) continue;
        if (detail) snprintf(detail, n, "%s", line);
        for (char *t = strtok(line + 10, " \n"); t; t = strtok(NULL, " \n")) {
            char *e = strchr(t, '=');
            if (!e || !strncmp(t, "pend=", 5) || !strncmp(t, "inq=", 4)) continue;
            sum += atoi(e + 1);
        }
    }
    fclose(f);
    return sum;
}
#define FWD_STATE_CHECK(name, base) do { char d_[512] = ""; int s_ = fwd_state_sum(d_, sizeof d_); char m_[160]; \
    snprintf(m_, sizeof m_, "%s: forwarder state (ct/learn/park/probe) is back to its baseline after teardown (%d, was %d)", name, s_, base); \
    CHECK(m_, s_ >= 0 && s_ <= base); if (s_ > base) printf("DIAG %s", d_); } while (0)

/* Failure diagnostic: print the kernel's live TCP NAT entries (fwd_nat_ent lines of /proc/net/nic). */
static void nat_dump(void) {
    FILE *f = fopen("/proc/net/nic", "r");
    if (!f) return;
    char line[1024];
    while (fgets(line, sizeof line, f))
        if (!strncmp(line, "fwd_nat_ent:", 12) || !strncmp(line, "fwd:", 4) || !strncmp(line, "fwd_stats:", 10)
            || !strncmp(line, "fwd_state:", 10) || !strncmp(line, "fwd_arp:", 8) || !strncmp(line, "fwd_pend:", 9) || !strncmp(line, "fwd_ct:", 7)) printf("DIAG %s", line);
    fclose(f);
}
/* The same lines as nat_dump(), collected into buf (only the fwd_stats line when it is long). */
static void nat_snap(char *buf, size_t n) {
    FILE *f = fopen("/proc/net/nic", "r");
    size_t o = 0;
    if (!f) return;
    char line[1024];
    while (fgets(line, sizeof line, f))
        if (!strncmp(line, "fwd_stats:", 10) || !strncmp(line, "fwd:", 4)) {
            size_t l = strlen(line);
            if (o + l + 1 < n) { memcpy(buf + o, line, l + 1); o += l; }
        }
    fclose(f);
}
/* A host bind() to `p` must fail with EADDRINUSE. */
static int nat_inuse(int p) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(p) };
    int r = bind(fd, (struct sockaddr *)&a, sizeof a), e = errno;
    close(fd);
    return r && e == EADDRINUSE;
}
static int nat_bindable(int p) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(p) };
    int r = bind(fd, (struct sockaddr *)&a, sizeof a);
    close(fd);
    return r == 0;
}
/* Bursts of echo requests from many ping sockets at once: the replies fill the NIC's receive queue
 * with frames that all go on to this container. The kernel took each of them one call deeper, and
 * 64 in a row did not fit on its stack. Every reply must still come in the order it was asked for. */
static int g_fwd_burst;
#define BURST_SOCKS 48
#define BURST_EACH 4
static int fwd_burst(const char *gw) {
    static int fd[BURST_SOCKS];
    struct sockaddr_in to = { .sin_family = AF_INET };
    inet_pton(AF_INET, gw, &to.sin_addr);
    int ok = 1, got = 0, sent = 0, order = 1;
    for (int i = 0; i < BURST_SOCKS; i++) {
        fd[i] = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, IPPROTO_ICMP);
        if (fd[i] < 0) { printf("DETAIL burst: socket %d errno %d\n", i, errno); ok = 0; }
    }
    for (int round = 0; ok && round < 25; round++) {
        int out = 0, in = 0, last[BURST_SOCKS];
        for (int i = 0; i < BURST_SOCKS; i++) last[i] = -1;
        for (int k = 0; k < BURST_EACH; k++)
            for (int i = 0; i < BURST_SOCKS; i++) {
                unsigned char pk[8] = { 8, 0, 0, 0, 0x55, i, round, k };
                if (sendto(fd[i], pk, 8, 0, (struct sockaddr *)&to, sizeof to) == 8) out++;
            }
        struct pollfd p[BURST_SOCKS];
        for (int i = 0; i < BURST_SOCKS; i++) p[i] = (struct pollfd){ fd[i], POLLIN, 0 };
        /* A lost reply ends the round after the timeout: ICMP may lose frames under load. */
        while (in < out && poll(p, BURST_SOCKS, 1000) > 0)
            for (int i = 0; i < BURST_SOCKS; i++) {
                unsigned char rb[64];
                while ((p[i].revents & POLLIN) && recv(fd[i], rb, sizeof rb, 0) >= 8) {
                    if (rb[0] != 0 || rb[6] != round) continue; /* late reply of an earlier round */
                    if (rb[7] <= last[i]) order = 0;
                    last[i] = rb[7];
                    in++;
                }
            }
        sent += out; got += in;
    }
    for (int i = 0; i < BURST_SOCKS; i++) if (fd[i] >= 0) close(fd[i]);
    printf("DETAIL burst: %d requests, %d replies, order %s\n", sent, got, order ? "kept" : "BROKEN");
    /* and forwarding still works afterwards */
    return ok && order && got > 0 && got >= sent / 2 && icmp_ping(gw);
}
static int fwd_body(void) {
    g_ip = "10.97.0.2";
    int s = nl_sock();
    int idx = link_get(s, "eth0", NULL, NULL);
    if (g_fwd_mode >= 8) link_set_mac(s, idx, VICTIM_MAC);
    if (!idx || addr_add(s, idx, g_ip, 24) || link_set_up(s, idx)) return 1;
    int lo = link_get(s, "lo", NULL, NULL); link_set_up(s, lo);
    if (route_default(s, idx, "10.97.0.1")) return 2;
    close(s);
    char ch = 'r'; write(done_[1], &ch, 1);
    if (rd_to(ctl[0], &ch) != 1) return 3;
    int ok;
    if (g_fwd_mode == 0) { char srv[64]; fwd_resolver(srv); ok = dns_query(srv); }
    else if (g_fwd_mode == 2) {
        char srv[64]; fwd_resolver(srv);
        ok = tcp_dns_c(srv);
        if (ok && g_http) ok = http_get(g_http);
    }
    else if (g_fwd_mode >= 8) { /* hold a flow; after the attacker acted, the same connection must still work */
        char srv[64]; fwd_resolver(srv);
        int fd = tcp_conn(srv, 53);
        if (fd < 0) return 9;
        write(done_[1], &ch, 1);
        rd_to(ctl[0], &ch);
        ok = tcp_dns_fd(fd);
        close(fd);
    }
    else if (g_fwd_mode == 3) {
        /* TTL 2, which is 1 behind the forwarder: the next hop's ICMP time-exceeded must come back. Not a closed port of
         * the gateway: slirp on a Linux host sends that port-unreachable from 127.0.0.1, which no receiver takes. */
        int u = socket(AF_INET, SOCK_DGRAM, 0), ttl = 2, on = 1;
        struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(7001) };
        inet_pton(AF_INET, "203.0.113.9", &a.sin_addr);
        struct timeval tv = { 3, 0 };
        setsockopt(u, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
        setsockopt(u, IPPROTO_IP, IP_TTL, &ttl, sizeof ttl);
        setsockopt(u, IPPROTO_IP, IP_RECVERR, &on, sizeof on);
        ok = 0;
        if (u >= 0 && !connect(u, (struct sockaddr *)&a, sizeof a)) {
            char b[8];
            for (int k = 0; k < 3 && !ok; k++) {
                long ts = mono_ms();
                ssize_t sn = send(u, "x", 1, 0), se = errno;
                ssize_t rn = recv(u, b, sizeof b, 0);
                int e = errno;
                if (rn < 0 && e == EHOSTUNREACH) ok = 1;
                else printf("DETAIL icmperr try %d: send=%zd(errno %zd) recv=%zd errno=%d after %ld ms\n", k, sn, sn < 0 ? se : 0, rn, rn < 0 ? e : 0, mono_ms() - ts);
            }
        }
        if (u >= 0) close(u);
    }
    else if (g_fwd_mode == 6) { /* TCP to the bridge's own address: a host 0.0.0.0 listener, with forwarding on */
        int fd = tcp_conn("10.97.0.1", 7779);
        ok = fd >= 0;
        if (fd >= 0) close(fd);
    }
    else if (g_fwd_mode == 7) { /* the same ports again after a reset: a new connection for the rules */
        char srv[64]; fwd_resolver(srv);
        for (int k = 0; k < 2; k++) {
            int fd = socket(AF_INET, SOCK_STREAM, 0), one = 1;
            struct timeval tv = { 5, 0 };
            struct linger lg = { 1, 0 };
            struct sockaddr_in me = { .sin_family = AF_INET, .sin_port = htons(40777) }, to = { .sin_family = AF_INET, .sin_port = htons(53) };
            inet_pton(AF_INET, srv, &to.sin_addr);
            setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
            setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
            setsockopt(fd, SOL_SOCKET, SO_LINGER, &lg, sizeof lg);
            if (bind(fd, (struct sockaddr *)&me, sizeof me)) return 8;
            ok = connect(fd, (struct sockaddr *)&to, sizeof to) == 0;
            close(fd);
            if (k) break;
            if (!ok) return 9;
            write(done_[1], &ch, 1);
            if (rd_to(ctl[0], &ch) != 1) return 7;
        }
    }
    else if (g_fwd_mode >= 4) { /* hold an established TCP flow open until released */
        char srv[64]; fwd_resolver(srv);
        int fd = tcp_conn(srv, 53);
        if (fd < 0) return 9;
        write(done_[1], &ch, 1);
        rd_to(ctl[0], &ch);
        close(fd);
        ok = 1;
    }
    else { char gw[32]; fwd_gateway(gw); ok = icmp_ping(gw); if (ok && g_fwd_burst) ok = fwd_burst(gw); }
    return ok == g_fwd_expect ? 0 : 4 + ok;
}
/* Attacker netns: takes the victim's MAC and the victim-network address, then pings the bridge to get learned. */
static int spoof_body(void) {
    int s = nl_sock();
    int idx = link_get(s, "eth0", NULL, NULL);
    if (!idx || link_set_mac(s, idx, VICTIM_MAC) || addr_add(s, idx, "10.97.0.3", 24) || link_set_up(s, idx)) return 1;
    int ok = icmp_ping("10.97.0.1");
    char ch = 'r'; write(done_[1], &ch, 1);
    return ok ? 0 : 2;
}
static int ip_forward_set(int on) {
    int fd = open("/proc/sys/net/ipv4/ip_forward", O_WRONLY);
    if (fd < 0) return -1;
    int r = write(fd, on ? "1\n" : "0\n", 2);
    close(fd);
    return r == 2 ? 0 : -1;
}
static const char *g_fwd_msg; /* overrides the per-mode check text */
static int g_early_listen; /* mode 6: bind the host listener before br0 exists (httpd before podman0) */
static void fwd_case(const char *name, int mode, int ipfwd) {
    char msg[96];
    long nonat0 = stat_get("route_nonat");
    int hl = -1;
    if (mode == 6 && g_early_listen) {
        hl = socket(AF_INET, SOCK_STREAM, 0);
    { int one = 1; setsockopt(hl, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one); }
        struct sockaddr_in ha = { .sin_family = AF_INET, .sin_port = htons(7779) };
        snprintf(msg, sizeof msg, "%s: host wildcard listener on 7779 (before br0)", name);
        CHECK(msg, !bind(hl, (struct sockaddr *)&ha, sizeof ha) && !listen(hl, 4));
    }
    int s = nl_sock();
    unsigned char brmac[6] = { 0x02, 0x00, 0x5e, 0x97, 0x00, 0x01 };
    int ok = br_new(s, "br0", brmac) == 0;
    int bidx = link_get(s, "br0", NULL, NULL);
    ok = ok && bidx > 0 && addr_add(s, bidx, "10.97.0.1", 24) == 0 && link_set_up(s, bidx) == 0;
    snprintf(msg, sizeof msg, "%s: br0 10.97.0.1/24 up", name); CHECK(msg, ok);
    snprintf(msg, sizeof msg, "%s: ip_forward=%d", name, ipfwd); CHECK(msg, ip_forward_set(ipfwd) == 0);
    g_fwd_mode = mode; g_fwd_expect = g_fwd_expect_ovr >= 0 ? g_fwd_expect_ovr : ipfwd;
    if (g_fwd_nft) {
        FILE *nf = fopen("/tmp/fn.nft", "w"); if (nf) { fputs(g_fwd_nft, nf); fclose(nf); }
        snprintf(msg, sizeof msg, "%s: nft -f loads the ruleset", name);
        CHECK(msg, system("nft -f /tmp/fn.nft >/tmp/fn.err 2>&1") == 0);
    }
    if (mode == 6 && !g_early_listen) {
        hl = socket(AF_INET, SOCK_STREAM, 0);
    { int one = 1; setsockopt(hl, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one); }
        struct sockaddr_in ha = { .sin_family = AF_INET, .sin_port = htons(7779) };
        snprintf(msg, sizeof msg, "%s: host wildcard listener on 7779", name);
        CHECK(msg, !bind(hl, (struct sockaddr *)&ha, sizeof ha) && !listen(hl, 4));
    }
    pid_t c = spawn_ns(fwd_body);
    int cc[2] = { ctl[0], ctl[1] }, dd[2] = { done_[0], done_[1] };
    snprintf(msg, sizeof msg, "%s: netns spawned", name); CHECK(msg, c > 0);
    if (c <= 0) { link_del(s, bidx); close(s); return; }
    int fc = netns_fd_of(c);
    ok = veth_new_m(s, "vethF", "eth0", fc, bidx) == 0;
    close(fc);
    int iv = link_get(s, "vethF", NULL, NULL);
    ok = ok && iv > 0 && link_set_up(s, iv) == 0;
    snprintf(msg, sizeof msg, "%s: veth enslaved + up", name); CHECK(msg, ok);
    char ch = 'g'; write(cc[1], &ch, 1);
    int rd = rd_to(dd[0], &ch);
    snprintf(msg, sizeof msg, "%s: netns configured eth0 + default via 10.97.0.1", name); CHECK(msg, rd == 1);
    /* The precondition must be sampled BEFORE "go": once the child is released its own resolver flow
     * can be established before the parent looks (seen on slow TCG: the only entry was the case's own
     * 10.97.0.2 -> resolver flow, age 0), which is not a leak. */
    if (mode >= 4 && mode != 6) {
        snprintf(msg, sizeof msg, "%s: precondition: no NAT port is held yet", name);
        { int held = nat_scan(); if (held) nat_dump(); CHECK(msg, held == 0); }
    }
    char pre[1536]; pre[0] = 0;
    if (mode < 4) nat_snap(pre, sizeof pre); /* counters before the flow, printed with the failure dump to diff against */
    if (rd == 1) write(cc[1], &ch, 1); /* go */
    int natp = 0;
    if (mode >= 4 && mode != 6) {
        rd = rd_to(dd[0], &ch);
        snprintf(msg, sizeof msg, "%s: TCP flow to the resolver established through NAT", name); CHECK(msg, rd == 1);
        natp = nat_scan();
        if (mode == 4) {
            snprintf(msg, sizeof msg, "%s: host bind() to the in-use NAT port gets EADDRINUSE (port %d)", name, natp);
            CHECK(msg, natp > 0 && nat_inuse(natp));
            write(cc[1], &ch, 1);
        } else if (mode == 10 || mode == 7) {
            /* a filter rule added while the flow is established must bite its next packets */
            FILE *nf = fopen("/tmp/fn.nft", "w");
            if (nf) { fprintf(nf, "table inet midflow {\n chain FORWARD { type filter hook forward priority filter; policy accept;\n  ct state %s drop\n }\n}\n", mode == 7 ? "new" : "established"); fclose(nf); }
            snprintf(msg, sizeof msg, "%s: nft -f adds `ct state %s drop` mid-flow", name, mode == 7 ? "new" : "established");
            CHECK(msg, system("nft -f /tmp/fn.nft >/tmp/fn.err 2>&1") == 0);
            usleep(200000);
            write(cc[1], &ch, 1);
        } else if (mode >= 8) {
            /* attacker B: own netns, veth with the victim's MAC, then act (6: delete it, 7: join br0 and get learned) */
            int bc[2] = { ctl[0], ctl[1] };
            (void)bc;
            pid_t b = spawn_ns(mode == 9 ? spoof_body : idle_body);
            int bcc[2] = { ctl[0], ctl[1] }, bdd[2] = { done_[0], done_[1] };
            snprintf(msg, sizeof msg, "%s: attacker netns spawned", name); CHECK(msg, b > 0);
            int fb = b > 0 ? netns_fd_of(b) : -1;
            int mst = mode == 9 ? bidx : 0;
            int vr = veth_new_m(s, "vethB", "eth0", fb, mst);
            if (fb >= 0) close(fb);
            int ib = link_get(s, "vethB", NULL, NULL);
            snprintf(msg, sizeof msg, "%s: attacker veth created", name); CHECK(msg, vr == 0 && ib > 0);
            if (mode == 8) {
                link_set_mac(s, ib, VICTIM_MAC);
                link_del(s, ib);
                snprintf(msg, sizeof msg, "%s: attacker veth deleted", name); CHECK(msg, gone_within(s, "vethB", 3000));
                usleep(300000);
            } else {
                link_set_up(s, ib);
                write(bcc[1], &ch, 1);
                snprintf(msg, sizeof msg, "%s: attacker (victim MAC) pinged br0", name); CHECK(msg, rd_to(bdd[0], &ch) == 1);
                usleep(200000);
            }
            write(cc[1], &ch, 1);   /* victim: query on its held flow */
            int brc = 0;
            if (b > 0) { kill(b, SIGKILL); brc = wait_child(b); }
            (void)brc;
        } else kill(c, SIGKILL);
    }
    /* The identity entry dies with the netns (veth forget is asynchronous after the holder exits), so it
     * must be observed while the child is alive: poll until it shows up, then reap. */
    int seen_ident = 0, seen_nated = 0;
    if (g_fwd_ident) {
        for (int i = 0; i < 600 && seen_ident == 0; i++) {
            int id = 0, nt = 0;
            ct_ident_scan(&id, &nt);
            if (id > seen_ident) seen_ident = id;
            if (nt > seen_nated) seen_nated = nt;
            if (seen_ident == 0) usleep(50000);
        }
    }
    int rc = wait_child(c);
    if (mode == 5) {
        /* netns teardown (veth/vif forget) is asynchronous; on a loaded TCG box it takes longer than 0.5 s */
        for (int i = 0; i < 100 && !(natp > 0 && nat_bindable(natp) && nat_scan() == 0); i++) usleep(100000);
        snprintf(msg, sizeof msg, "%s: after the netns died its NAT port %d is released", name, natp);
        { int rel = natp > 0 && nat_bindable(natp); if (!rel) nat_dump(); CHECK(msg, rel); }
        snprintf(msg, sizeof msg, "%s: no NAT port stays reserved", name); CHECK(msg, nat_scan() == 0);
        rc = 0;
    }
    printf("%s child exit %d\n", name, rc);
    if (g_fwd_msg) snprintf(msg, sizeof msg, "%s: %s", name, g_fwd_msg);
    else if (g_fwd_nft) snprintf(msg, sizeof msg, "%s: %s", name, g_fwd_expect ? "UDP DNS query is answered: the subnet has a masquerade rule" : "UDP DNS query gets no reply: no masquerade rule for the subnet (internal)");
    else if (mode == 6) snprintf(msg, sizeof msg, "%s: connect to the bridge address reaches the host 0.0.0.0 listener", name);
    else if (mode == 10) snprintf(msg, sizeof msg, "%s: established TCP flow is dropped by a rule added mid-flow (FORWARD sees established packets)", name);
    else if (mode == 7) snprintf(msg, sizeof msg, "%s: a SYN on the ports of a finished connection is `ct state new`", name);
    else if (mode == 8) snprintf(msg, sizeof msg, "%s: victim flow survives another netns deleting a link with its MAC", name);
    else if (mode == 9) snprintf(msg, sizeof msg, "%s: spoofed MAC does not steal the victim's return traffic", name);
    else if (mode == 2) snprintf(msg, sizeof msg, "%s: TCP DNS query to the resolver%s is answered through NAT", name, g_http ? " and an HTTP GET" : "");
    else if (mode >= 4) snprintf(msg, sizeof msg, "%s: flow holder exited cleanly", name);
    else if (mode == 0 && ipfwd) snprintf(msg, sizeof msg, "%s: UDP DNS query to the resolver is answered through NAT", name);
    else if (mode == 3 && ipfwd) snprintf(msg, sizeof msg, "%s: ICMP time-exceeded for a NATed UDP flow reaches the container (EHOSTUNREACH)", name);
    else if (mode == 1 && ipfwd) snprintf(msg, sizeof msg, "%s: ICMP echo to the default gateway is answered through NAT", name);
    else snprintf(msg, sizeof msg, "%s: ip_forward=0 means no reply (nothing forwarded)", name);
    if (rc != 0 && mode < 4) {
        printf("DIAG %s failed (child rc %d); counters BEFORE the flow:\n%s", name, rc, pre[0] ? pre : "(none)\n");
        printf("DIAG counters AFTER (conntrack/ARP/pending live now):\n");
        nat_dump();
    }
    CHECK(msg, rc == 0);
    if (g_fwd_nonat) {
        snprintf(msg, sizeof msg, "%s: routed to the NIC subnet with the source kept (route_nonat %ld -> %ld), no NAT mapping", name, nonat0, stat_get("route_nonat"));
        CHECK(msg, stat_get("route_nonat") > nonat0 && nat_scan() == 0);
    }
    if (g_fwd_ident) {
        int ident = seen_ident, nated = seen_nated;
        ct_ident_scan(&ident, &nated);
        snprintf(msg, sizeof msg, "%s: the flow is tracked by an identity conntrack entry (%d identity, %d NATed)", name, ident, nated);
        CHECK(msg, ident >= 1 && nated == 0);
    }
    ip_forward_set(0);
    if (g_fwd_nft) system("nft delete table inet netavark");
    if (mode == 10 || mode == 7) system("nft delete table inet midflow");
    if (hl >= 0) close(hl);
    if (iv > 0) link_del(s, iv);
    link_del(s, bidx);
    close(s);
}


/* ---- routed forwarding without NAT: bridge A -> host (ip_forward) -> bridge B -------------------------------- */
static int g_rt_role; /* 0 client in 10.97.0.0/24, 1 UDP server in 10.98.0.0/24 */
static int g_rt_expect; /* client: 1 = a reply is expected */
static const char *g_rt_src = "10.97.0.2"; /* the source the server is to see */
static int rt_body(void) {
    const char *ip = g_rt_role ? "10.98.0.2" : "10.97.0.2", *gw = g_rt_role ? "10.98.0.1" : "10.97.0.1";
    int s = nl_sock();
    int idx = link_get(s, "eth0", NULL, NULL);
    if (!idx || addr_add(s, idx, ip, 24) || link_set_up(s, idx)) return 1;
    int lo = link_get(s, "lo", NULL, NULL); link_set_up(s, lo);
    if (route_default(s, idx, gw)) return 2;
    close(s);
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in me = { .sin_family = AF_INET, .sin_port = htons(7000) };
    if (g_rt_role) { inet_pton(AF_INET, ip, &me.sin_addr); if (bind(u, (struct sockaddr *)&me, sizeof me)) return 6; }
    char ch = 'r'; write(done_[1], &ch, 1);
    if (g_rt_role) {
        for (int i = 0; i < 40; i++) {
            struct pollfd p = { u, POLLIN, 0 };
            if (poll(&p, 1, 1000) <= 0) continue;
            char b[64]; struct sockaddr_in from; socklen_t fl = sizeof from;
            if (recvfrom(u, b, sizeof b, 0, (struct sockaddr *)&from, &fl) <= 0) continue;
            char r[64]; char fa[32]; inet_ntop(AF_INET, &from.sin_addr, fa, sizeof fa);
            int n = snprintf(r, sizeof r, "from=%s", fa);
            sendto(u, r, n, 0, (struct sockaddr *)&from, fl);
        }
        return 0;
    }
    if (rd_to(ctl[0], &ch) != 1) return 3;
    struct timeval tv = { 2, 0 };
    setsockopt(u, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(7000) };
    inet_pton(AF_INET, "10.98.0.2", &to.sin_addr);
    int got = 0;
    for (int k = 0; k < 6 && !got; k++) {
        char b[64];
        struct timespec t0, t1; clock_gettime(CLOCK_MONOTONIC, &t0);
        sendto(u, "hi", 2, 0, (struct sockaddr *)&to, sizeof to);
        ssize_t n = recv(u, b, sizeof b - 1, 0);
        clock_gettime(CLOCK_MONOTONIC, &t1);
        int ms = (t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000;
        if (n > 0) {
            b[n] = 0; got = 1; printf("DETAIL routed reply '%s' try %d (%d ms)\n", b, k, ms); fflush(stdout);
            if (strncmp(b, "from=", 5) || strcmp(b + 5, g_rt_src)) return 5;
            /* cold neighbour caches on both bridges: the first packet is parked, not dropped */
            { char m2[96]; snprintf(m2, sizeof m2, "routed first packet is not lost (try %d, %d ms < 100)", k, ms); CHECK(m2, k == 0 && ms < 100); }
        }
    }
    if (got && g_rt_expect && strcmp(g_rt_src, "10.97.0.2")) {
        /* Translated flows: a second datagram of the first one, another flow, and an echo. */
        char b[64];
        if (sendto(u, "hi", 2, 0, (struct sockaddr *)&to, sizeof to) != 2 || recv(u, b, sizeof b, 0) <= 0) return 7;
        int u2 = socket(AF_INET, SOCK_DGRAM, 0);
        setsockopt(u2, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
        if (sendto(u2, "hi", 2, 0, (struct sockaddr *)&to, sizeof to) != 2 || recv(u2, b, sizeof b, 0) <= 0) return 8;
        if (!icmp_ping("10.98.0.2") || !icmp_ping("10.98.0.2")) return 9;
        /* A closed port: the error comes back to the socket through the translation. */
        int u3 = socket(AF_INET, SOCK_DGRAM, 0);
        setsockopt(u3, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
        to.sin_port = htons(7999);
        if (connect(u3, (struct sockaddr *)&to, sizeof to) || send(u3, "hi", 2, 0) != 2) return 10;
        if (recv(u3, b, sizeof b, 0) >= 0 || errno != ECONNREFUSED) return 11;
        close(u2); close(u3);
    }
    return got == g_rt_expect ? 0 : 4 + got;
}
static const char *g_rt_what; /* what the case shows, if it is not one of the plain ones */
static int g_rt_blocked;      /* the loaded rules let no flow begin */
static void routed_case(const char *name, int ipfwd) {
    char msg[160];
    int fs_base = fwd_state_sum(NULL, 0);
    int s = nl_sock();
    unsigned char m0[6] = { 0x02, 0x00, 0x5e, 0x97, 0x00, 0x01 }, m1[6] = { 0x02, 0x00, 0x5e, 0x98, 0x00, 0x01 };
    int ok = br_new(s, "br0", m0) == 0 && br_new(s, "br1", m1) == 0;
    int b0 = link_get(s, "br0", NULL, NULL), b1 = link_get(s, "br1", NULL, NULL);
    ok = ok && b0 > 0 && b1 > 0 && addr_add(s, b0, "10.97.0.1", 24) == 0 && link_set_up(s, b0) == 0
        && addr_add(s, b1, "10.98.0.1", 24) == 0 && link_set_up(s, b1) == 0;
    snprintf(msg, sizeof msg, "%s: br0 10.97.0.1/24 and br1 10.98.0.1/24 up", name); CHECK(msg, ok);
    snprintf(msg, sizeof msg, "%s: ip_forward=%d", name, ipfwd); CHECK(msg, ip_forward_set(ipfwd) == 0);
    g_rt_expect = ipfwd && !g_rt_blocked;
    char ch = 'g';
    g_rt_role = 1;
    pid_t sv = spawn_ns(rt_body);
    int scc[2] = { ctl[0], ctl[1] }, sdd[2] = { done_[0], done_[1] };
    int fc = netns_fd_of(sv);
    int vs = veth_new_m(s, "vethS", "eth0", fc, b1) == 0 && link_set_up(s, link_get(s, "vethS", NULL, NULL)) == 0;
    close(fc);
    write(scc[1], &ch, 1);
    snprintf(msg, sizeof msg, "%s: server container on br1 serves UDP 7000", name); CHECK(msg, sv > 0 && vs && rd_to(sdd[0], &ch) == 1);
    g_rt_role = 0;
    pid_t cl = spawn_ns(rt_body);
    int cc[2] = { ctl[0], ctl[1] }, dd[2] = { done_[0], done_[1] };
    fc = netns_fd_of(cl);
    int vc = veth_new_m(s, "vethC", "eth0", fc, b0) == 0 && link_set_up(s, link_get(s, "vethC", NULL, NULL)) == 0;
    close(fc);
    write(cc[1], &ch, 1);
    snprintf(msg, sizeof msg, "%s: client container on br0 configured", name); CHECK(msg, cl > 0 && vc && rd_to(dd[0], &ch) == 1);
    write(cc[1], &ch, 1);
    int rc = wait_child(cl);
    kill(sv, SIGKILL); wait_child(sv);
    if (rc != 0) { printf("DIAG %s child rc %d\n", name, rc); nat_dump(); fflush(stdout); printf("DIAG nft ruleset:\n"); fflush(stdout); system("nft list ruleset 2>&1; echo DIAG ip_forward all default br0 br1; cat /proc/sys/net/ipv4/ip_forward /proc/sys/net/ipv4/conf/all/forwarding /proc/sys/net/ipv4/conf/default/forwarding /proc/sys/net/ipv4/conf/br0/forwarding /proc/sys/net/ipv4/conf/br1/forwarding 2>&1"); }
    if (g_rt_what) snprintf(msg, sizeof msg, "%s: %s (exit %d)", name, g_rt_what, rc);
    else if (ipfwd) snprintf(msg, sizeof msg, "%s: UDP crosses br0 -> host -> br1 routed, source address kept (no NAT)", name);
    else snprintf(msg, sizeof msg, "%s: ip_forward=0 means nothing is routed between the bridges", name);
    CHECK(msg, rc == 0);
    ip_forward_set(0);
    link_del(s, link_get(s, "vethS", NULL, NULL)); link_del(s, link_get(s, "vethC", NULL, NULL));
    link_del(s, b0); link_del(s, b1);
    FWD_STATE_CHECK(name, fs_base);
    close(s);
}
static void routed_on(void) { routed_case("routed_l3", 1); }
static void routed_off(void) { routed_case("routed_l3_off", 0); }
/* The same path with rules loaded. */
static int rules_load(const char *name, const char *rules) {
    char msg[96];
    FILE *nf = fopen("/tmp/rt.nft", "w");
    if (nf) { fputs(rules, nf); fclose(nf); }
    snprintf(msg, sizeof msg, "%s: nft -f loads the ruleset", name);
    int ok = nf && system("nft -f /tmp/rt.nft >/tmp/rt.err 2>&1") == 0;
    CHECK(msg, ok);
    if (!ok) { system("cat /tmp/rt.err"); }
    return ok;
}
static void routed_rules(const char *name, const char *rules, const char *what) {
    if (!rules_load(name, rules)) return;
    g_rt_what = what;
    routed_case(name, 1);
    g_rt_what = NULL;
    system("nft delete table inet rtstate");
}
#define RT_STATE "table inet rtstate {\n chain fw { type filter hook forward priority filter; policy drop;\n  ct state established,related accept\n"
static void routed_state(void) {
    routed_rules("routed_l3_state", RT_STATE "  ip saddr 10.97.0.0/24 ct state new accept\n }\n}\n", "br0's side may begin a flow, the answers are established");
}
static void routed_state_none(void) {
    g_rt_blocked = 1;
    routed_rules("routed_l3_state_none", RT_STATE " }\n}\n", "a first packet is not `ct state established`");
    g_rt_blocked = 0;
}
/* Postrouting asks for a masquerade: the server sees the address of its own bridge. */
#define RT_MASQ(m) RT_STATE "  ct state new accept\n }\n chain post { type nat hook postrouting priority srcnat; policy accept;\n  " m "\n }\n}\n"
static void routed_masq(void) {
    g_rt_src = "10.98.0.1";
    routed_rules("routed_l3_masq", RT_MASQ("ip saddr 10.97.0.0/24 ip daddr != 10.97.0.0/24 masquerade"), "UDP and echoes cross br0 -> host -> br1 masqueraded");
    g_rt_src = "10.97.0.2";
}

/* A re-created link must start from conf/default, not inherit the deleted link's per-interface forwarding
 * (stale sysctl state made routed_l3 fail after nftnat_xbridge/hairpin: br1 kept forwarding=0 from an earlier case). */
static int proc_int(const char *path) {
    char b[32] = "";
    FILE *f = fopen(path, "r");
    if (!f) return -1;
    if (!fgets(b, sizeof b, f)) b[0] = 0;
    fclose(f);
    return b[0] ? atoi(b) : -1;
}
static void ifctl_recreate(void) {
    int s = nl_sock();
    unsigned char m[6] = { 0x02, 0x00, 0x5e, 0x99, 0x00, 0x01 };
    ip_forward_set(0);
    int ok = br_new(s, "br9", m) == 0;
    ok = ok && ip_forward_set(0) == 0 && proc_int("/proc/sys/net/ipv4/conf/br9/forwarding") == 0;
    CHECK("ifctl_recreate: br9 exists with forwarding=0", ok);
    link_del(s, link_get(s, "br9", NULL, NULL));
    ip_forward_set(1);
    ok = br_new(s, "br9", m) == 0;
    int v = proc_int("/proc/sys/net/ipv4/conf/br9/forwarding");
    char msg[128]; snprintf(msg, sizeof msg, "ifctl_recreate: a re-created br9 starts from conf/default forwarding=1, not the old link's 0 (got %d)", v);
    CHECK(msg, ok && v == 1);
    link_del(s, link_get(s, "br9", NULL, NULL));
    ip_forward_set(0);
    close(s);
}

/* ---- nftnat: rulesets from netavark's nftables driver drive DNAT (podnat L2) ------------------------- */
static int g_nn_mode;      /* 0 host->127.0.0.1:H, 1 container -> bridge:H (self hairpin), 2 second container -> bridge:H */
static int g_nn_ms;        /* last nn_connect latency */
static int g_nn_role;      /* 0 server container, 1 client container */
static const char NN_RULES[] =
 "table inet netavark {\n"
 " chain FORWARD { type filter hook forward priority filter; policy accept;\n"
 "  ct state invalid drop\n"
 "  ip daddr 10.97.0.0/24 ct state established,related accept\n"
 "  ip saddr 10.97.0.0/24 accept\n }\n"
 " chain POSTROUTING { type nat hook postrouting priority srcnat; policy accept;\n"
 "  meta mark & 0x00002000 == 0x00002000 masquerade\n }\n"
 " chain PREROUTING { type nat hook prerouting priority dstnat; policy accept;\n"
 "  fib daddr type local jump NETAVARK-HOSTPORT-DNAT\n }\n"
 " chain OUTPUT { type nat hook output priority dstnat; policy accept;\n"
 "  fib daddr type local jump NETAVARK-HOSTPORT-DNAT\n }\n"
 " chain NETAVARK-HOSTPORT-DNAT { tcp dport 8080 jump nv_x_dnat\n }\n"
 " chain NETAVARK-HOSTPORT-SETMARK { meta mark set meta mark | 0x00002000\n }\n"
 " chain nv_x_dnat {\n"
 "  ip saddr 10.97.0.0/24 tcp dport 8080 jump NETAVARK-HOSTPORT-SETMARK\n"
 "  ip saddr 127.0.0.1 tcp dport 8080 jump NETAVARK-HOSTPORT-SETMARK\n"
 "  tcp dport 8080 dnat ip to 10.97.0.2:80\n }\n"
 "}\n";
static const char NN_RULES_UDP[] =
 "table inet netavark {\n"
 " chain FORWARD { type filter hook forward priority filter; policy accept;\n  ct state invalid drop\n  ip saddr 10.97.0.0/24 accept\n }\n"
 " chain POSTROUTING { type nat hook postrouting priority srcnat; policy accept;\n  meta mark & 0x00002000 == 0x00002000 masquerade\n }\n"
 " chain PREROUTING { type nat hook prerouting priority dstnat; policy accept;\n  fib daddr type local jump NETAVARK-HOSTPORT-DNAT\n }\n"
 " chain OUTPUT { type nat hook output priority dstnat; policy accept;\n  fib daddr type local jump NETAVARK-HOSTPORT-DNAT\n }\n"
 " chain NETAVARK-HOSTPORT-DNAT { ip daddr 127.0.0.1 udp dport 9090 jump nv_x_dnat\n }\n"
 " chain NETAVARK-HOSTPORT-SETMARK { meta mark set meta mark | 0x00002000\n }\n"
 " chain nv_x_dnat {\n"
 "  ip saddr 10.97.0.0/24 ip daddr 127.0.0.1 udp dport 9090 jump NETAVARK-HOSTPORT-SETMARK\n"
 "  ip saddr 127.0.0.1 ip daddr 127.0.0.1 udp dport 9090 jump NETAVARK-HOSTPORT-SETMARK\n"
 "  ip daddr 127.0.0.1 udp dport 9090 dnat ip to 10.97.0.2:90\n }\n"
 "}\n";
static const char NN_RULES_RANGE[] =
 "table inet netavark {\n"
 " chain FORWARD { type filter hook forward priority filter; policy accept;\n  ct state invalid drop\n  ip saddr 10.97.0.0/24 accept\n }\n"
 " chain POSTROUTING { type nat hook postrouting priority srcnat; policy accept;\n  meta mark & 0x00002000 == 0x00002000 masquerade\n }\n"
 " chain PREROUTING { type nat hook prerouting priority dstnat; policy accept;\n  fib daddr type local jump NETAVARK-HOSTPORT-DNAT\n }\n"
 " chain OUTPUT { type nat hook output priority dstnat; policy accept;\n  fib daddr type local jump NETAVARK-HOSTPORT-DNAT\n }\n"
 " chain NETAVARK-HOSTPORT-DNAT { tcp dport 8000-8002 jump nv_x_dnat\n }\n"
 " chain NETAVARK-HOSTPORT-SETMARK { meta mark set meta mark | 0x00002000\n }\n"
 " chain nv_x_dnat {\n"
 "  ip saddr 127.0.0.1 tcp dport 8000-8002 jump NETAVARK-HOSTPORT-SETMARK\n"
 "  tcp dport 8000 dnat ip to 10.97.0.2:8000\n  tcp dport 8001 dnat ip to 10.97.0.2:8001\n  tcp dport 8002 dnat ip to 10.97.0.2:8002\n }\n"
 "}\n";

#define NN_HPI_COMMON \
 " chain POSTROUTING { type nat hook postrouting priority srcnat; policy accept;\n  meta mark & 0x00002000 == 0x00002000 masquerade\n }\n" \
 " chain PREROUTING { type nat hook prerouting priority dstnat; policy accept;\n  fib daddr type local jump NETAVARK-HOSTPORT-DNAT\n }\n" \
 " chain NETAVARK-HOSTPORT-DNAT { udp dport 8080 jump nv_x_dnat\n }\n" \
 " chain NETAVARK-HOSTPORT-SETMARK { meta mark set meta mark | 0x00002000\n }\n" \
 " chain nv_x_dnat {\n  ip saddr 10.97.0.0/24 udp dport 8080 jump NETAVARK-HOSTPORT-SETMARK\n  udp dport 8080 dnat ip to 10.97.0.2:90\n }\n}\n"
static const char NN_RULES_HPI_ON[] =
 "table inet netavark {\n chain FORWARD { type filter hook forward priority filter; policy drop;\n  ct state new accept\n  ct state established,related accept\n }\n" NN_HPI_COMMON;
static const char NN_RULES_HPI_OFF[] =
 "table inet netavark {\n chain FORWARD { type filter hook forward priority filter; policy drop;\n  ct state new accept\n  ct state established accept\n }\n" NN_HPI_COMMON;
static int nn_poll(int fd, short ev, int ms) { struct pollfd p = { fd, ev, 0 }; return poll(&p, 1, ms) > 0 && (p.revents & ev); }
static int nn_connect(const char *ip, int port) {
    int c = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(port) };
    inet_pton(AF_INET, ip, &a.sin_addr);
    struct timespec t0, t1; clock_gettime(CLOCK_MONOTONIC, &t0);
    connect(c, (struct sockaddr *)&a, sizeof a);
    /* the first SYN may be dropped while the bridge learns a MAC: allow 12 s (SYN retransmit at 1 s) */
    int err = -1; socklen_t el = sizeof err;
    if (nn_poll(c, POLLOUT, 12000)) getsockopt(c, SOL_SOCKET, SO_ERROR, &err, &el);
    clock_gettime(CLOCK_MONOTONIC, &t1);
    g_nn_ms = (t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000;
    if (err != 0) { close(c); return -1; }
    return c;
}
static int nn_udp_serve(void) {
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(90) };
    if (bind(u, (struct sockaddr *)&a, sizeof a)) return 10;
    char ch = 'r'; write(done_[1], &ch, 1);
    for (int i = 0; i < 2; i++) {            /* connected-socket query, then the unconnected one */
        char b[16]; struct sockaddr_in p; socklen_t pl = sizeof p;
        if (!nn_poll(u, POLLIN, 15000)) return 11;
        ssize_t n = recvfrom(u, b, sizeof b, 0, (struct sockaddr *)&p, &pl);
        if (n < 0) return 12;
        { char ip[32]; inet_ntop(AF_INET, &p.sin_addr, ip, sizeof ip); printf("DIAG udp_serve q%d from %s:%d len %u\n", i + 1, ip, ntohs(p.sin_port), (unsigned)pl); }
        if (sendto(u, "hi", 2, 0, (struct sockaddr *)&p, pl) != 2) return 13;
    }
    return 0;
}
/* Mode 8. A datagram in fragments goes to the published port and one comes back. Then the client closes its socket: its
 * port-unreachable about the next answer has to reach the server as an error from 10.97.0.1. */
#define NN_BIG 4000
static void nn_fill(unsigned char *b) { for (int i = 0; i < NN_BIG; i++) b[i] = (unsigned char)(i ^ i >> 8); }
static int nn_frag_serve(void) {
    static unsigned char want_b[NN_BIG], b[NN_BIG + 1];
    nn_fill(want_b);
    int u = socket(AF_INET, SOCK_DGRAM, 0), on = 1;
    setsockopt(u, IPPROTO_IP, IP_RECVERR, &on, sizeof on);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(90) }, p; socklen_t pl = sizeof p;
    if (bind(u, (struct sockaddr *)&a, sizeof a)) return 10;
    char r = 'r'; write(done_[1], &r, 1);
    if (!nn_poll(u, POLLIN, 15000)) return 11;
    if (recvfrom(u, b, sizeof b, 0, (struct sockaddr *)&p, &pl) != NN_BIG || memcmp(b, want_b, NN_BIG)) return 12;
    char ip[32]; inet_ntop(AF_INET, &p.sin_addr, ip, sizeof ip);
    if (strcmp(ip, "10.97.0.1")) return 13;
    if (connect(u, (struct sockaddr *)&p, pl)) return 14;
    struct timeval tv = { 2, 0 };
    setsockopt(u, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    int err = 0;
    for (int k = 0; k < 6 && !err; k++) {
        if (send(u, want_b, NN_BIG, 0) < 0) err = errno;
        else if (recv(u, b, sizeof b, 0) < 0 && errno != EAGAIN && errno != EWOULDBLOCK) err = errno;
    }
    printf("DETAIL error of the client about an answer: errno=%d\n", err); fflush(stdout);
    return err == ECONNREFUSED ? 0 : 15;
}
static int nn_frag_client(void) {
    static unsigned char want_b[NN_BIG], b[NN_BIG + 1];
    nn_fill(want_b);
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(8080) };
    inet_pton(AF_INET, "10.97.0.1", &to.sin_addr);
    if (connect(u, (struct sockaddr *)&to, sizeof to)) return 30;
    ssize_t n = -1;
    for (int k = 0; k < 4 && n < 0; k++) {
        if (send(u, want_b, NN_BIG, 0) != NN_BIG) return 32;
        if (nn_poll(u, POLLIN, 2000)) n = recv(u, b, sizeof b, 0);
    }
    close(u);
    if (n != NN_BIG || memcmp(b, want_b, NN_BIG)) return 33;
    char ch;
    rd_to(ctl[0], &ch); /* keep the namespace, which has to send the error, until the server is done */
    return 0;
}
static int nn_serve(const char *want_peer) {
    if (g_nn_mode == 8) return nn_frag_serve();
    if (g_nn_mode == 6 || g_nn_mode == 7) { char r = 'r'; write(done_[1], &r, 1); sleep(5); return 0; } /* no UDP listener: the target answers port-unreachable */
    if (g_nn_mode == 3) return nn_udp_serve();
    int l = socket(AF_INET, SOCK_STREAM, 0);
    int one = 1; setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(g_nn_mode == 4 ? 8001 : 80) };
    if (bind(l, (struct sockaddr *)&a, sizeof a) || listen(l, 4)) return 10;
    char ch = 'r'; write(done_[1], &ch, 1);     /* listening */
    int selfc = -1;
    if (g_nn_mode == 1 || g_nn_mode == 5) selfc = nn_connect("10.97.0.1", 8080);
    if (!nn_poll(l, POLLIN, 15000)) return 11;
    struct sockaddr_in p; socklen_t pl = sizeof p;
    int c = accept(l, (struct sockaddr *)&p, &pl);
    if (c < 0) return 12;
    char got[32]; inet_ntop(AF_INET, &p.sin_addr, got, sizeof got);
    if (g_nn_mode == 5) {
        /* established hairpin flow: the parent loads `ct state established drop`; our reply must not arrive */
        char e = 'e'; write(done_[1], &e, 1);
        if (rd_to(ctl[0], &e) != 1) return 14;
        write(c, "hi", 2);
        int got_data = nn_poll(selfc, POLLIN, 2500);
        close(c); if (selfc >= 0) close(selfc);
        return got_data ? 15 : 0;
    }
    write(c, "hi", 2);
    usleep(200000);
    if (selfc >= 0) close(selfc);
    return want_peer && strcmp(got, want_peer) ? 13 : 0;
}
static int nn_body(void) {
    g_ip = g_nn_role ? "10.97.0.3" : "10.97.0.2";
    int s = nl_sock();
    int idx = link_get(s, "eth0", NULL, NULL);
    if (!idx || addr_add(s, idx, g_ip, 24) || link_set_up(s, idx)) return 1;
    int lo = link_get(s, "lo", NULL, NULL); link_set_up(s, lo);
    if (route_default(s, idx, "10.97.0.1")) return 2;
    close(s);
    char ch = 'c'; write(done_[1], &ch, 1);
    if (rd_to(ctl[0], &ch) != 1) return 3;
    if (!g_nn_role) return nn_serve(g_nn_mode == 0 ? NULL : "10.97.0.1");
    if (g_nn_mode == 8) return nn_frag_client();
    if (g_nn_mode == 6 || g_nn_mode == 7) {
        /* hairpin UDP to the bridge address; the DNAT target has no listener, so its ICMP port-unreachable must come back un-NATed */
        int u = socket(AF_INET, SOCK_DGRAM, 0), on = 1;
        setsockopt(u, IPPROTO_IP, IP_RECVERR, &on, sizeof on);
        struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(8080) };
        inet_pton(AF_INET, "10.97.0.1", &to.sin_addr);
        if (connect(u, (struct sockaddr *)&to, sizeof to)) return 30;
        struct timeval tv = { 2, 0 };
        setsockopt(u, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
        int err = 0;
        for (int k = 0; k < 4 && !err; k++) {
            char b[16];
            send(u, "hi", 2, 0);
            if (recv(u, b, sizeof b, 0) < 0 && errno != EAGAIN && errno != EWOULDBLOCK) err = errno;
        }
        printf("DETAIL hairpin icmp errno=%d\n", err); fflush(stdout);
        return (err == ECONNREFUSED) == (g_nn_mode == 6) ? 0 : 31;
    }
    int c = nn_connect("10.97.0.1", 8080);
    if (c < 0) return 20;
    /* The parked SYN is replayed on the ARP reply; the ARP request must be kicked out at once (was a ~450 ms tick wait). */
    { char m2[96]; snprintf(m2, sizeof m2, "first connect through DNAT is fast (%d ms < 100)", g_nn_ms); CHECK(m2, g_nn_ms < 100); }
    char b[8] = { 0 };
    if (!nn_poll(c, POLLIN, 8000) || read(c, b, 2) != 2) return 21;
    return !strcmp(b, "hi") ? 0 : 22;
}
/* `brtest nichop_serve`, the guest half of udppeertest.py --nichop: a namespace behind br0 whose UDP echo is published on port 8080
 * of every NIC (8081 leads to a port nobody has), IPv4 and IPv6. It serves for three minutes and no case runs it. */
static const char NH_RULES[] =
 "table inet nichop {\n"
 " chain FORWARD { type filter hook forward priority filter; policy accept;\n }\n"
 " chain PREROUTING { type nat hook prerouting priority dstnat; policy accept;\n"
 "  meta nfproto ipv4 udp dport 8080 dnat ip to 10.97.0.2:90\n  meta nfproto ipv4 udp dport 8081 dnat ip to 10.97.0.2:91\n"
 "  meta nfproto ipv6 udp dport 8080 dnat ip6 to [fd97::2]:90\n  meta nfproto ipv6 udp dport 8081 dnat ip6 to [fd97::2]:91\n }\n"
 "}\n";
static int ip6_forward_set(int on);
static int nichop_body(void) {
    alarm(180);
    int s = nl_sock(), idx = link_get(s, "eth0", NULL, NULL);
    if (!idx || addr_add(s, idx, "10.97.0.2", 24) || link_set_up(s, idx) || addr6_add(s, idx, "fd97::2", 64)) return 1;
    if (route_default(s, idx, "10.97.0.1") || route6_default(s, idx, "fd97::1")) return 2;
    int u = socket(AF_INET6, SOCK_DGRAM, 0), off = 0;
    struct sockaddr_in6 a = { .sin6_family = AF_INET6, .sin6_port = htons(90) };
    setsockopt(u, IPPROTO_IPV6, IPV6_V6ONLY, &off, sizeof off);
    if (bind(u, (struct sockaddr *)&a, sizeof a)) return 3;
    char ch = 'r'; write(done_[1], &ch, 1);
    for (;;) {
        char b[256]; struct sockaddr_in6 p; socklen_t pl = sizeof p;
        ssize_t n = recvfrom(u, b, sizeof b, 0, (struct sockaddr *)&p, &pl);
        if (n >= 0) sendto(u, b, n, 0, (struct sockaddr *)&p, pl);
    }
}
static void nichop_serve(void) {
    int s = nl_sock();
    unsigned char brmac[6] = { 0x02, 0x00, 0x5e, 0x97, 0x00, 0x0a };
    int ok = br_new(s, "br0", brmac) == 0, bidx = link_get(s, "br0", NULL, NULL);
    ok = ok && bidx > 0 && addr_add(s, bidx, "10.97.0.1", 24) == 0 && link_set_up(s, bidx) == 0 && addr6_add(s, bidx, "fd97::1", 64) == 0
        && ip_forward_set(1) == 0 && ip6_forward_set(1) == 0;
    CHECK("nichop_serve: bridge", ok);
    FILE *fp = fopen("/tmp/nh.nft", "w");
    if (fp) { fputs(NH_RULES, fp); fclose(fp); }
    CHECK("nichop_serve: rules", system("nft -f /tmp/nh.nft") == 0);
    pid_t c = spawn_ns(nichop_body);
    int fc = c > 0 ? netns_fd_of(c) : -1;
    ok = fc >= 0 && veth_new_m(s, "vethN", "eth0", fc, bidx) == 0;
    if (fc >= 0) close(fc);
    int iv = link_get(s, "vethN", NULL, NULL);
    char ch = 'g';
    ok = ok && iv > 0 && link_set_up(s, iv) == 0 && write(ctl[1], &ch, 1) == 1 && rd_to(done_[0], &ch) == 1;
    CHECK("nichop_serve: server", ok);
    printf("nichop_serve: %s\n", nfail ? "FAILED" : "READY");
    fflush(stdout);
    if (c > 0) { if (nfail) kill(c, SIGKILL); wait_child(c); }
}
static void nn_case(const char *name, int mode) {
    char msg[120];
    int s = nl_sock();
    unsigned char brmac[6] = { 0x02, 0x00, 0x5e, 0x97, 0x00, 0x09 };
    int ok = br_new(s, "br0", brmac) == 0;
    int bidx = link_get(s, "br0", NULL, NULL);
    ok = ok && bidx > 0 && addr_add(s, bidx, "10.97.0.1", 24) == 0 && link_set_up(s, bidx) == 0 && ip_forward_set(1) == 0;
    snprintf(msg, sizeof msg, "%s: br0 10.97.0.1/24 up, ip_forward=1", name); CHECK(msg, ok);
    FILE *fp = fopen("/tmp/nn.nft", "w");
    if (fp) { fputs(mode == 6 || mode == 8 ? NN_RULES_HPI_ON : mode == 7 ? NN_RULES_HPI_OFF : mode == 3 ? NN_RULES_UDP : mode == 4 ? NN_RULES_RANGE : NN_RULES, fp); fclose(fp); }
    snprintf(msg, sizeof msg, "%s: nft -f loads the netavark-shaped ruleset", name);
    int nr = system("nft -f /tmp/nn.nft >/tmp/nn.err 2>&1");
    if (nr) { char eb[200] = ""; FILE *ef = fopen("/tmp/nn.err", "r"); if (ef) { size_t n = fread(eb, 1, 190, ef); eb[n] = 0; fclose(ef); }
        for (char *q = eb; *q; q++) if (*q == '\n') *q = ' ';
        printf("# nft rc=%d: %s\n", nr, eb); }
    CHECK(msg, nr == 0);
    g_nn_mode = mode; g_nn_role = 0;
    pid_t c = spawn_ns(nn_body);
    int cc[2] = { ctl[0], ctl[1] }, dd[2] = { done_[0], done_[1] };
    pid_t c2 = -1; int cc2[2] = { -1, -1 }, dd2[2] = { -1, -1 };
    char ch = 'g';
    /* the previous case's netns (and with it vethN) is torn down asynchronously: wait for the name to be free */
    for (int w = 0; w < 50 && link_get(s, "vethN", NULL, NULL) > 0; w++) usleep(100000);
    int fc = c > 0 ? netns_fd_of(c) : -1;
    ok = c > 0 && veth_new_m(s, "vethN", "eth0", fc, bidx) == 0;
    if (fc >= 0) close(fc);
    int iv = link_get(s, "vethN", NULL, NULL);
    ok = ok && iv > 0 && link_set_up(s, iv) == 0;
    snprintf(msg, sizeof msg, "%s: server netns + veth", name); CHECK(msg, ok);
    if (ok) {
        write(cc[1], &ch, 1);
        ok = rd_to(dd[0], &ch) == 1;
        snprintf(msg, sizeof msg, "%s: server eth0 configured", name); CHECK(msg, ok);
        if (ok) write(cc[1], &ch, 1);
        ok = ok && rd_to(dd[0], &ch) == 1; /* listening */
    }
    if (ok && (mode == 2 || mode >= 6)) {
        g_nn_role = 1;
        c2 = spawn_ns(nn_body);
        cc2[0] = ctl[0]; cc2[1] = ctl[1]; dd2[0] = done_[0]; dd2[1] = done_[1];
        int f2 = c2 > 0 ? netns_fd_of(c2) : -1;
        int ok2 = c2 > 0 && veth_new_m(s, "vethM", "eth0", f2, bidx) == 0;
        if (f2 >= 0) close(f2);
        int i2 = link_get(s, "vethM", NULL, NULL);
        ok2 = ok2 && i2 > 0 && link_set_up(s, i2) == 0;
        if (ok2) { write(cc2[1], &ch, 1); ok2 = rd_to(dd2[0], &ch) == 1; }
        if (ok2) write(cc2[1], &ch, 1);
        snprintf(msg, sizeof msg, "%s: client netns up", name); CHECK(msg, ok2);
    }
    if (ok && mode == 0) {
        int h = nn_connect("127.0.0.1", 8080);
        char b[8] = { 0 };
        int got = h >= 0 && nn_poll(h, POLLIN, 8000) && read(h, b, 2) == 2 && !strcmp(b, "hi");
        snprintf(msg, sizeof msg, "%s: host connect 127.0.0.1:8080 reaches the container listener", name); CHECK(msg, got);
        struct sockaddr_in pa; socklen_t pl = sizeof pa; char ip[32] = "";
        if (h >= 0 && !getpeername(h, (struct sockaddr *)&pa, &pl)) inet_ntop(AF_INET, &pa.sin_addr, ip, sizeof ip);
        snprintf(msg, sizeof msg, "%s: getpeername keeps 127.0.0.1:8080 (got %s:%d)", name, ip, ntohs(pa.sin_port));
        CHECK(msg, !strcmp(ip, "127.0.0.1") && ntohs(pa.sin_port) == 8080);
        if (h >= 0) close(h);
    }
    if (ok && mode == 4) {
        int h = nn_connect("127.0.0.1", 8001);
        char b[8] = { 0 };
        int got = h >= 0 && nn_poll(h, POLLIN, 8000) && read(h, b, 2) == 2 && !strcmp(b, "hi");
        snprintf(msg, sizeof msg, "%s: host connect 127.0.0.1:8001 (inside 8000-8002) reaches the container listener", name); CHECK(msg, got);
        if (h >= 0) close(h);
    }
    if (ok && mode == 3) {
        char b[8] = { 0 };
        int u = socket(AF_INET, SOCK_DGRAM, 0);
        struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(9090) };
        inet_pton(AF_INET, "127.0.0.1", &a.sin_addr);
        int got = connect(u, (struct sockaddr *)&a, sizeof a) == 0 && send(u, "q1", 2, 0) == 2 && nn_poll(u, POLLIN, 8000)
            && recv(u, b, 2, 0) == 2 && !strcmp(b, "hi");
        snprintf(msg, sizeof msg, "%s: connected UDP 127.0.0.1:9090 is answered by the container", name); CHECK(msg, got);
        close(u);
        u = socket(AF_INET, SOCK_DGRAM, 0);
        struct sockaddr_in from; socklen_t fl = sizeof from; memset(b, 0, sizeof b);
        got = sendto(u, "q2", 2, 0, (struct sockaddr *)&a, sizeof a) == 2 && nn_poll(u, POLLIN, 8000)
            && recvfrom(u, b, 2, 0, (struct sockaddr *)&from, &fl) == 2 && !strcmp(b, "hi");
        if (!got) {
            struct sockaddr_in lb; socklen_t ll = sizeof lb; memset(&lb, 0, sizeof lb); getsockname(u, (struct sockaddr *)&lb, &ll);
            char b2[8]; ssize_t r2 = recvfrom(u, b2, sizeof b2, MSG_DONTWAIT, NULL, NULL);
            printf("DIAG udp_local q2 lost: local port %d, late nonblocking recv=%zd errno=%d\n", ntohs(lb.sin_port), r2, errno);
            nat_dump();
            { FILE *df = fopen("/proc/net/dev", "r"); char dl[256]; while (df && fgets(dl, sizeof dl, df)) printf("DIAG dev %s", dl); if (df) fclose(df); }
            { FILE *df = fopen("/proc/net/snmp", "r"); char dl[512]; while (df && fgets(dl, sizeof dl, df)) if (!strncmp(dl, "Udp", 3) || !strncmp(dl, "Ip:", 3)) printf("DIAG snmp %s", dl); if (df) fclose(df); }
            FILE *uf = fopen("/proc/net/udp", "r"); char ul[256];
            while (uf && fgets(ul, sizeof ul, uf)) printf("DIAG udp %s", ul);
            if (uf) fclose(uf);
        }
        snprintf(msg, sizeof msg, "%s: unconnected sendto 127.0.0.1:9090 is answered", name); CHECK(msg, got);
        char ip[32] = ""; inet_ntop(AF_INET, &from.sin_addr, ip, sizeof ip);
        snprintf(msg, sizeof msg, "%s: recvfrom reports 127.0.0.1:9090 (got %s:%d)", name, ip, ntohs(from.sin_port));
        CHECK(msg, !strcmp(ip, "127.0.0.1") && ntohs(from.sin_port) == 9090);
        close(u);
    }
    if (ok && mode == 5) {
        ok = rd_to(dd[0], &ch) == 1;
        snprintf(msg, sizeof msg, "%s: hairpin flow established through DNAT", name); CHECK(msg, ok);
        FILE *nf = fopen("/tmp/fn.nft", "w");
        if (nf) { fputs("table inet midflow {\n chain FORWARD { type filter hook forward priority filter; policy accept;\n  ct state established drop\n }\n}\n", nf); fclose(nf); }
        snprintf(msg, sizeof msg, "%s: nft -f adds `ct state established drop` mid-flow", name);
        CHECK(msg, system("nft -f /tmp/fn.nft >/tmp/fn.err 2>&1") == 0);
        usleep(200000);
        write(cc[1], &ch, 1);
    }
    if (c > 0) {
        if (!ok) kill(c, SIGKILL);
        int r = wait_child(c);
        if (mode == 5) { snprintf(msg, sizeof msg, "%s: established hairpin flow is dropped by a rule added mid-flow (exit %d)", name, r); CHECK(msg, r == 0); }
        else {
        snprintf(msg, sizeof msg, "%s: server saw the connection%s (exit %d)", name, mode ? " from 10.97.0.1" : "", r); CHECK(msg, r == 0); }
    }
    if (c2 > 0) {
        if (mode == 8) write(cc2[1], &ch, 1);
        int r = wait_child(c2);
        snprintf(msg, sizeof msg, "%s: client got the reply through the published port (exit %d)", name, r); CHECK(msg, r == 0);
    }
    system("nft delete table inet netavark");
    if (mode == 5) {
        system("nft delete table inet midflow");
        /* The dropped established flow leaves the server's sockets retransmitting FINs that nothing ACKs (the flow's
         * conntrack entry is gone). Once the bridge is deleted the daemon must still free the dead stack ~2 s after its last
         * TCP progress: queued retransmits are not progress (servers/net/src/vif.rs finish_dying). Before that fix
         * every retransmit restarted the grace and vethN outlived the server by ~12.8 s (x86_64 KVM, 3 runs); with it ~1.1-2 s.
         * (Linux differs: the orphaned socket holds its netns ~104 s, so a Linux port of this check needs no bound.) */
        link_del(s, bidx);
        int ms = 0;
        for (; ms < 35000 && link_get(s, "vethN", NULL, NULL) > 0; ms += 100) usleep(100000);
        snprintf(msg, sizeof msg, "%s: vethN is freed within 4 s of the bridge going away (%d ms)", name, ms);
        CHECK(msg, ms < 4000);
        int vi = link_get(s, "vethN", NULL, NULL);
        if (vi > 0) link_del(s, vi);
        close(s); return;
    }
    link_del(s, bidx); close(s);
}
static void nftnat_hairpin_icmp_on(void) { nn_case("nftnat_hairpin_icmp_related", 6); }
static void nftnat_hairpin_icmp_off(void) { nn_case("nftnat_hairpin_icmp_dropped", 7); }
static void nftnat_fragments(void) { nn_case("nftnat_fragments", 8); }
static void nftnat_hairpin_midflow(void) { nn_case("nftnat_hairpin_midflow", 5); }
static void nftnat_local(void) { nn_case("nftnat_local_redirect", 0); }
static void nftnat_hairpin(void) { nn_case("nftnat_hairpin", 1); }
static void nftnat_cross(void) { nn_case("nftnat_cross_netns", 2); }
static void nftnat_udp(void) { nn_case("nftnat_udp_local", 3); }
static void nftnat_range(void) { nn_case("nftnat_port_range", 4); }

/* nftnat_xbridge: a container on br1 connects to the host's br1 address :8080, which DNATs to a container
 * on br0 (cross-bridge, source kept). Both neighbour caches are cold: the first SYN must be parked behind
 * the ARP request and replayed, not dropped (was a ~1 s retransmit). */
static int g_xb_role; /* 0 server container on br0, 1 client container on br1 */
static int xb_body(void) {
    const char *ip = g_xb_role ? "10.98.0.2" : "10.97.0.2", *gw = g_xb_role ? "10.98.0.1" : "10.97.0.1";
    int s = nl_sock();
    int idx = link_get(s, "eth0", NULL, NULL);
    if (!idx || addr_add(s, idx, ip, 24) || link_set_up(s, idx)) return 1;
    int lo = link_get(s, "lo", NULL, NULL); link_set_up(s, lo);
    if (route_default(s, idx, gw)) return 2;
    close(s);
    char ch = 'c'; write(done_[1], &ch, 1);
    if (rd_to(ctl[0], &ch) != 1) return 3;
    g_nn_mode = 0;
    if (!g_xb_role) return nn_serve(NULL);
    int c = nn_connect("10.98.0.1", 8080);
    if (c < 0) return 20;
    { char m2[96]; snprintf(m2, sizeof m2, "cross-bridge DNAT first connect with a cold neighbour cache (%d ms < 100)", g_nn_ms); CHECK(m2, g_nn_ms < 100); }
    char b[8] = { 0 };
    if (!nn_poll(c, POLLIN, 8000) || read(c, b, 2) != 2) return 21;
    return !strcmp(b, "hi") ? 0 : 22;
}
static void nftnat_xbridge(void) {
    const char *name = "nftnat_xbridge";
    char msg[120], ch = 'g';
    int fs_base = fwd_state_sum(NULL, 0);
    int s = nl_sock();
    unsigned char m0[6] = { 0x02, 0x00, 0x5e, 0x97, 0x00, 0x01 }, m1[6] = { 0x02, 0x00, 0x5e, 0x98, 0x00, 0x01 };
    int ok = br_new(s, "br0", m0) == 0 && br_new(s, "br1", m1) == 0;
    int b0 = link_get(s, "br0", NULL, NULL), b1 = link_get(s, "br1", NULL, NULL);
    ok = ok && b0 > 0 && b1 > 0 && addr_add(s, b0, "10.97.0.1", 24) == 0 && link_set_up(s, b0) == 0
        && addr_add(s, b1, "10.98.0.1", 24) == 0 && link_set_up(s, b1) == 0 && ip_forward_set(1) == 0;
    snprintf(msg, sizeof msg, "%s: br0 10.97.0.1/24, br1 10.98.0.1/24 up, ip_forward=1", name); CHECK(msg, ok);
    FILE *fp = fopen("/tmp/nn.nft", "w");
    if (fp) { fputs(NN_RULES, fp); fclose(fp); }
    snprintf(msg, sizeof msg, "%s: nft -f loads the netavark-shaped ruleset", name);
    CHECK(msg, system("nft -f /tmp/nn.nft >/tmp/nn.err 2>&1") == 0);
    g_xb_role = 0;
    pid_t sv = spawn_ns(xb_body);
    int fc = netns_fd_of(sv);
    int vs = veth_new_m(s, "vethS", "eth0", fc, b0) == 0 && link_set_up(s, link_get(s, "vethS", NULL, NULL)) == 0;
    close(fc);
    write(ctl[1], &ch, 1);
    snprintf(msg, sizeof msg, "%s: server container on br0 listens on 80", name); CHECK(msg, sv > 0 && vs && rd_to(done_[0], &ch) == 1 && (write(ctl[1], &ch, 1), rd_to(done_[0], &ch) == 1));
    g_xb_role = 1;
    pid_t cl = spawn_ns(xb_body);
    fc = netns_fd_of(cl);
    int vc = veth_new_m(s, "vethC", "eth0", fc, b1) == 0 && link_set_up(s, link_get(s, "vethC", NULL, NULL)) == 0;
    close(fc);
    write(ctl[1], &ch, 1);
    snprintf(msg, sizeof msg, "%s: client container on br1 configured", name); CHECK(msg, cl > 0 && vc && rd_to(done_[0], &ch) == 1);
    write(ctl[1], &ch, 1);
    int rc = wait_child(cl);
    snprintf(msg, sizeof msg, "%s: br1 client reaches the br0 container through the DNAT (exit %d)", name, rc); CHECK(msg, rc == 0);
    kill(sv, SIGKILL); wait_child(sv);
    system("nft delete table inet netavark");
    ip_forward_set(0);
    link_del(s, link_get(s, "vethS", NULL, NULL)); link_del(s, link_get(s, "vethC", NULL, NULL));
    link_del(s, b0); link_del(s, b1);
    FWD_STATE_CHECK(name, fs_base);
    close(s);
}

/* nftnat_in_ns: the rules are the container's own. Prerouting there moves port 8080 to its port 80, output moves
 * 10.97.0.1:9090 to the host's port 9091. */
static int inns_body(void) {
    int s = nl_sock(), idx = link_get(s, "eth0", NULL, NULL);
    if (!idx || addr_add(s, idx, "10.97.0.2", 24) || link_set_up(s, idx)) return 1;
    link_set_up(s, link_get(s, "lo", NULL, NULL));
    close(s);
    FILE *nf = fopen("/tmp/in.nft", "w");
    if (!nf) return 2;
    fputs("table ip inns {\n chain pre { type nat hook prerouting priority dstnat; policy accept;\n  tcp dport 8080 dnat to 10.97.0.2:80\n }\n"
          " chain out { type nat hook output priority -100; policy accept;\n  ip daddr 10.97.0.1 tcp dport 9090 dnat to 10.97.0.1:9091\n }\n}\n", nf);
    fclose(nf);
    if (system("nft -f /tmp/in.nft >/tmp/in.err 2>&1") != 0) return 3;
    int c = nn_connect("10.97.0.1", 9090);
    if (c < 0) return 4;
    close(c);
    g_nn_mode = 0;
    return nn_serve("10.97.0.1");
}
static void nftnat_in_ns(void) {
    char ch = 'g', b[8] = { 0 };
    int s = nl_sock();
    unsigned char m0[6] = { 0x02, 0x00, 0x5e, 0x97, 0x00, 0x01 };
    int ok = br_new(s, "br0", m0) == 0, b0 = link_get(s, "br0", NULL, NULL);
    ok = ok && b0 > 0 && addr_add(s, b0, "10.97.0.1", 24) == 0 && link_set_up(s, b0) == 0;
    CHECK("nftnat_in_ns: br0 10.97.0.1/24 is up", ok);
    int l = socket(AF_INET, SOCK_STREAM, 0), one = 1;
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(9091) };
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    ok = bind(l, (struct sockaddr *)&a, sizeof a) == 0 && listen(l, 4) == 0;
    pid_t sv = spawn_ns(inns_body);
    int fc = netns_fd_of(sv);
    ok = ok && veth_new_m(s, "vethS", "eth0", fc, b0) == 0 && link_set_up(s, link_get(s, "vethS", NULL, NULL)) == 0;
    close(fc);
    write(ctl[1], &ch, 1);
    CHECK("nftnat_in_ns: output there translates, and its server is up", ok && rd_to(done_[0], &ch) == 1);
    int c = nn_connect("10.97.0.2", 8080);
    CHECK("nftnat_in_ns: prerouting there translates, and the answers back", c >= 0 && nn_poll(c, POLLIN, 8000) && read(c, b, 2) == 2 && !strcmp(b, "hi"));
    if (c >= 0) close(c);
    int rc = wait_child(sv);
    char msg[96]; snprintf(msg, sizeof msg, "nftnat_in_ns: the server saw the client's own address (exit %d)", rc); CHECK(msg, rc == 0);
    close(l);
    link_del(s, link_get(s, "vethS", NULL, NULL)); link_del(s, b0);
    close(s);
}

static const char FN_RULES_FMT_A[] =
 "table inet netavark {\n chain FORWARD { type filter hook forward priority filter; policy accept;\n  ct state invalid drop\n  oifname \"br0\" drop\n }\n"
 " chain POSTROUTING { type nat hook postrouting priority srcnat; policy accept;\n  ip saddr 10.98.0.0/24 masquerade\n }\n}\n";
static const char FN_RULES_FMT_B[] =
 "table inet netavark {\n chain FORWARD { type filter hook forward priority filter; policy accept;\n  ct state invalid drop\n  ip saddr 10.97.0.0/24 accept\n }\n"
 " chain POSTROUTING { type nat hook postrouting priority srcnat; policy accept;\n  ip saddr 10.97.0.0/24 masquerade\n }\n}\n";
/* --internal: ip_forward=1 (a later network clobbered forwarding=0) but no masquerade intent for the subnet */
/* ip_forward=1, nftables loaded but no nat/postrouting chain at all: nothing masquerades, so the packet is routed with its own source (no reply comes back: the NIC peer has no route to the container) */
static const char FN_RULES_NONAT[] =
 "table inet netavark {\n chain FORWARD { type filter hook forward priority filter; policy accept;\n  ct state invalid drop\n }\n}\n";
static void nftnat_nonat_route(void) { g_fwd_nft = FN_RULES_NONAT; g_fwd_expect_ovr = 0; g_fwd_nonat = 1; fwd_case("nftnat_nonat_route", 0, 1); g_fwd_nft = NULL; g_fwd_expect_ovr = -1; g_fwd_nonat = 0; }
/* a nat/postrouting chain exists but its masquerade rule does not match this subnet: Linux forwards the packet unchanged (FORWARD accepts) */
static const char FN_RULES_POSTNOMASQ[] =
 "table inet netavark {\n chain FORWARD { type filter hook forward priority filter; policy accept;\n  ct state invalid drop\n }\n"
 " chain POSTROUTING { type nat hook postrouting priority srcnat; policy accept;\n  ip saddr 10.250.0.0/24 masquerade\n }\n}\n";
static void nftnat_nonat_ident(void) { g_fwd_nft = FN_RULES_NONAT; g_fwd_expect_ovr = 0; g_fwd_nonat = 1; g_fwd_ident = 1; fwd_case("nftnat_nonat_ident", 0, 1); g_fwd_nft = NULL; g_fwd_expect_ovr = -1; g_fwd_nonat = 0; g_fwd_ident = 0; }
static void nftnat_postnomasq(void) { g_fwd_nft = FN_RULES_POSTNOMASQ; g_fwd_expect_ovr = 0; g_fwd_nonat = 1; fwd_case("nftnat_postnomasq", 0, 1); g_fwd_nft = NULL; g_fwd_expect_ovr = -1; g_fwd_nonat = 0; }
static void nftnat_internal(void) { g_fwd_nft = FN_RULES_FMT_A; g_fwd_expect_ovr = 0; fwd_case("nftnat_internal", 0, 1); g_fwd_nft = NULL; g_fwd_expect_ovr = -1; }
static void nftnat_masq_ok(void) { g_fwd_nft = FN_RULES_FMT_B; fwd_case("nftnat_masq_ok", 0, 1); g_fwd_nft = NULL; }
static void fwd_udp(void) { fwd_case("fwd_udp", 0, 1); }
static void fwd_ping(void) { fwd_case("fwd_ping", 1, 1); }
static void fwd_burst_ping(void) {
    g_fwd_burst = 1; g_fwd_msg = "bursts of echo requests are answered through NAT, in order";
    fwd_case("fwd_burst", 1, 1);
    g_fwd_burst = 0; g_fwd_msg = NULL;
    /* 64 is the most the kernel takes in one go; how close a run gets depends on the host. */
    printf("fwd_burst: longest run of forwarded frames in one receive: %ld\n", stat_get("rx_run"));
}
static void fwd_off(void) { fwd_case("fwd_off", 0, 0); }
static void fwd_icmperr(void) { fwd_case("fwd_icmperr", 3, 1); }
static void fwd_tcp(void) { fwd_case("fwd_tcp", 2, 1); }
static void fwd_port_reserved(void) { fwd_case("fwd_port_reserved", 4, 1); }
static void fwd_mac_forge(void) { fwd_case("fwd_mac_forge", 8, 1); }
static void fwd_mac_steal(void) { fwd_case("fwd_mac_steal", 9, 1); }
static void fwd_hostlisten(void) { fwd_case("fwd_hostlisten", 6, 1); }
static void fwd_hostlisten_early(void) { g_early_listen = 1; fwd_case("fwd_hostlisten_early", 6, 1); g_early_listen = 0; }
static void nftfwd_midflow(void) { g_fwd_expect_ovr = 0; fwd_case("nftfwd_midflow_established", 10, 1); g_fwd_expect_ovr = -1; }
static void nftfwd_reopened(void) { g_fwd_expect_ovr = 0; fwd_case("nftfwd_reopened", 7, 1); g_fwd_expect_ovr = -1; }
static void fwd_reap(void) { fwd_case("fwd_reap", 5, 1); }
/* ICMP errors of a tracked flow are `ct state related`: with a default-drop FORWARD policy they pass only when a rule accepts them. */
static const char FR_RULES_OFF[] =
 "table inet netavark {\n chain FORWARD { type filter hook forward priority filter; policy drop;\n  ct state new accept\n  ct state established accept\n }\n\n"
 " chain POSTROUTING { type nat hook postrouting priority srcnat; policy accept;\n  ip saddr 10.97.0.0/24 masquerade\n }\n}\n";
static const char FR_RULES_ON[] =
 "table inet netavark {\n chain FORWARD { type filter hook forward priority filter; policy drop;\n  ct state new accept\n  ct state established,related accept\n }\n\n"
 " chain POSTROUTING { type nat hook postrouting priority srcnat; policy accept;\n  ip saddr 10.97.0.0/24 masquerade\n }\n}\n";
static void nftfwd_related_off(void) {
    g_fwd_nft = FR_RULES_OFF; g_fwd_expect_ovr = 0;
    g_fwd_msg = "ICMP time-exceeded (ct state related) is dropped by the default-drop policy";
    fwd_case("nftfwd_related_drop", 3, 1);
    g_fwd_nft = NULL; g_fwd_expect_ovr = -1; g_fwd_msg = NULL;
}
static void nftfwd_related_on(void) {
    g_fwd_nft = FR_RULES_ON;
    g_fwd_msg = "ICMP time-exceeded is delivered by `ct state related accept` under a default-drop policy (EHOSTUNREACH)";
    fwd_case("nftfwd_related_accept", 3, 1);
    g_fwd_nft = NULL; g_fwd_msg = NULL;
}

/* ---- IPv6 established flows traverse FORWARD (NAT66 through the NIC) -------------------------------------- */
static char g_gw6[64];
static int gw6_find(void) {
    /* QEMU slirp: the router is <SLAAC prefix>::2 (the default route's next hop is a link-local address) */
    FILE *f = fopen("/proc/net/if_inet6", "r");
    if (!f) return -1;
    char l[256]; int r = -1;
    while (fgets(l, sizeof l, f)) {
        char a[40], ifn[24]; unsigned ix, pl, sc, fl;
        if (sscanf(l, "%32s %x %x %x %x %23s", a, &ix, &pl, &sc, &fl, ifn) != 6) continue;
        if (sc != 0 || strncmp(ifn, "eth", 3)) continue;
        unsigned g[4];
        for (int i = 0; i < 4; i++) { char q[5]; memcpy(q, a + i * 4, 4); q[4] = 0; sscanf(q, "%x", &g[i]); }
        snprintf(g_gw6, sizeof g_gw6, "%x:%x:%x:%x::2", g[0], g[1], g[2], g[3]);
        r = 0; break;
    }
    fclose(f);
    return r;
}
static int ping6_sock(int ic, const char *dst, unsigned short seq) {
    struct sockaddr_in6 to; memset(&to, 0, sizeof to); to.sin6_family = AF_INET6;
    inet_pton(AF_INET6, dst, &to.sin6_addr);
    unsigned char pk[8] = { 128, 0, 0, 0, 0x12, 0x34, (unsigned char)(seq >> 8), (unsigned char)seq };
    if (sendto(ic, pk, 8, 0, (struct sockaddr *)&to, sizeof to) != 8) return 2;
    unsigned char rb[64];
    ssize_t n = recv(ic, rb, sizeof rb, 0);
    if (n >= 8 && rb[0] != 129) return 1000 + rb[0] * 10 + rb[1];  /* an ICMPv6 error instead of the reply (type*10+code) */
    return n >= 8 ? 0 : 3;
}
static int fwd6_body(void) {
    g_ip6 = "fd00:97::2";
    int e = v6_conf_eth0(); if (e) return e;
    int cs = nl_sock();
    int idx = link_get(cs, "eth0", NULL, NULL);
    if (route6_default(cs, idx, "fd00:97::1")) return 3;
    close(cs);
    sleep(2);                                        /* 1 s IPv6 DAD: a tentative source address sends nothing */
    char ch = 'r'; write(done_[1], &ch, 1);
    if (rd_to(ctl[0], &ch) != 1) return 4;
    int ic = socket(AF_INET6, SOCK_DGRAM, IPPROTO_ICMPV6);
    if (ic < 0) return 5;
    struct timeval tv = { 4, 0 };
    setsockopt(ic, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    int pr = 3;
    printf("DIAG child ping bridge fd00:97::1 -> %d\n", ping6_sock(ic, "fd00:97::1", 9)); fflush(stdout);
    for (int k = 0; k < 3 && pr; k++) pr = ping6_sock(ic, g_gw6, 1 + k); /* NEW then reply (the first may be lost to ND): the flow is now established */
    if (pr) {
        printf("DIAG v6 ping to %s: rc %d errno %d\n", g_gw6, pr, errno); fflush(stdout);
        system("cat /proc/net/if_inet6 /proc/net/ipv6_route 2>&1 | head -12; grep -E '^(fwd_stats|fwd_ct6|fwd_nd)' /proc/net/nic");
        return 6;
    }
    write(done_[1], &ch, 1);
    if (rd_to(ctl[0], &ch) != 1) return 7;
    return ping6_sock(ic, g_gw6, 2) ? 0 : 8;         /* must NOT be answered once `ct state established drop` is loaded */
}
static int ip6_forward_set(int on) {
    int fd = open("/proc/sys/net/ipv6/conf/all/forwarding", O_WRONLY);
    if (fd < 0) return -1;
    int r = write(fd, on ? "1\n" : "0\n", 2);
    close(fd);
    return r == 2 ? 0 : -1;
}
static void nftfwd6_midflow(void) {
    const char *name = "nftfwd6_midflow_established";
    char msg[140];
    snprintf(msg, sizeof msg, "%s: the NIC has a global v6 address (slirp router ::2)", name);
    int have = gw6_find() == 0;
    CHECK(msg, have);
    if (!have) return;
    { int hp = ping6_once(g_gw6, 0); printf("DIAG host ping %s -> %d\n", g_gw6, hp); fflush(stdout); }
    int s = nl_sock();
    unsigned char brmac[6] = { 0x02, 0x00, 0x5e, 0x97, 0x00, 0x06 };
    int ok = br_new(s, "br0", brmac) == 0;
    int bidx = link_get(s, "br0", NULL, NULL);
    ok = ok && bidx > 0 && addr6_add(s, bidx, "fd00:97::1", 64) == 0 && link_set_up(s, bidx) == 0 && ip_forward_set(1) == 0 && ip6_forward_set(1) == 0;
    snprintf(msg, sizeof msg, "%s: br0 fd00:97::1/64 up, ipv6 forwarding=1", name); CHECK(msg, ok);
    pid_t c = spawn_ns(fwd6_body);
    int cc[2] = { ctl[0], ctl[1] }, dd[2] = { done_[0], done_[1] };
    int fc = c > 0 ? netns_fd_of(c) : -1;
    ok = c > 0 && veth_new_m(s, "vethS", "eth0", fc, bidx) == 0;
    if (fc >= 0) close(fc);
    int iv = link_get(s, "vethS", NULL, NULL);
    ok = ok && iv > 0 && link_set_up(s, iv) == 0;
    snprintf(msg, sizeof msg, "%s: netns + veth", name); CHECK(msg, ok);
    char ch = 'g';
    if (ok) {
        write(cc[1], &ch, 1);
        ok = rd_to(dd[0], &ch) == 1;
        snprintf(msg, sizeof msg, "%s: netns configured", name); CHECK(msg, ok);
        if (ok) write(cc[1], &ch, 1);
        ok = ok && rd_to(dd[0], &ch) == 1;
        snprintf(msg, sizeof msg, "%s: ICMPv6 echo to %s answered through NAT66 (flow established)", name, g_gw6); CHECK(msg, ok);
        if (ok) {
            FILE *nf = fopen("/tmp/fn.nft", "w");
            if (nf) { fputs("table inet midflow {\n chain FORWARD { type filter hook forward priority filter; policy accept;\n  ct state established drop\n }\n}\n", nf); fclose(nf); }
            snprintf(msg, sizeof msg, "%s: nft -f adds `ct state established drop` mid-flow", name);
            CHECK(msg, system("nft -f /tmp/fn.nft >/tmp/fn.err 2>&1") == 0);
            usleep(200000);
            write(cc[1], &ch, 1);
        }
    }
    int rc = c > 0 ? wait_child(c) : -1;
    snprintf(msg, sizeof msg, "%s: established v6 flow is dropped by a rule added mid-flow (exit %d)", name, rc); CHECK(msg, rc == 0);
    system("nft delete table inet midflow");
    ip6_forward_set(0); ip_forward_set(0);
    if (iv > 0) link_del(s, iv);
    link_del(s, bidx);
    close(s);
}

/* ---- v6 forwarding without a matching masquerade rule: routed unchanged, like Linux ---------------------------- */
static int fwd6_nonat_body(void) {
    g_ip6 = "fd00:97::2";
    int e = v6_conf_eth0(); if (e) return e;
    int cs = nl_sock();
    int idx = link_get(cs, "eth0", NULL, NULL);
    if (route6_default(cs, idx, "fd00:97::1")) return 3;
    close(cs);
    sleep(2);
    char ch = 'r'; write(done_[1], &ch, 1);
    if (rd_to(ctl[0], &ch) != 1) return 4;
    int ic = socket(AF_INET6, SOCK_DGRAM, IPPROTO_ICMPV6);
    if (ic < 0) return 5;
    struct timeval tv = { 1, 0 };
    setsockopt(ic, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    for (int k = 0; k < 3; k++) ping6_sock(ic, g_gw6, 1 + k);   /* the reply cannot return (the peer has no route to fd00:97::/64); only the forward is checked */
    write(done_[1], &ch, 1);
    if (rd_to(ctl[0], &ch) != 1) return 6;                   /* keep the netns (and its tracked flow) until the parent has looked */
    return 0;
}
static void nft6_nonat_case(const char *name, const char *rules) {
    char msg[200];
    int have = gw6_find() == 0;
    snprintf(msg, sizeof msg, "%s: the NIC has a global v6 address (slirp router ::2)", name); CHECK(msg, have);
    if (!have) return;
    { int hp = ping6_once(g_gw6, 0); printf("DIAG host ping %s -> %d\n", g_gw6, hp); fflush(stdout); }
    long nonat0 = stat_get("route_nonat"), nat0 = stat_get("v6_nat");
    FILE *nf = fopen("/tmp/fn.nft", "w");
    if (nf) { fputs(rules, nf); fclose(nf); }
    snprintf(msg, sizeof msg, "%s: nft -f loads the ruleset", name);
    CHECK(msg, system("nft -f /tmp/fn.nft >/tmp/fn.err 2>&1") == 0);
    int s = nl_sock();
    unsigned char brmac[6] = { 0x02, 0x00, 0x5e, 0x97, 0x00, 0x06 };
    int ok = br_new(s, "br0", brmac) == 0;
    int bidx = link_get(s, "br0", NULL, NULL);
    ok = ok && bidx > 0 && addr6_add(s, bidx, "fd00:97::1", 64) == 0 && link_set_up(s, bidx) == 0 && ip_forward_set(1) == 0 && ip6_forward_set(1) == 0;
    snprintf(msg, sizeof msg, "%s: br0 fd00:97::1/64 up, ipv6 forwarding=1", name); CHECK(msg, ok);
    pid_t c = spawn_ns(fwd6_nonat_body);
    int cc[2] = { ctl[0], ctl[1] }, dd[2] = { done_[0], done_[1] };
    int fc = c > 0 ? netns_fd_of(c) : -1;
    ok = c > 0 && veth_new_m(s, "vethS", "eth0", fc, bidx) == 0;
    if (fc >= 0) close(fc);
    int iv = link_get(s, "vethS", NULL, NULL);
    ok = ok && iv > 0 && link_set_up(s, iv) == 0;
    snprintf(msg, sizeof msg, "%s: netns + veth", name); CHECK(msg, ok);
    char ch = 'g';
    if (ok) {
        write(cc[1], &ch, 1);
        ok = rd_to(dd[0], &ch) == 1;
        snprintf(msg, sizeof msg, "%s: netns configured", name); CHECK(msg, ok);
        if (ok) write(cc[1], &ch, 1);
        ok = ok && rd_to(dd[0], &ch) == 1;
    }
    int ident = 0, nated = 0;
    if (ok) {
        FILE *tf = fopen("/proc/net/nic", "r");
        char l[1024];
        while (tf && fgets(l, sizeof l, tf)) {
            char cip[64], rip[64], nip[64]; int pr, nt, cp, rp;
            if (sscanf(l, "fwd_ct6: proto %d nat %d cip %63s cport %d rip %63s rport %d nicip %63s", &pr, &nt, cip, &cp, rip, &rp, nip) != 7) continue;
            if (!strcmp(cip, nip)) ident++; else nated++;
        }
        if (tf) fclose(tf);
        write(cc[1], &ch, 1);
    }
    int rc = c > 0 ? wait_child(c) : -1;
    snprintf(msg, sizeof msg, "%s: child ran (exit %d)", name, rc); CHECK(msg, rc == 0);
    snprintf(msg, sizeof msg, "%s: the flow is tracked by an identity conntrack entry (%d identity, %d NATed)", name, ident, nated);
    CHECK(msg, ident >= 1 && nated == 0);
    long nonat1 = stat_get("route_nonat"), nat1 = stat_get("v6_nat");
    snprintf(msg, sizeof msg, "%s: v6 packets routed to the NIC with the container source kept (route_nonat %ld -> %ld)", name, nonat0, nonat1);
    CHECK(msg, nonat1 > nonat0);
    snprintf(msg, sizeof msg, "%s: no NAT66 mapping was made (v6_nat %ld -> %ld)", name, nat0, nat1);
    CHECK(msg, nat1 == nat0);
    system("nft delete table inet netavark");
    ip6_forward_set(0); ip_forward_set(0);
    if (iv > 0) link_del(s, iv);
    link_del(s, bidx);
    close(s);
}
static const char FN6_RULES_NONAT[] =
 "table inet netavark {\n chain FORWARD { type filter hook forward priority filter; policy accept;\n  ct state invalid drop\n }\n}\n";
static const char FN6_RULES_POSTNOMASQ[] =
 "table inet netavark {\n chain FORWARD { type filter hook forward priority filter; policy accept;\n  ct state invalid drop\n }\n"
 " chain POSTROUTING { type nat hook postrouting priority srcnat; policy accept;\n  ip6 saddr fd00:250::/64 masquerade\n }\n}\n";
static void nftnat6_nonat_route(void) { nft6_nonat_case("nftnat6_nonat_route", FN6_RULES_NONAT); }
static void nftnat6_postnomasq(void) { nft6_nonat_case("nftnat6_postnomasq", FN6_RULES_POSTNOMASQ); }

/* ---- ICMPv6 errors of a tracked NAT66 v6 flow are `ct state related` --------------------------------------- */
/* (netavark always installs the subnet masquerade, so the rulesets carry it: without one the packet is routed unchanged and untracked.)
 * A container sends UDP with hop limit 2 to an off-link address: the forwarder decrements it, slirp answers the
 * hop-limit-1 packet with an ICMPv6 time-exceeded that quotes the NAT'd flow. Under a default-drop FORWARD policy
 * it reaches the container only when `ct state related` is accepted. */
static const char FR6_RULES_OFF[] =
 "table inet netavark {\n chain FORWARD { type filter hook forward priority filter; policy drop;\n  ct state new accept\n  ct state established accept\n }\n"
" chain POSTROUTING { type nat hook postrouting priority srcnat; policy accept;\n  ip6 saddr fd00:97::/64 masquerade\n }\n}\n";
static const char FR6_RULES_ON[] =
 "table inet netavark {\n chain FORWARD { type filter hook forward priority filter; policy drop;\n  ct state new accept\n  ct state established,related accept\n }\n"
" chain POSTROUTING { type nat hook postrouting priority srcnat; policy accept;\n  ip6 saddr fd00:97::/64 masquerade\n }\n}\n";
static int g_r6_expect;
static int g_r6_hl = 2;
static int rel6_body(void) {
    g_ip6 = "fd00:97::2";
    int e = v6_conf_eth0(); if (e) return e;
    int cs = nl_sock();
    int idx = link_get(cs, "eth0", NULL, NULL);
    if (route6_default(cs, idx, "fd00:97::1")) return 3;
    close(cs);
    sleep(2);                                        /* IPv6 DAD */
    char ch = 'r'; write(done_[1], &ch, 1);
    if (rd_to(ctl[0], &ch) != 1) return 4;
    int u = socket(AF_INET6, SOCK_DGRAM, 0);
    if (u < 0) return 5;
    int hl = g_r6_hl, on = 1;
    setsockopt(u, IPPROTO_IPV6, IPV6_UNICAST_HOPS, &hl, sizeof hl);
    setsockopt(u, IPPROTO_IPV6, IPV6_RECVERR, &on, sizeof on);
    struct sockaddr_in6 to; memset(&to, 0, sizeof to); to.sin6_family = AF_INET6; to.sin6_port = htons(7001);
    inet_pton(AF_INET6, "2001:db8::1", &to.sin6_addr);
    if (connect(u, (struct sockaddr *)&to, sizeof to)) return 6;
    struct timeval tv = { 2, 0 };
    setsockopt(u, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    int err = 0;
    for (int k = 0; k < 4 && !err; k++) {
        char b[16];
        send(u, "hi", 2, 0);
        if (recv(u, b, sizeof b, 0) < 0 && errno != EAGAIN && errno != EWOULDBLOCK) err = errno;
    }
    printf("DETAIL rel6 error errno=%d\n", err); fflush(stdout);
    return (err != 0) == g_r6_expect ? 0 : 10 + (err != 0);
}
static void rel6_case(const char *name, const char *rules, int expect, const char *what) {
    char msg[160];
    snprintf(msg, sizeof msg, "%s: the NIC has a global v6 address (slirp router ::2)", name);
    int have = gw6_find() == 0;
    CHECK(msg, have);
    if (!have) return;
    int s = nl_sock();
    unsigned char brmac[6] = { 0x02, 0x00, 0x5e, 0x97, 0x00, 0x07 };
    int ok = br_new(s, "br0", brmac) == 0;
    int bidx = link_get(s, "br0", NULL, NULL);
    ok = ok && bidx > 0 && addr6_add(s, bidx, "fd00:97::1", 64) == 0 && link_set_up(s, bidx) == 0 && ip_forward_set(1) == 0 && ip6_forward_set(1) == 0;
    snprintf(msg, sizeof msg, "%s: br0 fd00:97::1/64 up, ipv6 forwarding=1", name); CHECK(msg, ok);
    FILE *fp = fopen("/tmp/r6.nft", "w");
    if (fp) { fputs(rules, fp); fclose(fp); }
    snprintf(msg, sizeof msg, "%s: nft -f loads a default-drop FORWARD policy", name);
    CHECK(msg, system("nft -f /tmp/r6.nft >/tmp/r6.err 2>&1") == 0);
    g_r6_expect = expect;
    char ch = 'g';
    pid_t cl = spawn_ns(rel6_body);
    int cc[2] = { ctl[0], ctl[1] }, dd[2] = { done_[0], done_[1] };
    int fc = netns_fd_of(cl);
    int vc = veth_new_m(s, "vethC", "eth0", fc, bidx) == 0 && link_set_up(s, link_get(s, "vethC", NULL, NULL)) == 0;
    close(fc);
    write(cc[1], &ch, 1);
    snprintf(msg, sizeof msg, "%s: container on br0 configured", name); CHECK(msg, cl > 0 && vc && rd_to(dd[0], &ch) == 1);
    write(cc[1], &ch, 1);
    int rc = wait_child(cl);
    if (rc != 0) { printf("DIAG %s child rc %d\n", name, rc); fflush(stdout); system("grep -E '^(fwd_stats|fwd_ct6|fwd_nd)' /proc/net/nic | cut -c1-400 | head -12"); }
    snprintf(msg, sizeof msg, "%s: %s (exit %d)", name, what, rc); CHECK(msg, rc == 0);
    system("nft delete table inet netavark");
    ip6_forward_set(0); ip_forward_set(0);
    link_del(s, link_get(s, "vethC", NULL, NULL));
    link_del(s, bidx);
    close(s);
}
/* hop limit 1: the forwarder itself answers with time exceeded; that locally generated error leaves through OUTPUT as `ct state related`.
 * Neighbour discovery is untracked, so a default-drop OUTPUT needs a rule for it, as on Linux: without one the container has no next hop. */
static const char FR6_RULES_OUT_OFF[] =
 "table inet netavark {\n chain FORWARD { type filter hook forward priority filter; policy accept;\n }\n"
 " chain OUTPUT { type filter hook output priority filter; policy drop;\n  icmpv6 type { nd-neighbor-solicit, nd-neighbor-advert } accept\n  ct state new accept\n  ct state established accept\n }\n}\n";
static const char FR6_RULES_OUT_ON[] =
 "table inet netavark {\n chain FORWARD { type filter hook forward priority filter; policy accept;\n }\n"
 " chain OUTPUT { type filter hook output priority filter; policy drop;\n  icmpv6 type { nd-neighbor-solicit, nd-neighbor-advert } accept\n  ct state new accept\n  ct state established,related accept\n }\n}\n";
static void nftfwd6_local_te_off(void) { g_r6_hl = 1; rel6_case("nftfwd6_local_te_drop", FR6_RULES_OUT_OFF, 0, "the local ICMPv6 time-exceeded is dropped by a default-drop OUTPUT policy without `ct state related`"); g_r6_hl = 2; }
static void nftfwd6_local_te_on(void) { g_r6_hl = 1; rel6_case("nftfwd6_local_te_accept", FR6_RULES_OUT_ON, 1, "the local ICMPv6 time-exceeded passes OUTPUT with `ct state related accept`"); g_r6_hl = 2; }
/* ---- IPv4: TTL 1 is answered by the forwarder with time exceeded, which leaves through OUTPUT as `ct state related` --- */
static int g_te4_expect;
static int te4_body(void) {
    int s = nl_sock();
    int idx = link_get(s, "eth0", NULL, NULL);
    if (!idx || addr_add(s, idx, "10.97.0.2", 24) || link_set_up(s, idx)) return 1;
    int lo = link_get(s, "lo", NULL, NULL); link_set_up(s, lo);
    if (route_default(s, idx, "10.97.0.1")) return 2;
    close(s);
    char ch = 'r'; write(done_[1], &ch, 1);
    if (rd_to(ctl[0], &ch) != 1) return 4;
    int u = socket(AF_INET, SOCK_DGRAM, 0), ttl = 1, on = 1;
    setsockopt(u, IPPROTO_IP, IP_TTL, &ttl, sizeof ttl);
    setsockopt(u, IPPROTO_IP, IP_RECVERR, &on, sizeof on);
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(7001) };
    inet_pton(AF_INET, "203.0.113.9", &to.sin_addr);
    if (connect(u, (struct sockaddr *)&to, sizeof to)) return 6;
    struct timeval tv = { 2, 0 };
    setsockopt(u, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    int err = 0;
    for (int k = 0; k < 4 && !err; k++) {
        char b[16];
        send(u, "hi", 2, 0);
        if (recv(u, b, sizeof b, 0) < 0 && errno != EAGAIN && errno != EWOULDBLOCK) err = errno;
    }
    printf("DETAIL te4 errno=%d\n", err); fflush(stdout);
    return (err != 0) == g_te4_expect ? 0 : 10 + (err != 0);
}
static void te4_case(const char *name, const char *rules, int expect, const char *what) {
    char msg[200];
    int s = nl_sock();
    unsigned char brmac[6] = { 0x02, 0x00, 0x5e, 0x97, 0x00, 0x0b };
    int ok = br_new(s, "br0", brmac) == 0;
    int bidx = link_get(s, "br0", NULL, NULL);
    ok = ok && bidx > 0 && addr_add(s, bidx, "10.97.0.1", 24) == 0 && link_set_up(s, bidx) == 0 && ip_forward_set(1) == 0;
    snprintf(msg, sizeof msg, "%s: br0 10.97.0.1/24 up, ip_forward=1", name); CHECK(msg, ok);
    FILE *fp = fopen("/tmp/te4.nft", "w");
    if (fp) { fputs(rules, fp); fclose(fp); }
    snprintf(msg, sizeof msg, "%s: nft -f loads a default-drop OUTPUT policy", name);
    CHECK(msg, system("nft -f /tmp/te4.nft >/tmp/te4.err 2>&1") == 0);
    g_te4_expect = expect;
    pid_t cl = spawn_ns(te4_body);
    int fc = netns_fd_of(cl);
    int vc = veth_new_m(s, "vethC", "eth0", fc, bidx) == 0 && link_set_up(s, link_get(s, "vethC", NULL, NULL)) == 0;
    close(fc);
    char ch = 'g';
    write(ctl[1], &ch, 1);
    snprintf(msg, sizeof msg, "%s: container on br0 configured", name); CHECK(msg, cl > 0 && vc && rd_to(done_[0], &ch) == 1);
    write(ctl[1], &ch, 1);
    int rc = wait_child(cl);
    snprintf(msg, sizeof msg, "%s: %s (exit %d)", name, what, rc); CHECK(msg, rc == 0);
    system("nft delete table inet netavark");
    ip_forward_set(0);
    link_del(s, link_get(s, "vethC", NULL, NULL));
    link_del(s, bidx);
    close(s);
}
static void nftfwd_local_te_on(void) { te4_case("nftfwd_local_te_accept", FR6_RULES_OUT_ON, 1, "the forwarder answers TTL 1 with time exceeded, accepted by `ct state related` in OUTPUT"); }
static void nftfwd_local_te_off(void) { te4_case("nftfwd_local_te_drop", FR6_RULES_OUT_OFF, 0, "the local time exceeded is dropped by a default-drop OUTPUT policy without `ct state related`"); }
static void nftfwd6_related_off(void) { rel6_case("nftfwd6_related_drop", FR6_RULES_OFF, 0, "ICMPv6 time-exceeded of a tracked flow (ct state related) is dropped by the default-drop policy"); }
static void nftfwd6_related_on(void) { rel6_case("nftfwd6_related_accept", FR6_RULES_ON, 1, "ICMPv6 time-exceeded is delivered by `ct state related accept` under a default-drop policy"); }

/* A host wildcard listener must not leak into a container netns: a netns
 * stack that connects to its OWN address on the listener's port gets
 * ECONNREFUSED, and the host listener never sees a connection. */
static void hostlisten_not_in_ns(void) {
    int s = nl_sock();
    int hl = socket(AF_INET, SOCK_STREAM, 0);
    { int one = 1; setsockopt(hl, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one); }
    struct sockaddr_in ha = { .sin_family = AF_INET, .sin_port = htons(7781) };
    CHECK("hostlisten_not_in_ns: host wildcard listener on 7781",
          !bind(hl, (struct sockaddr *)&ha, sizeof ha) && !listen(hl, 4));
    pid_t c = spawn_ns(idle_body);
    int nsfd = netns_fd_of(c);
    int e = veth_new(s, "vethH", "eth0", nsfd);
    close(nsfd);
    int ia = link_get(s, "vethH", NULL, NULL);
    CHECK("hostlisten_not_in_ns: pair created", e == 0 && ia > 0);
    addr_add(s, ia, "10.99.2.1", 24); link_set_up(s, ia);
    int ns = netns_fd_of(c);
    pid_t h = fork();
    if (h == 0) {
        if (setns(ns, CLONE_NEWNET)) _exit(1);
        int cs = nl_sock();
        int idx = link_get(cs, "eth0", NULL, NULL);
        if (!idx || addr_add(cs, idx, "10.99.2.2", 24) || link_set_up(cs, idx)) _exit(2);
        int lo = link_get(cs, "lo", NULL, NULL); link_set_up(cs, lo);
        int t = socket(AF_INET, SOCK_STREAM, 0);
        struct timeval tv = { 5, 0 };
        setsockopt(t, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
        setsockopt(t, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
        struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(7781) };
        inet_pton(AF_INET, "10.99.2.2", &to.sin_addr);
        if (connect(t, (struct sockaddr *)&to, sizeof to) == 0) _exit(200);
        _exit(errno == ECONNREFUSED ? 0 : errno);
    }
    int rc = wait_child(h);
    printf("hostlisten_not_in_ns child exit %d (200 = connected, else errno)\n", rc);
    CHECK("hostlisten_not_in_ns: connect to the netns's own address is refused", rc == 0);
    int fl = fcntl(hl, F_GETFL); fcntl(hl, F_SETFL, fl | O_NONBLOCK);
    int a = accept(hl, NULL, NULL);
    CHECK("hostlisten_not_in_ns: the host listener saw no connection", a < 0 && (errno == EAGAIN || errno == EWOULDBLOCK));
    if (a >= 0) close(a);
    close(ns); close(hl);
    kill(c, SIGKILL); wait_child(c);
    close(s);
}

/* A socket bound to a stack that was freed (DELLINK) must fail like a socket on a
 * dead link; the net server used to hit SocketSet::get on the stale handle and panic. */
static void stale_stack(void) {
    int s = nl_sock();
    pid_t c = spawn_ns(idle_body);
    int nsfd = netns_fd_of(c);
    int e = veth_new(s, "vethZ", "eth0", nsfd);
    close(nsfd);
    int iz = link_get(s, "vethZ", NULL, NULL);
    CHECK("stale_stack: pair created", e == 0 && iz > 0);
    addr_add(s, iz, "10.99.9.1", 24); link_set_up(s, iz);
    int t = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(7777) };
    inet_pton(AF_INET, "10.99.9.2", &to.sin_addr);
    int r = connect(t, (struct sockaddr *)&to, sizeof to);
    CHECK("stale_stack: connect in flight on the veth stack", r < 0 && errno == EINPROGRESS);
    CHECK("stale_stack: DELLINK of the stack's link", link_del(s, iz) == 0);
    /* a new pair reuses the freed stack slot */
    int e2 = veth_new(s, "vethSa", "vethSb", -1);
    (void)e2;
    struct pollfd p = { t, POLLIN | POLLOUT, 0 };
    int n = poll(&p, 1, 0);
    CHECK("stale_stack: poll answers (no panic)", n >= 0);
    char b[8];
    ssize_t w = send(t, "x", 1, MSG_NOSIGNAL);
    CHECK("stale_stack: send fails, not hangs", w < 0);
    ssize_t rd = recv(t, b, sizeof b, 0);
    CHECK("stale_stack: recv fails", rd < 0);
    int soerr = 0; socklen_t sl = sizeof soerr;
    CHECK("stale_stack: getsockopt answers", getsockopt(t, SOL_SOCKET, SO_ERROR, &soerr, &sl) == 0);
    CHECK("stale_stack: close", close(t) == 0);
    CHECK("stale_stack: net server alive", link_get(s, "lo", NULL, NULL) > 0);
    { int ia = link_get(s, "vethSa", NULL, NULL); if (ia > 0) link_del(s, ia); } /* leave no link behind */
    kill(c, SIGKILL); wait_child(c);
    close(s);
}

/* Race: a child keeps driving TCP/UDP/ICMP sockets that sit on a veth stack while the
 * parent deletes and recreates the pair (stack freed, slot reused) many times. The
 * per-op heal_stale check is racy against the reap; the net server must never panic
 * ("handle does not refer to a valid socket"), only answer errors. */
static void stale_race(void) {
    int s = nl_sock();
    int ok_rounds = 0;
    for (int round = 0; round < 20; round++) {
        pid_t c = spawn_ns(idle_body);
        int nsfd = netns_fd_of(c);
        int e = veth_new(s, "vethR", "eth0", nsfd);
        close(nsfd);
        int iz = link_get(s, "vethR", NULL, NULL);
        if (e != 0 || iz <= 0) { kill(c, SIGKILL); wait_child(c); continue; }
        addr_add(s, iz, "10.99.8.1", 24); link_set_up(s, iz);
        pid_t hs[3];
        for (int d = 0; d < 2; d++) {
            hs[d] = fork();
            if (hs[d] != 0) continue;
            alarm(10);
            struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(7777) };
            inet_pton(AF_INET, "10.99.8.2", &to.sin_addr);
            char b[64];
            for (int k = 0; k < 100; k++) {
                int t = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
                int u = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, 0);
                int i = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, IPPROTO_ICMP);
                connect(t, (struct sockaddr *)&to, sizeof to);
                connect(u, (struct sockaddr *)&to, sizeof to);
                connect(i, (struct sockaddr *)&to, sizeof to);
                for (int j = 0; j < 8; j++) {
                    struct pollfd p[3] = { { t, POLLIN | POLLOUT, 0 }, { u, POLLIN | POLLOUT, 0 }, { i, POLLIN | POLLOUT, 0 } };
                    poll(p, 3, 0);
                    send(t, "x", 1, MSG_NOSIGNAL); send(u, "x", 1, MSG_NOSIGNAL); send(i, b, 8, MSG_NOSIGNAL);
                    recv(t, b, sizeof b, 0); recv(u, b, sizeof b, 0); recv(i, b, sizeof b, 0);
                    int se; socklen_t sl = sizeof se;
                    getsockopt(t, SOL_SOCKET, SO_ERROR, &se, &sl);
                    struct sockaddr_in a; socklen_t al = sizeof a;
                    getsockname(t, (struct sockaddr *)&a, &al); getpeername(u, (struct sockaddr *)&a, &al);
                }
                close(t); close(u); close(i);
            }
            _exit(0);
        }
        usleep(1000 + (round * 937) % 15000);
        link_del(s, iz);
        veth_new(s, "vethRa", "vethRb", -1);
        for (int d = 0; d < 2; d++) { if (hs[d] > 0) wait_child(hs[d]); }
        { int ia = link_get(s, "vethRa", NULL, NULL); if (ia > 0) link_del(s, ia); }
        kill(c, SIGKILL); wait_child(c);
        ok_rounds++;
    }
    CHECK("stale_race: 20 reap rounds, drivers finished", ok_rounds >= 15);
    CHECK("stale_race: net server alive", link_get(s, "lo", NULL, NULL) > 0);
    close(s);
}

/* ---- routed IPv6 without NAT: br0 (fd00:97::/64) -> host (ipv6 forwarding) -> br1 (fd00:98::/64) ----------------- */
static int g_rt6_role, g_rt6_mode; /* role 0 client / 1 UDP server; mode 0 routed, 1 forwarding=0, 2 hop limit 1, 3 no such host */
static const char *g_rt6_src = "fd00:97::2"; /* the source the server is to see */
static int rt6_body(void) {
    g_ip6 = g_rt6_role ? "fd00:98::2" : "fd00:97::2";
    int e = v6_conf_eth0(); if (e) return e;
    int cs = nl_sock();
    int idx = link_get(cs, "eth0", NULL, NULL);
    if (route6_default(cs, idx, g_rt6_role ? "fd00:98::1" : "fd00:97::1")) return 3;
    close(cs);
    sleep(2);                                        /* IPv6 DAD */
    int u = socket(AF_INET6, SOCK_DGRAM, 0);
    if (u < 0) return 5;
    struct sockaddr_in6 me; memset(&me, 0, sizeof me); me.sin6_family = AF_INET6; me.sin6_port = htons(7000);
    if (g_rt6_role) { inet_pton(AF_INET6, g_ip6, &me.sin6_addr); if (bind(u, (struct sockaddr *)&me, sizeof me)) return 6; }
    char ch = 'r'; write(done_[1], &ch, 1);
    if (g_rt6_role) {
        for (int i = 0; i < 40; i++) {
            struct pollfd p = { u, POLLIN, 0 };
            if (poll(&p, 1, 1000) <= 0) continue;
            char b[64]; struct sockaddr_in6 from; socklen_t fl = sizeof from;
            if (recvfrom(u, b, sizeof b, 0, (struct sockaddr *)&from, &fl) <= 0) continue;
            char r[96], fa[64]; inet_ntop(AF_INET6, &from.sin6_addr, fa, sizeof fa);
            int n = snprintf(r, sizeof r, "from=%s", fa);
            sendto(u, r, n, 0, (struct sockaddr *)&from, fl);
        }
        return 0;
    }
    if (rd_to(ctl[0], &ch) != 1) return 4;
    int on = 1, hl = g_rt6_mode == 2 ? 1 : 64;
    setsockopt(u, IPPROTO_IPV6, IPV6_UNICAST_HOPS, &hl, sizeof hl);
    setsockopt(u, IPPROTO_IPV6, IPV6_RECVERR, &on, sizeof on);
    struct timeval tv = { g_rt6_mode == 1 ? 2 : 5, 0 };
    setsockopt(u, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_in6 to; memset(&to, 0, sizeof to); to.sin6_family = AF_INET6; to.sin6_port = htons(7000);
    inet_pton(AF_INET6, g_rt6_mode == 3 ? "fd00:98::99" : "fd00:98::2", &to.sin6_addr);
    if (connect(u, (struct sockaddr *)&to, sizeof to)) return 7;
    int got = 0, err = 0, ms = 0;
    for (int k = 0; k < (g_rt6_mode == 1 ? 2 : 4) && !got && !err; k++) {
        char b[96];
        struct timespec t0, t1; clock_gettime(CLOCK_MONOTONIC, &t0);
        send(u, "hi", 2, 0);
        ssize_t n = recv(u, b, sizeof b - 1, 0);
        clock_gettime(CLOCK_MONOTONIC, &t1);
        ms = (t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000;
        if (n > 0) {
            b[n] = 0; got = 1 + k * 0;
            printf("DETAIL routed6 reply '%s' try %d (%d ms)\n", b, k, ms); fflush(stdout);
            if (strncmp(b, "from=", 5) || strcmp(b + 5, g_rt6_src)) return 8;
            if (k) got = 2;
        } else if (errno != EAGAIN && errno != EWOULDBLOCK) err = errno;
    }
    printf("DETAIL routed6 mode %d got=%d err=%d ms=%d\n", g_rt6_mode, got, err, ms); fflush(stdout);
    if (g_rt6_mode == 0) return got == 1 ? 0 : 10 + got;                  /* the very first packet is parked, not lost */
    if (g_rt6_mode == 1) return got == 0 && err == 0 ? 0 : 20 + got;
    if (g_rt6_mode == 2) return err && ms < 1000 ? 0 : 30;                /* time exceeded comes straight back */
    return err && ms >= 1200 && ms < 4000 ? 0 : 40;                       /* address unreachable after the NS probes time out */
}
static void routed6_case(const char *name, int mode, const char *what) {
    char msg[160];
    int s = nl_sock();
    unsigned char m0[6] = { 0x02, 0x00, 0x5e, 0x97, 0x06, 0x01 }, m1[6] = { 0x02, 0x00, 0x5e, 0x98, 0x06, 0x01 };
    int ok = br_new(s, "br0", m0) == 0 && br_new(s, "br1", m1) == 0;
    int b0 = link_get(s, "br0", NULL, NULL), b1 = link_get(s, "br1", NULL, NULL);
    ok = ok && b0 > 0 && b1 > 0 && addr6_add(s, b0, "fd00:97::1", 64) == 0 && link_set_up(s, b0) == 0
        && addr6_add(s, b1, "fd00:98::1", 64) == 0 && link_set_up(s, b1) == 0;
    snprintf(msg, sizeof msg, "%s: br0 fd00:97::1/64 and br1 fd00:98::1/64 up", name); CHECK(msg, ok);
    snprintf(msg, sizeof msg, "%s: ipv6 forwarding=%d", name, mode != 1); CHECK(msg, ip6_forward_set(mode != 1) == 0);
    g_rt6_mode = mode;
    char ch = 'g';
    g_rt6_role = 1;
    pid_t sv = spawn_ns(rt6_body);
    int scc[2] = { ctl[0], ctl[1] }, sdd[2] = { done_[0], done_[1] };
    int fc = netns_fd_of(sv);
    int vs = veth_new_m(s, "vethS", "eth0", fc, b1) == 0 && link_set_up(s, link_get(s, "vethS", NULL, NULL)) == 0;
    close(fc);
    write(scc[1], &ch, 1);
    snprintf(msg, sizeof msg, "%s: server container on br1 serves UDP 7000", name); CHECK(msg, sv > 0 && vs && rd_to(sdd[0], &ch) == 1);
    g_rt6_role = 0;
    pid_t cl = spawn_ns(rt6_body);
    int cc[2] = { ctl[0], ctl[1] }, dd[2] = { done_[0], done_[1] };
    fc = netns_fd_of(cl);
    int vc = veth_new_m(s, "vethC", "eth0", fc, b0) == 0 && link_set_up(s, link_get(s, "vethC", NULL, NULL)) == 0;
    close(fc);
    write(cc[1], &ch, 1);
    snprintf(msg, sizeof msg, "%s: client container on br0 configured", name); CHECK(msg, cl > 0 && vc && rd_to(dd[0], &ch) == 1);
    write(cc[1], &ch, 1);
    int rc = wait_child(cl);
    kill(sv, SIGKILL); wait_child(sv);
    if (rc != 0) { printf("DIAG %s child rc %d\n", name, rc); fflush(stdout); system("grep -E '^(fwd_stats|fwd_state|fwd_ct6|fwd_nd)' /proc/net/nic | cut -c1-400 | head -12"); }
    snprintf(msg, sizeof msg, "%s: %s (exit %d)", name, what, rc); CHECK(msg, rc == 0);
    ip6_forward_set(0);
    link_del(s, link_get(s, "vethS", NULL, NULL)); link_del(s, link_get(s, "vethC", NULL, NULL));
    link_del(s, b0); link_del(s, b1);
    close(s);
}
static void routed6_on(void) {
    int fs_base = fwd_state_sum(NULL, 0);
    routed6_case("routed6_l3", 0, "UDP crosses br0 -> host -> br1 routed, source address kept (no NAT), first packet parked not lost");
    FWD_STATE_CHECK("routed6_l3", fs_base);
}
static void routed6_masq(void) {
    if (!rules_load("routed6_l3_masq", RT_MASQ("ip6 saddr fd00:97::/64 ip6 daddr != fd00:97::/64 masquerade"))) return;
    g_rt6_src = "fd00:98::1";
    routed6_case("routed6_l3_masq", 0, "UDP crosses br0 -> host -> br1 masqueraded");
    g_rt6_src = "fd00:97::2";
    system("nft delete table inet rtstate");
}
static void routed6_off(void) { routed6_case("routed6_l3_off", 1, "ipv6 forwarding=0 means nothing is routed between the bridges"); }
static void routed6_ttl(void) { routed6_case("routed6_l3_hoplimit", 2, "hop limit 1 is answered with ICMPv6 time exceeded"); }
static void routed6_park(void) {
    int fs_base = fwd_state_sum(NULL, 0);
    routed6_case("routed6_l3_park", 3, "an unresolvable next hop is answered with ICMPv6 address unreachable after the NS probes");
    FWD_STATE_CHECK("routed6_l3_park", fs_base);
}

/* `only` is one case name or a comma list ("nftnat_xbridge,routed_l3": run them in that order of the suite). */
static const char *g_only;
static int want(const char *name) {
    if (!g_only) return 1;
    size_t l = strlen(name);
    for (const char *p = g_only; (p = strstr(p, name)); p += l)
        if ((p == g_only || p[-1] == ',') && (p[l] == 0 || p[l] == ',')) return 1;
    return 0;
}
/* A listener owned by a process (and inherited by forked children, one of them in a
 * new netns, killed or not) must be released when the owner exits (lane brtcpflow). */
static int lk_bindable(int port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(port) };
    int r = bind(fd, (struct sockaddr *)&a, sizeof a);
    close(fd);
    return r == 0;
}
static void lk_variant(const char *name, int port, int child, int newns, int kill_it) {
    char msg[160];
    pid_t p = fork();
    if (p == 0) {
        int hl = socket(AF_INET, SOCK_STREAM, 0);
        struct sockaddr_in ha = { .sin_family = AF_INET, .sin_port = htons(port) };
        if (bind(hl, (struct sockaddr *)&ha, sizeof ha) || listen(hl, 4)) _exit(80);
        if (child) {
            int pp[2]; if (pipe(pp)) _exit(81);
            pid_t c = fork();
            if (c == 0) {
                if (newns && unshare(CLONE_NEWNET)) _exit(90);
                char ch = 'r'; write(pp[1], &ch, 1);
                sleep(kill_it ? 30 : 0);
                _exit(0);
            }
            char ch; if (read(pp[0], &ch, 1) != 1) _exit(82);
            if (kill_it) kill(c, SIGKILL);
            waitpid(c, NULL, 0);
        }
        _exit(0); /* the listener closes only by process exit */
    }
    waitpid(p, NULL, 0);
    usleep(200000);
    snprintf(msg, sizeof msg, "%s: listener port %d is bindable after its owner exited", name, port);
    CHECK(msg, lk_bindable(port));
}
static void listener_leak(void) {
    lk_variant("listener_leak_plain", 7791, 0, 0, 0);
    lk_variant("listener_leak_child", 7792, 1, 0, 0);
    lk_variant("listener_leak_childns", 7793, 1, 1, 0);
    lk_variant("listener_leak_childns_killed", 7794, 1, 1, 1);
}
/* ---- /sys/class/net (card sys-class-net) ---------------------------------- */

static char *sf_read(const char *path, char *b, int n) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) { snprintf(b, n, "open errno %d", errno); return b; }
    ssize_t r = read(fd, b, n - 1);
    if (r < 0) snprintf(b, n, "read errno %d", errno);
    else { b[r] = 0; if (r && b[r - 1] == '\n') b[r - 1] = 0; }
    close(fd);
    return b;
}
static int sf_is(const char *link, const char *attr, const char *want) {
    char path[128], b[256];
    snprintf(path, sizeof path, "/sys/class/net/%s/%s", link, attr);
    if (!strcmp(sf_read(path, b, sizeof b), want)) return 1;
    printf("sysfs_net %s: \"%s\", expected \"%s\"\n", path, b, want);
    return 0;
}
static int sf_isnum(const char *link, const char *attr, long want) {
    char w[32]; snprintf(w, sizeof w, "%ld", want);
    return sf_is(link, attr, w);
}
static int sf_link(const char *path, const char *want) {
    char b[256];
    ssize_t n = readlink(path, b, sizeof b - 1);
    b[n > 0 ? n : 0] = 0;
    if (!strcmp(b, want)) return 1;
    printf("sysfs_net %s -> \"%s\", expected \"%s\"\n", path, b, want);
    return 0;
}
static long sf_num(const char *link, const char *attr) {
    char path[128], b[64], *e;
    snprintf(path, sizeof path, "/sys/class/net/%s/%s", link, attr);
    long v = strtol(sf_read(path, b, sizeof b), &e, 10);
    return *e || e == b ? -1 : v;
}
/* Entries of `dir` ("." and ".." not counted); *hit = `name` is one of them. */
static int sf_list(const char *dir, const char *name, int *hit) {
    DIR *d = opendir(dir);
    int n = 0; *hit = 0;
    if (!d) return -1;
    for (struct dirent *e; (e = readdir(d)); ) {
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
        n++;
        if (!strcmp(e->d_name, name)) *hit = 1;
    }
    closedir(d);
    return n;
}
/* LeandrOS shows the reader's namespace in every /sys. A sysfs of Linux shows the one it was mounted from. */
static void sf_fresh(void) { mount("sysfs", "/sys", "sysfs", 0, NULL); }

/* The operational state follows a change a little later on Linux. */
static int sf_wait(const char *link, const char *state) {
    char path[128], b[32];
    snprintf(path, sizeof path, "/sys/class/net/%s/operstate", link);
    for (int i = 0; i < 150 && strcmp(sf_read(path, b, sizeof b), state); i++) usleep(20000);
    return sf_is(link, "operstate", state);
}
static void sysfs_net_body(void) {
    int s = nl_sock(), hit;
    CHECK("sysfs_net_create", br_new(s, "sfbr0", NULL) == 0 && veth_new(s, "sfa", "sfb", -1) == 0);
    struct brinfo br, a;
    int bi = link_info(s, "sfbr0", &br), pi = 0;
    int ai = link_info(s, "sfa", &a), bidx = link_get(s, "sfb", &pi, NULL);
    if (access("/sys/class/net/sfbr0", F_OK)) sf_fresh();
    CHECK("sysfs_net_links", sf_link("/sys/class/net/sfa", "../../devices/virtual/net/sfa")
          && sf_link("/sys/class/net/lo", "../../devices/virtual/net/lo")
          && sf_link("/sys/class/net/sfa/subsystem", "../../../../class/net"));
    CHECK("sysfs_net_list", sf_list("/sys/class/net", "sfb", &hit) == 4 && hit
          && sf_list("/sys/devices/virtual/net", "sfb", &hit) == 4 && hit);
    CHECK("sysfs_net_lo", sf_is("lo", "type", "772") && sf_is("lo", "address", "00:00:00:00:00:00") && sf_is("lo", "mtu", "65536")
          && sf_is("lo", "ifindex", "1") && sf_is("lo", "flags", "0x8") && sf_is("lo", "speed", "read errno 22"));
    char mac[18], ue[64], id[20];
    snprintf(mac, sizeof mac, "%02x:%02x:%02x:%02x:%02x:%02x", a.mac[0], a.mac[1], a.mac[2], a.mac[3], a.mac[4], a.mac[5]);
    snprintf(ue, sizeof ue, "INTERFACE=sfa\nIFINDEX=%d", ai);
    CHECK("sysfs_net_veth", sf_is("sfa", "address", mac) && sf_is("sfa", "addr_len", "6") && sf_is("sfa", "broadcast", "ff:ff:ff:ff:ff:ff")
          && sf_is("sfa", "type", "1") && sf_is("sfa", "mtu", "1500") && sf_isnum("sfa", "ifindex", ai) && sf_isnum("sfa", "iflink", bidx)
          && sf_isnum("sfb", "iflink", pi) && sf_is("sfa", "uevent", ue));
    CHECK("sysfs_net_down", sf_is("sfa", "flags", "0x1002") && sf_is("sfa", "operstate", "down") && sf_is("sfa", "carrier", "read errno 22")
          && sf_is("sfa", "duplex", "read errno 22") && sf_is("sfa", "name_assign_type", "3") && sf_is("sfa", "addr_assign_type", "1")
          && sf_is("lo", "name_assign_type", "2") && sf_is("lo", "operstate", "down"));
    /* Up without a carrier: the peer is down. A new bridge has one until it gets a port. */
    CHECK("sysfs_net_no_carrier", link_set_up(s, bi) == 0 && link_set_up(s, ai) == 0 && sf_wait("sfa", "lowerlayerdown") && sf_is("sfa", "carrier", "0")
          && sf_is("sfa", "duplex", "full") && sf_is("sfa", "speed", "10000") && sf_wait("sfbr0", "unknown") && sf_is("sfbr0", "carrier", "1")
          && sf_is("sfbr0", "duplex", "unknown") && sf_is("sfbr0", "speed", "-1"));
    long cc = sf_num("sfa", "carrier_changes");
    CHECK("sysfs_net_enslave", link_set_master(s, ai, bi) == 0 && sf_wait("sfbr0", "down") && sf_is("sfbr0", "carrier", "0") && link_set_up(s, bidx) == 0);
    sf_wait("sfa", "up");
    CHECK("sysfs_net_up", sf_is("sfa", "flags", "0x1303") && sf_is("sfb", "flags", "0x1003") && sf_is("sfa", "operstate", "up") && sf_is("sfa", "carrier", "1")
          && sf_is("sfa", "duplex", "full") && sf_is("sfa", "speed", "10000") && sf_isnum("sfa", "carrier_changes", cc + 1)
          && sf_wait("sfbr0", "up") && sf_is("sfbr0", "speed", "10000"));
    link_info(s, "sfbr0", &br);
    snprintf(id, sizeof id, "8000.%02x%02x%02x%02x%02x%02x", br.mac[0], br.mac[1], br.mac[2], br.mac[3], br.mac[4], br.mac[5]);
    snprintf(ue, sizeof ue, "DEVTYPE=bridge\nINTERFACE=sfbr0\nIFINDEX=%d", bi);
    CHECK("sysfs_net_bridge", sf_is("sfbr0", "bridge/bridge_id", id) && sf_isnum("sfbr0", "bridge/ageing_time", br.ageing)
          && sf_isnum("sfbr0", "bridge/forward_delay", br.fwd) && sf_isnum("sfbr0", "bridge/stp_state", br.stp) && sf_is("sfbr0", "uevent", ue));
    CHECK("sysfs_net_port", sf_list("/sys/class/net/sfbr0/brif", "sfa", &hit) == 1 && hit && sf_link("/sys/class/net/sfbr0/brif/sfa", "../../sfa/brport")
          && sf_link("/sys/class/net/sfa/master", "../sfbr0") && sf_link("/sys/class/net/sfa/brport/bridge", "../../sfbr0")
          && sf_is("sfa", "brport/port_no", "0x1") && sf_is("sfa", "brport/port_id", "0x8001")
          && access("/sys/class/net/sfb/brport", F_OK) != 0 && access("/sys/class/net/sfb/bridge", F_OK) != 0);
    /* Something to count: an ARP request for a neighbour that doesn't exist. */
    long rx0 = sf_num("sfa", "statistics/rx_packets"), tx0 = sf_num("sfb", "statistics/tx_packets");
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(9) };
    inet_pton(AF_INET, "10.97.0.2", &to.sin_addr);
    int sent = addr_add(s, bidx, "10.97.0.1", 24) == 0 && sendto(u, "x", 1, 0, (struct sockaddr *)&to, sizeof to) == 1;
    for (int i = 0; i < 150 && sf_num("sfa", "statistics/rx_packets") <= rx0; i++) usleep(20000);
    long rb = sf_num("sfa", "statistics/rx_bytes"), rp = sf_num("sfa", "statistics/rx_packets");
    CHECK("sysfs_net_statistics", sent && rx0 >= 0 && tx0 >= 0 && rp > rx0 && sf_num("sfb", "statistics/tx_packets") > tx0 && rb >= 42 * rp
          && sf_is("sfa", "statistics/tx_errors", "0") && sf_list("/sys/class/net/sfa/statistics", "rx_dropped", &hit) >= 23 && hit);
    close(u);
    /* The names of another namespace. */
    fflush(stdout);
    pid_t c = fork();
    if (c == 0) {
        if (unshare(CLONE_NEWNET | CLONE_NEWNS)) _exit(2);
        if (!access("/sys/class/net/sfa", F_OK)) sf_fresh();
        if (access("/sys/class/net/sfa", F_OK) == 0) _exit(3);
        if (access("/sys/devices/virtual/net/sfbr0", F_OK) == 0) _exit(4);
        _exit(sf_list("/sys/class/net", "lo", &hit) == 1 && hit ? 0 : 5);
    }
    int other = wait_child(c);
    if (other) printf("sysfs_net: the other namespace: %d\n", other);
    CHECK("sysfs_net_other_namespace", other == 0 && access("/sys/class/net/sfa/mtu", R_OK) == 0);
    int fd = open("/sys/class/net/sfa/mtu", O_RDONLY | O_CLOEXEC);
    char x[8];
    CHECK("sysfs_net_gone", link_del(s, ai) == 0 && access("/sys/class/net/sfa", F_OK) != 0 && access("/sys/devices/virtual/net/sfb", F_OK) != 0
          && fd >= 0 && read(fd, x, sizeof x) < 0 && errno == ENODEV && sf_wait("sfbr0", "down") && sf_list("/sys/class/net/sfbr0/brif", "sfa", &hit) == 0);
    close(fd); close(s);
}
/* In a network namespace of its own, so also without root where user namespaces are allowed. */
static void sysfs_net(void) {
    fflush(stdout);
    pid_t c = fork();
    if (c == 0) {
        npass = nfail = 0;
        if (unshare((geteuid() ? CLONE_NEWUSER : 0) | CLONE_NEWNET | CLONE_NEWNS)) { printf("sysfs_net: unshare errno %d\n", errno); fflush(stdout); _exit(99); }
        mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL);
        sysfs_net_body();
        fflush(stdout);
        _exit(nfail);
    }
    CHECK("sysfs_net", wait_child(c) == 0);
}

/* One UDP socket that asks servers behind two interfaces, as a resolver does: each datagram leaves by the
 * interface of its own destination, each answer is heard and names the interface it came in on, and a server
 * nobody answers for holds up none of the others. */
#define UL_PORT 27671
static struct sockaddr_in6 ul_to(const char *ip, int scope) {
    struct sockaddr_in6 a; memset(&a, 0, sizeof a);
    a.sin6_family = AF_INET6; a.sin6_port = htons(UL_PORT); a.sin6_scope_id = scope;
    inet_pton(AF_INET6, ip, &a.sin6_addr);
    return a;
}
static int udp_links_body(void) {
    int s = nl_sock(), a = link_get(s, "eth0", NULL, NULL), b = link_get(s, "eth1", NULL, NULL);
    if (!a || !b || addr_add(s, a, "10.71.0.2", 24) || addr_add(s, b, "10.72.0.2", 24)) return 1;
    if (addr6_add(s, a, "fe80::71:2", 64) || addr6_add(s, b, "fe80::72:2", 64)) return 2;
    if (link_set_up(s, a) || link_set_up(s, b)) return 3;
    /* A socket for each address: an answer from a wildcard socket may carry the link's automatic address. */
    struct sockaddr_in6 at[4] = { ul_to("::ffff:10.71.0.2", 0), ul_to("::ffff:10.72.0.2", 0), ul_to("fe80::71:2", a), ul_to("fe80::72:2", b) };
    struct pollfd p[4];
    for (int i = 0; i < 4; i++) {
        p[i] = (struct pollfd){ socket(AF_INET6, SOCK_DGRAM, 0), POLLIN, 0 };
        long end = mono_ms() + 10000; /* duplicate address detection has to end first */
        while (bind(p[i].fd, (struct sockaddr *)&at[i], sizeof at[i])) { if (mono_ms() > end) return 4; usleep(20000); }
    }
    char ch = 'r'; write(done_[1], &ch, 1);
    for (;;) {
        if (poll(p, 4, 15000) <= 0) return 5;
        for (int i = 0; i < 4; i++) {
            if (!p[i].revents) continue;
            char m[64]; struct sockaddr_in6 f; socklen_t fl = sizeof f;
            ssize_t n = recvfrom(p[i].fd, m, sizeof m, MSG_DONTWAIT, (struct sockaddr *)&f, &fl);
            if (n > 0 && m[0] == 'q') return 0;
            if (n > 0) sendto(p[i].fd, m, n, 0, (struct sockaddr *)&f, fl);
        }
    }
}
/* Ask all of `to` from one new socket; the bits of those whose answer came within 1.5 s, from exactly that address. */
static int ul_ask(const struct sockaddr_in6 *to, int n) {
    int u = socket(AF_INET6, SOCK_DGRAM | SOCK_NONBLOCK, 0), got = 0, zero = 0;
    setsockopt(u, IPPROTO_IPV6, IPV6_V6ONLY, &zero, sizeof zero);
    struct sockaddr_in6 any = { .sin6_family = AF_INET6 };
    bind(u, (struct sockaddr *)&any, sizeof any);
    for (int i = 0; i < n; i++) {
        char m[2] = { 'a', (char)i };
        if (sendto(u, m, 2, MSG_NOSIGNAL, (const struct sockaddr *)&to[i], sizeof to[i]) != 2) printf("udp_two_links: send %d errno %d\n", i, errno);
    }
    for (long end = mono_ms() + 1500; mono_ms() < end;) {
        struct pollfd p = { u, POLLIN, 0 };
        if (poll(&p, 1, (int)(end - mono_ms()) + 1) <= 0) break;
        char m[8]; struct sockaddr_in6 f; memset(&f, 0, sizeof f); socklen_t fl = sizeof f;
        if (recvfrom(u, m, sizeof m, 0, (struct sockaddr *)&f, &fl) != 2 || m[1] < 0 || m[1] >= n) continue;
        const struct sockaddr_in6 *t = &to[(int)m[1]];
        if (f.sin6_port == t->sin6_port && f.sin6_scope_id == t->sin6_scope_id && !memcmp(&f.sin6_addr, &t->sin6_addr, 16)) got |= 1 << m[1];
        else {
            char x[INET6_ADDRSTRLEN]; inet_ntop(AF_INET6, &f.sin6_addr, x, sizeof x);
            printf("udp_two_links: answer %d from %s scope %u, asked scope %u\n", m[1], x, f.sin6_scope_id, t->sin6_scope_id);
        }
    }
    close(u);
    return got;
}
static void udp_two_links(void) {
    int s = nl_sock();
    pid_t c = spawn_ns(udp_links_body);
    int nsfd = netns_fd_of(c);
    int e = veth_new(s, "vethL1", "eth0", nsfd) || veth_new(s, "vethL2", "eth1", nsfd);
    close(nsfd);
    int a = link_get(s, "vethL1", NULL, NULL), b = link_get(s, "vethL2", NULL, NULL);
    CHECK("udp_two_links: two links to the server", !e && a && b
        && !addr_add(s, a, "10.71.0.1", 24) && !addr_add(s, b, "10.72.0.1", 24)
        && !addr6_add(s, a, "fe80::71:1", 64) && !addr6_add(s, b, "fe80::72:1", 64)
        && !link_set_up(s, a) && !link_set_up(s, b));
    write(ctl[1], "g", 1);
    char ch;
    CHECK("udp_two_links: server ready", rd_to(done_[0], &ch) == 1);
    /* carrier and neighbours first, so that the timed part measures the socket */
    struct sockaddr_in6 l1 = ul_to("::ffff:10.71.0.2", 0), l2 = ul_to("::ffff:10.72.0.2", 0);
    for (int i = 0; i < 8 && !(ul_ask(&l1, 1) && ul_ask(&l2, 1)); i++) ;
    struct sockaddr_in6 v4[2] = { l1, l2 };
    int g = ul_ask(v4, 2);
    printf("udp_two_links: v4 answers %#x\n", g);
    CHECK("udp_two_links: one socket hears the servers of both links", g == 3);
    struct sockaddr_in6 ll[3] = { l1, ul_to("fe80::72:2", b), ul_to("fe80::71:2", a) };
    g = ul_ask(ll, 3);
    printf("udp_two_links: link-local answers %#x\n", g);
    CHECK("udp_two_links: a link-local server is asked on the link its scope names", g == 7);
    /* The first server is on the NIC's network (which has the default route) and nobody answers for it. */
    char gw[64] = "", dead[80];
    fwd_gateway(gw);
    char *dot = strrchr(gw, '.');
    if (dot) {
        *dot = 0;
        snprintf(dead, sizeof dead, "::ffff:%s.77", gw);
        struct sockaddr_in6 d[3] = { ul_to(dead, 0), l2, ul_to("fe80::72:2", b) };
        g = ul_ask(d, 3);
        printf("udp_two_links: answers beside a dead server %#x\n", g);
        CHECK("udp_two_links: a dead server on another link holds up nobody", (g & 6) == 6);
    }
    int q = socket(AF_INET6, SOCK_DGRAM, 0);
    sendto(q, "q", 1, 0, (struct sockaddr *)&l1, sizeof l1);
    close(q);
    CHECK("udp_two_links: server ended", wait_child(c) == 0);
    close(ctl[1]); close(done_[0]);
    close(s);
}

int main(int argc, char **argv) {
    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "-h") && i + 1 < argc) g_http = argv[++i];
        else g_only = argv[i];
    }
    if (g_only && !strcmp(g_only, "nichop_serve")) { nichop_serve(); return nfail ? 1 : 0; }
    if (want("veth_pair")) veth_pair();
    if (want("accept_ns")) accept_ns();
    if (want("veth_tcp_reap")) veth_tcp_reap();
    if (want("veth_tcp_bulk_exit")) veth_tcp_bulk_exit();
    if (want("veth_listen_reap")) veth_listen_reap();
    if (want("veth_ping")) veth_ping();
    if (want("veth6")) veth6();
    if (want("udp_two_links")) udp_two_links();
    if (want("bridge6")) bridge6();
    if (want("veth6gw")) veth6gw();
    if (want("veth_dellink")) veth_dellink();
    if (want("veth_naming")) veth_naming();
    if (want("veth_setlink_move")) veth_setlink_move();
    if (want("veth_nsgone")) veth_nsgone();
    if (want("bridge_l2")) bridge_l2();
    if (want("sysfs_net")) sysfs_net();
    if (want("nftnat_local_redirect")) nftnat_local();
    if (want("nftnat_hairpin")) nftnat_hairpin();
    if (want("nftnat_cross_netns")) nftnat_cross();
    if (want("nftnat_udp_local")) nftnat_udp();
    if (want("nftnat_port_range")) nftnat_range();
    if (want("nftnat_internal")) nftnat_internal();
    if (want("nftnat_nonat_route")) nftnat_nonat_route();
    if (want("nftnat_postnomasq")) nftnat_postnomasq();
    if (want("nftnat_nonat_ident")) nftnat_nonat_ident();
    if (want("nftnat_xbridge")) nftnat_xbridge();
    if (want("nftnat_in_ns")) nftnat_in_ns();
    if (want("nftnat_masq_ok")) nftnat_masq_ok();
    if (want("fwd_udp")) fwd_udp();
    if (want("nftfwd_midflow_established")) nftfwd_midflow();
    if (want("nftfwd_reopened")) nftfwd_reopened();
    if (want("nftfwd6_midflow_established")) nftfwd6_midflow();
    if (want("nftnat6_nonat_route")) nftnat6_nonat_route();
    if (want("nftnat6_postnomasq")) nftnat6_postnomasq();
    if (want("nftfwd6_related_drop")) nftfwd6_related_off();
    if (want("nftfwd_local_te_drop")) nftfwd_local_te_off();
    if (want("nftfwd_local_te_accept")) nftfwd_local_te_on();
    if (want("nftfwd6_local_te_drop")) nftfwd6_local_te_off();
    if (want("nftfwd6_local_te_accept")) nftfwd6_local_te_on();
    if (want("nftfwd6_related_accept")) nftfwd6_related_on();
    if (want("nftfwd_related_drop")) nftfwd_related_off();
    if (want("nftfwd_related_accept")) nftfwd_related_on();
    if (want("nftnat_hairpin_midflow")) nftnat_hairpin_midflow();
    if (want("nftnat_hairpin_icmp_related")) nftnat_hairpin_icmp_on();
    if (want("nftnat_hairpin_icmp_dropped")) nftnat_hairpin_icmp_off();
    if (want("nftnat_fragments")) nftnat_fragments();
    if (want("routed6_l3")) routed6_on();
    if (want("routed6_l3_off")) routed6_off();
    if (want("routed6_l3_masq")) routed6_masq();
    if (want("routed6_l3_hoplimit")) routed6_ttl();
    if (want("routed6_l3_park")) routed6_park();
    if (want("routed_l3")) routed_on();
    if (want("routed_l3_off")) routed_off();
    if (want("routed_l3_state")) routed_state();
    if (want("routed_l3_state_none")) routed_state_none();
    if (want("routed_l3_masq")) routed_masq();
    if (want("ifctl_recreate")) ifctl_recreate();
    if (want("fwd_ping")) fwd_ping();
    if (want("fwd_burst")) fwd_burst_ping();
    if (want("fwd_off")) fwd_off();
    if (want("fwd_icmperr")) fwd_icmperr();
    if (want("fwd_tcp")) fwd_tcp();
    if (want("fwd_port_reserved")) fwd_port_reserved();
    if (want("fwd_reap")) fwd_reap();
    if (want("fwd_mac_forge")) fwd_mac_forge();
    if (want("fwd_mac_steal")) fwd_mac_steal();
    if (want("fwd_hostlisten")) fwd_hostlisten();
    if (want("fwd_hostlisten_early")) fwd_hostlisten_early();
    if (want("hostlisten_not_in_ns")) hostlisten_not_in_ns();
    if (want("stale_stack")) stale_stack();
    if (want("stale_race")) stale_race();
    if (want("listener_leak")) listener_leak();
    printf("brtest: %d passed, %d failed\n", npass, nfail);
    return nfail ? 1 : 0;
}
