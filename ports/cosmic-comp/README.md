# ports/cosmic-comp: upstream bug fixes

> The image takes COSMIC from packages (`cosmic-leandros`, see [ports/alpine/world](../alpine/world)). This recipe is used only with
> `LEANDROS_COSMIC_FROM_SOURCE=1` and needs the `m6-session-bins` directory, which is not published.

Four patches on cosmic-comp `dec1ee86`. Each fixes a bug that upstream has too; neither
dodges a cost of our own. COSMIC is otherwise built unmodified.

| Patch | Bug | Approved |
|---|---|---|
| `0001-toplevel-info-weak-window.patch` | a closed window's last texture leaks | 2026-09-27, for this leak only |
| `0002-kms-frame-callbacks-while-dpms-off.patch` | no frame callbacks while an output is powered off | lane blankplay 2026-10-18, as an upstream bug (the brief allows those) |
| `0003-idle-inhibit-ignores-powered-off-outputs.patch` | an idle inhibitor wakes a powered-off screen | lane blankplay 2026-10-18, as above |
| `0005-corner-radius-reduce-instead-of-error.patch` | a corner radius too large for its surface ends the client | lane w10/panel 2027-01-01, as an upstream bug |

The package `cosmic-comp-leandros` has these four and three more, for the speed on tile-based GPUs (Raspberry Pi 5). They are
files of the package only, because they do not apply to `dec1ee86` and its smithay:

| Patch | What it changes |
|---|---|
| `0004-blur-touch-only-the-needed-part-of-each-level.patch` | a blur level clears only what the next pass reads, not a full-size texture |
| `smithay-0001-fence-sampled-textures-once-per-frame.diff` | one GL fence per frame for the sampled textures, not one (and one GPU job) per draw |
| `smithay-0002-scissor-box-of-the-damage.diff` | the scissor box follows the damage, so that a small update does not load and store the whole screen |

Costs and measurements: [What a COSMIC frame costs](../../docs/graphics/pi-kms.md#what-a-cosmic-frame-costs).

# 0001: closed-window texture leak

## The leak
Each closed window left one GL texture alive in cosmic-comp: the import of the window's last
buffer. On every driver it showed up as one extra GEM handle in comp's DRM open. On virgl it
also showed up as one out-fence eventfd, the texture's `read_sync` GLsync. The Ctrl-T `[FDK]`
and `[DRMH]` census lines measure both (see `artifacts/notes/lane-compfdleak-2026-09-27.md`).

The cause is in cosmic-comp's `src/wayland/protocols/toplevel_info.rs`:
- Every `ZcosmicToplevelHandleV1` stored a **strong** clone of its window.
- `remove_toplevel()` never cleared that clone.
- The handle lives until its client destroys it, so the closed window stayed reachable:
  handle → Window → WlSurface → data_map → texture.

## The patch
`0001-toplevel-info-weak-window.patch` is a port of MartinKavik's `weak_window` fix to
cosmic-comp `dec1ee86`:
- The handle stores `Window::Weak` and upgrades it where it is used.
- `toplevel_management` requests on a handle whose window is gone are ignored. Before, they
  would panic on `unwrap()`.
- smithay stays unpatched at `efeb597`, which already has `WeakWindow`. cosmic-comp already
  has `WeakCosmicSurface`.

Upstream references:
- Smithay#1562, "closing windows causes VRAM leak": https://github.com/Smithay/smithay/issues/1562
  - cmeissl's diagnosis: https://github.com/Smithay/smithay/issues/1562#issuecomment-3864200389
- pop-os/cosmic-comp#2084: https://github.com/pop-os/cosmic-comp/pull/2084
- MartinKavik's fix: https://github.com/MartinKavik/cosmic-comp/tree/weak_window_upstream_smithay
  (write-up: https://github.com/MartinKavik/popos_fix_vram_leak)

**Remove this port when upstream merges the fix.** At that point, bump cosmic-comp instead.

# 0002: frame callbacks while an output is powered off

## The bug
cosmic-idle powers the outputs off after its idle timeout (`zwlr_output_power_v1` mode Off).
In `src/backend/kms/surface/mod.rs`, `Surface::set_dpms(false)` sends `DpmsOff` to the
output's surface thread, which clears the CRTC and drops its queue state to `Idle`.
`Surface::schedule_render()` is then a no-op while `dpms` is false. Frame callbacks are only
sent from that thread, after a real or an estimated vblank, so **no client gets a frame
callback until the output is powered on again**. Upstream master has the same code.

What it breaks:
- A client that paces itself on frame callbacks stops.
- A window mapped while the screen is off never gets its first callback. Firefox's
  `WaylandSurface` waits for that callback on its toplevel before it becomes "ready to draw",
  and it has no fallback timer for it. Firefox started over SSH with the screen blanked then
  sits at 0 % CPU and never loads its page (lane ffhang/blankplay).

The kernel has no part in it: with the output off nothing is submitted to KMS, so no vblank or
page-flip event can arrive. `blanktest` shows the same 0 callbacks in QEMU on virtio-gpu.

## The patch
While the output is off, the surface thread runs a 995 ms repeating timer that advances the
frame-callback sequence and sends frame callbacks, without rendering and without touching
KMS. This is the pattern niri uses for powered-off monitors. 995 ms is cosmic-comp's own
`THROTTLE` for surfaces that are not visible: smithay throttles surfaces that are not on their
primary scan-out output to that rate anyway, so every surface gets about 1 callback/s.
The timer stops on DPMS on (the `ScheduleRender` sent by `set_dpms(true)`), on `Resume` and
on `Suspend` (VT switch). The output stays off: nothing in the path renders or commits.

Test: `/bin/blanktest` in a session (`.claude/skills/run-leandros/blanktest.py <arch>`).

# 0003: an idle inhibitor on a powered-off output does not resume idle

## The bug
`IdleInhibitHandler::inhibit` called smithay's `set_is_inhibited(true)` for every new
`zwp_idle_inhibitor_v1`. That sends `resumed` to every idle notification that is idle, and
cosmic-idle answers `resumed` by powering the outputs on. So a client that takes an idle
inhibitor while the screen is blank (a video player starting) turned the screen on.
The protocol only inhibits idle while the surface is visible. `refresh_idle_inhibit()` already
checks that, through the surface's primary scan-out output, but `inhibit()` skipped it. That
output is also stale while the output is powered off, since nothing renders. Upstream has the
same code.

Firefox takes its wakelock over D-Bus (`org.freedesktop.ScreenSaver`, see
`ports/cosmic-idle`), so this path is for other clients.

## The patch
- `Common::powered_off_outputs` holds the outputs that `zwlr_output_power_v1` turned off.
  Input clears it, because input powers every output on.
- `refresh_idle_inhibit()` ignores surfaces whose primary scan-out output is in that set.
- `inhibit()` goes through `refresh_idle_inhibit()`.

`blanktest` step 4 checks it: an `ext_idle_notification_v1` that went idle must not be
resumed by an inhibitor on a window of a powered-off output.

# 0005: a too large corner radius is reduced, not an error

## The bug
A client tells `cosmic_corner_radius_manager_v1` how round its corners are, so that the blur
behind the surface matches. A radius above half of the smaller side of the surface is a fatal
protocol error, checked at every commit. The client sets the radius in one place and the size
in another, so a surface that shrinks for a moment (a panel that collapses, a change of scale)
can break the rule without asking for anything new. The error ends the whole connection: for
cosmic-panel that is the panel, the dock and all their applets.

For layer surfaces there is also a padding. A padding with both sides of one axis larger than
the surface is not always caught, and then the blur gets a negative size: the texture cannot be
made and the output is not drawn any more.

## The patch
- The two commit hooks write one warning per surface ("Reduced to fit the surface") instead of
  posting `RadiusTooLarge` or `PaddingTooLarge`.
- The values the client asked for stay stored. They are reduced where they are read, against the
  size at that moment, so a surface that grows again gets its full radius back.
- The padded rectangle never gets smaller than empty. A negative padding stays allowed.

The errors for a wrong use of the protocol (two objects for one surface) are unchanged.

Test: `/bin/mintest corner` in a session (`.claude/skills/run-leandros/cornertest.py <arch>`,
suite `corner`).

## Build
```sh
ports/cosmic-comp/build.sh aarch64 x86_64
```
- It applies the patches to `leandros-artifacts/m6-session-bins/src/cosmic-comp`. Each patch
  is applied once, so it is safe to rerun.
- It builds with the m6-session-bins toolchain (`--no-default-features`), as the shipped
  binary was built.
- It stages the result at `leandros-artifacts/m6-session-bins/out/cosmic-comp-<arch>`.
- `scripts/mkfs-f2fs-populated.py` prefers that path over `m3-gl-stack/out/cosmic-comp-<arch>`,
  and `LEANDROS_COSMIC_COMP=<file>` overrides both.
- The mkfs log prints which binary it packed.
