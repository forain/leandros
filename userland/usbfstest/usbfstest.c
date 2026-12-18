// usbfstest: drives /dev/bus/usb/BBB/DDD the way libusb does (usbfs ioctls, URBs, poll + reap).
//   usbfstest storage <node> <pattern>   BOT INQUIRY + READ(10) through URBs and sync BULK, discard, claim errors
//   usbfstest kbd <node>                 interrupt IN URB completes on a key press (host sends it)
//   usbfstest unplug <node>              pending interrupt URB, POLLHUP/ENODEV after device_del, reap after disconnect
//   usbfstest hold <node>                claim, leave an interrupt IN URB pending, sleep (rmmod EBUSY / idle CPU / unload after close)
//   usbfstest list                       print every node with vid:pid
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

struct ctrl { uint8_t rt, rq; uint16_t v, i, l; uint32_t timeout; void *data; };
struct bulk { uint32_t ep, len, timeout; void *data; };
struct urb {
    uint8_t type, endpoint; int status; unsigned flags; void *buffer; int buffer_length, actual_length,
        start_frame, number_of_packets, error_count; unsigned signr; void *usercontext;
};
struct setif { uint32_t iface, alt; };
struct conninfo { uint32_t devnum; uint8_t slow; };

#define U_CONTROL _IOWR('U', 0, struct ctrl)
#define U_BULK _IOWR('U', 2, struct bulk)
#define U_SETINTERFACE _IOR('U', 4, struct setif)
#define U_SUBMITURB _IOR('U', 10, struct urb)
#define U_DISCARDURB _IO('U', 11)
#define U_REAPURBNDELAY _IOW('U', 13, void *)
#define U_CLAIM _IOR('U', 15, unsigned)
#define U_RELEASE _IOR('U', 16, unsigned)
#define U_CONNECTINFO _IOW('U', 17, struct conninfo)
#define U_CLEAR_HALT _IOR('U', 21, unsigned)
#define U_CAPS _IOR('U', 26, uint32_t)
#define U_GETSPEED _IO('U', 31)
#define U_GETDRIVER _IOW('U', 8, char[260])

static int fails;
#define CHECK(c, ...) do { if (c) printf("PASS " __VA_ARGS__); else { printf("FAIL " __VA_ARGS__); fails++; } printf("\n"); } while (0)

struct dev { int fd; uint8_t desc[1024]; int n; uint16_t vid, pid; };

static int opendev(struct dev *d, const char *path) {
    d->fd = open(path, O_RDWR);
    if (d->fd < 0) { printf("FAIL open %s errno=%d\n", path, errno); return -1; }
    d->n = read(d->fd, d->desc, sizeof d->desc);
    if (d->n < 18) { printf("FAIL read descriptors n=%d\n", d->n); return -1; }
    d->vid = d->desc[8] | d->desc[9] << 8; d->pid = d->desc[10] | d->desc[11] << 8;
    return 0;
}

// first interface of the given class (0 = any); fills the endpoints found
struct ifc { int num; int cls, sub, proto; int ep_in, ep_out, ep_intr_in; };
static int find_if(struct dev *d, int cls, struct ifc *o) {
    int i = 18, cur = 0; memset(o, 0, sizeof *o); o->ep_in = o->ep_out = o->ep_intr_in = -1;
    while (i + 2 <= d->n) {
        int l = d->desc[i]; if (l < 2) break;
        if (d->desc[i + 1] == 4) {
            if (cur) break;
            if (cls == 0 || d->desc[i + 5] == cls) { cur = 1; o->num = d->desc[i + 2]; o->cls = d->desc[i + 5]; o->sub = d->desc[i + 6]; o->proto = d->desc[i + 7]; }
        } else if (d->desc[i + 1] == 5 && cur) {
            int a = d->desc[i + 2], t = d->desc[i + 3] & 3;
            if (t == 2) { if (a & 0x80) o->ep_in = a; else o->ep_out = a; }
            if (t == 3 && (a & 0x80)) o->ep_intr_in = a;
        }
        i += l;
    }
    return cur ? 0 : -1;
}

static int submit(int fd, struct urb *u, int type, int ep, void *buf, int len) {
    memset(u, 0, sizeof *u); u->type = type; u->endpoint = ep; u->buffer = buf; u->buffer_length = len; u->usercontext = u;
    return ioctl(fd, U_SUBMITURB, u);
}
// wait for POLLOUT then reap; returns the reaped urb or NULL
static struct urb *reap(int fd, int ms) {
    struct pollfd p = { fd, POLLOUT, 0 };
    int r = poll(&p, 1, ms);
    if (r <= 0 || !(p.revents & POLLOUT)) return NULL;
    void *got = NULL;
    if (ioctl(fd, U_REAPURBNDELAY, &got) < 0) return NULL;
    return got;
}

static int bot(int fd, struct ifc *f, const uint8_t *cdb, int cl, void *data, int dl, int in, uint8_t *st) {
    uint8_t cbw[31] = { 'U', 'S', 'B', 'C', 1, 0, 0, 0 };
    memcpy(cbw + 8, &dl, 4); cbw[12] = in ? 0x80 : 0; cbw[14] = cl; memcpy(cbw + 15, cdb, cl);
    struct urb u1, u2, u3; uint8_t csw[13];
    if (submit(fd, &u1, 3, f->ep_out, cbw, 31) < 0) return -1;
    struct urb *r = reap(fd, 5000); if (r != &u1 || r->status || r->actual_length != 31) return -2;
    if (dl) {
        if (submit(fd, &u2, 3, in ? f->ep_in : f->ep_out, data, dl) < 0) return -3;
        r = reap(fd, 5000); if (r != &u2 || r->status) return -4;
    }
    if (submit(fd, &u3, 3, f->ep_in, csw, 13) < 0) return -5;
    r = reap(fd, 5000); if (r != &u3 || r->status || r->actual_length != 13) return -6;
    if (memcmp(csw, "USBS", 4)) return -7;
    *st = csw[12];
    return 0;
}

static int t_storage(const char *path, const char *pat) {
    struct dev d; if (opendev(&d, path)) return 1;
    int fd = d.fd; struct ifc f;
    CHECK(find_if(&d, 8, &f) == 0 && f.ep_in > 0 && f.ep_out > 0, "descriptors: mass storage iface %d bulk in %02x out %02x (vid:pid %04x:%04x)", f.num, f.ep_in, f.ep_out, d.vid, d.pid);
    uint32_t caps = 0; CHECK(ioctl(fd, U_CAPS, &caps) == 0 && (caps & 0x08) && !(caps & 0x05), "GET_CAPABILITIES %#x (no ZERO_PACKET / BULK_CONTINUATION)", caps);
    struct conninfo ci; CHECK(ioctl(fd, U_CONNECTINFO, &ci) == 0 && ci.devnum != 0, "CONNECTINFO devnum %u", ci.devnum);
    CHECK(ioctl(fd, U_GETSPEED) > 0, "GET_SPEED");
    char drv[260] = {0}; errno = 0; CHECK(ioctl(fd, U_GETDRIVER, drv) < 0 && errno == ENODATA, "GETDRIVER -> ENODATA");
    // endpoint of an interface that is not claimed yet
    struct bulk b0 = { (unsigned)f.ep_in, 8, 100, drv }; errno = 0;
    CHECK(ioctl(fd, U_BULK, &b0) < 0 && errno == EINVAL, "BULK before CLAIM -> EINVAL (errno %d)", errno);
    unsigned ifn = f.num; CHECK(ioctl(fd, U_CLAIM, &ifn) == 0, "CLAIMINTERFACE");
    int fd2 = open(path, O_RDWR); errno = 0; unsigned ifn2 = f.num;
    CHECK(fd2 >= 0 && ioctl(fd2, U_CLAIM, &ifn2) < 0 && errno == EBUSY, "second open cannot claim (EBUSY)"); if (fd2 >= 0) close(fd2);
    // sync control: GET_DESCRIPTOR(device)
    uint8_t dd[18]; struct ctrl c = { 0x80, 6, 0x0100, 0, 18, 1000, dd };
    CHECK(ioctl(fd, U_CONTROL, &c) == 18 && !memcmp(dd + 8, d.desc + 8, 4), "CONTROL GET_DESCRIPTOR device matches read()");
    // control URB: GET_MAX_LUN (class, interface): data 1 byte, or STALL if the device has no LUNs
    uint8_t cu[9] = { 0xA1, 0xFE, 0, 0, (uint8_t)f.num, 0, 1, 0, 0xEE }; struct urb uc;
    CHECK(submit(fd, &uc, 2, 0, cu, 9) == 0, "SUBMITURB control");
    struct urb *r = reap(fd, 5000);
    CHECK(r == &uc && (r->status == 0 || r->status == -32), "control URB completes (status %d actual %d)", r ? r->status : 99, r ? r->actual_length : -1);
    // BOT through URBs: INQUIRY
    uint8_t inq[6] = { 0x12, 0, 0, 0, 36, 0 }, idata[36] = {0}, st = 9;
    int rc = bot(fd, &f, inq, 6, idata, 36, 1, &st);
    CHECK(rc == 0 && st == 0 && !memcmp(idata + 8, "QEMU", 4), "BOT INQUIRY via bulk URBs rc=%d st=%d vendor '%.8s'", rc, st, idata + 8);
    // READ(10) lba 0 x1 through URBs
    uint8_t rd[10] = { 0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0 }, sec[512]; memset(sec, 0, sizeof sec);
    rc = bot(fd, &f, rd, 10, sec, 512, 1, &st);
    if (rc == 0 && st == 1) rc = bot(fd, &f, rd, 10, sec, 512, 1, &st); // first command after power-on: unit attention
    CHECK(rc == 0 && st == 0 && !strncmp((char *)sec, pat, strlen(pat)), "READ(10) lba0 via URBs matches pattern rc=%d st=%d '%.16s'", rc, st, sec);
    // the same read through synchronous BULK ioctls
    uint8_t cbw[31] = { 'U', 'S', 'B', 'C', 2, 0, 0, 0, 0, 2, 0, 0, 0x80, 0, 10, 0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0 }; uint8_t csw[13];
    struct bulk b1 = { (unsigned)f.ep_out, 31, 2000, cbw }; int n1 = ioctl(fd, U_BULK, &b1);
    memset(sec, 0, sizeof sec); struct bulk b2 = { (unsigned)f.ep_in, 512, 2000, sec }; int n2 = ioctl(fd, U_BULK, &b2);
    struct bulk b3 = { (unsigned)f.ep_in, 13, 2000, csw }; int n3 = ioctl(fd, U_BULK, &b3);
    CHECK(n1 == 31 && n2 == 512 && n3 == 13 && !strncmp((char *)sec, pat, strlen(pat)) && csw[12] == 0, "sync BULK ioctls read the same sector (%d %d %d)", n1, n2, n3);
    // a sync BULK IN with no command pending: the device answers STALL (QEMU) or the call times out
    struct bulk b4 = { (unsigned)f.ep_in, 64, 200, sec }; errno = 0;
    CHECK(ioctl(fd, U_BULK, &b4) < 0 && (errno == ETIMEDOUT || errno == EPIPE), "BULK IN with no command -> ETIMEDOUT or EPIPE (errno %d)", errno);
    CHECK(ioctl(fd, U_CLEAR_HALT, &(unsigned){ (unsigned)f.ep_in }) == 0, "CLEAR_HALT");
    rc = bot(fd, &f, inq, 6, idata, 36, 1, &st);
    CHECK(rc == 0 && st == 0, "endpoint usable after the error (rc=%d)", rc);
    // per-endpoint ordering: READ(10) of 64 sectors; 32 queued 1 KiB IN URBs and then the CSW complete in submission order
    {
        enum { N = 32 };
        static uint8_t big[N][1024], ref[N * 1024]; static struct urb us[N + 1]; uint8_t cs[13], cs2[13];
        uint8_t cbwq[31] = { 'U', 'S', 'B', 'C', 7, 0, 0, 0, 0, 0x80, 0, 0, 0x80, 0, 10, 0x28, 0, 0, 0, 0, 0, 0, 0, 64, 0 };
        struct bulk bo = { (unsigned)f.ep_out, 31, 2000, cbwq };
        int okq = ioctl(fd, U_BULK, &bo) == 31;
        for (int k = 0; okq && k < N; k++) okq = submit(fd, &us[k], 3, f.ep_in, big[k], 1024) == 0;
        okq = okq && submit(fd, &us[N], 3, f.ep_in, cs, 13) == 0;
        int inorder = okq, got = 0;
        for (int k = 0; okq && k <= N; k++) {
            struct urb *q = reap(fd, 8000); got++;
            if (q != &us[k] || q->status || q->actual_length != (k < N ? 1024 : 13)) { inorder = 0; printf("# order: reap %d got %p status %d len %d\n", k, (void *)q, q ? q->status : 99, q ? q->actual_length : -1); break; }
        }
        CHECK(okq && inorder && got == N + 1 && !memcmp(cs, "USBS", 4), "32 queued bulk IN URBs + CSW complete in submission order");
        cbwq[4] = 8; struct bulk bo2 = { (unsigned)f.ep_out, 31, 2000, cbwq };
        struct bulk bi2 = { (unsigned)f.ep_in, N * 1024, 4000, ref }, bc2 = { (unsigned)f.ep_in, 13, 2000, cs2 };
        int m1 = ioctl(fd, U_BULK, &bo2), m2 = ioctl(fd, U_BULK, &bi2), m3 = ioctl(fd, U_BULK, &bc2);
        int same = m2 == N * 1024; for (int k = 0; same && k < N; k++) same = !memcmp(big[k], ref + k * 1024, 1024);
        CHECK(m1 == 31 && m3 == 13 && same, "ordered URB data equals one sync 32 KiB read (%d %d %d)", m1, m2, m3);
    }
    // memory cap: 1 MiB URBs queued behind an idle endpoint stop with ENOMEM before 16 MiB
    {
        enum { M = 20 }; static struct urb um[M]; uint8_t *mb = malloc(1 << 20); int sub = 0, nomem = 0;
        for (int k = 0; k < M; k++) { errno = 0; if (submit(fd, &um[k], 3, f.ep_in, mb, 1 << 20) == 0) sub++; else { nomem = errno == ENOMEM; break; } }
        CHECK(nomem && sub >= 8 && sub <= 16, "16 MiB per-description URB memory cap: %d URBs accepted, then ENOMEM (errno %d)", sub, errno);
        for (int k = 0; k < sub; k++) ioctl(fd, U_DISCARDURB, &um[k]);
        int back = 0; while (back < sub && reap(fd, 5000)) back++;
        CHECK(back == sub, "all %d queued URBs come back after DISCARDURB (%d)", sub, back);
        free(mb);
        CHECK(ioctl(fd, U_CLEAR_HALT, &(unsigned){ (unsigned)f.ep_in }) == 0, "CLEAR_HALT after the cap test");
        int rc2 = bot(fd, &f, inq, 6, idata, 36, 1, &st);
        CHECK(rc2 == 0 && st == 0, "endpoint usable after the cap test (rc=%d)", rc2);
    }
    CHECK(ioctl(fd, U_RELEASE, &ifn) == 0, "RELEASEINTERFACE");
    printf("STORAGE_DONE fails=%d\n", fails);
    return fails != 0;
}

static int t_kbd(const char *path) {
    struct dev d; if (opendev(&d, path)) return 1;
    struct ifc f; CHECK(find_if(&d, 3, &f) == 0 && f.ep_intr_in > 0, "descriptors: HID iface %d interrupt IN %02x", f.num, f.ep_intr_in);
    unsigned ifn = f.num; CHECK(ioctl(d.fd, U_CLAIM, &ifn) == 0, "CLAIMINTERFACE");
    uint8_t rep[8] = {0}; struct urb u, ud;
    // DISCARDURB: no key is down, so the interrupt IN URB stays pending; discard reaps it with -ENOENT
    CHECK(submit(d.fd, &ud, 1, f.ep_intr_in, rep, 8) == 0, "SUBMITURB pending interrupt IN");
    usleep(300000); struct pollfd pp = { d.fd, POLLOUT, 0 }; CHECK(poll(&pp, 1, 0) == 0, "no completion while pending");
    CHECK(ioctl(d.fd, U_DISCARDURB, &ud) == 0, "DISCARDURB");
    struct urb *rd_ = reap(d.fd, 3000); CHECK(rd_ == &ud && rd_->status == -2, "discarded URB reaps with -ENOENT (status %d)", rd_ ? rd_->status : 99);
    CHECK(submit(d.fd, &u, 1, f.ep_intr_in, rep, 8) == 0, "SUBMITURB interrupt IN");
    printf("KBD_READY\n"); fflush(stdout);
    struct urb *r = reap(d.fd, 30000);
    CHECK(r == &u && r->status == 0 && r->actual_length == 8 && (rep[2] != 0 || rep[0] != 0), "interrupt URB completed by the key press: %02x %02x %02x %02x", rep[0], rep[1], rep[2], rep[3]);
    printf("KBD_DONE fails=%d\n", fails);
    return fails != 0;
}

static int t_unplug(const char *path) {
    struct dev d; if (opendev(&d, path)) return 1;
    struct ifc f; CHECK(find_if(&d, 3, &f) == 0 && f.ep_intr_in > 0, "descriptors");
    unsigned ifn = f.num; CHECK(ioctl(d.fd, U_CLAIM, &ifn) == 0, "CLAIMINTERFACE");
    uint8_t rep[8] = {0}; struct urb u;
    // drain reports an earlier key press left queued in the device, then leave one URB pending
    for (int k = 0; k < 8; k++) {
        if (submit(d.fd, &u, 1, f.ep_intr_in, rep, 8)) break;
        if (reap(d.fd, 400)) continue;
        ioctl(d.fd, U_DISCARDURB, &u); reap(d.fd, 2000); break;
    }
    CHECK(submit(d.fd, &u, 1, f.ep_intr_in, rep, 8) == 0, "SUBMITURB interrupt IN");
    printf("UNPLUG_READY\n"); fflush(stdout);
    // the pending URB fails first (POLLOUT, its device is already off the port), the node reports HUP once the hot-plug scan ran
    struct pollfd p = { d.fd, POLLOUT, 0 }; int r = 0;
    for (int k = 0; k < 400; k++) {
        p.revents = 0; r = poll(&p, 1, 100);
        if (r == 1 && (p.revents & POLLHUP)) break;
        usleep(100000);
    }
    CHECK(r == 1 && (p.revents & (POLLHUP | POLLERR)) == (POLLHUP | POLLERR), "POLLHUP|POLLERR after unplug (revents %#x)", p.revents);
    errno = 0; CHECK(ioctl(d.fd, U_GETSPEED) < 0 && errno == ENODEV, "ioctl after unplug -> ENODEV (errno %d)", errno);
    struct urb *g = reap(d.fd, 3000); CHECK(g == &u && u.status == -19, "pending URB reaped after disconnect with -ENODEV (status %d)", g ? g->status : 99);
    close(d.fd);
    printf("UNPLUG_DONE fails=%d\n", fails);
    return fails != 0;
}

static int t_hold(const char *path) {
    struct dev d; if (opendev(&d, path)) return 1;
    struct ifc f; CHECK(find_if(&d, 3, &f) == 0 && f.ep_intr_in > 0, "descriptors");
    unsigned ifn = f.num; CHECK(ioctl(d.fd, U_CLAIM, &ifn) == 0, "CLAIMINTERFACE");
    static uint8_t rep[8]; static struct urb u;
    for (int k = 0; k < 8; k++) { // drain a report an earlier key press left in the device
        if (submit(d.fd, &u, 1, f.ep_intr_in, rep, 8)) break;
        if (reap(d.fd, 400)) continue;
        ioctl(d.fd, U_DISCARDURB, &u); reap(d.fd, 2000); break;
    }
    CHECK(submit(d.fd, &u, 1, f.ep_intr_in, rep, 8) == 0, "SUBMITURB pending interrupt IN");
    printf("HOLD_READY\n"); fflush(stdout);
    sleep(600);
    return 0;
}

static int t_list(void) {
    char p[64];
    for (int b = 1; b < 10; b++) for (int a = 1; a < 128; a++) {
        snprintf(p, sizeof p, "/dev/bus/usb/%03d/%03d", b, a);
        struct dev d; if (access(p, F_OK)) continue;
        if (opendev(&d, p) == 0) { printf("NODE %s %04x:%04x\n", p, d.vid, d.pid); close(d.fd); }
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc >= 2 && !strcmp(argv[1], "list")) return t_list();
    if (argc >= 4 && !strcmp(argv[1], "storage")) return t_storage(argv[2], argv[3]);
    if (argc >= 3 && !strcmp(argv[1], "kbd")) return t_kbd(argv[2]);
    if (argc >= 3 && !strcmp(argv[1], "hold")) return t_hold(argv[2]);
    if (argc >= 3 && !strcmp(argv[1], "unplug")) return t_unplug(argv[2]);
    fprintf(stderr, "usage: usbfstest list | storage <node> <pattern> | kbd <node> | unplug <node>\n");
    return 2;
}
