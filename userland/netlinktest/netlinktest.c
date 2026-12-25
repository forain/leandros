// netlinktest: NETLINK_ROUTE (RTM_GETLINK/RTM_GETADDR dumps), getifaddrs,
// if_nameindex and the SIOCGIF* ioctls. nICEr (Firefox WebRTC) gathers its
// local ICE candidates through exactly these.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <ifaddrs.h>
#include <linux/if_tun.h>
#include <linux/netlink.h>
#include <linux/if_link.h>
#include <linux/if_packet.h>
#include <linux/rtnetlink.h>
#include <net/if.h>
#include <net/if_arp.h>
#include <netinet/in.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

static int npass, nfail;
#define CHECK(name, cond) do { if (cond) { npass++; printf("PASS %s\n", name); } \
    else { nfail++; printf("FAIL %s (errno %d)\n", name, errno); } } while (0)

struct req { struct nlmsghdr h; struct rtgenmsg g; };

static int dump_fam(int s, int type, unsigned seq, int fam, char *buf, int cap) {
    struct req r;
    memset(&r, 0, sizeof r);
    r.h.nlmsg_len = sizeof r;
    r.h.nlmsg_type = type;
    r.h.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP;
    r.h.nlmsg_seq = seq;
    r.g.rtgen_family = fam;
    struct sockaddr_nl to = { .nl_family = AF_NETLINK };
    if (sendto(s, &r, sizeof r, 0, (struct sockaddr *)&to, sizeof to) != (ssize_t)sizeof r) return -1;
    int total = 0;
    for (;;) {
        ssize_t n = recv(s, buf + total, cap - total, 0);
        if (n <= 0) return -1;
        struct nlmsghdr *h = (struct nlmsghdr *)(buf + total);
        int off = 0, done = 0;
        while (NLMSG_OK(h, n - off)) {
            if (h->nlmsg_type == NLMSG_DONE) done = 1;
            if (h->nlmsg_type == NLMSG_ERROR) return -2;
            off += NLMSG_ALIGN(h->nlmsg_len);
            h = (struct nlmsghdr *)((char *)h + NLMSG_ALIGN(h->nlmsg_len));
        }
        total += n;
        if (done) return total;
    }
}


/* ---- rtnetlink writes (lane rtnlw) ---------------------------------------- */
#ifndef TUNSETIFF
#define TUNSETIFF 0x400454ca
#endif
#ifndef RTM_SETLINK
#define RTM_SETLINK 19
#endif

static int dump(int s, int type, unsigned seq, char *buf, int cap) { return dump_fam(s, type, seq, AF_UNSPEC, buf, cap); }

struct nlb { char b[1024]; int len; };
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
/* Send; return 0 on ack, else the positive errno (or -1 on transport failure). */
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
static int nl_link(int s, int type, int flags, int idx, unsigned ifl, unsigned chg,
                   int mtu, const unsigned char *mac, const char *name) {
    struct ifinfomsg i; memset(&i, 0, sizeof i);
    i.ifi_family = AF_UNSPEC; i.ifi_index = idx; i.ifi_flags = ifl; i.ifi_change = chg;
    struct nlb m; nl_begin(&m, type, flags, &i, sizeof i);
    if (mtu) nl_attr(&m, IFLA_MTU, &mtu, 4);
    if (mac) nl_attr(&m, IFLA_ADDRESS, mac, 6);
    if (name) nl_attr(&m, IFLA_IFNAME, name, strlen(name) + 1);
    return nl_do(s, &m);
}
static int nl_addr(int s, int type, int flags, int idx, const char *ip, int plen) {
    struct ifaddrmsg a; memset(&a, 0, sizeof a);
    a.ifa_family = AF_INET; a.ifa_prefixlen = plen; a.ifa_index = idx;
    struct in_addr in; inet_pton(AF_INET, ip, &in);
    struct nlb m; nl_begin(&m, type, flags, &a, sizeof a);
    nl_attr(&m, IFA_LOCAL, &in, 4);
    nl_attr(&m, IFA_ADDRESS, &in, 4);
    return nl_do(s, &m);
}
static int nl_route(int s, int type, int flags, const char *dst, int plen, const char *gw, int oif) {
    struct rtmsg r; memset(&r, 0, sizeof r);
    r.rtm_family = AF_INET; r.rtm_dst_len = plen; r.rtm_table = RT_TABLE_MAIN;
    r.rtm_protocol = RTPROT_BOOT; r.rtm_scope = gw ? RT_SCOPE_UNIVERSE : RT_SCOPE_LINK; r.rtm_type = RTN_UNICAST;
    struct nlb m; nl_begin(&m, type, flags, &r, sizeof r);
    struct in_addr in;
    if (plen) { inet_pton(AF_INET, dst, &in); nl_attr(&m, RTA_DST, &in, 4); }
    if (gw) { inet_pton(AF_INET, gw, &in); nl_attr(&m, RTA_GATEWAY, &in, 4); }
    if (oif) nl_attr(&m, RTA_OIF, &oif, 4);
    return nl_do(s, &m);
}
/* Dump routes: does one with dst/plen (and gw when non-NULL) exist? */
static int has_route(int s, const char *dst, int plen, const char *gw) {
    static char b[16384];
    int n = dump(s, RTM_GETROUTE, 5, b, sizeof b), found = 0;
    struct in_addr d, g; inet_pton(AF_INET, dst, &d); if (gw) inet_pton(AF_INET, gw, &g);
    for (struct nlmsghdr *h = (struct nlmsghdr *)b; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
        if (h->nlmsg_type != RTM_NEWROUTE) continue;
        struct rtmsg *r = NLMSG_DATA(h);
        if (r->rtm_dst_len != plen) continue;
        int al = RTM_PAYLOAD(h), dok = (plen == 0), gok = (gw == NULL);
        for (struct rtattr *a = RTM_RTA(r); RTA_OK(a, al); a = RTA_NEXT(a, al)) {
            if (a->rta_type == RTA_DST && !memcmp(RTA_DATA(a), &d, 4)) dok = 1;
            if (gw && a->rta_type == RTA_GATEWAY && !memcmp(RTA_DATA(a), &g, 4)) gok = 1;
        }
        if (dok && gok) found = 1;
    }
    return found;
}
/* Find link idx in a dump: flags/mtu/mac/name/txqlen/linkinfo-kind. */
struct linfo { int found; unsigned flags; unsigned mtu; unsigned char mac[6]; char name[32]; int txq; char kind[16]; int has_oper; };
static void get_link(int s, int idx, struct linfo *o) {
    static char b[16384];
    memset(o, 0, sizeof *o);
    int n = dump(s, RTM_GETLINK, 6, b, sizeof b);
    for (struct nlmsghdr *h = (struct nlmsghdr *)b; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
        if (h->nlmsg_type != RTM_NEWLINK) continue;
        struct ifinfomsg *i = NLMSG_DATA(h);
        if (i->ifi_index != idx) continue;
        o->found = 1; o->flags = i->ifi_flags;
        int al = IFLA_PAYLOAD(h);
        for (struct rtattr *a = IFLA_RTA(i); RTA_OK(a, al); a = RTA_NEXT(a, al)) {
            if (a->rta_type == IFLA_MTU) memcpy(&o->mtu, RTA_DATA(a), 4);
            if (a->rta_type == IFLA_ADDRESS) memcpy(o->mac, RTA_DATA(a), 6);
            if (a->rta_type == IFLA_IFNAME) strncpy(o->name, RTA_DATA(a), 31);
            if (a->rta_type == IFLA_TXQLEN) o->txq = *(int *)RTA_DATA(a);
            if (a->rta_type == IFLA_OPERSTATE) o->has_oper = 1;
            if (a->rta_type == IFLA_LINKINFO) {
                int bl = RTA_PAYLOAD(a);
                for (struct rtattr *c = RTA_DATA(a); RTA_OK(c, bl); c = RTA_NEXT(c, bl))
                    if (c->rta_type == IFLA_INFO_KIND) strncpy(o->kind, RTA_DATA(c), 15);
            }
        }
    }
}
static int has_addr(int s, int idx, const char *ip) {
    static char b[16384];
    int n = dump(s, RTM_GETADDR, 8, b, sizeof b), found = 0;
    struct in_addr want; inet_pton(AF_INET, ip, &want);
    for (struct nlmsghdr *h = (struct nlmsghdr *)b; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
        if (h->nlmsg_type != RTM_NEWADDR) continue;
        struct ifaddrmsg *a = NLMSG_DATA(h);
        if ((int)a->ifa_index != idx) continue;
        int al = IFA_PAYLOAD(h);
        for (struct rtattr *r = IFA_RTA(a); RTA_OK(r, al); r = RTA_NEXT(r, al))
            if (r->rta_type == IFA_LOCAL && !memcmp(RTA_DATA(r), &want, 4)) found = 1;
    }
    return found;
}

/* Runs inside unshare -Urn: returns the number of failures. */

/* ---- RTNLGRP_LINK / IPV4_IFADDR / IPV4_ROUTE notifications, IFLA_INET6_FLAGS, tentative re-announce ---- */
#ifndef IF_READY
#define IF_READY 0x80000000u
#endif
#define IF_RA_RCVD_ 0x20u
#define IF_RS_SENT_ 0x10u
#define IFA_F_TENTATIVE_ 0x40u
struct nm { int type; int idx; int fam; const void *addr; int alen; int plen; unsigned flagmask, flagval; unsigned *seen_fl; };
/* Wait up to ~4 s for a non-dump message matching `w`. */
static int wait_nm(int sub, const struct nm *w) {
    for (int round = 0; round < 10; round++) {
        struct pollfd pf = { .fd = sub, .events = POLLIN };
        if (poll(&pf, 1, 400) <= 0) continue;
        static char b[8192];
        int n;
        while ((n = recv(sub, b, sizeof b, MSG_DONTWAIT)) > 0)
        for (struct nlmsghdr *h = (struct nlmsghdr *)b; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
            if (h->nlmsg_type != w->type || (h->nlmsg_flags & NLM_F_MULTI)) continue;
            if (w->type == RTM_NEWLINK || w->type == RTM_DELLINK) {
                struct ifinfomsg *i = NLMSG_DATA(h);
                if (i->ifi_index != w->idx) continue;
                if ((i->ifi_flags & w->flagmask) != w->flagval) continue;
                return 1;
            }
            int isaddr = w->type == RTM_NEWADDR || w->type == RTM_DELADDR;
            struct rtattr *r; int al, fam, plen; unsigned fl = 0; int idx = 0;
            if (isaddr) { struct ifaddrmsg *a = NLMSG_DATA(h); fam = a->ifa_family; plen = a->ifa_prefixlen; fl = a->ifa_flags; idx = a->ifa_index; r = IFA_RTA(a); al = IFA_PAYLOAD(h); }
            else { struct rtmsg *m = NLMSG_DATA(h); fam = m->rtm_family; plen = m->rtm_dst_len; r = RTM_RTA(m); al = RTM_PAYLOAD(h); }
            if (fam != w->fam || plen != w->plen) continue;
            if (isaddr && w->idx && idx != w->idx) continue;
            if (isaddr && (fl & w->flagmask) != w->flagval) continue;
            for (; RTA_OK(r, al); r = RTA_NEXT(r, al))
                if (r->rta_type == (isaddr ? IFA_ADDRESS : RTA_DST) && RTA_PAYLOAD(r) == w->alen && !memcmp(RTA_DATA(r), w->addr, w->alen)) { if (isaddr && w->seen_fl) *w->seen_fl = fl; return 1; }
        }
    }
    return 0;
}
static int link_inet6_flags(int s, int idx, unsigned *out) {
    static char b[16384];
    int n = dump_fam(s, RTM_GETLINK, 41, AF_UNSPEC, b, sizeof b), found = 0;
    for (struct nlmsghdr *h = (struct nlmsghdr *)b; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
        if (h->nlmsg_type != RTM_NEWLINK) continue;
        struct ifinfomsg *i = NLMSG_DATA(h);
        if (i->ifi_index != idx) continue;
        int al = IFLA_PAYLOAD(h);
        for (struct rtattr *r = IFLA_RTA(i); RTA_OK(r, al); r = RTA_NEXT(r, al)) {
            if ((r->rta_type & 0x3fff) != IFLA_AF_SPEC) continue;
            int sl = RTA_PAYLOAD(r);
            for (struct rtattr *q = RTA_DATA(r); RTA_OK(q, sl); q = RTA_NEXT(q, sl)) {
                if ((q->rta_type & 0x3fff) != AF_INET6) continue;
                int il = RTA_PAYLOAD(q);
                for (struct rtattr *t = RTA_DATA(q); RTA_OK(t, il); t = RTA_NEXT(t, il))
                    if (t->rta_type == IFLA_INET6_FLAGS && RTA_PAYLOAD(t) == 4) { memcpy(out, RTA_DATA(t), 4); found = 1; }
            }
        }
    }
    return found;
}

static int nl_subscribe(int by_bind, unsigned grpmask, int grpnum);
static int tap_cfg_body(void) {
    int bad = 0;
#define C(name, cond) do { if (cond) printf("PASS %s\n", name); else { bad++; printf("FAIL %s (errno %d)\n", name, errno); } } while (0)
    if (unshare(CLONE_NEWUSER | CLONE_NEWNET) != 0) { printf("FAIL unshare\n"); return 1; }
    int sub = nl_subscribe(1, RTMGRP_LINK | RTMGRP_IPV4_IFADDR | RTMGRP_IPV4_ROUTE, 0);
    int tfd = open("/dev/net/tun", O_RDWR);
    struct ifreq ifr; memset(&ifr, 0, sizeof ifr);
    strcpy(ifr.ifr_name, "tap0"); ifr.ifr_flags = IFF_TAP | IFF_NO_PI;
    if (tfd < 0 || ioctl(tfd, TUNSETIFF, &ifr) < 0) { printf("FAIL TUNSETIFF\n"); return 1; }
    int idx = if_nametoindex("tap0");
    int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    { struct nm w = { .type = RTM_NEWLINK, .idx = idx }; C("rtnlgrp_link NEWLINK on tap create", sub >= 0 && wait_nm(sub, &w)); }
    unsigned char mac[6] = { 0x02, 0x11, 0x22, 0x33, 0x44, 0x55 };
    C("setlink_type19_mtu_mac", nl_link(s, RTM_SETLINK, 0, idx, 0, 0, 65520, mac, NULL) == 0);
    struct linfo li; get_link(s, idx, &li);
    C("link_mtu_mac_visible", li.found && li.mtu == 65520 && !memcmp(li.mac, mac, 6));
    C("link_has_txqlen_oper", li.txq == 1000 && li.has_oper);
    C("link_kind_tun", !strcmp(li.kind, "tun"));
    C("newaddr", nl_addr(s, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, idx, "10.0.2.15", 24) == 0);
    struct in_addr a4; inet_pton(AF_INET, "10.0.2.15", &a4);
    C("newaddr_excl_eexist", nl_addr(s, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, idx, "10.0.2.15", 24) == EEXIST);
    C("setlink_up", nl_link(s, RTM_SETLINK, 0, idx, IFF_UP, IFF_UP, 0, NULL, NULL) == 0);
    { struct nm w = { .type = RTM_NEWLINK, .idx = idx, .flagmask = IFF_UP, .flagval = IFF_UP }; C("rtnlgrp_link NEWLINK on up", wait_nm(sub, &w)); }
    { struct nm w = { .type = RTM_NEWADDR, .idx = idx, .fam = AF_INET, .addr = &a4, .alen = 4, .plen = 24 }; C("rtnlgrp_ipv4_ifaddr NEWADDR (link up)", wait_nm(sub, &w)); }
    get_link(s, idx, &li);
    C("link_up_visible", li.found && (li.flags & IFF_UP));
    C("newroute_default", nl_route(s, RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, "0.0.0.0", 0, "10.0.2.2", idx) == 0);
    C("newroute_excl_eexist", nl_route(s, RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, "0.0.0.0", 0, "10.0.2.2", idx) == EEXIST);
    C("route_dump_default", has_route(s, "0.0.0.0", 0, "10.0.2.2"));
    C("newroute_static", nl_route(s, RTM_NEWROUTE, NLM_F_CREATE, "192.168.7.0", 24, "10.0.2.2", idx) == 0);
    struct in_addr r4; inet_pton(AF_INET, "192.168.7.0", &r4);
    { struct nm w = { .type = RTM_NEWROUTE, .fam = AF_INET, .addr = &r4, .alen = 4, .plen = 24 }; C("rtnlgrp_ipv4_route NEWROUTE", wait_nm(sub, &w)); }
    C("route_dump_static", has_route(s, "192.168.7.0", 24, "10.0.2.2"));
    C("addr_dump_has", has_addr(s, idx, "10.0.2.15"));
    C("delroute_static", nl_route(s, RTM_DELROUTE, 0, "192.168.7.0", 24, "10.0.2.2", idx) == 0);
    { struct nm w = { .type = RTM_DELROUTE, .fam = AF_INET, .addr = &r4, .alen = 4, .plen = 24 }; C("rtnlgrp_ipv4_route DELROUTE", wait_nm(sub, &w)); }
    C("delroute_missing_esrch", nl_route(s, RTM_DELROUTE, 0, "192.168.7.0", 24, "10.0.2.2", idx) == ESRCH);
    C("delroute_default", nl_route(s, RTM_DELROUTE, 0, "0.0.0.0", 0, "10.0.2.2", idx) == 0);
    C("route_gone", !has_route(s, "0.0.0.0", 0, "10.0.2.2") && !has_route(s, "192.168.7.0", 24, NULL));
    C("setlink_down", nl_link(s, RTM_SETLINK, 0, idx, 0, IFF_UP, 0, NULL, NULL) == 0);
    { struct nm w = { .type = RTM_NEWLINK, .idx = idx, .flagmask = IFF_UP, .flagval = 0 }; C("rtnlgrp_link NEWLINK on down", wait_nm(sub, &w)); }
    { struct nm w = { .type = RTM_DELADDR, .idx = idx, .fam = AF_INET, .addr = &a4, .alen = 4, .plen = 24 }; C("rtnlgrp_ipv4_ifaddr DELADDR (link down)", wait_nm(sub, &w)); }
    C("setlink_rename", nl_link(s, RTM_SETLINK, 0, idx, 0, 0, 0, NULL, "tapx") == 0);
    get_link(s, idx, &li);
    C("rename_visible", li.found && !strcmp(li.name, "tapx"));
    C("deladdr", nl_addr(s, RTM_DELADDR, 0, idx, "10.0.2.15", 24) == 0);
    C("addr_gone", !has_addr(s, idx, "10.0.2.15"));
    C("deladdr_missing_eaddrnotavail", nl_addr(s, RTM_DELADDR, 0, idx, "10.0.2.15", 24) == EADDRNOTAVAIL);
    /* lo inside the new netns: up through SETLINK(19), then down */
    C("setlink_lo_up", nl_link(s, RTM_SETLINK, 0, 1, IFF_UP, IFF_UP, 0, NULL, NULL) == 0);
    C("setlink_lo_down", nl_link(s, RTM_SETLINK, 0, 1, 0, IFF_UP, 0, NULL, NULL) == 0);
    C("setlink_enodev", nl_link(s, RTM_SETLINK, 0, 9999, IFF_UP, IFF_UP, 0, NULL, NULL) == ENODEV);
    nl_link(s, RTM_DELLINK, 0, idx, 0, 0, 0, NULL, NULL);
    close(tfd);
    { struct nm w = { .type = RTM_DELLINK, .idx = idx }; C("rtnlgrp_link DELLINK on tap destroy", wait_nm(sub, &w)); }
    close(s); close(sub);
    return bad;
}

static void nl_connect_test(void) {
    int s = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE);
    struct sockaddr_nl k = { .nl_family = AF_NETLINK };
    CHECK("nl_connect_kernel", connect(s, (struct sockaddr *)&k, sizeof k) == 0);
    struct sockaddr_nl pn; socklen_t pl = sizeof pn; memset(&pn, 0xff, sizeof pn);
    CHECK("nl_getpeername", getpeername(s, (struct sockaddr *)&pn, &pl) == 0 && pn.nl_family == AF_NETLINK && pn.nl_pid == 0);
    struct nlb m; struct rtgenmsg g = { AF_UNSPEC };
    nl_begin(&m, RTM_GETLINK, NLM_F_DUMP, &g, sizeof g);
    ((struct nlmsghdr *)m.b)->nlmsg_len = m.len;
    CHECK("nl_send_after_connect", send(s, m.b, m.len, 0) == m.len);
    close(s);
}


/* bwrap loopback_setup shape: new user+net+pid ns, RTM_NEWADDR 127.0.0.1/8 on
 * the DOWN lo first, then RTM_NEWLINK IFF_UP. Its reply reader insists on
 * nlmsg_pid == getpid() (the pid-namespace-local pid), else it returns -1
 * with a stale errno ("No child process"). */
/* How a request goes out: without a destination, or to nl_pid 0 by sendto or sendmsg. */
enum { NL_SEND, NL_SENDTO, NL_SENDMSG };
static ssize_t nl_send_as(int s, struct nlb *m, int form) {
    struct sockaddr_nl to; memset(&to, 0, sizeof to); to.nl_family = AF_NETLINK;
    struct iovec v = { m->b, m->len };
    struct msghdr h; memset(&h, 0, sizeof h);
    h.msg_name = &to; h.msg_namelen = sizeof to; h.msg_iov = &v; h.msg_iovlen = 1;
    ((struct nlmsghdr *)m->b)->nlmsg_len = m->len;
    return form == NL_SEND ? send(s, m->b, m->len, 0) : form == NL_SENDTO ? sendto(s, m->b, m->len, 0, (struct sockaddr *)&to, sizeof to)
         : sendmsg(s, &h, 0);
}
static int nl_do_as(int s, struct nlb *m, unsigned *pid_out, int form) {
    if (nl_send_as(s, m, form) != m->len) return -1;
    char rb[2048];
    ssize_t n = recv(s, rb, sizeof rb, 0);
    struct nlmsghdr *h = (struct nlmsghdr *)rb;
    if (n < (ssize_t)NLMSG_HDRLEN || h->nlmsg_type != NLMSG_ERROR) return -1;
    *pid_out = h->nlmsg_pid;
    return -((struct nlmsgerr *)NLMSG_DATA(h))->error;
}
static int nl_do_pid(int s, struct nlb *m, unsigned *pid_out) { return nl_do_as(s, m, pid_out, NL_SEND); }
static int bwrap_lo_body(void) {
    alarm(20);
    if (unshare(CLONE_NEWUSER | CLONE_NEWNET | CLONE_NEWPID) != 0) return 1;
    pid_t k = fork();
    if (k < 0) return 2;
    if (k == 0) {
        int s = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE);
        if (s < 0 || getpid() != 1) _exit(3);
        struct ifaddrmsg a; memset(&a, 0, sizeof a);
        a.ifa_family = AF_INET; a.ifa_prefixlen = 8; a.ifa_index = 1;
        struct in_addr in; inet_pton(AF_INET, "127.0.0.1", &in);
        struct nlb m; nl_begin(&m, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL | NLM_F_ACK, &a, sizeof a);
        nl_attr(&m, IFA_LOCAL, &in, 4);
        nl_attr(&m, IFA_ADDRESS, &in, 4);
        unsigned pid = 0;
        if (nl_do_pid(s, &m, &pid) != 0) _exit(4);
        if (pid != (unsigned)getpid()) _exit(5);
        struct ifinfomsg i; memset(&i, 0, sizeof i);
        i.ifi_family = AF_UNSPEC; i.ifi_index = 1; i.ifi_flags = IFF_UP; i.ifi_change = IFF_UP;
        nl_begin(&m, RTM_NEWLINK, NLM_F_ACK, &i, sizeof i);
        if (nl_do_pid(s, &m, &pid) != 0 || pid != (unsigned)getpid()) _exit(6);
        _exit(0);
    }
    int st = 0; waitpid(k, &st, 0);
    return WIFEXITED(st) ? WEXITSTATUS(st) : 99;
}

/* The IPv4 address `want` in a dump: its prefix length and flags << 8, or -1. */
static int lo_dump(int s, const char *want) {
    struct ifaddrmsg g; memset(&g, 0, sizeof g); g.ifa_family = AF_INET;
    struct nlb m; nl_begin(&m, RTM_GETADDR, NLM_F_DUMP, &g, sizeof g);
    if (nl_send_as(s, &m, NL_SEND) != m.len) return -2;
    struct in_addr in; inet_pton(AF_INET, want, &in);
    char rb[4096]; int found = -1;
    for (;;) {
        ssize_t n = recv(s, rb, sizeof rb, 0);
        if (n <= 0) return -3;
        for (struct nlmsghdr *h = (struct nlmsghdr *)rb; NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
            if (h->nlmsg_type == NLMSG_DONE) return found;
            if (h->nlmsg_type != RTM_NEWADDR) continue;
            struct ifaddrmsg *a = NLMSG_DATA(h); int len = IFA_PAYLOAD(h);
            for (struct rtattr *r = IFA_RTA(a); RTA_OK(r, len); r = RTA_NEXT(r, len))
                if (r->rta_type == IFA_LOCAL && a->ifa_index == 1 && !memcmp(RTA_DATA(r), &in, 4)) found = a->ifa_prefixlen | a->ifa_flags << 8;
        }
    }
}
/* A second address of lo: listed as secondary, usable, EEXIST the second time, gone when deleted, unknown to another
 * network namespace. */
static int lo_second_body(void) {
    alarm(20);
    if (unshare(CLONE_NEWNET) != 0) return 1;
    int s = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE);
    if (s < 0) return 2;
    unsigned pid; struct nlb m;
    struct ifinfomsg i; memset(&i, 0, sizeof i);
    i.ifi_index = 1; i.ifi_flags = IFF_UP; i.ifi_change = IFF_UP;
    nl_begin(&m, RTM_NEWLINK, NLM_F_ACK, &i, sizeof i);
    if (nl_do_pid(s, &m, &pid) != 0) return 3;
    struct ifaddrmsg a; memset(&a, 0, sizeof a);
    a.ifa_family = AF_INET; a.ifa_prefixlen = 8; a.ifa_index = 1; a.ifa_scope = RT_SCOPE_HOST;
    struct in_addr in; inet_pton(AF_INET, "127.0.0.2", &in);
    static const struct { int type, flags, want; } step[] = {
        { RTM_DELADDR, 0, EADDRNOTAVAIL }, { RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, 0 }, { RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, EEXIST },
        { RTM_DELADDR, 0, 0 }, { RTM_DELADDR, 0, EADDRNOTAVAIL } };
    for (int k = 0; k < 5; k++) {
        nl_begin(&m, step[k].type, step[k].flags | NLM_F_ACK, &a, sizeof a);
        nl_attr(&m, IFA_LOCAL, &in, 4);
        nl_attr(&m, IFA_ADDRESS, &in, 4);
        if (nl_do_pid(s, &m, &pid) != step[k].want) return 10 + k;
        int want = k == 1 || k == 2 ? 8 | (IFA_F_PERMANENT | IFA_F_SECONDARY) << 8 : -1;
        if (lo_dump(s, "127.0.0.2") != want || lo_dump(s, "127.0.0.1") != (8 | IFA_F_PERMANENT << 8)) return 20 + k;
        if (k != 2) continue;
        struct sockaddr_in to = { .sin_family = AF_INET, .sin_addr = in }; socklen_t tl = sizeof to; char b = 0;
        int u = socket(AF_INET, SOCK_DGRAM, 0);
        if (bind(u, (void *)&to, sizeof to) != 0 || getsockname(u, (void *)&to, &tl) != 0) return 30;
        if (sendto(u, "x", 1, 0, (void *)&to, sizeof to) != 1 || recv(u, &b, 1, 0) != 1 || b != 'x') return 31;
        close(u);
        // Another namespace has none of it.
        pid_t c = fork(); int st = -1;
        if (c == 0) {
            if (unshare(CLONE_NEWNET) != 0) _exit(1);
            int o = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
            _exit(lo_dump(o, "127.0.0.2") == -1 ? 0 : 2);
        }
        if (waitpid(c, &st, 0) != c || st != 0) return 32;
    }
    return 0;
}

/* Linux netlink_net_capable: a change needs CAP_NET_ADMIN of the task that
 * sends and, unless the send names its destination, of the one that opened
 * the socket. In a new network namespace, as
 * root: a socket opened with effective uid 1000 reads, and changes something only by a
 * send with an address. */
static int nl_open_as(uid_t u, int proto) {
    if (seteuid(u) != 0) return -1;
    int s = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, proto);
    if (seteuid(0) != 0) return -1;
    return s;
}
static int nl_lo_up(void) {
    struct ifreq r; memset(&r, 0, sizeof r); strcpy(r.ifr_name, "lo");
    int s = socket(AF_INET, SOCK_DGRAM, 0), e = ioctl(s, SIOCGIFFLAGS, &r);
    close(s);
    return e == 0 && (r.ifr_flags & IFF_UP) != 0;
}
static int nl_opener_body(void) {
    alarm(20);
    if (unshare(CLONE_NEWNET) != 0) return 1;
    int low = nl_open_as(1000, NETLINK_ROUTE), root = nl_open_as(0, NETLINK_ROUTE);
    if (low < 0 || root < 0) return 2;
    unsigned pid;
    struct nlb m;
    struct ifinfomsg i; memset(&i, 0, sizeof i);
    i.ifi_index = 1; i.ifi_flags = IFF_UP; i.ifi_change = IFF_UP;
    struct ifaddrmsg a; memset(&a, 0, sizeof a);
    a.ifa_family = AF_INET; a.ifa_prefixlen = 8; a.ifa_index = 1;
    a.ifa_scope = RT_SCOPE_HOST;
    // The address that lo gets when it goes up: who may add one hears that it is there.
    struct in_addr in; inet_pton(AF_INET, "127.0.0.1", &in);
    for (int k = 0; k < 2; k++) {
        int s = k ? root : low, want = k ? 0 : EPERM;
        nl_begin(&m, RTM_NEWLINK, NLM_F_ACK, &i, sizeof i);
        if (nl_do_pid(s, &m, &pid) != want || nl_lo_up() != k) return 3 + k;
        nl_begin(&m, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL | NLM_F_ACK, &a, sizeof a);
        nl_attr(&m, IFA_LOCAL, &in, 4);
        nl_attr(&m, IFA_ADDRESS, &in, 4);
        if (nl_do_pid(s, &m, &pid) != (k ? EEXIST : EPERM)) return 5 + k;
    }
    // With a destination only the sender counts: lo down, then up again.
    for (int f = NL_SENDTO; f <= NL_SENDMSG; f++) {
        i.ifi_flags = f == NL_SENDTO ? 0 : IFF_UP;
        nl_begin(&m, RTM_NEWLINK, NLM_F_ACK, &i, sizeof i);
        if (nl_do_as(low, &m, &pid, f) != 0 || nl_lo_up() != (f == NL_SENDMSG)) return 15 + f;
    }
    // The sender's rights always count: both sockets used as uid 1000.
    i.ifi_flags = 0;
    for (int k = 0; k < 6; k++) {
        if (seteuid(1000) != 0) return 7;
        nl_begin(&m, RTM_NEWLINK, NLM_F_ACK, &i, sizeof i);
        int e = nl_do_as(k & 1 ? root : low, &m, &pid, k / 2);
        if (seteuid(0) != 0 || e != EPERM || !nl_lo_up()) return 8;
    }
    // A destination is a whole sockaddr_nl.
    struct sockaddr_nl to; memset(&to, 0, sizeof to); to.nl_family = AF_NETLINK;
    if (sendto(root, m.b, m.len, 0, (struct sockaddr *)&to, sizeof to - 1) != -1 || errno != EINVAL) return 18;
    to.nl_family = AF_INET;
    if (sendto(root, m.b, m.len, 0, (struct sockaddr *)&to, sizeof to) != -1 || errno != EINVAL || !nl_lo_up()) return 19;
    // Reading needs no rights.
    static char b[16384];
    if (dump(low, RTM_GETLINK, 77, b, sizeof b) <= 0) return 9;
    // nfnetlink: NFT_MSG_GETGEN, answered or EPERM.
    for (int c = 0; c < 4; c++) {
        int k = c != 0, f = c > 1 ? c - 1 : NL_SEND; // opened as uid 1000, but for c 1
        int s = nl_open_as(c == 1 ? 0 : 1000, NETLINK_NETFILTER);
        if (s < 0) return 10;
        unsigned char g[4] = { AF_INET, 0, 0, 0 };
        nl_begin(&m, (10 << 8) | 16, 0, g, sizeof g);
        if (nl_send_as(s, &m, f) != m.len) return 11;
        ssize_t n = recv(s, b, sizeof b, 0);
        struct nlmsghdr *h = (struct nlmsghdr *)b;
        if (n < (ssize_t)NLMSG_HDRLEN) return 12;
        int denied = h->nlmsg_type == NLMSG_ERROR && ((struct nlmsgerr *)NLMSG_DATA(h))->error == -EPERM;
        if (denied == k) return 13 + k;
        close(s);
    }
    return 0;
}
static void nl_opener(void) {
    if (geteuid() != 0) { printf("SKIP netlink opener's rights (not root)\n"); return; }
    fflush(stdout);
    pid_t k = fork();
    if (k == 0) _exit(nl_opener_body());
    int st = 0; waitpid(k, &st, 0);
    if (st) printf("  netlink opener: status %#x\n", st);
    CHECK("netlink asks for the rights of the sender, and of the opener without a destination", k > 0 && st == 0);
}

/* ---- event-driven RTNLGRP notifications (lane rtnlev) ------------------------
 * Every change must be multicast before the syscall that made it returns: the
 * message is readable at once with MSG_DONTWAIT, no poll, no wait. */
struct ev { int type, idx; unsigned flags; };
static struct ev evs[64];
static int nev;
static void drain_ev(int sub) {
    static char b[8192];
    int n;
    nev = 0;
    while ((n = recv(sub, b, sizeof b, MSG_DONTWAIT)) > 0)
        for (struct nlmsghdr *h = (struct nlmsghdr *)b; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
            if (nev >= 64) break;
            struct ev e = { h->nlmsg_type, 0, 0 };
            if (e.type == RTM_NEWLINK || e.type == RTM_DELLINK) { struct ifinfomsg *i = NLMSG_DATA(h); e.idx = i->ifi_index; e.flags = i->ifi_flags; }
            else if (e.type == RTM_NEWADDR || e.type == RTM_DELADDR) { struct ifaddrmsg *a = NLMSG_DATA(h); e.idx = a->ifa_index; }
            evs[nev++] = e;
        }
}
static int has_ev(int type, int idx, unsigned mask, unsigned val) {
    for (int i = 0; i < nev; i++)
        if (evs[i].type == type && (!idx || evs[i].idx == idx) && (evs[i].flags & mask) == val) return 1;
    return 0;
}
static int nest_put(char *b, int off, int type, const void *d, int dl) {
    struct rtattr *a = (struct rtattr *)(b + off);
    a->rta_type = type; a->rta_len = RTA_LENGTH(dl);
    if (dl) memcpy(RTA_DATA(a), d, dl);
    return off + RTA_ALIGN(a->rta_len);
}
static int nl_newlink_kind(int s, const char *name, const char *kind, const char *peer) {
    struct ifinfomsg i; memset(&i, 0, sizeof i);
    struct nlb m; nl_begin(&m, RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL, &i, sizeof i);
    nl_attr(&m, IFLA_IFNAME, name, strlen(name) + 1);
    char li[256], dat[128], pr[96];
    memset(li, 0, sizeof li);
    int lo = nest_put(li, 0, IFLA_INFO_KIND, kind, strlen(kind) + 1);
    if (peer) {
        memset(pr, 0, sizeof pr);
        int po = nest_put(pr, sizeof(struct ifinfomsg), IFLA_IFNAME, peer, strlen(peer) + 1);
        int dof = nest_put(dat, 0, 1 /* VETH_INFO_PEER */, pr, po);
        lo = nest_put(li, lo, IFLA_INFO_DATA, dat, dof);
    }
    nl_attr(&m, IFLA_LINKINFO, li, lo);
    return nl_do(s, &m);
}
/* An interface takes only addresses it can have, and a refused request changes nothing. */
static int sioc_addr(int u, unsigned long cmd, const char *ifn, const char *ip) {
    struct ifreq ifr; memset(&ifr, 0, sizeof ifr);
    strcpy(ifr.ifr_name, ifn);
    struct sockaddr_in *sin = (struct sockaddr_in *)&ifr.ifr_addr;
    sin->sin_family = AF_INET; inet_pton(AF_INET, ip, &sin->sin_addr);
    return ioctl(u, cmd, &ifr) == 0 ? 0 : errno;
}
/* A membership ends with its interface: the socket joins again on the next one, with a source filter each time. */
static int mcgone_body(void) {
    alarm(30);
    if (unshare(CLONE_NEWUSER | CLONE_NEWNET) != 0) return 1;
    int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE), u = socket(AF_INET, SOCK_DGRAM, 0);
    for (int k = 0; k < 4; k++) {
        if (nl_newlink_kind(s, "mg0", "veth", "mg1") != 0) return 2;
        int i = if_nametoindex("mg0");
        if (!i || nl_link(s, RTM_SETLINK, 0, i, IFF_UP, IFF_UP, 0, NULL, NULL) != 0) return 3;
        struct ip_mreqn m; memset(&m, 0, sizeof m);
        inet_pton(AF_INET, "239.77.2.1", &m.imr_multiaddr); m.imr_ifindex = i;
        if (setsockopt(u, IPPROTO_IP, IP_ADD_MEMBERSHIP, &m, sizeof m) != 0) return 10 + k;
        struct group_source_req g; memset(&g, 0, sizeof g);
        struct sockaddr_in a; memset(&a, 0, sizeof a); a.sin_family = AF_INET;
        a.sin_addr = m.imr_multiaddr; memcpy(&g.gsr_group, &a, sizeof a);
        inet_pton(AF_INET, "192.0.2.9", &a.sin_addr); memcpy(&g.gsr_source, &a, sizeof a);
        g.gsr_interface = i;
        if (setsockopt(u, IPPROTO_IP, MCAST_BLOCK_SOURCE, &g, sizeof g) != 0) return 20 + k;
        if (setsockopt(u, IPPROTO_IP, IP_ADD_MEMBERSHIP, &m, sizeof m) != -1 || errno != EADDRINUSE) return 30 + k;
        if (nl_link(s, RTM_DELLINK, 0, i, 0, 0, 0, NULL, NULL) != 0) return 4;
    }
    return 0;
}
static void mcgone(void) {
    fflush(stdout);
    pid_t k = fork();
    if (k == 0) _exit(mcgone_body());
    int st = 0; waitpid(k, &st, 0);
    if (st) printf("  multicast membership: status %#x\n", st);
    CHECK("a multicast membership ends with its interface", k > 0 && st == 0);
}

static int addrcheck_body(void) {
    int bad = 0;
#define A(name, cond) do { if (cond) printf("PASS %s\n", name); else { bad++; printf("FAIL %s\n", name); } } while (0)
    static const unsigned char group[6] = { 1, 0, 0x5e, 0, 0, 1 }, zero[6], all[6] = { 255, 255, 255, 255, 255, 255 },
                               good[6] = { 2, 0, 0, 0, 7, 1 };
    struct linfo was, now;
    alarm(30);
    if (unshare(CLONE_NEWUSER | CLONE_NEWNET) != 0) { printf("FAIL unshare\n"); return 1; }
    int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE), u = socket(AF_INET, SOCK_DGRAM, 0);
    A("addr veth create", nl_newlink_kind(s, "ac0", "veth", "ac1") == 0);
    int i0 = if_nametoindex("ac0"), i1 = if_nametoindex("ac1");
    A("addr veth up", i0 && i1 && nl_link(s, RTM_SETLINK, 0, i0, IFF_UP, IFF_UP, 0, NULL, NULL) == 0
      && nl_link(s, RTM_SETLINK, 0, i1, IFF_UP, IFF_UP, 0, NULL, NULL) == 0);
    get_link(s, i0, &was);
    A("addr link group refused", nl_link(s, RTM_SETLINK, 0, i0, 0, 0, 0, group, NULL) == EADDRNOTAVAIL);
    A("addr link broadcast refused", nl_link(s, RTM_SETLINK, 0, i0, 0, 0, 0, all, NULL) == EADDRNOTAVAIL);
    A("addr link zero refused", nl_link(s, RTM_SETLINK, 0, i0, 0, 0, 0, zero, NULL) == EADDRNOTAVAIL);
    get_link(s, i0, &now);
    A("addr link unchanged", was.found && now.found && !memcmp(was.mac, now.mac, 6));
    A("addr link set", nl_link(s, RTM_SETLINK, 0, i0, 0, 0, 0, good, NULL) == 0);
    get_link(s, i0, &now);
    A("addr link reads back", !memcmp(now.mac, good, 6));
    A("addr ipv4 set", nl_addr(s, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, i0, "10.80.0.1", 24) == 0);
    A("addr ipv4 group ioctl refused", sioc_addr(u, SIOCSIFADDR, "ac0", "224.0.0.1") == EINVAL);
    A("addr netmask with holes refused", sioc_addr(u, SIOCSIFNETMASK, "ac0", "255.0.255.0") == EINVAL);
    A("addr ipv4 group refused", nl_addr(s, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, i0, "224.0.0.1", 24) == EINVAL);
    A("addr ipv4 unchanged", has_addr(s, i0, "10.80.0.1") && !has_addr(s, i0, "224.0.0.1"));
    A("addr group gateway refused", nl_route(s, RTM_NEWROUTE, NLM_F_CREATE, "10.81.0.0", 24, "224.0.0.2", i0) != 0
      && !has_route(s, "10.81.0.0", 24, NULL));
    struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(9) };
    inet_pton(AF_INET, "10.80.0.2", &to.sin_addr);
    A("addr stack still sends", sendto(u, "x", 1, 0, (struct sockaddr *)&to, sizeof to) == 1);
    A("addr ioctl 0.0.0.0 removes", sioc_addr(u, SIOCSIFADDR, "ac0", "0.0.0.0") == 0 && !has_addr(s, i0, "10.80.0.1"));
#undef A
    return bad;
}
static int rtnlev_body(void) {
    int bad = 0;
#define E(name, cond) do { if (cond) printf("PASS %s\n", name); else { bad++; printf("FAIL %s (errno %d)\n", name, errno); } } while (0)
    alarm(30);
    if (unshare(CLONE_NEWUSER | CLONE_NEWNET) != 0) { printf("FAIL unshare\n"); return 1; }
    int sub = nl_subscribe(1, RTMGRP_LINK | RTMGRP_IPV4_IFADDR | RTMGRP_IPV4_ROUTE, 0);
    int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    if (sub < 0 || s < 0) { printf("FAIL rtnlev sockets\n"); return 1; }
    E("rtnlev veth create", nl_newlink_kind(s, "rev0", "veth", "rev1") == 0);
    int v0 = if_nametoindex("rev0"), v1 = if_nametoindex("rev1");
    drain_ev(sub);
    E("rtnlev veth NEWLINK both ends at return", v0 && v1 && has_ev(RTM_NEWLINK, v0, 0, 0) && has_ev(RTM_NEWLINK, v1, 0, 0));
    E("rtnlev veth up", nl_link(s, RTM_SETLINK, 0, v0, IFF_UP, IFF_UP, 0, NULL, NULL) == 0);
    drain_ev(sub);
    E("rtnlev veth NEWLINK up at return", has_ev(RTM_NEWLINK, v0, IFF_UP, IFF_UP));
    E("rtnlev newaddr", nl_addr(s, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, v0, "10.77.0.1", 24) == 0);
    drain_ev(sub);
    E("rtnlev NEWADDR at return", has_ev(RTM_NEWADDR, v0, 0, 0));
    E("rtnlev newroute", nl_route(s, RTM_NEWROUTE, NLM_F_CREATE, "10.78.0.0", 24, "10.77.0.2", v0) == 0);
    drain_ev(sub);
    E("rtnlev NEWROUTE at return", has_ev(RTM_NEWROUTE, 0, 0, 0));
    E("rtnlev delroute", nl_route(s, RTM_DELROUTE, 0, "10.78.0.0", 24, "10.77.0.2", v0) == 0);
    drain_ev(sub);
    E("rtnlev DELROUTE at return", has_ev(RTM_DELROUTE, 0, 0, 0));
    E("rtnlev deladdr", nl_addr(s, RTM_DELADDR, 0, v0, "10.77.0.1", 24) == 0);
    drain_ev(sub);
    E("rtnlev DELADDR at return", has_ev(RTM_DELADDR, v0, 0, 0));
    E("rtnlev bridge create", nl_newlink_kind(s, "rebr0", "bridge", NULL) == 0);
    int br = if_nametoindex("rebr0");
    drain_ev(sub);
    E("rtnlev bridge NEWLINK at return", br && has_ev(RTM_NEWLINK, br, 0, 0));
    E("rtnlev veth delete", nl_link(s, RTM_DELLINK, 0, v0, 0, 0, 0, NULL, NULL) == 0);
    drain_ev(sub);
    E("rtnlev veth DELLINK both ends at return", has_ev(RTM_DELLINK, v0, 0, 0) && has_ev(RTM_DELLINK, v1, 0, 0));
    drain_ev(sub);
    /* tap through TUNSETIFF and the SIOCSIF* ioctls */
    int tfd = open("/dev/net/tun", O_RDWR);
    struct ifreq ifr; memset(&ifr, 0, sizeof ifr);
    strcpy(ifr.ifr_name, "retap0"); ifr.ifr_flags = IFF_TAP | IFF_NO_PI;
    int tok = tfd >= 0 && ioctl(tfd, TUNSETIFF, &ifr) == 0;
    int ti = if_nametoindex("retap0");
    drain_ev(sub);
    E("rtnlev tap NEWLINK at TUNSETIFF return", tok && ti && has_ev(RTM_NEWLINK, ti, 0, 0));
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    memset(&ifr, 0, sizeof ifr);
    strcpy(ifr.ifr_name, "retap0");
    ifr.ifr_flags = IFF_UP;
    E("rtnlev SIOCSIFFLAGS up", ioctl(u, SIOCSIFFLAGS, &ifr) == 0);
    drain_ev(sub);
    E("rtnlev ioctl up NEWLINK at return", has_ev(RTM_NEWLINK, ti, IFF_UP, IFF_UP));
    memset(&ifr, 0, sizeof ifr);
    strcpy(ifr.ifr_name, "retap0");
    struct sockaddr_in *sin = (struct sockaddr_in *)&ifr.ifr_addr;
    sin->sin_family = AF_INET; inet_pton(AF_INET, "10.79.0.1", &sin->sin_addr);
    E("rtnlev SIOCSIFADDR", ioctl(u, SIOCSIFADDR, &ifr) == 0);
    drain_ev(sub);
    E("rtnlev ioctl NEWADDR at return", has_ev(RTM_NEWADDR, ti, 0, 0));
    memset(&ifr, 0, sizeof ifr);
    strcpy(ifr.ifr_name, "retap0");
    E("rtnlev SIOCSIFFLAGS down", ioctl(u, SIOCSIFFLAGS, &ifr) == 0);
    drain_ev(sub);
    E("rtnlev ioctl down NEWLINK at return", has_ev(RTM_NEWLINK, ti, IFF_UP, 0));
    close(tfd);
    drain_ev(sub);
    E("rtnlev tap DELLINK at close return", has_ev(RTM_DELLINK, ti, 0, 0));
    close(u); close(s); close(sub);
    return bad;
}

static void rtnl_write_tests(void) {
    nl_connect_test();
    fflush(stdout);
    pid_t c = fork();
    if (c == 0) { int bad = tap_cfg_body(); fflush(stdout); _exit(bad ? 1 : 0); }
    int st = 0; waitpid(c, &st, 0);
    CHECK("tap_cfg_netlink", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    fflush(stdout);
    c = fork();
    if (c == 0) { int bad = rtnlev_body(); fflush(stdout); _exit(bad ? 1 : 0); }
    waitpid(c, &st, 0);
    CHECK("rtnl_events_immediate", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    fflush(stdout);
    c = fork();
    if (c == 0) { int bad = addrcheck_body(); fflush(stdout); _exit(bad ? 1 : 0); }
    waitpid(c, &st, 0);
    CHECK("rtnl_address_checks", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    fflush(stdout);
    c = fork();
    if (c == 0) { int bad = bwrap_lo_body(); fflush(stdout); _exit(bad); }
    waitpid(c, &st, 0);
    CHECK("bwrap_lo_newaddr_newlink_pidns", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    if (WIFEXITED(st)) printf("  bwrap_lo rc=%d\n", WEXITSTATUS(st));
    fflush(stdout);
    c = fork();
    if (c == 0) { int bad = lo_second_body(); fflush(stdout); _exit(bad); }
    waitpid(c, &st, 0);
    if (WIFEXITED(st) && WEXITSTATUS(st)) printf("  lo_second rc=%d\n", WEXITSTATUS(st));
    CHECK("lo takes a second address", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    /* non-root in the init namespace: writes need CAP_NET_ADMIN */
    fflush(stdout);
    c = fork();
    if (c == 0) {
        int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
        if (setgid(1000) || setuid(1000)) _exit(2);
        int e = nl_route(s, RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, "192.168.99.0", 24, "10.0.2.2", 2);
        _exit(e == EPERM ? 0 : 1);
    }
    waitpid(c, &st, 0);
    CHECK("newroute_needs_cap", WIFEXITED(st) && WEXITSTATUS(st) == 0);
}


/* ---- IPv6 (design-ipv6 L6) ---- */
static int nl_addr6f(int s, int type, int flags, int idx, const char *ip, int plen, int ifaf) {
    struct ifaddrmsg a; memset(&a, 0, sizeof a);
    a.ifa_family = AF_INET6; a.ifa_prefixlen = plen; a.ifa_index = idx; a.ifa_flags = ifaf;
    struct in6_addr in; inet_pton(AF_INET6, ip, &in);
    struct nlb m; nl_begin(&m, type, flags, &a, sizeof a);
    nl_attr(&m, IFA_LOCAL, &in, 16);
    nl_attr(&m, IFA_ADDRESS, &in, 16);
    return nl_do(s, &m);
}
static int nl_addr6(int s, int type, int flags, int idx, const char *ip, int plen) {
    return nl_addr6f(s, type, flags, idx, ip, plen, IFA_F_NODAD);
}
/* Find an address in an AF_INET6 dump (idx 0 = any): returns scope+1, or 0. */
static int find_addr6(int s, int idx, const char *ip, int plen, int fam) {
    static char b[16384];
    int n = dump_fam(s, RTM_GETADDR, 20, fam, b, sizeof b), found = 0;
    struct in6_addr want; inet_pton(AF_INET6, ip, &want);
    for (struct nlmsghdr *h = (struct nlmsghdr *)b; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
        if (h->nlmsg_type != RTM_NEWADDR) continue;
        struct ifaddrmsg *a = NLMSG_DATA(h);
        if (a->ifa_family != AF_INET6 || (idx && (int)a->ifa_index != idx) || a->ifa_prefixlen != plen) continue;
        int al = IFA_PAYLOAD(h);
        for (struct rtattr *r = IFA_RTA(a); RTA_OK(r, al); r = RTA_NEXT(r, al))
            if (r->rta_type == IFA_ADDRESS && !memcmp(RTA_DATA(r), &want, 16)) found = a->ifa_scope + 1;
    }
    return found;
}
static int nl_route6(int s, int type, int flags, const char *dst, int plen, const char *gw, int oif) {
    struct rtmsg r; memset(&r, 0, sizeof r);
    r.rtm_family = AF_INET6; r.rtm_dst_len = plen; r.rtm_table = RT_TABLE_MAIN;
    r.rtm_protocol = RTPROT_BOOT; r.rtm_scope = RT_SCOPE_UNIVERSE; r.rtm_type = RTN_UNICAST;
    struct nlb m; nl_begin(&m, type, flags, &r, sizeof r);
    struct in6_addr in;
    inet_pton(AF_INET6, dst, &in); nl_attr(&m, RTA_DST, &in, 16);
    if (gw) { inet_pton(AF_INET6, gw, &in); nl_attr(&m, RTA_GATEWAY, &in, 16); }
    if (oif) nl_attr(&m, RTA_OIF, &oif, 4);
    return nl_do(s, &m);
}
/* RTM_GETROUTE for dst: 0 if answered (oif/gw filled), else the positive errno. */
static int get_route6(int s, const char *dst, int *oif, struct in6_addr *gw, int *has_gw) {
    struct rtmsg r; memset(&r, 0, sizeof r);
    r.rtm_family = AF_INET6; r.rtm_dst_len = 128;
    struct nlb m; nl_begin(&m, RTM_GETROUTE, 0, &r, sizeof r);
    struct in6_addr in; inet_pton(AF_INET6, dst, &in); nl_attr(&m, RTA_DST, &in, 16);
    ((struct nlmsghdr *)m.b)->nlmsg_len = m.len;
    if (send(s, m.b, m.len, 0) != m.len) return -1;
    char rb[2048];
    ssize_t n = recv(s, rb, sizeof rb, 0);
    struct nlmsghdr *h = (struct nlmsghdr *)rb;
    if (n < (ssize_t)NLMSG_HDRLEN) return -1;
    if (h->nlmsg_type == NLMSG_ERROR) return -((struct nlmsgerr *)NLMSG_DATA(h))->error;
    if (h->nlmsg_type != RTM_NEWROUTE) return -1;
    struct rtmsg *rt = NLMSG_DATA(h);
    int al = RTM_PAYLOAD(h); *oif = 0; *has_gw = 0;
    for (struct rtattr *a = RTM_RTA(rt); RTA_OK(a, al); a = RTA_NEXT(a, al)) {
        if (a->rta_type == RTA_OIF) memcpy(oif, RTA_DATA(a), 4);
        if (a->rta_type == RTA_GATEWAY) { memcpy(gw, RTA_DATA(a), 16); *has_gw = 1; }
    }
    return 0;
}
static int in_dump6(int s, const char *dst, int plen) {
    static char b[16384];
    int n = dump_fam(s, RTM_GETROUTE, 21, AF_INET6, b, sizeof b), found = 0;
    struct in6_addr d; inet_pton(AF_INET6, dst, &d);
    for (struct nlmsghdr *h = (struct nlmsghdr *)b; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
        if (h->nlmsg_type != RTM_NEWROUTE) continue;
        struct rtmsg *r = NLMSG_DATA(h);
        if (r->rtm_family != AF_INET6 || r->rtm_dst_len != plen) continue;
        int al = RTM_PAYLOAD(h);
        for (struct rtattr *a = RTM_RTA(r); RTA_OK(a, al); a = RTA_NEXT(a, al))
            if (a->rta_type == RTA_DST && !memcmp(RTA_DATA(a), &d, 16)) found = 1;
    }
    return found;
}
/* The default router in /proc/net/ipv6_route as text; 0 when none. */
static int proc_router6(char *out, int cap) {
    FILE *f = fopen("/proc/net/ipv6_route", "r");
    if (!f) return 0;
    char l[256]; int ok = 0;
    while (fgets(l, sizeof l, f)) {
        char dst[40], src[40], nh[40]; unsigned dl, sl;
        if (sscanf(l, "%32s %x %32s %x %32s", dst, &dl, src, &sl, nh) == 5 && dl == 0
            && strcmp(dst, "00000000000000000000000000000000") == 0 && strcmp(nh, "00000000000000000000000000000000") != 0) {
            snprintf(out, cap, "%s", nh); ok = 1; break;
        }
    }
    fclose(f);
    return ok;
}
static int proc_has(const char *file, const char *needle) {
    FILE *f = fopen(file, "r");
    if (!f) return 0;
    char l[512]; int ok = 0;
    while (fgets(l, sizeof l, f)) if (strstr(l, needle)) ok = 1;
    fclose(f);
    return ok;
}

/* Wait up to ~3 s on a multicast subscriber for a notification of `type`
 * (RTM_NEWADDR/DELADDR: IFA_ADDRESS == addr; RTM_NEWROUTE/DELROUTE: RTA_DST
 * == addr, rtm_dst_len == plen). Returns 1 when seen. */
static int wait_ntf6(int sub, int type, const char *addr, int plen) {
    struct in6_addr want; inet_pton(AF_INET6, addr, &want);
    for (int round = 0; round < 8; round++) {
        struct pollfd pf = { .fd = sub, .events = POLLIN };
        if (poll(&pf, 1, 400) <= 0) continue;
        static char b[8192];
        int n = recv(sub, b, sizeof b, MSG_DONTWAIT);
        for (struct nlmsghdr *h = (struct nlmsghdr *)b; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
            if (h->nlmsg_type != type || (h->nlmsg_flags & NLM_F_MULTI)) continue;
            int isaddr = type == RTM_NEWADDR || type == RTM_DELADDR;
            struct rtattr *r; int al; unsigned char fam, plen_;
            if (isaddr) { struct ifaddrmsg *a = NLMSG_DATA(h); fam = a->ifa_family; plen_ = a->ifa_prefixlen; r = IFA_RTA(a); al = IFA_PAYLOAD(h); }
            else { struct rtmsg *m = NLMSG_DATA(h); fam = m->rtm_family; plen_ = m->rtm_dst_len; r = RTM_RTA(m); al = RTM_PAYLOAD(h); }
            if (fam != AF_INET6 || plen_ != plen) continue;
            for (; RTA_OK(r, al); r = RTA_NEXT(r, al))
                if (r->rta_type == (isaddr ? IFA_ADDRESS : RTA_DST) && !memcmp(RTA_DATA(r), &want, 16)) return 1;
        }
    }
    return 0;
}

static int nl_subscribe(int by_bind, unsigned grpmask, int grpnum) {
    int sub = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE);
    struct sockaddr_nl sn = { .nl_family = AF_NETLINK, .nl_groups = by_bind ? grpmask : 0 };
    if (bind(sub, (struct sockaddr *)&sn, sizeof sn) < 0) { close(sub); return -1; }
    if (!by_bind && setsockopt(sub, SOL_NETLINK, NETLINK_ADD_MEMBERSHIP, &grpnum, sizeof grpnum) < 0) { close(sub); return -1; }
    return sub;
}

/* RTM_NEWLINK dump carries IFLA_AF_SPEC { AF_INET6 { FLAGS, ADDR_GEN_MODE } }. */
static void link_afspec_test(int s) {
    static char b[16384];
    int n = dump_fam(s, RTM_GETLINK, 31, AF_UNSPEC, b, sizeof b), seen = 0, bad = 0;
    for (struct nlmsghdr *h = (struct nlmsghdr *)b; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
        if (h->nlmsg_type != RTM_NEWLINK) continue;
        struct ifinfomsg *i = NLMSG_DATA(h);
        int al = IFLA_PAYLOAD(h), ok = 0;
        for (struct rtattr *r = IFLA_RTA(i); RTA_OK(r, al); r = RTA_NEXT(r, al)) {
            if ((r->rta_type & 0x3fff) != IFLA_AF_SPEC) continue;
            int sl = RTA_PAYLOAD(r);
            for (struct rtattr *q = RTA_DATA(r); RTA_OK(q, sl); q = RTA_NEXT(q, sl)) {
                if ((q->rta_type & 0x3fff) != AF_INET6) continue;
                int fl = 0, gm = 0, il = RTA_PAYLOAD(q);
                for (struct rtattr *t = RTA_DATA(q); RTA_OK(t, il); t = RTA_NEXT(t, il)) {
                    if (t->rta_type == IFLA_INET6_FLAGS && RTA_PAYLOAD(t) == 4) fl = 1;
                    if (t->rta_type == IFLA_INET6_ADDR_GEN_MODE && RTA_PAYLOAD(t) == 1) gm = 1;
                }
                ok = fl && gm;
            }
        }
        seen++; if (!ok) bad++;
    }
    CHECK("newlink IFLA_AF_SPEC AF_INET6 flags + addr_gen_mode on every link", seen >= 2 && bad == 0);
}

static int slurp(const char *cmd, char *out, int cap) {
    FILE *f = popen(cmd, "r");
    if (!f) return -1;
    int n = fread(out, 1, cap - 1, f);
    out[n > 0 ? n : 0] = 0;
    return pclose(f);
}

/* busybox `ip -6 addr` / `ip -6 route` read our dumps: output must be sane. */
static void busybox_ip6_tests(int eth, int have_router) {
    static char o[8192];
    if (slurp("busybox.static ip -6 addr show 2>&1", o, sizeof o) != 0 || !strstr(o, "inet6")) {
        printf("SKIP busybox ip -6 (not in image)\n");
        return;
    }
    CHECK("busybox ip -6 addr: lo ::1/128 scope host", strstr(o, "inet6 ::1/128 scope host") != NULL);
    CHECK("busybox ip -6 addr: no v4 lines", strstr(o, "inet 127.0.0.1") == NULL);
    if (!eth) return;
    CHECK("busybox ip -6 addr: eth0 fe80:: /64 scope link", strstr(o, "inet6 fe80::") != NULL && strstr(o, "/64 scope link") != NULL);
    int rc = slurp("busybox.static ip -6 route show 2>&1", o, sizeof o);
    CHECK("busybox ip -6 route: fe80::/64 dev eth0", rc == 0 && strstr(o, "fe80::/64 dev eth0") != NULL);
    if (have_router) CHECK("busybox ip -6 route: default via", strstr(o, "default via ") != NULL);
}

static void v6_tests(void) {
    int s = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE);
    int eth = if_nametoindex("eth0");
    CHECK("getaddr6_dump lo ::1/128 host", find_addr6(s, 1, "::1", 128, AF_INET6) == RT_SCOPE_HOST + 1);
    if (eth) {
        struct in6_addr ll; memset(&ll, 0, 16);
        CHECK("getaddr6_dump fe80 on eth0 scope link", ({ static char b[16384]; int n = dump_fam(s, RTM_GETADDR, 22, AF_INET6, b, sizeof b), f = 0;
            for (struct nlmsghdr *h = (struct nlmsghdr *)b; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
                if (h->nlmsg_type != RTM_NEWADDR) continue;
                struct ifaddrmsg *a = NLMSG_DATA(h);
                int al = IFA_PAYLOAD(h);
                for (struct rtattr *r = IFA_RTA(a); RTA_OK(r, al); r = RTA_NEXT(r, al))
                    if (r->rta_type == IFA_ADDRESS && a->ifa_index == (unsigned)eth && a->ifa_prefixlen == 64
                        && a->ifa_scope == RT_SCOPE_LINK && ((unsigned char *)RTA_DATA(r))[0] == 0xfe) f = 1;
            } f; }));
        CHECK("getaddr6 AF_UNSPEC dump has both families", find_addr6(s, 1, "::1", 128, AF_UNSPEC) != 0);
    }
    struct ifaddrs *ifa, *p; int saw6 = 0;
    if (getifaddrs(&ifa) == 0) {
        for (p = ifa; p; p = p->ifa_next) if (p->ifa_addr && p->ifa_addr->sa_family == AF_INET6) saw6 = 1;
        freeifaddrs(ifa);
    }
    CHECK("getifaddrs6 returns AF_INET6 entries", saw6);

    /* newaddr6: add, bind succeeds, dump shows; delete, bind EADDRNOTAVAIL */
    struct sockaddr_in6 sa; memset(&sa, 0, sizeof sa);
    sa.sin6_family = AF_INET6; inet_pton(AF_INET6, "2001:db8:1::5", &sa.sin6_addr);
    int b0 = socket(AF_INET6, SOCK_DGRAM, 0);
    CHECK("newaddr6 bind before: EADDRNOTAVAIL", bind(b0, (struct sockaddr *)&sa, sizeof sa) < 0 && errno == EADDRNOTAVAIL);
    close(b0);
    CHECK("newaddr6 add", nl_addr6(s, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, 1, "2001:db8:1::5", 64) == 0);
    int b1 = socket(AF_INET6, SOCK_DGRAM, 0);
    CHECK("newaddr6 bind succeeds", bind(b1, (struct sockaddr *)&sa, sizeof sa) == 0);
    close(b1);
    CHECK("newaddr6 dump shows it", find_addr6(s, 1, "2001:db8:1::5", 64, AF_INET6) != 0);
    CHECK("newaddr6 EEXIST", nl_addr6(s, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, 1, "2001:db8:1::5", 64) == EEXIST);
    CHECK("newaddr6 ENODEV", nl_addr6(s, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, 999, "2001:db8:1::6", 64) == ENODEV);
    CHECK("deladdr6", nl_addr6(s, RTM_DELADDR, 0, 1, "2001:db8:1::5", 64) == 0);
    CHECK("deladdr6 again EADDRNOTAVAIL", nl_addr6(s, RTM_DELADDR, 0, 1, "2001:db8:1::5", 64) == EADDRNOTAVAIL);
    int b2 = socket(AF_INET6, SOCK_DGRAM, 0);
    CHECK("deladdr6 bind EADDRNOTAVAIL", bind(b2, (struct sockaddr *)&sa, sizeof sa) < 0 && errno == EADDRNOTAVAIL);
    close(b2);

    link_afspec_test(s);
    char nh[40];
    {   /* RTNLGRP_IPV6_IFADDR notifications, joined by bind mask and by ADD_MEMBERSHIP */
        int sb = nl_subscribe(1, RTMGRP_IPV6_IFADDR, 0), sm = nl_subscribe(0, 0, RTNLGRP_IPV6_IFADDR);
        int sr = nl_subscribe(1, RTMGRP_IPV6_ROUTE, 0);
        CHECK("rtnlgrp ipv6 subscribe", sb >= 0 && sm >= 0 && sr >= 0);
        nl_addr6(s, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, 1, "2001:db8:1::7", 64);
        CHECK("rtnlgrp ifaddr NEWADDR (bind mask)", wait_ntf6(sb, RTM_NEWADDR, "2001:db8:1::7", 64));
        CHECK("rtnlgrp ifaddr NEWADDR (ADD_MEMBERSHIP)", wait_ntf6(sm, RTM_NEWADDR, "2001:db8:1::7", 64));
        nl_addr6(s, RTM_DELADDR, 0, 1, "2001:db8:1::7", 64);
        CHECK("rtnlgrp ifaddr DELADDR", wait_ntf6(sb, RTM_DELADDR, "2001:db8:1::7", 64));
        struct pollfd pf = { .fd = sr, .events = POLLIN };
        CHECK("rtnlgrp route group gets no addr events", poll(&pf, 1, 100) == 0);
        close(sb); close(sm);
        if (eth) {   /* DAD: NEWADDR carries IFA_F_TENTATIVE first, then again once permanent */
            int st = nl_subscribe(1, RTMGRP_IPV6_IFADDR, 0);
            struct in6_addr d6; inet_pton(AF_INET6, "2001:db8:1::9", &d6);
            nl_addr6f(s, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, eth, "2001:db8:1::9", 64, 0);
            char dv[16] = "";
            int dad = proc_has("/proc/sys/net/ipv6/conf/eth0/accept_dad", "1") && !proc_has("/proc/sys/net/ipv6/conf/eth0/dad_transmits", "0");
            unsigned f1 = 0;
            struct nm t = { .type = RTM_NEWADDR, .idx = eth, .fam = AF_INET6, .addr = &d6, .alen = 16, .plen = 64, .seen_fl = &f1 };
            int got1 = st >= 0 && wait_nm(st, &t);
            CHECK("static v6 NEWADDR notified on eth0", got1);
            if (dad) {
                CHECK("NEWADDR announced with IFA_F_TENTATIVE (DAD on)", got1 && (f1 & IFA_F_TENTATIVE_));
                struct nm p = t; p.seen_fl = NULL; p.flagmask = IFA_F_TENTATIVE_; p.flagval = 0;
                CHECK("NEWADDR again once DAD passed (no TENTATIVE)", wait_nm(st, &p));
            }
            (void)dv;
            nl_addr6(s, RTM_DELADDR, 0, eth, "2001:db8:1::9", 64);
            close(st);
            unsigned f6 = 0;
            CHECK("IFLA_INET6_FLAGS eth0 has IF_READY (non-tentative link-local)", link_inet6_flags(s, eth, &f6) && (f6 & IF_READY));
            CHECK("IFLA_INET6_FLAGS eth0 has IF_RS_SENT (router solicitation went out)", (f6 & IF_RS_SENT_) != 0);
            if (proc_router6(nh, sizeof nh)) CHECK("IFLA_INET6_FLAGS eth0 has IF_RA_RCVD after an RA", (f6 & IF_RA_RCVD_) != 0);
        }
        if (eth && proc_router6(nh, sizeof nh)) {
            struct in6_addr wg; for (int i = 0; i < 16; i++) { unsigned v; sscanf(nh + 2 * i, "%2x", &v); ((unsigned char *)&wg)[i] = v; }
            char gs[64]; inet_ntop(AF_INET6, &wg, gs, sizeof gs);
            nl_route6(s, RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, "2001:db8:3::", 64, gs, eth);
            CHECK("rtnlgrp route NEWROUTE", wait_ntf6(sr, RTM_NEWROUTE, "2001:db8:3::", 64));
            nl_route6(s, RTM_DELROUTE, 0, "2001:db8:3::", 64, gs, eth);
            CHECK("rtnlgrp route DELROUTE", wait_ntf6(sr, RTM_DELROUTE, "2001:db8:3::", 64));
        }
        close(sr);
    }
    busybox_ip6_tests(eth, eth && proc_router6(nh, sizeof nh));

    /* routes: discover the router, never hardcode it */
    int have = eth && proc_router6(nh, sizeof nh);
    struct in6_addr gw, want; int oif, hg;
    if (have) {
        for (int i = 0; i < 16; i++) { unsigned v; sscanf(nh + 2 * i, "%2x", &v); ((unsigned char *)&want)[i] = v; }
        CHECK("route6_get global via router on eth0", get_route6(s, "2001:db8:ffff::3", &oif, &gw, &hg) == 0
              && oif == eth && hg && !memcmp(&gw, &want, 16));
        char gs[64]; inet_ntop(AF_INET6, &want, gs, sizeof gs);
        CHECK("newroute6 add", nl_route6(s, RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, "2001:db8:2::", 64, gs, eth) == 0);
        CHECK("newroute6 in dump", in_dump6(s, "2001:db8:2::", 64));
        CHECK("newroute6 GETROUTE picks it", get_route6(s, "2001:db8:2::9", &oif, &gw, &hg) == 0 && oif == eth && hg);
        CHECK("newroute6 EEXIST", nl_route6(s, RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, "2001:db8:2::", 64, gs, eth) == EEXIST);
        CHECK("delroute6", nl_route6(s, RTM_DELROUTE, 0, "2001:db8:2::", 64, gs, eth) == 0);
        CHECK("delroute6 gone", !in_dump6(s, "2001:db8:2::", 64));
    } else {
        CHECK("route6_get no router: ENETUNREACH", get_route6(s, "2001:db8:ffff::3", &oif, &gw, &hg) == ENETUNREACH);
    }
    CHECK("route6_get ::1 via lo", get_route6(s, "::1", &oif, &gw, &hg) == 0 && oif == 1);
    close(s);

    /* proc_tcp6: a [::1] listener is in tcp6, not tcp */
    int l = socket(AF_INET6, SOCK_STREAM, 0);
    struct sockaddr_in6 lo6; memset(&lo6, 0, sizeof lo6);
    lo6.sin6_family = AF_INET6; lo6.sin6_addr = in6addr_loopback; lo6.sin6_port = htons(20611);
    CHECK("proc_tcp6 listen", bind(l, (struct sockaddr *)&lo6, sizeof lo6) == 0 && listen(l, 1) == 0);
    CHECK("proc_tcp6 listed in tcp6", proc_has("/proc/net/tcp6", "00000000000000000000000001000000:5083 00000000000000000000000000000000:0000 0A"));
    CHECK("proc_tcp6 not in tcp", !proc_has("/proc/net/tcp", ":5083 "));
    close(l);
    int u = socket(AF_INET6, SOCK_DGRAM, 0);
    lo6.sin6_port = htons(20612);
    CHECK("proc_udp6 bind", bind(u, (struct sockaddr *)&lo6, sizeof lo6) == 0);
    CHECK("proc_udp6 listed in udp6", proc_has("/proc/net/udp6", "00000000000000000000000001000000:5084 "));
    CHECK("proc_udp6 not in udp", !proc_has("/proc/net/udp", ":5084 "));
    close(u);
}

// The lengths and addresses of a message, as netlink_sendmsg, netlink_recvmsg
// and getsockname judge them.
static void msg_lengths(void) {
    int s = socket(AF_NETLINK, SOCK_RAW | SOCK_NONBLOCK, NETLINK_ROUTE);
    struct req r;
    memset(&r, 0, sizeof r);
    r.h.nlmsg_len = sizeof r;
    r.h.nlmsg_type = RTM_GETLINK;
    r.h.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP;
    struct iovec v[2] = { { &r, 5 }, { (char *)&r + 5, sizeof r - 5 } };
    struct msghdr m;
    memset(&m, 0, sizeof m);
    m.msg_iov = v;
    m.msg_iovlen = 2;
    CHECK("sendmsg gathers a request", sendmsg(s, &m, 0) == (ssize_t)sizeof r);

    // A bad vector is refused before a datagram is taken.
    static char buf[16384];
    void *bad = (void *)-4096L;
    struct iovec rv = { bad, 4096 };
    struct msghdr rm;
    memset(&rm, 0, sizeof rm);
    rm.msg_iov = &rv;
    rm.msg_iovlen = 1;
    errno = 0;
    CHECK("recvmsg: bad iovec is EFAULT", recvmsg(s, &rm, 0) == -1 && errno == EFAULT);
    rv.iov_base = buf;
    rv.iov_len = sizeof buf;
    ssize_t n = recvmsg(s, &rm, 0);
    CHECK("recvmsg: the reply is still there", n > 0 && ((struct nlmsghdr *)buf)->nlmsg_type == RTM_NEWLINK);

    int small = 4096, got = 0;
    socklen_t gl = sizeof got;
    setsockopt(s, SOL_SOCKET, SO_SNDBUF, &small, sizeof small);
    getsockopt(s, SOL_SOCKET, SO_SNDBUF, &got, &gl);
    v[1].iov_base = buf;
    v[1].iov_len = got;
    errno = 0;
    CHECK("sendmsg over SO_SNDBUF is EMSGSIZE", sendmsg(s, &m, 0) == -1 && errno == EMSGSIZE);
    v[1].iov_len = (size_t)-1;
    errno = 0;
    CHECK("sendmsg: iovec beyond user memory", sendmsg(s, &m, 0) == -1 && (errno == EFAULT || errno == EINVAL));
    m.msg_iovlen = 1025;
    errno = 0;
    CHECK("sendmsg: too many iovecs is EMSGSIZE", sendmsg(s, &m, 0) == -1 && errno == EMSGSIZE);

    socklen_t l = sizeof(struct sockaddr_nl);
    errno = 0;
    CHECK("getsockname: bad address is EFAULT", getsockname(s, bad, &l) == -1 && errno == EFAULT);
    close(s);
}

/* Send `len` bytes at `q` and read answers until an error, the end of a dump, or a message that is no part of one.
 * Returns the number of messages with type `ty`; the first is copied to `first`; *err is the error, -1 without one. */
static int nl_ask(int s, void *q, int len, int ty, char *first, int cap, int *err) {
    static char buf[16384];
    struct pollfd p = { .fd = s, .events = POLLIN };
    int hits = 0;
    *err = -1;
    if (send(s, q, len, 0) != len) return -1;
    while (poll(&p, 1, 2000) > 0) {
        int n = recv(s, buf, sizeof buf, 0);
        for (struct nlmsghdr *h = (void *)buf; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
            if (h->nlmsg_type == NLMSG_ERROR) { *err = -((struct nlmsgerr *)NLMSG_DATA(h))->error; return hits; }
            if (h->nlmsg_type == NLMSG_DONE) return hits;
            if (h->nlmsg_type == ty && hits++ == 0) memcpy(first, h, (int)h->nlmsg_len < cap ? (int)h->nlmsg_len : cap);
            if (!(h->nlmsg_flags & NLM_F_MULTI)) return hits;
        }
    }
    return -1;
}
/* Does a line of what `cmd` prints have both `a` and `b`? The programs are those of the image (iproute2-ss, ethtool). */
static int tool_says(const char *cmd, const char *a, const char *b) {
    char line[1024], full[256], all[600] = "";
    snprintf(full, sizeof full, "PATH=/usr/sbin:/sbin:/usr/bin:/bin; %s 2>&1", cmd);
    fflush(stdout);
    FILE *f = popen(full, "r");
    int hit = 0;
    while (f && fgets(line, sizeof line, f)) {
        hit |= strstr(line, a) && strstr(line, b);
        strncat(all, line, sizeof all - strlen(all) - 1);
    }
    int rc = f ? pclose(f) : -1;
    if (!hit || rc) printf("# %s: rc %d: %s\n", cmd, rc, all);
    return hit && rc == 0;
}
/* NETLINK_GENERIC (16): the number of a family by its name. */
static void genl_tests(void) {
    struct { struct nlmsghdr h; unsigned char g[4]; unsigned short al, at; char name[12]; } q;
    char got[512] = "";
    int err, s = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, 16);
    CHECK("genl: socket", s >= 0);
    memset(&q, 0, sizeof q);
    q.h.nlmsg_len = sizeof q; q.h.nlmsg_type = 16; q.h.nlmsg_flags = NLM_F_REQUEST; q.g[0] = 3; q.g[1] = 1;
    q.al = 4 + 7; q.at = 2; strcpy(q.name, "nlctrl");
    CHECK("genl: nlctrl is a family", nl_ask(s, &q, sizeof q, 16, got, sizeof got, &err) == 1 && got[16] == 1 && !memcmp(got + 24, "nlctrl", 7));
    q.al = 4 + 8; strcpy(q.name, "no-such");
    CHECK("genl: an unknown family is ENOENT", nl_ask(s, &q, sizeof q, 16, got, sizeof got, &err) == 0 && err == ENOENT);
    q.h.nlmsg_flags |= NLM_F_DUMP;
    CHECK("genl: the families are listed", nl_ask(s, &q, sizeof q, 16, got, sizeof got, &err) >= 1 && err == -1);
    q.h.nlmsg_flags = NLM_F_REQUEST;
    q.al = 4 + 8; strcpy(q.name, "ethtool");
    int id = nl_ask(s, &q, sizeof q, 16, got, sizeof got, &err) == 1 ? *(unsigned short *)(got + 36) : 0;
    CHECK("genl: ethtool is a family", id > 16);
    /* ETHTOOL_MSG_LINKSTATE_GET (6) with a header (1) that names (2) the link; the answer has the state in attribute 2. */
    struct { struct nlmsghdr h; unsigned char g[4]; unsigned short hl, ht, nl, nt; char name[4]; } e;
    memset(&e, 0, sizeof e);
    e.h.nlmsg_len = sizeof e; e.h.nlmsg_type = id; e.h.nlmsg_flags = NLM_F_REQUEST; e.g[0] = 6; e.g[1] = 1;
    e.hl = 4 + 8; e.ht = 0x8001; e.nl = 4 + 3; e.nt = 2; strcpy(e.name, "lo");
    memset(got, 0, sizeof got);
    int n = nl_ask(s, &e, sizeof e, id, got, sizeof got, &err), up = -1;
    if (n == 1 && got[16] == 6) {
        int o = 20, end = ((struct nlmsghdr *)got)->nlmsg_len;
        while (o + 5 <= end && *(unsigned short *)(got + o) >= 4) {
            if (*(unsigned short *)(got + o + 2) == 2) up = got[o + 4];
            o += (*(unsigned short *)(got + o) + 3) & ~3;
        }
    }
    CHECK("genl: ethtool says that lo is up", up == 1);
    strcpy(e.name, "zz");
    CHECK("genl: and that an unknown link is ENODEV", nl_ask(s, &e, sizeof e, id, got, sizeof got, &err) == 0 && err == ENODEV);
    CHECK("genl: the ethtool program shows the link of lo", tool_says("ethtool lo", "Link detected", "yes"));
    close(s);
}
/* NETLINK_SOCK_DIAG (4): what ss reads. struct inet_diag_req_v2 and unix_diag_req by their bytes. */
static unsigned char diag_ext; /* idiag_ext of the next requests */
static int diag_ask(int s, int fam, int proto, unsigned states, unsigned short port, char *first, int cap) {
    struct { struct nlmsghdr h; unsigned char fam, proto, ext, pad; unsigned states; unsigned char id[48]; } q;
    int err;
    memset(&q, 0, sizeof q);
    q.h.nlmsg_len = sizeof q; q.h.nlmsg_type = 20; q.h.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP;
    q.fam = fam; q.proto = proto; q.ext = diag_ext; q.states = states;
    q.id[0] = port >> 8; q.id[1] = port & 255;
    int n = nl_ask(s, &q, sizeof q, 20, first, cap, &err);
    return err == -1 ? n : -err;
}
/* Answers nobody reads: about as many wait as fit into the receive buffer, then a receive says ENOBUFS once. */
static void rcvbuf_tests(void) {
    static char buf[65536];
    int s = socket(AF_NETLINK, SOCK_RAW | SOCK_NONBLOCK, NETLINK_ROUTE), small = 8192, lost = 0;
    struct sockaddr_nl to = { .nl_family = AF_NETLINK };
    struct req r;
    memset(&r, 0, sizeof r);
    r.h.nlmsg_len = sizeof r;
    r.h.nlmsg_type = RTM_GETLINK;
    r.h.nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP;
    int ok = s >= 0 && setsockopt(s, SOL_SOCKET, SO_RCVBUF, &small, sizeof small) == 0;
    for (int i = 0; i < 500; i++) ok = ok && sendto(s, &r, sizeof r, 0, (void *)&to, sizeof to) == (ssize_t)sizeof r;
    CHECK("rcvbuf: 500 requests without a read", ok);
    long bytes = 0;
    for (;;) {
        ssize_t n = recv(s, buf, sizeof buf, 0);
        if (n > 0) bytes += n; else if (n < 0 && errno == ENOBUFS && !lost) lost = 1; else break;
    }
    char msg[80];
    snprintf(msg, sizeof msg, "rcvbuf: the rest is lost, and said to be (%ld bytes came)", bytes);
    CHECK(msg, lost && bytes > 0 && bytes < 4 * small);
    CHECK("rcvbuf: then it answers again", dump_fam(s, RTM_GETLINK, 78, AF_UNSPEC, buf, sizeof buf) > 0);
    close(s);
}
static void sockdiag_tests(void) {
    char got[512];
    int s = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, 4), on = 1;
    CHECK("sock_diag: socket", s >= 0);
    int l = socket(AF_INET, SOCK_STREAM, 0), c = socket(AF_INET, SOCK_STREAM, 0), u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(5093), .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &on, sizeof on);
    CHECK("sock_diag: test sockets", bind(l, (void *)&a, sizeof a) == 0 && listen(l, 2) == 0 && connect(c, (void *)&a, sizeof a) == 0 && bind(u, (void *)&a, sizeof a) == 0);
    memset(got, 0, sizeof got);
    CHECK("sock_diag: one listener on the port", diag_ask(s, AF_INET, 6, 1 << 10, 5093, got, sizeof got) == 1
          && got[16] == AF_INET && got[17] == 10 && !memcmp(got + 24, "\x7f\0\0\1", 4) && *(unsigned *)(got + 80) == geteuid());
    CHECK("sock_diag: and its connection", diag_ask(s, AF_INET, 6, 1 << 1, 0, got, sizeof got) >= 1);
    diag_ext = 2; /* INET_DIAG_INFO: struct tcp_info, which begins with the state */
    memset(got, 0, sizeof got);
    CHECK("sock_diag: with the details of the connection", diag_ask(s, AF_INET, 6, 1 << 1, 0, got, sizeof got) >= 1
          && *(unsigned short *)(got + 88) >= 4 + 104 && *(unsigned short *)(got + 90) == 2 && got[92] == 1 && *(unsigned *)(got + 92 + 16) > 0);
    diag_ext = 0;
    int sp[2] = { -1, -1 };
    struct stat s0, s1;
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sp) == 0 && fstat(sp[0], &s0) == 0 && fstat(sp[1], &s1) == 0) {
        struct { struct nlmsghdr h; unsigned char fam, proto; unsigned short pad; unsigned states, ino, show, cookie[2]; } q;
        int err;
        memset(&q, 0, sizeof q);
        q.h.nlmsg_len = sizeof q; q.h.nlmsg_type = 20; q.h.nlmsg_flags = NLM_F_REQUEST;
        q.fam = AF_UNIX; q.states = ~0u; q.ino = s0.st_ino; q.show = 4 /* UDIAG_SHOW_PEER */; q.cookie[0] = q.cookie[1] = ~0u;
        memset(got, 0, sizeof got);
        CHECK("sock_diag: a unix socket has its peer", nl_ask(s, &q, sizeof q, 20, got, sizeof got, &err) == 1
              && *(unsigned short *)(got + 34) == 2 && *(unsigned *)(got + 36) == (unsigned)s1.st_ino);
        char i0[24], i1[24];
        snprintf(i0, sizeof i0, " %lu", (unsigned long)s0.st_ino); snprintf(i1, sizeof i1, " %lu", (unsigned long)s1.st_ino);
        CHECK("sock_diag: ss shows both ends of a unix pair", tool_says("ss -Hxan", i0, i1));
    } else CHECK("sock_diag: socketpair", 0);
    CHECK("sock_diag: ss shows the listener", tool_says("ss -Htln 'sport = :5093'", "LISTEN", "127.0.0.1:5093"));
    CHECK("sock_diag: ss shows the details of the connection", tool_says("ss -Htin state established 'dport = :5093'", "mss:", "rtt:"));
    CHECK("sock_diag: ss shows the UDP socket", tool_says("ss -Huan 'sport = :5093'", "UNCONN", "127.0.0.1:5093"));
    close(sp[0]); close(sp[1]);
    CHECK("sock_diag: UDP", diag_ask(s, AF_INET, 17, 1 << 7, 5093, got, sizeof got) == 1);
    int w = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    if (w >= 0) {
        a.sin_port = 0;
        CHECK("sock_diag: a connected raw socket has its peer", connect(w, (void *)&a, sizeof a) == 0
              && diag_ask(s, AF_INET, 255, 1 << 1, 1, got, sizeof got) >= 1 && got[17] == 1 && !memcmp(got + 40, "\x7f\0\0\1", 4));
        close(w);
    }
    CHECK("sock_diag: no such port", diag_ask(s, AF_INET, 6, ~0u, 5094, got, sizeof got) == 0);
    CHECK("sock_diag: an unknown family is ENOENT", diag_ask(s, 99, 6, ~0u, 0, got, sizeof got) == -ENOENT);
    pid_t p = fork();
    if (p == 0) {
        if (unshare(CLONE_NEWNET) != 0) _exit(2);
        int t = socket(AF_NETLINK, SOCK_RAW, 4);
        _exit(diag_ask(t, AF_INET, 6, ~0u, 5093, got, sizeof got) == 0 && diag_ask(s, AF_INET, 6, 1 << 10, 5093, got, sizeof got) == 1 ? 0 : 1);
    }
    int st = -1;
    waitpid(p, &st, 0);
    CHECK("sock_diag: a namespace sees its own sockets", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    close(l); close(c); close(u); close(s);
}

/* The value of column `col` of the table `name` in a file like /proc/net/snmp, -1 without it. */
static long long snmp_val(const char *file, const char *name, const char *col) {
    FILE *f = fopen(file, "r");
    char h[2048], v[2048];
    long long got = -1;
    while (f && got < 0 && fgets(h, sizeof h, f) && fgets(v, sizeof v, f)) {
        char *a, *b, *x = strtok_r(h, " \n", &a), *y = strtok_r(v, " \n", &b);
        if (!x || strncmp(x, name, strlen(name)) || x[strlen(name)] != ':') continue;
        while ((x = strtok_r(NULL, " \n", &a)) && (y = strtok_r(NULL, " \n", &b))) if (!strcmp(x, col)) got = atoll(y);
    }
    if (f) fclose(f);
    return got;
}
static void counter_tests(void) {
    const char *snmp = "/proc/net/snmp";
    long long in = snmp_val(snmp, "Udp", "InDatagrams"), out = snmp_val(snmp, "Udp", "OutDatagrams"), no = snmp_val(snmp, "Udp", "NoPorts"),
              act = snmp_val(snmp, "Tcp", "ActiveOpens"), seg = snmp_val(snmp, "Tcp", "OutSegs"), rcv = snmp_val(snmp, "Ip", "InReceives");
    CHECK("snmp: the tables are there", in >= 0 && out >= 0 && no >= 0 && act >= 0 && seg >= 0 && rcv >= 0 && snmp_val(snmp, "Tcp", "RetransSegs") >= 0);
    CHECK("netstat: TcpExt is there", snmp_val("/proc/net/netstat", "TcpExt", "TCPTimeouts") >= 0);
    int u = socket(AF_INET, SOCK_DGRAM, 0), l = socket(AF_INET, SOCK_STREAM, 0), c = socket(AF_INET, SOCK_STREAM, 0), on = 1;
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(5095), .sin_addr.s_addr = htonl(INADDR_LOOPBACK) }, b = a;
    struct pollfd p = { .fd = u, .events = POLLIN };
    b.sin_port = htons(5096);
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &on, sizeof on);
    int ok = bind(u, (void *)&a, sizeof a) == 0 && bind(l, (void *)&a, sizeof a) == 0 && listen(l, 2) == 0;
    for (int i = 0; i < 5; i++) ok = ok && sendto(u, "x", 1, 0, (void *)&a, sizeof a) == 1;
    ok = ok && poll(&p, 1, 2000) == 1 && connect(c, (void *)&a, sizeof a) == 0 && sendto(u, "x", 1, 0, (void *)&b, sizeof b) == 1;
    usleep(200000);
    CHECK("snmp: test traffic", ok);
    CHECK("snmp: datagrams are counted", snmp_val(snmp, "Udp", "InDatagrams") >= in + 5 && snmp_val(snmp, "Udp", "OutDatagrams") >= out + 6);
    CHECK("snmp: and those to no port", snmp_val(snmp, "Udp", "NoPorts") >= no + 1);
    CHECK("snmp: a connection is counted", snmp_val(snmp, "Tcp", "ActiveOpens") >= act + 1 && snmp_val(snmp, "Tcp", "OutSegs") >= seg + 2 && snmp_val(snmp, "Tcp", "CurrEstab") >= 1);
    CHECK("snmp: packets are counted", snmp_val(snmp, "Ip", "InReceives") >= rcv + 8);
    CHECK("snmp6 and sockstat are there", proc_has("/proc/net/snmp6", "Ip6InReceives") && proc_has("/proc/net/sockstat", "TCP: inuse ") && proc_has("/proc/net/sockstat6", "TCP6: inuse "));
    close(u); close(l); close(c);
    CHECK("arp: the header is there", proc_has("/proc/net/arp", "IP address       HW type     Flags"));
}
/* Two namespaces on a veth pair: each knows the other after a ping of its datagrams. */
static int neigh_body(void) {
    static char buf[16384];
    if (unshare(CLONE_NEWNET) != 0) return 2;
    int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    if (nl_newlink_kind(s, "na0", "veth", "nb0") != 0) return 3;
    int ia = if_nametoindex("na0"), ib = if_nametoindex("nb0");
    int go[2], up[2];
    if (pipe(go) || pipe(up)) return 4;
    pid_t p = fork();
    char ch = 0;
    if (p == 0) {
        if (unshare(CLONE_NEWNET) != 0 || write(up[1], &ch, 1) != 1 || read(go[0], &ch, 1) != 1) _exit(1);
        int t = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE), i = if_nametoindex("nb0");
        if (nl_addr(t, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, i, "10.96.0.2", 24) || nl_link(t, RTM_NEWLINK, 0, i, IFF_UP, IFF_UP, 0, NULL, NULL)) _exit(1);
        if (write(up[1], &ch, 1) != 1) _exit(1);
        read(go[0], &ch, 1);
        _exit(0);
    }
    if (read(up[0], &ch, 1) != 1) return 5;
    struct ifinfomsg li;
    memset(&li, 0, sizeof li);
    li.ifi_index = ib;
    struct nlb m;
    nl_begin(&m, RTM_NEWLINK, 0, &li, sizeof li);
    nl_attr(&m, 19 /* IFLA_NET_NS_PID */, &p, 4);
    if (nl_do(s, &m) != 0 || write(go[1], &ch, 1) != 1 || read(up[0], &ch, 1) != 1) return 6;
    if (nl_addr(s, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, ia, "10.96.0.1", 24) || nl_link(s, RTM_NEWLINK, 0, ia, IFF_UP, IFF_UP, 0, NULL, NULL)) return 7;
    int u = socket(AF_INET, SOCK_DGRAM, 0), found = 0;
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(9) };
    inet_pton(AF_INET, "10.96.0.2", &a.sin_addr);
    for (int k = 0; k < 30 && !found; k++) {
        sendto(u, "x", 1, 0, (void *)&a, sizeof a);
        usleep(100000);
        int n = dump_fam(s, 30 /* RTM_GETNEIGH */, 77, AF_INET, buf, sizeof buf);
        for (struct nlmsghdr *h = (void *)buf; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
            unsigned char *b = NLMSG_DATA(h);   /* struct ndmsg, then NDA_DST and NDA_LLADDR */
            if (h->nlmsg_type == 28 && h->nlmsg_len >= 16 + 12 + 8 + 12 && *(int *)(b + 4) == ia && !memcmp(b + 16, &a.sin_addr, 4)) found = 1;
        }
    }
    int arp = proc_has("/proc/net/arp", "10.96.0.2");
    if (write(go[1], &ch, 1) != 1) return 8;
    waitpid(p, NULL, 0);
    return !found ? 9 : !arp ? 10 : 0;
}
/* A dummy interface, or with `low` the VLAN `id` on that interface. */
static int nl_newplain(int s, const char *name, int low, int id) {
    struct ifinfomsg i; memset(&i, 0, sizeof i);
    struct nlb m; nl_begin(&m, RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL, &i, sizeof i);
    nl_attr(&m, IFLA_IFNAME, name, strlen(name) + 1);
    char li[128], dat[32];
    unsigned short v = id;
    memset(li, 0, sizeof li);
    memset(dat, 0, sizeof dat);
    const char *kind = low ? "vlan" : "dummy";
    int lo = nest_put(li, 0, IFLA_INFO_KIND, kind, strlen(kind) + 1);
    if (low) {
        nl_attr(&m, 5 /* IFLA_LINK */, &low, 4);
        lo = nest_put(li, lo, IFLA_INFO_DATA, dat, nest_put(dat, 0, 1 /* IFLA_VLAN_ID */, &v, 2));
    }
    nl_attr(&m, IFLA_LINKINFO, li, lo);
    return nl_do(s, &m);
}
static int up_with(int s, const char *name, const char *ip) {
    int i = if_nametoindex(name);
    return !i || (ip && nl_addr(s, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, i, ip, 24)) || nl_link(s, RTM_NEWLINK, 0, i, IFF_UP, IFF_UP, 0, NULL, NULL);
}
static int mac_of(const char *name, unsigned char *mac) {
    struct ifreq r;
    memset(&r, 0, sizeof r);
    strcpy(r.ifr_name, name);
    int s = socket(AF_INET, SOCK_DGRAM, 0), e = ioctl(s, SIOCGIFHWADDR, &r);
    close(s);
    memcpy(mac, r.ifr_hwaddr.sa_data, 6);
    return e;
}
/* A datagram with a priority tag (VLAN id 0) from 10.95.0.1 on `ifi` to `mac`, port 7095 of 10.95.0.2: is it echoed? */
static int prio_echo(int ifi, const unsigned char *mac) {
    unsigned char f[14 + 4 + 20 + 8 + 4] = { 0 }, *ip = f + 18, *u = ip + 20;
    memcpy(f, mac, 6);
    if (mac_of("va0", f + 6)) return 0;
    memcpy(f + 12, "\x81\0\x60\0\x08\0", 6);
    memcpy(ip, "\x45\0\0\x20\0\x01\0\0\x40\x11\0\0\x0a\x5f\0\x01\x0a\x5f\0\x02", 20);
    unsigned sum = 0;
    for (int i = 0; i < 20; i += 2) sum += ip[i] << 8 | ip[i + 1];
    sum = ~((sum & 0xffff) + (sum >> 16));
    ip[10] = sum >> 8; ip[11] = sum;
    memcpy(u, "\x1e\x61\x1b\xb7\0\x0c\0\0prio", 12); /* 7777 to 7095, no checksum */
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(7777) };
    struct sockaddr_ll l = { .sll_family = AF_PACKET, .sll_ifindex = ifi, .sll_halen = 6, .sll_protocol = htons(0x8100) };
    memcpy(l.sll_addr, mac, 6);
    struct pollfd p = { .fd = socket(AF_INET, SOCK_DGRAM, 0), .events = POLLIN };
    int raw = socket(AF_PACKET, SOCK_RAW, 0), got = 0;
    char b[8];
    if (raw >= 0 && bind(p.fd, (void *)&a, sizeof a) == 0)
        for (int i = 0; i < 10 && !got; i++) {
            sendto(raw, f, sizeof f, 0, (void *)&l, sizeof l);
            got = poll(&p, 1, 300) == 1 && recv(p.fd, b, sizeof b, 0) == 4 && !memcmp(b, "prio", 4);
        }
    close(raw); close(p.fd);
    return got;
}
/* VLANs 10 and 20 on both ends of a veth pair, the other end in its own namespace. */
static int vlan_body(void) {
    if (unshare(CLONE_NEWNET) != 0) return 2;
    int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE), go[2], up[2];
    char ch = 0, b[8] = { 0 };
    if (nl_newplain(s, "du0", 0, 0) || up_with(s, "du0", "10.94.0.1")) return 3;
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET };
    inet_pton(AF_INET, "10.94.0.1", &a.sin_addr);
    if (bind(u, (void *)&a, sizeof a)) return 4;                  /* its address is one of this host */
    close(u);
    if (nl_newlink_kind(s, "va0", "veth", "vb0") || pipe(go) || pipe(up)) return 5;
    int ia = if_nametoindex("va0"), ib = if_nametoindex("vb0");
    unsigned char mac[6];
    if (mac_of("vb0", mac)) return 5;
    pid_t p = fork();
    if (p == 0) {
        if (unshare(CLONE_NEWNET) != 0 || write(up[1], &ch, 1) != 1 || read(go[0], &ch, 1) != 1) _exit(1);
        int t = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE), low = if_nametoindex("vb0");
        if (nl_newplain(t, "vb0.10", low, 10) || nl_newplain(t, "vb0.20", low, 20)) _exit(1);
        if (up_with(t, "vb0", "10.95.0.2") || up_with(t, "vb0.10", "10.95.10.2") || up_with(t, "vb0.20", "10.95.20.2")) _exit(1);
        int r = socket(AF_INET, SOCK_DGRAM, 0);
        struct sockaddr_in m = { .sin_family = AF_INET, .sin_port = htons(7095) };
        if (bind(r, (void *)&m, sizeof m) || write(up[1], &ch, 1) != 1) _exit(1);
        for (;;) {
            struct sockaddr_in f; socklen_t fl = sizeof f; char q[8];
            ssize_t n = recvfrom(r, q, sizeof q, 0, (void *)&f, &fl);
            if (n > 0) sendto(r, q, n, 0, (void *)&f, fl);
        }
    }
    struct ifinfomsg li;
    memset(&li, 0, sizeof li);
    li.ifi_index = ib;
    struct nlb m;
    nl_begin(&m, RTM_NEWLINK, 0, &li, sizeof li);
    nl_attr(&m, 19 /* IFLA_NET_NS_PID */, &p, 4);
    int rc = 0;
    if (read(up[0], &ch, 1) != 1 || nl_do(s, &m) || write(go[1], &ch, 1) != 1 || read(up[0], &ch, 1) != 1) rc = 6;
    if (!rc && (nl_newplain(s, "va0.10", ia, 10) || nl_newplain(s, "va0.20", ia, 20))) rc = 7;
    if (!rc && !nl_newplain(s, "again", ia, 10)) rc = 8;          /* one of each id */
    if (!rc && !nl_newplain(s, "far", ia, 4095)) rc = 9;
    if (!rc && (up_with(s, "va0", "10.95.0.1") || up_with(s, "va0.10", "10.95.10.1") || up_with(s, "va0.20", "10.95.20.1"))) rc = 10;
    const char *to[] = { "10.95.10.2", "10.95.20.2" };
    for (int k = 0; k < 2 && !rc; k++) {
        struct pollfd pf = { .fd = socket(AF_INET, SOCK_DGRAM, 0), .events = POLLIN };
        struct sockaddr_in d = { .sin_family = AF_INET, .sin_port = htons(7095) };
        inet_pton(AF_INET, to[k], &d.sin_addr);
        rc = 11 + k;
        for (int i = 0; i < 20 && rc; i++) {
            sendto(pf.fd, "vlan", 4, 0, (void *)&d, sizeof d);
            if (poll(&pf, 1, 300) == 1 && recv(pf.fd, b, 4, 0) == 4 && !memcmp(b, "vlan", 4)) rc = 0;
        }
        close(pf.fd);
    }
    if (!rc && !prio_echo(ia, mac)) rc = 15;
    /* A VLAN goes with the namespace it was moved to, and its id is free again soon. */
    if (!rc) {
        pid_t q = fork();
        if (q == 0) { if (unshare(CLONE_NEWNET) != 0 || write(up[1], &ch, 1) != 1) _exit(1); pause(); _exit(0); }
        if (nl_newplain(s, "va0.30", ia, 30) || read(up[0], &ch, 1) != 1) rc = 16;
        li.ifi_index = if_nametoindex("va0.30");
        nl_begin(&m, RTM_NEWLINK, 0, &li, sizeof li);
        nl_attr(&m, 19 /* IFLA_NET_NS_PID */, &q, 4);
        if (!rc && (nl_do(s, &m) || if_nametoindex("va0.30") || !nl_newplain(s, "va0.30", ia, 30))) rc = 17;
        kill(q, SIGKILL);
        waitpid(q, NULL, 0);
        int e = 1;
        for (int i = 0; i < 15 && e && !rc; i++) { e = nl_newplain(s, "va0.30", ia, 30); if (e) usleep(100000); }
        if (!rc && e) rc = 18;
    }
    kill(p, SIGKILL);
    waitpid(p, NULL, 0);
    /* The lower interface takes its VLANs along; the peer's end may be gone with its namespace already. */
    struct ifinfomsg di;
    memset(&di, 0, sizeof di);
    di.ifi_index = ia;
    nl_begin(&m, RTM_DELLINK, 0, &di, sizeof di);
    nl_do(s, &m);
    for (int i = 0; i < 50 && !rc && if_nametoindex("va0"); i++) usleep(100000);
    if (!rc && (if_nametoindex("va0") || if_nametoindex("va0.10") || if_nametoindex("va0.20"))) rc = 13;
    if (!rc && !if_nametoindex("du0")) rc = 14;
    return rc;
}
static void vlan_tests(void) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) _exit(vlan_body());
    int st = -1;
    waitpid(p, &st, 0);
    char msg[80];
    snprintf(msg, sizeof msg, "dummy and vlan links (exit %d)", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    CHECK(msg, WIFEXITED(st) && WEXITSTATUS(st) == 0);
}
/* A link of `kind` with the options `dat`; `low` is the interface below, if any. */
static int nl_newover(int s, const char *name, const char *kind, int low, const char *dat, int dl) {
    struct ifinfomsg i; memset(&i, 0, sizeof i);
    struct nlb m; nl_begin(&m, RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL, &i, sizeof i);
    nl_attr(&m, IFLA_IFNAME, name, strlen(name) + 1);
    if (low) nl_attr(&m, 5 /* IFLA_LINK */, &low, 4);
    char li[192];
    memset(li, 0, sizeof li);
    int lo = nest_put(li, 0, IFLA_INFO_KIND, kind, strlen(kind) + 1);
    lo = nest_put(li, lo, IFLA_INFO_DATA, dat, dl);
    nl_attr(&m, IFLA_LINKINFO, li, lo);
    return nl_do(s, &m);
}
static int nl_newmacvlan(int s, const char *name, int low, int mode) {
    char dat[32];
    memset(dat, 0, sizeof dat);
    return nl_newover(s, name, "macvlan", low, dat, nest_put(dat, 0, 1 /* IFLA_MACVLAN_MODE */, &mode, 4));
}
static int nl_newvxlan(int s, const char *name, int low, int vni, const char *remote) {
    char dat[96];
    unsigned short port = htons(4789);
    struct in_addr to;
    inet_pton(AF_INET, remote, &to);
    memset(dat, 0, sizeof dat);
    int n = nest_put(dat, 0, 1 /* IFLA_VXLAN_ID */, &vni, 4);
    n = nest_put(dat, n, 2 /* IFLA_VXLAN_GROUP */, &to, 4);
    n = nest_put(dat, n, 3 /* IFLA_VXLAN_LINK */, &low, 4);
    n = nest_put(dat, n, 15 /* IFLA_VXLAN_PORT */, &port, 2);
    return nl_newover(s, name, "vxlan", 0, dat, n);
}
/* Give back what comes to port 7095, for ever. */
static void echo7095(int up) {
    int r = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in m = { .sin_family = AF_INET, .sin_port = htons(7095) };
    if (bind(r, (void *)&m, sizeof m) || write(up, "", 1) != 1) _exit(1);
    for (;;) {
        static char q[2000];
        struct sockaddr_in f; socklen_t fl = sizeof f;
        ssize_t n = recvfrom(r, q, sizeof q, 0, (void *)&f, &fl);
        if (n > 0) sendto(r, q, n, 0, (void *)&f, fl);
    }
}
/* `len` bytes to port 7095 of `ip` come back. */
static int echoed(const char *ip, int len) {
    static char a[2000], b[2000];
    struct pollfd p = { .fd = socket(AF_INET, SOCK_DGRAM, 0), .events = POLLIN };
    struct sockaddr_in d = { .sin_family = AF_INET, .sin_port = htons(7095) };
    inet_pton(AF_INET, ip, &d.sin_addr);
    for (int i = 0; i < len; i++) a[i] = i * 7 + len;
    int ok = 0;
    for (int i = 0; i < 20 && !ok; i++) {
        sendto(p.fd, a, len, 0, (void *)&d, sizeof d);
        ok = poll(&p, 1, 300) == 1 && recv(p.fd, b, sizeof b, 0) == len && !memcmp(a, b, len);
    }
    close(p.fd);
    return ok;
}
static int to_ns(int s, const char *name, pid_t p) {
    struct ifinfomsg li;
    memset(&li, 0, sizeof li);
    li.ifi_index = if_nametoindex(name);
    struct nlb m;
    nl_begin(&m, RTM_NEWLINK, 0, &li, sizeof li);
    nl_attr(&m, 19 /* IFLA_NET_NS_PID */, &p, 4);
    return nl_do(s, &m);
}
/* A socket bound to UDP port `port`, or the negated errno. */
static int udp_on(int port) {
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(port) };
    if (bind(u, (void *)&a, sizeof a) == 0) return u;
    int e = errno;
    close(u);
    return -e;
}
static int nl_dellink_name(int s, const char *name) {
    struct ifinfomsg i; memset(&i, 0, sizeof i);
    struct nlb m; nl_begin(&m, RTM_DELLINK, 0, &i, sizeof i);
    nl_attr(&m, IFLA_IFNAME, name, strlen(name) + 1);
    return nl_do(s, &m);
}
static int nl_set(int s, const char *name, int mtu, const unsigned char *mac) {
    return nl_link(s, RTM_NEWLINK, 0, if_nametoindex(name), 0, 0, mtu, mac, NULL);
}
/* A VXLAN link and its UDP port: one owner at a time, also when the link is deleted while it is made. */
static int vxport_body(void) {
    if (unshare(CLONE_NEWNET) != 0) return 2;
    int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE), low, u;
    if (nl_newplain(s, "rd0", 0, 0) || up_with(s, "rd0", "10.90.0.1") || !(low = if_nametoindex("rd0"))) return 3;
    if ((u = udp_on(4789)) < 0) return 4;
    if (nl_newvxlan(s, "rv0", low, 7, "10.90.0.2") != EADDRINUSE || if_nametoindex("rv0")) return 5;
    close(u);
    if (nl_newvxlan(s, "rv0", low, 7, "10.90.0.2")) return 6;
    if (udp_on(4789) != -EADDRINUSE) return 7;
    if ((u = udp_on(4790)) < 0) return 8;
    close(u);
    if (nl_dellink_name(s, "rv0") || (u = udp_on(4789)) < 0) return 9;
    close(u);
    pid_t p[2];
    for (int k = 0; k < 2; k++) if ((p[k] = fork()) == 0) {
        int t = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
        for (;;) nl_dellink_name(t, "rv0");
    }
    int bad = 0;
    for (int i = 0; i < 300 && !bad; i++) {
        int e = nl_newvxlan(s, "rv0", low, 7, "10.90.0.2");
        if (e && e != ENODEV && e != EEXIST) bad = 10;
    }
    for (int k = 0; k < 2; k++) { kill(p[k], SIGKILL); waitpid(p[k], NULL, 0); }
    if (if_nametoindex("rv0")) nl_dellink_name(s, "rv0");
    if (!bad && (u = udp_on(4789)) < 0) bad = 11;                  /* none of them left its port behind */
    return bad;
}
/* Two delete one link: one of them does it, the other finds none, and a link that is made meanwhile stays. */
static int twodel_body(void) {
    if (unshare(CLONE_NEWNET) != 0) return 2;
    int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE), go[2][2], ans[2], bad = 0;
    pid_t p[2];
    if (pipe(ans)) return 3;
    for (int k = 0; k < 2; k++) {
        if (pipe(go[k])) return 3;
        if ((p[k] = fork()) == 0) {
            int t = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
            struct ifinfomsg i; memset(&i, 0, sizeof i);
            while (read(go[k][0], &i.ifi_index, sizeof i.ifi_index) == sizeof i.ifi_index) {
                struct nlb m; nl_begin(&m, RTM_DELLINK, 0, &i, sizeof i);
                int e = nl_do(t, &m);
                if (write(ans[1], &e, sizeof e) != sizeof e) break;
            }
            _exit(0);
        }
    }
    int u = -1;
    for (int n = 0; n < 200 && !bad; n++) {
        if (n & 1 ? nl_newlink_kind(s, "td0", "veth", "td1") : nl_newplain(s, "td0", 0, 0)) { bad = 4; break; }
        int idx[2] = { if_nametoindex("td0"), n & 1 ? if_nametoindex("td1") : if_nametoindex("td0") }, e[2];
        for (int k = 0; k < 2; k++) if (write(go[k][1], &idx[k], sizeof idx[k]) != sizeof idx[k]) bad = 5;
        if (nl_newplain(s, "keep", 0, 0) || up_with(s, "keep", "10.89.0.1")) bad = 6;
        struct pollfd w = { .fd = ans[0], .events = POLLIN };
        for (int k = 0; k < 2 && !bad; k++) if (poll(&w, 1, 10000) != 1 || read(ans[0], &e[k], sizeof e[k]) != sizeof e[k]) bad = 7;
        if (!bad && !((e[0] == 0 && e[1] == ENODEV) || (e[0] == ENODEV && e[1] == 0))) bad = 8;
        if (!bad && (if_nametoindex("td0") || if_nametoindex("td1") || !if_nametoindex("keep"))) bad = 9;
        /* The new link's stack works. */
        struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(7096) };
        inet_pton(AF_INET, "10.89.0.1", &a.sin_addr);
        struct pollfd q = { .fd = u = socket(AF_INET, SOCK_DGRAM, 0), .events = POLLIN };
        if (!bad && (bind(u, (void *)&a, sizeof a) || sendto(u, "x", 1, 0, (void *)&a, sizeof a) != 1 || poll(&q, 1, 3000) != 1)) bad = 10;
        close(u);
        if (nl_dellink_name(s, "keep") && !bad) bad = 11;
    }
    for (int k = 0; k < 2; k++) { kill(p[k], SIGKILL); waitpid(p[k], NULL, 0); }
    return bad;
}
/* MACVLAN and VXLAN links on a veth pair. The other end is in the namespace of `p`, a MACVLAN link beside ours in that of `q`. */
static int over_body(void) {
    if (unshare(CLONE_NEWNET) != 0) return 2;
    int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE), go[2], up[2], go2[2];
    char ch = 0;
    unsigned char m1[6], m2[6];
    if (pipe(go) || pipe(go2) || pipe(up) || nl_newlink_kind(s, "oa0", "veth", "ob0")) return 3;
    pid_t p = fork();
    if (p == 0) {
        if (unshare(CLONE_NEWNET) != 0 || write(up[1], &ch, 1) != 1 || read(go[0], &ch, 1) != 1) _exit(1);
        int t = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
        if (up_with(t, "ob0", "10.92.0.2") || nl_addr(t, RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, if_nametoindex("ob0"), "10.93.0.2", 24)) _exit(1);
        if (nl_newvxlan(t, "vx0", if_nametoindex("ob0"), 42, "10.92.0.1") || up_with(t, "vx0", "10.91.0.2")) _exit(1);
        echo7095(up[1]);
    }
    if (read(up[0], &ch, 1) != 1) return 4;
    pid_t q = fork();
    if (q == 0) {
        if (unshare(CLONE_NEWNET) != 0 || write(up[1], &ch, 1) != 1 || read(go2[0], &ch, 1) != 1) _exit(1);
        int t = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
        if (up_with(t, "mv2", "10.93.0.3")) _exit(1);
        echo7095(up[1]);
    }
    int rc = 0, low = if_nametoindex("oa0");
    if (read(up[0], &ch, 1) != 1 || to_ns(s, "ob0", p) || write(go[1], &ch, 1) != 1 || up_with(s, "oa0", "10.92.0.1")) rc = 5;
    struct pollfd w = { .fd = up[0], .events = POLLIN };
    if (!rc && (poll(&w, 1, 10000) != 1 || read(up[0], &ch, 1) != 1)) rc = 6;
    if (!rc && (nl_newmacvlan(s, "mv1", low, 4) || nl_newmacvlan(s, "mv2", low, 4))) rc = 7;
    if (!rc && (mac_of("mv1", m1) || mac_of("mv2", m2) || !memcmp(m1, m2, 6))) rc = 8;
    if (!rc && (!nl_newmacvlan(s, "bad", low, 3) || !nl_newmacvlan(s, "bad", if_nametoindex("mv1"), 4))) rc = 9;
    /* A change of address: not to that of the interface below or of the link beside it. */
    unsigned char m0[6], m3[6] = { 2, 0, 0, 0x5e, 0, 0x77 };
    if (!rc && (mac_of("oa0", m0) || nl_set(s, "mv1", 0, m0) != EADDRINUSE || nl_set(s, "mv1", 0, m2) != EADDRINUSE)) rc = 21;
    if (!rc && (nl_set(s, "mv1", 0, m1) || nl_set(s, "mv1", 0, m3) || mac_of("mv1", m1) || memcmp(m1, m3, 6))) rc = 22;
    if (!rc && (to_ns(s, "mv2", q) || write(go2[1], &ch, 1) != 1 || up_with(s, "mv1", "10.93.0.1"))) rc = 10;
    if (!rc && (poll(&w, 1, 10000) != 1 || read(up[0], &ch, 1) != 1)) rc = 11;
    if (!rc && !echoed("10.93.0.2", 100)) rc = 12;                 /* out of the interface below */
    if (!rc && !echoed("10.93.0.3", 100)) rc = 13;                 /* the one beside it */
    if (!rc && nl_newvxlan(s, "vx0", low, 42, "10.92.0.2")) rc = 14;
    if (!rc && !nl_newvxlan(s, "vx1", low, 42, "10.92.0.2")) rc = 15; /* one of each number */
    if (!rc && (nl_newvxlan(s, "vx1", low, 43, "10.92.0.2") || up_with(s, "vx0", "10.91.0.1"))) rc = 16;
    struct ifreq r;
    memset(&r, 0, sizeof r);
    strcpy(r.ifr_name, "vx0");
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    if (!rc && (ioctl(u, SIOCGIFMTU, &r) || r.ifr_mtu != 1450)) rc = 17;
    close(u);
    if (!rc && (!echoed("10.91.0.2", 100) || !echoed("10.91.0.2", 1400))) rc = 18;
    if (!rc && (nl_set(s, "mv1", 1501, NULL) != EINVAL || nl_set(s, "vx0", 1451, NULL) != EINVAL)) rc = 23;
    /* One link of the two on the port goes, the other works on. */
    struct ifinfomsg di;
    memset(&di, 0, sizeof di);
    di.ifi_index = if_nametoindex("vx1");
    struct nlb m;
    nl_begin(&m, RTM_DELLINK, 0, &di, sizeof di);
    if (!rc && (nl_do(s, &m) || if_nametoindex("vx1") || !echoed("10.91.0.2", 100))) rc = 19;
    /* A smaller MTU below makes that of the MACVLAN link smaller. */
    strcpy(r.ifr_name, "mv1");
    u = socket(AF_INET, SOCK_DGRAM, 0);
    if (!rc && (nl_set(s, "oa0", 1300, NULL) || ioctl(u, SIOCGIFMTU, &r) || r.ifr_mtu != 1300)) rc = 24;
    close(u);
    kill(p, SIGKILL); kill(q, SIGKILL);
    waitpid(p, NULL, 0); waitpid(q, NULL, 0);
    /* They go with the interface below; that may be gone with its peer already. */
    di.ifi_index = low;
    nl_begin(&m, RTM_DELLINK, 0, &di, sizeof di);
    nl_do(s, &m);
    for (int i = 0; i < 50 && !rc && if_nametoindex("oa0"); i++) usleep(100000);
    if (!rc && (if_nametoindex("oa0") || if_nametoindex("mv1") || if_nametoindex("vx0"))) rc = 20;
    return rc;
}
static void in_child(int (*body)(void), const char *what) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) _exit(body());
    int st = -1;
    waitpid(p, &st, 0);
    char msg[96];
    snprintf(msg, sizeof msg, "%s (exit %d)", what, WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    CHECK(msg, WIFEXITED(st) && WEXITSTATUS(st) == 0);
}
/* ip rule add to 192.0.2.0/24 lookup 100 pref 50, or its deletion. */
static int nl_rule(int s, int type, int action) {
    unsigned char h[12] = { AF_INET, 24, 0, 0, 100, 0, 0, action };   /* struct fib_rule_hdr */
    struct nlb m; nl_begin(&m, type, type == 32 ? NLM_F_CREATE | NLM_F_EXCL : 0, h, sizeof h);
    int prio = 50;
    struct in_addr in;
    inet_pton(AF_INET, "192.0.2.0", &in);
    nl_attr(&m, 1 /* FRA_DST */, &in, 4);
    nl_attr(&m, 6 /* FRA_PRIORITY */, &prio, 4);
    return nl_do(s, &m);
}
/* The address a new UDP socket gets towards `ip`, or the errno of connect as a small number. */
static unsigned src_to(const char *ip) {
    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(9) };
    socklen_t l = sizeof a;
    inet_pton(AF_INET, ip, &a.sin_addr);
    unsigned r = connect(u, (void *)&a, sizeof a) ? (unsigned)errno : getsockname(u, (void *)&a, &l) ? 0 : ntohl(a.sin_addr.s_addr);
    close(u);
    return r;
}
static int rule_body(void) {
    static char buf[16384];
    const unsigned a0 = 0x0a610001, a1 = 0x0a620001;   /* 10.97.0.1, 10.98.0.1 */
    if (unshare(CLONE_NEWNET) != 0) return 2;
    int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    if (nl_newplain(s, "d0", 0, 0) || nl_newplain(s, "d1", 0, 0) || up_with(s, "d0", "10.97.0.1") || up_with(s, "d1", "10.98.0.1")) return 3;
    if (nl_route(s, RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, NULL, 0, "10.97.0.2", if_nametoindex("d0"))) return 4;
    /* default via 10.98.0.2 dev d1 table 100 */
    struct rtmsg r; memset(&r, 0, sizeof r);
    r.rtm_family = AF_INET; r.rtm_table = 100; r.rtm_protocol = RTPROT_BOOT; r.rtm_type = RTN_UNICAST;
    struct nlb m; nl_begin(&m, RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, &r, sizeof r);
    struct in_addr in;
    int oif = if_nametoindex("d1");
    inet_pton(AF_INET, "10.98.0.2", &in);
    nl_attr(&m, RTA_GATEWAY, &in, 4);
    nl_attr(&m, RTA_OIF, &oif, 4);
    if (nl_do(s, &m) != 0) return 5;
    if (src_to("192.0.2.9") != a0) return 6;   /* no rule names the table yet */
    if (nl_rule(s, 32 /* RTM_NEWRULE */, 1 /* FR_ACT_TO_TBL */) != 0) return 7;
    if (nl_rule(s, 32, 1) != EEXIST) return 8;
    if (src_to("192.0.2.9") != a1 || src_to("198.51.100.9") != a0) return 9;
    int n = dump_fam(s, 34 /* RTM_GETRULE */, 78, AF_INET, buf, sizeof buf), rules = 0;
    for (struct nlmsghdr *h = (void *)buf; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) rules += h->nlmsg_type == 32;
    if (rules != 4) return 10;   /* local, this one, main, default */
    if (nl_rule(s, 33 /* RTM_DELRULE */, 1) != 0 || nl_rule(s, 33, 1) != ENOENT) return 11;
    if (src_to("192.0.2.9") != a0) return 12;
    if (nl_rule(s, 32, 7 /* FR_ACT_UNREACHABLE */) != 0) return 13;
    if (src_to("192.0.2.9") != ENETUNREACH || src_to("198.51.100.9") != a0) return 14;
    return 0;
}
static void over_tests(void) {
    in_child(rule_body, "policy rules and a second routing table");
    in_child(over_body, "macvlan and vxlan links");
    in_child(vxport_body, "vxlan: its UDP port has one owner");
    in_child(twodel_body, "a link that two delete goes once");
}
/* A tap whose program closes it goes, also while it is moved to another namespace. */
static int tap_move_body(void) {
    if (unshare(CLONE_NEWNET) != 0) return 2;
    int go[2], up[2], end[2], ans[2], left = -1;
    char ch = 0;
    if (pipe(go) || pipe(up) || pipe(end) || pipe(ans)) return 3;
    pid_t far = fork();
    if (far == 0) {     /* the other namespace: at the end, how many of the taps it still has */
        if (unshare(CLONE_NEWNET) != 0 || write(up[1], &ch, 1) != 1 || read(end[0], &ch, 1) != 1) _exit(1);
        int n = 0;
        for (int k = 0; k < 50; k++) {
            n = proc_has("/proc/net/dev", "mv0:") + proc_has("/proc/net/dev", "eth0:");
            if (!n) break;
            usleep(100000);
        }
        if (write(ans[1], &n, sizeof n) != sizeof n) _exit(1);
        _exit(0);
    }
    if (read(up[0], &ch, 1) != 1) return 4;
    pid_t mover = fork();
    if (mover == 0) {
        int s = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE), idx;
        while (read(go[0], &idx, sizeof idx) == sizeof idx && idx) {
            struct ifinfomsg i;
            memset(&i, 0, sizeof i);
            i.ifi_index = idx;
            struct nlb m;
            nl_begin(&m, RTM_NEWLINK, 0, &i, sizeof i);
            nl_attr(&m, 19 /* IFLA_NET_NS_PID */, &far, 4);
            nl_do(s, &m);
            if (write(up[1], &ch, 1) != 1) _exit(1);
        }
        _exit(0);
    }
    int bad = 0;
    for (int k = 0; k < 300 && !bad; k++) {
        int fd = open("/dev/net/tun", O_RDWR), idx;
        char ifr[40];
        memset(ifr, 0, sizeof ifr);
        strcpy(ifr, "mv0");
        *(short *)(ifr + 16) = 0x1002; /* IFF_TAP | IFF_NO_PI */
        if (fd < 0 || ioctl(fd, TUNSETIFF, ifr) != 0 || !(idx = if_nametoindex("mv0"))) { bad = 5; break; }
        if (write(go[1], &idx, sizeof idx) != sizeof idx) bad = 6;
        for (volatile int d = 0; d < k * 200; d++) { }
        close(fd);
        if (read(up[0], &ch, 1) != 1) bad = 7;
    }
    int stop = 0;
    if (write(go[1], &stop, sizeof stop) != sizeof stop) bad = 8;
    waitpid(mover, NULL, 0);
    if (write(end[1], &ch, 1) != 1 || read(ans[0], &left, sizeof left) != sizeof left) bad = 9;
    waitpid(far, NULL, 0);
    if (!bad && if_nametoindex("mv0")) bad = 10;
    return bad ? bad : left ? 11 : 0;
}
static void tap_move_tests(void) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) _exit(tap_move_body());
    int st = -1;
    waitpid(p, &st, 0);
    char msg[96];
    snprintf(msg, sizeof msg, "tap: closed while it is moved, it is gone from both namespaces (exit %d)", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    CHECK(msg, WIFEXITED(st) && WEXITSTATUS(st) == 0);
}
static void neigh_tests(void) {
    fflush(stdout);
    pid_t p = fork();
    if (p == 0) _exit(neigh_body());
    int st = -1;
    waitpid(p, &st, 0);
    char msg[80];
    snprintf(msg, sizeof msg, "neigh: a veth peer is listed (exit %d)", WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    CHECK(msg, WIFEXITED(st) && WEXITSTATUS(st) == 0);
}

int main(void) {
    genl_tests();
    rcvbuf_tests();
    sockdiag_tests();
    counter_tests();
    neigh_tests();
    tap_move_tests();
    vlan_tests();
    over_tests();
    rtnl_write_tests();
    nl_opener();
    mcgone();
    v6_tests();
    int s = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE);
    CHECK("socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE)", s >= 0);
    CHECK("other netlink protocol refused", socket(AF_NETLINK, SOCK_RAW, 99) < 0 && errno == EPROTONOSUPPORT);

    struct sockaddr_nl me = { .nl_family = AF_NETLINK };
    CHECK("bind", bind(s, (struct sockaddr *)&me, sizeof me) == 0);
    struct sockaddr_nl got;
    socklen_t gl = sizeof got;
    CHECK("getsockname", getsockname(s, (struct sockaddr *)&got, &gl) == 0 && gl == sizeof got
          && got.nl_family == AF_NETLINK && got.nl_pid != 0);

    struct pollfd p = { .fd = s, .events = POLLIN };
    CHECK("idle socket not readable", poll(&p, 1, 0) == 0);

    static char buf[16384];
    int n = dump(s, RTM_GETLINK, 11, buf, sizeof buf);
    CHECK("RTM_GETLINK dump", n > 0);
    int nlinks = 0, saw_lo = 0, saw_eth = 0, seq_ok = 1;
    for (struct nlmsghdr *h = (struct nlmsghdr *)buf; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
        if (h->nlmsg_seq != 11) seq_ok = 0;
        if (h->nlmsg_type != RTM_NEWLINK) continue;
        struct ifinfomsg *ifi = NLMSG_DATA(h);
        int len = IFLA_PAYLOAD(h);
        for (struct rtattr *a = IFLA_RTA(ifi); RTA_OK(a, len); a = RTA_NEXT(a, len)) {
            if (a->rta_type != IFLA_IFNAME) continue;
            nlinks++;
            if (!strcmp(RTA_DATA(a), "lo")) saw_lo = (ifi->ifi_flags & IFF_LOOPBACK) && (ifi->ifi_flags & IFF_UP);
            if (!strcmp(RTA_DATA(a), "eth0")) saw_eth = (ifi->ifi_flags & IFF_UP) != 0;
        }
    }
    CHECK("links: lo (loopback, up)", saw_lo);
    CHECK("links: eth0 (up)", saw_eth);
    CHECK("links: nlmsg_seq echoed", seq_ok && nlinks >= 2);

    n = dump(s, RTM_GETADDR, 12, buf, sizeof buf);
    CHECK("RTM_GETADDR dump", n > 0);
    int saw_lo4 = 0, eth_addr = 0;
    for (struct nlmsghdr *h = (struct nlmsghdr *)buf; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
        if (h->nlmsg_type != RTM_NEWADDR) continue;
        struct ifaddrmsg *ifa = NLMSG_DATA(h);
        int len = IFA_PAYLOAD(h);
        char label[IFNAMSIZ] = "";
        unsigned addr = 0;
        for (struct rtattr *a = IFA_RTA(ifa); RTA_OK(a, len); a = RTA_NEXT(a, len)) {
            if (a->rta_type == IFA_LABEL) strncpy(label, RTA_DATA(a), IFNAMSIZ - 1);
            if (a->rta_type == IFA_LOCAL) memcpy(&addr, RTA_DATA(a), 4);
        }
        if (ifa->ifa_family != AF_INET) continue;
        if (!strcmp(label, "lo") && addr == htonl(INADDR_LOOPBACK) && ifa->ifa_prefixlen == 8) saw_lo4 = 1;
        if (!strcmp(label, "eth0") && addr != 0 && ifa->ifa_prefixlen > 0) eth_addr = 1;
    }
    CHECK("addrs: lo 127.0.0.1/8", saw_lo4);
    CHECK("addrs: eth0 has an IPv4 address", eth_addr);

    // MSG_PEEK|MSG_TRUNC with a tiny buffer reports the real length (glibc).
    struct req r = { .h = { .nlmsg_len = sizeof r, .nlmsg_type = RTM_GETADDR,
                            .nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP, .nlmsg_seq = 13 } };
    send(s, &r, sizeof r, 0);
    char tiny[4];
    ssize_t full = recv(s, tiny, sizeof tiny, MSG_PEEK | MSG_TRUNC);
    CHECK("recv(MSG_PEEK|MSG_TRUNC) = real length", full > (ssize_t)sizeof tiny);
    CHECK("poll sees the reply", poll(&p, 1, 0) == 1 && (p.revents & POLLIN));
    struct iovec iov = { buf, sizeof buf };
    struct msghdr m = { .msg_iov = &iov, .msg_iovlen = 1 };
    struct sockaddr_nl from;
    m.msg_name = &from; m.msg_namelen = sizeof from;
    ssize_t got1 = recvmsg(s, &m, 0);
    CHECK("recvmsg after peek returns the same datagram", got1 == full && from.nl_family == AF_NETLINK);
    recv(s, buf, sizeof buf, 0); // NLMSG_DONE datagram

    // Unsupported request: NLMSG_ERROR.
    struct req bad = { .h = { .nlmsg_len = sizeof bad, .nlmsg_type = RTM_GETRULE, .nlmsg_flags = NLM_F_REQUEST, .nlmsg_seq = 14 } };
    send(s, &bad, sizeof bad, 0);
    ssize_t en = recv(s, buf, sizeof buf, 0);
    struct nlmsghdr *eh = (struct nlmsghdr *)buf;
    CHECK("unsupported request -> NLMSG_ERROR", en > 0 && eh->nlmsg_type == NLMSG_ERROR && eh->nlmsg_seq == 14);

    // nICEr (Firefox): RTM_GETADDR with NLM_F_ROOT|NLM_F_REQUEST (0x101) is a dump.
    struct req ra = { .h = { .nlmsg_len = sizeof ra, .nlmsg_type = RTM_GETADDR,
                             .nlmsg_flags = NLM_F_ROOT | NLM_F_REQUEST, .nlmsg_seq = 20 } };
    send(s, &ra, sizeof ra, 0);
    ssize_t na = recv(s, buf, sizeof buf, 0);
    CHECK("GETADDR ROOT|REQUEST (0x101) returns addresses",
          na > 0 && ((struct nlmsghdr *)buf)->nlmsg_type == RTM_NEWADDR);
    recv(s, buf, sizeof buf, 0); // DONE

    // Firefox NetlinkService: non-dump RTM_GETROUTE to 8.8.8.8 -> one RTM_NEWROUTE.
    struct { struct nlmsghdr h; struct rtmsg m; struct rtattr a; unsigned char d[4]; } rr;
    memset(&rr, 0, sizeof rr);
    rr.h.nlmsg_len = sizeof rr; rr.h.nlmsg_type = RTM_GETROUTE;
    rr.h.nlmsg_flags = NLM_F_REQUEST; rr.h.nlmsg_seq = 21;
    rr.m.rtm_family = AF_INET; rr.m.rtm_dst_len = 32;
    rr.a.rta_len = RTA_LENGTH(4); rr.a.rta_type = RTA_DST;
    rr.d[0] = 8; rr.d[1] = 8; rr.d[2] = 8; rr.d[3] = 8;
    send(s, &rr, sizeof rr, 0);
    ssize_t nr = recv(s, buf, sizeof buf, 0);
    struct nlmsghdr *rh = (struct nlmsghdr *)buf;
    int oif = 0, pref = 0, gw = 0;
    if (nr > 0 && rh->nlmsg_type == RTM_NEWROUTE) {
        struct rtmsg *rm = NLMSG_DATA(rh);
        int rl = RTM_PAYLOAD(rh);
        for (struct rtattr *ra2 = RTM_RTA(rm); RTA_OK(ra2, rl); ra2 = RTA_NEXT(ra2, rl)) {
            if (ra2->rta_type == RTA_OIF) oif = 1;
            if (ra2->rta_type == RTA_PREFSRC) pref = 1;
            if (ra2->rta_type == RTA_GATEWAY) gw = 1;
        }
    }
    CHECK("GETROUTE 8.8.8.8 -> RTM_NEWROUTE seq echoed",
          nr > 0 && rh->nlmsg_type == RTM_NEWROUTE && rh->nlmsg_seq == 21 && !(rh->nlmsg_flags & NLM_F_MULTI));
    CHECK("GETROUTE reply has OIF, PREFSRC and GATEWAY", oif && pref && gw);

    // RTM_GETNEIGH dump -> empty DONE.
    struct req rn = { .h = { .nlmsg_len = sizeof rn, .nlmsg_type = RTM_GETNEIGH,
                             .nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP, .nlmsg_seq = 22 } };
    send(s, &rn, sizeof rn, 0);
    ssize_t nn = recv(s, buf, sizeof buf, 0);
    CHECK("GETNEIGH dump -> NLMSG_DONE", nn > 0 && ((struct nlmsghdr *)buf)->nlmsg_type == NLMSG_DONE);

    // Non-blocking socket with nothing queued.
    int nb = socket(AF_NETLINK, SOCK_DGRAM | SOCK_NONBLOCK, NETLINK_ROUTE);
    CHECK("SOCK_DGRAM|SOCK_NONBLOCK netlink socket", nb >= 0);
    CHECK("empty recv -> EAGAIN", recv(nb, buf, sizeof buf, 0) < 0 && errno == EAGAIN);
    close(nb);
    /* RTM_GETROUTE dump: the default route and a connected route, via eth0 */
    {
        n = dump(s, RTM_GETROUTE, 21, buf, sizeof buf);
        int got_route = n > 0;
        int ndef = 0, nconn = 0, oif_ok = 1;
        for (struct nlmsghdr *h = (struct nlmsghdr *)buf; n > 0 && NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
            if (h->nlmsg_type != RTM_NEWROUTE) continue;
            struct rtmsg *rm = NLMSG_DATA(h);
            if (rm->rtm_family != AF_INET) continue; /* AF_UNSPEC dumps both families */
            int gw = 0, oif = 0, len = RTM_PAYLOAD(h);
            for (struct rtattr *a = RTM_RTA(rm); RTA_OK(a, len); a = RTA_NEXT(a, len)) {
                if (a->rta_type == RTA_GATEWAY) gw = 1;
                if (a->rta_type == RTA_OIF) oif = *(int *)RTA_DATA(a);
            }
            if (rm->rtm_dst_len == 0 && gw) ndef++;
            if (rm->rtm_dst_len > 0 && !gw) nconn++;
            if (oif < 2) oif_ok = 0;
        }
        CHECK("route_dump_has_default", got_route && ndef == 1 && nconn >= 1 && oif_ok);
    }

    /* RTM_GETLINK by ifindex, with NLM_F_ACK: the link, then an NLMSG_ERROR{0} */
    {
        struct { struct nlmsghdr h; struct ifinfomsg i; } r;
        memset(&r, 0, sizeof r);
        r.h.nlmsg_len = sizeof r;
        r.h.nlmsg_type = RTM_GETLINK;
        r.h.nlmsg_flags = NLM_F_REQUEST | NLM_F_ACK;
        r.h.nlmsg_seq = 31;
        r.i.ifi_index = 1;
        int sent = send(s, &r, sizeof r, 0) == (ssize_t)sizeof r;
        char rb[2048];
        ssize_t m = 0;
        int saw_lo1 = 0, ack = 0;
        for (int tries = 0; sent && tries < 4 && !ack; tries++) {
            m = recv(s, rb, sizeof rb, 0);
            int k = (int)m;
            for (struct nlmsghdr *h = (struct nlmsghdr *)rb; m > 0 && NLMSG_OK(h, k); h = NLMSG_NEXT(h, k)) {
                if (h->nlmsg_type == RTM_NEWLINK && ((struct ifinfomsg *)NLMSG_DATA(h))->ifi_index == 1) saw_lo1 = 1;
                if (h->nlmsg_type == NLMSG_ERROR && ((struct nlmsgerr *)NLMSG_DATA(h))->error == 0) ack = 1;
            }
        }
        CHECK("getlink_by_index", sent && saw_lo1);
        CHECK("ack_flag", ack);
        r.i.ifi_index = 999;
        r.h.nlmsg_flags = NLM_F_REQUEST;
        sent = send(s, &r, sizeof r, 0) == (ssize_t)sizeof r;
        m = sent ? recv(s, rb, sizeof rb, 0) : -1;
        struct nlmsghdr *h = (struct nlmsghdr *)rb;
        CHECK("getlink_unknown_index_enodev", m > 0 && h->nlmsg_type == NLMSG_ERROR
              && ((struct nlmsgerr *)NLMSG_DATA(h))->error == -ENODEV);
    }
    close(s);

    // libc consumers.
    struct ifaddrs *ifa0 = NULL;
    CHECK("getifaddrs", getifaddrs(&ifa0) == 0);
    int g_lo = 0, g_eth = 0;
    char ethip[32] = "";
    for (struct ifaddrs *i = ifa0; i; i = i->ifa_next) {
        if (!i->ifa_addr || i->ifa_addr->sa_family != AF_INET) continue;
        struct in_addr a = ((struct sockaddr_in *)i->ifa_addr)->sin_addr;
        if (!strcmp(i->ifa_name, "lo") && a.s_addr == htonl(INADDR_LOOPBACK)) g_lo = 1;
        if (!strcmp(i->ifa_name, "eth0") && a.s_addr) { g_eth = 1; inet_ntop(AF_INET, &a, ethip, sizeof ethip); }
    }
    CHECK("getifaddrs lists lo 127.0.0.1", g_lo);
    CHECK("getifaddrs lists eth0 IPv4", g_eth);
    if (ifa0) freeifaddrs(ifa0);

    struct if_nameindex *ni = if_nameindex();
    int i_lo = 0, i_eth = 0;
    for (struct if_nameindex *i = ni; i && i->if_index; i++) {
        if (!strcmp(i->if_name, "lo") && i->if_index == 1) i_lo = 1;
        if (!strcmp(i->if_name, "eth0") && i->if_index >= 2) i_eth = 1;
    }
    CHECK("if_nameindex lists lo and eth0", i_lo && i_eth);
    if (ni) if_freenameindex(ni);
    CHECK("if_nametoindex(lo) == 1", if_nametoindex("lo") == 1);

    int u = socket(AF_INET, SOCK_DGRAM, 0);
    struct ifconf ic;
    struct ifreq ifr[16];
    memset(&ic, 0, sizeof ic);
    ic.ifc_len = sizeof ifr;
    ic.ifc_req = ifr;
    CHECK("SIOCGIFCONF", ioctl(u, SIOCGIFCONF, &ic) == 0 && ic.ifc_len >= (int)sizeof(struct ifreq));
    int c_lo = 0, c_eth = 0;
    for (int k = 0; k < ic.ifc_len / (int)sizeof(struct ifreq); k++) {
        if (!strcmp(ifr[k].ifr_name, "lo")) c_lo = 1;
        if (!strcmp(ifr[k].ifr_name, "eth0")) c_eth = 1;
    }
    CHECK("SIOCGIFCONF lists lo and eth0", c_lo && c_eth);

    struct ifreq q;
    memset(&q, 0, sizeof q);
    strcpy(q.ifr_name, "eth0");
    CHECK("SIOCGIFFLAGS eth0 UP", ioctl(u, SIOCGIFFLAGS, &q) == 0 && (q.ifr_flags & IFF_UP) && !(q.ifr_flags & IFF_LOOPBACK));
    strcpy(q.ifr_name, "lo");
    CHECK("SIOCGIFFLAGS lo LOOPBACK", ioctl(u, SIOCGIFFLAGS, &q) == 0 && (q.ifr_flags & IFF_LOOPBACK));
    strcpy(q.ifr_name, "eth0");
    char got_ip[32] = "";
    CHECK("SIOCGIFADDR eth0", ioctl(u, SIOCGIFADDR, &q) == 0);
    inet_ntop(AF_INET, &((struct sockaddr_in *)&q.ifr_addr)->sin_addr, got_ip, sizeof got_ip);
    CHECK("SIOCGIFADDR matches getifaddrs", !strcmp(got_ip, ethip));
    CHECK("SIOCGIFNETMASK eth0", ioctl(u, SIOCGIFNETMASK, &q) == 0 && ((struct sockaddr_in *)&q.ifr_netmask)->sin_addr.s_addr != 0);
    CHECK("SIOCGIFMTU eth0", ioctl(u, SIOCGIFMTU, &q) == 0 && q.ifr_mtu >= 576);
    CHECK("SIOCGIFHWADDR eth0", ioctl(u, SIOCGIFHWADDR, &q) == 0 && q.ifr_hwaddr.sa_family == ARPHRD_ETHER);
    CHECK("SIOCGIFINDEX eth0", ioctl(u, SIOCGIFINDEX, &q) == 0 && q.ifr_ifindex >= 2);
    int idx = q.ifr_ifindex;
    memset(&q, 0, sizeof q);
    q.ifr_ifindex = idx;
    CHECK("SIOCGIFNAME", ioctl(u, SIOCGIFNAME, &q) == 0 && !strcmp(q.ifr_name, "eth0"));
    strcpy(q.ifr_name, "nope0");
    CHECK("unknown interface -> ENODEV", ioctl(u, SIOCGIFFLAGS, &q) < 0 && errno == ENODEV);
    strcpy(q.ifr_name, "eth0");
    CHECK("SIOCETHTOOL -> EOPNOTSUPP", ioctl(u, 0x8946, &q) < 0 && errno == EOPNOTSUPP);
    close(u);


    msg_lengths();
    printf("netlinktest: %d passed, %d failed\n", npass, nfail);
    return nfail ? 1 : 0;
}
