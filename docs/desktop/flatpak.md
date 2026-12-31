# The store: Flatpak and packages

cosmic-store installs software from two sources. Flatpak applications go through
`libflatpak`, linked into the store. Distribution packages go through a PackageKit service
that runs `apk`. Both work on both architectures; Flathub needs the network. The store
itself is the package `cosmic-store-leandros`, a rebuild with other feature flags and no
source patch.

## Using it

| What | How |
|---|---|
| Flatpak from a terminal | `flatpak install flathub <app>`, `flatpak run <app>`, as on Linux |
| Packages from a terminal | `sudo apk add NAME`, `sudo apk del NAME` ([../userland/ports.md](../userland/ports.md#live-root-apk)) |
| Packages through PackageKit | `pkcon search\|resolve\|install\|remove\|get-packages\|get-updates\|refresh\|get-details` |
| Log of package changes | `/var/log/leandros-packages.log` (root only) |

## Flatpak

The store's `flatpak` feature links `libflatpak.so.0`, so it talks to Flatpak in its own
process. [`ports/libflatpak`](../../ports/libflatpak/) takes Alpine's build: `build.sh`
runs `build-in-alpine.sh` in an Alpine container and collects

- `libflatpak.so.0` with all libraries it needs (ostree, json-glib, libxmlb, libcurl,
  libarchive, gpgme, polkit client libraries, …);
- the `flatpak` and `ostree` commands, bubblewrap (`bwrap`), `xdg-dbus-proxy` and
  `flatpak-session-helper`.

`scripts/mkfs-f2fs-populated.py` puts the result into the image. A file that an Alpine
package of the image has too must be equal to the port's. `LEANDROS_SKIP_LIBFLATPAK=1`
skips the port; the store's `flatpak` feature must then be removed. Alpine's build is used
because Flatpak is a large C and GLib stack that Alpine already builds against the same
musl.

A Flathub application installs and runs in its sandbox: `flatpak install` pulls from
`dl.flathub.org` (appstream refresh, OSTree pull, GPG verification), and `flatpak run`
starts the program under bubblewrap with `xdg-dbus-proxy` in front of the session bus.

- `flatpak run` binds `/dev/dri`, `/sys/dev` and `/sys/devices` into the sandbox, so Mesa
  finds the GPU; GTK programs render on the GPU.
- The kernel provides what bubblewrap and the proxy need: mount propagation,
  `/proc/<pid>/root` and `/proc/<pid>/ns` across mount namespaces, mount ids in `statx`
  ([../kernel/namespaces.md](../kernel/namespaces.md)).
- The portal frontend is the patched package `xdg-desktop-portal-leandros`
  ([session.md](session.md#the-desktop-portal)).

## The PackageKit facade

LeandrOS has no PackageKit daemon. The store expects `org.freedesktop.PackageKit`, so
`leandros-sysbus packagekit` ([`ports/sysbus/src/packagekit.rs`](../../ports/sysbus/src/packagekit.rs))
translates PackageKit transactions into `apk` operations. busd starts it on the first call
([session.md](session.md#the-system-bus-is-the-session-bus)). `apk` stays the one
authority for what is installed, and the service itself never runs as root.

| Transaction | What happens |
|---|---|
| `Resolve`, `GetPackages`, `GetUpdates`, `SearchNames`, `GetDetails` | `apk.static`, read-only, as the session user |
| `InstallPackages`, `RemovePackages`, `UpdatePackages` | need root: the password dialog, then `sudo` runs `/usr/libexec/leandros-pk-helper`, which checks the package names and runs `/usr/sbin/apk`. A refusal is the PackageKit error `not-authorized` |
| `RefreshCache` | the helper with `sudo -n`: `/etc/sudoers` allows exactly `leandros-pk-helper update` without a password, because the store refreshes the lists when it starts. An `apk update` that gets nowhere for 90 seconds is ended with the reason "the package server does not answer"; a change of packages never is |
| `InstallFiles`, `GetDetailsLocal`, repository operations | `not-supported` |

- A failed change reports apk's own error lines. A change that worked is reported as done
  also when apk counts an older broken package as an error; that package is logged as a
  warning.
- A second change at the same time gets `cannot-get-lock`. The lock is held until apk and
  its scripts have ended, also when apk was killed. After a killed helper or a power cut
  the next change runs `apk fix` first.
- The helper runs `apk` in a session of its own, so a change goes on when the desktop
  session ends.
- The store's catalogue is an Alpine appstream snapshot that
  `ports/appstream-alpine/build.sh` builds into `/var/lib/swcatalog`.

### The password for package changes

Each change asks for the password, and one password allows one change:

1. The facade fixes the operation, checks it, and makes a cookie of random digits and a
   checksum of the operation. It opens a socket for the cookie in `/run/user/<uid>`, gets
   the dialog from the PolicyKit1 service (only cosmic-osd can register as the agent, and
   the first one stays) and calls its `BeginAuthentication`. The text names every package.
2. cosmic-osd shows its dialog and starts `/usr/lib/polkit-1/polkit-agent-helper-1`
   ([source](../../ports/sysbus/src/bin/polkit-agent-helper-1.rs)). It has polkit's name
   and dialogue but no privileges: it reads the operation from the socket, compares it
   with the cookie and puts it into the prompt ("Password to install htop").
3. It gives the password through a pipe to `sudo -k -S -- /usr/libexec/leandros-pk-helper
   add htop`: that operation and no other. `-k` uses no earlier authentication and leaves
   none. The PAM service is [`leandros-packages`](../../ports/pam-rundir/data/leandros-packages):
   only the password counts, no fingerprint, and an account without a password is
   refused. The password is on no command line, in no log and not on the bus.
4. The helper, as root, runs `apk`; its output goes to the facade and to the log.

After three questions in a row without an accepted password the facade waits a minute.
The account must be in `wheel`. Over SSH, or in a session without cosmic-osd, there is no
dialog and the change is refused; use `sudo apk add NAME`.

What it does not protect against:

- In the live system and the development images the password is public (the account's
  name).
- A program of the same user can draw a dialog that looks the same, call cosmic-osd's
  dialog with a text of its own (the prompt in the password field still names the
  operation), or read the memory of cosmic-osd. The question keeps programs from changing
  packages by themselves; it does not make a compromised account safe.

## Limits

- An administrator cannot give a password for another account.
- Flatpak features that need logind-backed policy do not work.
- No document portal ([limitations.md](limitations.md#session-services)).

## Tests

| Suite | What it covers |
|---|---|
| `flatpak` (in `regress`) | without network: install from a local OSTree repository, run in the sandbox, uninstall |
| `flathub` | installs Flatseal from Flathub on both architectures, runs it, checks the kernel log |
| `storeclick` | drives the store's window: open an app, click Install, run the app in its sandbox; also checks that the store has its GPU environment |
| `pktest` | `leandros-sysbus pk-test`, the facade's self-test (needs network) |
| `pkauth` | `leandros-sysbus pk-auth-test` as root: the password path with the real sudo and PAM, users of its own and a stand-in for `apk` |

Host tests of the facade's reading of apk's output are in `ports/sysbus-tests`.
