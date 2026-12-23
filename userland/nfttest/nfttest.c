/*
 * nfttest: NETLINK_NETFILTER / nf_tables control plane (podnat L1).
 * Replays the netavark ground-truth rulesets (nft-captured on Linux) with the
 * real `nft` binary and diffs `nft -j list ruleset` against the capture, modulo
 * handles. Also checks idempotent re-add, teardown by handle, and insert /
 * position ordering. Needs Alpine's nft (/usr/sbin/nft).
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <net/if.h>
#include <netinet/in.h>
#include <poll.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>
#include "nfttest-data.h"

static int npass, nfail;
#define CHECK(name, cond) do { if (cond) { npass++; printf("PASS %s\n", name); } else { nfail++; printf("FAIL %s\n", name); } fflush(stdout); } while (0)

#define BUFSZ (64 * 1024)
static char got[BUFSZ], want[BUFSZ];

static int run(const char *cmd, char *out, size_t cap)
{
    FILE *p = popen(cmd, "r");
    size_t n = 0;
    if (!p) return -1;
    if (out) {
        size_t r;
        while (n + 1 < cap && (r = fread(out + n, 1, cap - 1 - n, p)) > 0) n += r;
        out[n] = 0;
    }
    char junk[256];
    while (fread(junk, 1, sizeof junk, p) > 0) {}
    int st = pclose(p);
    return WIFEXITED(st) ? WEXITSTATUS(st) : -1;
}

static void wfile(const char *path, const char *s)
{
    FILE *f = fopen(path, "w");
    if (f) { fputs(s, f); fclose(f); }
}

/* Drop `, "handle": N` and the leading {"metainfo": ...}, entry; in place. */
static void norm(char *s)
{
    char *m = strstr(s, "{\"metainfo\"");
    if (m) {
        char *e = strstr(m, "}}, ");
        if (e) memmove(m, e + 4, strlen(e + 4) + 1);
    }
    char *r = s, *w = s;
    while (*r) {
        if (!strncmp(r, ", \"handle\": ", 12)) {
            r += 12;
            while (*r >= '0' && *r <= '9') r++;
            continue;
        }
        *w++ = *r++;
    }
    *w = 0;
    while (w > s && (w[-1] == '\n' || w[-1] == ' ')) *--w = 0;
}

static void showdiff(const char *a, const char *b)
{
    size_t i = 0;
    while (a[i] && a[i] == b[i]) i++;
    size_t s = i > 70 ? i - 70 : 0;
    printf("  first diff at %zu\n  got : %.160s\n  want: %.160s\n", i, a + s, b + s);
}

static int apply_json(const char *json)
{
    wfile("/tmp/nft-in.json", json);
    return run("nft -j -f /tmp/nft-in.json 2>&1", got, sizeof got);
}

static int same(const char *expect_json, const char *label)
{
    char name[96];
    int ok;
    run("nft -j list ruleset 2>&1", got, sizeof got);
    strncpy(want, expect_json, sizeof want - 1);
    norm(got); norm(want);
    ok = !strcmp(got, want);
    snprintf(name, sizeof name, "%s: nft -j list ruleset == capture", label);
    CHECK(name, ok);
    if (!ok) showdiff(got, want);
    return ok;
}

static void scenario(const char *label, const char *json)
{
    char name[96];
    run("nft flush ruleset 2>&1", got, sizeof got);
    int rc = apply_json(json);
    snprintf(name, sizeof name, "%s: nft -j -f succeeds", label);
    CHECK(name, rc == 0);
    if (rc) { printf("  nft: %.300s\n", got); return; }
    same(json, label);
}

/* What a connection to 127.0.0.1:port over lo gets within 1.5 s: 0, or an errno (ETIMEDOUT: nothing). */
/* The listener is at 127.0.0.1:port; the connection goes to `to`:tp and has that peer. */
static int connect_via(const char *to, int tp, int port, int listening)
{
    struct sockaddr_in t = { .sin_family = AF_INET, .sin_port = htons(tp) }, who = { 0 };
    inet_pton(AF_INET, to, &t.sin_addr);
    struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(port), .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    int l = socket(AF_INET, SOCK_STREAM, 0), c = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0), one = 1, e = 0;
    socklen_t n = sizeof e;
    struct pollfd p = { .fd = c, .events = POLLOUT };
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    if (listening && (bind(l, (void *)&a, sizeof a) != 0 || listen(l, 4) != 0)) { e = -errno; goto out; }
    if (connect(c, (void *)&t, sizeof t) == 0) goto out;
    if (errno != EINPROGRESS) { e = errno; goto out; }
    if (poll(&p, 1, 1500) <= 0) e = ETIMEDOUT;
    else getsockopt(c, SOL_SOCKET, SO_ERROR, &e, &n);
    n = sizeof who;
    if (e == 0 && (getpeername(c, (void *)&who, &n) != 0 || who.sin_port != t.sin_port || who.sin_addr.s_addr != t.sin_addr.s_addr)) e = EPROTO;
out:
    close(l);
    close(c);
    return e;
}

static int lo_connect(int port, int listening) { return connect_via("127.0.0.1", port, port, listening); }

/* Input and output rules decide over what this namespace receives and sends. */
static void filter(const char *ns)
{
    static char out[4096];
    char name[96];
#define NAMED(what, cond) do { snprintf(name, sizeof name, "%s (%s)", what, ns); CHECK(name, cond); } while (0)
    run("nft flush ruleset 2>&1", out, sizeof out);
    NAMED("lo connects without rules", lo_connect(7780, 1) == 0);
    NAMED("input drop rules load", run("nft add table inet fw && nft add chain inet fw in '{ type filter hook input priority 0; }' && "
                                       "nft add rule inet fw in iif lo tcp dport 7781 counter drop && nft add rule inet fw in iif lo tcp dport 7782 accept 2>&1", out, sizeof out) == 0);
    NAMED("input drops one port", lo_connect(7781, 1) == ETIMEDOUT);
    NAMED("input lets the others in", lo_connect(7782, 1) == 0 && lo_connect(7783, 1) == 0);
    NAMED("no listener is still refused", lo_connect(7784, 0) == ECONNREFUSED);
    NAMED("the counter counted", run("nft list chain inet fw in 2>&1", out, sizeof out) == 0 && strstr(out, "counter packets ") && !strstr(out, "packets 0 "));
    NAMED("output drop rules load", run("nft flush ruleset && nft add table inet fw && nft add chain inet fw o '{ type filter hook output priority 0; }' && "
                                        "nft add rule inet fw o oif lo tcp dport 7785 drop 2>&1", out, sizeof out) == 0);
    NAMED("output drops one port", lo_connect(7785, 1) == ETIMEDOUT && lo_connect(7786, 1) == 0);
    /* Only what answers comes in on lo; the rest of the machine is left alone. */
    NAMED("state rules load", run("nft flush ruleset && nft add table inet fw && nft add chain inet fw in '{ type filter hook input priority 0; }' && "
                                  "nft add rule inet fw in iif != lo accept && nft add rule inet fw in ct state established,related accept && "
                                  "nft add rule inet fw in tcp dport 7787 ct state new accept && nft add rule inet fw in drop 2>&1", out, sizeof out) == 0);
    NAMED("a new flow passes by its rule and its answers by state", lo_connect(7787, 1) == 0);
    NAMED("a new flow without a rule does not", lo_connect(7788, 1) == ETIMEDOUT);
    NAMED("output translation loads", run("nft flush ruleset && nft add table ip nt && nft add chain ip nt o '{ type nat hook output priority -100; }' && "
                                          "nft add rule ip nt o ip daddr 127.0.0.1 tcp dport 7789 counter dnat to 127.0.0.1:7790 2>&1", out, sizeof out) == 0);
    NAMED("output translates a destination", connect_via("127.0.0.1", 7789, 7790, 1) == 0);
    NAMED("output leaves another one", lo_connect(7791, 1) == 0);
    run("nft flush ruleset 2>&1", out, sizeof out);
    NAMED("without the rules it connects again", lo_connect(7788, 1) == 0);
}

int main(void)
{
    char out[4096];
    int rc = run("nft --version 2>&1", out, sizeof out);
    printf("nfttest: %s", out);
    CHECK("nft binary present", rc == 0);
    if (rc) { printf("nfttest: %d passed, %d failed\n", npass, nfail); return 1; }

    CHECK("empty ruleset lists", run("nft flush ruleset 2>&1", out, sizeof out) == 0 && run("nft -j list ruleset 2>&1", out, sizeof out) == 0);

    scenario("a_bridge_noports", cap_a);
    scenario("b_port8080", cap_b);
    scenario("c_range", cap_c);
    scenario("d_udp_loopback", cap_d);
    scenario("e_internal", cap_e);
    scenario("g_two_nets_a", cap_ga);
    scenario("g_two_nets_b", cap_gb);
    /* netavark 2: connection marks, incoming interfaces in the isolation chains, IPv6. */
    scenario("v2 one port", cap_v2port);
    scenario("v2 dual stack, isolated, a port and a range", cap_v2dual);
    scenario("v2 after teardown", cap_v2td);

    /* idempotence: netavark re-adds the skeleton on every run; nothing may duplicate. */
    run("nft flush ruleset 2>&1", out, sizeof out);
    apply_json(cap_b);
    rc = run("nft add table inet netavark 2>&1 && "
             "nft add chain inet netavark FORWARD '{ type filter hook forward priority 0; policy accept; }' 2>&1 && "
             "nft add chain inet netavark NETAVARK-HOSTPORT-DNAT 2>&1 && "
             "nft add chain inet netavark NETAVARK-ISOLATION-1 2>&1", out, sizeof out);
    CHECK("idempotent: re-add table/chains succeeds", rc == 0);
    if (rc) printf("  nft: %.300s\n", out);
    same(cap_b, "idempotent re-add");

    /* netavark-style duplicate check: list the table, a rule's JSON must already be there. */
    run("nft -j list table inet netavark 2>&1", got, sizeof got);
    CHECK("list table inet netavark has anonymous-set-free dnat rule", strstr(got, "\"dnat\"") != NULL);
    CHECK("list table: no __set names leak", strstr(got, "__set") == NULL);

    /* teardown by handle (netavark: list, then delete rules, then chains). */
    run("nft flush ruleset 2>&1", out, sizeof out);
    apply_json(cap_b);
    /* netavark-style: read the table, delete matching rules by handle, then the per-network chains. */
    run("nft -a list table inet netavark 2>&1", got, sizeof got);
    {
        static char cmds[BUFSZ], chains[4096];
        char chain[128] = "", *line, *save;
        cmds[0] = chains[0] = 0;
        for (line = strtok_r(got, "\n", &save); line; line = strtok_r(NULL, "\n", &save)) {
            while (*line == ' ' || *line == '\t') line++;
            if (!strncmp(line, "chain ", 6)) {
                sscanf(line + 6, "%127s", chain);
                if (!strncmp(chain, "nv_", 3)) { strcat(chains, "delete chain inet netavark "); strcat(chains, chain); strcat(chains, "\n"); }
                continue;
            }
            char *h = strstr(line, "# handle ");
            if (!h || !chain[0]) continue;
            if (!strncmp(chain, "nv_", 3) || strstr(line, "nv_") || strstr(line, "10.89.0.0/24") || strstr(line, "podman1") || strstr(line, "dport 8080")) {
                char one[256];
                snprintf(one, sizeof one, "delete rule inet netavark %s handle %d\n", chain, atoi(h + 9));
                strcat(cmds, one);
            }
        }
        strcat(cmds, chains);
        wfile("/tmp/nft-td.nft", cmds);
    }
    rc = run("nft -f /tmp/nft-td.nft 2>&1", out, sizeof out);
    CHECK("teardown: delete rules by handle, then per-network chains", rc == 0);
    if (rc) printf("  nft: %.300s\n", out);
    same(cap_td, "b_teardown");

    /* One batch of more than a megabyte: nft asks for a send buffer of that size. */
    {
        FILE *f = fopen("/tmp/nft-big.nft", "w");
        if (f) {
            fprintf(f, "table inet big {\n chain c {\n");
            for (int i = 0; i < 6000; i++) fprintf(f, "  ip saddr 10.1.%d.%d tcp dport %d counter accept\n", i >> 8, i & 255, 1000 + i);
            fprintf(f, " }\n}\n");
            fclose(f);
        }
        run("nft flush ruleset 2>&1", out, sizeof out);
        rc = run("nft -f /tmp/nft-big.nft 2>&1", out, sizeof out);
        CHECK("a batch of 6000 rules loads", f && rc == 0);
        if (rc) printf("  nft: %.300s\n", out);
        CHECK("all of them are there", run("test $(nft list table inet big | grep -c accept) = 6000 2>&1", out, sizeof out) == 0);
        remove("/tmp/nft-big.nft");
        int s = socket(AF_NETLINK, SOCK_RAW, 12), v = 1 << 20, got_v = 0;
        socklen_t n = sizeof got_v;
        CHECK("SO_SNDBUFFORCE goes beyond the limit of SO_SNDBUF", setsockopt(s, SOL_SOCKET, 32, &v, sizeof v) == 0
              && getsockopt(s, SOL_SOCKET, SO_SNDBUF, &got_v, &n) == 0 && got_v == 2 * v
              && setsockopt(s, SOL_SOCKET, SO_SNDBUF, &v, sizeof v) == 0 && getsockopt(s, SOL_SOCKET, SO_SNDBUF, &got_v, &n) == 0 && got_v < v);
        close(s);
    }

    /* named set elements round trip */
    run("nft flush ruleset 2>&1", out, sizeof out);
    run("nft add table inet t 2>&1", out, sizeof out);
    run("nft add set inet t s '{ type inet_proto; elements = { tcp, udp }; }' 2>&1", got, sizeof got);
    run("nft list set inet t s 2>&1", got, sizeof got);
    CHECK("named set keeps both elements", strstr(got, "tcp") && strstr(got, "udp"));
    if (!(strstr(got, "tcp") && strstr(got, "udp"))) printf("%.300s\n", got);

    /* rule order: append, insert (prepend) and position. */
    run("nft flush ruleset 2>&1", out, sizeof out);
    rc = run("nft add table inet t && nft add chain inet t c && "
             "nft add rule inet t c tcp dport 1 accept && "
             "nft insert rule inet t c tcp dport 2 accept && "
             "nft add rule inet t c tcp dport 3 accept && "
             "nft insert rule inet t c tcp dport 4 accept 2>&1", out, sizeof out);
    CHECK("order: add/insert accepted", rc == 0);
    run("nft -a list chain inet t c 2>&1", got, sizeof got);
    char *p4 = strstr(got, "dport 4"), *p2 = strstr(got, "dport 2"), *p1 = strstr(got, "dport 1"), *p3 = strstr(got, "dport 3");
    CHECK("order: 4,2,1,3", p4 && p2 && p1 && p3 && p4 < p2 && p2 < p1 && p1 < p3);
    if (!(p4 && p2 && p1 && p3 && p4 < p2 && p2 < p1 && p1 < p3)) printf("%.400s\n", got);
    /* position: handle of "dport 1" */
    char hbuf[32] = "0";
    if (p1) { char *h = strstr(p1, "handle "); if (h) snprintf(hbuf, sizeof hbuf, "%d", atoi(h + 7)); }
    char cmd[256];
    snprintf(cmd, sizeof cmd, "nft add rule inet t c position %s tcp dport 5 accept 2>&1 && nft insert rule inet t c position %s tcp dport 6 accept 2>&1", hbuf, hbuf);
    rc = run(cmd, out, sizeof out);
    CHECK("order: position accepted", rc == 0);
    run("nft list chain inet t c 2>&1", got, sizeof got);
    {
        char *a = strstr(got, "dport 6"), *b = strstr(got, "dport 1"), *c = strstr(got, "dport 5");
        CHECK("order: insert position before, add position after (6,1,5)", a && b && c && a < b && b < c);
        if (!(a && b && c && a < b && b < c)) printf("%.400s\n", got);
    }

    /* delete a chain still referenced is EBUSY, a missing one ENOENT, flush works. */
    run("nft flush ruleset 2>&1", out, sizeof out);
    run("nft add table inet t && nft add chain inet t a && nft add chain inet t b && nft add rule inet t a jump b", out, sizeof out);
    CHECK("delete referenced chain fails", run("nft delete chain inet t b 2>&1", out, sizeof out) != 0);
    CHECK("delete missing chain fails", run("nft delete chain inet t nope 2>&1", out, sizeof out) != 0);
    /* netavark's JSON delete of a chain carries no DELRULE for its own rules (capture b_teardown). */
    run("nft add chain inet t d && nft add rule inet t d accept && nft add rule inet t a jump d", out, sizeof out);
    CHECK("delete chain with own rules, jump still there: EBUSY",
          run("echo '{\"nftables\":[{\"delete\":{\"chain\":{\"family\":\"inet\",\"table\":\"t\",\"name\":\"d\"}}}]}' | nft -j -f - 2>&1", out, sizeof out) != 0);
    run("nft flush chain inet t a", out, sizeof out);
    CHECK("delete chain with own rules once unreferenced",
          run("echo '{\"nftables\":[{\"delete\":{\"chain\":{\"family\":\"inet\",\"table\":\"t\",\"name\":\"d\"}}}]}' | nft -j -f - 2>&1", out, sizeof out) == 0);
    CHECK("flush chain then delete", run("nft flush chain inet t a && nft delete chain inet t b && nft delete chain inet t a", out, sizeof out) == 0);
    CHECK("delete table", run("nft delete table inet t && nft -j list ruleset | grep -vq '\"table\"'", out, sizeof out) == 0);

    /* jump graph, checked at commit: a loop and more than 16 levels are refused and nothing is added. */
    run("nft flush ruleset 2>&1", out, sizeof out);
    rc = run("nft add table inet t && nft add chain inet t base '{ type filter hook forward priority 0; }' && "
             "nft add chain inet t a && nft add chain inet t b && nft add rule inet t base jump a && nft add rule inet t a jump b", out, sizeof out);
    CHECK("jump chain accepted", rc == 0);
    run("nft list ruleset 2>&1", want, sizeof want);
    CHECK("chain that jumps to itself refused", run("nft add rule inet t a jump a 2>&1", out, sizeof out) != 0);
    CHECK("loop over two chains refused", run("nft add rule inet t b goto a 2>&1", out, sizeof out) != 0);
    CHECK("jump to a base chain refused", run("nft add rule inet t b jump base 2>&1", out, sizeof out) != 0);
    run("nft list ruleset 2>&1", got, sizeof got);
    CHECK("ruleset unchanged after the refusals", strcmp(got, want) == 0 && strstr(got, "jump b") != NULL);
    for (int n = 15; n <= 16; n++) {  /* the base chain is one level */
        static char deep[8192];
        size_t o = snprintf(deep, sizeof deep, "flush ruleset\ntable inet t {\n");
        for (int i = n; i >= 1; i--)
            o += snprintf(deep + o, sizeof deep - o, i == n ? "chain c%d { }\n" : "chain c%d { jump c%d; }\n", i, i + 1);
        snprintf(deep + o, sizeof deep - o, "chain base { type filter hook forward priority 0; jump c1; }\n}\n");
        wfile("/tmp/nft-deep.nft", deep);
        rc = run("nft -f /tmp/nft-deep.nft 2>&1", out, sizeof out);
        CHECK(n == 15 ? "16 levels accepted" : "17 levels refused", (rc == 0) == (n == 15));
    }

    /* every hook filters, in the initial namespace and in another one. */
    filter("initial namespace");
    fflush(stdout);
    {
        pid_t p = fork();
        int st = 0;
        if (p == 0) {
            struct ifreq r = { .ifr_name = "lo", .ifr_flags = IFF_UP | IFF_RUNNING };
            npass = nfail = 0;
            if (unshare(CLONE_NEWNET) != 0 || ioctl(socket(AF_INET, SOCK_DGRAM, 0), SIOCSIFFLAGS, &r) != 0) _exit(99);
            filter("another namespace");
            _exit(nfail);
        }
        CHECK("filtering in another namespace", p > 0 && waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    }
    run("nft flush ruleset 2>&1", out, sizeof out);
    CHECK("arp chain with policy drop refused",
          run("printf 'table arp fw { chain in { type filter hook input priority 0; policy drop; }; }' | nft -f - 2>&1", out, sizeof out) != 0
          && !strstr(out, "syntax error"));
    CHECK("nothing of it is listed", run("nft list ruleset 2>&1", got, sizeof got) == 0 && strstr(got, "table") == NULL);
    CHECK("forward chain with policy drop accepted",
          run("printf 'table inet fw { chain f { type filter hook forward priority 0; policy drop; tcp dport { 80-90, 443 } accept; }; }' | nft -f - 2>&1", out, sizeof out) == 0);

    /* an expression outside the supported subset is refused loudly. */
    run("nft flush ruleset 2>&1", out, sizeof out);
    run("nft add table inet t && nft add chain inet t c", out, sizeof out);
    CHECK("unsupported expression refused (limit)", run("nft add rule inet t c limit rate 1/second accept 2>&1", out, sizeof out) != 0);
    CHECK("meta key that is not evaluated refused (cpu)", run("nft add rule inet t c meta cpu 0 drop 2>&1", out, sizeof out) != 0);
    CHECK("header that is not evaluated refused (ether saddr)", run("nft add rule inet t c ether saddr 02:00:00:00:00:01 drop 2>&1", out, sizeof out) != 0);
    CHECK("interfaces, flags, icmp type, flow state and mark, counter accepted",
          run("nft add rule inet t c iifname 'pod*' oifname != eth0 counter drop 2>&1 && nft add rule inet t c iif lo accept 2>&1 && "
              "nft add rule inet t c 'tcp flags & (syn|ack) == syn' drop 2>&1 && nft add rule inet t c icmp type echo-request accept 2>&1 && "
              "nft add rule inet t c ct state established,related ct mark 0x1 accept 2>&1", out, sizeof out) == 0);
    CHECK("dnat to a range of ports accepted, to a range of addresses refused",
          run("nft add table ip t2 2>&1 && nft add chain ip t2 p '{ type nat hook prerouting priority -100 ; }' 2>&1 && "
              "nft add rule ip t2 p tcp dport 5000-5002 dnat to 10.9.9.9:5000-5002 2>&1", out, sizeof out) == 0
          && run("nft add rule ip t2 p dnat to 10.9.9.8-10.9.9.9 2>&1", out, sizeof out) != 0
          && run("nft delete table ip t2 2>&1", out, sizeof out) == 0);
    CHECK("nft -c reports what a load would refuse", run("nft -c 'add chain inet t j; add rule inet t j jump j' 2>&1", out, sizeof out) != 0
          && run("nft list chain inet t j 2>&1", out, sizeof out) != 0);
    run("nft flush ruleset 2>&1", out, sizeof out);

    /* a new network namespace starts without rules, also when it gets the id of one that died with some. */
    int leaked = 0, made = 0;
    for (int i = 0; i < 6; i++) {
        pid_t pid = fork();
        if (pid == 0) {
            if (unshare(CLONE_NEWNET) != 0) _exit(3);
            if (run("nft list ruleset 2>&1", got, sizeof got) != 0) _exit(3);
            if (strstr(got, "table")) _exit(2);
            _exit(run("nft add table inet leftover 2>&1", got, sizeof got) == 0 ? 0 : 3);
        }
        int st = 0;
        waitpid(pid, &st, 0);
        if (WIFEXITED(st) && WEXITSTATUS(st) == 0) made++;
        if (WIFEXITED(st) && WEXITSTATUS(st) == 2) leaked++;
    }
    CHECK("new netns: no rules of a dead one with the same id", made == 6 && leaked == 0);
    if (made != 6) printf("made %d leaked %d\n", made, leaked);

    /* The death of a namespace with a high id leaves the rules of every other one alone: a table in the initial
       namespace and one in a live namespace survive 600 dead ids (all kinds share one id space, UTS is the cheapest). */
    CHECK("host table added", run("nft add table inet hostkeep 2>&1", out, sizeof out) == 0);
    int up[2], go[2], st = 0;
    if (pipe(up) || pipe(go)) return 1;
    pid_t live = fork();
    if (live == 0) {
        char c = 0;
        close(go[1]);
        if (unshare(CLONE_NEWNET) != 0 || run("nft add table inet livekeep 2>&1", got, sizeof got) != 0) _exit(3);
        if (write(up[1], "u", 1) != 1 || read(go[0], &c, 1) != 1) _exit(3);
        _exit(run("nft list table inet livekeep 2>&1", got, sizeof got) == 0 ? 0 : 2);
    }
    close(up[1]);
    char c = 0;
    CHECK("live netns has its table", read(up[0], &c, 1) == 1);
    pid_t churn = fork();
    if (churn == 0) {
        for (int i = 0; i < 600; i++)
            if (unshare(CLONE_NEWUTS) != 0 || open("/proc/self/ns/uts", O_RDONLY) < 0) { printf("uts %d: errno %d\n", i, errno); fflush(stdout); _exit(1); }
        _exit(0);
    }
    waitpid(churn, &st, 0);
    CHECK("600 namespaces alive at once", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    int kept = 1;
    for (int i = 0; i < 10; i++) { usleep(100000); if (run("nft list table inet hostkeep 2>&1", got, sizeof got) != 0) kept = 0; }
    CHECK("host table survives the death of other namespaces", kept);
    if (write(go[1], "g", 1) != 1) return 1;
    waitpid(live, &st, 0);
    CHECK("table of a live netns survives the death of other namespaces", WIFEXITED(st) && WEXITSTATUS(st) == 0);
    run("nft flush ruleset 2>&1", out, sizeof out);

    printf("nfttest: %d passed, %d failed\n", npass, nfail);
    return nfail ? 1 : 0;
}
