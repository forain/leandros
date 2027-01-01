// loshardtest: loopback shard leak / lifecycle checks (lane loshardC). Run as root; writes
// /proc/sys/net/core/loshard (K, default 4) and restores it at exit.
//   loshardtest [K [iters]]
// Cases: leak (iters x connect + up to 1 MiB sent before accept, then close | shutdown(WR) |
// SO_LINGER{1,0}; /proc/net/loshard TCP counts return to baseline), forkfd (a shard socket shared
// by a forked child), procnet (/proc/net/tcp lists the shard sockets with our uid), rawicmp (raw
// ICMP echo to 127.0.0.1 while a stream runs; the stream stays byte-exact), lrace (listen/close
// race loop; no listener copy left in /proc/net/listen), place (a connection stays on LO while LO has
// no other busy one), and with K = 0 and K alike: backlog (one limit for a listener on all stacks), tuple
// (EADDRNOTAVAIL for a second live connection between the same two ports), rawtcp (what a raw TCP socket sees);
// buffers (listeners take none of the large buffers, and there are no more of them than TCP_BIG_SOCKETS).
// The other cases run beside a busy connection on LO, so theirs go to shards.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <signal.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int fails;
#define CHECK(c, ...) do { if (!(c)) { fails++; printf("FAIL %s:%d: ", __FILE__, __LINE__); printf(__VA_ARGS__); printf("\n"); } } while (0)

static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec / 1e9; }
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
static char big[1 << 17];
static int read_file(const char *p, char *buf, int cap) {
    int fd = open(p, O_RDONLY); if (fd < 0) return -1;
    int n = 0, r;
    while (n < cap - 1 && (r = read(fd, buf + n, cap - 1 - n)) > 0) n += r;
    buf[n] = 0; close(fd); return n;
}
// Sum of the per-shard TCP socket counts and of the listener copies in /proc/net/loshard.
static void shard_counts(int *tcp, int *listens) {
    *tcp = *listens = 0;
    if (read_file("/proc/net/loshard", big, sizeof big) < 0) { printf("FAIL: no /proc/net/loshard\n"); fails++; return; }
    for (char *l = strtok(big, "\n"); l; l = strtok(0, "\n")) {
        int sh, sid, t, ld, li;
        if (sscanf(l, "shard %d sid %d tcp %d load %d listens %d", &sh, &sid, &t, &ld, &li) == 5) { *tcp += t; *listens += li; }
    }
}
// Listeners other programs of the guest (an sshd) had open before the test: their copies in the shards are not leftovers.
static int others[256], nothers;
static void note_others(void) {
    if (read_file("/proc/net/listen", big, sizeof big) < 0) { printf("FAIL: no /proc/net/listen\n"); fails++; return; }
    for (char *l = strtok(big, "\n"); l; l = strtok(0, "\n")) {
        int lid; if (sscanf(l, "registered lid %d", &lid) == 1 && nothers < 256) others[nothers++] = lid;
    }
    int t, l; shard_counts(&t, &l);
    printf("before the test: %d listeners open, %d copies, %d TCP sockets in the shards\n", nothers, l, t);
}
// The copies in the shards that are not of those listeners, and the TCP sockets that wait for connections to those that are.
static void copies(int *left, int *others_armed) {
    *left = *others_armed = 0;
    if (read_file("/proc/net/listen", big, sizeof big) < 0) { printf("FAIL: no /proc/net/listen\n"); fails++; return; }
    for (char *l = strtok(big, "\n"); l; l = strtok(0, "\n")) {
        int sh, lid, port, i; char arm[32];
        if (sscanf(l, "lo#%d lid %d port %d arm %31s", &sh, &lid, &port, arm) != 4) continue;
        for (i = 0; i < nothers && others[i] != lid; i++);
        if (i == nothers) ++*left; else if (strcmp(arm, "none")) ++*others_armed;
    }
}
// Copies left after a case that closed its listeners: say once after which case, and whose they are. A lid that is still
// registered belongs to a listener somebody holds open; one that is not was left behind.
static void copies_left(const char *after) {
    static int said; int l = 0, o; if (said) return;
    for (int i = 0; i < 20; i++) { copies(&l, &o); if (l == 0) return; usleep(50000); }
    said = 1; printf("after %s: %d listener copies left in the shards\n", after, l);
    if (read_file("/proc/net/listen", big, sizeof big) >= 0) printf("%s", big);
}
// Wait until the shard TCP count is back at `base`.
static int settle(int base, int secs) {
    int t, l;
    for (int i = 0; i < secs * 10; i++) { shard_counts(&t, &l); if (t <= base) return t; usleep(100000); }
    shard_counts(&t, &l); return t;
}

static int mk_listener(int *port) {
    int s = socket(AF_INET, SOCK_STREAM, 0), one = 1;
    setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)}; socklen_t sl = sizeof a;
    if (bind(s, (void *)&a, sl) || listen(s, 64)) { printf("FAIL bind/listen %d\n", errno); fails++; return -1; }
    getsockname(s, (void *)&a, &sl); *port = ntohs(a.sin_port);
    return s;
}
static int connect_to(int port, int nb) {
    int c = socket(AF_INET, SOCK_STREAM | (nb ? SOCK_NONBLOCK : 0), 0);
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(port), .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    if (connect(c, (void *)&a, sizeof a) && errno != EINPROGRESS) { close(c); return -1; }
    return c;
}
static int accept_wait(int l, int ms) {
    struct pollfd p = {l, POLLIN, 0};
    if (poll(&p, 1, ms) != 1) return -1;
    return accept(l, 0, 0);
}

static int ping_id = 0x4c53;
static double ping_wait = 2.0, ping_lat;
static int ping_slice = 200; /* ms per poll() call */
static int ping_once(int seq);
// The nettest sequence that used to lose the first echo: a TCP pair on 127.0.0.3 and a UDP pair on
// 127.0.0.5, a holder killed with an accepted shard socket, then an echo with a pid-derived ident.
static void case_nettestlike(void) {
    for (int round = 0; round < 6; round++) {
        int l = socket(AF_INET, SOCK_STREAM, 0), one = 1;
        setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
        struct sockaddr_in a = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(0x7f000003)}; socklen_t sl = sizeof a;
        if (bind(l, (void *)&a, sl) || listen(l, 4)) { CHECK(0, "nettestlike bind"); return; }
        getsockname(l, (void *)&a, &sl);
        int c = socket(AF_INET, SOCK_STREAM, 0);
        if (connect(c, (void *)&a, sl)) { CHECK(0, "nettestlike connect %d", errno); close(l); close(c); return; }
        int s = accept_wait(l, 3000);
        pid_t p = fork();
        if (p == 0) { close(c); close(l); for (;;) sleep(1000); }
        usleep(100000); kill(p, SIGKILL); waitpid(p, 0, 0);
        char b[4]; send(c, "hi", 2, 0); if (s >= 0) { recv(s, b, 2, 0); close(s); }
        close(c); close(l);
        ping_id = (getpid() ^ 0x5a00) & 0xffff;
        int ok = ping_once(0x5a5a);
        CHECK(ok == 1, "nettestlike %d: first echo after TCP + kill got no reply (%d)", round, ok);
    }
}
// Echo replies for a spread of idents after shards exist (the pid-derived ident of nettest).
static void case_identscan(void) {
    int port, l = mk_listener(&port); if (l < 0) return;
    int c = connect_to(port, 0), s = accept_wait(l, 3000); if (c >= 0) close(c); if (s >= 0) close(s); close(l);
    ping_wait = 6.0; ping_slice = 10;
    char before[4096], after[4096]; read_file("/proc/net/nic", before, sizeof before);
    int r1 = ping_once(1);
    read_file("/proc/net/nic", after, sizeof after);
    printf("identscan: first echo after the pair: %d, %.3f s\n", r1, ping_lat);
    if (r1 != 1 || ping_lat > 0.1) {
        for (char *q = strtok(after, "\n"); q; q = strtok(0, "\n")) if (strstr(q, "netd")) printf("  after: %s\n", q);
        for (char *q = strtok(before, "\n"); q; q = strtok(0, "\n")) if (strstr(q, "netd")) printf("  before: %s\n", q);
    }
    ping_slice = 200; ping_wait = 0.4; int bad = 0, first = -1;
    for (int id = 1; id < 1200; id++) {
        ping_id = id ^ 0x5a00;
        if (ping_once(id) != 1) { if (first < 0) first = id; if (bad++ < 8) printf("identscan: no reply for ident 0x%x (seq %d)\n", ping_id, id); }
    }
    ping_wait = 2.0; ping_id = 0x4c53;
    // The first packet to an address of lo waits for nobody (it used to wait for ARP, a second or two).
    CHECK(r1 == 1 && ping_lat < 0.9, "identscan: first echo after the pair: %d, %.3f s", r1, ping_lat);
    CHECK(bad == 0, "identscan: %d idents without a reply, first %d", bad, first);
}
static char sbuf[1 << 20];
static void case_leak(int iters) {
    int port, l = mk_listener(&port); if (l < 0) return;
    int t0, li; shard_counts(&t0, &li);
    // Warm up so any shard the loop needs exists; the baseline is taken with only the listener copies live.
    double t_start = now(); int done = 0;
    for (int i = 0; i < iters && now() - t_start < 150; i++, done++) {
        int c = connect_to(port, 0); if (c < 0) { CHECK(0, "leak %d: connect errno %d", i, errno); break; }
        // Send as much as fits (up to 1 MiB) before the server accepts.
        size_t off = 0; int fl = fcntl(c, F_GETFL); fcntl(c, F_SETFL, fl | O_NONBLOCK);
        while (off < sizeof sbuf) { ssize_t w = write(c, sbuf + off, sizeof sbuf - off); if (w <= 0) break; off += w; }
        fcntl(c, F_SETFL, fl);
        int s = accept_wait(l, 3000); if (s < 0) { CHECK(0, "leak %d: accept errno %d", i, errno); close(c); break; }
        switch (i % 3) {
        case 0: close(c); close(s); break;
        case 1: shutdown(c, SHUT_WR); { char b[4096]; fcntl(s, F_SETFL, O_NONBLOCK); for (int k = 0; k < 4000; k++) { ssize_t r = read(s, b, sizeof b); if (r == 0) break; if (r < 0 && errno == EAGAIN) usleep(100); } } close(c); close(s); break;
        default: { struct linger lg = {1, 0}; setsockopt(c, SOL_SOCKET, SO_LINGER, &lg, sizeof lg); close(c); close(s); }
        }
    }
    printf("leak: %d iterations\n", done);
    CHECK(done >= 100, "leak: only %d iterations", done);
    close(l);
    int t1 = settle(t0, 90);
    int ln, o; copies(&ln, &o);
    printf("leak: shard tcp baseline %d, after %d, listener copies %d\n", t0, t1, ln);
    CHECK(t1 <= t0, "leak: shard TCP sockets %d > baseline %d", t1, t0);
    CHECK(ln == 0, "leak: %d shard listener copies remain", ln);
}

static void case_forkfd(void) {
    int port, l = mk_listener(&port); if (l < 0) return;
    int c = connect_to(port, 0), s = accept_wait(l, 3000);
    CHECK(c >= 0 && s >= 0, "forkfd: connect/accept");
    if (c < 0 || s < 0) return;
    static char a[1000], r[2100]; memset(a, 'x', sizeof a);
    pid_t p = fork();
    if (p == 0) { close(c); close(l); int ok = write(s, a, sizeof a) == sizeof a; close(s); _exit(ok ? 0 : 1); }
    CHECK(write(s, a, sizeof a) == (ssize_t)sizeof a, "forkfd: parent write");
    int st = 0; waitpid(p, &st, 0); CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0, "forkfd: child status %x", st);
    size_t got = 0; double t = now();
    while (got < 2000 && now() - t < 5) { ssize_t n = recv(c, r + got, sizeof r - got, MSG_DONTWAIT); if (n > 0) got += n; else if (n == 0 || errno != EAGAIN) break; else usleep(1000); }
    CHECK(got == 2000, "forkfd: client read %zu of 2000", got);
    // The child closed its copy; the parent still holds the connection: no EOF yet.
    char b; ssize_t n = recv(c, &b, 1, MSG_DONTWAIT);
    CHECK(n < 0 && errno == EAGAIN, "forkfd: EOF/data (n=%zd errno=%d) while the parent still holds the fd", n, errno);
    close(s);
    n = -1; t = now();
    while (now() - t < 5) { n = recv(c, &b, 1, MSG_DONTWAIT); if (n >= 0 || errno != EAGAIN) break; usleep(1000); }
    CHECK(n == 0, "forkfd: no EOF after the last holder closed (n=%zd errno=%d)", n, errno);
    close(c); close(l);
}

static void case_procnet(void) {
    int port, l = mk_listener(&port); if (l < 0) return;
    int t0, li; shard_counts(&t0, &li);
    enum { N = 6 }; int cs[N], ss[N], n = 0;
    for (int i = 0; i < N; i++) { int c = connect_to(port, 0); if (c < 0) break; int s = accept_wait(l, 3000); if (s < 0) { close(c); break; } cs[n] = c; ss[n++] = s; }
    CHECK(n == N, "procnet: %d of %d pairs", n, N);
    int t1, l1; shard_counts(&t1, &l1);
    CHECK(t1 >= t0 + 2 * N, "procnet: shard TCP count %d -> %d for %d pairs (not placed in shards?)", t0, t1, N);
    int rows = 0, est = 0, uidbad = 0;
    int len = read_file("/proc/net/tcp", big, sizeof big); (void)len;
    for (char *ln = strtok(big, "\n"); ln; ln = strtok(0, "\n")) {
        unsigned lp, rp, st; int uid; unsigned long ino;
        if (sscanf(ln, " %*d: %*8[0-9A-Fa-f]:%x %*8[0-9A-Fa-f]:%x %x %*x:%*x %*x:%*x %*x %d %*d %lu", &lp, &rp, &st, &uid, &ino) != 5) continue;
        if (lp != (unsigned)port && rp != (unsigned)port) continue;
        rows++; if (st == 1) est++; if (uid != (int)getuid()) uidbad++;
    }
    CHECK(est == 2 * N, "procnet: %d established rows for port %d, want %d", est, port, 2 * N);
    CHECK(uidbad == 0, "procnet: %d rows with a wrong uid", uidbad);
    printf("procnet: %d rows (%d established), shard tcp %d -> %d\n", rows, est, t0, t1);
    for (int i = 0; i < n; i++) { close(cs[i]); close(ss[i]); }
    close(l);
}

// Raw ICMP echo to 127.0.0.1; true if a reply (type 0) arrives within 2 s.
static int ping_once(int seq) {
    int r = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP); if (r < 0) return -errno;
    unsigned char p[16] = {8, 0, 0, 0, ping_id >> 8, ping_id & 255, seq >> 8, seq & 255, 'l', 'o', 's', 'h', 'a', 'r', 'd', 0};
    uint32_t sum = 0; for (int i = 0; i < 16; i += 2) sum += p[i] << 8 | p[i + 1];
    while (sum >> 16) sum = (sum & 0xffff) + (sum >> 16);
    sum = ~sum; p[2] = sum >> 8; p[3] = sum;
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    int ok = 0;
    if (sendto(r, p, sizeof p, 0, (void *)&a, sizeof a) == sizeof p) {
        double t = now();
        while ((ping_lat = now() - t) < ping_wait) {
            struct pollfd pf = {r, POLLIN, 0}; if (poll(&pf, 1, ping_slice) != 1) continue;
            unsigned char b[128]; ssize_t n = recv(r, b, sizeof b, 0);
            int ih = n > 0 ? (b[0] & 15) * 4 : 0;
            if (n > ih + 7 && b[ih] == 0 && b[ih + 6] == (seq >> 8) && b[ih + 7] == (seq & 255)) { ok = 1; break; }
        }
    }
    close(r); return ok;
}
#define STREAM_BYTES (24u << 20)
struct sj { int fd; long got; };
static void *drain(void *a) { struct sj *j = a; static char b[65536]; ssize_t r; while ((r = read(j->fd, b, sizeof b)) > 0) j->got += r; return 0; }
static void *feed(void *a) { struct sj *j = a; static char b[65536]; memset(b, 7, sizeof b); for (long s = 0; s < STREAM_BYTES; ) { ssize_t w = write(j->fd, b, sizeof b); if (w <= 0) break; s += w; j->got = s; } shutdown(j->fd, SHUT_WR); return 0; }
static void case_rawicmp(void) {
    int port, l = mk_listener(&port); if (l < 0) return;
    int c = connect_to(port, 0), s = accept_wait(l, 3000);
    CHECK(c >= 0 && s >= 0, "rawicmp: connect/accept");
    if (c < 0 || s < 0) return;
    struct sj fj = {c, 0}, dj = {s, 0}; pthread_t tf, td;
    pthread_create(&td, 0, drain, &dj); pthread_create(&tf, 0, feed, &fj);
    int ok = 0;
    for (int i = 0; i < 3; i++) { int r = ping_once(1 + i); if (r < 0) { CHECK(0, "rawicmp: raw socket errno %d", -r); break; } ok += r; }
    CHECK(ok == 3, "rawicmp: %d of 3 echo replies mid-stream", ok);
    pthread_join(tf, 0); close(c); pthread_join(td, 0); close(s); close(l);
    CHECK(dj.got == fj.got && fj.got >= STREAM_BYTES, "rawicmp: stream got %ld of %ld", dj.got, fj.got);
    // Streams started after the raw socket closed are placed again (the observer gate is off).
    int ok2 = 0; for (int i = 0; i < 3; i++) ok2 += ping_once(10 + i) > 0;
    CHECK(ok2 == 3, "rawicmp: %d of 3 echo replies on an idle lo", ok2);
    printf("rawicmp: %d+%d replies, stream %ld bytes\n", ok, ok2, dj.got);
}

static void *racer(void *a) {
    int port = (int)(long)a;
    for (int i = 0; i < 4; i++) { int c = connect_to(port, 1); if (c >= 0) { usleep(100 * (i + 1)); close(c); } }
    return 0;
}
static void case_lrace(int iters) {
    unsigned x = 12345;
    for (int i = 0; i < iters; i++) {
        int port, l = mk_listener(&port); if (l < 0) return;
        pthread_t t; pthread_create(&t, 0, racer, (void *)(long)port);
        x = x * 1103515245 + 12345; usleep((x >> 16) % 600);
        if (i % 4 == 0) { int s = accept_wait(l, 0); if (s >= 0) close(s); }
        close(l);
        pthread_join(t, 0);
    }
    usleep(300000);
    int ln, base; copies(&ln, &base);
    CHECK(ln == 0, "lrace: %d shard listener copies remain after %d iterations", ln, iters);
    int t1 = settle(base, 90);
    CHECK(t1 <= base, "lrace: %d shard TCP sockets remain", t1);
    printf("lrace: %d iterations, copies %d, sockets left %d\n", iters, ln, t1);
}

// The busy and open TCP sockets of LO, and the load of the emptiest of `k` shards.
static void lo_counts(int *busy, int *open_, int *least, int k) {
    int n = 0; *busy = *open_ = -1; *least = 1 << 30;
    if (read_file("/proc/net/loshard", big, sizeof big) < 0) return;
    for (char *l = strtok(big, "\n"); l; l = strtok(0, "\n")) {
        int sh, sid, t, ld;
        if (sscanf(l, "shard %d sid %d tcp %d load %d", &sh, &sid, &t, &ld) == 4) { if (sh < k) { n++; if (ld < *least) *least = ld; } }
        else sscanf(l, "lo busy %d open %d", busy, open_);
    }
    if (n < k) *least = 0;
}
// Wait until LO has no busy socket and `open_` open ones.
static int lo_quiet(int open_) {
    int b, o, ld;
    for (int i = 0; i < 300; i++) { lo_counts(&b, &o, &ld, 0); if (b == 0 && o == open_) return 1; usleep(50000); }
    printf("lo busy %d open %d, want 0 and %d\n", b, o, open_);
    return 0;
}
struct pair { int c, s; };
static struct pair pair_open(int l, int port) {
    struct pair p = {connect_to(port, 0), -1};
    if (p.c >= 0) p.s = accept_wait(l, 3000);
    CHECK(p.c >= 0 && p.s >= 0, "place: no pair (%d %d)", p.c, p.s);
    return p;
}
static void pair_close(struct pair p) { if (p.c >= 0) close(p.c); if (p.s >= 0) close(p.s); }

struct cj { int port, fd; pthread_barrier_t *b; };
static void *conn_at_once(void *a) { struct cj *j = a; pthread_barrier_wait(j->b); j->fd = connect_to(j->port, 0); return 0; }

static void case_place(int k) {
    if (k <= 0) return;
    int port, l = mk_listener(&port), b, o, ld; if (l < 0) return;
    if (!lo_quiet(0)) { CHECK(0, "place: LO is not free at the start"); close(l); return; }
    // Alone: LO. Beside a busy one: a shard. Alone again: LO.
    struct pair p1 = pair_open(l, port); lo_counts(&b, &o, &ld, k);
    CHECK(o == 2 && b == 2, "place: the only pair, LO busy %d open %d, want 2 2", b, o);
    struct pair p2 = pair_open(l, port); lo_counts(&b, &o, &ld, k);
    CHECK(o == 2, "place: a second pair, LO open %d, want 2", o);
    pair_close(p2); pair_close(p1);
    CHECK(lo_quiet(0), "place: LO is not free after the pairs closed");
    // Short ones, each made right after the one before was closed: all on LO.
    int away = 0;
    for (int i = 0; i < 50; i++) { p1 = pair_open(l, port); lo_counts(&b, &o, &ld, k); if (o != 2) away++; pair_close(p1); }
    CHECK(away == 0, "place: %d of 50 short connections in a row not on LO", away);
    // Half closed, data still coming: busy.
    p1 = pair_open(l, port); shutdown(p1.c, SHUT_WR);
    char h = 'h'; CHECK(write(p1.s, &h, 1) == 1 && read(p1.c, &h, 1) == 1, "place: no byte to the half-closed end");
    lo_counts(&b, &o, &ld, k); int was = o;
    p2 = pair_open(l, port); lo_counts(&b, &o, &ld, k);
    CHECK(o == was, "place: beside a half-closed pair in use, LO open %d, want %d", o, was);
    pair_close(p2); pair_close(p1);
    CHECK(lo_quiet(0), "place: LO is not free after the half-closed pair");
    // Idle connections do not count as busy, and LO does not collect them.
    p1 = pair_open(l, port); lo_counts(&b, &o, &ld, k);
    CHECK(o == 2, "place: alone again, LO open %d, want 2", o);
    CHECK(lo_quiet(2), "place: an idle pair stays busy");
    p2 = pair_open(l, port); lo_counts(&b, &o, &ld, k);
    CHECK(o == 4 && b == 2, "place: beside an idle pair, LO busy %d open %d, want 2 4", b, o);
    CHECK(lo_quiet(4), "place: two idle pairs stay busy");
    lo_counts(&b, &o, &ld, k); int least = ld;
    struct pair p3 = pair_open(l, port); lo_counts(&b, &o, &ld, k);
    if (least < 2) CHECK(o == 4, "place: a third pair beside two idle ones, LO open %d, want 4", o);
    char x = 'x', y = 0;
    CHECK(write(p1.c, &x, 1) == 1 && read(p1.s, &y, 1) == 1 && y == 'x', "place: the idle pair lost its byte");
    pair_close(p3); pair_close(p2); pair_close(p1);
    // Connects at the same moment: at most one takes LO.
    int most = 0;
    for (int r = 0; r < 20; r++) {
        if (!lo_quiet(0)) { CHECK(0, "place: LO is not free before round %d", r); break; }
        pthread_barrier_t bar; pthread_barrier_init(&bar, 0, 8);
        pthread_t th[8]; struct cj j[8]; int ss[8];
        for (int i = 0; i < 8; i++) { j[i] = (struct cj){port, -1, &bar}; pthread_create(&th[i], 0, conn_at_once, &j[i]); }
        for (int i = 0; i < 8; i++) ss[i] = accept_wait(l, 3000);
        for (int i = 0; i < 8; i++) { pthread_join(th[i], 0); CHECK(j[i].fd >= 0 && ss[i] >= 0, "place: round %d connect %d failed", r, i); }
        lo_counts(&b, &o, &ld, k); if (o > most) most = o;
        for (int i = 0; i < 8; i++) { if (j[i].fd >= 0) close(j[i].fd); if (ss[i] >= 0) close(ss[i]); }
        pthread_barrier_destroy(&bar);
    }
    CHECK(most <= 2, "place: %d open sockets on LO after 8 connects at once, want at most 2", most);
    close(l);
    printf("place done, at most %d sockets on LO\n", most);
}

// A connection on LO with a byte each half second, until `stop`.
static struct { struct pair p; int l; volatile int stop; pthread_t t; } keep;
static void *keeper(void *a) {
    (void)a; char x = 'k';
    while (!keep.stop) { if (write(keep.p.c, &x, 1) != 1 || read(keep.p.s, &x, 1) != 1) { CHECK(0, "keeper pair broke: %d", errno); break; } usleep(500000); }
    return 0;
}
static void keep_start(void) {
    int port; keep.l = mk_listener(&port); if (keep.l < 0) return;
    keep.p = pair_open(keep.l, port); pthread_create(&keep.t, 0, keeper, 0);
}
static void keep_stop(void) { if (keep.l < 0) return; keep.stop = 1; pthread_join(keep.t, 0); pair_close(keep.p); close(keep.l); }

static void reset_close(int fd) { struct linger lg = {1, 0}; if (fd < 0) return; setsockopt(fd, SOL_SOCKET, SO_LINGER, &lg, sizeof lg); close(fd); }
static int connected(int fd) {
    struct sockaddr_in a; socklen_t sl = sizeof a;
    struct pollfd p = {fd, POLLOUT, 0};
    return poll(&p, 1, 0) == 1 && !(p.revents & (POLLERR | POLLHUP)) && !getpeername(fd, (void *)&a, &sl);
}

// 20 connects to a listener with a backlog of 1 that accepts nothing: how many complete, or -1. They are 30 ms apart, and so
// are their SYNs sent again: handshakes that are in progress together may all complete, also past the backlog (listenq.rs).
static int backlog_count(int k) {
    sysctl_set(k);
    int port, l = mk_listener(&port), c[20], n = 0; if (l < 0) return -1;
    CHECK(listen(l, 1) == 0, "backlog: listen %d", errno);
    for (int i = 0; i < 20; i++) { c[i] = connect_to(port, 1); usleep(30000); }
    // Two rounds of SYN retransmissions.
    sleep(4);
    for (int i = 0; i < 20; i++) if (c[i] >= 0 && connected(c[i])) n++;
    // An accept() makes room for one more, wherever it was.
    int s = accept_wait(l, 1000), m = 0; CHECK(s >= 0, "backlog: accept %d", errno);
    for (int j = 0; j < 100 && m <= n; j++) { m = 0; for (int i = 0; i < 20; i++) if (c[i] >= 0 && connected(c[i])) m++; usleep(100000); }
    CHECK(m > n, "backlog: loshard %d: %d connections after an accept, want %d or more", k, m, n + 1);
    for (int i = 0; i < 20; i++) reset_close(c[i]);
    reset_close(s); close(l);
    return n;
}
static void case_backlog(int k) {
    int a = backlog_count(0), b = backlog_count(k);
    printf("backlog: %d completed with loshard 0, %d with %d\n", a, b, k);
    CHECK(a == 2 && b == a, "backlog: %d completed with loshard 0, %d with %d, want 2 (backlog 1)", a, b, k);
}

static int bound_to(int *port) {
    int s = socket(AF_INET, SOCK_STREAM, 0), one = 1;
    setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(*port), .sin_addr.s_addr = htonl(INADDR_LOOPBACK)}; socklen_t sl = sizeof a;
    CHECK(bind(s, (void *)&a, sl) == 0, "tuple: bind to port %d: %d", *port, errno);
    getsockname(s, (void *)&a, &sl); *port = ntohs(a.sin_port);
    return s;
}
static void case_tuple(int k) {
    sysctl_set(k);
    int lp, lp2, p = 0, l = mk_listener(&lp), l2 = mk_listener(&lp2); if (l < 0 || l2 < 0) return;
    int a = bound_to(&p), b = bound_to(&p);
    struct sockaddr_in to = {.sin_family = AF_INET, .sin_port = htons(lp), .sin_addr.s_addr = htonl(INADDR_LOOPBACK)}, to2 = to;
    to2.sin_port = htons(lp2);
    CHECK(connect(a, (void *)&to, sizeof to) == 0, "tuple: loshard %d: first connect %d", k, errno);
    int s = accept_wait(l, 3000); CHECK(s >= 0, "tuple: accept");
    errno = 0; int r = connect(b, (void *)&to, sizeof to);
    CHECK(r < 0 && errno == EADDRNOTAVAIL, "tuple: loshard %d: second connect %d errno %d, want EADDRNOTAVAIL", k, r, errno);
    char x = 'x', y = 0;
    CHECK(write(a, &x, 1) == 1 && read(s, &y, 1) == 1 && y == 'x', "tuple: loshard %d: the first connection lost its byte", k);
    // The same port to another listener is another connection.
    CHECK(connect(b, (void *)&to2, sizeof to2) == 0, "tuple: loshard %d: connect to another port %d", k, errno);
    reset_close(a); reset_close(b); reset_close(s); close(l); close(l2);
    printf("tuple: loshard %d done\n", k);
}

// How many segments of a connection a raw TCP socket opened after it sees; -1 if there is no such socket.
static int rawtcp_count(int k) {
    sysctl_set(k);
    int port, l = mk_listener(&port), n = 0; if (l < 0) return -1;
    struct pair p = pair_open(l, port);
    int r = socket(AF_INET, SOCK_RAW | SOCK_NONBLOCK, IPPROTO_TCP);
    for (int i = 0; i < 20 && p.c >= 0 && p.s >= 0; i++) { char x = 'r'; CHECK(write(p.c, &x, 1) == 1 && read(p.s, &x, 1) == 1, "rawtcp: the pair lost a byte"); }
    usleep(200000);
    if (r < 0) n = -1;
    else for (;;) {
        unsigned char b[256]; ssize_t g = recv(r, b, sizeof b, MSG_DONTWAIT); if (g < 0) break;
        int ih = (b[0] & 15) * 4; if (g >= ih + 4 && ((b[ih + 2] << 8 | b[ih + 3]) == port || (b[ih] << 8 | b[ih + 1]) == port)) n++;
    }
    if (r >= 0) close(r);
    pair_close(p); close(l);
    return n;
}
static void case_rawtcp(int k) {
    int a = rawtcp_count(0), b = rawtcp_count(k);
    printf("rawtcp: %d segments with loshard 0, %d with %d\n", a, b, k);
    CHECK((a > 0) == (b > 0) && (a < 0) == (b < 0), "rawtcp: %d segments with loshard 0, %d with %d", a, b, k);
}

static int large_now(void) {
    int b, o, n = -1;
    if (read_file("/proc/net/loshard", big, sizeof big) < 0) return -1;
    char *q = strstr(big, "lo busy"); if (q) sscanf(q, "lo busy %d open %d large %d", &b, &o, &n);
    return n;
}
// The bytes `fd` takes while its peer does not read: its send buffer (256 KiB, or 64 KiB in a small socket) and the
// first receive window (64 KiB; it grows only for a reader).
static long room(int fd) {
    long n = 0; fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK);
    for (int idle = 0; idle < 5 && n < (4 << 20); ) { ssize_t w = write(fd, sbuf, sizeof sbuf); if (w > 0) { n += w; idle = 0; } else { idle++; usleep(50000); } }
    return n;
}
static void case_buffers(int k) {
    enum { L = 16, C = 8, N = 40 }; int l[L], port[L], t0, li;
    sysctl_set(k); shard_counts(&t0, &li);
    int g0 = large_now(); CHECK(g0 >= 0 && g0 <= 48, "buffers: %d large at the start", g0);
    // 16 listeners, each with a copy in every shard.
    for (int i = 0; i < L; i++) {
        struct pair p[C]; l[i] = mk_listener(&port[i]); if (l[i] < 0) return;
        for (int j = 0; j < C; j++) p[j] = pair_open(l[i], port[i]);
        for (int j = 0; j < C; j++) { reset_close(p[j].c); reset_close(p[j].s); }
    }
    int copies; shard_counts(&t0, &copies); CHECK(k == 0 || copies >= L, "buffers: only %d listener copies", copies);
    int g1 = large_now(); for (int i = 0; i < 50 && g1 > g0; i++) { usleep(100000); g1 = large_now(); }
    CHECK(g1 <= g0, "buffers: %d large with %d listener copies and no connection, %d before", g1, copies, g0);
    long least = 1L << 40;
    for (int i = 0; i < 8; i++) { struct pair p = pair_open(l[i], port[i]); long r = room(p.c), q = room(p.s); if (q < r) r = q; if (r < least) least = r; reset_close(p.c); reset_close(p.s); }
    CHECK(least >= 256 << 10, "buffers: a later connection takes only %ld bytes", least);
    // More connections than the budget: the rest gets small ones, and every one works.
    static struct pair many[N]; for (int i = 0; i < N; i++) many[i] = pair_open(l[i % L], port[i % L]);
    int g2 = large_now(); CHECK(g2 > g0 && g2 <= 48, "buffers: %d large with %d pairs, want at most 48", g2, N);
    for (int i = 0; i < N; i++) { char x = 'b', y = 0; CHECK(write(many[i].c, &x, 1) == 1 && read(many[i].s, &y, 1) == 1 && y == 'b', "buffers: pair %d lost its byte", i); }
    for (int i = 0; i < N; i++) { reset_close(many[i].c); reset_close(many[i].s); }
    for (int i = 0; i < L; i++) close(l[i]);
    int g3 = large_now(); for (int i = 0; i < 100 && g3 > g0; i++) { usleep(100000); g3 = large_now(); }
    CHECK(g3 <= g0, "buffers: %d large after all closed, %d before", g3, g0);
    printf("buffers: loshard %d: large %d, %d beside %d listener copies, %d with %d pairs, %d after; a later connection takes %ld bytes\n", k, g0, g1, copies, g2, N, g3, least);
}

// A listener open all the time, as an sshd's: connections at once give it a copy on every shard. The copies stay while it is
// open, the other cases do not count them, and they go when it closes.
static int open_listener, open_port;
static void open_fill(int k) {
    int c[32], s[32], n = 4 * k > 32 ? 32 : 4 * k;
    for (int i = 0; i < n; i++) {
        c[i] = connect_to(open_port, 0); s[i] = accept_wait(open_listener, 3000); CHECK(c[i] >= 0 && s[i] >= 0, "open: pair %d", i);
        char x = 'o'; if (c[i] >= 0) CHECK(write(c[i], &x, 1) == 1, "open: write errno %d", errno);
    }
    for (int i = 0; i < n; i++) { if (c[i] >= 0) reset_close(c[i]); if (s[i] >= 0) reset_close(s[i]); }
    int left, armed; copies(&left, &armed);
    printf("open: %d copies of listeners open before the test, %d others\n", armed, left);
    CHECK(k == 0 || armed >= k, "open: only %d copies with %d shards", armed, k);
}
static void open_end(int k) {
    int t0, l0, t1, l1; shard_counts(&t0, &l0); close(open_listener); usleep(300000); shard_counts(&t1, &l1);
    printf("open: %d copies, %d after the listener closed\n", l0, l1);
    CHECK(k == 0 || l0 - l1 == k, "open: %d of %d copies went with their listener", l0 - l1, k);
}

int main(int argc, char **argv) {
    setvbuf(stdout, 0, _IONBF, 0);
    int k = argc > 1 ? atoi(argv[1]) : 4, iters = argc > 2 ? atoi(argv[2]) : 10000, old = sysctl_get();
    alarm(560);
    if (old < 0) { printf("FAIL: no /proc/sys/net/core/loshard\n"); return 1; }
    open_listener = mk_listener(&open_port); note_others();
    sysctl_set(k);
    memset(sbuf, 'a', sizeof sbuf);
    open_fill(k); copies_left("open");
    case_tuple(0); case_tuple(k); copies_left("tuple");
    case_place(k); copies_left("place");
    keep_start();
    case_tuple(0); case_tuple(k); copies_left("tuple beside a busy connection");
    case_backlog(k); copies_left("backlog"); case_rawtcp(k); copies_left("rawtcp");
    case_buffers(0); case_buffers(k); copies_left("buffers");
    case_identscan(); copies_left("identscan"); case_nettestlike(); copies_left("nettestlike"); case_forkfd(); copies_left("forkfd");
    case_procnet(); copies_left("procnet"); case_rawicmp(); copies_left("rawicmp");
    case_lrace(300); copies_left("lrace");
    case_leak(iters);
    keep_stop();
    open_end(k);
    sysctl_set(old);
    printf(fails ? "loshardtest: %d FAILED\n" : "loshardtest: PASS\n", fails);
    return fails != 0;
}
