#!/usr/bin/env python3
"""A USB device made of alternate settings, for usbfstest.py: QEMU's `usb-redir` asks this program (usbredir protocol,
usbredirproto.h) for everything the device does.

Full speed, 1209:0001, one vendor-specific interface. Endpoint 81 is in every setting, each time different:
  0  bulk 64, bulk OUT 02      1  bulk 16, bulk OUT 02      2  interrupt 32, no OUT      3  bulk 8, OUT 02: refused (STALL)
A setting starts with PACKETS full packets on 81 (sequence number u32, setting, size, filler), the next one ready GAP after the
last was taken, then nothing. As on a real bus, a packet that a transfer took is gone, also when the transfer is cancelled later;
only a transfer of at most one packet has either taken it or not. Lost packets are counted.
Vendor request C0/01 returns: setting u8, refused SET_INTERFACEs u8, lost packets u16, bytes received on 02 u32.
"""
import collections, os, select, socket, struct, threading, time

VID, PID = 0x1209, 0x0001
PACKETS, GAP = 8, 0.005
BULK, INTR, NONE = 2, 3, 255
# setting -> (type, packet size of 81, OUT 02 present)
ALTS = {0: (BULK, 64, True), 1: (BULK, 16, True), 2: (INTR, 32, False), 3: (BULK, 8, True)}
REFUSED = 3
OK, CANCELLED, STALL = 0, 1, 4
(HELLO, CONNECT, RESET, IFACE_INFO, EP_INFO, SET_CONFIG, GET_CONFIG, CONFIG_STATUS, SET_ALT, GET_ALT, ALT_STATUS, START_INTR,
 STOP_INTR, INTR_STATUS, CANCEL) = (0, 1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 15, 16, 17, 21)
CONTROL_P, BULK_P, INTR_P = 100, 101, 103
IDS64 = 1 << 5  # QEMU's id of a transfer is the address of its TRB, which can be above 4 GiB: cut to 32 bits, the answer finds no transfer
CAPS = 1 << 4 | IDS64  # ep_info has the packet sizes; no 32-bit lengths


def descriptors():
    body = b""
    for alt, (ty, mps, out) in ALTS.items():
        body += struct.pack("<9B", 9, 4, 0, alt, 1 + out, 0xFF, 0, 0, 0)
        body += struct.pack("<4BHB", 7, 5, 0x81, ty, mps, 1 if ty == INTR else 0)
        if out: body += struct.pack("<4BHB", 7, 5, 0x02, BULK, mps, 0)
    cfg = struct.pack("<2BH5B", 9, 2, 9 + len(body), 1, 1, 0, 0x80, 50) + body
    dev = struct.pack("<2BH4B3H4B", 18, 1, 0x0200, 0xFF, 0, 0, 64, VID, PID, 0x0100, 0, 0, 0, 1)
    return dev, cfg


def packet(alt, seq):
    mps = ALTS[alt][1]
    return (struct.pack("<I2B", seq, alt, mps) + bytes((seq * 7 + i) & 0xFF for i in range(6, mps)))[:mps]


class Conn:
    """One connection of a QEMU, i.e. one boot."""

    def __init__(self, sock):
        self.s, self.buf = sock, b""
        self.refused = self.lost = self.out = 0
        self.config = 1
        self.header = "<3I"  # type, length, id; the id has 64 bits once both sides said hello and can do it
        self.ids = self.high = 0  # transfers of QEMU, and those with an id above 32 bits
        self.select_alt(0)
        self.send(HELLO, 0, b"usbaltdev".ljust(64, b"\0") + struct.pack("<I", CAPS))
        self.connected = False

    def send(self, ty, ident, data): self.s.sendall(struct.pack(self.header, ty, len(data), ident) + data)

    def select_alt(self, alt):
        self.alt, self.seq, self.ready_at = alt, 0, time.monotonic()
        self.waiting = collections.deque()  # [id, length, packets taken]
        self.answered = None                # (id, packets) of the last bulk IN

    def send_info(self):
        n = lambda *v: bytes(v) + bytes(32 - len(v))
        self.send(IFACE_INFO, 0, struct.pack("<I", 1) + n(0) + n(0xFF) + n(0) + n(0))
        ty, mps, out = ALTS[self.alt]
        types, ival, size = [NONE] * 32, [0] * 32, [0] * 32
        types[0] = types[16] = 0; size[0] = size[16] = 64
        types[17], ival[17], size[17] = ty, 1, mps
        if out: types[2], size[2] = BULK, mps
        self.send(EP_INFO, 0, bytes(types) + bytes(ival) + bytes(32) + struct.pack("<32H", *size))

    # ---- endpoint 81, bulk ----
    def pump(self):
        """Hand out the packets that are due. Returns the seconds until the next one, or None."""
        mps = ALTS[self.alt][1]
        while self.waiting and self.seq < PACKETS:
            wait = self.ready_at - time.monotonic()
            if wait > 0: return wait
            w = self.waiting[0]
            w[2].append(packet(self.alt, self.seq)); self.seq += 1; self.ready_at = time.monotonic() + GAP
            if len(w[2]) * mps >= w[1]:
                self.waiting.popleft()
                self.answered = (w[0], len(w[2]))
                self.bulk_reply(w[0], 0x81, OK, b"".join(w[2])[:w[1]])
        return None

    def bulk_reply(self, ident, ep, status, data, n=None):
        self.send(BULK_P, ident, struct.pack("<2BHI", ep, status, len(data) if n is None else n, 0) + data)

    def cancel(self, ident):
        for w in list(self.waiting):
            if w[0] == ident:
                self.waiting.remove(w); self.lost += len(w[2])
                return self.bulk_reply(ident, 0x81, CANCELLED, b"")
        if self.answered and self.answered[0] == ident:
            # The answer crossed the cancellation and QEMU threw it away. A single packet was never taken, then.
            if self.answered[1] == 1: self.seq -= 1
            else: self.lost += self.answered[1]
            self.answered = None

    # ---- requests ----
    def control(self, ident, h, data):
        ep, req, rt, _, val, idx, n = struct.unpack("<4B3H", h)
        dev, cfg = descriptors()
        status, out = OK, b""
        if (rt, req) == (0x80, 6) and val >> 8 in (1, 2): out = (dev if val >> 8 == 1 else cfg)[:n]
        elif (rt, req) == (0x80, 0): out = b"\0\0"[:n]
        elif (rt, req) == (0xC0, 1): out = struct.pack("<2BHI", self.alt, self.refused, self.lost, self.out)[:n]
        elif (rt, req) == (0x02, 1): pass  # CLEAR_FEATURE(ENDPOINT_HALT)
        else: status = STALL
        self.send(CONTROL_P, ident, struct.pack("<4B3H", ep, req, rt, status, val, idx, len(out) if rt & 0x80 else len(data)) + out)

    def handle(self, ty, ident, b):
        if ty == HELLO:
            if not self.connected:
                self.connected = True
                if len(b) >= 68 and struct.unpack_from("<I", b, 64)[0] & IDS64: self.header = "<2IQ"
                self.send_info()
                self.send(CONNECT, 0, struct.pack("<4B2H", 1, 0xFF, 0, 0, VID, PID))  # full speed
        elif ty == RESET: self.select_alt(0)
        elif ty == SET_CONFIG:
            self.config = b[0]; self.select_alt(0); self.send_info()
            self.send(CONFIG_STATUS, ident, bytes((OK, self.config)))
        elif ty == GET_CONFIG: self.send(CONFIG_STATUS, ident, bytes((OK, self.config)))
        elif ty == SET_ALT:
            iface, alt = b
            if iface != 0 or alt not in ALTS or alt == REFUSED:
                self.refused += 1
                return self.send(ALT_STATUS, ident, bytes((STALL, iface, self.alt)))
            for w in self.waiting: self.bulk_reply(w[0], 0x81, CANCELLED, b"")
            self.select_alt(alt); self.send_info()
            self.send(ALT_STATUS, ident, bytes((OK, iface, alt)))
        elif ty == GET_ALT: self.send(ALT_STATUS, ident, bytes((OK, b[0], self.alt)))
        elif ty == START_INTR:
            good = b[0] == 0x81 and ALTS[self.alt][0] == INTR
            self.send(INTR_STATUS, ident, bytes((OK if good else STALL, b[0])))
            while good and self.seq < PACKETS:
                p = packet(self.alt, self.seq)
                self.send(INTR_P, self.seq, struct.pack("<2BH", b[0], OK, len(p)) + p); self.seq += 1
        elif ty == CANCEL: self.cancel(ident)
        elif ty == CONTROL_P: self.control(ident, b[:10], b[10:])
        elif ty == BULK_P:
            ep, _, n, _ = struct.unpack("<2BHI", b[:8])
            if ep == 0x81 and ALTS[self.alt][0] == BULK: self.waiting.append([ident, n, []])
            elif ep == 0x02 and ALTS[self.alt][2]:
                self.out += len(b) - 8
                self.bulk_reply(ident, ep, OK, b"", len(b) - 8)
            else: self.bulk_reply(ident, ep, STALL, b"")

    def run(self):
        while True:
            t = self.pump()
            if not select.select([self.s], [], [], t)[0]: continue
            d = self.s.recv(65536)
            if not d: return
            self.buf += d
            while len(self.buf) >= (h := struct.calcsize(self.header)):
                ty, n, ident = struct.unpack(self.header, self.buf[:h])
                if len(self.buf) < h + n: break
                body, self.buf = self.buf[h:h + n], self.buf[h + n:]
                if ty in (CONTROL_P, BULK_P, SET_ALT): self.ids += 1; self.high += ident >> 32 != 0
                self.handle(ty, ident, body)


conns = []


def serve(path):
    """Listen on the unix socket `path`; every QEMU that connects gets a device of its own, listed in `conns`."""
    if os.path.exists(path): os.unlink(path)
    l = socket.socket(socket.AF_UNIX); l.bind(path); l.listen(2)

    def one(c):
        try: conns.append(Conn(c)); conns[-1].run()
        except OSError: pass  # the QEMU ended
        finally: c.close()

    def loop():
        while True:
            try: c, _ = l.accept()
            except OSError: return
            threading.Thread(target=one, args=(c,), daemon=True).start()
    threading.Thread(target=loop, daemon=True).start()
    return l


def qemu_args(path, bus, port):
    """`port` must be one without SuperSpeed: on any other QEMU refuses a device without 32-bit lengths."""
    return f"-chardev socket,id=altc,path={path} -device usb-redir,bus={bus},port={port},chardev=altc,id=altdev "


def selftest(ids64):
    """The device alone, without QEMU: sequence, loss on a cancelled long read, refusal; ids of 64 or 32 bits."""
    head, base = ("<2IQ", 0x1_3BD0_E000) if ids64 else ("<3I", 0x3BD0_E000)
    a, b = socket.socketpair()
    threading.Thread(target=lambda: Conn(b).run(), daemon=True).start()
    a.settimeout(5)
    buf, asked = b"", {}  # asked: answer type -> id of the last request that gets one

    def get(want):
        nonlocal buf
        while True:
            f = "<3I" if want == HELLO else head
            h = struct.calcsize(f)
            while len(buf) < h or len(buf) < h + struct.unpack("<I", buf[4:8])[0]: buf += a.recv(65536)
            ty, n, i = struct.unpack(f, buf[:h]); body, buf = buf[h:h + n], buf[h + n:]
            if ty == want:
                assert i == asked.get(ty, i), f"answer to id {i:#x}, asked with {asked[ty]:#x}"
                return i, body

    def put(ty, i, body=b""):
        if ty in (CONTROL_P, BULK_P, SET_ALT): asked[ALT_STATUS if ty == SET_ALT else ty] = base + i
        a.sendall(struct.pack("<3I" if ty == HELLO else head, ty, len(body), 0 if ty == HELLO else base + i) + body)

    def bulk(i, n): put(BULK_P, i, struct.pack("<2BHI", 0x81, 0, n, 0))

    def state():
        put(CONTROL_P, 99, struct.pack("<4B3H", 0x80, 1, 0xC0, 0, 0, 0, 8))
        return struct.unpack("<2BHI", get(CONTROL_P)[1][10:])
    get(HELLO); put(HELLO, 0, bytes(64) + struct.pack("<I", IDS64 if ids64 else 0)); assert len(get(EP_INFO)[1]) == 160; assert len(get(CONNECT)[1]) == 8
    put(SET_ALT, 1, b"\0\1"); assert get(ALT_STATUS)[1] == b"\0\0\1"
    bulk(2, 16); assert get(BULK_P)[1][8:] == packet(1, 0)
    bulk(3, 48); assert get(BULK_P)[1][8:] == b"".join(packet(1, k) for k in (1, 2, 3))
    bulk(4, 16); get(BULK_P); put(CANCEL, 4); bulk(5, 16); assert get(BULK_P)[1][8:] == packet(1, 4)
    assert state() == (1, 0, 0, 0)
    bulk(6, 64); time.sleep(0.008); put(CANCEL, 6); assert get(BULK_P)[1][1] == CANCELLED
    put(SET_ALT, 7, b"\0\3"); assert get(ALT_STATUS)[1] == b"\4\0\1"
    st = state(); assert st[:2] == (1, 1) and st[2] >= 1, st
    put(BULK_P, 8, struct.pack("<2BHI", 2, 0, 5, 0) + b"hello"); assert get(BULK_P)[1] == struct.pack("<2BHI", 2, 0, 5, 0)
    put(SET_ALT, 9, b"\0\2"); get(ALT_STATUS); put(START_INTR, 0, b"\x81"); assert get(INTR_P)[1][4:] == packet(2, 0)
    assert state() == (2, 1, st[2], 5)
    print(f"usbaltdev: self-test ok, ids of {64 if ids64 else 32} bits")


if __name__ == "__main__":
    selftest(False)
    selftest(True)
