// tcpresv: large TCP send/recv (>= 4 KiB, reserve/copy/commit outside the stack lock, lanes txresv/rxresv).
//   1. byte-exact: 4 streams over lo, a few GiB of pattern each, random send/recv sizes straddling 4 KiB
//   2. close/shutdown/RST stress: one side shuts down / closes / RSTs while the other is mid large send or recv;
//      no hang, no data after FIN, received bytes are an exact prefix, no socket leak
//   3. MSG_PEEK on large buffers does not consume; faulting user buffers give short counts and keep the stream consistent
// Env: TCPRESV_MB (per stream, default 2048 on x86_64, 128 elsewhere), TCPRESV_ITERS (stress iterations).
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/utsname.h>
#include <time.h>
#include <unistd.h>

static int npass, nfail;
#define CHECK(name, cond) do { if (cond) { npass++; printf("PASS %s\n", name); } \
    else { nfail++; printf("FAIL %s (errno %d)\n", name, errno); } fflush(stdout); } while (0)

static uint64_t mix(uint64_t x) {
    x += 0x9e3779b97f4a7c15ULL;
    x = (x ^ (x >> 30)) * 0xbf58476d1ce4e5b9ULL;
    x = (x ^ (x >> 27)) * 0x94d049bb133111ebULL;
    return x ^ (x >> 31);
}
static uint64_t xs(uint64_t *s) { uint64_t x = *s; x ^= x << 13; x ^= x >> 7; x ^= x << 17; return *s = x; }

// Byte i of the stream `seed` is byte (i & 7) of mix(seed ^ (i >> 3)).
static void fill(uint8_t *b, uint64_t seed, uint64_t off, size_t n) {
    size_t i = 0;
    while (i < n && ((off + i) & 7)) { b[i] = mix(seed ^ ((off + i) >> 3)) >> (8 * ((off + i) & 7)); i++; }
    for (; i + 8 <= n; i += 8) { uint64_t w = mix(seed ^ ((off + i) >> 3)); memcpy(b + i, &w, 8); }
    for (; i < n; i++) b[i] = mix(seed ^ ((off + i) >> 3)) >> (8 * ((off + i) & 7));
}
// Index of the first mismatching byte, or n when all match.
static size_t check(const uint8_t *b, uint64_t seed, uint64_t off, size_t n) {
    size_t i = 0;
    while (i < n && ((off + i) & 7)) { if (b[i] != (uint8_t)(mix(seed ^ ((off + i) >> 3)) >> (8 * ((off + i) & 7)))) return i; i++; }
    for (; i + 8 <= n; i += 8) { uint64_t w, e = mix(seed ^ ((off + i) >> 3)); memcpy(&w, b + i, 8); if (w != e) break; }
    for (; i < n; i++) if (b[i] != (uint8_t)(mix(seed ^ ((off + i) >> 3)) >> (8 * ((off + i) & 7)))) return i;
    return n;
}

static int lsn;
static struct sockaddr_in lsa;
static void listen_lo(void) {
    lsn = socket(AF_INET, SOCK_STREAM, 0);
    lsa = (struct sockaddr_in){ .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    if (bind(lsn, (struct sockaddr *)&lsa, sizeof lsa) < 0 || listen(lsn, 64) < 0) { perror("listen"); exit(2); }
    socklen_t l = sizeof lsa;
    getsockname(lsn, (struct sockaddr *)&lsa, &l);
}
static int pair(int *a, int *b) {
    *a = socket(AF_INET, SOCK_STREAM, 0);
    if (connect(*a, (struct sockaddr *)&lsa, sizeof lsa) < 0) return -1;
    *b = accept(lsn, 0, 0);
    return *b < 0 ? -1 : 0;
}

/* ---- 1. byte-exact multi-stream ---- */
struct strm { int tx, rx; uint64_t seed, total, got; int txrc, rxrc; };
#define MAXSZ (256 * 1024)
static size_t rsize(uint64_t *rng) {
    uint64_t r = xs(rng);
    switch (r & 3) {
    case 0: return 1 + (r >> 8) % 8191;            // below and around the threshold
    case 1: return 4090 + (r >> 8) % 12;           // straddles 4 KiB
    default: return 4096 + (r >> 8) % (MAXSZ - 4096);
    }
}
static void *sender(void *p) {
    struct strm *st = p;
    uint8_t *buf = malloc(MAXSZ);
    uint64_t rng = st->seed * 7 + 1, off = 0;
    while (off < st->total) {
        size_t n = rsize(&rng);
        if (n > st->total - off) n = st->total - off;
        fill(buf, st->seed, off, n);
        size_t sent = 0;
        while (sent < n) {
            ssize_t r = send(st->tx, buf + sent, n - sent, MSG_NOSIGNAL);
            if (r < 0) { if (errno == EINTR) continue; st->txrc = -errno; goto out; }
            sent += r;
        }
        off += n;
    }
    shutdown(st->tx, SHUT_WR);
out:
    free(buf);
    return 0;
}
static void *receiver(void *p) {
    struct strm *st = p;
    uint8_t *buf = malloc(MAXSZ);
    uint64_t rng = st->seed * 13 + 5;
    for (;;) {
        size_t n = rsize(&rng);
        ssize_t r = recv(st->rx, buf, n, 0);
        if (r < 0) { if (errno == EINTR) continue; st->rxrc = -errno; break; }
        if (r == 0) break;
        size_t ok = check(buf, st->seed, st->got, r);
        if (ok != (size_t)r) { st->rxrc = -1000; fprintf(stderr, "stream %llu: mismatch at %llu\n", (unsigned long long)st->seed, (unsigned long long)(st->got + ok)); break; }
        st->got += r;
    }
    free(buf);
    return 0;
}
static void test_streams(void) {
    struct utsname u; uname(&u);
    uint64_t mb = !strcmp(u.machine, "x86_64") ? 2048 : 128;
    if (getenv("TCPRESV_MB")) mb = strtoull(getenv("TCPRESV_MB"), 0, 10);
    struct strm st[4]; pthread_t ts[4], tr[4];
    for (int i = 0; i < 4; i++) {
        int a, b;
        if (pair(&a, &b) < 0) { CHECK("streams_pair", 0); return; }
        memset(&st[i], 0, sizeof st[i]);
        st[i].tx = (i & 1) ? b : a; st[i].rx = (i & 1) ? a : b;
        st[i].seed = 1000 + i; st[i].total = (mb << 20) + i * 12345 + 1;
    }
    struct timespec t0, t1; clock_gettime(CLOCK_MONOTONIC, &t0);
    for (int i = 0; i < 4; i++) { pthread_create(&tr[i], 0, receiver, &st[i]); pthread_create(&ts[i], 0, sender, &st[i]); }
    for (int i = 0; i < 4; i++) { pthread_join(ts[i], 0); pthread_join(tr[i], 0); }
    clock_gettime(CLOCK_MONOTONIC, &t1);
    double secs = (t1.tv_sec - t0.tv_sec) + (t1.tv_nsec - t0.tv_nsec) / 1e9;
    int ok = 1;
    for (int i = 0; i < 4; i++) {
        if (st[i].txrc || st[i].rxrc || st[i].got != st[i].total) ok = 0;
        close(st[i].tx); close(st[i].rx);
    }
    printf("streams: 4 x %llu MiB in %.1fs = %.2f Gbit/s\n", (unsigned long long)mb, secs, 4.0 * mb * 8 * 1.048576 / 1000 / secs);
    CHECK("streams_byte_exact_4x", ok);
}

/* ---- 2. close / shutdown / RST stress ---- */
struct stress { int a, b; uint64_t seed; volatile uint64_t sent, got; volatile int werr, rerr, rdone; };
static void *st_writer(void *p) {
    struct stress *s = p;
    uint8_t *buf = malloc(MAXSZ);
    uint64_t rng = s->seed, off = 0;
    for (;;) {
        size_t n = 4096 + xs(&rng) % (MAXSZ - 4096);
        fill(buf, s->seed, off, n);
        ssize_t r = send(s->a, buf, n, MSG_NOSIGNAL);
        if (r < 0) { if (errno == EINTR) continue; s->werr = errno; break; }
        // A short count: the next send continues from the byte after it.
        off += r; s->sent = off;
        if ((size_t)r < n) continue;
    }
    free(buf);
    return 0;
}
static void *st_reader(void *p) {
    struct stress *s = p;
    uint8_t *buf = malloc(MAXSZ), *pk = malloc(MAXSZ);
    uint64_t rng = s->seed * 3 + 1, off = 0;
    for (;;) {
        size_t n = 4096 + xs(&rng) % (MAXSZ - 4096);
        if ((xs(&rng) & 7) == 0) {
            ssize_t pr = recv(s->b, pk, n, MSG_PEEK);
            if (pr > 0) {
                ssize_t r = recv(s->b, buf, n, 0);
                if (r > 0 && memcmp(pk, buf, r < pr ? r : pr)) { s->rerr = -2000; break; }
                if (r > 0) { if (check(buf, s->seed, off, r) != (size_t)r) { s->rerr = -1000; break; } off += r; s->got = off; }
                if (r == 0) { s->rerr = 0; break; }
                if (r < 0) { s->rerr = errno; break; }
                continue;
            }
        }
        ssize_t r = recv(s->b, buf, n, 0);
        if (r < 0) { if (errno == EINTR) continue; s->rerr = errno; break; }
        if (r == 0) { s->rerr = 0; break; }
        if (check(buf, s->seed, off, r) != (size_t)r) { s->rerr = -1000; break; }
        off += r; s->got = off;
    }
    s->rdone = 1;
    free(buf); free(pk);
    return 0;
}
static void rst_close(int fd) {
    struct linger l = { 1, 0 };
    setsockopt(fd, SOL_SOCKET, SO_LINGER, &l, sizeof l);
    close(fd);
}
static volatile int g_it, g_case;
static struct stress *g_s;
static void watchdog(int sig) {
    (void)sig;
    char m[256];
    int n = snprintf(m, sizeof m, "FAIL tcpresv: stress hang (watchdog) it %d case %d sent %llu got %llu werr %d rerr %d rdone %d\n", g_it, g_case,
                     (unsigned long long)g_s->sent, (unsigned long long)g_s->got, g_s->werr, g_s->rerr, g_s->rdone);
    write(1, m, n);
    _exit(3);
}
static int tcp_rows(void) {
    FILE *f = fopen("/proc/net/tcp", "r");
    if (!f) return -1;
    char line[512]; int n = 0, hdr = 1;
    while (fgets(line, sizeof line, f)) {
        if (hdr) { hdr = 0; continue; }
        char *p = strchr(line, ':'); if (!p) continue;
        p = strchr(p + 1, ':'); if (!p) continue;          // local port
        p = strchr(p + 1, ':'); if (!p) continue;          // remote port
        unsigned st = 0; sscanf(p + 5, "%x", &st);          // ":PPPP ST"
        if (st == 0x0A || st == 0x06) continue;             // listeners, TIME_WAIT
        n++;
    }
    fclose(f);
    return n;
}
static void test_stress(void) {
    int iters = 600;
    struct utsname u; uname(&u);
    if (!strcmp(u.machine, "x86_64")) iters = 3000;
    if (getenv("TCPRESV_ITERS")) iters = atoi(getenv("TCPRESV_ITERS"));
    signal(SIGALRM, watchdog);
    int base = tcp_rows(), bad = 0, nodata_after_fin = 1;
    uint64_t rng = 0x1234567;
    for (int it = 0; it < iters; it++) {
        int c = it % 6;
        struct stress s; memset(&s, 0, sizeof s);
        if (pair(&s.a, &s.b) < 0) { bad++; break; }
        s.seed = 77 + it;
        g_it = it; g_case = c; g_s = &s;
        pthread_t w, r;
        alarm(30);
        pthread_create(&r, 0, st_reader, &s);
        pthread_create(&w, 0, st_writer, &s);
        usleep(xs(&rng) % 3000);
        switch (c) {
        case 0: shutdown(s.a, SHUT_WR); break;                       // FIN: reader must get exactly what was sent
        case 1: close(s.a); break;                                   // close mid send
        case 2: rst_close(s.a); break;                               // RST from the writer side
        case 3: close(s.b); break;                                   // reader closes with unread data (RST)
        case 4: shutdown(s.b, SHUT_RD); usleep(500); close(s.b); break;
        case 5: rst_close(s.b); break;
        }
        pthread_join(w, 0);
        pthread_join(r, 0);
        alarm(0);
        if (s.rerr == -1000 || s.rerr == -2000) { bad++; printf("stress it %d case %d: data mismatch (rerr %d)\n", it, c, s.rerr); }
        if (c == 0) {
            if (s.rerr != 0 || s.got != s.sent) { bad++; nodata_after_fin = 0; printf("stress it %d: shutdown(WR) got %llu sent %llu rerr %d\n", it, (unsigned long long)s.got, (unsigned long long)s.sent, s.rerr); }
            char x[16];
            if (recv(s.b, x, sizeof x, 0) != 0) { bad++; nodata_after_fin = 0; printf("stress it %d: data after FIN\n", it); }
        }
        if (s.werr != EPIPE && s.werr != ECONNRESET && s.werr != EBADF && s.werr != ENOTCONN) { bad++; printf("stress it %d case %d: writer errno %d\n", it, c, s.werr); }
        if (s.rerr > 0 && s.rerr != ECONNRESET && s.rerr != EBADF && s.rerr != EPIPE && s.rerr != ENOTCONN) { bad++; printf("stress it %d case %d: reader errno %d\n", it, c, s.rerr); }
        if (c != 1 && c != 2) close(s.a);
        if (c != 3 && c != 4 && c != 5) close(s.b);
        if (c == 1 || c == 2) { /* a already closed */ }
        if (bad > 20) break;
    }
    CHECK("stress_no_data_mismatch_or_error", bad == 0);
    CHECK("stress_no_data_after_fin", nodata_after_fin);
    int rows = -1;
    for (int i = 0; i < 180; i++) {
        rows = tcp_rows();
        if (rows <= base) break;
        sleep(1);
    }
    printf("stress: %d iterations, tcp rows base %d now %d\n", iters, base, rows);
    CHECK("stress_no_socket_leak", rows >= 0 && rows <= base);
}

/* ---- 3. MSG_PEEK on large buffers, faulting buffers ---- */
static int wait_queued(int fd, int want) {
    for (int i = 0; i < 5000; i++) {
        int q = 0;
        ioctl(fd, FIONREAD, &q);
        if (q >= want) return q;
        usleep(1000);
    }
    return -1;
}
static uint64_t g_peek_seed = 4242;
static void *peek_writer(void *p) {
    int fd = *(int *)p;
    size_t total = 1 << 20, off = 0;
    uint8_t *buf = malloc(65536);
    while (off < total) {
        size_t n = total - off < 65536 ? total - off : 65536;
        fill(buf, g_peek_seed, off, n);
        size_t s = 0;
        while (s < n) { ssize_t r = send(fd, buf + s, n - s, MSG_NOSIGNAL); if (r < 0) { if (errno == EINTR) continue; goto out; } s += r; }
        off += n;
    }
out:
    free(buf);
    return 0;
}
static void test_peek(void) {
    int a, b;
    if (pair(&a, &b) < 0) { CHECK("peek_pair", 0); return; }
    pthread_t w; pthread_create(&w, 0, peek_writer, &a);
    uint8_t *b1 = malloc(256 * 1024), *b2 = malloc(256 * 1024);
    int q = wait_queued(b, 16 * 1024);
    CHECK("peek_queued_16k", q >= 16 * 1024);
    ssize_t p1 = recv(b, b1, 128 * 1024, MSG_PEEK);
    ssize_t p2 = recv(b, b2, 128 * 1024, MSG_PEEK);
    CHECK("peek_twice_same", p1 > 0 && p2 >= p1 && !memcmp(b1, b2, p1));
    CHECK("peek_matches_pattern", p1 > 0 && check(b1, g_peek_seed, 0, p1) == (size_t)p1);
    int q2 = 0; ioctl(b, FIONREAD, &q2);
    CHECK("peek_does_not_consume", q2 >= q);
    ssize_t r1 = recv(b, b2, 64 * 1024, MSG_PEEK);
    ssize_t r2 = recv(b, b1, 64 * 1024, 0);
    CHECK("peek_then_recv_same", r1 > 0 && r2 > 0 && !memcmp(b1, b2, r1 < r2 ? r1 : r2));
    uint64_t off = r2 > 0 ? r2 : 0;
    ssize_t p3 = recv(b, b2, 100 * 1024, MSG_PEEK);
    CHECK("peek_after_partial_recv_offset", p3 > 0 && check(b2, g_peek_seed, off, p3) == (size_t)p3);
    // drain the rest and verify the whole 1 MiB
    int ok = r2 > 0 && check(b1, g_peek_seed, 0, r2) == (size_t)r2;
    while (ok && off < (1 << 20)) {
        ssize_t r = recv(b, b1, 200 * 1024, 0);
        if (r <= 0) { ok = 0; break; }
        if (check(b1, g_peek_seed, off, r) != (size_t)r) ok = 0;
        off += r;
    }
    CHECK("peek_stream_intact_1mib", ok && off == (1 << 20));
    pthread_join(w, 0);
    close(a); close(b);

    /* Faulting user buffers: [A][B][hole]. */
    size_t pg = 4096;
    uint8_t *m = mmap(0, 3 * pg, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    mprotect(m + 2 * pg, pg, PROT_NONE);
    if (pair(&a, &b) < 0) { CHECK("fault_pair", 0); return; }
    uint8_t *ref = malloc(1 << 17);
    fill(ref, 99, 0, 1 << 17);
    // send from a buffer with a hole: short count (8192) or EFAULT; the stream stays in step with what was accepted
    memcpy(m, ref, 2 * pg);
    ssize_t sn = send(a, m, 3 * pg, MSG_NOSIGNAL);
    size_t acc = sn > 0 ? sn : 0;
    CHECK("fault_send_short_or_efault", (sn == (ssize_t)(2 * pg)) || (sn < 0 && errno == EFAULT));
    send(a, ref + acc, 4 * pg, MSG_NOSIGNAL);
    uint8_t *g = malloc(1 << 17);
    size_t got = 0; int rok = 1;
    while (got < acc + 4 * pg) {
        ssize_t r = recv(b, g + got, acc + 4 * pg - got, 0);
        if (r <= 0) { rok = 0; break; }
        got += r;
    }
    CHECK("fault_send_stream_consistent", rok && memcmp(g, ref, acc) == 0 && memcmp(g + acc, ref + acc, 4 * pg) == 0);
    // recv into a buffer with a hole
    send(a, ref, 6 * pg, MSG_NOSIGNAL);
    wait_queued(b, 6 * pg);
    ssize_t rn = recv(b, m, 3 * pg, 0);
    CHECK("fault_recv_short_or_efault", (rn == (ssize_t)(2 * pg) && !memcmp(m, ref, 2 * pg)) || (rn < 0 && errno == EFAULT));
    // Whatever was consumed, the rest arrives in order: find where it resumes.
    ssize_t rr = recv(b, g, 6 * pg, 0);
    size_t resume = 0;
    int found = 0;
    for (size_t c = 0; c <= 6 * pg && rr > 0; c += pg) if (c + rr <= 6 * pg + 1 && !memcmp(g, ref + c, rr)) { resume = c; found = 1; break; }
    CHECK("fault_recv_ring_consistent", found && (rn > 0 ? resume == (size_t)rn : (resume == 0 || resume == 3 * pg)));
    (void)resume;
    close(a); close(b);
    munmap(m, 3 * pg);
    free(ref); free(g); free(b1); free(b2);
}

/* What pasta does with every stream it forwards: peek with the bytes it has seen in a first iovec, throw acknowledged
 * bytes away with recv(NULL, MSG_TRUNC), ask for SO_PEEK_OFF. */
static void test_pasta(void) {
    int a, b;
    if (pair(&a, &b) < 0) { CHECK("pasta_pair", 0); return; }
    static uint8_t ref[40000], seen[40000], x[40000], y[40000];
    fill(ref, 7, 0, sizeof ref);
    int off = 0;
    errno = 0;
    int so = setsockopt(b, SOL_SOCKET, SO_PEEK_OFF, &off, sizeof off);
    int peek_off = so == 0;
    CHECK("pasta_peek_off_honest", peek_off || errno == EOPNOTSUPP);
    if (peek_off) { off = -1; setsockopt(b, SOL_SOCKET, SO_PEEK_OFF, &off, sizeof off); }
    CHECK("pasta_send_head", send(a, ref, 150, 0) == 150 && wait_queued(b, 150) >= 150);
    CHECK("pasta_peek_head", recv(b, x, sizeof x, MSG_PEEK) == 150 && !memcmp(x, ref, 150));
    CHECK("pasta_send_body", send(a, ref + 150, 25, 0) == 25 && wait_queued(b, 175) >= 175);
    struct iovec v[3] = { { seen, 150 }, { x, 10 }, { y, sizeof y } };
    struct msghdr m = { .msg_iov = v, .msg_iovlen = 3 };
    memset(x, 0, 200); memset(y, 0, 200);
    ssize_t n = recvmsg(b, &m, MSG_PEEK | MSG_DONTWAIT);
    CHECK("pasta_peek_past_seen", n == 175 && !memcmp(seen, ref, 150) && !memcmp(x, ref + 150, 10) && !memcmp(y, ref + 160, 15));
    CHECK("pasta_peek_trunc", recv(b, NULL, 100, MSG_PEEK | MSG_TRUNC | MSG_DONTWAIT) == 100);
    CHECK("pasta_discard", recv(b, NULL, 150, MSG_TRUNC | MSG_DONTWAIT) == 150);
    CHECK("pasta_rest", recv(b, x, sizeof x, MSG_DONTWAIT) == 25 && !memcmp(x, ref + 150, 25));
    errno = 0;
    CHECK("pasta_discard_empty", recv(b, NULL, 10, MSG_TRUNC | MSG_DONTWAIT) == -1 && errno == EAGAIN);
    /* Without MSG_TRUNC a NULL buffer is an error and takes nothing. */
    CHECK("pasta_send_large", send(a, ref, sizeof ref, 0) == (ssize_t)sizeof ref && wait_queued(b, sizeof ref) >= (int)sizeof ref);
    errno = 0;
    CHECK("pasta_null_efault", recv(b, NULL, 100, MSG_DONTWAIT) == -1 && errno == EFAULT);
    v[0].iov_len = 20000; v[1].iov_len = 7; v[2].iov_len = sizeof y;
    n = recvmsg(b, &m, MSG_PEEK | MSG_DONTWAIT);
    CHECK("pasta_peek_large", n == (ssize_t)sizeof ref && !memcmp(seen, ref, 20000) && !memcmp(x, ref + 20000, 7) && !memcmp(y, ref + 20007, sizeof ref - 20007));
    CHECK("pasta_discard_large", recv(b, NULL, 20000, MSG_TRUNC | MSG_DONTWAIT) == 20000);
    CHECK("pasta_rest_large", recv(b, x, sizeof x, MSG_DONTWAIT) == 20000 && !memcmp(x, ref + 20000, 20000));
    close(a);
    struct pollfd p = { .fd = b, .events = POLLIN };
    poll(&p, 1, 5000);
    CHECK("pasta_discard_eof", recv(b, NULL, 10, MSG_TRUNC) == 0);
    close(b);
}

int main(void) {
    signal(SIGPIPE, SIG_IGN);
    listen_lo();
    test_peek();
    test_pasta();
    test_streams();
    test_stress();
    printf("tcpresv: %d passed, %d failed\n", npass, nfail);
    return nfail ? 1 : 0;
}
