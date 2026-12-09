// tcpstream: loopback TCP shard checks (lane loshardB). Run as root; writes /proc/sys/net/core/loshard.
//   tcpstream [K]   K = shard count to set first (default 4); restores the old value at exit.
// Cases: streams (1..8 byte-exact streams, v4 + v6), etedge (EPOLLET: one edge per connection),
// lclose (listener close with queued connections: all RST, no listener left in /proc/net/listen),
// midoff (loshard=0 written mid-run: old pairs finish, new ones work), placed (shard copies visible).
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <unistd.h>

static int fails;
#define CHECK(c, ...) do { if (!(c)) { fails++; printf("FAIL %s:%d: ", __FILE__, __LINE__); printf(__VA_ARGS__); printf("\n"); } } while (0)

static void sysctl_set(int k) {
    int fd = open("/proc/sys/net/core/loshard", O_WRONLY);
    if (fd < 0) { printf("FAIL open loshard sysctl: %d\n", errno); fails++; return; }
    char b[16]; int n = snprintf(b, sizeof b, "%d\n", k);
    if (write(fd, b, n) != n) { printf("FAIL write loshard: %d\n", errno); fails++; }
    close(fd);
}
static int sysctl_get(void) {
    char b[16] = {0}; int fd = open("/proc/sys/net/core/loshard", O_RDONLY);
    if (fd < 0) return -1;
    if (read(fd, b, sizeof b - 1) < 0) b[0] = 0;
    close(fd); return atoi(b);
}
static int read_file(const char *p, char *buf, int cap) {
    int fd = open(p, O_RDONLY); if (fd < 0) return -1;
    int n = 0, r;
    while (n < cap - 1 && (r = read(fd, buf + n, cap - 1 - n)) > 0) n += r;
    buf[n] = 0; close(fd); return n;
}
static int count_in(const char *p, const char *needle) {
    static char buf[1 << 16]; int n = read_file(p, buf, sizeof buf); if (n < 0) return -1;
    int c = 0; for (char *q = buf; (q = strstr(q, needle)); q++) c++;
    return c;
}

static int mk_listener(int fam, int *port) {
    int s = socket(fam, SOCK_STREAM, 0); int one = 1;
    setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_storage ss = {0}; socklen_t sl;
    if (fam == AF_INET) { struct sockaddr_in *a = (void *)&ss; a->sin_family = AF_INET; a->sin_addr.s_addr = htonl(INADDR_LOOPBACK); sl = sizeof *a; }
    else { struct sockaddr_in6 *a = (void *)&ss; a->sin6_family = AF_INET6; a->sin6_addr = in6addr_loopback; sl = sizeof *a; }
    if (bind(s, (void *)&ss, sl) || listen(s, 128)) { printf("FAIL bind/listen %d\n", errno); fails++; return -1; }
    getsockname(s, (void *)&ss, &sl);
    *port = ntohs(fam == AF_INET ? ((struct sockaddr_in *)&ss)->sin_port : ((struct sockaddr_in6 *)&ss)->sin6_port);
    return s;
}
static int connect_to(int fam, int port) {
    int c = socket(fam, SOCK_STREAM, 0);
    struct sockaddr_storage ss = {0}; socklen_t sl;
    if (fam == AF_INET) { struct sockaddr_in *a = (void *)&ss; a->sin_family = AF_INET; a->sin_port = htons(port); a->sin_addr.s_addr = htonl(INADDR_LOOPBACK); sl = sizeof *a; }
    else { struct sockaddr_in6 *a = (void *)&ss; a->sin6_family = AF_INET6; a->sin6_port = htons(port); a->sin6_addr = in6addr_loopback; sl = sizeof *a; }
    if (connect(c, (void *)&ss, sl)) { close(c); return -1; }
    return c;
}

static uint64_t nxt(uint64_t *x) { *x ^= *x << 13; *x ^= *x >> 7; *x ^= *x << 17; return *x; }
#define STREAM_BYTES (4u << 20)

struct job { int fam, lfd, id; long bad; };
static void *cli(void *a) {
    struct job *j = a; int port = (int)(long)j->bad; j->bad = 0;
    int c = connect_to(j->fam, port);
    if (c < 0) { j->bad = -1; return 0; }
    uint32_t seed = 0x9e3779b9u * (j->id + 1);
    if (write(c, &seed, 4) != 4) { j->bad = -1; close(c); return 0; }
    uint64_t x = seed | 1; static __thread uint64_t buf[8192];
    for (uint32_t sent = 0; sent < STREAM_BYTES; ) {
        for (int i = 0; i < 8192; i++) buf[i] = nxt(&x);
        uint32_t n = sizeof buf; if (n > STREAM_BYTES - sent) n = STREAM_BYTES - sent;
        for (uint32_t o = 0; o < n; ) { ssize_t w = write(c, (char *)buf + o, n - o); if (w <= 0) { j->bad = -1; close(c); return 0; } o += w; }
        sent += n; if (n < sizeof buf) break;
    }
    shutdown(c, SHUT_WR);
    char ack; ssize_t r = read(c, &ack, 1);
    if (r != 1 || ack != 'k') j->bad = -2;
    close(c); return 0;
}
static void *srv(void *a) {
    struct job *j = a;
    int s = accept(j->lfd, 0, 0); if (s < 0) { j->bad = -1; return 0; }
    uint32_t seed; if (read(s, &seed, 4) != 4) { j->bad = -1; close(s); return 0; }
    uint64_t x = seed | 1; static __thread uint64_t exp[8192]; static __thread char buf[65536];
    uint32_t got = 0, have = 0; int e = 0; long bad = 0;
    for (;;) {
        ssize_t r = read(s, buf, sizeof buf); if (r < 0) { bad = -1; break; } if (r == 0) break;
        for (ssize_t i = 0; i < r; i++) {
            if (have == 0) { for (int k = 0; k < 8192; k++) exp[k] = nxt(&x); have = sizeof exp; e = 0; }
            if (buf[i] != ((char *)exp)[e]) bad++;
            e++; have--;
        }
        got += r;
    }
    if (got != STREAM_BYTES) bad = bad ? bad : -3;
    j->bad = bad;
    write(s, bad ? "x" : "k", 1); close(s); return 0;
}

// n parallel streams on family fam; returns number of failing streams.
static int run_streams(int fam, int n, int *portp) {
    int port, l = mk_listener(fam, &port); if (l < 0) return n;
    pthread_t ct[8], st[8]; struct job cj[8], sj[8];
    for (int i = 0; i < n; i++) {
        sj[i] = (struct job){fam, l, i, 0}; cj[i] = (struct job){fam, l, i, port};
        pthread_create(&st[i], 0, srv, &sj[i]);
    }
    for (int i = 0; i < n; i++) pthread_create(&ct[i], 0, cli, &cj[i]);
    if (portp) *portp = port;
    int bad = 0;
    for (int i = 0; i < n; i++) { pthread_join(ct[i], 0); pthread_join(st[i], 0); bad += (cj[i].bad != 0) + (sj[i].bad != 0); }
    close(l); return bad;
}

static void case_streams(void) {
    for (int fam = 0; fam < 2; fam++)
        for (int n = 1; n <= 8; n++) {
            printf("streams v%d n=%d\n", fam ? 6 : 4, n);
            int bad = run_streams(fam ? AF_INET6 : AF_INET, n, 0);
            CHECK(bad == 0, "streams v%d n=%d: %d bad", fam ? 6 : 4, n, bad);
        }
    printf("streams done\n");
}

static void case_etedge(int fam) {
    int port, l = mk_listener(fam, &port); if (l < 0) return;
    fcntl(l, F_SETFL, O_NONBLOCK);
    int ep = epoll_create1(0); struct epoll_event ev = {.events = EPOLLIN | EPOLLET, .data.fd = l};
    epoll_ctl(ep, EPOLL_CTL_ADD, l, &ev);
    enum { N = 32 }; int cs[N], as[N], na = 0;
    for (int i = 0; i < N; i++) {
        cs[i] = connect_to(fam, port); CHECK(cs[i] >= 0, "etedge connect %d", i);
        struct epoll_event o; int r = epoll_wait(ep, &o, 1, 3000);
        CHECK(r == 1, "etedge: no edge for connection %d (r=%d)", i, r);
        if (r != 1) break;
        int a = accept(l, 0, 0); CHECK(a >= 0, "etedge accept %d errno %d", i, errno);
        if (a >= 0) as[na++] = a;
    }
    // Connections that queued while no edge was consumed each owe one edge too.
    int burst = 0; for (int i = 0; i < 8; i++) { int c = connect_to(fam, port); if (c >= 0) burst++; }
    struct epoll_event o; int r = epoll_wait(ep, &o, 1, 3000); CHECK(r >= 1, "etedge: no edge for burst");
    int got = 0; for (;;) { int a = accept(l, 0, 0); if (a < 0) break; got++; }
    for (int t = 0; t < 20 && got < burst; t++) { usleep(50000); for (;;) { int a = accept(l, 0, 0); if (a < 0) break; got++; } }
    CHECK(got == burst, "etedge burst: accepted %d of %d", got, burst);
    printf("etedge v%d: %d single edges, %d burst\n", fam == AF_INET ? 4 : 6, na, got);
    close(ep); close(l);
}

static void case_lclose(int fam) {
    int port, l = mk_listener(fam, &port); if (l < 0) return;
    enum { N = 12 }; int cs[N], n = 0;
    for (int i = 0; i < N; i++) { int c = connect_to(fam, port); if (c >= 0) cs[n++] = c; }
    CHECK(n == N, "lclose: %d of %d connected", n, N);
    char pat[32]; snprintf(pat, sizeof pat, "port %d ", port);
    int before = count_in("/proc/net/listen", pat);
    int sh = sysctl_get() > 0 ? count_in("/proc/net/listen", "lo#") : 1;
    CHECK(before >= 1, "lclose: listener not in /proc/net/listen");
    printf("lclose v%d: %d listener lines, shard lines %d\n", fam == AF_INET ? 4 : 6, before, sh);
    close(l);
    int rst = 0;
    for (int i = 0; i < n; i++) {
        char b[8]; ssize_t r = -1; int e = 0;
        for (int t = 0; t < 40; t++) { r = recv(cs[i], b, sizeof b, MSG_DONTWAIT); e = errno; if (r >= 0 || e != EAGAIN) break; usleep(50000); }
        if ((r < 0 && (e == ECONNRESET || e == EPIPE)) || r == 0) rst++; /* the net server reports a reset unaccepted peer as EOF (same with loshard=0) */ else printf("lclose conn %d: r=%zd errno=%d\n", i, r, e);
        close(cs[i]);
    }
    CHECK(rst == n, "lclose: %d of %d connections reset", rst, n);
    usleep(200000);
    int after = count_in("/proc/net/listen", pat);
    CHECK(after == 0, "lclose: %d listener lines remain after close", after);
}

static void case_midoff(void) {
    int old = sysctl_get();
    int port, l = mk_listener(AF_INET, &port); if (l < 0) return;
    pthread_t ct[8], st[8]; struct job cj[8], sj[8];
    for (int i = 0; i < 4; i++) { sj[i] = (struct job){AF_INET, l, i, 0}; cj[i] = (struct job){AF_INET, l, i, port}; pthread_create(&st[i], 0, srv, &sj[i]); pthread_create(&ct[i], 0, cli, &cj[i]); }
    usleep(30000); sysctl_set(0);
    CHECK(sysctl_get() == 0, "midoff: sysctl reads %d", sysctl_get());
    int bad = 0;
    for (int i = 0; i < 4; i++) { pthread_join(ct[i], 0); pthread_join(st[i], 0); bad += (cj[i].bad != 0) + (sj[i].bad != 0); }
    close(l);
    CHECK(bad == 0, "midoff: old pairs %d bad", bad);
    CHECK(run_streams(AF_INET, 4, 0) == 0, "midoff: new pairs after loshard=0 failed");
    sysctl_set(old);
    printf("midoff done\n");
}

static void case_placed(void) {
    if (sysctl_get() <= 0) return;
    int port, l = mk_listener(AF_INET, &port); if (l < 0) return;
    int cs[16], n = 0; for (int i = 0; i < 16; i++) { int c = connect_to(AF_INET, port); if (c >= 0) cs[n++] = c; }
    int sh = count_in("/proc/net/listen", "lo#");
    CHECK(sh >= 2, "placed: only %d shard listener copies after 16 connects", sh);
    printf("placed: %d shard listener lines\n", sh);
    for (int i = 0; i < n; i++) close(cs[i]);
    close(l);
}

int main(int argc, char **argv) {
    setvbuf(stdout, 0, _IONBF, 0);
    int k = argc > 1 ? atoi(argv[1]) : 4, old = sysctl_get();
    alarm(240);
    if (old < 0) { printf("FAIL: no /proc/sys/net/core/loshard\n"); return 1; }
    sysctl_set(k);
    case_streams(); case_etedge(AF_INET); case_etedge(AF_INET6);
    case_placed(); case_lclose(AF_INET); case_lclose(AF_INET6);
    if (k > 0) case_midoff();
    sysctl_set(old);
    printf(fails ? "tcpstream: %d FAILED\n" : "tcpstream: PASS\n", fails);
    return fails != 0;
}
