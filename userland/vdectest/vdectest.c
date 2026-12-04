// vdectest (lane v4l2m2m): exercises the kernel V4L2 memory-to-memory framework
// through the virtual "vdec-test" decoder: a stateful node (/dev/video10), a
// stateless request-API node (/dev/video11) and the media controller
// (/dev/media0). Every ioctl struct is the stock Linux uapi layout; the
// _Static_asserts below pin sizes, offsets and ioctl numbers to the values
// the Linux headers produce on LP64 (x86_64 and aarch64).
#include <errno.h>
#include <fcntl.h>
#include <linux/media.h>
#include <linux/videodev2.h>
#include <dirent.h>
#include <poll.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

// ── ABI pins (values generated from the Linux 6.x uapi headers) ─────────────
_Static_assert(sizeof(struct v4l2_capability) == 104, "v4l2_capability");
_Static_assert(sizeof(struct v4l2_format) == 208, "v4l2_format");
_Static_assert(sizeof(struct v4l2_requestbuffers) == 20, "v4l2_requestbuffers");
_Static_assert(sizeof(struct v4l2_create_buffers) == 256, "v4l2_create_buffers");
_Static_assert(sizeof(struct v4l2_buffer) == 88, "v4l2_buffer");
_Static_assert(sizeof(struct v4l2_plane) == 64, "v4l2_plane");
_Static_assert(sizeof(struct v4l2_exportbuffer) == 64, "v4l2_exportbuffer");
_Static_assert(sizeof(struct v4l2_event) == 136, "v4l2_event");
_Static_assert(sizeof(struct v4l2_event_subscription) == 32, "v4l2_event_subscription");
_Static_assert(sizeof(struct v4l2_decoder_cmd) == 72, "v4l2_decoder_cmd");
_Static_assert(sizeof(struct v4l2_ext_controls) == 32, "v4l2_ext_controls");
_Static_assert(sizeof(struct v4l2_ext_control) == 20, "v4l2_ext_control");
_Static_assert(sizeof(struct v4l2_query_ext_ctrl) == 232, "v4l2_query_ext_ctrl");
_Static_assert(sizeof(struct v4l2_selection) == 64, "v4l2_selection");
_Static_assert(sizeof(struct media_device_info) == 256, "media_device_info");
_Static_assert(sizeof(struct media_v2_topology) == 72, "media_v2_topology");
_Static_assert(sizeof(struct media_v2_entity) == 96, "media_v2_entity");
_Static_assert(sizeof(struct media_v2_interface) == 112, "media_v2_interface");
_Static_assert(sizeof(struct media_v2_pad) == 32, "media_v2_pad");
_Static_assert(sizeof(struct media_v2_link) == 40, "media_v2_link");
_Static_assert(offsetof(struct v4l2_create_buffers, format) == 16, "create_bufs.format");
_Static_assert(offsetof(struct v4l2_create_buffers, capabilities) == 224, "create_bufs.caps");
_Static_assert(offsetof(struct v4l2_buffer, m) == 64, "buffer.m");
_Static_assert(offsetof(struct v4l2_buffer, length) == 72, "buffer.length");
_Static_assert(offsetof(struct v4l2_buffer, request_fd) == 80, "buffer.request_fd");
_Static_assert(offsetof(struct v4l2_event, pending) == 72, "event.pending");
_Static_assert(offsetof(struct v4l2_event, id) == 96, "event.id");
_Static_assert(offsetof(struct v4l2_ext_controls, request_fd) == 12, "ext_controls.request_fd");
_Static_assert(offsetof(struct v4l2_ext_controls, controls) == 24, "ext_controls.controls");
_Static_assert(offsetof(struct media_v2_topology, ptr_links) == 64, "topology.ptr_links");
_Static_assert(offsetof(struct media_v2_interface, devnode) == 48, "interface.devnode");
_Static_assert(VIDIOC_QBUF == 0xC058560Fu, "QBUF nr");
_Static_assert(VIDIOC_DQBUF == 0xC0585611u, "DQBUF nr");
_Static_assert(VIDIOC_EXPBUF == 0xC0405610u, "EXPBUF nr");
_Static_assert(VIDIOC_CREATE_BUFS == 0xC100565Cu, "CREATE_BUFS nr");
_Static_assert(VIDIOC_DQEVENT == 0x80885659u, "DQEVENT nr");
_Static_assert(VIDIOC_DECODER_CMD == 0xC0485660u, "DECODER_CMD nr");
_Static_assert(VIDIOC_S_EXT_CTRLS == 0xC0205648u, "S_EXT_CTRLS nr");
_Static_assert(MEDIA_IOC_G_TOPOLOGY == 0xC0487C04u, "G_TOPOLOGY nr");
_Static_assert(MEDIA_IOC_REQUEST_ALLOC == 0x80047C05u, "REQUEST_ALLOC nr");
_Static_assert(MEDIA_REQUEST_IOC_QUEUE == 0x7C80u, "REQUEST_QUEUE nr");

#define CID_VDEC_PARAMS 0x00A40FF0u
#define CID_VDEC_DYN 0x00A40FF1u
#define CID_VDEC_MODE 0x00A40FF2u
#define CID_VDEC_RATE 0x00A40FF3u
#define FOURCC(a, b, c, d) ((uint32_t)(a) | ((uint32_t)(b) << 8) | ((uint32_t)(c) << 16) | ((uint32_t)(d) << 24))
#define PF_VDT1 FOURCC('V', 'D', 'T', '1')
#define PF_VDTS FOURCC('V', 'D', 'T', 'S')
#define OUTMP V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE
#define CAPMP V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE

static int g_pass, g_fail;
#define CHECK(c, ...) do { if (c) { g_pass++; } else { g_fail++; printf("vdectest: FAIL line %d: ", __LINE__); printf(__VA_ARGS__); printf(" (errno %d)\n", errno); } } while (0)
#define SECTION(n) printf("vdectest: -- %s\n", n)

static int ioc(int fd, unsigned long cmd, void *arg) {
    int r;
    do { r = ioctl(fd, cmd, arg); } while (r < 0 && errno == EINTR);
    return r;
}

static unsigned al16(unsigned v) { return (v + 15) & ~15u; }

// The vdec-test "codec": mirrors the kernel's render().
static int verify_nv12(const uint8_t *p, unsigned w, unsigned h, unsigned seq) {
    unsigned aw = al16(w), ah = al16(h);
    for (unsigned y = 0; y < ah; y++)
        for (unsigned x = 0; x < aw; x++)
            if (p[y * aw + x] != (uint8_t)(x + 2 * y + 3 * seq)) return 0;
    const uint8_t *uv = p + aw * ah;
    for (unsigned cy = 0; cy < ah / 2; cy++)
        for (unsigned cx = 0; cx < aw / 2; cx++) {
            if (uv[cy * aw + 2 * cx] != (uint8_t)(3 * cx + cy + seq)) return 0;
            if (uv[cy * aw + 2 * cx + 1] != (uint8_t)(cx + 5 * cy + 2 * seq)) return 0;
        }
    return 1;
}

struct bufmap { void *p; size_t len; };

static int set_fmt(int fd, unsigned type, unsigned pf, unsigned w, unsigned h, struct v4l2_format *f) {
    memset(f, 0, sizeof *f);
    f->type = type;
    if (type == OUTMP || type == CAPMP) {
        f->fmt.pix_mp.width = w; f->fmt.pix_mp.height = h; f->fmt.pix_mp.pixelformat = pf;
    } else {
        f->fmt.pix.width = w; f->fmt.pix.height = h; f->fmt.pix.pixelformat = pf;
    }
    return ioc(fd, VIDIOC_S_FMT, f);
}

static int get_fmt(int fd, unsigned type, struct v4l2_format *f) {
    memset(f, 0, sizeof *f);
    f->type = type;
    return ioc(fd, VIDIOC_G_FMT, f);
}

static int reqbufs(int fd, unsigned type, unsigned n, unsigned *caps) {
    struct v4l2_requestbuffers rb;
    memset(&rb, 0, sizeof rb);
    rb.count = n; rb.type = type; rb.memory = V4L2_MEMORY_MMAP;
    if (ioc(fd, VIDIOC_REQBUFS, &rb) < 0) return -1;
    if (caps) *caps = rb.capabilities;
    return (int)rb.count;
}

static int map_bufs(int fd, unsigned type, unsigned n, struct bufmap *m) {
    for (unsigned i = 0; i < n; i++) {
        struct v4l2_plane pl[1];
        struct v4l2_buffer b;
        memset(pl, 0, sizeof pl); memset(&b, 0, sizeof b);
        b.type = type; b.memory = V4L2_MEMORY_MMAP; b.index = i;
        size_t len, off;
        if (type == OUTMP || type == CAPMP) { b.m.planes = pl; b.length = 1; }
        if (ioc(fd, VIDIOC_QUERYBUF, &b) < 0) return -1;
        if (type == OUTMP || type == CAPMP) { len = pl[0].length; off = pl[0].m.mem_offset; }
        else { len = b.length; off = b.m.offset; }
        m[i].len = len;
        m[i].p = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, (off_t)off);
        if (m[i].p == MAP_FAILED) return -1;
    }
    return 0;
}

static int qbuf(int fd, unsigned type, unsigned idx, unsigned used, int req_fd, const struct timeval *ts) {
    struct v4l2_plane pl[1];
    struct v4l2_buffer b;
    memset(pl, 0, sizeof pl); memset(&b, 0, sizeof b);
    b.type = type; b.memory = V4L2_MEMORY_MMAP; b.index = idx;
    if (type == OUTMP || type == CAPMP) { b.m.planes = pl; b.length = 1; pl[0].bytesused = used; }
    else b.bytesused = used;
    if (ts) b.timestamp = *ts;
    if (req_fd >= 0) { b.flags |= V4L2_BUF_FLAG_REQUEST_FD; b.request_fd = req_fd; }
    return ioc(fd, VIDIOC_QBUF, &b);
}

// DQBUF; returns the buffer index or -errno.
static int dqbuf(int fd, unsigned type, struct v4l2_buffer *b, unsigned *used) {
    struct v4l2_plane pl[1];
    memset(pl, 0, sizeof pl); memset(b, 0, sizeof *b);
    b->type = type; b->memory = V4L2_MEMORY_MMAP;
    if (type == OUTMP || type == CAPMP) { b->m.planes = pl; b->length = 1; }
    if (ioc(fd, VIDIOC_DQBUF, b) < 0) return -errno;
    if (used) *used = (type == OUTMP || type == CAPMP) ? pl[0].bytesused : b->bytesused;
    return (int)b->index;
}

static void hdr(void *p, unsigned w, unsigned h, unsigned seq) {
    uint8_t *d = p;
    memcpy(d, "VDT1", 4);
    d[4] = w & 0xFF; d[5] = w >> 8; d[6] = h & 0xFF; d[7] = h >> 8;
    memcpy(d + 8, &seq, 4);
    memset(d + 12, 0, 4);
}

static int stream(int fd, unsigned type, int on) {
    int t = (int)type;
    return ioc(fd, on ? VIDIOC_STREAMON : VIDIOC_STREAMOFF, &t);
}

static int pollev(int fd, short ev) {
    struct pollfd p = { .fd = fd, .events = ev };
    int r = poll(&p, 1, 500);
    return r > 0 ? p.revents : 0;
}

static int dqevent(int fd, struct v4l2_event *e) {
    memset(e, 0, sizeof *e);
    return ioc(fd, VIDIOC_DQEVENT, e);
}

static int subscribe(int fd, unsigned type) {
    struct v4l2_event_subscription s;
    memset(&s, 0, sizeof s);
    s.type = type;
    return ioc(fd, VIDIOC_SUBSCRIBE_EVENT, &s);
}

static int decoder_cmd(int fd, unsigned long ioc_cmd, unsigned cmd) {
    struct v4l2_decoder_cmd c;
    memset(&c, 0, sizeof c);
    c.cmd = cmd;
    return ioc(fd, ioc_cmd, &c);
}

// Export CAPTURE buffer `idx`, map the dma-buf and compare it with the MMAP view; try a DRM import.
static void check_expbuf(int fd, unsigned type, unsigned idx, const struct bufmap *m, unsigned w, unsigned h, unsigned seq) {
    struct v4l2_exportbuffer e;
    memset(&e, 0, sizeof e);
    e.type = type; e.index = idx; e.flags = O_RDWR | O_CLOEXEC;
    CHECK(ioc(fd, VIDIOC_EXPBUF, &e) == 0 && e.fd >= 3, "EXPBUF");
    if (e.fd < 3) return;
    struct stat st;
    CHECK(fstat(e.fd, &st) == 0 && (size_t)st.st_size >= m->len, "dmabuf size %ld >= %zu", (long)st.st_size, m->len);
    void *p = mmap(NULL, m->len, PROT_READ, MAP_SHARED, e.fd, 0);
    CHECK(p != MAP_FAILED, "mmap dmabuf");
    if (p != MAP_FAILED) {
        CHECK(memcmp(p, m->p, m->len) == 0, "dmabuf view == MMAP view");
        CHECK(verify_nv12(p, w, h, seq), "dmabuf pixels seq %u", seq);
        munmap(p, m->len);
    }
    int dfd = e.fd;
    struct v4l2_exportbuffer bad;
    memset(&bad, 0, sizeof bad);
    bad.type = type; bad.index = 99;
    CHECK(ioc(fd, VIDIOC_EXPBUF, &bad) < 0 && errno == EINVAL, "EXPBUF bad index -> EINVAL");
    close(dfd);
}

static void check_drm_import(int fd, unsigned type, unsigned idx) {
    int drm = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    if (drm < 0) { printf("vdectest: skip DRM import (no /dev/dri/card0)\n"); return; }
    struct v4l2_exportbuffer e;
    memset(&e, 0, sizeof e);
    e.type = type; e.index = idx; e.flags = O_RDWR | O_CLOEXEC;
    if (ioc(fd, VIDIOC_EXPBUF, &e) < 0) { CHECK(0, "EXPBUF for import"); close(drm); return; }
    uint32_t ph[3] = { 0, 0, (uint32_t)e.fd };
    int r = ioctl(drm, 0xC00C642E, ph); // DRM_IOCTL_PRIME_FD_TO_HANDLE
    CHECK(r == 0 && ph[0] != 0, "PRIME_FD_TO_HANDLE of an EXPBUF dma-buf (handle %u)", ph[0]);
    if (r == 0) { uint32_t cl[2] = { ph[0], 0 }; ioctl(drm, 0x40086409, cl); } // DRM_IOCTL_GEM_CLOSE
    close(e.fd);
    close(drm);
}

// ── ABI/probe ───────────────────────────────────────────────────────────────
static void test_probe(void) {
    SECTION("probe");
    int fd = open("/dev/video10", O_RDWR | O_NONBLOCK);
    CHECK(fd >= 0, "open /dev/video10");
    if (fd < 0) return;
    struct v4l2_capability cap;
    memset(&cap, 0, sizeof cap);
    CHECK(ioc(fd, VIDIOC_QUERYCAP, &cap) == 0, "QUERYCAP");
    CHECK(!strcmp((char *)cap.driver, "vdec-test"), "driver '%s'", cap.driver);
    CHECK(cap.device_caps & V4L2_CAP_VIDEO_M2M_MPLANE, "M2M_MPLANE");
    CHECK(cap.device_caps & V4L2_CAP_STREAMING, "STREAMING");
    CHECK((cap.capabilities & V4L2_CAP_DEVICE_CAPS) != 0, "DEVICE_CAPS bit");

    struct v4l2_fmtdesc fd_;
    memset(&fd_, 0, sizeof fd_);
    fd_.type = OUTMP;
    CHECK(ioc(fd, VIDIOC_ENUM_FMT, &fd_) == 0 && fd_.pixelformat == PF_VDT1 && (fd_.flags & V4L2_FMT_FLAG_COMPRESSED), "ENUM_FMT OUTPUT");
    CHECK((fd_.flags & V4L2_FMT_FLAG_DYN_RESOLUTION) != 0, "stateful OUTPUT format is DYN_RESOLUTION");
    fd_.index = 1;
    CHECK(ioc(fd, VIDIOC_ENUM_FMT, &fd_) < 0 && errno == EINVAL, "ENUM_FMT end");
    memset(&fd_, 0, sizeof fd_);
    fd_.type = CAPMP;
    CHECK(ioc(fd, VIDIOC_ENUM_FMT, &fd_) == 0 && fd_.pixelformat == V4L2_PIX_FMT_NV12, "ENUM_FMT CAPTURE NV12");
    struct v4l2_frmsizeenum fs;
    memset(&fs, 0, sizeof fs);
    fs.pixel_format = PF_VDT1;
    CHECK(ioc(fd, VIDIOC_ENUM_FRAMESIZES, &fs) == 0 && fs.type == V4L2_FRMSIZE_TYPE_STEPWISE && fs.stepwise.max_width == 4096, "ENUM_FRAMESIZES");

    struct v4l2_query_ext_ctrl q;
    memset(&q, 0, sizeof q);
    q.id = V4L2_CID_MIN_BUFFERS_FOR_CAPTURE;
    CHECK(ioc(fd, VIDIOC_QUERY_EXT_CTRL, &q) == 0 && (q.flags & V4L2_CTRL_FLAG_READ_ONLY), "QUERY_EXT_CTRL MIN_BUFFERS");
    memset(&q, 0, sizeof q);
    q.id = V4L2_CTRL_FLAG_NEXT_CTRL;
    CHECK(ioc(fd, VIDIOC_QUERY_EXT_CTRL, &q) == 0 && q.id == (V4L2_CID_MIN_BUFFERS_FOR_CAPTURE & 0xffff0000) + 1 && q.type == V4L2_CTRL_TYPE_CTRL_CLASS, "QUERY_EXT_CTRL NEXT_CTRL -> the user control class");
    struct v4l2_event_subscription s;
    memset(&s, 0, sizeof s);
    s.type = V4L2_EVENT_CTRL;
    CHECK(ioc(fd, VIDIOC_SUBSCRIBE_EVENT, &s) < 0 && errno == EINVAL, "SUBSCRIBE unsupported type -> EINVAL");
    // A node nothing is queued on: poll says ERR, DQEVENT/DQBUF do not block.
    int pr = pollev(fd, POLLIN | POLLOUT | POLLPRI);
    CHECK(pr & POLLERR, "idle poll -> POLLERR (%x)", pr);
    struct v4l2_event ev;
    CHECK(dqevent(fd, &ev) < 0 && errno == ENOENT, "DQEVENT empty -> ENOENT");
    struct v4l2_buffer b;
    CHECK(dqbuf(fd, CAPMP, &b, NULL) == -EINVAL, "DQBUF not streaming -> EINVAL");
    CHECK(decoder_cmd(fd, VIDIOC_TRY_DECODER_CMD, V4L2_DEC_CMD_STOP) == 0, "TRY_DECODER_CMD STOP");
    CHECK(decoder_cmd(fd, VIDIOC_TRY_DECODER_CMD, 7) < 0 && errno == EINVAL, "TRY_DECODER_CMD 7 -> EINVAL");
    close(fd);

    int mfd = open("/dev/media0", O_RDWR);
    CHECK(mfd >= 0, "open /dev/media0");
    if (mfd >= 0) {
        struct media_device_info mi;
        memset(&mi, 0, sizeof mi);
        CHECK(ioc(mfd, MEDIA_IOC_DEVICE_INFO, &mi) == 0 && !strcmp(mi.driver, "vdec-test"), "MEDIA_IOC_DEVICE_INFO");
        struct media_v2_topology t;
        memset(&t, 0, sizeof t);
        CHECK(ioc(mfd, MEDIA_IOC_G_TOPOLOGY, &t) == 0, "G_TOPOLOGY count pass");
        CHECK(t.num_entities == 3 && t.num_interfaces == 1 && t.num_pads == 4 && t.num_links == 4,
              "topology counts %u/%u/%u/%u", t.num_entities, t.num_interfaces, t.num_pads, t.num_links);
        struct media_v2_entity ents[3];
        struct media_v2_interface ifs[1];
        struct media_v2_pad pads[4];
        struct media_v2_link links[4];
        memset(ents, 0, sizeof ents); memset(ifs, 0, sizeof ifs); memset(pads, 0, sizeof pads); memset(links, 0, sizeof links);
        t.ptr_entities = (uintptr_t)ents; t.ptr_interfaces = (uintptr_t)ifs;
        t.ptr_pads = (uintptr_t)pads; t.ptr_links = (uintptr_t)links;
        CHECK(ioc(mfd, MEDIA_IOC_G_TOPOLOGY, &t) == 0, "G_TOPOLOGY fill pass");
        CHECK(ents[1].function == MEDIA_ENT_F_PROC_VIDEO_DECODER && ents[0].function == MEDIA_ENT_F_IO_V4L, "entity functions");
        CHECK(ifs[0].intf_type == MEDIA_INTF_T_V4L_VIDEO && ifs[0].devnode.major == 81 && ifs[0].devnode.minor == 11, "interface devnode 81:11");
        CHECK(links[0].source_id == pads[0].id && links[0].sink_id == pads[1].id && (links[0].flags & MEDIA_LNK_FL_ENABLED), "data link 0");
        CHECK(links[2].source_id == ifs[0].id && (links[2].flags & MEDIA_LNK_FL_INTERFACE_LINK), "interface link");
        CHECK(pads[0].entity_id == ents[0].id && (pads[0].flags & MEDIA_PAD_FL_SOURCE) && (pads[1].flags & MEDIA_PAD_FL_SINK), "pads");
        close(mfd);
    }
    // The hidden request node is not a public interface.
    int rf = open("/dev/media-request", O_RDWR);
    CHECK(rf < 0, "direct open of the request node is refused");
    if (rf >= 0) close(rf);
}

// ── stateful decoder ────────────────────────────────────────────────────────
static void test_stateful(void) {
    SECTION("stateful decoder (MPLANE)");
    int fd = open("/dev/video10", O_RDWR | O_NONBLOCK);
    CHECK(fd >= 0, "open");
    if (fd < 0) return;
    CHECK(subscribe(fd, V4L2_EVENT_SOURCE_CHANGE) == 0 && subscribe(fd, V4L2_EVENT_EOS) == 0, "SUBSCRIBE_EVENT");
    struct v4l2_format f;
    CHECK(set_fmt(fd, OUTMP, PF_VDT1, 640, 480, &f) == 0 && f.fmt.pix_mp.pixelformat == PF_VDT1 && f.fmt.pix_mp.num_planes == 1
          && f.fmt.pix_mp.plane_fmt[0].sizeimage >= 4096, "S_FMT OUTPUT");
    CHECK(set_fmt(fd, OUTMP, FOURCC('X', 'X', 'X', 'X'), 640, 480, &f) == 0 && f.fmt.pix_mp.pixelformat == PF_VDT1, "S_FMT coerces unknown fourcc");
    unsigned caps = 0;
    CHECK(reqbufs(fd, OUTMP, 2, &caps) == 2, "REQBUFS OUTPUT 2");
    CHECK((caps & V4L2_BUF_CAP_SUPPORTS_MMAP) && !(caps & V4L2_BUF_CAP_SUPPORTS_REQUESTS), "OUTPUT caps %x", caps);
    CHECK(set_fmt(fd, OUTMP, PF_VDT1, 320, 240, &f) < 0 && errno == EBUSY, "S_FMT with buffers -> EBUSY");
    struct bufmap om[2], cm[4];
    CHECK(map_bufs(fd, OUTMP, 2, om) == 0, "mmap OUTPUT buffers");
    CHECK(qbuf(fd, OUTMP, 5, 16, -1, NULL) < 0 && errno == EINVAL, "QBUF bad index -> EINVAL");
    struct timeval ts = { 5, 123 };
    hdr(om[0].p, 100, 60, 0);
    hdr(om[1].p, 100, 60, 1);
    CHECK(qbuf(fd, OUTMP, 0, 16, -1, &ts) == 0 && qbuf(fd, OUTMP, 1, 16, -1, NULL) == 0, "QBUF OUTPUT x2");
    CHECK(qbuf(fd, OUTMP, 0, 16, -1, NULL) < 0 && errno == EINVAL, "QBUF twice -> EINVAL");
    CHECK(stream(fd, OUTMP, 1) == 0, "STREAMON OUTPUT");
    int pr = pollev(fd, POLLPRI);
    CHECK(pr & POLLPRI, "poll POLLPRI for SOURCE_CHANGE (%x)", pr);
    struct v4l2_event ev;
    CHECK(dqevent(fd, &ev) == 0 && ev.type == V4L2_EVENT_SOURCE_CHANGE && (ev.u.src_change.changes & V4L2_EVENT_SRC_CH_RESOLUTION), "DQEVENT SOURCE_CHANGE");
    CHECK(get_fmt(fd, CAPMP, &f) == 0 && f.fmt.pix_mp.width == 112 && f.fmt.pix_mp.height == 64
          && f.fmt.pix_mp.pixelformat == V4L2_PIX_FMT_NV12 && f.fmt.pix_mp.plane_fmt[0].bytesperline == 112
          && f.fmt.pix_mp.plane_fmt[0].sizeimage == 112 * 64 * 3 / 2, "G_FMT CAPTURE after header: %ux%u", f.fmt.pix_mp.width, f.fmt.pix_mp.height);
    struct v4l2_selection sel;
    memset(&sel, 0, sizeof sel);
    sel.type = CAPMP; sel.target = V4L2_SEL_TGT_COMPOSE;
    CHECK(ioc(fd, VIDIOC_G_SELECTION, &sel) == 0 && sel.r.width == 100 && sel.r.height == 60 && sel.r.left == 0, "G_SELECTION COMPOSE 100x60");
    sel.target = V4L2_SEL_TGT_COMPOSE_BOUNDS;
    CHECK(ioc(fd, VIDIOC_G_SELECTION, &sel) == 0 && sel.r.width == 112 && sel.r.height == 64, "G_SELECTION COMPOSE_BOUNDS");
    sel.target = V4L2_SEL_TGT_CROP;
    CHECK(ioc(fd, VIDIOC_G_SELECTION, &sel) < 0 && errno == EINVAL, "G_SELECTION CROP -> EINVAL");
    struct v4l2_control ctl = { .id = V4L2_CID_MIN_BUFFERS_FOR_CAPTURE };
    CHECK(ioc(fd, VIDIOC_G_CTRL, &ctl) == 0 && ctl.value >= 1, "G_CTRL MIN_BUFFERS_FOR_CAPTURE = %d", ctl.value);
    ctl.value = 9;
    CHECK(ioc(fd, VIDIOC_S_CTRL, &ctl) < 0, "S_CTRL on a read-only control fails");
    struct v4l2_ext_control ec = { .id = V4L2_CID_MIN_BUFFERS_FOR_CAPTURE };
    struct v4l2_ext_controls ecs = { .which = V4L2_CTRL_WHICH_CUR_VAL, .count = 1, .controls = &ec };
    CHECK(ioc(fd, VIDIOC_G_EXT_CTRLS, &ecs) == 0 && ec.value >= 1, "G_EXT_CTRLS");

    CHECK(reqbufs(fd, CAPMP, 3, &caps) == 3, "REQBUFS CAPTURE 3");
    CHECK(map_bufs(fd, CAPMP, 3, cm) == 0, "mmap CAPTURE buffers");
    CHECK(qbuf(fd, CAPMP, 0, 0, -1, NULL) == 0 && qbuf(fd, CAPMP, 1, 0, -1, NULL) == 0 && qbuf(fd, CAPMP, 2, 0, -1, NULL) == 0, "QBUF CAPTURE x3");
    CHECK(stream(fd, CAPMP, 1) == 0, "STREAMON CAPTURE");

    // The two queued frames decode, in order, into CAPTURE buffers 0 and 1.
    struct v4l2_buffer b;
    unsigned used;
    pr = pollev(fd, POLLIN);
    CHECK(pr & POLLIN, "poll POLLIN (%x)", pr);
    for (unsigned k = 0; k < 2; k++) {
        int i = dqbuf(fd, CAPMP, &b, &used);
        CHECK(i == (int)k && used == 112 * 64 * 3 / 2 && !(b.flags & (V4L2_BUF_FLAG_ERROR | V4L2_BUF_FLAG_LAST)), "DQBUF CAPTURE #%u -> %d used %u", k, i, used);
        CHECK(i >= 0 && verify_nv12(cm[i].p, 100, 60, k), "pixels of frame %u", k);
        CHECK(b.sequence == k, "CAPTURE sequence %u", b.sequence);
        if (k == 0) CHECK(b.timestamp.tv_sec == 5 && b.timestamp.tv_usec == 123, "timestamp copied OUTPUT->CAPTURE");
    }
    CHECK(dqbuf(fd, CAPMP, &b, NULL) == -EAGAIN, "DQBUF CAPTURE empty -> EAGAIN");
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == 0 && !(b.flags & V4L2_BUF_FLAG_ERROR), "DQBUF OUTPUT #0");
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == 1, "DQBUF OUTPUT #1");
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == -EAGAIN, "DQBUF OUTPUT empty -> EAGAIN");
    check_expbuf(fd, CAPMP, 0, &cm[0], 100, 60, 0);
    check_drm_import(fd, CAPMP, 1);

    // A stream of frames through the same buffers.
    CHECK(qbuf(fd, CAPMP, 0, 0, -1, NULL) == 0 && qbuf(fd, CAPMP, 1, 0, -1, NULL) == 0, "requeue CAPTURE 0,1");
    for (unsigned s = 2; s < 8; s++) {
        unsigned oi = s & 1;
        hdr(om[oi].p, 100, 60, s);
        CHECK(qbuf(fd, OUTMP, oi, 16, -1, NULL) == 0, "QBUF frame %u", s);
        int ci = dqbuf(fd, CAPMP, &b, &used);
        CHECK(ci >= 0 && verify_nv12(cm[ci].p, 100, 60, s) && b.sequence == s, "frame %u decodes into buffer %d", s, ci);
        CHECK(dqbuf(fd, OUTMP, &b, NULL) == (int)oi, "OUTPUT %u returns", oi);
        if (ci >= 0) CHECK(qbuf(fd, CAPMP, (unsigned)ci, 0, -1, NULL) == 0, "recycle CAPTURE %d", ci);
    }

    // Drain: STOP flags the newest frame LAST, sends EOS, then DQBUF -> EPIPE.
    hdr(om[0].p, 100, 60, 10);
    CHECK(qbuf(fd, OUTMP, 0, 16, -1, NULL) == 0, "QBUF frame 10");
    CHECK(decoder_cmd(fd, VIDIOC_DECODER_CMD, V4L2_DEC_CMD_STOP) == 0, "DECODER_CMD STOP");
    int i = dqbuf(fd, CAPMP, &b, &used);
    CHECK(i >= 0 && (b.flags & V4L2_BUF_FLAG_LAST) && used > 0 && verify_nv12(cm[i].p, 100, 60, 10), "last frame carries LAST + data");
    CHECK(dqbuf(fd, CAPMP, &b, NULL) == -EPIPE, "DQBUF after LAST -> EPIPE");
    pr = pollev(fd, POLLIN | POLLPRI);
    CHECK((pr & POLLIN) && (pr & POLLPRI), "poll after drain: IN|PRI (%x)", pr);
    CHECK(dqevent(fd, &ev) == 0 && ev.type == V4L2_EVENT_EOS, "DQEVENT EOS");
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == 0, "OUTPUT of the drained frame returns");
    // While stopped nothing decodes; START resumes.
    CHECK(qbuf(fd, CAPMP, (unsigned)i, 0, -1, NULL) == 0, "requeue CAPTURE");
    hdr(om[1].p, 100, 60, 11);
    CHECK(qbuf(fd, OUTMP, 1, 16, -1, NULL) == 0, "QBUF frame 11 while stopped");
    CHECK(dqbuf(fd, CAPMP, &b, NULL) == -EPIPE, "still EPIPE while stopped");
    CHECK(decoder_cmd(fd, VIDIOC_DECODER_CMD, V4L2_DEC_CMD_START) == 0, "DECODER_CMD START");
    i = dqbuf(fd, CAPMP, &b, &used);
    CHECK(i >= 0 && verify_nv12(cm[i].p, 100, 60, 11) && !(b.flags & V4L2_BUF_FLAG_LAST), "frame 11 after START");
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == 1, "OUTPUT 1 returns");

    // Dynamic resolution change: SOURCE_CHANGE, an empty LAST buffer, EPIPE, re-setup.
    CHECK(qbuf(fd, CAPMP, (unsigned)i, 0, -1, NULL) == 0, "recycle CAPTURE");
    hdr(om[0].p, 200, 120, 20);
    CHECK(qbuf(fd, OUTMP, 0, 16, -1, NULL) == 0, "QBUF frame 20 (200x120)");
    pr = pollev(fd, POLLPRI);
    CHECK((pr & POLLPRI) && dqevent(fd, &ev) == 0 && ev.type == V4L2_EVENT_SOURCE_CHANGE, "SOURCE_CHANGE on resolution change");
    i = dqbuf(fd, CAPMP, &b, &used);
    CHECK(i >= 0 && (b.flags & V4L2_BUF_FLAG_LAST) && used == 0, "empty LAST buffer (idx %d used %u)", i, used);
    CHECK(dqbuf(fd, CAPMP, &b, NULL) == -EPIPE, "EPIPE after the resolution-change LAST");
    CHECK(stream(fd, CAPMP, 0) == 0, "STREAMOFF CAPTURE");
    for (int k = 0; k < 3; k++) munmap(cm[k].p, cm[k].len);
    CHECK(get_fmt(fd, CAPMP, &f) == 0 && f.fmt.pix_mp.width == 208 && f.fmt.pix_mp.height == 128, "G_FMT CAPTURE 208x128 (%ux%u)", f.fmt.pix_mp.width, f.fmt.pix_mp.height);
    CHECK(reqbufs(fd, CAPMP, 0, NULL) == 0 && reqbufs(fd, CAPMP, 3, NULL) == 3, "REQBUFS CAPTURE 0 then 3");
    CHECK(map_bufs(fd, CAPMP, 3, cm) == 0, "mmap new CAPTURE buffers");
    CHECK(qbuf(fd, CAPMP, 0, 0, -1, NULL) == 0 && qbuf(fd, CAPMP, 1, 0, -1, NULL) == 0, "QBUF CAPTURE");
    CHECK(stream(fd, CAPMP, 1) == 0, "STREAMON CAPTURE");
    i = dqbuf(fd, CAPMP, &b, &used);
    CHECK(i >= 0 && used == 208 * 128 * 3 / 2 && verify_nv12(cm[i].p, 200, 120, 20), "frame 20 at the new size");
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == 0, "OUTPUT 0 returns");

    // Seek: STREAMOFF/ON OUTPUT, decoding continues.
    CHECK(stream(fd, OUTMP, 0) == 0 && stream(fd, OUTMP, 1) == 0, "seek: STREAMOFF/ON OUTPUT");
    hdr(om[1].p, 200, 120, 30);
    CHECK(qbuf(fd, OUTMP, 1, 16, -1, NULL) == 0, "QBUF frame 30");
    CHECK(qbuf(fd, CAPMP, (unsigned)i, 0, -1, NULL) == 0, "recycle CAPTURE");
    i = dqbuf(fd, CAPMP, &b, &used);
    CHECK(i >= 0 && verify_nv12(cm[i].p, 200, 120, 30), "frame 30 after seek");
    // A bad header is returned with the ERROR flag and produces no frame.
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == 1, "OUTPUT 1 returns");
    memset(om[0].p, 0x5A, 16);
    CHECK(qbuf(fd, OUTMP, 0, 16, -1, NULL) == 0, "QBUF garbage");
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == 0 && (b.flags & V4L2_BUF_FLAG_ERROR), "garbage OUTPUT returns with ERROR");
    CHECK(dqbuf(fd, CAPMP, &b, NULL) == -EAGAIN, "no frame for garbage");
    CHECK(stream(fd, CAPMP, 0) == 0 && stream(fd, OUTMP, 0) == 0, "STREAMOFF both");
    CHECK(reqbufs(fd, OUTMP, 0, NULL) == 0 && reqbufs(fd, CAPMP, 0, NULL) == 0, "REQBUFS 0 frees");
    close(fd);

    // A second open: the single-plane buffer types.
    SECTION("stateful decoder (single-plane types)");
    fd = open("/dev/video10", O_RDWR | O_NONBLOCK);
    CHECK(fd >= 0, "second open");
    if (fd < 0) return;
    CHECK(set_fmt(fd, V4L2_BUF_TYPE_VIDEO_OUTPUT, PF_VDT1, 64, 48, &f) == 0 && f.fmt.pix.pixelformat == PF_VDT1 && f.fmt.pix.sizeimage >= 4096, "S_FMT single-plane OUTPUT");
    CHECK(reqbufs(fd, V4L2_BUF_TYPE_VIDEO_OUTPUT, 1, NULL) == 1, "REQBUFS");
    struct bufmap sm[1], sc[2];
    CHECK(map_bufs(fd, V4L2_BUF_TYPE_VIDEO_OUTPUT, 1, sm) == 0, "mmap OUTPUT");
    hdr(sm[0].p, 64, 48, 3);
    CHECK(qbuf(fd, V4L2_BUF_TYPE_VIDEO_OUTPUT, 0, 16, -1, NULL) == 0 && stream(fd, V4L2_BUF_TYPE_VIDEO_OUTPUT, 1) == 0, "QBUF + STREAMON");
    CHECK(get_fmt(fd, V4L2_BUF_TYPE_VIDEO_CAPTURE, &f) == 0 && f.fmt.pix.width == 64 && f.fmt.pix.height == 48 && f.fmt.pix.bytesperline == 64
          && f.fmt.pix.sizeimage == 64 * 48 * 3 / 2, "G_FMT single-plane CAPTURE");
    CHECK(reqbufs(fd, V4L2_BUF_TYPE_VIDEO_CAPTURE, 2, NULL) == 2 && map_bufs(fd, V4L2_BUF_TYPE_VIDEO_CAPTURE, 2, sc) == 0, "CAPTURE buffers");
    CHECK(qbuf(fd, V4L2_BUF_TYPE_VIDEO_CAPTURE, 0, 0, -1, NULL) == 0 && stream(fd, V4L2_BUF_TYPE_VIDEO_CAPTURE, 1) == 0, "QBUF + STREAMON CAPTURE");
    i = dqbuf(fd, V4L2_BUF_TYPE_VIDEO_CAPTURE, &b, &used);
    CHECK(i == 0 && used == 64 * 48 * 3 / 2 && verify_nv12(sc[0].p, 64, 48, 3), "single-plane frame decodes");
    close(fd);
}

// ── stateless decoder + media requests ──────────────────────────────────────
static int set_params(int fd, int req_fd, unsigned w, unsigned h, unsigned seq) {
    uint32_t p[4] = { w, h, seq, 0 };
    struct v4l2_ext_control ec;
    memset(&ec, 0, sizeof ec);
    ec.id = CID_VDEC_PARAMS; ec.size = sizeof p; ec.ptr = p;
    struct v4l2_ext_controls ecs;
    memset(&ecs, 0, sizeof ecs);
    ecs.which = req_fd >= 0 ? V4L2_CTRL_WHICH_REQUEST_VAL : V4L2_CTRL_WHICH_CUR_VAL;
    ecs.request_fd = req_fd; ecs.count = 1; ecs.controls = &ec;
    return ioc(fd, VIDIOC_S_EXT_CTRLS, &ecs);
}

static void test_stateless(void) {
    SECTION("stateless decoder + request API");
    int fd = open("/dev/video11", O_RDWR | O_NONBLOCK);
    int mfd = open("/dev/media0", O_RDWR);
    CHECK(fd >= 0 && mfd >= 0, "open video11 + media0");
    if (fd < 0 || mfd < 0) return;
    struct v4l2_capability cap;
    memset(&cap, 0, sizeof cap);
    CHECK(ioc(fd, VIDIOC_QUERYCAP, &cap) == 0 && strstr((char *)cap.card, "stateless"), "QUERYCAP card '%s'", cap.card);
    struct v4l2_format f;
    CHECK(set_fmt(fd, OUTMP, PF_VDTS, 128, 96, &f) == 0 && f.fmt.pix_mp.pixelformat == PF_VDTS, "S_FMT OUTPUT VDTS");
    CHECK(get_fmt(fd, CAPMP, &f) == 0 && f.fmt.pix_mp.width == 128 && f.fmt.pix_mp.height == 96 && f.fmt.pix_mp.pixelformat == V4L2_PIX_FMT_NV12, "CAPTURE follows OUTPUT size");
    unsigned caps = 0;
    CHECK(reqbufs(fd, OUTMP, 2, &caps) == 2 && (caps & V4L2_BUF_CAP_SUPPORTS_REQUESTS), "REQBUFS OUTPUT supports requests (%x)", caps);
    CHECK(reqbufs(fd, CAPMP, 2, &caps) == 2 && !(caps & V4L2_BUF_CAP_SUPPORTS_REQUESTS), "REQBUFS CAPTURE (%x)", caps);
    struct bufmap om[2], cm[2];
    CHECK(map_bufs(fd, OUTMP, 2, om) == 0 && map_bufs(fd, CAPMP, 2, cm) == 0, "mmap");
    CHECK(qbuf(fd, CAPMP, 0, 0, -1, NULL) == 0 && qbuf(fd, CAPMP, 1, 0, -1, NULL) == 0, "QBUF CAPTURE x2");
    CHECK(stream(fd, OUTMP, 1) == 0 && stream(fd, CAPMP, 1) == 0, "STREAMON both");
    memcpy(om[0].p, "VDTSpayload", 11);
    memcpy(om[1].p, "VDTSpayload", 11);
    CHECK(decoder_cmd(fd, VIDIOC_DECODER_CMD, V4L2_DEC_CMD_STOP) < 0 && errno == ENOTTY, "no DECODER_CMD on a stateless node");
    CHECK(subscribe(fd, V4L2_EVENT_SOURCE_CHANGE) < 0, "no SOURCE_CHANGE on a stateless node");
    CHECK(qbuf(fd, OUTMP, 0, 11, -1, NULL) < 0 && errno == EBADR, "OUTPUT QBUF without a request -> EBADR");
    CHECK(qbuf(fd, CAPMP, 1, 0, 3, NULL) < 0, "CAPTURE QBUF into a request fails");

    int req = -1;
    CHECK(ioc(mfd, MEDIA_IOC_REQUEST_ALLOC, &req) == 0 && req >= 3, "MEDIA_IOC_REQUEST_ALLOC -> fd %d", req);
    if (req < 0) return;
    CHECK((fcntl(req, F_GETFD) & FD_CLOEXEC) != 0, "request fd is close-on-exec");
    CHECK(ioctl(req, MEDIA_REQUEST_IOC_QUEUE) < 0 && errno == ENOENT, "QUEUE of an empty request -> ENOENT");
    CHECK(qbuf(fd, OUTMP, 0, 11, 99, NULL) < 0, "QBUF with a bad request fd fails");
    CHECK(set_params(fd, 99, 128, 96, 7) < 0, "S_EXT_CTRLS with a bad request fd fails");
    CHECK(set_params(fd, req, 128, 96, 7) == 0, "S_EXT_CTRLS(REQUEST_VAL)");
    struct v4l2_ext_control ec;
    uint32_t got[4] = { 0 };
    memset(&ec, 0, sizeof ec);
    ec.id = CID_VDEC_PARAMS; ec.size = sizeof got; ec.ptr = got;
    struct v4l2_ext_controls ecs;
    memset(&ecs, 0, sizeof ecs);
    ecs.which = V4L2_CTRL_WHICH_REQUEST_VAL; ecs.request_fd = req; ecs.count = 1; ecs.controls = &ec;
    CHECK(ioc(fd, VIDIOC_G_EXT_CTRLS, &ecs) < 0 && errno == EACCES, "G_EXT_CTRLS of an incomplete request -> EACCES");
    CHECK(qbuf(fd, OUTMP, 0, 11, req, NULL) == 0, "QBUF OUTPUT bound to the request");
    struct v4l2_buffer b;
    unsigned used;
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == -EAGAIN && dqbuf(fd, CAPMP, &b, NULL) == -EAGAIN, "nothing runs before the request is queued");
    int pr = pollev(req, POLLPRI);
    CHECK(!(pr & POLLPRI), "request not complete before queue (%x)", pr);
    CHECK(ioctl(req, MEDIA_REQUEST_IOC_REINIT) == 0, "REINIT of an idle request unbinds");
    CHECK(set_params(fd, req, 128, 96, 7) == 0 && qbuf(fd, OUTMP, 0, 11, req, NULL) == 0, "rebind after REINIT");
    CHECK(ioctl(req, MEDIA_REQUEST_IOC_QUEUE) == 0, "MEDIA_REQUEST_IOC_QUEUE");
    pr = pollev(req, POLLPRI);
    CHECK(pr & POLLPRI, "request completes: POLLPRI (%x)", pr);
    CHECK(ioctl(req, MEDIA_REQUEST_IOC_QUEUE) < 0 && errno == EBUSY, "second QUEUE -> EBUSY");
    CHECK(set_params(fd, req, 128, 96, 8) < 0 && errno == EBUSY, "S_EXT_CTRLS on a used request -> EBUSY");
    CHECK(ioc(fd, VIDIOC_G_EXT_CTRLS, &ecs) == 0 && got[0] == 128 && got[1] == 96 && got[2] == 7, "G_EXT_CTRLS of the completed request");
    int i = dqbuf(fd, CAPMP, &b, &used);
    CHECK(i == 0 && used == 128 * 96 * 3 / 2 && verify_nv12(cm[0].p, 128, 96, 7), "frame 7 decoded through the request");
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == 0 && !(b.flags & V4L2_BUF_FLAG_ERROR), "OUTPUT returns");
    check_expbuf(fd, CAPMP, 0, &cm[0], 128, 96, 7);

    // Reuse: REINIT returns the request to idle.
    CHECK(ioctl(req, MEDIA_REQUEST_IOC_REINIT) == 0, "REINIT of a completed request");
    pr = pollev(req, POLLPRI);
    CHECK(!(pr & POLLPRI), "REINIT clears POLLPRI (%x)", pr);
    CHECK(qbuf(fd, CAPMP, 0, 0, -1, NULL) == 0, "requeue CAPTURE 0");
    CHECK(set_params(fd, req, 128, 96, 9) == 0 && qbuf(fd, OUTMP, 0, 11, req, NULL) == 0 && ioctl(req, MEDIA_REQUEST_IOC_QUEUE) == 0, "second job");
    i = dqbuf(fd, CAPMP, &b, &used);
    CHECK(i == 1 && verify_nv12(cm[1].p, 128, 96, 9), "frame 9 decoded into the older buffer");
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == 0, "OUTPUT returns");
    close(req);

    // Two requests in flight; the second one's frame does not fit the CAPTURE format.
    int r1 = -1, r2 = -1;
    CHECK(ioc(mfd, MEDIA_IOC_REQUEST_ALLOC, &r1) == 0 && ioc(mfd, MEDIA_IOC_REQUEST_ALLOC, &r2) == 0 && r1 != r2, "two requests");
    CHECK(qbuf(fd, CAPMP, 1, 0, -1, NULL) == 0, "requeue CAPTURE 1");
    CHECK(set_params(fd, r1, 128, 96, 21) == 0 && qbuf(fd, OUTMP, 0, 11, r1, NULL) == 0, "request 1 bound");
    CHECK(set_params(fd, r2, 4000, 96, 22) == 0 && qbuf(fd, OUTMP, 1, 11, r2, NULL) == 0, "request 2 bound (too wide)");
    CHECK(ioctl(r1, MEDIA_REQUEST_IOC_QUEUE) == 0 && ioctl(r2, MEDIA_REQUEST_IOC_QUEUE) == 0, "queue both");
    CHECK((pollev(r1, POLLPRI) & POLLPRI) && (pollev(r2, POLLPRI) & POLLPRI), "both complete");
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == 0 && !(b.flags & V4L2_BUF_FLAG_ERROR), "OUTPUT of request 1 ok");
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == 1 && (b.flags & V4L2_BUF_FLAG_ERROR), "OUTPUT of request 2 ERROR");
    i = dqbuf(fd, CAPMP, &b, &used);
    CHECK(i == 0 && verify_nv12(cm[0].p, 128, 96, 21), "frame 21 decoded");
    i = dqbuf(fd, CAPMP, &b, &used);
    CHECK(i == 1 && (b.flags & V4L2_BUF_FLAG_ERROR) && used == 0, "CAPTURE of request 2 returns with ERROR");
    CHECK(set_params(fd, r1, 128, 96, 5) < 0 && errno == EBUSY, "completed request still EBUSY for controls");
    CHECK(ioctl(r1, MEDIA_REQUEST_IOC_REINIT) == 0 && ioctl(r2, MEDIA_REQUEST_IOC_REINIT) == 0, "REINIT both");
    // STREAMOFF while a request is bound unbinds the buffer.
    CHECK(qbuf(fd, OUTMP, 0, 11, r1, NULL) == 0, "bind again");
    CHECK(stream(fd, OUTMP, 0) == 0, "STREAMOFF OUTPUT with a bound request");
    CHECK(ioctl(r1, MEDIA_REQUEST_IOC_QUEUE) < 0 && errno == ENOENT, "request lost its buffer");
    close(r1); close(r2);
    CHECK(stream(fd, CAPMP, 0) == 0, "STREAMOFF CAPTURE");
    CHECK(reqbufs(fd, OUTMP, 0, NULL) == 0 && reqbufs(fd, CAPMP, 0, NULL) == 0, "REQBUFS 0");
    close(fd);
    close(mfd);
}

// Dynamic-array controls as in Linux: QUERY_EXT_CTRL reports the current element count (elems) and the maximum
// in dims[0]; G_EXT_CTRLS with a too small size fails with ENOSPC and writes the real size back.
static int ext_one(int fd, unsigned long cmd, unsigned id, void *p, unsigned size, unsigned *err_idx) {
    struct v4l2_ext_control ec;
    struct v4l2_ext_controls ecs;
    memset(&ec, 0, sizeof ec);
    memset(&ecs, 0, sizeof ecs);
    ec.id = id; ec.size = size; ec.ptr = p;
    ecs.which = V4L2_CTRL_WHICH_CUR_VAL; ecs.count = 1; ecs.controls = &ec;
    int r = ioc(fd, cmd, &ecs);
    if (err_idx) *err_idx = ecs.error_idx;
    return r == 0 ? (int)ec.size : (errno == ENOSPC ? -1000 - (int)ec.size : -1);
}

static void test_dynarray(void) {
    SECTION("dynamic-array controls");
    int fd = open("/dev/video11", O_RDWR | O_NONBLOCK);
    CHECK(fd >= 0, "open video11");
    if (fd < 0) return;
    struct v4l2_query_ext_ctrl q;
    memset(&q, 0, sizeof q);
    q.id = CID_VDEC_DYN;
    CHECK(ioc(fd, VIDIOC_QUERY_EXT_CTRL, &q) == 0, "QUERY_EXT_CTRL dyn");
    CHECK(q.type == V4L2_CTRL_TYPE_U32 && q.elem_size == 4, "type %#x elem_size %u", q.type, q.elem_size);
    CHECK((q.flags & V4L2_CTRL_FLAG_DYNAMIC_ARRAY) && (q.flags & V4L2_CTRL_FLAG_HAS_PAYLOAD), "flags %#x", q.flags);
    CHECK(q.nr_of_dims == 1 && q.dims[0] == 64, "nr_of_dims %u dims[0] %u", q.nr_of_dims, q.dims[0]);
    CHECK(q.elems == 1, "initial elems %u", q.elems);
    CHECK(q.minimum == 0 && q.maximum == 0xffffffffll && q.step == 1, "element range %lld..%lld step %llu", (long long)q.minimum, (long long)q.maximum, (unsigned long long)q.step);
    struct v4l2_query_ext_ctrl qp;
    memset(&qp, 0, sizeof qp);
    qp.id = CID_VDEC_PARAMS;
    CHECK(ioc(fd, VIDIOC_QUERY_EXT_CTRL, &qp) == 0 && qp.nr_of_dims == 0 && qp.elems == 1 && !(qp.flags & V4L2_CTRL_FLAG_DYNAMIC_ARRAY),
          "plain compound: nr_of_dims %u elems %u flags %#x", qp.nr_of_dims, qp.elems, qp.flags);

    uint32_t v[64] = { 0xdead };
    unsigned ei = 99;
    CHECK(ext_one(fd, VIDIOC_G_EXT_CTRLS, CID_VDEC_DYN, v, 4, &ei) == 4 && v[0] == 0, "G initial: one zero element");
    uint32_t in[3] = { 11, 22, 33 };
    CHECK(ext_one(fd, VIDIOC_S_EXT_CTRLS, CID_VDEC_DYN, in, 12, &ei) == 12, "S 3 elements");
    memset(&q, 0, sizeof q);
    q.id = CID_VDEC_DYN;
    CHECK(ioc(fd, VIDIOC_QUERY_EXT_CTRL, &q) == 0 && q.elems == 3 && q.dims[0] == 64, "elems after S = %u (dims[0] %u)", q.elems, q.dims[0]);
    ei = 99;
    int r = ext_one(fd, VIDIOC_G_EXT_CTRLS, CID_VDEC_DYN, v, 4, &ei);
    CHECK(r == -1000 - 12 && ei == 0, "G with size 4 -> ENOSPC, size 12 (%d), error_idx %u", r, ei);
    memset(v, 0, sizeof v);
    CHECK(ext_one(fd, VIDIOC_G_EXT_CTRLS, CID_VDEC_DYN, v, 12, NULL) == 12 && v[0] == 11 && v[1] == 22 && v[2] == 33, "G exact size");
    memset(v, 0, sizeof v);
    CHECK(ext_one(fd, VIDIOC_G_EXT_CTRLS, CID_VDEC_DYN, v, 256, NULL) == 12 && v[2] == 33 && v[3] == 0, "G larger size is shrunk to 12");
    uint32_t big[65] = { 0 };
    CHECK(ext_one(fd, VIDIOC_S_EXT_CTRLS, CID_VDEC_DYN, big, 65 * 4, NULL) == -1 && (errno == ERANGE || errno == EINVAL), "S beyond dims[0] fails");
    uint32_t one[1] = { 7 };
    CHECK(ext_one(fd, VIDIOC_S_EXT_CTRLS, CID_VDEC_DYN, one, 4, NULL) == 4, "S shrinks to one element");
    memset(&q, 0, sizeof q);
    q.id = CID_VDEC_DYN;
    CHECK(ioc(fd, VIDIOC_QUERY_EXT_CTRL, &q) == 0 && q.elems == 1, "elems after shrink = %u", q.elems);
    close(fd);
}

// CREATE_BUFS on its own, and buffers outliving close.

// The streaming-decoder hook (/dev/video12, what real hardware decoders use): decoupled output with one
// frame of delay, drain, dynamic resolution change with the old frames delivered first, then a seek.
static void push_frame(int fd, struct bufmap *om, unsigned idx, unsigned w, unsigned h, unsigned seq, long usec) {
    struct v4l2_buffer b;
    struct timeval ts = { 7, usec };
    hdr(om[idx].p, w, h, seq);
    CHECK(qbuf(fd, OUTMP, idx, 16, -1, &ts) == 0, "QBUF OUTPUT %u (seq %u)", idx, seq);
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == (int)idx && !(b.flags & V4L2_BUF_FLAG_ERROR), "DQBUF OUTPUT %u", idx);
}

static void test_stream(void) {
    printf("-- streaming decoder node (/dev/video12)\n");
    int fd = open("/dev/video12", O_RDWR | O_NONBLOCK);
    CHECK(fd >= 0, "open /dev/video12");
    if (fd < 0) return;
    struct v4l2_format f;
    struct v4l2_event ev;
    struct v4l2_buffer b;
    unsigned used;
    struct bufmap om[4], cm[4];
    CHECK(set_fmt(fd, OUTMP, PF_VDT1, 64, 48, &f) == 0, "S_FMT OUTPUT");
    CHECK(subscribe(fd, V4L2_EVENT_SOURCE_CHANGE) == 0 && subscribe(fd, V4L2_EVENT_EOS) == 0, "SUBSCRIBE_EVENT");
    CHECK(reqbufs(fd, OUTMP, 4, NULL) == 4 && map_bufs(fd, OUTMP, 4, om) == 0, "OUTPUT buffers");
    struct v4l2_capability cap;
    memset(&cap, 0, sizeof cap);
    CHECK(ioc(fd, VIDIOC_QUERYCAP, &cap) == 0 && strcmp((char *)cap.bus_info, "platform:vdec-test-stream") == 0, "QUERYCAP bus_info from the driver");
    hdr(om[0].p, 64, 48, 0);
    struct timeval t0 = { 7, 70 };
    CHECK(qbuf(fd, OUTMP, 0, 16, -1, &t0) == 0, "QBUF OUTPUT 0");
    CHECK(stream(fd, OUTMP, 1) == 0, "STREAMON OUTPUT");
    CHECK(pollev(fd, POLLPRI) & POLLPRI, "POLLPRI for the initial SOURCE_CHANGE");
    CHECK(dqevent(fd, &ev) == 0 && ev.type == V4L2_EVENT_SOURCE_CHANGE, "DQEVENT SOURCE_CHANGE");
    CHECK(get_fmt(fd, CAPMP, &f) == 0 && f.fmt.pix_mp.width == 64 && f.fmt.pix_mp.height == 48, "G_FMT CAPTURE 64x48");
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == 0, "OUTPUT 0 returned (stream consumed it, data held)");
    CHECK(reqbufs(fd, CAPMP, 4, NULL) == 4 && map_bufs(fd, CAPMP, 4, cm) == 0, "CAPTURE buffers");
    for (unsigned i = 0; i < 4; i++) CHECK(qbuf(fd, CAPMP, i, 0, -1, NULL) == 0, "QBUF CAPTURE %u", i);
    CHECK(stream(fd, CAPMP, 1) == 0, "STREAMON CAPTURE");
    CHECK(dqbuf(fd, CAPMP, &b, NULL) == -EAGAIN, "frame 0 is held: nothing on CAPTURE yet");
    push_frame(fd, om, 1, 64, 48, 1, 71);
    push_frame(fd, om, 2, 64, 48, 2, 72);
    for (unsigned k = 0; k < 2; k++) {
        int i = dqbuf(fd, CAPMP, &b, &used);
        CHECK(i >= 0 && used == 64 * 48 * 3 / 2 && !(b.flags & (V4L2_BUF_FLAG_ERROR | V4L2_BUF_FLAG_LAST)), "DQBUF CAPTURE #%u -> %d", k, i);
        CHECK(i >= 0 && verify_nv12(cm[i].p, 64, 48, k), "pixels of frame %u", k);
        CHECK(b.timestamp.tv_sec == 7 && b.timestamp.tv_usec == 70 + (long)k, "timestamp of frame %u", k);
    }
    CHECK(dqbuf(fd, CAPMP, &b, NULL) == -EAGAIN, "frame 2 still held");
    CHECK(decoder_cmd(fd, VIDIOC_DECODER_CMD, V4L2_DEC_CMD_STOP) == 0, "DECODER_CMD STOP");
    int i = dqbuf(fd, CAPMP, &b, &used);
    CHECK(i >= 0 && (b.flags & V4L2_BUF_FLAG_LAST) && verify_nv12(cm[i].p, 64, 48, 2), "drain delivers frame 2 with LAST");
    CHECK(dqbuf(fd, CAPMP, &b, NULL) == -EPIPE, "EPIPE after LAST");
    CHECK(dqevent(fd, &ev) == 0 && ev.type == V4L2_EVENT_EOS, "EOS event");
    CHECK(decoder_cmd(fd, VIDIOC_DECODER_CMD, V4L2_DEC_CMD_START) == 0, "DECODER_CMD START");
    for (unsigned k = 0; k < 3; k++) (void)qbuf(fd, CAPMP, k, 0, -1, NULL);
    // Dynamic resolution change: frame 3 (64x48) is delivered with LAST before the SOURCE_CHANGE.
    push_frame(fd, om, 3, 64, 48, 3, 73);
    push_frame(fd, om, 0, 96, 64, 4, 74);
    CHECK(pollev(fd, POLLPRI) & POLLPRI, "POLLPRI for the resolution change");
    CHECK(dqevent(fd, &ev) == 0 && ev.type == V4L2_EVENT_SOURCE_CHANGE, "DQEVENT SOURCE_CHANGE (resolution)");
    i = dqbuf(fd, CAPMP, &b, &used);
    CHECK(i >= 0 && (b.flags & V4L2_BUF_FLAG_LAST) && verify_nv12(cm[i].p, 64, 48, 3), "old-format frame 3 delivered with LAST");
    CHECK(stream(fd, CAPMP, 0) == 0, "STREAMOFF CAPTURE");
    CHECK(reqbufs(fd, CAPMP, 0, NULL) == 0, "REQBUFS CAPTURE 0");
    CHECK(get_fmt(fd, CAPMP, &f) == 0 && f.fmt.pix_mp.width == 96 && f.fmt.pix_mp.height == 64, "G_FMT CAPTURE 96x64");
    CHECK(reqbufs(fd, CAPMP, 3, NULL) == 3 && map_bufs(fd, CAPMP, 3, cm) == 0, "CAPTURE buffers (new size)");
    for (unsigned k = 0; k < 3; k++) CHECK(qbuf(fd, CAPMP, k, 0, -1, NULL) == 0, "QBUF CAPTURE %u", k);
    CHECK(stream(fd, CAPMP, 1) == 0, "STREAMON CAPTURE (new size)");
    CHECK(dqbuf(fd, CAPMP, &b, NULL) == -EAGAIN, "frame 4 is held after the change");
    push_frame(fd, om, 1, 96, 64, 5, 75);
    i = dqbuf(fd, CAPMP, &b, &used);
    CHECK(i >= 0 && used == 96 * 64 * 3 / 2 && verify_nv12(cm[i].p, 96, 64, 4), "frame 4 at 96x64 after the resume");
    // Seek: STREAMOFF/ON of OUTPUT drops the held frame; the stream restarts without a new SOURCE_CHANGE.
    CHECK(stream(fd, OUTMP, 0) == 0 && stream(fd, OUTMP, 1) == 0, "seek: STREAMOFF/ON OUTPUT");
    (void)qbuf(fd, CAPMP, (unsigned)i, 0, -1, NULL);
    push_frame(fd, om, 2, 96, 64, 10, 80);
    push_frame(fd, om, 3, 96, 64, 11, 81);
    i = dqbuf(fd, CAPMP, &b, &used);
    CHECK(i >= 0 && verify_nv12(cm[i].p, 96, 64, 10), "after the seek the first frame is seq 10 (frame 5 was dropped)");
    CHECK(pollev(fd, POLLPRI) == 0 || !(pollev(fd, POLLPRI) & POLLPRI), "no SOURCE_CHANGE for a same-size seek");
    // Malformed input: ERROR flag, no wedge.
    memset(om[0].p, 0x55, 16);
    CHECK(qbuf(fd, OUTMP, 0, 16, -1, NULL) == 0, "QBUF garbage");
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == 0 && (b.flags & V4L2_BUF_FLAG_ERROR), "garbage OUTPUT buffer comes back with V4L2_BUF_FLAG_ERROR");
    close(fd);
}


// FFmpeg's hevc_v4l2m2m streams CAPTURE (sized from the OUTPUT format) before the first header can have
// been seen; the stream's initial SOURCE_CHANGE then lands on a queue that already has the right layout
// and decoding must not wait for a STREAMOFF/STREAMON that never comes (lane hevchang: s1080hi hung).
static void test_stream_early_capture(void) {
    printf("-- streaming node: CAPTURE streaming before the first header\n");
    int fd = open("/dev/video12", O_RDWR | O_NONBLOCK);
    CHECK(fd >= 0, "open /dev/video12");
    if (fd < 0) return;
    struct v4l2_format f;
    struct v4l2_buffer b;
    unsigned used;
    struct bufmap om[4], cm[4];
    CHECK(set_fmt(fd, OUTMP, PF_VDT1, 64, 48, &f) == 0, "S_FMT OUTPUT");
    CHECK(subscribe(fd, V4L2_EVENT_SOURCE_CHANGE) == 0, "SUBSCRIBE_EVENT");
    CHECK(reqbufs(fd, OUTMP, 4, NULL) == 4 && map_bufs(fd, OUTMP, 4, om) == 0, "OUTPUT buffers");
    CHECK(reqbufs(fd, CAPMP, 4, NULL) == 4 && map_bufs(fd, CAPMP, 4, cm) == 0, "CAPTURE buffers before any header");
    for (unsigned i = 0; i < 4; i++) CHECK(qbuf(fd, CAPMP, i, 0, -1, NULL) == 0, "QBUF CAPTURE %u", i);
    CHECK(stream(fd, OUTMP, 1) == 0 && stream(fd, CAPMP, 1) == 0, "STREAMON OUTPUT + CAPTURE");
    push_frame(fd, om, 0, 64, 48, 0, 70);
    push_frame(fd, om, 1, 64, 48, 1, 71);
    push_frame(fd, om, 2, 64, 48, 2, 72);
    int i = dqbuf(fd, CAPMP, &b, &used);
    CHECK(i >= 0 && used == 64 * 48 * 3 / 2 && verify_nv12(cm[i].p, 64, 48, 0), "frame 0 decoded without a CAPTURE re-setup");
    close(fd);
}

// A decode that never completes: SIGKILL ends the wait, the process goes away, the node is usable again.
static void test_stream_kill(void) {
    printf("-- streaming node: stuck job + SIGKILL\n");
    pid_t pid = fork();
    if (pid == 0) {
        for (int t; (t = open("/dev/null", O_RDWR)) >= 0 && t < 3; ) {}
        int fd = open("/dev/video12", O_RDWR);
        struct v4l2_format f;
        struct bufmap om[2], cm[2];
        if (fd < 0 || set_fmt(fd, OUTMP, PF_VDT1, 64, 48, &f) || reqbufs(fd, OUTMP, 2, NULL) != 2 || map_bufs(fd, OUTMP, 2, om)) _exit(3);
        if (reqbufs(fd, CAPMP, 2, NULL) != 2 || map_bufs(fd, CAPMP, 2, cm) || qbuf(fd, CAPMP, 0, 0, -1, NULL) || qbuf(fd, CAPMP, 1, 0, -1, NULL) || stream(fd, CAPMP, 1)) _exit(6);
        hdr(om[0].p, 64, 48, 0);
        if (qbuf(fd, OUTMP, 0, 16, -1, NULL) || stream(fd, OUTMP, 1)) _exit(4);
        hdr(om[1].p, 64, 48, 1);
        ((uint8_t *)om[1].p)[12] = 0xAA;
        (void)qbuf(fd, OUTMP, 1, 16, -1, NULL);
        _exit(5);
    }
    CHECK(pid > 0, "fork");
    if (pid <= 0) return;
    usleep(300000);
    int st = 0;
    CHECK(waitpid(pid, &st, WNOHANG) == 0, "child is parked in the stuck job");
    kill(pid, SIGKILL);
    int done = 0;
    for (int k = 0; k < 50 && !done; k++) { if (waitpid(pid, &st, WNOHANG) == pid) done = 1; else usleep(100000); }
    CHECK(done && WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL, "SIGKILL removes the process within 5 s");
    if (!done) { kill(pid, SIGKILL); return; }
    int fd = open("/dev/video12", O_RDWR | O_NONBLOCK);
    struct v4l2_capability cap;
    memset(&cap, 0, sizeof cap);
    CHECK(fd >= 0 && ioc(fd, VIDIOC_QUERYCAP, &cap) == 0, "node usable after the kill (no lock left held)");
    if (fd >= 0) close(fd);
}

static void test_create_bufs(void) {
    SECTION("CREATE_BUFS");
    int fd = open("/dev/video10", O_RDWR | O_NONBLOCK);
    CHECK(fd >= 0, "open");
    if (fd < 0) return;
    struct v4l2_format f;
    CHECK(set_fmt(fd, OUTMP, PF_VDT1, 64, 48, &f) == 0, "S_FMT");
    struct v4l2_create_buffers cb;
    memset(&cb, 0, sizeof cb);
    cb.count = 2; cb.memory = V4L2_MEMORY_MMAP; cb.format = f;
    cb.format.type = OUTMP;
    CHECK(ioc(fd, VIDIOC_CREATE_BUFS, &cb) == 0 && cb.index == 0 && cb.count == 2 && (cb.capabilities & V4L2_BUF_CAP_SUPPORTS_MMAP), "CREATE_BUFS 2");
    cb.count = 1;
    CHECK(ioc(fd, VIDIOC_CREATE_BUFS, &cb) == 0 && cb.index == 2 && cb.count == 1, "CREATE_BUFS appends (index %u)", cb.index);
    struct bufmap m[3];
    CHECK(map_bufs(fd, OUTMP, 3, m) == 0, "mmap all three");
    struct v4l2_exportbuffer e;
    memset(&e, 0, sizeof e);
    e.type = OUTMP; e.index = 2; e.flags = O_RDWR | O_CLOEXEC;
    CHECK(ioc(fd, VIDIOC_EXPBUF, &e) == 0, "EXPBUF of an OUTPUT buffer");
    memcpy(m[2].p, "ALIVE", 6);
    close(fd);
    // The exported dma-buf keeps the memory after the node is closed.
    void *p = mmap(NULL, 4096, PROT_READ, MAP_SHARED, e.fd, 0);
    CHECK(p != MAP_FAILED && !memcmp(p, "ALIVE", 6), "dma-buf outlives the V4L2 open");
    if (p != MAP_FAILED) munmap(p, 4096);
    close(e.fd);
}

// ── lane v4l2mem: DMABUF import, NV12M, QUERYMENU, S_SELECTION, async job_done, sysfs ──
_Static_assert(sizeof(struct v4l2_querymenu) == 44, "v4l2_querymenu");
_Static_assert(VIDIOC_QUERYMENU == 0xC02C5625u, "QUERYMENU nr");
_Static_assert(VIDIOC_S_SELECTION == 0xC040565Fu, "S_SELECTION nr");

#define PF_NM12 V4L2_PIX_FMT_NV12M

// QBUF of `nplanes` planes with explicit memory type, plane fds and lengths.
static int qbuf_ex(int fd, unsigned type, unsigned mem, unsigned idx, unsigned nplanes, const int *fds, const unsigned *lens, unsigned used0) {
    struct v4l2_plane pl[VIDEO_MAX_PLANES];
    struct v4l2_buffer b;
    memset(pl, 0, sizeof pl); memset(&b, 0, sizeof b);
    b.type = type; b.memory = mem; b.index = idx; b.m.planes = pl; b.length = nplanes;
    pl[0].bytesused = used0;
    for (unsigned k = 0; k < nplanes; k++) {
        if (fds) pl[k].m.fd = fds[k];
        if (lens) pl[k].length = lens[k];
    }
    return ioc(fd, VIDIOC_QBUF, &b);
}

// DQBUF with `nplanes` planes; returns the index or -errno; planes copied to `out` when non-NULL.
static int dqbuf_ex(int fd, unsigned type, unsigned mem, unsigned nplanes, struct v4l2_buffer *b, struct v4l2_plane *out) {
    struct v4l2_plane pl[VIDEO_MAX_PLANES];
    memset(pl, 0, sizeof pl); memset(b, 0, sizeof *b);
    b->type = type; b->memory = mem; b->m.planes = pl; b->length = nplanes;
    if (ioc(fd, VIDIOC_DQBUF, b) < 0) return -errno;
    if (out) memcpy(out, pl, sizeof(struct v4l2_plane) * nplanes);
    return (int)b->index;
}

static int reqbufs_mem(int fd, unsigned type, unsigned mem, unsigned n, unsigned *caps) {
    struct v4l2_requestbuffers rb;
    memset(&rb, 0, sizeof rb);
    rb.count = n; rb.type = type; rb.memory = mem;
    if (ioc(fd, VIDIOC_REQBUFS, &rb) < 0) return -1;
    if (caps) *caps = rb.capabilities;
    return (int)rb.count;
}

static int expbuf_plane(int fd, unsigned type, unsigned idx, unsigned plane) {
    struct v4l2_exportbuffer e;
    memset(&e, 0, sizeof e);
    e.type = type; e.index = idx; e.plane = plane; e.flags = O_RDWR | O_CLOEXEC;
    if (ioc(fd, VIDIOC_EXPBUF, &e) < 0) return -1;
    return e.fd;
}

// The planes of an NV12M frame joined into the NV12 image verify_nv12 checks.
static int verify_nv12m(const uint8_t *y, const uint8_t *uv, unsigned w, unsigned h, unsigned seq) {
    unsigned aw = al16(w), ah = al16(h);
    uint8_t *img = malloc((size_t)aw * ah * 3 / 2);
    if (!img) return 0;
    memcpy(img, y, (size_t)aw * ah);
    memcpy(img + (size_t)aw * ah, uv, (size_t)aw * ah / 2);
    int ok = verify_nv12(img, w, h, seq);
    free(img);
    return ok;
}

static void test_querymenu(void) {
    SECTION("QUERYMENU");
    int fd = open("/dev/video13", O_RDWR | O_NONBLOCK);
    CHECK(fd >= 0, "open /dev/video13");
    if (fd < 0) return;
    struct v4l2_queryctrl qc;
    memset(&qc, 0, sizeof qc);
    qc.id = CID_VDEC_MODE;
    CHECK(ioc(fd, VIDIOC_QUERYCTRL, &qc) == 0 && qc.type == V4L2_CTRL_TYPE_MENU && qc.minimum == 0 && qc.maximum == 2 && qc.default_value == 1,
          "QUERYCTRL menu: type %u %d..%d def %d", qc.type, qc.minimum, qc.maximum, qc.default_value);
    memset(&qc, 0, sizeof qc);
    qc.id = CID_VDEC_RATE;
    CHECK(ioc(fd, VIDIOC_QUERYCTRL, &qc) == 0 && qc.type == V4L2_CTRL_TYPE_INTEGER_MENU && qc.maximum == 2, "QUERYCTRL integer menu: type %u", qc.type);
    static const char *const names[3] = { "Off", "Fast", "Slow" };
    for (unsigned i = 0; i < 3; i++) {
        struct v4l2_querymenu qm;
        memset(&qm, 0, sizeof qm);
        qm.id = CID_VDEC_MODE; qm.index = i;
        CHECK(ioc(fd, VIDIOC_QUERYMENU, &qm) == 0 && !strcmp((char *)qm.name, names[i]), "QUERYMENU mode %u '%s'", i, qm.name);
    }
    static const long long rates[3] = { 100, 250, 4000 };
    for (unsigned i = 0; i < 3; i++) {
        struct v4l2_querymenu qm;
        memset(&qm, 0, sizeof qm);
        qm.id = CID_VDEC_RATE; qm.index = i;
        CHECK(ioc(fd, VIDIOC_QUERYMENU, &qm) == 0 && qm.value == rates[i], "QUERYMENU rate %u = %lld", i, (long long)qm.value);
    }
    struct v4l2_querymenu qm;
    memset(&qm, 0, sizeof qm);
    qm.id = CID_VDEC_MODE; qm.index = 3;
    CHECK(ioc(fd, VIDIOC_QUERYMENU, &qm) < 0 && errno == EINVAL, "QUERYMENU index past max -> EINVAL");
    memset(&qm, 0, sizeof qm);
    qm.id = V4L2_CID_MIN_BUFFERS_FOR_CAPTURE; qm.index = 0;
    CHECK(ioc(fd, VIDIOC_QUERYMENU, &qm) < 0 && errno == EINVAL, "QUERYMENU of an integer control -> EINVAL");
    memset(&qm, 0, sizeof qm);
    qm.id = 0x00ABCDEF; qm.index = 0;
    CHECK(ioc(fd, VIDIOC_QUERYMENU, &qm) < 0 && errno == EINVAL, "QUERYMENU unknown control -> EINVAL");
    struct v4l2_control ctl = { .id = CID_VDEC_MODE, .value = 2 };
    CHECK(ioc(fd, VIDIOC_S_CTRL, &ctl) == 0, "S_CTRL menu 2");
    ctl.value = 3;
    CHECK(ioc(fd, VIDIOC_S_CTRL, &ctl) < 0 && errno == ERANGE, "S_CTRL menu 3 -> ERANGE");
    close(fd);
}

static int sel_op(int fd, unsigned long cmd, unsigned type, unsigned target, unsigned flags, int l, int t, unsigned w, unsigned h, struct v4l2_selection *o) {
    struct v4l2_selection s;
    memset(&s, 0, sizeof s);
    s.type = type; s.target = target; s.flags = flags;
    s.r.left = l; s.r.top = t; s.r.width = w; s.r.height = h;
    int r = ioc(fd, cmd, &s);
    if (o) *o = s;
    return r;
}

static void test_selection(void) {
    SECTION("S_SELECTION");
    int fd = open("/dev/video10", O_RDWR | O_NONBLOCK);
    CHECK(fd >= 0, "open");
    if (fd < 0) return;
    struct v4l2_format f;
    CHECK(set_fmt(fd, OUTMP, PF_VDT1, 100, 60, &f) == 0, "S_FMT OUTPUT 100x60");
    struct v4l2_selection s;
    CHECK(sel_op(fd, VIDIOC_G_SELECTION, CAPMP, V4L2_SEL_TGT_COMPOSE, 0, 0, 0, 0, 0, &s) == 0 && s.r.width == 100 && s.r.height == 60, "G COMPOSE = visible");
    CHECK(sel_op(fd, VIDIOC_S_SELECTION, CAPMP, V4L2_SEL_TGT_COMPOSE, 0, 8, 4, 64, 32, &s) == 0
          && s.r.left == 8 && s.r.top == 4 && s.r.width == 64 && s.r.height == 32, "S COMPOSE 8,4 64x32 -> %d,%d %ux%u", s.r.left, s.r.top, s.r.width, s.r.height);
    CHECK(sel_op(fd, VIDIOC_G_SELECTION, CAPMP, V4L2_SEL_TGT_COMPOSE, 0, 0, 0, 0, 0, &s) == 0
          && s.r.left == 8 && s.r.top == 4 && s.r.width == 64 && s.r.height == 32, "G COMPOSE keeps the set rectangle");
    CHECK(sel_op(fd, VIDIOC_G_SELECTION, CAPMP, V4L2_SEL_TGT_COMPOSE_DEFAULT, 0, 0, 0, 0, 0, &s) == 0 && s.r.width == 100 && s.r.height == 60, "COMPOSE_DEFAULT unchanged");
    // Bounds are the padded 112x64 frame: an oversized request is clamped to them.
    CHECK(sel_op(fd, VIDIOC_S_SELECTION, CAPMP, V4L2_SEL_TGT_COMPOSE, 0, 0, 0, 200, 200, &s) == 0 && s.r.width == 112 && s.r.height == 64,
          "S COMPOSE 200x200 clamped to the bounds: %ux%u", s.r.width, s.r.height);
    CHECK(sel_op(fd, VIDIOC_S_SELECTION, CAPMP, V4L2_SEL_TGT_COMPOSE, 0, 100, 0, 50, 10, &s) == 0 && s.r.left == 100 && s.r.width == 12 && s.r.height == 10,
          "S COMPOSE past the right edge: %d %ux%u", s.r.left, s.r.width, s.r.height);
    CHECK(sel_op(fd, VIDIOC_S_SELECTION, CAPMP, V4L2_SEL_TGT_COMPOSE, V4L2_SEL_FLAG_GE, 100, 0, 50, 10, &s) < 0 && errno == ERANGE, "GE flag, request cannot be covered -> ERANGE");
    CHECK(sel_op(fd, VIDIOC_S_SELECTION, CAPMP, V4L2_SEL_TGT_COMPOSE, V4L2_SEL_FLAG_LE, 0, 0, 200, 200, &s) == 0 && s.r.width == 112, "LE flag, clamped result inside the request");
    CHECK(sel_op(fd, VIDIOC_S_SELECTION, CAPMP, V4L2_SEL_TGT_COMPOSE, 0, 0, 0, 0, 10, &s) < 0 && errno == EINVAL, "empty rectangle -> EINVAL");
    CHECK(sel_op(fd, VIDIOC_S_SELECTION, CAPMP, V4L2_SEL_TGT_COMPOSE_DEFAULT, 0, 0, 0, 32, 32, &s) < 0 && errno == EINVAL, "COMPOSE_DEFAULT is read-only");
    CHECK(sel_op(fd, VIDIOC_S_SELECTION, CAPMP, V4L2_SEL_TGT_COMPOSE_BOUNDS, 0, 0, 0, 32, 32, &s) < 0 && errno == EINVAL, "COMPOSE_BOUNDS is read-only");
    CHECK(sel_op(fd, VIDIOC_S_SELECTION, CAPMP, V4L2_SEL_TGT_CROP, 0, 0, 0, 32, 32, &s) < 0 && errno == EINVAL, "CROP -> EINVAL on a decoder");
    CHECK(sel_op(fd, VIDIOC_S_SELECTION, OUTMP, V4L2_SEL_TGT_COMPOSE, 0, 0, 0, 32, 32, &s) < 0 && errno == EINVAL, "OUTPUT queue -> EINVAL");
    // A new OUTPUT format is a new stream: the rectangle goes back to the visible size.
    CHECK(set_fmt(fd, OUTMP, PF_VDT1, 64, 48, &f) == 0, "S_FMT OUTPUT 64x48");
    CHECK(sel_op(fd, VIDIOC_G_SELECTION, CAPMP, V4L2_SEL_TGT_COMPOSE, 0, 0, 0, 0, 0, &s) == 0 && s.r.left == 0 && s.r.width == 64 && s.r.height == 48, "COMPOSE reset by a new stream");
    close(fd);
}

static void test_dmabuf(void) {
    SECTION("DMABUF import");
    int a = open("/dev/video10", O_RDWR | O_NONBLOCK);
    int e = open("/dev/video10", O_RDWR | O_NONBLOCK);
    CHECK(a >= 0 && e >= 0, "open twice");
    if (a < 0 || e < 0) return;
    struct v4l2_format f;
    CHECK(set_fmt(e, OUTMP, PF_VDT1, 64, 48, &f) == 0, "exporter S_FMT");
    CHECK(reqbufs(e, CAPMP, 2, NULL) == 2, "exporter REQBUFS CAPTURE 2");
    struct bufmap em[2], eom[1];
    CHECK(map_bufs(e, CAPMP, 2, em) == 0, "exporter mmap CAPTURE");
    int cfd[2] = { expbuf_plane(e, CAPMP, 0, 0), expbuf_plane(e, CAPMP, 1, 0) };
    CHECK(cfd[0] >= 3 && cfd[1] >= 3, "exporter EXPBUF CAPTURE x2");
    CHECK(reqbufs(e, OUTMP, 1, NULL) == 1 && map_bufs(e, OUTMP, 1, eom) == 0, "exporter OUTPUT buffer");
    int ofd = expbuf_plane(e, OUTMP, 0, 0);
    CHECK(ofd >= 3, "exporter EXPBUF OUTPUT");
    if (cfd[0] < 3 || cfd[1] < 3 || ofd < 3) { close(a); close(e); return; }
    unsigned caps = 0;

    // A dma-buf too small for the format is refused: 128x96 NV12 needs 18432 bytes, the exported buffer has 8192.
    CHECK(set_fmt(a, OUTMP, PF_VDT1, 128, 96, &f) == 0, "S_FMT 128x96");
    CHECK(reqbufs_mem(a, CAPMP, V4L2_MEMORY_DMABUF, 1, &caps) == 1 && (caps & V4L2_BUF_CAP_SUPPORTS_DMABUF), "REQBUFS DMABUF caps %x", caps);
    CHECK(qbuf_ex(a, CAPMP, V4L2_MEMORY_DMABUF, 0, 1, &cfd[0], NULL, 0) < 0 && errno == EINVAL, "QBUF of a too small dma-buf -> EINVAL");
    CHECK(reqbufs_mem(a, CAPMP, V4L2_MEMORY_DMABUF, 0, NULL) == 0, "REQBUFS 0");
    CHECK(set_fmt(a, OUTMP, PF_VDT1, 64, 48, &f) == 0, "S_FMT 64x48");

    CHECK(reqbufs_mem(a, CAPMP, V4L2_MEMORY_DMABUF, 2, &caps) == 2 && (caps & V4L2_BUF_CAP_SUPPORTS_DMABUF) && (caps & V4L2_BUF_CAP_SUPPORTS_MMAP), "REQBUFS DMABUF CAPTURE 2 caps %x", caps);
    struct v4l2_plane pl[1];
    struct v4l2_buffer b;
    memset(pl, 0, sizeof pl); memset(&b, 0, sizeof b);
    b.type = CAPMP; b.memory = V4L2_MEMORY_DMABUF; b.index = 0; b.m.planes = pl; b.length = 1;
    CHECK(ioc(a, VIDIOC_QUERYBUF, &b) == 0 && b.memory == V4L2_MEMORY_DMABUF && pl[0].length == 64 * 48 * 3 / 2, "QUERYBUF reports DMABUF, length %u", pl[0].length);
    CHECK(qbuf_ex(a, CAPMP, V4L2_MEMORY_MMAP, 0, 1, NULL, NULL, 0) < 0 && errno == EINVAL, "QBUF with the wrong memory type -> EINVAL");
    int bad = -1;
    CHECK(qbuf_ex(a, CAPMP, V4L2_MEMORY_DMABUF, 0, 1, &bad, NULL, 0) < 0, "QBUF with fd -1 fails");
    int nul = open("/dev/null", O_RDWR);
    CHECK(qbuf_ex(a, CAPMP, V4L2_MEMORY_DMABUF, 0, 1, &nul, NULL, 0) < 0 && errno == EINVAL, "QBUF with a non-dma-buf fd -> EINVAL");
    close(nul);
    unsigned small = 100;
    CHECK(qbuf_ex(a, CAPMP, V4L2_MEMORY_DMABUF, 0, 1, &cfd[0], &small, 0) < 0 && errno == EINVAL, "QBUF with a too short plane length -> EINVAL");
    CHECK(expbuf_plane(a, CAPMP, 0, 0) < 0 && errno == EINVAL, "EXPBUF of a DMABUF queue -> EINVAL");
    CHECK(qbuf_ex(a, CAPMP, V4L2_MEMORY_DMABUF, 0, 1, &cfd[0], NULL, 0) == 0 && qbuf_ex(a, CAPMP, V4L2_MEMORY_DMABUF, 1, 1, &cfd[1], NULL, 0) == 0, "QBUF CAPTURE x2 with dma-bufs");
    // The coded data comes from a dma-buf too.
    CHECK(reqbufs_mem(a, OUTMP, V4L2_MEMORY_DMABUF, 1, NULL) == 1, "REQBUFS OUTPUT DMABUF");
    hdr(eom[0].p, 64, 48, 11);
    CHECK(qbuf_ex(a, OUTMP, V4L2_MEMORY_DMABUF, 0, 1, &ofd, NULL, 16) == 0, "QBUF OUTPUT dma-buf");
    CHECK(stream(a, CAPMP, 1) == 0 && stream(a, OUTMP, 1) == 0, "STREAMON");
    int pr = pollev(a, POLLIN);
    CHECK(pr & POLLIN, "poll POLLIN (%x)", pr);
    int i = dqbuf_ex(a, CAPMP, V4L2_MEMORY_DMABUF, 1, &b, pl);
    CHECK(i == 0 && !(b.flags & V4L2_BUF_FLAG_ERROR) && pl[0].bytesused == 64 * 48 * 3 / 2, "DQBUF CAPTURE -> %d used %u", i, pl[0].bytesused);
    CHECK(i == 0 && verify_nv12(em[0].p, 64, 48, 11), "the frame landed in the imported dma-buf (seen through the exporter's mmap)");
    void *dp = mmap(NULL, 4608, PROT_READ, MAP_SHARED, cfd[0], 0);
    CHECK(dp != MAP_FAILED && verify_nv12(dp, 64, 48, 11), "pixels through the dma-buf mapping");
    if (dp != MAP_FAILED) munmap(dp, 4608);
    CHECK(dqbuf_ex(a, OUTMP, V4L2_MEMORY_DMABUF, 1, &b, pl) == 0 && !(b.flags & V4L2_BUF_FLAG_ERROR), "DQBUF OUTPUT");
    // The next frame goes through the same OUTPUT dma-buf into the second CAPTURE dma-buf.
    hdr(eom[0].p, 64, 48, 12);
    CHECK(qbuf_ex(a, OUTMP, V4L2_MEMORY_DMABUF, 0, 1, &ofd, NULL, 16) == 0, "QBUF OUTPUT again");
    pr = pollev(a, POLLIN);
    i = dqbuf_ex(a, CAPMP, V4L2_MEMORY_DMABUF, 1, &b, pl);
    CHECK(i == 1 && verify_nv12(em[1].p, 64, 48, 12), "second frame in dma-buf 1 (-> %d)", i);
    CHECK(reqbufs_mem(a, CAPMP, V4L2_MEMORY_MMAP, 2, NULL) == 2, "REQBUFS back to MMAP");
    close(a);
    // The exporter's memory outlives the importer.
    CHECK(verify_nv12(em[0].p, 64, 48, 11), "exporter memory intact after the importer closed");
    close(e);
    close(cfd[0]); close(cfd[1]); close(ofd);
}

// QBUF/PREPARE_BUF of a USERPTR buffer (one plane): the plane's address and length come from the application.
static int up_buf(int fd, unsigned long cmd, unsigned type, unsigned idx, void *ptr, unsigned len, unsigned used, struct v4l2_buffer *b) {
    struct v4l2_plane pl[VIDEO_MAX_PLANES];
    memset(pl, 0, sizeof pl); memset(b, 0, sizeof *b);
    b->type = type; b->memory = V4L2_MEMORY_USERPTR; b->index = idx; b->m.planes = pl; b->length = 1;
    pl[0].m.userptr = (unsigned long)ptr; pl[0].length = len; pl[0].bytesused = used;
    return ioc(fd, cmd, b);
}

static void test_userptr(void) {
    SECTION("USERPTR");
    int a = open("/dev/video10", O_RDWR | O_NONBLOCK);
    CHECK(a >= 0, "open");
    if (a < 0) return;
    struct v4l2_format f;
    CHECK(set_fmt(a, OUTMP, PF_VDT1, 64, 48, &f) == 0, "S_FMT 64x48");
    unsigned caps = 0;
    CHECK(reqbufs_mem(a, CAPMP, V4L2_MEMORY_USERPTR, 2, &caps) == 2 && (caps & V4L2_BUF_CAP_SUPPORTS_USERPTR), "REQBUFS CAPTURE USERPTR caps %x", caps);
    CHECK(reqbufs_mem(a, OUTMP, V4L2_MEMORY_USERPTR, 1, NULL) == 1, "REQBUFS OUTPUT USERPTR");
    struct v4l2_plane pl[1];
    struct v4l2_buffer b;
    memset(pl, 0, sizeof pl); memset(&b, 0, sizeof b);
    b.type = OUTMP; b.memory = V4L2_MEMORY_USERPTR; b.index = 0; b.m.planes = pl; b.length = 1;
    CHECK(ioc(a, VIDIOC_QUERYBUF, &b) == 0 && b.memory == V4L2_MEMORY_USERPTR && pl[0].m.userptr == 0, "QUERYBUF OUTPUT reports USERPTR");
    unsigned olen = pl[0].length, clen = 64 * 48 * 3 / 2;
    uint8_t *ob = calloc(1, olen), *cb0 = calloc(1, clen + 64), *cb1 = calloc(1, clen + 64);
    CHECK(ob && cb0 && cb1, "malloc user buffers");
    if (!ob || !cb0 || !cb1 || olen < 16) { close(a); return; }
    CHECK(up_buf(a, VIDIOC_QBUF, CAPMP, 0, cb0, 100, 0, &b) < 0 && errno == EINVAL, "QBUF with a too short length -> EINVAL");
    CHECK(up_buf(a, VIDIOC_QBUF, CAPMP, 0, NULL, clen, 0, &b) < 0 && errno == EINVAL, "QBUF with a NULL pointer -> EINVAL");
    CHECK(up_buf(a, VIDIOC_QBUF, CAPMP, 0, (void *)8, clen, 0, &b) < 0 && errno == EFAULT, "QBUF with a bad pointer -> EFAULT");
    CHECK(up_buf(a, VIDIOC_QBUF, CAPMP, 0, cb0, clen, 0, &b) == 0 && up_buf(a, VIDIOC_QBUF, CAPMP, 1, cb1, clen, 0, &b) == 0, "QBUF CAPTURE x2 with user memory");
    memset(pl, 0, sizeof pl); memset(&b, 0, sizeof b);
    b.type = CAPMP; b.memory = V4L2_MEMORY_USERPTR; b.index = 1; b.m.planes = pl; b.length = 1;
    CHECK(ioc(a, VIDIOC_QUERYBUF, &b) == 0 && pl[0].m.userptr == (unsigned long)cb1 && (b.flags & V4L2_BUF_FLAG_QUEUED), "QUERYBUF reports the userptr");
    hdr(ob, 64, 48, 21);
    CHECK(up_buf(a, VIDIOC_QBUF, OUTMP, 0, ob, olen, 16, &b) == 0, "QBUF OUTPUT with user memory");
    CHECK(stream(a, CAPMP, 1) == 0 && stream(a, OUTMP, 1) == 0, "STREAMON");
    int pr = pollev(a, POLLIN);
    CHECK(pr & POLLIN, "poll POLLIN (%x)", pr);
    int i = dqbuf_ex(a, CAPMP, V4L2_MEMORY_USERPTR, 1, &b, pl);
    CHECK(i == 0 && !(b.flags & V4L2_BUF_FLAG_ERROR) && pl[0].bytesused == clen && pl[0].m.userptr == (unsigned long)cb0, "DQBUF CAPTURE -> %d used %u", i, pl[0].bytesused);
    CHECK(i == 0 && verify_nv12(cb0, 64, 48, 21), "the frame was copied to the user buffer");
    CHECK(dqbuf_ex(a, OUTMP, V4L2_MEMORY_USERPTR, 1, &b, pl) == 0 && !(b.flags & V4L2_BUF_FLAG_ERROR), "DQBUF OUTPUT");
    hdr(ob, 64, 48, 22);
    CHECK(up_buf(a, VIDIOC_QBUF, OUTMP, 0, ob, olen, 16, &b) == 0, "QBUF OUTPUT again");
    pr = pollev(a, POLLIN);
    i = dqbuf_ex(a, CAPMP, V4L2_MEMORY_USERPTR, 1, &b, pl);
    CHECK(i == 1 && verify_nv12(cb1, 64, 48, 22), "second frame in user buffer 1 (-> %d)", i);
    CHECK(expbuf_plane(a, CAPMP, 0, 0) < 0 && errno == EINVAL, "EXPBUF of a USERPTR queue -> EINVAL");
    CHECK(reqbufs_mem(a, CAPMP, V4L2_MEMORY_MMAP, 2, NULL) == 2, "REQBUFS back to MMAP");
    close(a);
    free(ob); free(cb0); free(cb1);
}

static void test_prepare(void) {
    SECTION("PREPARE_BUF DMABUF");
    int a = open("/dev/video10", O_RDWR | O_NONBLOCK);
    int e = open("/dev/video10", O_RDWR | O_NONBLOCK);
    CHECK(a >= 0 && e >= 0, "open twice");
    if (a < 0 || e < 0) return;
    struct v4l2_format f;
    CHECK(set_fmt(e, OUTMP, PF_VDT1, 64, 48, &f) == 0 && reqbufs(e, CAPMP, 1, NULL) == 1, "exporter S_FMT + REQBUFS");
    struct bufmap em[1];
    CHECK(map_bufs(e, CAPMP, 1, em) == 0, "exporter mmap");
    int cfd = expbuf_plane(e, CAPMP, 0, 0);
    CHECK(cfd >= 3, "exporter EXPBUF");
    if (cfd < 3) { close(a); close(e); return; }
    CHECK(set_fmt(a, OUTMP, PF_VDT1, 64, 48, &f) == 0 && reqbufs_mem(a, CAPMP, V4L2_MEMORY_DMABUF, 1, NULL) == 1, "importer REQBUFS DMABUF");
    struct v4l2_plane pl[1];
    struct v4l2_buffer b;
    int bad = -1;
    CHECK(up_buf(a, VIDIOC_PREPARE_BUF, CAPMP, 0, NULL, 0, 0, &b) < 0, "PREPARE_BUF of a USERPTR buffer on a DMABUF queue fails");
    memset(pl, 0, sizeof pl);
    CHECK(qbuf_ex(a, CAPMP, V4L2_MEMORY_DMABUF, 0, 1, &bad, NULL, 0) < 0, "QBUF with fd -1 fails");
    // PREPARE_BUF imports the dma-buf and sets the PREPARED flag; the buffer is not queued.
    memset(&b, 0, sizeof b);
    b.type = CAPMP; b.memory = V4L2_MEMORY_DMABUF; b.index = 0; b.m.planes = pl; b.length = 1;
    pl[0].m.fd = bad;
    CHECK(ioc(a, VIDIOC_PREPARE_BUF, &b) < 0, "PREPARE_BUF with fd -1 fails");
    pl[0].m.fd = cfd;
    CHECK(ioc(a, VIDIOC_PREPARE_BUF, &b) == 0 && (b.flags & V4L2_BUF_FLAG_PREPARED) && !(b.flags & V4L2_BUF_FLAG_QUEUED), "PREPARE_BUF flags %x", b.flags);
    memset(pl, 0, sizeof pl); memset(&b, 0, sizeof b);
    b.type = CAPMP; b.memory = V4L2_MEMORY_DMABUF; b.index = 0; b.m.planes = pl; b.length = 1;
    CHECK(ioc(a, VIDIOC_QUERYBUF, &b) == 0 && (b.flags & V4L2_BUF_FLAG_PREPARED) && pl[0].m.fd == cfd, "QUERYBUF shows PREPARED, fd %d", pl[0].m.fd);
    // The prepared buffer queues without naming the dma-buf again.
    memset(pl, 0, sizeof pl); memset(&b, 0, sizeof b);
    b.type = CAPMP; b.memory = V4L2_MEMORY_DMABUF; b.index = 0; b.m.planes = pl; b.length = 1;
    pl[0].m.fd = -1;
    CHECK(ioc(a, VIDIOC_QBUF, &b) == 0 && (b.flags & V4L2_BUF_FLAG_QUEUED) && !(b.flags & V4L2_BUF_FLAG_PREPARED), "QBUF of the prepared buffer flags %x", b.flags);
    CHECK(reqbufs_mem(a, OUTMP, V4L2_MEMORY_MMAP, 1, NULL) == 1, "REQBUFS OUTPUT MMAP");
    struct bufmap om[1];
    CHECK(map_bufs(a, OUTMP, 1, om) == 0, "importer mmap OUTPUT");
    hdr(om[0].p, 64, 48, 31);
    CHECK(qbuf_ex(a, OUTMP, V4L2_MEMORY_MMAP, 0, 1, NULL, NULL, 16) == 0 && stream(a, CAPMP, 1) == 0 && stream(a, OUTMP, 1) == 0, "QBUF OUTPUT + STREAMON");
    int pr = pollev(a, POLLIN);
    int i = dqbuf_ex(a, CAPMP, V4L2_MEMORY_DMABUF, 1, &b, pl);
    CHECK((pr & POLLIN) && i == 0 && verify_nv12(em[0].p, 64, 48, 31), "the frame landed in the prepared dma-buf (-> %d)", i);
    close(a);
    close(e);
    close(cfd);
}

static void test_nv12m(void) {
    SECTION("NV12M");
    int a = open("/dev/video10", O_RDWR | O_NONBLOCK);
    int c = open("/dev/video10", O_RDWR | O_NONBLOCK);
    CHECK(a >= 0 && c >= 0, "open twice");
    if (a < 0 || c < 0) return;
    struct v4l2_fmtdesc fdsc;
    unsigned n = 0, got_nm12 = 0, got_nv12 = 0;
    for (;; n++) {
        memset(&fdsc, 0, sizeof fdsc);
        fdsc.type = CAPMP; fdsc.index = n;
        if (ioc(a, VIDIOC_ENUM_FMT, &fdsc) < 0) break;
        if (fdsc.pixelformat == PF_NM12) got_nm12 = 1;
        if (fdsc.pixelformat == V4L2_PIX_FMT_NV12) got_nv12 = 1;
    }
    CHECK(n == 2 && got_nm12 && got_nv12, "ENUM_FMT CAPTURE_MPLANE: %u formats", n);
    n = 0;
    for (;; n++) {
        memset(&fdsc, 0, sizeof fdsc);
        fdsc.type = V4L2_BUF_TYPE_VIDEO_CAPTURE; fdsc.index = n;
        if (ioc(a, VIDIOC_ENUM_FMT, &fdsc) < 0) break;
        CHECK(fdsc.pixelformat != PF_NM12, "single-plane type does not list NV12M");
    }
    CHECK(n == 1, "ENUM_FMT CAPTURE (single-plane): %u formats", n);
    struct v4l2_format f;
    // A multi-planar fourcc on the single-plane type falls back to NV12.
    CHECK(set_fmt(c, V4L2_BUF_TYPE_VIDEO_CAPTURE, PF_NM12, 0, 0, &f) == 0 && f.fmt.pix.pixelformat == V4L2_PIX_FMT_NV12, "single-plane S_FMT NV12M -> NV12 (%x)", f.fmt.pix.pixelformat);
    close(c);

    CHECK(set_fmt(a, OUTMP, PF_VDT1, 100, 60, &f) == 0, "S_FMT OUTPUT 100x60");
    CHECK(set_fmt(a, CAPMP, PF_NM12, 0, 0, &f) == 0 && f.fmt.pix_mp.pixelformat == PF_NM12 && f.fmt.pix_mp.num_planes == 2
          && f.fmt.pix_mp.plane_fmt[0].sizeimage == 112 * 64 && f.fmt.pix_mp.plane_fmt[0].bytesperline == 112
          && f.fmt.pix_mp.plane_fmt[1].sizeimage == 112 * 32 && f.fmt.pix_mp.plane_fmt[1].bytesperline == 112,
          "S_FMT CAPTURE NV12M: planes %u sizes %u/%u", f.fmt.pix_mp.num_planes, f.fmt.pix_mp.plane_fmt[0].sizeimage, f.fmt.pix_mp.plane_fmt[1].sizeimage);
    CHECK(get_fmt(a, CAPMP, &f) == 0 && f.fmt.pix_mp.num_planes == 2 && f.fmt.pix_mp.pixelformat == PF_NM12, "G_FMT keeps NV12M");
    CHECK(reqbufs(a, OUTMP, 1, NULL) == 1 && reqbufs(a, CAPMP, 2, NULL) == 2, "REQBUFS");
    struct bufmap om[1];
    CHECK(map_bufs(a, OUTMP, 1, om) == 0, "mmap OUTPUT");
    struct v4l2_plane pl[2];
    struct v4l2_buffer b;
    memset(pl, 0, sizeof pl); memset(&b, 0, sizeof b);
    b.type = CAPMP; b.memory = V4L2_MEMORY_MMAP; b.index = 1; b.m.planes = pl; b.length = 2;
    CHECK(ioc(a, VIDIOC_QUERYBUF, &b) == 0 && b.length == 2 && pl[0].length == 112 * 64 && pl[1].length == 112 * 32
          && pl[0].m.mem_offset != pl[1].m.mem_offset, "QUERYBUF two planes, offsets %u/%u", pl[0].m.mem_offset, pl[1].m.mem_offset);
    memset(pl, 0, sizeof pl); memset(&b, 0, sizeof b);
    b.type = CAPMP; b.memory = V4L2_MEMORY_MMAP; b.index = 1; b.m.planes = pl; b.length = 1;
    CHECK(ioc(a, VIDIOC_QUERYBUF, &b) < 0 && errno == EINVAL, "QUERYBUF with room for one plane -> EINVAL");
    void *pm[2][2];
    for (unsigned i = 0; i < 2; i++) {
        memset(pl, 0, sizeof pl); memset(&b, 0, sizeof b);
        b.type = CAPMP; b.memory = V4L2_MEMORY_MMAP; b.index = i; b.m.planes = pl; b.length = 2;
        CHECK(ioc(a, VIDIOC_QUERYBUF, &b) == 0, "QUERYBUF %u", i);
        for (unsigned k = 0; k < 2; k++) {
            pm[i][k] = mmap(NULL, pl[k].length, PROT_READ | PROT_WRITE, MAP_SHARED, a, (off_t)pl[k].m.mem_offset);
            CHECK(pm[i][k] != MAP_FAILED, "mmap buffer %u plane %u", i, k);
        }
    }
    CHECK(qbuf_ex(a, CAPMP, V4L2_MEMORY_MMAP, 0, 1, NULL, NULL, 0) < 0 && errno == EINVAL, "QBUF with one plane for a two-plane format -> EINVAL");
    CHECK(qbuf_ex(a, CAPMP, V4L2_MEMORY_MMAP, 0, 2, NULL, NULL, 0) == 0 && qbuf_ex(a, CAPMP, V4L2_MEMORY_MMAP, 1, 2, NULL, NULL, 0) == 0, "QBUF CAPTURE x2");
    hdr(om[0].p, 100, 60, 5);
    CHECK(qbuf(a, OUTMP, 0, 16, -1, NULL) == 0, "QBUF OUTPUT");
    CHECK(stream(a, CAPMP, 1) == 0 && stream(a, OUTMP, 1) == 0, "STREAMON");
    int pr = pollev(a, POLLIN);
    CHECK(pr & POLLIN, "poll POLLIN (%x)", pr);
    int i = dqbuf_ex(a, CAPMP, V4L2_MEMORY_MMAP, 2, &b, pl);
    CHECK(i == 0 && !(b.flags & V4L2_BUF_FLAG_ERROR) && pl[0].bytesused == 112 * 64 && pl[1].bytesused == 112 * 32, "DQBUF -> %d used %u/%u", i, pl[0].bytesused, pl[1].bytesused);
    CHECK(i == 0 && verify_nv12m(pm[0][0], pm[0][1], 100, 60, 5), "the two planes hold the NV12 image");
    // Each plane exports as its own dma-buf.
    int p0 = expbuf_plane(a, CAPMP, 0, 0), p1 = expbuf_plane(a, CAPMP, 0, 1);
    CHECK(p0 >= 3 && p1 >= 3 && p0 != p1, "EXPBUF plane 0/1 -> %d/%d", p0, p1);
    CHECK(expbuf_plane(a, CAPMP, 0, 2) < 0 && errno == EINVAL, "EXPBUF plane 2 -> EINVAL");
    if (p0 >= 3 && p1 >= 3) {
        void *x0 = mmap(NULL, 112 * 64, PROT_READ, MAP_SHARED, p0, 0);
        void *x1 = mmap(NULL, 112 * 32, PROT_READ, MAP_SHARED, p1, 0);
        CHECK(x0 != MAP_FAILED && x1 != MAP_FAILED && verify_nv12m(x0, x1, 100, 60, 5), "the plane dma-bufs hold the image");
        if (x0 != MAP_FAILED) munmap(x0, 112 * 64);
        if (x1 != MAP_FAILED) munmap(x1, 112 * 32);
        close(p0); close(p1);
    }
    close(a);

    // NV12M into two imported dma-bufs, one per plane.
    int e = open("/dev/video10", O_RDWR | O_NONBLOCK);
    int d = open("/dev/video10", O_RDWR | O_NONBLOCK);
    CHECK(e >= 0 && d >= 0, "open exporter and importer");
    if (e < 0 || d < 0) return;
    CHECK(set_fmt(e, OUTMP, PF_VDT1, 100, 60, &f) == 0 && set_fmt(e, CAPMP, PF_NM12, 0, 0, &f) == 0 && reqbufs(e, CAPMP, 1, NULL) == 1, "exporter NV12M");
    void *ex[2];
    int xfd[2];
    for (unsigned k = 0; k < 2; k++) {
        memset(pl, 0, sizeof pl); memset(&b, 0, sizeof b);
        b.type = CAPMP; b.memory = V4L2_MEMORY_MMAP; b.index = 0; b.m.planes = pl; b.length = 2;
        ioc(e, VIDIOC_QUERYBUF, &b);
        ex[k] = mmap(NULL, pl[k].length, PROT_READ | PROT_WRITE, MAP_SHARED, e, (off_t)pl[k].m.mem_offset);
        xfd[k] = expbuf_plane(e, CAPMP, 0, k);
    }
    CHECK(ex[0] != MAP_FAILED && ex[1] != MAP_FAILED && xfd[0] >= 3 && xfd[1] >= 3, "exporter planes mapped and exported");
    CHECK(set_fmt(d, OUTMP, PF_VDT1, 100, 60, &f) == 0 && set_fmt(d, CAPMP, PF_NM12, 0, 0, &f) == 0, "importer NV12M");
    CHECK(reqbufs_mem(d, CAPMP, V4L2_MEMORY_DMABUF, 1, NULL) == 1 && reqbufs(d, OUTMP, 1, NULL) == 1, "importer REQBUFS");
    CHECK(map_bufs(d, OUTMP, 1, om) == 0, "importer mmap OUTPUT");
    unsigned lens[2] = { 112 * 64, 112 * 32 };
    CHECK(qbuf_ex(d, CAPMP, V4L2_MEMORY_DMABUF, 0, 2, xfd, lens, 0) == 0, "QBUF NV12M with two dma-bufs");
    hdr(om[0].p, 100, 60, 9);
    CHECK(qbuf(d, OUTMP, 0, 16, -1, NULL) == 0 && stream(d, CAPMP, 1) == 0 && stream(d, OUTMP, 1) == 0, "queue and STREAMON");
    pollev(d, POLLIN);
    i = dqbuf_ex(d, CAPMP, V4L2_MEMORY_DMABUF, 2, &b, pl);
    CHECK(i == 0 && pl[0].bytesused == 112 * 64 && pl[1].bytesused == 112 * 32, "DQBUF -> %d used %u/%u", i, pl[0].bytesused, pl[1].bytesused);
    CHECK(i == 0 && ex[0] != MAP_FAILED && ex[1] != MAP_FAILED && verify_nv12m(ex[0], ex[1], 100, 60, 9), "frame landed in both imported planes");
    close(d); close(e);
    close(xfd[0]); close(xfd[1]);
}

// ── asynchronous job completion (/dev/video13) ──
static int async_open(struct bufmap *om, struct bufmap *cm) {
    int fd = open("/dev/video13", O_RDWR | O_NONBLOCK);
    CHECK(fd >= 0, "open /dev/video13");
    if (fd < 0) return -1;
    struct v4l2_format f;
    CHECK(set_fmt(fd, OUTMP, PF_VDT1, 64, 48, &f) == 0, "S_FMT");
    CHECK(reqbufs(fd, OUTMP, 4, NULL) == 4 && map_bufs(fd, OUTMP, 4, om) == 0, "OUTPUT buffers");
    CHECK(reqbufs(fd, CAPMP, 4, NULL) == 4 && map_bufs(fd, CAPMP, 4, cm) == 0, "CAPTURE buffers");
    CHECK(stream(fd, CAPMP, 1) == 0, "STREAMON CAPTURE");
    return fd;
}

static void test_async(void) {
    SECTION("async job_done");
    struct bufmap om[4], cm[4];
    int fd = async_open(om, cm);
    if (fd < 0) return;
    for (unsigned k = 0; k < 4; k++) CHECK(qbuf(fd, CAPMP, k, 0, -1, NULL) == 0, "QBUF CAPTURE %u", k);
    for (unsigned k = 0; k < 3; k++) hdr(om[k].p, 64, 48, 1 + k);
    for (unsigned k = 0; k < 3; k++) CHECK(qbuf(fd, OUTMP, k, 16, -1, NULL) == 0, "QBUF OUTPUT %u", k);
    CHECK(stream(fd, OUTMP, 1) == 0, "STREAMON OUTPUT");
    struct v4l2_buffer b;
    // The jobs run in the background: nothing is done yet, and the idle queues do not report an error.
    CHECK(dqbuf(fd, CAPMP, &b, NULL) == -EAGAIN, "no CAPTURE buffer straight after the QBUFs");
    CHECK(dqbuf(fd, OUTMP, &b, NULL) == -EAGAIN, "OUTPUT buffer is still in flight");
    struct pollfd p = { .fd = fd, .events = POLLIN | POLLOUT };
    int r = poll(&p, 1, 0);
    CHECK(r == 0 || !(p.revents & (POLLIN | POLLERR)), "poll while a job runs: revents %x", p.revents);
    int pr = pollev(fd, POLLIN);
    CHECK(pr & POLLIN, "poll POLLIN once the job completes (%x)", pr);
    for (unsigned k = 0; k < 3; k++) {
        pollev(fd, POLLIN);
        unsigned used = 0;
        int i = dqbuf(fd, CAPMP, &b, &used);
        CHECK(i == (int)k && used == 64 * 48 * 3 / 2 && !(b.flags & V4L2_BUF_FLAG_ERROR), "DQBUF CAPTURE #%u -> %d used %u", k, i, used);
        CHECK(i >= 0 && verify_nv12(cm[i].p, 64, 48, 1 + k), "pixels of frame %u", k);
        CHECK(b.sequence == k, "sequence %u", b.sequence);
    }
    for (unsigned k = 0; k < 3; k++) {
        int i = dqbuf(fd, OUTMP, &b, NULL);
        CHECK(i == (int)k && !(b.flags & V4L2_BUF_FLAG_ERROR), "DQBUF OUTPUT #%u -> %d", k, i);
    }
    // A job that fails completes both buffers with the error flag.
    hdr(om[3].p, 64, 48, 4);
    ((uint8_t *)om[3].p)[12] = 0xEE;
    CHECK(qbuf(fd, OUTMP, 3, 16, -1, NULL) == 0, "QBUF failing job");
    pollev(fd, POLLIN);
    int i = dqbuf(fd, CAPMP, &b, NULL);
    CHECK(i == 3 && (b.flags & V4L2_BUF_FLAG_ERROR), "failed job: CAPTURE %d flags %x", i, b.flags);
    i = dqbuf(fd, OUTMP, &b, NULL);
    CHECK(i == 3 && (b.flags & V4L2_BUF_FLAG_ERROR), "failed job: OUTPUT %d flags %x", i, b.flags);
    close(fd);

    SECTION("async job_done: STREAMOFF while a job runs");
    fd = async_open(om, cm);
    if (fd < 0) return;
    CHECK(qbuf(fd, CAPMP, 0, 0, -1, NULL) == 0, "QBUF CAPTURE");
    hdr(om[0].p, 64, 48, 5);
    CHECK(qbuf(fd, OUTMP, 0, 16, -1, NULL) == 0 && stream(fd, OUTMP, 1) == 0, "start a job");
    CHECK(stream(fd, CAPMP, 0) == 0 && stream(fd, OUTMP, 0) == 0, "STREAMOFF both");
    usleep(200000);
    CHECK(stream(fd, CAPMP, 1) == 0 && stream(fd, OUTMP, 1) == 0, "STREAMON again");
    CHECK(dqbuf(fd, CAPMP, &b, NULL) == -EAGAIN && dqbuf(fd, OUTMP, &b, NULL) == -EAGAIN, "the cancelled job completes nothing");
    hdr(om[1].p, 64, 48, 6);
    CHECK(qbuf(fd, CAPMP, 1, 0, -1, NULL) == 0 && qbuf(fd, OUTMP, 1, 16, -1, NULL) == 0, "queue a new job");
    pollev(fd, POLLIN);
    i = dqbuf(fd, CAPMP, &b, NULL);
    CHECK(i == 1 && verify_nv12(cm[1].p, 64, 48, 6), "the new job decodes (-> %d)", i);
    close(fd);

    SECTION("async job_done: drain waits for the running job");
    fd = async_open(om, cm);
    if (fd < 0) return;
    CHECK(qbuf(fd, CAPMP, 0, 0, -1, NULL) == 0 && qbuf(fd, CAPMP, 1, 0, -1, NULL) == 0, "QBUF CAPTURE x2");
    hdr(om[0].p, 64, 48, 7);
    CHECK(qbuf(fd, OUTMP, 0, 16, -1, NULL) == 0 && stream(fd, OUTMP, 1) == 0, "start a job");
    CHECK(decoder_cmd(fd, VIDIOC_DECODER_CMD, V4L2_DEC_CMD_STOP) == 0, "DECODER_CMD STOP while the job runs");
    CHECK(dqbuf(fd, CAPMP, &b, NULL) == -EAGAIN, "no LAST buffer before the job completes");
    pollev(fd, POLLIN);
    i = dqbuf(fd, CAPMP, &b, NULL);
    CHECK(i == 0 && (b.flags & V4L2_BUF_FLAG_LAST) && verify_nv12(cm[0].p, 64, 48, 7), "the decoded frame carries LAST (-> %d flags %x)", i, b.flags);
    CHECK(dqbuf(fd, CAPMP, &b, NULL) == -EPIPE, "DQBUF after LAST -> EPIPE");
    close(fd);
}

// ── /sys/dev/char and /sys/class staging of the video and media nodes ──
static int slurp(const char *path, char *buf, size_t n) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    ssize_t r = read(fd, buf, n - 1);
    close(fd);
    if (r < 0) return -1;
    buf[r] = 0;
    return (int)r;
}

static int dir_has(const char *path, const char *name) {
    DIR *d = opendir(path);
    if (!d) return 0;
    int found = 0;
    struct dirent *e;
    while ((e = readdir(d))) if (!strcmp(e->d_name, name)) found = 1;
    closedir(d);
    return found;
}

static void test_sysfs(void) {
    SECTION("sysfs staging");
    char buf[256], link[256];
    ssize_t n = readlink("/sys/dev/char/81:10", link, sizeof link - 1);
    if (n >= 0) link[n] = 0; else link[0] = 0;
    CHECK(n > 0 && !strcmp(link, "../../class/video4linux/video10"), "readlink 81:10 -> '%s'", link);
    CHECK(slurp("/sys/class/video4linux/video10/dev", buf, sizeof buf) > 0 && !strcmp(buf, "81:10\n"), "video10/dev '%s'", buf);
    CHECK(slurp("/sys/class/video4linux/video10/name", buf, sizeof buf) > 0 && !strcmp(buf, "vdec-test stateful decoder\n"), "video10/name '%s'", buf);
    CHECK(slurp("/sys/dev/char/81:11/name", buf, sizeof buf) > 0 && !strcmp(buf, "vdec-test stateless decoder\n"), "through the char link: 81:11/name '%s'", buf);
    CHECK(slurp("/sys/class/video4linux/video13/index", buf, sizeof buf) > 0 && !strcmp(buf, "0\n"), "video13/index");
    CHECK(slurp("/sys/class/video4linux/video13/uevent", buf, sizeof buf) > 0 && strstr(buf, "MAJOR=81\n") && strstr(buf, "MINOR=13\n") && strstr(buf, "DEVNAME=video13\n"),
          "video13/uevent '%s'", buf);
    n = readlink("/sys/dev/char/239:0", link, sizeof link - 1);
    if (n >= 0) link[n] = 0; else link[0] = 0;
    CHECK(n > 0 && !strcmp(link, "../../class/media/media0"), "readlink 239:0 -> '%s'", link);
    CHECK(slurp("/sys/class/media/media0/dev", buf, sizeof buf) > 0 && !strcmp(buf, "239:0\n"), "media0/dev '%s'", buf);
    CHECK(slurp("/sys/dev/char/239:0/uevent", buf, sizeof buf) > 0 && strstr(buf, "DEVNAME=media0\n"), "through the char link: media0/uevent");
    struct stat st;
    CHECK(stat("/sys/class/video4linux/video10", &st) == 0 && S_ISDIR(st.st_mode), "video10 is a directory");
    CHECK(stat("/sys/dev/char/81:12", &st) == 0 && S_ISDIR(st.st_mode), "81:12 resolves to a directory");
    CHECK(dir_has("/sys/dev/char", "81:10") && dir_has("/sys/dev/char", "81:13") && dir_has("/sys/dev/char", "239:0"), "/sys/dev/char lists the nodes");
    CHECK(dir_has("/sys/class/video4linux", "video10") && dir_has("/sys/class/video4linux", "video13"), "/sys/class/video4linux lists the vdec-test nodes");
    CHECK(dir_has("/sys/class/media", "media0"), "/sys/class/media lists media0");
    CHECK(dir_has("/sys/class/media", "media1") && dir_has("/sys/class/media", "media3") && dir_has("/sys/class/media", "media4"), "/sys/class/media lists the per-driver media1/3/4");
    // Every video node pairs with a media device of the same bus_info (what v4l2-compliance uses to find it).
    static const struct { const char *vid, *med; unsigned vminor; } pair[] = {
        { "/dev/video10", "/dev/media1", 10 }, { "/dev/video11", "/dev/media0", 11 },
        { "/dev/video12", "/dev/media3", 12 }, { "/dev/video13", "/dev/media4", 13 } };
    for (unsigned k = 0; k < 4; k++) {
        int vf = open(pair[k].vid, O_RDWR), mf = open(pair[k].med, O_RDWR);
        struct v4l2_capability cap;
        struct media_device_info mi;
        memset(&cap, 0, sizeof cap); memset(&mi, 0, sizeof mi);
        int ok = vf >= 0 && mf >= 0 && ioc(vf, VIDIOC_QUERYCAP, &cap) == 0 && ioc(mf, MEDIA_IOC_DEVICE_INFO, &mi) == 0;
        CHECK(ok && !strcmp((char *)cap.bus_info, mi.bus_info), "%s and %s share bus_info '%s'", pair[k].vid, pair[k].med, ok ? mi.bus_info : "?");
        struct media_v2_topology t;
        struct media_v2_interface itf[1];
        memset(&t, 0, sizeof t); memset(itf, 0, sizeof itf);
        t.num_interfaces = 1; t.ptr_interfaces = (uintptr_t)itf;
        CHECK(mf >= 0 && ioc(mf, MEDIA_IOC_G_TOPOLOGY, &t) == 0 && itf[0].devnode.minor == pair[k].vminor, "%s topology interface is video%u", pair[k].med, pair[k].vminor);
        if (vf >= 0) close(vf);
        if (mf >= 0) close(mf);
    }
    CHECK(slurp("/sys/class/media/media4/dev", buf, sizeof buf) > 0 && !strcmp(buf, "239:4\n"), "media4/dev");
    CHECK(access("/sys/dev/char/81:99", F_OK) < 0 && errno == ENOENT, "no such node -> ENOENT");
    CHECK(access("/sys/class/video4linux/video99", F_OK) < 0 && errno == ENOENT, "video99 -> ENOENT");
}

int main(int argc, char **argv) {
    (void)argv;
    if (argc > 1) { printf("usage: vdectest\n"); return 2; }
    // Keep stdio's fd numbers occupied: a device opened as fd 0..2 is routed as console stdio.
    for (int t; (t = open("/dev/null", O_RDWR)) >= 0 && t < 3; ) {}
    test_probe();
    test_stateful();
    test_stateless();
    test_dynarray();
    test_stream();
    test_stream_early_capture();
    test_stream_kill();
    test_create_bufs();
    test_querymenu();
    test_selection();
    test_dmabuf();
    test_userptr();
    test_prepare();
    test_nv12m();
    test_async();
    test_sysfs();
    printf("vdectest: SUMMARY %s %d/%d\n", g_fail ? "FAIL" : "PASS", g_pass, g_pass + g_fail);
    return g_fail ? 1 : 0;
}
