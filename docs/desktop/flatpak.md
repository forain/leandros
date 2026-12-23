# Flatpak, PackageKit and D-Bus activation

cosmic-store installs software from two sources, and each reaches the system a different way. Flatpak applications go through `libflatpak` linked into the store itself. Distribution packages go through a PackageKit service that answers on the session bus and runs `apk`. Both depend on busd starting services on demand. This page covers how the three fit together and why they are built this way.

## libflatpak: the Flatpak backend

`cosmic-store` (the `cosmic-store-leandros` package, a rebuild with other feature flags and no source patch) has the upstream `flatpak` feature. That links `libflatpak.so.0`, so the store talks to Flatpak in-process, not over D-Bus.

[`ports/libflatpak`](../../ports/libflatpak/) supplies the library. `build.sh` runs `build-in-alpine.sh` in an Alpine container and collects:

- `libflatpak.so.0` and its full `DT_NEEDED` closure (ostree, json-glib, libxmlb, libcurl, libarchive, gpgme, polkit client libraries and so on), found by walking the ELF dependencies;
- the `flatpak` and `ostree` command-line tools, the real bubblewrap (`bwrap`), `xdg-dbus-proxy` and `flatpak-session-helper`.

`scripts/mkfs-f2fs-populated.py` overlays the result on the image. Files that the image's Alpine packages have too must be equal to the closure's (else the image build stops or takes the package's), and the build audits the closure for symbols the LeandrOS libc does not export. `scripts/build-all.sh` stages it through `build_libflatpak`; `LEANDROS_SKIP_LIBFLATPAK=1` skips it, in which case the store's `flatpak` feature has to be removed.

Why Alpine's build: Flatpak is a large C and GLib stack. Alpine already builds it against musl, the same libc the image uses, so rebuilding it would add nothing and the closure stays in step with the rest of the Alpine set. The CLI and bubblewrap ship with it so the package the image claims to provide is a working one, and so `flatpak install` and `flatpak run` work from a terminal as well as from the store.

Running a sandboxed application needs kernel behaviour that bubblewrap and xdg-dbus-proxy rely on (mount propagation shapes, `/proc/<pid>/root` across mount namespaces, `/proc/<pid>/ns`, `statx` mount ids, `/dev/dri` inside the sandbox). Those are kernel and VFS work and are described in [session.md](session.md) and the server pages. A network-free `flatpaktest` suite (in the `regress` suite) installs from a local OSTree repository, runs a sandboxed app and uninstalls it.

## Flathub apps and the store

A real Flathub application installs and runs sandboxed: `flatpak install` pulls from `dl.flathub.org` (appstream refresh, OSTree pull, GPG verification, extraction), and `flatpak run` starts the app under bubblewrap with `xdg-dbus-proxy` in front of the session bus. The Flathub test (suite `flathub`, uses the network) installs Flatseal that way on both architectures, runs it, and checks the kernel log for a portal fault. Details that make it work:

- `flatpak run` binds the host's `/sys/dev` and `/sys/devices` into the sandbox (besides `/dev/dri`), so libdrm and Mesa can enumerate the GPU; GTK apps render on the GPU with dmabuf (iris on the laptop, virgl in QEMU).
- The xdg-dbus-proxy Wayland socket is visible inside the sandbox.
- The click path is tested too: the opt-in suite `storeclick` drives the COSMIC Store UI (open the app by its `appstream:` address, wait until the catalog has loaded, click Install, wait for the runtime download) and then runs the app sandboxed. It also checks that the Store process really has its GPU environment (`WGPU_BACKEND`, `ICED_BACKEND`, read from its `/proc/<pid>/environ`) and logs no CPU-renderer lines. That environment reaches the Store through the launcher shell: brush's `export NAME=value` and `NAME+=value` words that come from expansion (`export $(cat file)`) are assigned and exported, which they once were not, so the Store ran without its GPU variables.

The portal frontend is the patched `xdg-desktop-portal-leandros` package; see [session.md](session.md#the-desktop-portal).

## The PackageKit facade

LeandrOS has no PackageKit daemon. cosmic-store's `packagekit` feature still expects `org.freedesktop.PackageKit`, so [`ports/sysbus`](../../ports/sysbus/) provides a small facade, `leandros-sysbus packagekit` (`src/packagekit.rs`), that translates PackageKit transactions into `apk` operations.

- **Reads** (`Resolve`, `GetPackages`, `GetUpdates`, `SearchNames`, `GetDetails`) run `apk.static` read-only as the session user.
- **Writes** (`InstallPackages`, `RemovePackages`, `UpdatePackages`) need root. The facade shows the session's password dialog (cosmic-osd's polkit agent), and `sudo` checks the password and runs `/usr/libexec/leandros-pk-helper` (`src/bin/leandros-pk-helper.rs`), which validates the package names and runs `/usr/sbin/apk`. See [the password](#the-password-for-package-changes). A refusal comes back as the PackageKit error `not-authorized`. A facade that runs as root runs the helper itself.
- **`RefreshCache`** runs the helper with `sudo -n`: `/etc/sudoers` allows exactly `leandros-pk-helper update` without a password, because the store refreshes the lists when it starts.
- `InstallFiles` and `GetDetailsLocal` answer `not-supported`. Every transaction logs one line to stderr.
- `/usr/bin/pkcon` is a client (`leandros-sysbus pkcon search|resolve|install|remove|get-packages|get-updates|refresh|get-details`), and `leandros-sysbus pk-test` is the self-test (the `pktest` suite; it needs network).
- Store metadata comes from an Alpine appstream snapshot built by `ports/appstream-alpine/build.sh` into `/var/lib/swcatalog`.

Why a facade: the store needs a PackageKit endpoint and the system already has a package manager, `apk`, which is the authority for the image. Writing the endpoint as a thin translation keeps one source of truth for what is installed, and putting the only privileged step in a small, validating helper started by sudo means the service itself never runs as root. It matches how the other "system" services work here: they run as the session user on the session bus and refuse honestly what needs root (see [session.md](session.md#services-as-the-session-user-refusing-honestly)).

### The password for package changes

Each change asks for the password, and one password allows one change:

1. The facade fixes the operation, checks it, and makes a cookie of random digits and a checksum of the operation. It opens a socket for the cookie in `/run/user/<uid>`, gets the dialog from the PolicyKit1 facade (`org.leandros.AuthenticationAgents.Current`; only cosmic-osd can register, and the first one stays) and calls its `BeginAuthentication`. The text comes from the operation and names every package.
2. cosmic-osd shows its dialog and starts `/usr/lib/polkit-1/polkit-agent-helper-1` (`src/bin/polkit-agent-helper-1.rs`). It has polkit's name and dialogue but no privileges: it reads the operation from the socket, compares it with the cookie and puts it in the prompt ("Password to install htop").
3. It gives the password through a pipe to `sudo -k -S -- /usr/libexec/leandros-pk-helper add htop`: that operation and no other. `-k` uses no earlier authentication and leaves none. The PAM service is [`leandros-packages`](../../ports/pam-rundir/data/leandros-packages) (`ports/sudo-rs/patches/0005`): only the password counts, no fingerprint, and an account without a password is refused. The password is on no command line, in no log and not on the bus.
4. The root helper runs `apk` in a session of its own and goes on when the desktop session ends. Its output goes to the facade and to `/var/log/leandros-packages.log` (root only). A second change at the same time gets `cannot-get-lock`. If the helper itself was killed, or the machine lost power, the next change runs `apk fix` first, until one succeeds.

After three questions in a row without an accepted password the facade waits a minute. The account must be in `wheel`. Over SSH, or in a session without cosmic-osd, there is no dialog and the change is refused; use `sudo apk add NAME`.

What it does not protect against:

- In the live system and the development images the password is public (the account's name), so the question is no protection there.
- A program of the same user can draw a dialog that looks the same, call cosmic-osd's dialog with a text of its own (the prompt in the password field still names the operation), or read the memory of cosmic-osd. The question keeps programs from changing packages by themselves; it does not make a compromised account safe.

`leandros-sysbus pk-auth-test` (suite `pkauth`, as root) checks this with the real sudo and PAM, users of its own and a stand-in for `apk`.

## busd service activation

`dbus-daemon`-style activation is what lets all of this stay idle until used. The session broker, busd, is patched (`ports/busd/start-service-activation.patch`) to read the `.service` files in `/usr/share/dbus-1/services` once at startup and to implement `StartServiceByName`, `ListActivatableNames`, `UpdateActivationEnvironment` and implicit activation when a message names an unowned but activatable name. The PackageKit service is declared in `ports/dbus/session-pkg/services/org.freedesktop.PackageKit.service` with `Exec=/usr/libexec/leandros-sysbus packagekit`. `start-cosmic-leandros` points `DBUS_SYSTEM_BUS_ADDRESS` at the session bus, so a client that asks for the "system" name `org.freedesktop.PackageKit` activates it there on its first message.

Supporting patches: `unique-activation.patch` spawns a service once however many callers ask at the same moment; `zactivation-child-alive.patch` waits for it as long as its process lives (at most 120 s); `service-unknown-reply.patch` answers `ServiceUnknown` for an unowned name nobody can start, so absent services fail fast; `missing-destination-is-bus.patch` addresses a destination-less call to the bus, which is how xdg-dbus-proxy asks, so a Flatpak app's call to a name outside its filter gets its error at once instead of timing out. The patch table and the reasoning for activating lazily are in [session.md](session.md).

Activation is lazy because a session that never opens the store should not pay for its services, and because several applications can ask for the same service in the same millisecond during login.

## Limits

- Only the files present at busd's start are activatable; a `.service` file dropped into a running session is not seen.
- PackageKit writes need root, or a member of `wheel` and that member's password; an administrator cannot give a password for another account. There are no repository operations.
- Flatpak installs and sandboxes work on both architectures (the Flathub and click-to-install tests need network and a GPU path), but anything that needs logind-backed policy does not.
