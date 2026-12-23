/*
 * libseat.c — LeandrOS libseat ABI shim.
 *
 * Two backends. With SEATD_SOCK in the environment, which greetd's session
 * worker and /bin/login set, everything goes through the login's
 * /usr/libexec/leandros-seat (ports/sysbus/src/bin/leandros-seat.rs) in seatd's
 * protocol: it opens the devices, follows the VT and holds KD_GRAPHICS. See "the
 * login's seat process" below. An error there is final: the seat is never opened
 * the other way instead. Without SEATD_SOCK the process opens the devices itself
 * ("builtin" backend), and the rest of this comment is about that.
 *
 * Implements the full libseat.h ABI (soname libseat.so.1) for a system that
 * runs the compositor as root with a single fixed seat and no VT switching.
 * This lets smithay / wlroots use libseat unmodified while the OS provides no
 * seatd, no logind, and no VT layer.
 *
 * Model
 * -----
 *   - Exactly one seat, named "seat0".
 *   - The process is assumed to already have permission to open DRM and evdev
 *     nodes (it runs as root), so open_device() is a plain open() — no
 *     privileged helper, no drmSetMaster brokering (the compositor calls
 *     DRM SET_MASTER itself once it holds the fd).
 *   - switch_session() is VT_ACTIVATE when the kernel has VTs (a no-op that
 *     reports success when it does not).
 *   - The seat's VT is put in KD_GRAPHICS for the seat's lifetime (see
 *     seat_take_vt()), as seatd/logind do. For a user's session greetd's
 *     session worker has done it already (ports/greetd/session-leandros).
 *   - enable_seat is delivered exactly once, synchronously, from
 *     libseat_open_seat() — matching the plan's D3 contract and the fact that
 *     real libseat may also call back synchronously during open. Callers
 *     (smithay's libseat-rs) install their userdata before the open call
 *     precisely to tolerate this. (On a kernel with VT support and a VT that
 *     is not foreground at open time, open_seat() waits until it is.)
 *   - get_fd() returns a real, pollable eventfd that is never signalled, so a
 *     caller can register it in its event loop and it simply never wakes.
 *     dispatch() therefore always reports "0 messages processed".
 *
 * VT awareness (former work-tracker item 14, piece 3)
 * ----------------------------------------
 * The paragraph above is the *fallback* behaviour and is exactly what a
 * kernel with no VT support does. smithay's KMS paths read is_active() and
 * early-return when inactive, so wherever real VT switching exists,
 * enable_seat/disable_seat must actually fire on real activate/deactivate
 * transitions or the compositor will never resume KMS output after a switch
 * back.
 *
 * The kernel now exposes standard Linux VT semantics: /dev/tty0 ("the active
 * VT") plus numbered /dev/tty1.../dev/tty6, VT_GETSTATE (struct vt_stat)
 * for state, VT_ACTIVATE/VT_WAITACTIVE for switching. This shim uses exactly
 * one corner of that: at libseat_open_seat() time it opens /dev/tty0 and
 * confirms VT_GETSTATE answers. On a kernel that predates this (or any build
 * where /dev/tty0 does not exist, or the ioctl comes back ENOTTY), that
 * probe fails cleanly and the shim behaves exactly as the fallback
 * paragraph above describes -- single always-active seat, disable_seat
 * never emitted. See vt_probe() for the exact rule.
 *
 * /dev/tty0 is root:tty 0620, so a compositor that runs as the user may not
 * open it. It then follows the switch through /sys/class/tty/tty0/active, which
 * everybody may read and whose pollers are told of a change (POLLPRI), as on
 * Linux. The rest is the same; only switch_session() needs /dev/tty0.
 *
 * When the probe succeeds:
 *   - get_fd() returns the /dev/tty0 fd instead of the inert eventfd; the
 *     kernel makes it poll-readable when the active VT has changed since
 *     this open last read it, and read() yields one byte holding the new
 *     active VT number (edge state is per-open, so this doesn't race other
 *     openers).
 *   - dispatch() drains that byte and then re-queries authoritative state
 *     via VT_GETSTATE rather than trusting the byte -- see the comment on
 *     libseat_dispatch() for why -- and fires enable_seat/disable_seat
 *     exactly on transitions of *this seat's* VT between foreground and
 *     not.
 *   - "this seat's VT" is not "whichever VT is active"; it is a single VT
 *     number latched once at open_seat() and never moved again, which is
 *     what makes a comparison against the live active VT mean anything at
 *     all -- see owned_vt() for how it is determined and why the last
 *     resort (the VT in the foreground when the compositor started) is a
 *     derivation rather than a default.
 *
 * Consumer import set satisfied (derived from libseat-sys 0.2.0 extern "C"
 * block + libseat.h): libseat_open_seat, _close_seat, _disable_seat,
 * _open_device, _close_device, _seat_name, _switch_session, _get_fd,
 * _dispatch, _set_log_level, _set_log_handler.
 */

#include "libseat.h"

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/un.h>

#include <linux/vt.h> /* VT_GETSTATE, VT_ACTIVATE, struct vt_stat, MAX_NR_CONSOLES */
#include <linux/kd.h> /* KDSETMODE, KDGETMODE, KD_TEXT, KD_GRAPHICS */

#define SEAT_NAME "seat0"

/* The kernel's "active VT" alias node -- always names whichever VT is
 * currently in the foreground, regardless of which VT this process owns. */
#define VT0_PATH "/dev/tty0"

/* The same for everybody: "tty<n>\n", POLLPRI when it has changed. */
#define VT_ACTIVE_PATH "/sys/class/tty/tty0/active"

struct libseat {
	const struct libseat_seat_listener *listener;
	void *userdata;
	int conn_fd;   /* eventfd; pollable, never signalled (no-VT fallback); with
	                * `broker` the connection to the login's seat process */
	int broker;    /* the seat process opens the devices */
	int events[4]; /* its events that came while an answer was awaited: 1 enable, 0 disable */
	int n_events;
	int vt_fd;     /* readable when the active VT changes: VT0_PATH, or an epoll fd
	                * on active_fd; -1 without VT support */
	int active_fd; /* VT_ACTIVE_PATH when VT0_PATH may not be opened, else -1 */
	int own_vtnr;  /* 1-based VT this seat owns, or -1 if unknown */
	int tty_fd;    /* /dev/tty<own_vtnr>, held for KDSETMODE; -1 if none */
	int set_graphics; /* this seat put own_vtnr into KD_GRAPHICS */
	int active;
};

/* ===================================================================== */
/* Self-tracing (LEANDROS_INPUT_TRACE)                                    */
/*                                                                         */
/* Mirrors the libudev shim's tracer: "[SEATSHIM] pid=<pid> ..." lines so */
/* stderr interleaved from multiple processes (cosmic-comp, cosmic-panel, */
/* cosmic-settings-daemon, Mesa) stays attributable. Disabled unless      */
/* LEANDROS_INPUT_TRACE is set to something other than "" or "0"; the     */
/* getenv() result is cached so it is read exactly once. Hard-capped at   */
/* SEAT_TRACE_BUDGET lines total. trc() saves/restores errno around its   */
/* own work so tracing is provably invisible to errno-reading callers.   */
/* Mirrored to LEANDROS_INPUT_TRACE_DIR/seatshim.<pid>.log (if set) since */
/* stderr alone is not reliable: cosmic-session may repoint fd 2 out from */
/* under a child it launches; see trace_file() below.                    */
/* ===================================================================== */

#define SEAT_TRACE_BUDGET 200

static int trace_on(void) {
	static int cached = -1;
	if (cached < 0) {
		const char *v = getenv("LEANDROS_INPUT_TRACE");
		cached = (v != NULL && v[0] != '\0' && strcmp(v, "0") != 0) ? 1 : 0;
	}
	return cached;
}

#define TRACE_FILE_FAILED ((FILE *)-1)

/* Second sink: LEANDROS_INPUT_TRACE_DIR, if set to a non-empty directory
 * path, gets a per-process file "<dir>/seatshim.<pid>.log" in addition to
 * stderr. Opened lazily on the first traced line; on open failure we fall
 * back to stderr-only and never retry -- TRACE_FILE_FAILED is the sentinel
 * that makes that permanent without re-calling fopen() on every line. */
static FILE *trace_file(void) {
	static FILE *f = NULL;
	if (f == TRACE_FILE_FAILED) return NULL;
	if (f != NULL) return f;

	const char *dir = getenv("LEANDROS_INPUT_TRACE_DIR");
	if (dir == NULL || dir[0] == '\0') {
		f = TRACE_FILE_FAILED;
		return NULL;
	}

	char path[PATH_MAX];
	int n = snprintf(path, sizeof(path), "%s/seatshim.%d.log", dir, (int)getpid());
	if (n < 0 || (size_t)n >= sizeof(path)) {
		f = TRACE_FILE_FAILED;
		return NULL;
	}

	FILE *fp = fopen(path, "ae"); /* 'e' -> O_CLOEXEC, no fd leak across exec */
	if (fp == NULL) {
		f = TRACE_FILE_FAILED;
		return NULL;
	}
	setvbuf(fp, NULL, _IOLBF, 0);
	f = fp;
	return f;
}

static void trc(const char *fmt, ...) {
	static unsigned long n_lines = 0;
	if (!trace_on()) return;
	int saved_errno = errno;
	if (n_lines >= SEAT_TRACE_BUDGET) {
		errno = saved_errno;
		return;
	}
	n_lines++;

	char msg[1024];
	va_list ap;
	va_start(ap, fmt);
	vsnprintf(msg, sizeof(msg), fmt, ap);
	va_end(ap);

	char line[1024 + 64];
	snprintf(line, sizeof(line), "[SEATSHIM] pid=%d %s\n", (int)getpid(), msg);

	fputs(line, stderr);
	fflush(stderr);
	FILE *tf = trace_file();
	if (tf != NULL) {
		fputs(line, tf);
		fflush(tf);
	}

	if (n_lines == SEAT_TRACE_BUDGET) {
		char exhausted[128];
		snprintf(exhausted, sizeof(exhausted),
		         "[SEATSHIM] pid=%d TRACE BUDGET EXHAUSTED after %d lines\n",
		         (int)getpid(), SEAT_TRACE_BUDGET);
		fputs(exhausted, stderr);
		fflush(stderr);
		if (tf != NULL) {
			fputs(exhausted, tf);
			fflush(tf);
		}
	}

	errno = saved_errno;
}

/* -------- logging (accepted, effectively silent by default) -------- */

void libseat_set_log_handler(libseat_log_func handler) {
	(void)handler;
}

void libseat_set_log_level(enum libseat_log_level level) {
	(void)level;
}

/* -------- VT probing -------- */

/* XDG_VTNR: the conventional env var login stacks (pam_systemd, and any
 * future greetd VT-mode session launch) set to tell a session which VT it
 * was placed on. Nothing in this tree sets it yet, but honouring it costs
 * nothing and matches the ecosystem convention smithay/wlroots consumers
 * already expect -- if it's ever set, prefer it outright. Returns a 1-based
 * VT number, or -1 if unset/unparseable. */
static int owned_vt_from_env(void) {
	const char *env = getenv("XDG_VTNR");
	if (env == NULL || env[0] == '\0') {
		return -1;
	}
	char *end = NULL;
	long v = strtol(env, &end, 10);
	if (end == env || *end != '\0' || v <= 0 || v > MAX_NR_CONSOLES) {
		trc("owned_vt_from_env: XDG_VTNR=%s unparseable/out of range", env);
		return -1;
	}
	return (int)v;
}

/* Fallback: derive the owning VT from the process's controlling terminal.
 * This is what wlroots' non-logind "direct" session backend does when
 * XDG_VTNR isn't set, and it needs no cooperation from whatever launched
 * this process -- a getty/login session that ran TIOCSCTTY against
 * /dev/ttyN leaves that exact path resolvable via open("/dev/tty") +
 * ttyname_r() regardless of what ended up on fd 0/1/2. Deliberately
 * conservative: anything that doesn't parse as "/dev/tty" followed by
 * digits (ttyUSB0, ttyS0, pts/3, ...) is rejected rather than guessed at.
 * /dev/tty0 itself parses as VT number 0, which the v <= 0 check below
 * rejects explicitly -- tty0 is the "active VT" alias, never a real VT, and
 * is never a process's controlling terminal in practice, but excluding it
 * on principle costs nothing.
 *
 * Measured on LeandrOS: this never gets as far as the prefix test. ttyname_r
 * returns ENOTTY (25), because musl calls isatty() first and that fails on
 * the fd open("/dev/tty") yields for a session whose ctty is the kernel
 * console. init runs TIOCSCTTY on the console fast path, which records no
 * per-session ctty, so there is no /dev/ttyN name to find and correcting
 * only the *name* would fix nothing. This tier is kept for the day a real
 * per-VT getty exists; until then it declines, correctly. */
static int owned_vt_from_ctty(void) {
	int fd = open("/dev/tty", O_RDONLY | O_NOCTTY | O_CLOEXEC);
	if (fd < 0) {
		trc("owned_vt_from_ctty: open(/dev/tty) failed errno=%d (no controlling terminal?)", errno);
		return -1;
	}
	char buf[64];
	int rc = ttyname_r(fd, buf, sizeof(buf));
	close(fd);
	if (rc != 0) {
		trc("owned_vt_from_ctty: ttyname_r failed rc=%d", rc);
		return -1;
	}

	static const char prefix[] = "/dev/tty";
	size_t plen = sizeof(prefix) - 1;
	if (strncmp(buf, prefix, plen) != 0) {
		trc("owned_vt_from_ctty: ctty=%s not under %s", buf, prefix);
		return -1;
	}
	const char *digits = buf + plen;
	if (digits[0] < '0' || digits[0] > '9') {
		/* ttyUSB0, ttyS0, ttyAMA0, ... -- a real tty, just not a VT. */
		trc("owned_vt_from_ctty: ctty=%s is not a numbered VT", buf);
		return -1;
	}
	char *end = NULL;
	long v = strtol(digits, &end, 10);
	if (end == digits || *end != '\0' || v <= 0 || v > MAX_NR_CONSOLES) {
		/* v == 0 rejects /dev/tty0 itself, the "active VT" alias, which is
		 * never a process's controlling terminal in practice but is
		 * rejected on principle rather than by accident. */
		trc("owned_vt_from_ctty: ctty=%s out of VT range", buf);
		return -1;
	}
	return (int)v;
}

/* Last resort: the VT that is in the foreground *right now*, at the moment
 * libseat_open_seat() is called.
 *
 * This is not a guess, and it is not a default. It is the same derivation
 * the DRM layer already uses to decide who holds master: a grant records
 * `vt::active()` at the instant it is made, and lapses when the active VT
 * moves away from it (see drivers/src/drm_device_interface.rs and the
 * commit "drm: master follows the VT"). A compositor calls open_seat()
 * during start-up and claims the display moments later, on the same VT, so
 * adopting the foreground VT here makes the two answers agree *by
 * construction* rather than by configuration -- and a shim that disagreed
 * with the master gate would be worse than one that never fires at all.
 *
 * seatd resolves the same question the same way when it is not told: its
 * terminal.c reads the current VT out of /dev/tty0 and binds the seat to
 * it. We are only doing it in-process because there is no daemon.
 *
 * Why this is needed at all on LeandrOS: neither of the two tiers above can
 * ever resolve here, and not because of a bug that could be fixed one level
 * down. There is exactly one login session and it runs on /dev/console;
 * `console_out` writes into SCREENS[ACTIVE] (servers/tty/src/vt.rs), so the
 * console *follows* whichever VT is in the foreground rather than living on
 * one. The session therefore genuinely does not own a VT, and giving it a
 * /dev/ttyN controlling terminal -- or exporting a fixed XDG_VTNR -- would
 * be inventing an ownership that the rest of the system does not honour.
 * What owns a VT here is the compositor, from the moment it starts. That is
 * exactly what this reads. */
static int owned_vt_from_foreground(int active) {
	if (active <= 0 || active > MAX_NR_CONSOLES) {
		trc("owned_vt_from_foreground: active VT %d out of range", active);
		return -1;
	}
	return active;
}

/* Which VT does *this* seat own? Upstream seatd never has to answer this:
 * a real seatd/logind is the process that launched the session onto a VT
 * in the first place, so it always already knows. We have no such daemon,
 * so the compositor process has to work it out for itself, the same way
 * wlroots' direct (non-logind) session backend does: prefer XDG_VTNR, then
 * the controlling terminal, and -- only once both have declined -- the VT
 * that is in the foreground at open_seat() time.
 *
 * The order is a precedence of *decreasing authority*, not of convenience.
 * XDG_VTNR is somebody telling us; a /dev/ttyN ctty is the kernel telling
 * us; the foreground VT is us inferring it. Each tier stays in place so a
 * future greetd/logind that does place the session on a VT wins outright
 * without this file changing.
 *
 * `active` is the foreground VT the caller has already asked for, which is why
 * this takes it as an argument rather than re-querying. */
static int owned_vt(int active) {
	int v = owned_vt_from_env();
	if (v > 0) {
		trc("owned_vt: %d (from XDG_VTNR)", v);
		return v;
	}
	v = owned_vt_from_ctty();
	if (v > 0) {
		trc("owned_vt: %d (from controlling terminal)", v);
		return v;
	}
	v = owned_vt_from_foreground(active);
	if (v > 0) {
		trc("owned_vt: %d (foreground VT at open_seat)", v);
		return v;
	}
	trc("owned_vt: unknown (no XDG_VTNR, no VT controlling terminal, no usable foreground VT)");
	return -1;
}

/* The VT on screen (1-based), or -1 with errno set. Reading active_fd also
 * takes its pending change event. */
static int active_vt(int vt_fd, int active_fd) {
	if (active_fd >= 0) {
		char buf[16];
		ssize_t n = pread(active_fd, buf, sizeof(buf) - 1, 0);
		if (n < 0) {
			return -1;
		}
		buf[n] = '\0';
		int v = 0;
		if (sscanf(buf, "tty%d", &v) != 1 || v <= 0) {
			errno = EINVAL;
			return -1;
		}
		return v;
	}
	struct vt_stat st;
	memset(&st, 0, sizeof(st));
	if (ioctl(vt_fd, VT_GETSTATE, &st) != 0) {
		return -1;
	}
	return st.v_active;
}

/* VT_ACTIVE_PATH and an epoll fd that is readable when it changes: a sysfs file
 * itself is always readable, and the caller of libseat_get_fd() waits for just
 * that. 0, or -1 with errno set. */
static int open_active_file(int *vt_fd, int *active_fd) {
	int fd = open(VT_ACTIVE_PATH, O_RDONLY | O_CLOEXEC);
	if (fd < 0) {
		return -1;
	}
	int ep = epoll_create1(EPOLL_CLOEXEC);
	struct epoll_event ev = {.events = EPOLLPRI, .data.fd = fd};
	if (ep < 0 || epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev) != 0) {
		int e = errno;
		if (ep >= 0) {
			close(ep);
		}
		close(fd);
		errno = e;
		return -1;
	}
	*vt_fd = ep;
	*active_fd = fd;
	return 0;
}

/* Probe for kernel VT support and, if present, this seat's VT. On success
 * seat->vt_fd, active_fd, own_vtnr and active are set. On any failure -- no such
 * device or file, a device that does not understand VT_GETSTATE, or VT ownership
 * that stays unknowable even so -- the seat is left as it was and the caller
 * falls back to always-active. This is the only place that treats "no VT
 * support" as ordinary, not exceptional: everywhere else in the file simply
 * branches on vt_fd < 0.
 *
 * The active VT is asked for *before* ownership is resolved: it is the
 * last-resort answer to "which VT do we own" (see owned_vt_from_foreground()). */
static void vt_probe(struct libseat *seat) {
	int active_fd = -1;
	int fd = open(VT0_PATH, O_RDWR | O_CLOEXEC | O_NONBLOCK);
	if (fd < 0) {
		trc("vt_probe open(%s) failed errno=%d", VT0_PATH, errno);
		if (open_active_file(&fd, &active_fd) != 0) {
			trc("vt_probe %s failed errno=%d -- no VT support, always-active fallback",
			    VT_ACTIVE_PATH, errno);
			return;
		}
	}

	int active = active_vt(fd, active_fd);
	int vtnr = active > 0 ? owned_vt(active) : -1;
	if (vtnr < 0) {
		trc("vt_probe: active VT %d, own VT unknown -- always-active fallback", active);
		close(fd);
		if (active_fd >= 0) {
			close(active_fd);
		}
		return;
	}

	seat->vt_fd = fd;
	seat->active_fd = active_fd;
	seat->own_vtnr = vtnr;
	seat->active = active == vtnr;
	trc("vt_probe -> vt_fd=%d active_fd=%d own_vtnr=%d active VT=%d", fd, active_fd, vtnr, active);
}

/* -------- the seat's VT: KD_GRAPHICS for the session's lifetime -------- */

/* What seatd's terminal_set_graphics() and logind's session_prepare_vt() do
 * for a session placed on a VT: put that VT into KD_GRAPHICS so the kernel
 * console stops drawing on it. Without it the VT stays KD_TEXT under a running
 * compositor, and every switch back to it repaints the console's text plane
 * until the compositor's first present -- the "VT1 text flash" -- because the
 * kernel only knows the VT is graphical while a present is in flight.
 *
 * Mode is per VT and survives switches away and back, so this is done once,
 * at open_seat(), and undone at close_seat(). If the compositor dies without
 * closing the seat, the kernel restores KD_TEXT itself (servers/tty/src/vt.rs
 * cleanup_pid), standing in for the seat daemon that would on Linux.
 *
 * The keyboard is deliberately left alone: seatd also sets K_OFF, but here
 * Ctrl+Alt+Fn is recognised by the kernel ahead of every client (the
 * compositor never sees the F-key), and the kernel disables that chord in any
 * mode that is not a text keyboard mode -- K_OFF would take away the only way
 * out of the session. KD_GRAPHICS alone already keeps keystrokes away from the
 * console's line discipline. */
static void seat_take_vt(struct libseat *seat) {
	if (seat->own_vtnr <= 0) {
		return;
	}
	char path[32];
	snprintf(path, sizeof(path), "/dev/tty%d", seat->own_vtnr);
	int fd = open(path, O_RDWR | O_NOCTTY | O_CLOEXEC | O_NONBLOCK);
	if (fd < 0) {
		trc("take_vt open(%s) failed errno=%d -- console mode left alone", path, errno);
		return;
	}
	int mode = -1;
	if (ioctl(fd, KDGETMODE, &mode) != 0) {
		trc("take_vt KDGETMODE(%s) failed errno=%d -- console mode left alone", path, errno);
		close(fd);
		return;
	}
	seat->tty_fd = fd;
	if (mode == KD_GRAPHICS) {
		/* Someone else (an outer seat on the same VT) already owns the mode;
		 * restoring it at close is theirs to do, not ours. */
		trc("take_vt %s already KD_GRAPHICS; not taking ownership", path);
		return;
	}
	if (ioctl(fd, KDSETMODE, KD_GRAPHICS) != 0) {
		trc("take_vt KDSETMODE(%s, KD_GRAPHICS) failed errno=%d", path, errno);
		return;
	}
	seat->set_graphics = 1;
	trc("take_vt %s -> KD_GRAPHICS", path);
}

static void seat_release_vt(struct libseat *seat) {
	if (seat->tty_fd < 0) {
		return;
	}
	if (seat->set_graphics) {
		if (ioctl(seat->tty_fd, KDSETMODE, KD_TEXT) != 0) {
			trc("release_vt KDSETMODE(KD_TEXT) failed errno=%d", errno);
		} else {
			trc("release_vt tty%d -> KD_TEXT", seat->own_vtnr);
		}
		seat->set_graphics = 0;
	}
	close(seat->tty_fd);
	seat->tty_fd = -1;
}

/* ===================================================================== */
/* The login's seat process (SEATD_SOCK)                                  */
/*                                                                        */
/* seatd's protocol: a header of opcode and size, 16 bits each, then the  */
/* body. Every request but PING is answered at once by one message;       */
/* SEAT_ENABLE and SEAT_DISABLE come at any time.                         */
/* ===================================================================== */

enum {
	REQ_OPEN_SEAT = 1,
	REQ_OPEN_DEVICE = 3,
	REQ_CLOSE_DEVICE = 4,
	REQ_DISABLE_SEAT = 5,
	REQ_SWITCH_SESSION = 6,
	REQ_PING = 7,
	/* The answer to request n is ANSWER + n. */
	ANSWER = 0x8000,
	EV_DISABLE_SEAT = 0x8005,
	EV_ENABLE_SEAT = 0x8006,
	RES_PONG = 0x8007,
	RES_SESSION_SWITCHED = 0x8008,
	RES_SEAT_DISABLED = 0x8009,
	RES_ERROR = 0xffff,
	MAX_BODY = 256 + 2,
};

struct message {
	uint16_t op;
	uint16_t size;
	char body[MAX_BODY];
	int fd; /* a descriptor that came with it, or -1 */
};

/* Exactly `len` bytes, waiting for them, and a descriptor that comes with them.
 * 0, or -1 with errno set (EPIPE: the seat process is gone). */
static int broker_read(int sock, void *buf, size_t len, int *fd) {
	size_t got = 0;
	while (got < len) {
		union {
			struct cmsghdr align;
			char space[CMSG_SPACE(sizeof(int))];
		} ctl;
		struct iovec iov = {.iov_base = (char *)buf + got, .iov_len = len - got};
		struct msghdr h = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = &ctl, .msg_controllen = sizeof(ctl)};
		ssize_t n = recvmsg(sock, &h, MSG_CMSG_CLOEXEC);
		if (n < 0 && errno == EINTR) {
			continue;
		}
		if (n <= 0) {
			if (n == 0) {
				errno = EPIPE;
			}
			return -1;
		}
		struct cmsghdr *c = CMSG_FIRSTHDR(&h); /* there is room for one */
		if (c != NULL && c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS &&
		    c->cmsg_len == CMSG_LEN(sizeof(int))) {
			if (*fd >= 0) {
				close(*fd);
			}
			memcpy(fd, CMSG_DATA(c), sizeof(int));
		}
		got += (size_t)n;
	}
	return 0;
}

/* The next message. 0, or -1 with errno set: the connection is of no more use. */
static int broker_message(struct libseat *seat, struct message *m) {
	m->fd = -1;
	if (broker_read(seat->conn_fd, &m->op, 4, &m->fd) != 0 ||
	    (m->size > MAX_BODY && (errno = EPROTO)) ||
	    broker_read(seat->conn_fd, m->body, m->size, &m->fd) != 0) {
		int e = errno;
		if (m->fd >= 0) {
			close(m->fd);
		}
		trc("broker: connection lost, errno=%d", e);
		errno = e;
		return -1;
	}
	return 0;
}

static int broker_send(struct libseat *seat, uint16_t op, const void *body, uint16_t size) {
	char m[4 + MAX_BODY];
	if (size > MAX_BODY) {
		errno = ENAMETOOLONG;
		return -1;
	}
	memcpy(m, &op, 2);
	memcpy(m + 2, &size, 2);
	if (size > 0) {
		memcpy(m + 4, body, size);
	}
	size_t len = 4 + (size_t)size, done = 0;
	while (done < len) {
		ssize_t n = send(seat->conn_fd, m + done, len - done, MSG_NOSIGNAL);
		if (n < 0 && errno != EINTR) {
			return -1;
		}
		done += n > 0 ? (size_t)n : 0;
	}
	return 0;
}

/* Keeps an event for libseat_dispatch(). 1 if the message was one, 0 if not, -1 on error. */
static int broker_event(struct libseat *seat, const struct message *m) {
	if (m->op != EV_ENABLE_SEAT && m->op != EV_DISABLE_SEAT) {
		return 0;
	}
	if (seat->n_events == (int)(sizeof(seat->events) / sizeof(seat->events[0]))) {
		errno = EPROTO; /* it waits for our answer after each one */
		return -1;
	}
	seat->events[seat->n_events++] = m->op == EV_ENABLE_SEAT;
	return 1;
}

/* One request and its answer, which must be `want`. 0, or -1 with errno set. */
static int broker_request(struct libseat *seat, uint16_t op, const void *body, uint16_t size, uint16_t want,
                          struct message *m) {
	if (broker_send(seat, op, body, size) != 0) {
		return -1;
	}
	int events = seat->n_events;
	for (;;) {
		if (broker_message(seat, m) != 0) {
			return -1;
		}
		int ev = broker_event(seat, m);
		if (ev < 0) {
			return -1;
		}
		if (ev == 0 && m->op != RES_PONG) {
			break;
		}
	}
	/* The caller waits for the connection to be readable, and the event has been
	 * read from it: the answer to a ping makes it readable again. */
	if (seat->n_events > events && broker_send(seat, REQ_PING, NULL, 0) != 0) {
		return -1;
	}
	if (m->op == want) {
		return 0;
	}
	if (m->fd >= 0) {
		close(m->fd);
		m->fd = -1;
	}
	int e = EPROTO;
	if (m->op == RES_ERROR && m->size == sizeof(int)) {
		memcpy(&e, m->body, sizeof(e));
	}
	errno = e;
	return -1;
}

/* Hands the kept events to the listener; the number of them. */
static int broker_deliver(struct libseat *seat) {
	int n = 0;
	while (seat->n_events > 0) {
		int enable = seat->events[0];
		seat->n_events--;
		memmove(seat->events, seat->events + 1, (size_t)seat->n_events * sizeof(seat->events[0]));
		seat->active = enable;
		trc("broker: %s", enable ? "enable_seat" : "disable_seat");
		if (enable) {
			seat->listener->enable_seat(seat, seat->userdata);
		} else {
			seat->listener->disable_seat(seat, seat->userdata);
		}
		n++;
	}
	return n;
}

static int broker_dispatch(struct libseat *seat, int timeout) {
	/* Everything that is there, then its events. */
	int wait = seat->n_events > 0 ? 0 : timeout;
	for (;;) {
		struct pollfd p = {.fd = seat->conn_fd, .events = POLLIN};
		int r = poll(&p, 1, wait);
		if (r < 0 && errno == EINTR) {
			break;
		}
		if (r < 0) {
			return -1;
		}
		if (r == 0) {
			break;
		}
		struct message m;
		if (broker_message(seat, &m) != 0 || broker_event(seat, &m) < 0) {
			return -1;
		}
		if (m.fd >= 0) {
			close(m.fd);
		}
		wait = 0;
	}
	return broker_deliver(seat);
}

/* The seat of the login's seat process at `path`, enabled. NULL with errno set. */
static struct libseat *broker_open_seat(const char *path, const struct libseat_seat_listener *listener,
                                        void *userdata) {
	struct sockaddr_un a = {.sun_family = AF_UNIX};
	if (strlen(path) >= sizeof(a.sun_path)) {
		errno = ENAMETOOLONG;
		return NULL;
	}
	strcpy(a.sun_path, path);
	struct libseat *seat = calloc(1, sizeof(*seat));
	if (seat == NULL) {
		return NULL;
	}
	seat->listener = listener;
	seat->userdata = userdata;
	seat->broker = 1;
	seat->vt_fd = -1;
	seat->active_fd = -1;
	seat->own_vtnr = -1;
	seat->tty_fd = -1;
	struct message m;
	seat->conn_fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
	if (seat->conn_fd < 0 || connect(seat->conn_fd, (struct sockaddr *)&a, sizeof(a)) != 0 ||
	    broker_request(seat, REQ_OPEN_SEAT, NULL, 0, ANSWER + REQ_OPEN_SEAT, &m) != 0) {
		goto fail;
	}
	/* Not before the VT is on screen, for the reason given in libseat_open_seat(). */
	while (!seat->active) {
		if (broker_dispatch(seat, -1) < 0) {
			goto fail;
		}
	}
	return seat;
fail:;
	int e = errno;
	if (seat->conn_fd >= 0) {
		close(seat->conn_fd);
	}
	free(seat);
	errno = e;
	return NULL;
}

/* -------- seat lifecycle -------- */

struct libseat *libseat_open_seat(const struct libseat_seat_listener *listener, void *userdata) {
	if (listener == NULL || listener->enable_seat == NULL || listener->disable_seat == NULL) {
		errno = EINVAL;
		trc("open_seat listener=%p -> seat=(nil) fd=-1", (const void *)listener);
		return NULL;
	}

	const char *sock = getenv("SEATD_SOCK");
	if (sock != NULL && sock[0] != '\0') {
		struct libseat *s = broker_open_seat(sock, listener, userdata);
		int e = errno;
		if (s == NULL) {
			/* Always said: the compositor ends here. */
			fprintf(stderr, "libseat: %s: %s\n", sock, strerror(e));
		}
		trc("open_seat %s -> seat=%p", sock, (void *)s);
		errno = e;
		return s;
	}

	struct libseat *seat = calloc(1, sizeof(*seat));
	if (seat == NULL) {
		errno = ENOMEM;
		trc("open_seat listener=%p -> seat=(nil) fd=-1", (const void *)listener);
		return NULL;
	}

	seat->listener = listener;
	seat->userdata = userdata;
	seat->active = 1;
	seat->vt_fd = -1;
	seat->active_fd = -1;
	seat->own_vtnr = -1;
	seat->tty_fd = -1;
	seat->set_graphics = 0;

	/* A pollable fd that never becomes readable: the caller can add it to
	 * its event loop; it simply never fires (QEMU device set is fixed).
	 * Always opened, even when VT support is present, so behaviour is
	 * unchanged for callers that inspect get_fd() before the VT probe path
	 * exists anywhere else. */
	seat->conn_fd = eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
	if (seat->conn_fd < 0) {
		int e = errno;
		free(seat);
		errno = e;
		trc("open_seat listener=%p -> seat=(nil) fd=-1", (const void *)listener);
		return NULL;
	}

	/* Probe for kernel VT support and this seat's VT ownership. Fails
	 * cleanly (see vt_probe()) on a kernel without VT support, or when VT
	 * ownership can't be determined; either way seat->vt_fd stays -1 and
	 * everything below behaves exactly as it did before this probe
	 * existed. */
	vt_probe(seat);
	if (seat->vt_fd >= 0) {
		seat_take_vt(seat);
	}

	/* Deliver activation before returning, per the D3 contract. If another VT is
	 * in the foreground, wait for this one first: the compositor picks its GPU
	 * only at start-up, from devices it opens only while the seat is active, so
	 * one that starts paused would be left without. dispatch() calls
	 * enable_seat when the VT comes forward. Without VT support seat->active is
	 * always 1 here. */
	if (seat->active) {
		seat->listener->enable_seat(seat, seat->userdata);
	} else {
		trc("open_seat seat=%p waits for VT %d", (void *)seat, seat->own_vtnr);
		while (!seat->active) {
			struct pollfd p = {.fd = seat->vt_fd, .events = POLLIN};
			if (poll(&p, 1, -1) < 0 && errno != EINTR) {
				break;
			}
			libseat_dispatch(seat, 0);
		}
	}
	trc("open_seat listener=%p -> seat=%p fd=%d vt_fd=%d own_vtnr=%d active=%d",
	    (const void *)listener, (void *)seat, seat->conn_fd, seat->vt_fd, seat->own_vtnr,
	    seat->active);
	return seat;
}

int libseat_close_seat(struct libseat *seat) {
	trc("close_seat seat=%p", (void *)seat);
	if (seat == NULL) {
		errno = EINVAL;
		return -1;
	}
	if (seat->conn_fd >= 0) {
		close(seat->conn_fd);
	}
	seat_release_vt(seat);
	if (seat->vt_fd >= 0) {
		close(seat->vt_fd);
	}
	if (seat->active_fd >= 0) {
		close(seat->active_fd);
	}
	free(seat);
	return 0;
}

int libseat_disable_seat(struct libseat *seat) {
	/* Client-side acknowledgement that devices have been released in
	 * response to a disable_seat() callback. Without VT support we never
	 * emit that callback, so this stays a no-op that reports success (for
	 * callers that defensively call it anyway). With VT support this still
	 * does not need to poke the kernel: the VT0_PATH notification contract
	 * (see the header comment) is fire-and-forget -- the kernel flips
	 * active state unilaterally and notifies -- not a blocking switch
	 * handshake like classic VT_PROCESS mode's VT_RELDISP. If the kernel
	 * side ever grows a real VT_SETMODE(VT_PROCESS)-style handshake, the
	 * VT_RELDISP ack belongs here, gated the same way vt_probe() gates
	 * everything else. */
	trc("disable_seat seat=%p", (void *)seat);
	if (seat == NULL) {
		errno = EINVAL;
		return -1;
	}
	if (seat->broker) {
		struct message m;
		if (broker_request(seat, REQ_DISABLE_SEAT, NULL, 0, RES_SEAT_DISABLED, &m) != 0) {
			return -1;
		}
	}
	seat->active = 0;
	return 0;
}

const char *libseat_seat_name(struct libseat *seat) {
	if (seat == NULL) {
		errno = EINVAL;
		trc("seat_name seat=(nil) -> (null)");
		return NULL;
	}
	trc("seat_name seat=%p -> %s", (void *)seat, SEAT_NAME);
	return SEAT_NAME;
}

/* -------- device open/close -------- */

int libseat_open_device(struct libseat *seat, const char *path, int *fd) {
	if (seat == NULL || path == NULL || fd == NULL) {
		errno = EINVAL;
		trc("open_device seat=%p path=%s -> id=-1 fd=-1 errno=%d",
		    (void *)seat, path ? path : "(null)", EINVAL);
		return -1;
	}
	if (seat->broker) {
		/* The descriptor is the caller's to close, here as with every libseat. */
		char body[MAX_BODY];
		size_t len = strlen(path) + 1;
		struct message m;
		int id = -1;
		if (len > MAX_BODY - 2) {
			errno = ENAMETOOLONG;
			return -1;
		}
		uint16_t len16 = (uint16_t)len;
		memcpy(body, &len16, 2);
		memcpy(body + 2, path, len);
		int r = broker_request(seat, REQ_OPEN_DEVICE, body, (uint16_t)(2 + len), ANSWER + REQ_OPEN_DEVICE, &m);
		if (r == 0 && (m.fd < 0 || m.size != sizeof(id))) {
			if (m.fd >= 0) {
				close(m.fd);
			}
			errno = EPROTO;
			r = -1;
		}
		if (r == 0) {
			memcpy(&id, m.body, sizeof(id));
			*fd = m.fd;
		}
		int e = errno;
		trc("open_device seat=%p path=%s -> id=%d errno=%d", (void *)seat, path, id, r == 0 ? 0 : e);
		errno = e;
		return id;
	}
	/* Running as root with direct access: just open the node. The returned
	 * device id is the fd itself (close_device takes the id back). */
	int f = open(path, O_RDWR | O_NONBLOCK | O_CLOEXEC);
	if (f < 0) {
		int saved_errno = errno; /* open() set errno; trace must not clobber it */
		trc("open_device seat=%p path=%s -> id=-1 fd=-1 errno=%d", (void *)seat, path, saved_errno);
		errno = saved_errno;
		return -1; /* open() set errno */
	}
	*fd = f;
	trc("open_device seat=%p path=%s -> id=%d fd=%d errno=0", (void *)seat, path, f, f);
	return f; /* device id == fd */
}

int libseat_close_device(struct libseat *seat, int device_id) {
	if (seat == NULL || device_id < 0) {
		errno = EINVAL;
		trc("close_device seat=%p id=%d rc=-1", (void *)seat, device_id);
		return -1;
	}
	if (seat->broker) {
		struct message m;
		return broker_request(seat, REQ_CLOSE_DEVICE, &device_id, sizeof(device_id),
		                      ANSWER + REQ_CLOSE_DEVICE, &m);
	}
	if (close(device_id) < 0) {
		int saved_errno = errno; /* close() set errno; trace must not clobber it */
		trc("close_device seat=%p id=%d rc=-1", (void *)seat, device_id);
		errno = saved_errno;
		return -1; /* close() set errno */
	}
	trc("close_device seat=%p id=%d rc=0", (void *)seat, device_id);
	return 0;
}

/* -------- session switching -------- */

int libseat_switch_session(struct libseat *seat, int session) {
	/* With kernel VTs a session is a VT: VT_ACTIVATE, as seatd's
	 * terminal_switch_vt() does for a compositor's XF86Switch_VT_n. The switch
	 * is asynchronous; disable_seat arrives through dispatch() like any other
	 * switch. Without VT support the request is accepted and has no effect,
	 * which the API permits ("does not imply that a switch will occur"). */
	trc("switch_session seat=%p session=%d", (void *)seat, session);
	if (seat == NULL) {
		errno = EINVAL;
		return -1;
	}
	if (seat->broker) {
		struct message m;
		return broker_request(seat, REQ_SWITCH_SESSION, &session, sizeof(session), RES_SESSION_SWITCHED, &m);
	}
	if (seat->vt_fd < 0) {
		return 0;
	}
	if (session <= 0 || session > MAX_NR_CONSOLES) {
		errno = EINVAL;
		return -1;
	}
	if (seat->active_fd >= 0) {
		errno = EACCES; /* only VT0_PATH's owner switches */
		return -1;
	}
	if (ioctl(seat->vt_fd, VT_ACTIVATE, session) != 0) {
		return -1;
	}
	return 0;
}

/* -------- event dispatch -------- */

int libseat_get_fd(struct libseat *seat) {
	if (seat == NULL) {
		errno = EINVAL;
		trc("get_fd seat=(nil) -> -1");
		return -1;
	}
	/* Without VT support (vt_fd == -1, every kernel in this tree today):
	 * conn_fd, exactly as before -- pollable, never signalled. With VT
	 * support: vt_fd, which the kernel is expected to make readable on a
	 * foreground-VT transition. A caller only ever adds one fd to its event
	 * loop (that is the libseat contract), so whichever fd can actually
	 * carry a wakeup is the one that must be returned. */
	int fd = seat->vt_fd >= 0 ? seat->vt_fd : seat->conn_fd;
	trc("get_fd seat=%p -> %d (vt_fd=%d conn_fd=%d)", (void *)seat, fd, seat->vt_fd, seat->conn_fd);
	return fd;
}

int libseat_dispatch(struct libseat *seat, int timeout) {
	/* This is typically called once per event-loop iteration, so it is the
	 * dominant consumer of the trace budget; the shared budget/exhaustion
	 * line (SEAT_TRACE_BUDGET, in trc()) covers it like every other call. */
	if (seat == NULL) {
		errno = EINVAL;
		trc("dispatch seat=(nil) timeout=%d", timeout);
		return -1;
	}
	trc("dispatch seat=%p timeout=%d", (void *)seat, timeout);

	if (seat->broker) {
		return broker_dispatch(seat, timeout);
	}

	if (seat->vt_fd < 0) {
		/* No backend messages ever arrive (no seatd/logind connection), so
		 * there is nothing to process: report "0 messages processed"
		 * (success) without touching conn_fd. Nothing ever writes the
		 * eventfd counter, so a read(conn_fd) here would just return EAGAIN
		 * on the EFD_NONBLOCK fd (the kernel honours the flag — see
		 * fd_nonblock in servers/vfs) rather than block; skipping it is a
		 * no-op either way. Callers that poll get_fd() correctly see it
		 * stay unreadable (counter always 0). */
		return 0;
	}

	/* VT path: get_fd() returned vt_fd, so the caller believes it is readable.
	 * With VT0_PATH, drain the notification byte first -- the read itself is
	 * what clears this open's edge state, so it must happen even though the
	 * payload isn't the thing trusted below. EAGAIN means nothing is pending
	 * (dispatch() called speculatively); that is "0 messages processed", not an
	 * error, and any other failure is treated the same way defensively. With
	 * active_fd, active_vt() below takes the event. */
	if (seat->active_fd < 0) {
		unsigned char notif_byte = 0;
		ssize_t n = read(seat->vt_fd, &notif_byte, sizeof(notif_byte));
		if (n <= 0) {
			if (n == 0 || (errno != EAGAIN && errno != EWOULDBLOCK)) {
				trc("dispatch seat=%p vt_fd read -> %zd errno=%d, treating as no messages",
				    (void *)seat, n, errno);
			}
			return 0;
		}
	}

	/* Ask for the active VT instead of trusting the byte. The byte
	 * already carries the new active VT number, so this is a deliberate
	 * choice, not a missed shortcut: it is the difference between tracking
	 * *state* and tracking *events*. A query is idempotent and self-healing
	 * -- if the kernel coalesces several switches into one wakeup, or this
	 * process is scheduled late and misses a wakeup entirely, VT_GETSTATE
	 * still returns the true current state, while the byte only ever tells
	 * us where the VT was at the moment of that one read. Trusting the byte
	 * would mean two different code paths compute "am I active" (a
	 * one-shot read here vs. VT_GETSTATE in vt_probe() at open time), which
	 * is exactly the kind of drift that produces a compositor convinced
	 * it's active on the wrong VT -- worse than the always-active fallback,
	 * per the correctness requirement this whole feature exists to satisfy.
	 * One ioctl per human-triggered VT switch is not a cost worth avoiding
	 * for that. */
	int vt = active_vt(seat->vt_fd, seat->active_fd);
	if (vt < 0) {
		trc("dispatch seat=%p active VT unknown errno=%d, treating as no messages", (void *)seat, errno);
		return 0;
	}

	int new_active = vt == seat->own_vtnr;
	if (new_active == seat->active) {
		trc("dispatch seat=%p vt notification with no state change (active=%d, active VT=%d, "
		    "own_vtnr=%d)",
		    (void *)seat, seat->active, vt, seat->own_vtnr);
		return 0;
	}

	seat->active = new_active;
	if (new_active) {
		trc("dispatch seat=%p -> enable_seat (VT %d became foreground)", (void *)seat,
		    seat->own_vtnr);
		seat->listener->enable_seat(seat, seat->userdata);
	} else {
		trc("dispatch seat=%p -> disable_seat (VT %d lost foreground to %d)", (void *)seat,
		    seat->own_vtnr, vt);
		seat->listener->disable_seat(seat, seat->userdata);
	}
	return 1;
}
